//! sqlite 租约存储。
//!
//! 常驻形态默认开；现场形态默认仍是内存（关了就走，不留痕）。
//!
//! **设计要点：写透，不做内存缓存。** 缓存会让 `try_claim` 的原子性失效 ——
//! 那正是 v1.0 多实例共享 PostgreSQL 的地基。读路径靠 sqlite 自己的页缓存，
//! 现场几十到几千条租约的规模，这点开销无所谓；把正确性换性能不划算。

use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use lessor_core::lease::{Lease, LeaseState, UnixTime};
use lessor_core::store::{StoreError, Takeover};
use lessor_core::{ClientId, LeaseStore, MacAddr, ScopeId};
use rusqlite::{Connection, OptionalExtension, params};

#[cfg(test)]
#[path = "lease_contracts.rs"]
mod lease_contracts;

/// `rusqlite::Connection` 内部用 `RefCell`，不是 `Sync`；而 axum 的
/// handler 要求跨 await 的状态是 `Send`。用 `Mutex` 包起来 ——
/// 同时也正好把并发写串行化，这是 `try_claim` 的原子性在单进程内的保证。
#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    write_failed: Arc<AtomicBool>,
    last_probe: Arc<Mutex<Option<(Instant, bool)>>>,
}

impl SqliteStore {
    /// 打开（必要时创建）一个租约库。
    ///
    /// 损坏的文件在这里就会报错退出，而不是被静默清空 —— 悄悄丢掉整个
    /// 机房的租约比起不来更糟。
    pub fn open(path: &Path) -> Result<Self> {
        let conn =
            Connection::open(path).with_context(|| format!("打不开租约库 {}", path.display()))?;

        // WAL：读写不互相阻塞。DHCP 的写很碎（每次握手两次），
        // 而界面在不停地读。
        conn.pragma_update(None, "journal_mode", "WAL")
            .context("租约库无法启用 WAL —— 文件可能已损坏或不可写")?;
        // NORMAL 在 WAL 下已经能扛住进程崩溃，只有掉电才可能丢最后几条。
        // 对租约这个数据来说，拿它换掉每次握手一次 fsync 是划算的。
        conn.pragma_update(None, "synchronous", "NORMAL")?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS leases (
                 scope_id     INTEGER NOT NULL,
                 ip           TEXT    NOT NULL,
                 client       TEXT    NOT NULL,
                 mac          TEXT,
                 state        TEXT    NOT NULL,
                 expires_at   INTEGER NOT NULL,
                 hostname     TEXT,
                 vendor_class TEXT,
                 created_at   INTEGER NOT NULL,
                 last_seen    INTEGER NOT NULL,
                 PRIMARY KEY (scope_id, ip)
             );
             -- 按客户端反查要走索引，否则每次分配都全表扫
             CREATE INDEX IF NOT EXISTS leases_by_client
                 ON leases (scope_id, client);
             CREATE TABLE IF NOT EXISTS leases6 (
                 scope_id     INTEGER NOT NULL,
                 ip           TEXT    NOT NULL,
                 prefix_len   INTEGER NOT NULL DEFAULT 128,
                 duid         TEXT    NOT NULL,
                 iaid         INTEGER NOT NULL,
                 state        TEXT    NOT NULL,
                 expires_at   INTEGER NOT NULL,
                 hostname     TEXT,
                 created_at   INTEGER NOT NULL,
                 last_seen    INTEGER NOT NULL,
                 PRIMARY KEY (scope_id, ip)
             );
             CREATE INDEX IF NOT EXISTS leases6_by_client
                 ON leases6 (scope_id, duid, iaid);
             CREATE TABLE IF NOT EXISTS lessor_write_probe (
                 id INTEGER PRIMARY KEY CHECK (id = 1), value INTEGER NOT NULL
             );",
        )
        .context("租约库结构不对 —— 可能是别的程序的文件")?;

        // 兼容旧版本创建的租约库：缺少 mac 列时原地补齐，不丢历史租约。
        let has_mac: bool = {
            let mut stmt = conn
                .prepare("PRAGMA table_info(leases)")
                .context("读取租约表结构失败")?;
            let cols = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .context("读取租约表列信息失败")?;
            cols.filter_map(Result::ok).any(|name| name == "mac")
        };
        if !has_mac {
            conn.execute("ALTER TABLE leases ADD COLUMN mac TEXT", [])
                .context("升级租约表结构（添加 mac 列）失败")?;
        }
        conn.execute(
            "CREATE INDEX IF NOT EXISTS leases_by_mac ON leases (scope_id, mac)",
            [],
        )
        .context("创建 leases_by_mac 索引失败")?;
        conn.execute(
            "UPDATE leases SET mac = client
             WHERE mac IS NULL
               AND client NOT LIKE 'id:%'
               AND client NOT LIKE 'opt61:%'
               AND client NOT LIKE 'circuit:%'
               AND client NOT LIKE 'remote:%'",
            [],
        )
        .context("回填历史租约 MAC 失败")?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            write_failed: Arc::new(AtomicBool::new(false)),
            last_probe: Arc::new(Mutex::new(None)),
        })
    }

    /// 取连接。锁中毒说明别的线程带着锁 panic 了 —— 继续用是安全的，
    /// sqlite 自己的事务不会因此半途而废。
    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Commit a one-row heartbeat on the actual lease connection. A read or a
    /// rolled-back transaction would miss failures at commit (e.g. a full disk).
    pub fn check_writable(&self) -> bool {
        let mut last = self.last_probe.lock().unwrap_or_else(|e| e.into_inner());
        let failed = self.write_failed.load(Ordering::Relaxed);
        if let Some((when, writable)) = *last
            && when.elapsed() < Duration::from_secs(5)
            && !(writable && failed)
        {
            return writable;
        }
        let conn = self.lock();
        // 探针遇到其他 SQLite 写入者应立即返回，避免阻塞 DHCP 决策。
        let probe = || -> rusqlite::Result<()> {
            let previous: u32 = conn.pragma_query_value(None, "busy_timeout", |r| r.get(0))?;
            conn.busy_timeout(Duration::ZERO)?;
            let write = conn.execute_batch(
                "UPDATE leases SET ip = ip WHERE 0;
                 INSERT INTO lessor_write_probe (id, value) VALUES (1, 0)
                 ON CONFLICT(id) DO UPDATE SET value = 1 - value",
            );
            conn.busy_timeout(Duration::from_millis(u64::from(previous)))?;
            write
        };
        let result = probe();
        if let Err(e) = &result {
            tracing::warn!(error = %e, "租约数据库写入探测失败");
        }
        let writable = result.is_ok();
        self.write_failed.store(!writable, Ordering::Relaxed);
        *last = Some((Instant::now(), writable));
        writable
    }

    fn row_to_lease(row: &rusqlite::Row<'_>) -> rusqlite::Result<Lease> {
        let ip: String = row.get("ip")?;
        let client: String = row.get("client")?;
        let parsed_client = parse_client(&client);
        let mac: Option<String> = row.get("mac")?;
        let parsed_mac =
            mac.as_deref()
                .and_then(|s| s.parse::<MacAddr>().ok())
                .or(match &parsed_client {
                    ClientId::Mac(m) => Some(*m),
                    _ => None,
                });
        let state: String = row.get("state")?;
        Ok(Lease {
            ip: ip.parse().unwrap_or(Ipv4Addr::UNSPECIFIED),
            client: parsed_client,
            mac: parsed_mac,
            scope_id: ScopeId(row.get::<_, i64>("scope_id")? as u32),
            state: parse_state(&state),
            expires_at: row.get::<_, i64>("expires_at")? as UnixTime,
            hostname: row.get("hostname")?,
            vendor_class: row.get("vendor_class")?,
            created_at: row.get::<_, i64>("created_at")? as UnixTime,
            last_seen: row.get::<_, i64>("last_seen")? as UnixTime,
        })
    }
}

/// 客户端标识的文本形式。`ClientId` 的 `Display` 是稳定的
/// 往返形式（MAC 或 `id:` 前缀的十六进制），直接复用。
fn client_text(c: &ClientId) -> String {
    c.to_string()
}

fn parse_client(s: &str) -> ClientId {
    s.parse()
        // 存进去的都是我们自己写的，解不出来说明文件被外部改过。
        // 退回一个原样保留的标识，至少不丢数据。
        .unwrap_or_else(|_| ClientId::Opt61(s.as_bytes().to_vec()))
}

fn state_text(s: LeaseState) -> &'static str {
    match s {
        LeaseState::Offered => "offered",
        LeaseState::Bound => "bound",
        LeaseState::Free => "free",
        LeaseState::Declined => "declined",
    }
}

fn parse_state(s: &str) -> LeaseState {
    match s {
        "offered" => LeaseState::Offered,
        "free" => LeaseState::Free,
        "declined" => LeaseState::Declined,
        _ => LeaseState::Bound,
    }
}

impl SqliteStore {
    fn claim_inner(
        &mut self,
        lease: Lease,
        now: UnixTime,
        takeover: Takeover,
    ) -> Result<bool, StoreError> {
        let client = client_text(&lease.client);
        let mac = lease.mac.map(|m| m.to_string());
        let mac_filter = takeover.mac.filter(|m| !m.is_zero()).map(|m| m.to_string());
        let port_takeover: i64 = i64::from(takeover.port);
        let ip_str = lease.ip.to_string();
        let mut conn = self.lock();
        let tx = match conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
            Ok(tx) => tx,
            Err(error) => {
                self.write_failed.store(true, Ordering::Relaxed);
                tracing::error!(%error, "开启租约事务失败");
                return Err(StoreError);
            }
        };
        let result = tx.execute(
            "INSERT INTO leases
                 (scope_id, ip, client, mac, state, expires_at, hostname, vendor_class, created_at, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (scope_id, ip) DO UPDATE SET
                 client = excluded.client,
                 mac = excluded.mac,
                 state = excluded.state,
                 expires_at = excluded.expires_at,
                 hostname = excluded.hostname,
                 vendor_class = excluded.vendor_class,
                 created_at = excluded.created_at,
                 last_seen = excluded.last_seen
             WHERE leases.expires_at <= ?11
                OR leases.state = 'free'
                OR (leases.state != 'declined'
                    AND (leases.client = excluded.client
                         OR (?12 IS NOT NULL AND (COALESCE(leases.mac, '') = ?12 OR leases.client = ?12))
                         OR ?13 != 0)
                    AND NOT (
                        (leases.client = excluded.client
                         OR (?12 IS NOT NULL AND (COALESCE(leases.mac, '') = ?12 OR leases.client = ?12)))
                        AND leases.state = 'bound'
                        AND excluded.state = 'offered'
                    ))",
            params![
                lease.scope_id.0 as i64,
                ip_str,
                client,
                mac,
                state_text(lease.state),
                lease.expires_at as i64,
                lease.hostname,
                lease.vendor_class,
                lease.created_at as i64,
                lease.last_seen as i64,
                now as i64,
                mac_filter,
                port_takeover,
            ],
        );
        let changed = match result {
            Ok(n) => n,
            Err(error) => {
                self.write_failed.store(true, Ordering::Relaxed);
                tracing::error!(%error, "写入租约失败");
                return Err(StoreError);
            }
        };
        if changed == 0 {
            if lease.state != LeaseState::Offered {
                self.write_failed.store(false, Ordering::Relaxed);
                return Ok(false);
            }
            // 重发 DISCOVER 时保留原 ACK 的整条记录。一次 UPDATE 未改动也可能
            // 是地址被别的客户端持有，只有这里确认原绑定后才可以重发 OFFER。
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM leases WHERE scope_id = ?1 AND ip = ?2
                         AND state = 'bound' AND expires_at > ?4
                         AND (client = ?3 OR (?5 IS NOT NULL AND (mac = ?5 OR client = ?5))))",
                    params![
                        lease.scope_id.0 as i64,
                        ip_str,
                        client,
                        now as i64,
                        mac_filter,
                    ],
                    |row| row.get(0),
                )
                .map_err(|error| {
                    tracing::error!(%error, "确认已有绑定失败");
                    StoreError
                })?;
            if !exists {
                self.write_failed.store(false, Ordering::Relaxed);
                return Ok(false);
            }
        }

        let delete_res = if lease.state == LeaseState::Bound {
            tx.execute(
                "DELETE FROM leases
                 WHERE scope_id = ?1 AND ip != ?2 AND state != 'declined'
                   AND (client = ?3 OR (?4 IS NOT NULL AND (mac = ?4 OR client = ?4)))",
                params![lease.scope_id.0 as i64, ip_str, client, mac_filter],
            )
        } else {
            tx.execute(
                "DELETE FROM leases
                 WHERE scope_id = ?1 AND ip != ?2 AND state != 'declined'
                   AND (state != 'bound' OR expires_at <= ?5)
                   AND (client = ?3 OR (?4 IS NOT NULL AND (mac = ?4 OR client = ?4)))",
                params![
                    lease.scope_id.0 as i64,
                    ip_str,
                    client,
                    mac_filter,
                    now as i64,
                ],
            )
        };
        if let Err(error) = delete_res {
            self.write_failed.store(true, Ordering::Relaxed);
            tracing::error!(%error, "清理同客户端旧租约失败");
            return Err(StoreError);
        }

        if let Err(error) = tx.commit() {
            self.write_failed.store(true, Ordering::Relaxed);
            tracing::error!(%error, "提交租约事务失败");
            return Err(StoreError);
        }
        self.write_failed.store(false, Ordering::Relaxed);
        Ok(true)
    }
}

impl LeaseStore for SqliteStore {
    fn get_by_ip(&self, scope: ScopeId, ip: Ipv4Addr) -> Option<Lease> {
        self.try_get_by_ip(scope, ip).ok().flatten()
    }

    fn try_get_by_ip(&self, scope: ScopeId, ip: Ipv4Addr) -> Result<Option<Lease>, StoreError> {
        self.lock()
            .query_row(
                "SELECT * FROM leases WHERE scope_id = ?1 AND ip = ?2",
                params![scope.0 as i64, ip.to_string()],
                Self::row_to_lease,
            )
            .optional()
            .map_err(|error| {
                tracing::error!(%error, "读取地址租约失败");
                StoreError
            })
    }

    fn get_by_client(&self, scope: ScopeId, client: &ClientId) -> Option<Lease> {
        self.try_get_by_client(scope, client).ok().flatten()
    }

    fn try_get_by_client(
        &self,
        scope: ScopeId,
        client: &ClientId,
    ) -> Result<Option<Lease>, StoreError> {
        self.lock()
            .query_row(
                "SELECT * FROM leases WHERE scope_id = ?1 AND client = ?2
                 ORDER BY state != 'declined' DESC, last_seen DESC, rowid DESC LIMIT 1",
                params![scope.0 as i64, client_text(client)],
                Self::row_to_lease,
            )
            .optional()
            .map_err(|error| {
                tracing::error!(%error, "读取客户端租约失败");
                StoreError
            })
    }

    fn insert(&mut self, lease: Lease) {
        let res = self.lock().execute(
            "INSERT INTO leases
                 (scope_id, ip, client, mac, state, expires_at, hostname, vendor_class, created_at, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (scope_id, ip) DO UPDATE SET
                 client = excluded.client,
                 mac = excluded.mac,
                 state = excluded.state,
                 expires_at = excluded.expires_at,
                 hostname = excluded.hostname,
                 vendor_class = excluded.vendor_class,
                 created_at = excluded.created_at,
                 last_seen = excluded.last_seen",
            params![
                lease.scope_id.0 as i64,
                lease.ip.to_string(),
                client_text(&lease.client),
                lease.mac.map(|m| m.to_string()),
                state_text(lease.state),
                lease.expires_at as i64,
                lease.hostname,
                lease.vendor_class,
                lease.created_at as i64,
                lease.last_seen as i64,
            ],
        );
        if let Err(error) = res {
            self.write_failed.store(true, Ordering::Relaxed);
            tracing::error!(%error, "写入租约记录失败");
        }
    }

    /// **一条带条件的原子写** —— 这是整个后端存在的理由。
    ///
    /// 条件全部下推到 SQL 的 `WHERE`：没有现存行、或那行是同一个客户端、
    /// 或它已经过期且不在 DECLINE 隔离期内，才允许覆盖。判断与写入在
    /// 同一条语句里，两个实例并发执行时由数据库串行化，不会同时成功。
    fn try_claim(&mut self, lease: Lease, now: UnixTime) -> Result<bool, StoreError> {
        self.claim_inner(lease, now, Takeover::default())
    }

    fn try_claim_for_reservation(
        &mut self,
        lease: Lease,
        now: UnixTime,
        takeover: Takeover,
    ) -> Result<bool, StoreError> {
        self.claim_inner(lease, now, takeover)
    }

    fn remove(&mut self, scope: ScopeId, ip: Ipv4Addr) -> Option<Lease> {
        let mut conn = self.lock();
        let tx = match conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
            Ok(tx) => tx,
            Err(error) => {
                self.write_failed.store(true, Ordering::Relaxed);
                tracing::error!(%error, "开启删除租约事务失败");
                return None;
            }
        };
        let existed = tx
            .query_row(
                "SELECT * FROM leases WHERE scope_id = ?1 AND ip = ?2",
                params![scope.0 as i64, ip.to_string()],
                Self::row_to_lease,
            )
            .optional()
            .ok()
            .flatten()?;
        if let Err(error) = tx.execute(
            "DELETE FROM leases WHERE scope_id = ?1 AND ip = ?2",
            params![scope.0 as i64, ip.to_string()],
        ) {
            self.write_failed.store(true, Ordering::Relaxed);
            tracing::error!(%error, "删除租约失败");
            return None;
        }
        if let Err(error) = tx.commit() {
            self.write_failed.store(true, Ordering::Relaxed);
            tracing::error!(%error, "提交删除租约事务失败");
            return None;
        }
        Some(existed)
    }

    fn all(&self) -> Vec<Lease> {
        let conn = self.lock();
        let Ok(mut stmt) = conn.prepare("SELECT * FROM leases") else {
            return Vec::new();
        };
        let mut list: Vec<Lease> = stmt
            .query_map([], Self::row_to_lease)
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default();
        list.sort_by_key(|l| (l.scope_id, l.ip));
        list
    }

    fn reap(&mut self, now: UnixTime) -> usize {
        // DECLINE 的记录留到隔离期满（expires_at），到期后连同其他过期租约一并回收
        match self.lock().execute(
            "DELETE FROM leases WHERE expires_at <= ?1",
            params![now as i64],
        ) {
            Ok(n) => n,
            Err(error) => {
                self.write_failed.store(true, Ordering::Relaxed);
                tracing::error!(%error, "回收过期租约失败");
                0
            }
        }
    }

    fn clear_scope(&mut self, scope: ScopeId) -> usize {
        match self.lock().execute(
            "DELETE FROM leases WHERE scope_id = ?1",
            params![scope.0 as i64],
        ) {
            Ok(n) => n,
            Err(error) => {
                self.write_failed.store(true, Ordering::Relaxed);
                tracing::error!(%error, "清空作用域租约失败");
                0
            }
        }
    }
}

impl SqliteStore {
    /// 库里现有多少条租约。启动时报一句，让人知道恢复了什么。
    pub fn count(&self) -> usize {
        self.lock()
            .query_row("SELECT COUNT(*) FROM leases", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0) as usize
    }

    /// 该作用域里此刻还占着地址的条数（与 `Lease::is_active` 一致：仅计 offered / bound）。
    pub fn used_in(&self, scope: ScopeId, now: UnixTime) -> u64 {
        self.lock()
            .query_row(
                "SELECT COUNT(*) FROM leases
                 WHERE scope_id = ?1 AND expires_at > ?2 AND state IN ('offered', 'bound')",
                params![scope.0 as i64, now as i64],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0) as u64
    }

    fn row_to_lease6(row: &rusqlite::Row<'_>) -> rusqlite::Result<lessor_core::dhcp6::Lease6> {
        let ip: String = row.get("ip")?;
        let duid_s: String = row.get("duid")?;
        let state: String = row.get("state")?;
        Ok(lessor_core::dhcp6::Lease6 {
            ip: ip.parse().unwrap_or(Ipv6Addr::UNSPECIFIED),
            prefix_len: row.get::<_, i64>("prefix_len")? as u8,
            duid: duid_s
                .parse()
                .unwrap_or_else(|_| lessor_core::dhcp6::Duid(duid_s.into_bytes())),
            iaid: row.get::<_, i64>("iaid")? as u32,
            scope_id: ScopeId(row.get::<_, i64>("scope_id")? as u32),
            state: parse_state(&state),
            expires_at: row.get::<_, i64>("expires_at")? as UnixTime,
            hostname: row.get("hostname")?,
            created_at: row.get::<_, i64>("created_at")? as UnixTime,
            last_seen: row.get::<_, i64>("last_seen")? as UnixTime,
        })
    }
}

impl lessor_core::dhcp6::LeaseStore6 for SqliteStore {
    fn get_by_ip(&self, scope: ScopeId, ip: Ipv6Addr) -> Option<lessor_core::dhcp6::Lease6> {
        self.lock()
            .query_row(
                "SELECT * FROM leases6 WHERE scope_id = ?1 AND ip = ?2",
                params![scope.0 as i64, ip.to_string()],
                Self::row_to_lease6,
            )
            .optional()
            .ok()
            .flatten()
    }

    fn get_by_client(
        &self,
        scope: ScopeId,
        duid: &lessor_core::dhcp6::Duid,
        iaid: u32,
    ) -> Option<lessor_core::dhcp6::Lease6> {
        self.lock()
            .query_row(
                "SELECT * FROM leases6 WHERE scope_id = ?1 AND duid = ?2 AND iaid = ?3
                 ORDER BY state != 'declined' DESC, last_seen DESC, rowid DESC LIMIT 1",
                params![scope.0 as i64, duid.to_string(), i64::from(iaid)],
                Self::row_to_lease6,
            )
            .optional()
            .ok()
            .flatten()
    }

    fn claim(&mut self, lease: lessor_core::dhcp6::Lease6, now: UnixTime) -> bool {
        let conn = self.lock();
        let changed = conn
            .execute(
                "INSERT INTO leases6
                     (scope_id, ip, prefix_len, duid, iaid, state, expires_at, hostname, created_at, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT (scope_id, ip) DO UPDATE SET
                     prefix_len = excluded.prefix_len,
                     duid = excluded.duid,
                     iaid = excluded.iaid,
                     state = excluded.state,
                     expires_at = excluded.expires_at,
                     hostname = excluded.hostname,
                     created_at = excluded.created_at,
                     last_seen = excluded.last_seen
                 WHERE leases6.expires_at <= ?11
                    OR leases6.state = 'free'
                    OR (leases6.state != 'declined'
                        AND leases6.duid = excluded.duid
                        AND leases6.iaid = excluded.iaid
                        AND NOT (leases6.state = 'bound' AND excluded.state = 'offered'))",
                params![
                    lease.scope_id.0 as i64,
                    lease.ip.to_string(),
                    i64::from(lease.prefix_len),
                    lease.duid.to_string(),
                    i64::from(lease.iaid),
                    state_text(lease.state),
                    lease.expires_at as i64,
                    lease.hostname,
                    lease.created_at as i64,
                    lease.last_seen as i64,
                    now as i64,
                ],
            )
            .unwrap_or(0);
        if changed > 0 {
            return true;
        }
        if lease.state == LeaseState::Offered {
            return conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM leases6 WHERE scope_id = ?1 AND ip = ?2
                         AND state = 'bound' AND expires_at > ?3 AND duid = ?4 AND iaid = ?5)",
                    params![
                        lease.scope_id.0 as i64,
                        lease.ip.to_string(),
                        now as i64,
                        lease.duid.to_string(),
                        i64::from(lease.iaid),
                    ],
                    |r| r.get::<_, bool>(0),
                )
                .unwrap_or(false);
        }
        false
    }

    fn remove(&mut self, scope: ScopeId, ip: Ipv6Addr) -> Option<lessor_core::dhcp6::Lease6> {
        let existed = lessor_core::dhcp6::LeaseStore6::get_by_ip(self, scope, ip)?;
        let _ = self.lock().execute(
            "DELETE FROM leases6 WHERE scope_id = ?1 AND ip = ?2",
            params![scope.0 as i64, ip.to_string()],
        );
        Some(existed)
    }

    fn all(&self) -> Vec<lessor_core::dhcp6::Lease6> {
        let conn = self.lock();
        let Ok(mut stmt) = conn.prepare("SELECT * FROM leases6") else {
            return Vec::new();
        };
        let mut list: Vec<lessor_core::dhcp6::Lease6> = stmt
            .query_map([], Self::row_to_lease6)
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default();
        list.sort_by_key(|l| (l.scope_id, l.ip));
        list
    }

    fn reap(&mut self, now: UnixTime) -> usize {
        self.lock()
            .execute(
                "DELETE FROM leases6 WHERE expires_at <= ?1",
                params![now as i64],
            )
            .unwrap_or(0)
    }

    fn clear_scope(&mut self, scope: ScopeId) -> usize {
        self.lock()
            .execute(
                "DELETE FROM leases6 WHERE scope_id = ?1",
                params![scope.0 as i64],
            )
            .unwrap_or(0)
    }

    fn used_in(&self, scope: ScopeId, now: UnixTime) -> u64 {
        self.lock()
            .query_row(
                "SELECT COUNT(*) FROM leases6
                 WHERE scope_id = ?1 AND expires_at > ?2 AND state IN ('offered', 'bound')",
                params![scope.0 as i64, now as i64],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0) as u64
    }
}

#[cfg(test)]
mod readiness_tests {
    use super::*;

    #[test]
    fn probe_reports_write_failure_and_recovers_without_changing_leases() {
        let db = SqliteStore::open(Path::new(":memory:")).unwrap();
        assert!(db.check_writable());
        db.lock().pragma_update(None, "query_only", true).unwrap();
        // A failed claim must bypass the previous successful probe.
        db.write_failed.store(true, Ordering::Relaxed);
        assert!(!db.check_writable());
        db.lock().pragma_update(None, "query_only", false).unwrap();
        *db.last_probe.lock().unwrap() = None;
        assert!(db.check_writable());
        assert_eq!(db.count(), 0);
    }

    #[test]
    fn opt61_client_id_and_hardware_mac_roundtrip_in_sqlite() {
        let mut db = SqliteStore::open(Path::new(":memory:")).unwrap();
        let mac = MacAddr([0x9c, 0x6b, 0x00, 0xb5, 0xfe, 0x9b]);
        let opt61 = vec![
            0xff, 0xb6, 0x22, 0x0f, 0xeb, 0x00, 0x02, 0x00, 0x00, 0xab, 0x11,
        ];
        let lease = Lease {
            ip: Ipv4Addr::new(10, 2, 10, 5),
            client: ClientId::Opt61(opt61.clone()),
            mac: Some(mac),
            scope_id: ScopeId(1),
            state: LeaseState::Bound,
            expires_at: 4000,
            hostname: Some("asrr".into()),
            vendor_class: None,
            created_at: 100,
            last_seen: 200,
        };
        assert!(db.try_claim(lease.clone(), 200).unwrap());
        let loaded = db.get_by_ip(ScopeId(1), lease.ip).unwrap();
        assert_eq!(loaded.client, ClientId::Opt61(opt61));
        assert_eq!(loaded.mac, Some(mac));
        assert_eq!(db.get_by_client(ScopeId(1), &loaded.client), Some(loaded));
    }

    #[test]
    fn opens_legacy_database_without_mac_column() {
        let dir = std::env::temp_dir().join(format!(
            "lessor-legacy-mac-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());
        let path = dir.join("legacy.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE leases (
                     scope_id     INTEGER NOT NULL,
                     ip           TEXT    NOT NULL,
                     client       TEXT    NOT NULL,
                     state        TEXT    NOT NULL,
                     expires_at   INTEGER NOT NULL,
                     hostname     TEXT,
                     vendor_class TEXT,
                     created_at   INTEGER NOT NULL,
                     last_seen    INTEGER NOT NULL,
                     PRIMARY KEY (scope_id, ip)
                 );
                 INSERT INTO leases VALUES
                     (1, '10.2.10.3', '9c:6b:00:b5:fe:9b', 'bound', 4000, 'asrr', NULL, 100, 200);",
            )
            .unwrap();
        }
        let store = SqliteStore::open(&path).unwrap();
        let loaded = store
            .get_by_ip(ScopeId(1), Ipv4Addr::new(10, 2, 10, 3))
            .unwrap();
        assert_eq!(
            loaded.mac,
            Some(MacAddr([0x9c, 0x6b, 0x00, 0xb5, 0xfe, 0x9b]))
        );
    }

    #[test]
    fn dhcp6_ia_na_and_ia_pd_leases_persist_in_sqlite() {
        use lessor_core::dhcp6::{Duid, Lease6, LeaseStore6};
        let mut db = SqliteStore::open(Path::new(":memory:")).unwrap();
        let duid: Duid = "00030001aabbccddeeff".parse().unwrap();
        let l_na = Lease6 {
            ip: "2001:db8:1::10".parse().unwrap(),
            prefix_len: 128,
            duid: duid.clone(),
            iaid: 1,
            scope_id: ScopeId(1),
            state: LeaseState::Bound,
            expires_at: 5000,
            hostname: Some("v6-node".into()),
            created_at: 1000,
            last_seen: 1000,
        };
        let l_pd = Lease6 {
            ip: "2001:db8:200::".parse().unwrap(),
            prefix_len: 56,
            duid: duid.clone(),
            iaid: 2,
            scope_id: ScopeId(1),
            state: LeaseState::Bound,
            expires_at: 5000,
            hostname: None,
            created_at: 1000,
            last_seen: 1000,
        };
        assert!(LeaseStore6::claim(&mut db, l_na.clone(), 1000));
        assert!(LeaseStore6::claim(&mut db, l_pd.clone(), 1000));
        assert_eq!(LeaseStore6::used_in(&db, ScopeId(1), 1000), 2);
        assert_eq!(LeaseStore6::get_by_ip(&db, ScopeId(1), l_na.ip), Some(l_na));
        assert_eq!(
            LeaseStore6::get_by_client(&db, ScopeId(1), &duid, 2),
            Some(l_pd)
        );
        assert_eq!(LeaseStore6::reap(&mut db, 5000), 2);
        assert!(LeaseStore6::all(&db).is_empty());
    }
}
