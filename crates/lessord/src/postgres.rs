//! PostgreSQL 共享租约存储（企业常驻多实例 HA）。
//!
//! 多个无状态 `lessord` 实例共享同一套 PostgreSQL 租约库：
//! - **写透，不做进程内租约缓存**；
//! - **`try_claim` / `try_claim_for_reservation` 全部下推到单条条件 `INSERT ... ON CONFLICT ... DO UPDATE ... WHERE ...` 事务**，
//!   由 PostgreSQL 行锁串行化多实例并发竞争；
//! - **Fail-stop**：数据库失联或写入失败时返回 `Err(StoreError)`，核心层以
//!   `DropReason::StorageUnavailable` 静默丢包（绝不盲发冲突 IP），`/readyz` 翻红 503；
//! - 内部用独立后台线程持有单线程 tokio runtime 与 `tokio_postgres::Client`，
//!   因此无论调用方在同步测试还是 `#[tokio::main]` 异步上下文内调用 `LeaseStore`
//!   都不会发生嵌套 runtime panic。

use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use lessor_core::lease::{Lease, LeaseState, UnixTime};
use lessor_core::store::{StoreError, Takeover};
use lessor_core::{ClientId, LeaseStore, MacAddr, ScopeId};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use tokio_postgres::{Client, Row};
use tokio_postgres_rustls::MakeRustlsConnect;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS leases (
    scope_id     BIGINT NOT NULL,
    ip           TEXT   NOT NULL,
    client       TEXT   NOT NULL,
    mac          TEXT,
    state        TEXT   NOT NULL,
    expires_at   BIGINT NOT NULL,
    hostname     TEXT,
    vendor_class TEXT,
    created_at   BIGINT NOT NULL,
    last_seen    BIGINT NOT NULL,
    PRIMARY KEY (scope_id, ip)
);
CREATE INDEX IF NOT EXISTS leases_by_client ON leases (scope_id, client);
CREATE INDEX IF NOT EXISTS leases_by_mac    ON leases (scope_id, mac);
CREATE TABLE IF NOT EXISTS leases6 (
    scope_id     BIGINT NOT NULL,
    ip           TEXT   NOT NULL,
    prefix_len   SMALLINT NOT NULL DEFAULT 128,
    duid         TEXT   NOT NULL,
    iaid         BIGINT NOT NULL,
    state        TEXT   NOT NULL,
    expires_at   BIGINT NOT NULL,
    hostname     TEXT,
    created_at   BIGINT NOT NULL,
    last_seen    BIGINT NOT NULL,
    PRIMARY KEY (scope_id, ip)
);
CREATE INDEX IF NOT EXISTS leases6_by_client ON leases6 (scope_id, duid, iaid);
CREATE TABLE IF NOT EXISTS lessor_write_probe (
    id    INTEGER PRIMARY KEY CHECK (id = 1),
    value INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS lessor_config (
    id          INTEGER PRIMARY KEY CHECK (id = 1),
    version     BIGINT NOT NULL,
    config_json TEXT   NOT NULL,
    updated_at  BIGINT NOT NULL
);
";

enum PgCommand {
    GetByIp {
        scope: ScopeId,
        ip: Ipv4Addr,
        reply: mpsc::Sender<Result<Option<Lease>, StoreError>>,
    },
    GetByClient {
        scope: ScopeId,
        client: ClientId,
        reply: mpsc::Sender<Result<Option<Lease>, StoreError>>,
    },
    Insert {
        lease: Lease,
        reply: mpsc::Sender<Result<(), StoreError>>,
    },
    Claim {
        lease: Lease,
        now: UnixTime,
        takeover: Takeover,
        reply: mpsc::Sender<Result<bool, StoreError>>,
    },
    Remove {
        scope: ScopeId,
        ip: Ipv4Addr,
        reply: mpsc::Sender<Result<Option<Lease>, StoreError>>,
    },
    All {
        reply: mpsc::Sender<Result<Vec<Lease>, StoreError>>,
    },
    Reap {
        now: UnixTime,
        reply: mpsc::Sender<Result<usize, StoreError>>,
    },
    ClearScope {
        scope: ScopeId,
        reply: mpsc::Sender<Result<usize, StoreError>>,
    },
    Count {
        reply: mpsc::Sender<Result<usize, StoreError>>,
    },
    UsedIn {
        scope: ScopeId,
        now: UnixTime,
        reply: mpsc::Sender<Result<u64, StoreError>>,
    },
    CheckWritable {
        reply: mpsc::Sender<bool>,
    },
    Get6ByIp {
        scope: ScopeId,
        ip: Ipv6Addr,
        reply: mpsc::Sender<Result<Option<lessor_core::dhcp6::Lease6>, StoreError>>,
    },
    Get6ByClient {
        scope: ScopeId,
        duid: lessor_core::dhcp6::Duid,
        iaid: u32,
        reply: mpsc::Sender<Result<Option<lessor_core::dhcp6::Lease6>, StoreError>>,
    },
    Claim6 {
        lease: lessor_core::dhcp6::Lease6,
        now: UnixTime,
        reply: mpsc::Sender<Result<bool, StoreError>>,
    },
    Remove6 {
        scope: ScopeId,
        ip: Ipv6Addr,
        reply: mpsc::Sender<Result<Option<lessor_core::dhcp6::Lease6>, StoreError>>,
    },
    All6 {
        reply: mpsc::Sender<Result<Vec<lessor_core::dhcp6::Lease6>, StoreError>>,
    },
    Reap6 {
        now: UnixTime,
        reply: mpsc::Sender<Result<usize, StoreError>>,
    },
    ClearScope6 {
        scope: ScopeId,
        reply: mpsc::Sender<Result<usize, StoreError>>,
    },
    UsedIn6 {
        scope: ScopeId,
        now: UnixTime,
        reply: mpsc::Sender<Result<u64, StoreError>>,
    },
    LoadConfig {
        reply: mpsc::Sender<Result<Option<(u64, String)>, StoreError>>,
    },
    SaveConfig {
        config_json: String,
        updated_at: UnixTime,
        reply: mpsc::Sender<Result<u64, StoreError>>,
    },
    ConfigVersion {
        reply: mpsc::Sender<Result<Option<u64>, StoreError>>,
    },
}

/// 多实例共享的 PostgreSQL 租约存储句柄（可廉价克隆、跨线程安全）。
#[derive(Clone)]
pub struct PostgresStore {
    tx: Arc<Mutex<mpsc::Sender<PgCommand>>>,
    write_failed: Arc<AtomicBool>,
    last_probe: Arc<Mutex<Option<(Instant, bool)>>>,
}

impl PostgresStore {
    /// 连接 PostgreSQL（支持 `sslmode=disable|prefer|require`）并初始化表结构。
    ///
    /// 连接失败或表结构初始化失败时立刻报错退出，不静默降级到内存。
    #[cfg(test)]
    pub fn connect(dsn: &str) -> Result<Self> {
        Self::connect_with_ca(dsn, None)
    }

    /// 连接 PostgreSQL，支持 `sslmode=disable|prefer|require` 及可选自签名 CA 证书（PEM）。
    pub fn connect_with_ca(dsn: &str, ca_cert: Option<&Path>) -> Result<Self> {
        let dsn_owned = dsn.trim().to_owned();
        if dsn_owned.is_empty() {
            anyhow::bail!("PostgreSQL 连接串不能为空");
        }
        // 先校验语法，免得把错误埋到后台线程里。
        let _parsed: tokio_postgres::Config =
            dsn_owned.parse().context("PostgreSQL 连接串格式不合法")?;
        let tls_config = build_tls_config(ca_cert)?;

        let (cmd_tx, cmd_rx) = mpsc::channel::<PgCommand>();
        let (init_tx, init_rx) = mpsc::channel::<Result<()>>();
        let write_failed = Arc::new(AtomicBool::new(false));
        let wf_worker = write_failed.clone();

        std::thread::Builder::new()
            .name("lessor-pg".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = init_tx.send(Err(anyhow!("无法创建 PostgreSQL 运行时：{e}")));
                        return;
                    }
                };
                rt.block_on(async move {
                    let initial = match connect_and_init(&dsn_owned, &tls_config).await {
                        Ok(client) => {
                            let _ = init_tx.send(Ok(()));
                            Some(client)
                        }
                        Err(e) => {
                            let _ = init_tx.send(Err(e));
                            return;
                        }
                    };
                    worker_loop(dsn_owned, tls_config, initial, cmd_rx, wf_worker).await;
                });
            })
            .context("无法启动 PostgreSQL 租约存储线程")?;

        init_rx
            .recv()
            .context("PostgreSQL 租约存储线程异常退出")??;

        Ok(Self {
            tx: Arc::new(Mutex::new(cmd_tx)),
            write_failed,
            last_probe: Arc::new(Mutex::new(None)),
        })
    }

    /// 读取共享配置快照（版本号 + JSON）。库中尚未存配置时返回 `Ok(None)`。
    pub fn load_shared_config(&self) -> Result<Option<(u64, String)>, StoreError> {
        self.send_cmd(|reply| PgCommand::LoadConfig { reply })
            .unwrap_or(Err(StoreError))
    }

    /// 写入共享配置并递增版本号，同时发出 `pg_notify('lessor_config_changed', ...)`。
    pub fn save_shared_config(
        &self,
        config_json: String,
        updated_at: UnixTime,
    ) -> Result<u64, StoreError> {
        self.send_cmd(|reply| PgCommand::SaveConfig {
            config_json,
            updated_at,
            reply,
        })
        .unwrap_or(Err(StoreError))
    }

    /// 查询当前共享配置版本号（单行主键查询，供后台轮询检测变更）。
    pub fn shared_config_version(&self) -> Result<Option<u64>, StoreError> {
        self.send_cmd(|reply| PgCommand::ConfigVersion { reply })
            .unwrap_or(Err(StoreError))
    }

    fn send_cmd<T>(&self, make: impl FnOnce(mpsc::Sender<T>) -> PgCommand) -> Option<T> {
        let (reply_tx, reply_rx) = mpsc::channel();
        let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        if tx.send(make(reply_tx)).is_err() {
            self.write_failed.store(true, Ordering::Relaxed);
            return None;
        }
        drop(tx);
        reply_rx.recv().ok()
    }

    /// 写入健康探针：写一条单行心跳确认主库仍可提交事务。
    pub fn check_writable(&self) -> bool {
        let mut last = self.last_probe.lock().unwrap_or_else(|e| e.into_inner());
        let failed = self.write_failed.load(Ordering::Relaxed);
        if let Some((when, writable)) = *last
            && when.elapsed() < Duration::from_secs(5)
            && !(writable && failed)
        {
            return writable;
        }
        let writable = self
            .send_cmd(|reply| PgCommand::CheckWritable { reply })
            .unwrap_or(false);
        self.write_failed.store(!writable, Ordering::Relaxed);
        *last = Some((Instant::now(), writable));
        writable
    }

    pub fn count(&self) -> usize {
        self.send_cmd(|reply| PgCommand::Count { reply })
            .and_then(Result::ok)
            .unwrap_or(0)
    }

    pub fn used_in(&self, scope: ScopeId, now: UnixTime) -> u64 {
        self.send_cmd(|reply| PgCommand::UsedIn { scope, now, reply })
            .and_then(Result::ok)
            .unwrap_or(0)
    }
}

/// 隐藏 DSN 中的密码用于日志输出，避免在日志里泄露凭据。
pub fn redact_dsn(dsn: &str) -> String {
    // 1. URL 形式：postgres://user:pass@host:5432/db
    if let Some(scheme_end) = dsn.find("://") {
        let after_scheme = &dsn[scheme_end + 3..];
        if let Some(at_pos) = after_scheme.find('@') {
            let userinfo = &after_scheme[..at_pos];
            if let Some(colon) = userinfo.find(':') {
                return format!(
                    "{}{}:***@{}",
                    &dsn[..scheme_end + 3],
                    &userinfo[..colon],
                    &after_scheme[at_pos + 1..]
                );
            }
        }
        return dsn.to_owned();
    }
    // 2. key=value 形式：host=... password=...
    dsn.split_whitespace()
        .map(|part| {
            if let Some((k, _)) = part.split_once('=')
                && k.eq_ignore_ascii_case("password")
            {
                format!("{k}=***")
            } else {
                part.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn build_tls_config(ca_cert: Option<&Path>) -> Result<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = ca_cert {
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(path)
            .with_context(|| format!("无法读取 PostgreSQL CA 证书 {}", path.display()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .with_context(|| format!("解析 PostgreSQL CA 证书 {} 失败", path.display()))?;
        if certs.is_empty() {
            anyhow::bail!(
                "PostgreSQL CA 证书文件 {} 不包含有效 PEM 证书",
                path.display()
            );
        }
        for cert in certs {
            roots
                .add(cert)
                .context("加载 PostgreSQL CA 证书到信任库失败")?;
        }
    }
    #[expect(deprecated)] // rustls 0.23 在不引入 aws-lc-rs C 依赖时使用已有的 ring provider
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("初始化 rustls 协议版本失败")?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

async fn connect_raw(dsn: &str, tls_config: &rustls::ClientConfig) -> Result<Client> {
    let tls = MakeRustlsConnect::new(tls_config.clone());
    let (client, connection) =
        tokio::time::timeout(CONNECT_TIMEOUT, tokio_postgres::connect(dsn, tls))
            .await
            .context("连接 PostgreSQL 超时")?
            .context("连接 PostgreSQL 失败")?;
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            tracing::warn!(%error, "PostgreSQL 连接断开");
        }
    });
    Ok(client)
}

async fn connect_and_init(dsn: &str, tls_config: &rustls::ClientConfig) -> Result<Client> {
    let client = connect_raw(dsn, tls_config).await?;
    tokio::time::timeout(QUERY_TIMEOUT, client.batch_execute(SCHEMA_SQL))
        .await
        .context("初始化 PostgreSQL 租约表超时")?
        .context("初始化 PostgreSQL 租约表结构失败")?;
    Ok(client)
}

async fn ensure_client<'a>(
    dsn: &str,
    tls_config: &rustls::ClientConfig,
    slot: &'a mut Option<Client>,
) -> Result<&'a mut Client, StoreError> {
    if slot.as_ref().is_some_and(|c| c.is_closed()) {
        *slot = None;
    }
    if slot.is_none() {
        match connect_raw(dsn, tls_config).await {
            Ok(client) => *slot = Some(client),
            Err(error) => {
                tracing::error!(error = %format!("{error:#}"), "重连 PostgreSQL 租约库失败");
                return Err(StoreError);
            }
        }
    }
    slot.as_mut().ok_or(StoreError)
}

async fn worker_loop(
    dsn: String,
    tls_config: rustls::ClientConfig,
    mut client: Option<Client>,
    rx: mpsc::Receiver<PgCommand>,
    write_failed: Arc<AtomicBool>,
) {
    let tls = &tls_config;
    while let Ok(cmd) = rx.recv() {
        match cmd {
            PgCommand::GetByIp { scope, ip, reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_get_by_ip(c, scope, ip).await,
                    Err(e) => Err(e),
                };
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::GetByClient {
                scope,
                client: cid,
                reply,
            } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_get_by_client(c, scope, &cid).await,
                    Err(e) => Err(e),
                };
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::Insert { lease, reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_insert(c, &lease).await,
                    Err(e) => Err(e),
                };
                write_failed.store(res.is_err(), Ordering::Relaxed);
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::Claim {
                lease,
                now,
                takeover,
                reply,
            } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_claim(c, &lease, now, takeover).await,
                    Err(e) => Err(e),
                };
                write_failed.store(res.is_err(), Ordering::Relaxed);
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::Remove { scope, ip, reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_remove(c, scope, ip).await,
                    Err(e) => Err(e),
                };
                write_failed.store(res.is_err(), Ordering::Relaxed);
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::All { reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_all(c).await,
                    Err(e) => Err(e),
                };
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::Reap { now, reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_reap(c, now).await,
                    Err(e) => Err(e),
                };
                write_failed.store(res.is_err(), Ordering::Relaxed);
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::ClearScope { scope, reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_clear_scope(c, scope).await,
                    Err(e) => Err(e),
                };
                write_failed.store(res.is_err(), Ordering::Relaxed);
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::Count { reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_count(c).await,
                    Err(e) => Err(e),
                };
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::UsedIn { scope, now, reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_used_in(c, scope, now).await,
                    Err(e) => Err(e),
                };
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::CheckWritable { reply } => {
                let ok = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_check_writable(c).await,
                    Err(_) => false,
                };
                write_failed.store(!ok, Ordering::Relaxed);
                if !ok && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(ok);
            }
            PgCommand::Get6ByIp { scope, ip, reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_get6_by_ip(c, scope, ip).await,
                    Err(e) => Err(e),
                };
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::Get6ByClient {
                scope,
                duid,
                iaid,
                reply,
            } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_get6_by_client(c, scope, &duid, iaid).await,
                    Err(e) => Err(e),
                };
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::Claim6 { lease, now, reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_claim6(c, &lease, now).await,
                    Err(e) => Err(e),
                };
                write_failed.store(res.is_err(), Ordering::Relaxed);
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::Remove6 { scope, ip, reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_remove6(c, scope, ip).await,
                    Err(e) => Err(e),
                };
                write_failed.store(res.is_err(), Ordering::Relaxed);
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::All6 { reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_all6(c).await,
                    Err(e) => Err(e),
                };
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::Reap6 { now, reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_reap6(c, now).await,
                    Err(e) => Err(e),
                };
                write_failed.store(res.is_err(), Ordering::Relaxed);
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::ClearScope6 { scope, reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_clear_scope6(c, scope).await,
                    Err(e) => Err(e),
                };
                write_failed.store(res.is_err(), Ordering::Relaxed);
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::UsedIn6 { scope, now, reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_used_in6(c, scope, now).await,
                    Err(e) => Err(e),
                };
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::LoadConfig { reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_load_config(c).await,
                    Err(e) => Err(e),
                };
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::SaveConfig {
                config_json,
                updated_at,
                reply,
            } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_save_config(c, &config_json, updated_at).await,
                    Err(e) => Err(e),
                };
                write_failed.store(res.is_err(), Ordering::Relaxed);
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
            PgCommand::ConfigVersion { reply } => {
                let res = match ensure_client(&dsn, tls, &mut client).await {
                    Ok(c) => pg_config_version(c).await,
                    Err(e) => Err(e),
                };
                if res.is_err() && client.as_ref().is_some_and(|c| c.is_closed()) {
                    client = None;
                }
                let _ = reply.send(res);
            }
        }
    }
}

fn client_text(c: &ClientId) -> String {
    c.to_string()
}

fn parse_client(s: &str) -> ClientId {
    s.parse()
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

fn row_to_lease(row: &Row) -> Lease {
    let scope_id: i64 = row.get("scope_id");
    let ip: String = row.get("ip");
    let client: String = row.get("client");
    let parsed_client = parse_client(&client);
    let mac: Option<String> = row.get("mac");
    let parsed_mac =
        mac.as_deref()
            .and_then(|s| s.parse::<MacAddr>().ok())
            .or(match &parsed_client {
                ClientId::Mac(m) => Some(*m),
                _ => None,
            });
    let state: String = row.get("state");
    let expires_at: i64 = row.get("expires_at");
    let hostname: Option<String> = row.get("hostname");
    let vendor_class: Option<String> = row.get("vendor_class");
    let created_at: i64 = row.get("created_at");
    let last_seen: i64 = row.get("last_seen");
    Lease {
        ip: ip.parse().unwrap_or(Ipv4Addr::UNSPECIFIED),
        client: parsed_client,
        mac: parsed_mac,
        scope_id: ScopeId(scope_id as u32),
        state: parse_state(&state),
        expires_at: expires_at as UnixTime,
        hostname,
        vendor_class,
        created_at: created_at as UnixTime,
        last_seen: last_seen as UnixTime,
    }
}

async fn pg_get_by_ip(
    client: &Client,
    scope: ScopeId,
    ip: Ipv4Addr,
) -> Result<Option<Lease>, StoreError> {
    let row = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.query_opt(
            "SELECT scope_id, ip, client, mac, state, expires_at, hostname, vendor_class, created_at, last_seen
             FROM leases WHERE scope_id = $1 AND ip = $2",
            &[&(i64::from(scope.0)), &ip.to_string()],
        ),
    )
    .await
    .map_err(|_| {
        tracing::error!("PostgreSQL 读取地址租约超时");
        StoreError
    })?
    .map_err(|error| {
        tracing::error!(%error, "PostgreSQL 读取地址租约失败");
        StoreError
    })?;
    Ok(row.as_ref().map(row_to_lease))
}

async fn pg_get_by_client(
    client: &Client,
    scope: ScopeId,
    cid: &ClientId,
) -> Result<Option<Lease>, StoreError> {
    let row = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.query_opt(
            "SELECT scope_id, ip, client, mac, state, expires_at, hostname, vendor_class, created_at, last_seen
             FROM leases WHERE scope_id = $1 AND client = $2
             ORDER BY (state != 'declined') DESC, last_seen DESC, ip ASC
             LIMIT 1",
            &[&(i64::from(scope.0)), &client_text(cid)],
        ),
    )
    .await
    .map_err(|_| {
        tracing::error!("PostgreSQL 读取客户端租约超时");
        StoreError
    })?
    .map_err(|error| {
        tracing::error!(%error, "PostgreSQL 读取客户端租约失败");
        StoreError
    })?;
    Ok(row.as_ref().map(row_to_lease))
}

async fn pg_insert(client: &Client, lease: &Lease) -> Result<(), StoreError> {
    let scope_id = i64::from(lease.scope_id.0);
    let ip_str = lease.ip.to_string();
    let cid = client_text(&lease.client);
    let mac = lease.mac.map(|m| m.to_string());
    let state = state_text(lease.state);
    let expires_at = lease.expires_at as i64;
    let created_at = lease.created_at as i64;
    let last_seen = lease.last_seen as i64;
    tokio::time::timeout(
        QUERY_TIMEOUT,
        client.execute(
            "INSERT INTO leases
                 (scope_id, ip, client, mac, state, expires_at, hostname, vendor_class, created_at, last_seen)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (scope_id, ip) DO UPDATE SET
                 client = EXCLUDED.client,
                 mac = EXCLUDED.mac,
                 state = EXCLUDED.state,
                 expires_at = EXCLUDED.expires_at,
                 hostname = EXCLUDED.hostname,
                 vendor_class = EXCLUDED.vendor_class,
                 created_at = EXCLUDED.created_at,
                 last_seen = EXCLUDED.last_seen",
            &[
                &scope_id,
                &ip_str,
                &cid,
                &mac,
                &state,
                &expires_at,
                &lease.hostname,
                &lease.vendor_class,
                &created_at,
                &last_seen,
            ],
        ),
    )
    .await
    .map_err(|_| {
        tracing::error!("PostgreSQL 写入租约超时");
        StoreError
    })?
    .map_err(|error| {
        tracing::error!(%error, "PostgreSQL 写入租约失败");
        StoreError
    })?;
    Ok(())
}

async fn pg_claim(
    client: &mut Client,
    lease: &Lease,
    now: UnixTime,
    takeover: Takeover,
) -> Result<bool, StoreError> {
    let scope_id = i64::from(lease.scope_id.0);
    let ip_str = lease.ip.to_string();
    let cid = client_text(&lease.client);
    let mac = lease.mac.map(|m| m.to_string());
    let mac_filter = takeover.mac.filter(|m| !m.is_zero()).map(|m| m.to_string());
    let port_takeover = takeover.port;
    let state = state_text(lease.state);
    let expires_at = lease.expires_at as i64;
    let created_at = lease.created_at as i64;
    let last_seen = lease.last_seen as i64;
    let now_i64 = now as i64;

    let tx = tokio::time::timeout(QUERY_TIMEOUT, client.transaction())
        .await
        .map_err(|_| {
            tracing::error!("PostgreSQL 开启租约事务超时");
            StoreError
        })?
        .map_err(|error| {
            tracing::error!(%error, "PostgreSQL 开启租约事务失败");
            StoreError
        })?;

    let changed = tokio::time::timeout(
        QUERY_TIMEOUT,
        tx.execute(
            "INSERT INTO leases
                 (scope_id, ip, client, mac, state, expires_at, hostname, vendor_class, created_at, last_seen)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (scope_id, ip) DO UPDATE SET
                 client = EXCLUDED.client,
                 mac = EXCLUDED.mac,
                 state = EXCLUDED.state,
                 expires_at = EXCLUDED.expires_at,
                 hostname = EXCLUDED.hostname,
                 vendor_class = EXCLUDED.vendor_class,
                 created_at = EXCLUDED.created_at,
                 last_seen = EXCLUDED.last_seen
             WHERE leases.expires_at <= $11
                OR leases.state = 'free'
                OR (leases.state != 'declined'
                    AND (leases.client = EXCLUDED.client
                         OR ($12::TEXT IS NOT NULL AND (COALESCE(leases.mac, '') = $12 OR leases.client = $12))
                         OR $13::BOOL)
                    AND NOT (
                        (leases.client = EXCLUDED.client
                         OR ($12::TEXT IS NOT NULL AND (COALESCE(leases.mac, '') = $12 OR leases.client = $12)))
                        AND leases.state = 'bound'
                        AND EXCLUDED.state = 'offered'
                    ))",
            &[
                &scope_id,
                &ip_str,
                &cid,
                &mac,
                &state,
                &expires_at,
                &lease.hostname,
                &lease.vendor_class,
                &created_at,
                &last_seen,
                &now_i64,
                &mac_filter,
                &port_takeover,
            ],
        ),
    )
    .await
    .map_err(|_| {
        tracing::error!("PostgreSQL 原子占租超时");
        StoreError
    })?
    .map_err(|error| {
        tracing::error!(%error, "PostgreSQL 原子占租失败");
        StoreError
    })?;

    if changed == 0 {
        if lease.state != LeaseState::Offered {
            return Ok(false);
        }
        let row = tokio::time::timeout(
            QUERY_TIMEOUT,
            tx.query_one(
                "SELECT EXISTS(SELECT 1 FROM leases WHERE scope_id = $1 AND ip = $2
                     AND state = 'bound' AND expires_at > $4
                     AND (client = $3 OR ($5::TEXT IS NOT NULL AND (mac = $5 OR client = $5))))",
                &[&scope_id, &ip_str, &cid, &now_i64, &mac_filter],
            ),
        )
        .await
        .map_err(|_| {
            tracing::error!("PostgreSQL 确认已有绑定超时");
            StoreError
        })?
        .map_err(|error| {
            tracing::error!(%error, "PostgreSQL 确认已有绑定失败");
            StoreError
        })?;
        let exists: bool = row.get(0);
        if !exists {
            return Ok(false);
        }
    }

    let delete_res = if lease.state == LeaseState::Bound {
        tokio::time::timeout(
            QUERY_TIMEOUT,
            tx.execute(
                "DELETE FROM leases
                 WHERE scope_id = $1 AND ip != $2 AND state != 'declined'
                   AND (client = $3 OR ($4::TEXT IS NOT NULL AND (mac = $4 OR client = $4)))",
                &[&scope_id, &ip_str, &cid, &mac_filter],
            ),
        )
        .await
    } else {
        tokio::time::timeout(
            QUERY_TIMEOUT,
            tx.execute(
                "DELETE FROM leases
                 WHERE scope_id = $1 AND ip != $2 AND state != 'declined'
                   AND (state != 'bound' OR expires_at <= $5)
                   AND (client = $3 OR ($4::TEXT IS NOT NULL AND (mac = $4 OR client = $4)))",
                &[&scope_id, &ip_str, &cid, &mac_filter, &now_i64],
            ),
        )
        .await
    };
    delete_res
        .map_err(|_| {
            tracing::error!("PostgreSQL 清理同客户端旧租约超时");
            StoreError
        })?
        .map_err(|error| {
            tracing::error!(%error, "PostgreSQL 清理同客户端旧租约失败");
            StoreError
        })?;

    tokio::time::timeout(QUERY_TIMEOUT, tx.commit())
        .await
        .map_err(|_| {
            tracing::error!("PostgreSQL 提交租约事务超时");
            StoreError
        })?
        .map_err(|error| {
            tracing::error!(%error, "PostgreSQL 提交租约事务失败");
            StoreError
        })?;
    Ok(true)
}

async fn pg_remove(
    client: &Client,
    scope: ScopeId,
    ip: Ipv4Addr,
) -> Result<Option<Lease>, StoreError> {
    let row = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.query_opt(
            "DELETE FROM leases WHERE scope_id = $1 AND ip = $2
             RETURNING scope_id, ip, client, mac, state, expires_at, hostname, vendor_class, created_at, last_seen",
            &[&(i64::from(scope.0)), &ip.to_string()],
        ),
    )
    .await
    .map_err(|_| {
        tracing::error!("PostgreSQL 删除租约超时");
        StoreError
    })?
    .map_err(|error| {
        tracing::error!(%error, "PostgreSQL 删除租约失败");
        StoreError
    })?;
    Ok(row.as_ref().map(row_to_lease))
}

async fn pg_all(client: &Client) -> Result<Vec<Lease>, StoreError> {
    let rows = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.query(
            "SELECT scope_id, ip, client, mac, state, expires_at, hostname, vendor_class, created_at, last_seen
             FROM leases",
            &[],
        ),
    )
    .await
    .map_err(|_| {
        tracing::error!("PostgreSQL 列举租约超时");
        StoreError
    })?
    .map_err(|error| {
        tracing::error!(%error, "PostgreSQL 列举租约失败");
        StoreError
    })?;
    let mut list: Vec<Lease> = rows.iter().map(row_to_lease).collect();
    list.sort_by_key(|l| (l.scope_id, l.ip));
    Ok(list)
}

async fn pg_reap(client: &Client, now: UnixTime) -> Result<usize, StoreError> {
    let n = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.execute(
            "DELETE FROM leases WHERE expires_at <= $1",
            &[&(now as i64)],
        ),
    )
    .await
    .map_err(|_| {
        tracing::error!("PostgreSQL 回收过期租约超时");
        StoreError
    })?
    .map_err(|error| {
        tracing::error!(%error, "PostgreSQL 回收过期租约失败");
        StoreError
    })?;
    Ok(n as usize)
}

async fn pg_clear_scope(client: &Client, scope: ScopeId) -> Result<usize, StoreError> {
    let n = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.execute(
            "DELETE FROM leases WHERE scope_id = $1",
            &[&(i64::from(scope.0))],
        ),
    )
    .await
    .map_err(|_| {
        tracing::error!("PostgreSQL 清空作用域租约超时");
        StoreError
    })?
    .map_err(|error| {
        tracing::error!(%error, "PostgreSQL 清空作用域租约失败");
        StoreError
    })?;
    Ok(n as usize)
}

async fn pg_count(client: &Client) -> Result<usize, StoreError> {
    let row = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.query_one("SELECT COUNT(*) FROM leases", &[]),
    )
    .await
    .map_err(|_| StoreError)?
    .map_err(|_| StoreError)?;
    Ok(row.get::<_, i64>(0) as usize)
}

async fn pg_used_in(client: &Client, scope: ScopeId, now: UnixTime) -> Result<u64, StoreError> {
    let row = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.query_one(
            "SELECT COUNT(*) FROM leases
             WHERE scope_id = $1 AND expires_at > $2 AND state IN ('offered', 'bound')",
            &[&(i64::from(scope.0)), &(now as i64)],
        ),
    )
    .await
    .map_err(|_| StoreError)?
    .map_err(|_| StoreError)?;
    Ok(row.get::<_, i64>(0) as u64)
}

async fn pg_check_writable(client: &Client) -> bool {
    let res = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.execute(
            "INSERT INTO lessor_write_probe (id, value) VALUES (1, 0)
             ON CONFLICT (id) DO UPDATE SET value = 1 - lessor_write_probe.value",
            &[],
        ),
    )
    .await;
    match res {
        Ok(Ok(_)) => true,
        Ok(Err(error)) => {
            tracing::warn!(%error, "PostgreSQL 写入探针失败");
            false
        }
        Err(_) => {
            tracing::warn!("PostgreSQL 写入探针超时");
            false
        }
    }
}

impl LeaseStore for PostgresStore {
    fn get_by_ip(&self, scope: ScopeId, ip: Ipv4Addr) -> Option<Lease> {
        self.try_get_by_ip(scope, ip).ok().flatten()
    }

    fn try_get_by_ip(&self, scope: ScopeId, ip: Ipv4Addr) -> Result<Option<Lease>, StoreError> {
        self.send_cmd(|reply| PgCommand::GetByIp { scope, ip, reply })
            .unwrap_or(Err(StoreError))
    }

    fn get_by_client(&self, scope: ScopeId, client: &ClientId) -> Option<Lease> {
        self.try_get_by_client(scope, client).ok().flatten()
    }

    fn try_get_by_client(
        &self,
        scope: ScopeId,
        client: &ClientId,
    ) -> Result<Option<Lease>, StoreError> {
        let client = client.clone();
        self.send_cmd(|reply| PgCommand::GetByClient {
            scope,
            client,
            reply,
        })
        .unwrap_or(Err(StoreError))
    }

    fn insert(&mut self, lease: Lease) {
        let _ = self.send_cmd(|reply| PgCommand::Insert { lease, reply });
    }

    fn try_claim(&mut self, lease: Lease, now: UnixTime) -> Result<bool, StoreError> {
        self.send_cmd(|reply| PgCommand::Claim {
            lease,
            now,
            takeover: Takeover::default(),
            reply,
        })
        .unwrap_or(Err(StoreError))
    }

    fn try_claim_for_reservation(
        &mut self,
        lease: Lease,
        now: UnixTime,
        takeover: Takeover,
    ) -> Result<bool, StoreError> {
        self.send_cmd(|reply| PgCommand::Claim {
            lease,
            now,
            takeover,
            reply,
        })
        .unwrap_or(Err(StoreError))
    }

    fn remove(&mut self, scope: ScopeId, ip: Ipv4Addr) -> Option<Lease> {
        self.send_cmd(|reply| PgCommand::Remove { scope, ip, reply })
            .and_then(Result::ok)
            .flatten()
    }

    fn all(&self) -> Vec<Lease> {
        self.send_cmd(|reply| PgCommand::All { reply })
            .and_then(Result::ok)
            .unwrap_or_default()
    }

    fn reap(&mut self, now: UnixTime) -> usize {
        self.send_cmd(|reply| PgCommand::Reap { now, reply })
            .and_then(Result::ok)
            .unwrap_or(0)
    }

    fn clear_scope(&mut self, scope: ScopeId) -> usize {
        self.send_cmd(|reply| PgCommand::ClearScope { scope, reply })
            .and_then(Result::ok)
            .unwrap_or(0)
    }
}

fn row_to_lease6(row: &Row) -> lessor_core::dhcp6::Lease6 {
    let scope_id: i64 = row.get("scope_id");
    let ip: String = row.get("ip");
    let prefix_len: i16 = row.get("prefix_len");
    let duid_s: String = row.get("duid");
    let iaid: i64 = row.get("iaid");
    let state: String = row.get("state");
    let expires_at: i64 = row.get("expires_at");
    let hostname: Option<String> = row.get("hostname");
    let created_at: i64 = row.get("created_at");
    let last_seen: i64 = row.get("last_seen");
    lessor_core::dhcp6::Lease6 {
        ip: ip.parse().unwrap_or(Ipv6Addr::UNSPECIFIED),
        prefix_len: prefix_len as u8,
        duid: duid_s
            .parse()
            .unwrap_or_else(|_| lessor_core::dhcp6::Duid(duid_s.into_bytes())),
        iaid: iaid as u32,
        scope_id: ScopeId(scope_id as u32),
        state: parse_state(&state),
        expires_at: expires_at as UnixTime,
        hostname,
        created_at: created_at as UnixTime,
        last_seen: last_seen as UnixTime,
    }
}

async fn pg_get6_by_ip(
    client: &Client,
    scope: ScopeId,
    ip: Ipv6Addr,
) -> Result<Option<lessor_core::dhcp6::Lease6>, StoreError> {
    let row = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.query_opt(
            "SELECT scope_id, ip, prefix_len, duid, iaid, state, expires_at, hostname, created_at, last_seen
             FROM leases6 WHERE scope_id = $1 AND ip = $2",
            &[&(i64::from(scope.0)), &ip.to_string()],
        ),
    )
    .await
    .map_err(|_| StoreError)?
    .map_err(|_| StoreError)?;
    Ok(row.as_ref().map(row_to_lease6))
}

async fn pg_get6_by_client(
    client: &Client,
    scope: ScopeId,
    duid: &lessor_core::dhcp6::Duid,
    iaid: u32,
) -> Result<Option<lessor_core::dhcp6::Lease6>, StoreError> {
    let row = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.query_opt(
            "SELECT scope_id, ip, prefix_len, duid, iaid, state, expires_at, hostname, created_at, last_seen
             FROM leases6 WHERE scope_id = $1 AND duid = $2 AND iaid = $3
             ORDER BY (state != 'declined') DESC, last_seen DESC, ip ASC LIMIT 1",
            &[&(i64::from(scope.0)), &duid.to_string(), &(i64::from(iaid))],
        ),
    )
    .await
    .map_err(|_| StoreError)?
    .map_err(|_| StoreError)?;
    Ok(row.as_ref().map(row_to_lease6))
}

async fn pg_claim6(
    client: &Client,
    lease: &lessor_core::dhcp6::Lease6,
    now: UnixTime,
) -> Result<bool, StoreError> {
    let scope_id = i64::from(lease.scope_id.0);
    let ip_str = lease.ip.to_string();
    let pfx_len = i16::from(lease.prefix_len);
    let duid = lease.duid.to_string();
    let iaid = i64::from(lease.iaid);
    let state = state_text(lease.state);
    let expires_at = lease.expires_at as i64;
    let created_at = lease.created_at as i64;
    let last_seen = lease.last_seen as i64;
    let now_i64 = now as i64;

    let changed = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.execute(
            "INSERT INTO leases6
                 (scope_id, ip, prefix_len, duid, iaid, state, expires_at, hostname, created_at, last_seen)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (scope_id, ip) DO UPDATE SET
                 prefix_len = EXCLUDED.prefix_len,
                 duid = EXCLUDED.duid,
                 iaid = EXCLUDED.iaid,
                 state = EXCLUDED.state,
                 expires_at = EXCLUDED.expires_at,
                 hostname = EXCLUDED.hostname,
                 created_at = EXCLUDED.created_at,
                 last_seen = EXCLUDED.last_seen
             WHERE leases6.expires_at <= $11
                OR leases6.state = 'free'
                OR (leases6.state != 'declined'
                    AND leases6.duid = EXCLUDED.duid
                    AND leases6.iaid = EXCLUDED.iaid
                    AND NOT (leases6.state = 'bound' AND EXCLUDED.state = 'offered'))",
            &[
                &scope_id,
                &ip_str,
                &pfx_len,
                &duid,
                &iaid,
                &state,
                &expires_at,
                &lease.hostname,
                &created_at,
                &last_seen,
                &now_i64,
            ],
        ),
    )
    .await
    .map_err(|_| StoreError)?
    .map_err(|_| StoreError)?;
    if changed > 0 {
        return Ok(true);
    }
    if lease.state == LeaseState::Offered {
        let row = tokio::time::timeout(
            QUERY_TIMEOUT,
            client.query_one(
                "SELECT EXISTS(SELECT 1 FROM leases6 WHERE scope_id = $1 AND ip = $2
                     AND state = 'bound' AND expires_at > $3 AND duid = $4 AND iaid = $5)",
                &[&scope_id, &ip_str, &now_i64, &duid, &iaid],
            ),
        )
        .await
        .map_err(|_| StoreError)?
        .map_err(|_| StoreError)?;
        return Ok(row.get::<_, bool>(0));
    }
    Ok(false)
}

async fn pg_remove6(
    client: &Client,
    scope: ScopeId,
    ip: Ipv6Addr,
) -> Result<Option<lessor_core::dhcp6::Lease6>, StoreError> {
    let row = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.query_opt(
            "DELETE FROM leases6 WHERE scope_id = $1 AND ip = $2
             RETURNING scope_id, ip, prefix_len, duid, iaid, state, expires_at, hostname, created_at, last_seen",
            &[&(i64::from(scope.0)), &ip.to_string()],
        ),
    )
    .await
    .map_err(|_| StoreError)?
    .map_err(|_| StoreError)?;
    Ok(row.as_ref().map(row_to_lease6))
}

async fn pg_all6(client: &Client) -> Result<Vec<lessor_core::dhcp6::Lease6>, StoreError> {
    let rows = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.query(
            "SELECT scope_id, ip, prefix_len, duid, iaid, state, expires_at, hostname, created_at, last_seen
             FROM leases6",
            &[],
        ),
    )
    .await
    .map_err(|_| StoreError)?
    .map_err(|_| StoreError)?;
    let mut list: Vec<lessor_core::dhcp6::Lease6> = rows.iter().map(row_to_lease6).collect();
    list.sort_by_key(|l| (l.scope_id, l.ip));
    Ok(list)
}

async fn pg_reap6(client: &Client, now: UnixTime) -> Result<usize, StoreError> {
    let n = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.execute(
            "DELETE FROM leases6 WHERE expires_at <= $1",
            &[&(now as i64)],
        ),
    )
    .await
    .map_err(|_| StoreError)?
    .map_err(|_| StoreError)?;
    Ok(n as usize)
}

async fn pg_clear_scope6(client: &Client, scope: ScopeId) -> Result<usize, StoreError> {
    let n = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.execute(
            "DELETE FROM leases6 WHERE scope_id = $1",
            &[&(i64::from(scope.0))],
        ),
    )
    .await
    .map_err(|_| StoreError)?
    .map_err(|_| StoreError)?;
    Ok(n as usize)
}

async fn pg_used_in6(client: &Client, scope: ScopeId, now: UnixTime) -> Result<u64, StoreError> {
    let row = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.query_one(
            "SELECT COUNT(*) FROM leases6
             WHERE scope_id = $1 AND expires_at > $2 AND state IN ('offered', 'bound')",
            &[&(i64::from(scope.0)), &(now as i64)],
        ),
    )
    .await
    .map_err(|_| StoreError)?
    .map_err(|_| StoreError)?;
    Ok(row.get::<_, i64>(0) as u64)
}

async fn pg_load_config(client: &Client) -> Result<Option<(u64, String)>, StoreError> {
    let row = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.query_opt(
            "SELECT version, config_json FROM lessor_config WHERE id = 1",
            &[],
        ),
    )
    .await
    .map_err(|_| StoreError)?
    .map_err(|_| StoreError)?;
    Ok(row.map(|r| (r.get::<_, i64>(0) as u64, r.get::<_, String>(1))))
}

async fn pg_save_config(
    client: &Client,
    config_json: &str,
    updated_at: UnixTime,
) -> Result<u64, StoreError> {
    let row = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.query_one(
            "INSERT INTO lessor_config (id, version, config_json, updated_at)
             VALUES (1, 1, $1, $2)
             ON CONFLICT (id) DO UPDATE SET
                 version = lessor_config.version + 1,
                 config_json = EXCLUDED.config_json,
                 updated_at = EXCLUDED.updated_at
             RETURNING version",
            &[&config_json, &(updated_at as i64)],
        ),
    )
    .await
    .map_err(|_| StoreError)?
    .map_err(|_| StoreError)?;
    let ver = row.get::<_, i64>(0) as u64;
    let _ = client
        .execute(
            "SELECT pg_notify('lessor_config_changed', $1)",
            &[&ver.to_string()],
        )
        .await;
    Ok(ver)
}

async fn pg_config_version(client: &Client) -> Result<Option<u64>, StoreError> {
    let row = tokio::time::timeout(
        QUERY_TIMEOUT,
        client.query_opt("SELECT version FROM lessor_config WHERE id = 1", &[]),
    )
    .await
    .map_err(|_| StoreError)?
    .map_err(|_| StoreError)?;
    Ok(row.map(|r| r.get::<_, i64>(0) as u64))
}

impl lessor_core::dhcp6::LeaseStore6 for PostgresStore {
    fn get_by_ip(&self, scope: ScopeId, ip: Ipv6Addr) -> Option<lessor_core::dhcp6::Lease6> {
        self.send_cmd(|reply| PgCommand::Get6ByIp { scope, ip, reply })
            .and_then(Result::ok)
            .flatten()
    }

    fn get_by_client(
        &self,
        scope: ScopeId,
        duid: &lessor_core::dhcp6::Duid,
        iaid: u32,
    ) -> Option<lessor_core::dhcp6::Lease6> {
        let duid = duid.clone();
        self.send_cmd(|reply| PgCommand::Get6ByClient {
            scope,
            duid,
            iaid,
            reply,
        })
        .and_then(Result::ok)
        .flatten()
    }

    fn claim(&mut self, lease: lessor_core::dhcp6::Lease6, now: UnixTime) -> bool {
        self.send_cmd(|reply| PgCommand::Claim6 { lease, now, reply })
            .and_then(Result::ok)
            .unwrap_or(false)
    }

    fn remove(&mut self, scope: ScopeId, ip: Ipv6Addr) -> Option<lessor_core::dhcp6::Lease6> {
        self.send_cmd(|reply| PgCommand::Remove6 { scope, ip, reply })
            .and_then(Result::ok)
            .flatten()
    }

    fn all(&self) -> Vec<lessor_core::dhcp6::Lease6> {
        self.send_cmd(|reply| PgCommand::All6 { reply })
            .and_then(Result::ok)
            .unwrap_or_default()
    }

    fn reap(&mut self, now: UnixTime) -> usize {
        self.send_cmd(|reply| PgCommand::Reap6 { now, reply })
            .and_then(Result::ok)
            .unwrap_or(0)
    }

    fn clear_scope(&mut self, scope: ScopeId) -> usize {
        self.send_cmd(|reply| PgCommand::ClearScope6 { scope, reply })
            .and_then(Result::ok)
            .unwrap_or(0)
    }

    fn used_in(&self, scope: ScopeId, now: UnixTime) -> u64 {
        self.send_cmd(|reply| PgCommand::UsedIn6 { scope, now, reply })
            .and_then(Result::ok)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_dsn_hides_passwords_in_url_and_kv_forms() {
        assert_eq!(
            redact_dsn("postgres://lessor:s3cr3t@10.0.0.5:5432/lessor"),
            "postgres://lessor:***@10.0.0.5:5432/lessor"
        );
        assert_eq!(
            redact_dsn("postgres://lessor@10.0.0.5:5432/lessor"),
            "postgres://lessor@10.0.0.5:5432/lessor"
        );
        assert_eq!(
            redact_dsn("host=10.0.0.5 user=lessor password=topsecret dbname=lessor"),
            "host=10.0.0.5 user=lessor password=*** dbname=lessor"
        );
    }

    #[test]
    fn connect_rejects_empty_or_invalid_dsn() {
        assert!(PostgresStore::connect("").is_err());
        assert!(PostgresStore::connect("not a valid dsn ===").is_err());
    }

    /// 真实 PostgreSQL HA 集成测试：设置环境变量 `LESSOR_TEST_PG_DSN` 后执行。
    /// 验证共享表读写、MAC 回退接管、双实例并发 `try_claim` 原子互斥与写入探针。
    #[test]
    fn postgres_ha_multi_instance_contracts() {
        let Ok(dsn) = std::env::var("LESSOR_TEST_PG_DSN") else {
            return;
        };
        let mut a = PostgresStore::connect(&dsn).expect("connect instance A");
        let mut b = PostgresStore::connect(&dsn).expect("connect instance B");
        assert!(a.check_writable());
        assert!(b.check_writable());

        let scope = ScopeId(9901);
        a.clear_scope(scope);

        let ip = Ipv4Addr::new(192, 0, 2, 77);
        let mac_a = MacAddr([0x02, 0x00, 0x00, 0x00, 0x01, 0x01]);
        let mac_b = MacAddr([0x02, 0x00, 0x00, 0x00, 0x01, 0x02]);
        let lease_a = Lease {
            ip,
            client: ClientId::Mac(mac_a),
            mac: Some(mac_a),
            scope_id: scope,
            state: LeaseState::Bound,
            expires_at: 5000,
            hostname: Some("node-a".into()),
            vendor_class: Some("HTTPClient:Arch:00016".into()),
            created_at: 1000,
            last_seen: 1000,
        };
        let lease_b = Lease {
            ip,
            client: ClientId::Mac(mac_b),
            mac: Some(mac_b),
            scope_id: scope,
            state: LeaseState::Bound,
            expires_at: 5000,
            hostname: Some("node-b".into()),
            vendor_class: None,
            created_at: 1000,
            last_seen: 1000,
        };

        // 两个独立实例并发抢同一 IP：恰好一个赢
        let mut a_clone = a.clone();
        let mut b_clone = b.clone();
        let la = lease_a.clone();
        let lb = lease_b.clone();
        let t1 = std::thread::spawn(move || a_clone.try_claim(la, 1000).unwrap());
        let t2 = std::thread::spawn(move || b_clone.try_claim(lb, 1000).unwrap());
        let r1 = t1.join().unwrap();
        let r2 = t2.join().unwrap();
        assert_ne!(r1, r2, "双实例并发抢同一 IP 必须恰好一个成功");

        let winner = if r1 {
            ClientId::Mac(mac_a)
        } else {
            ClientId::Mac(mac_b)
        };
        assert_eq!(a.get_by_ip(scope, ip).unwrap().client, winner);
        assert_eq!(b.get_by_ip(scope, ip).unwrap().client, winner);
        assert_eq!(b.used_in(scope, 1000), 1);

        // 同一硬件 MAC 切换 opt61 DUID 命中静态保留时，通过 instance B 平滑接管并回收旧 IP
        let winner_mac = if r1 { mac_a } else { mac_b };
        let res_ip = Ipv4Addr::new(192, 0, 2, 88);
        let duid = vec![0xff, 0xaa, 0xbb, 0xcc, 0xdd];
        let takeover_lease = Lease {
            ip: res_ip,
            client: ClientId::Opt61(duid.clone()),
            mac: Some(winner_mac),
            scope_id: scope,
            state: LeaseState::Bound,
            expires_at: 6000,
            hostname: Some("b200-01".into()),
            vendor_class: None,
            created_at: 1100,
            last_seen: 1100,
        };
        assert!(
            b.try_claim_for_reservation(takeover_lease, 1100, Takeover::same_mac(Some(winner_mac)))
                .unwrap()
        );
        assert!(a.get_by_ip(scope, ip).is_none(), "同 MAC 旧租约应已回收");
        let after = a.get_by_ip(scope, res_ip).unwrap();
        assert_eq!(after.client, ClientId::Opt61(duid));
        assert_eq!(after.mac, Some(winner_mac));

        // 端口保留硬件更换接管：全新 MAC 通过 Takeover::port 平滑接管原 Bound 地址
        let replacement_mac = MacAddr([0x02, 0x00, 0x00, 0x00, 0x01, 0x99]);
        let port_takeover_lease = Lease {
            ip: res_ip,
            client: ClientId::Mac(replacement_mac),
            mac: Some(replacement_mac),
            scope_id: scope,
            state: LeaseState::Bound,
            expires_at: 6000,
            hostname: Some("b200-01".into()),
            vendor_class: None,
            created_at: 1200,
            last_seen: 1200,
        };
        assert!(
            a.try_claim_for_reservation(
                port_takeover_lease,
                1200,
                Takeover::port(Some(replacement_mac)),
            )
            .unwrap()
        );
        assert_eq!(
            b.get_by_ip(scope, res_ip).unwrap().client,
            ClientId::Mac(replacement_mac)
        );

        // 过期回收
        assert_eq!(a.reap(6000), 1);
        assert!(b.get_by_ip(scope, res_ip).is_none());
        a.clear_scope(scope);

        // IPv6 租约共享 + 多实例共享配置版本号同步
        {
            use lessor_core::dhcp6::{Duid, Lease6, LeaseStore6};
            let duid: Duid = "00030001010203040506".parse().unwrap();
            let l6 = Lease6 {
                ip: "fd00:99::10".parse().unwrap(),
                prefix_len: 128,
                duid,
                iaid: 1,
                scope_id: scope,
                state: LeaseState::Bound,
                expires_at: 8000,
                hostname: Some("v6-ha".into()),
                created_at: 1000,
                last_seen: 1000,
            };
            assert!(LeaseStore6::claim(&mut a, l6.clone(), 1000));
            assert_eq!(LeaseStore6::get_by_ip(&b, scope, l6.ip), Some(l6));
            assert_eq!(LeaseStore6::clear_scope(&mut b, scope), 1);
        }

        let v1 = a
            .save_shared_config(r#"{"scopes":[]}"#.into(), 100)
            .unwrap();
        assert_eq!(b.shared_config_version().unwrap(), Some(v1));
        let v2 = a
            .save_shared_config(r#"{"scopes":[],"scopes6":[]}"#.into(), 101)
            .unwrap();
        assert!(v2 > v1);
        let (loaded_v, loaded_json) = b.load_shared_config().unwrap().unwrap();
        assert_eq!(loaded_v, v2);
        assert!(loaded_json.contains("scopes6"));
    }
}
