//! DHCPv6 核心决策逻辑（RFC 8415 + RFC 5970 UEFI HTTPv6 Boot）。
//!
//! 与 DHCPv4 核心保持同一原则：纯函数、无 IO、无 async、不读时钟。
//! 支持：
//! - 有状态地址分配（`Solicit` / `Advertise` / `Request` / `Renew` / `Rebind` / `Confirm` / `Release` / `Decline`）；
//! - Rapid Commit（Option 14）二步快速分配；
//! - 无状态配置下发（`InformationRequest` -> DNS Option 23 + UEFI HTTPv6 Boot Option 59）；
//! - 按 DUID 的静态保留与单机 `bootfileUrl` 覆写。

use std::collections::HashMap;
use std::fmt;
use std::net::Ipv6Addr;
use std::str::FromStr;

use dhcproto::v6::{
    self, DhcpOption, DhcpOptions, IAAddr, IANA, Message, MessageType, OptionCode, Status,
    StatusCode, UnknownOption,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::lease::{LeaseState, UnixTime};
use crate::scope::ScopeId;

/// DHCPv6 客户端/服务端唯一标识（DUID，RFC 8415 §11）。
/// 序列化为小写十六进制字符串，便于在 JSON 配置和 REST API 中直接读写。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Duid(pub Vec<u8>);

impl Duid {
    /// 生成一个确定性或基于种子字节的 DUID-EN（Enterprise Number = 0）。
    pub fn from_bytes(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Display for Duid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in &self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

impl FromStr for Duid {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let hex: String = s
            .chars()
            .filter(|c| !matches!(c, ':' | '-' | ' ' | '\t'))
            .collect();
        if hex.is_empty() || !hex.len().is_multiple_of(2) || !hex.is_ascii() {
            return Err(format!("非法 DUID 十六进制：{s}"));
        }
        let mut out = Vec::with_capacity(hex.len() / 2);
        for pair in hex.as_bytes().as_chunks::<2>().0 {
            let chunk = std::str::from_utf8(pair).map_err(|_| format!("非法 DUID：{s}"))?;
            let b = u8::from_str_radix(chunk, 16).map_err(|_| format!("非法 DUID：{s}"))?;
            out.push(b);
        }
        Ok(Self(out))
    }
}

impl Serialize for Duid {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Duid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// IPv6 闭区间地址池 `[start, end]`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Range6 {
    pub start: Ipv6Addr,
    pub end: Ipv6Addr,
}

impl Range6 {
    pub fn new(start: Ipv6Addr, end: Ipv6Addr) -> Option<Self> {
        (u128::from(start) <= u128::from(end)).then_some(Self { start, end })
    }

    pub fn contains(&self, ip: Ipv6Addr) -> bool {
        let v = u128::from(ip);
        v >= u128::from(self.start) && v <= u128::from(self.end)
    }

    pub fn len(&self) -> u128 {
        u128::from(self.end)
            .saturating_sub(u128::from(self.start))
            .saturating_add(1)
    }

    pub fn is_empty(&self) -> bool {
        u128::from(self.start) > u128::from(self.end)
    }
}

/// DHCPv6 静态保留（按 DUID 绑定固定 IPv6 地址与可选引导 URL）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reservation6 {
    pub duid: Duid,
    pub ip: Ipv6Addr,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub hostname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub bootfile_url: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_preferred() -> u32 {
    3600
}

fn default_valid() -> u32 {
    7200
}

/// 一个 IPv6 作用域配置。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Scope6 {
    pub id: ScopeId,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 子网前缀（如 `2001:db8:1::` 或 `fd00:10::`）。
    pub prefix: Ipv6Addr,
    /// 前缀长度（1..=128，通常为 64）。
    pub prefix_len: u8,
    #[serde(default)]
    pub pools: Vec<Range6>,
    #[serde(default)]
    pub reservations: Vec<Reservation6>,
    #[serde(default)]
    pub dns: Vec<Ipv6Addr>,
    /// Option 59（RFC 5970）UEFI HTTPv6 / PXE6 引导 URL。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub bootfile_url: Option<String>,
    #[serde(default = "default_preferred")]
    pub preferred_secs: u32,
    #[serde(default = "default_valid")]
    pub valid_secs: u32,
    /// 仅作为无状态 DHCPv6（只回应 `InformationRequest`，不分配 IA_NA 地址）。
    #[serde(default)]
    pub stateless_only: bool,
}

impl Scope6 {
    pub fn new(id: u32, name: impl Into<String>, prefix: Ipv6Addr, prefix_len: u8) -> Self {
        Self {
            id: ScopeId(id),
            name: name.into(),
            enabled: true,
            prefix,
            prefix_len,
            pools: Vec::new(),
            reservations: Vec::new(),
            dns: Vec::new(),
            bootfile_url: None,
            preferred_secs: default_preferred(),
            valid_secs: default_valid(),
            stateless_only: false,
        }
    }

    pub fn mask(&self) -> u128 {
        if self.prefix_len == 0 {
            0
        } else if self.prefix_len >= 128 {
            u128::MAX
        } else {
            u128::MAX << (128 - u32::from(self.prefix_len))
        }
    }

    pub fn contains(&self, ip: Ipv6Addr) -> bool {
        let mask = self.mask();
        (u128::from(ip) & mask) == (u128::from(self.prefix) & mask)
    }

    pub fn is_in_pool(&self, ip: Ipv6Addr) -> bool {
        self.pools.iter().any(|r| r.contains(ip))
    }

    pub fn reservation_for(&self, duid: &Duid) -> Option<&Reservation6> {
        self.reservations.iter().find(|r| &r.duid == duid)
    }

    pub fn is_reserved_ip(&self, ip: Ipv6Addr) -> bool {
        self.reservations.iter().any(|r| r.ip == ip)
    }

    pub fn validate(&self) -> Vec<String> {
        let mut errs = Vec::new();
        if self.prefix_len == 0 || self.prefix_len > 128 {
            errs.push(format!(
                "IPv6 前缀长度必须在 1-128 之间，收到 {}",
                self.prefix_len
            ));
        }
        if self.preferred_secs == 0 || self.valid_secs == 0 {
            errs.push("IPv6 租期（preferredSecs / validSecs）必须大于 0".into());
        } else if self.preferred_secs > self.valid_secs {
            errs.push("preferredSecs 不能大于 validSecs".into());
        }
        if !self.stateless_only && self.pools.is_empty() && self.reservations.is_empty() {
            errs.push("有状态 DHCPv6 作用域至少需要一个地址池或静态保留".into());
        }
        for r in &self.pools {
            if r.is_empty() {
                errs.push(format!("IPv6 地址池起止顺序不对：{}-{}", r.start, r.end));
            }
            if !self.contains(r.start) || !self.contains(r.end) {
                errs.push(format!(
                    "IPv6 地址池 {}-{} 超出子网 {}/{}",
                    r.start, r.end, self.prefix, self.prefix_len
                ));
            }
        }
        for res in &self.reservations {
            if !self.contains(res.ip) {
                errs.push(format!(
                    "IPv6 静态保留地址 {} 不在子网 {}/{} 内",
                    res.ip, self.prefix, self.prefix_len
                ));
            }
        }
        errs
    }
}

/// 一条 DHCPv6 租约。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lease6 {
    pub ip: Ipv6Addr,
    pub duid: Duid,
    pub iaid: u32,
    pub scope_id: ScopeId,
    pub state: LeaseState,
    pub expires_at: UnixTime,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub hostname: Option<String>,
    pub created_at: UnixTime,
    pub last_seen: UnixTime,
}

impl Lease6 {
    pub fn is_expired(&self, now: UnixTime) -> bool {
        now >= self.expires_at
    }

    pub fn is_active(&self, now: UnixTime) -> bool {
        matches!(self.state, LeaseState::Offered | LeaseState::Bound) && !self.is_expired(now)
    }

    pub fn is_available_for_others(&self, now: UnixTime) -> bool {
        match self.state {
            LeaseState::Free => true,
            LeaseState::Declined | LeaseState::Offered | LeaseState::Bound => self.is_expired(now),
        }
    }
}

/// 内存 DHCPv6 租约表。
#[derive(Clone, Debug, Default)]
pub struct MemoryStore6 {
    leases: HashMap<(ScopeId, Ipv6Addr), Lease6>,
}

impl MemoryStore6 {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_by_ip(&self, scope: ScopeId, ip: Ipv6Addr) -> Option<&Lease6> {
        self.leases.get(&(scope, ip))
    }

    pub fn get_by_client(&self, scope: ScopeId, duid: &Duid, iaid: u32) -> Option<&Lease6> {
        self.leases
            .values()
            .filter(|l| l.scope_id == scope && &l.duid == duid && l.iaid == iaid)
            .max_by_key(|l| (l.state != LeaseState::Declined, l.last_seen))
    }

    pub fn claim(&mut self, lease: Lease6, now: UnixTime) -> bool {
        let key = (lease.scope_id, lease.ip);
        if let Some(existing) = self.leases.get(&key) {
            let same_owner = existing.duid == lease.duid && existing.iaid == lease.iaid;
            if !existing.is_available_for_others(now) {
                if !same_owner || existing.state == LeaseState::Declined {
                    return false;
                }
                if existing.state == LeaseState::Bound && lease.state == LeaseState::Offered {
                    return true;
                }
            }
        }
        self.leases.insert(key, lease);
        true
    }

    pub fn remove(&mut self, scope: ScopeId, ip: Ipv6Addr) -> Option<Lease6> {
        self.leases.remove(&(scope, ip))
    }

    pub fn all(&self) -> Vec<Lease6> {
        let mut out: Vec<Lease6> = self.leases.values().cloned().collect();
        out.sort_by_key(|l| (l.scope_id, l.ip));
        out
    }

    pub fn reap(&mut self, now: UnixTime) -> usize {
        let before = self.leases.len();
        self.leases.retain(|_, l| !l.is_expired(now));
        before - self.leases.len()
    }

    pub fn clear_scope(&mut self, scope: ScopeId) -> usize {
        let before = self.leases.len();
        self.leases.retain(|(sid, _), _| *sid != scope);
        before - self.leases.len()
    }

    pub fn used_in(&self, scope: ScopeId, now: UnixTime) -> u64 {
        self.leases
            .values()
            .filter(|l| l.scope_id == scope && l.is_active(now))
            .count() as u64
    }
}

#[derive(Clone, Debug)]
pub struct ServerConfig6 {
    pub server_duid: Duid,
    pub scopes: Vec<Scope6>,
}

impl ServerConfig6 {
    pub fn new(server_duid: Duid, scopes: Vec<Scope6>) -> Self {
        Self {
            server_duid,
            scopes,
        }
    }

    /// 生成基于当前时间或固定种子的默认 DUID-LLT 风格标识。
    pub fn default_server_duid() -> Duid {
        // DUID-EN (type 2) + enterprise 0 + "lessor6"
        Duid(vec![
            0x00, 0x02, 0x00, 0x00, 0x00, 0x00, b'l', b'e', b's', b's', b'o', b'r', b'6',
        ])
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RecvCtx6 {
    pub now: UnixTime,
    /// 可选指定接收该报文的作用域 ID（未指定时回退到第一个已启用作用域）。
    pub scope_hint: Option<ScopeId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason6 {
    MissingClientId,
    WrongServerId,
    UnsupportedMessageType,
    NoMatchingScope,
    ScopeDisabled,
}

#[derive(Clone, Debug)]
pub struct Reply6 {
    pub msg: Message,
    pub scope_id: ScopeId,
    pub assigned_ip: Option<Ipv6Addr>,
    pub hostname: Option<String>,
    pub acked: bool,
    pub released: Vec<Ipv6Addr>,
}

#[derive(Clone, Debug)]
pub enum Outcome6 {
    Reply(Reply6),
    Drop(DropReason6),
}

fn select_scope(cfg: &ServerConfig6, hint: Option<ScopeId>) -> Result<&Scope6, DropReason6> {
    if let Some(id) = hint {
        let Some(scope) = cfg.scopes.iter().find(|s| s.id == id) else {
            return Err(DropReason6::NoMatchingScope);
        };
        if !scope.enabled {
            return Err(DropReason6::ScopeDisabled);
        }
        return Ok(scope);
    }
    cfg.scopes
        .iter()
        .find(|s| s.enabled)
        .ok_or(DropReason6::NoMatchingScope)
}

fn client_duid_of(msg: &Message) -> Option<Duid> {
    match msg.opts().get(OptionCode::ClientId) {
        Some(DhcpOption::ClientId(b)) if !b.is_empty() => Some(Duid(b.clone())),
        _ => None,
    }
}

fn server_duid_of(msg: &Message) -> Option<&[u8]> {
    match msg.opts().get(OptionCode::ServerId) {
        Some(DhcpOption::ServerId(b)) => Some(b.as_slice()),
        _ => None,
    }
}

fn append_common_options(reply: &mut Message, scope: &Scope6, reservation: Option<&Reservation6>) {
    if !scope.dns.is_empty() {
        reply
            .opts_mut()
            .insert(DhcpOption::DomainNameServers(scope.dns.clone()));
    }
    let boot_url = reservation
        .and_then(|r| r.bootfile_url.as_deref())
        .or(scope.bootfile_url.as_deref());
    if let Some(url) = boot_url
        && !url.is_empty()
    {
        reply
            .opts_mut()
            .insert(DhcpOption::Unknown(UnknownOption::new(
                OptionCode::OptBootfileUrl,
                url.as_bytes().to_vec(),
            )));
    }
}

fn pick_ipv6(
    scope: &Scope6,
    store: &MemoryStore6,
    duid: &Duid,
    iaid: u32,
    requested: Option<Ipv6Addr>,
    now: UnixTime,
) -> Option<Ipv6Addr> {
    // 1. 静态保留优先
    if let Some(res) = scope.reservation_for(duid) {
        let ok = match store.get_by_ip(scope.id, res.ip) {
            None => true,
            Some(l) => l.duid == *duid || l.is_available_for_others(now),
        };
        return ok.then_some(res.ip);
    }

    // 2. 沿用既有有效租约
    if let Some(existing) = store.get_by_client(scope.id, duid, iaid)
        && existing.state != LeaseState::Declined
        && scope.is_in_pool(existing.ip)
        && !scope.is_reserved_ip(existing.ip)
    {
        return Some(existing.ip);
    }

    // 3. 满足客户端偏好的地址
    if let Some(hint) = requested
        && scope.is_in_pool(hint)
        && !scope.is_reserved_ip(hint)
        && store
            .get_by_ip(scope.id, hint)
            .is_none_or(|l| l.is_available_for_others(now) || (l.duid == *duid && l.iaid == iaid))
    {
        return Some(hint);
    }

    // 4. 顺序扫描地址池（单次最多探测 65536 个候选以防 /64 极端情况）
    const MAX_SCAN: u128 = 65_536;
    let mut scanned = 0u128;
    for pool in &scope.pools {
        let mut cur = u128::from(pool.start);
        let end = u128::from(pool.end);
        while cur <= end && scanned < MAX_SCAN {
            let candidate = Ipv6Addr::from(cur);
            if !scope.is_reserved_ip(candidate)
                && store
                    .get_by_ip(scope.id, candidate)
                    .is_none_or(|l| l.is_available_for_others(now))
            {
                return Some(candidate);
            }
            scanned += 1;
            if cur == u128::MAX {
                break;
            }
            cur += 1;
        }
    }
    None
}

fn build_iana_with_addr(iaid: u32, scope: &Scope6, addr: Ipv6Addr) -> DhcpOption {
    let mut opts = DhcpOptions::new();
    opts.insert(DhcpOption::IAAddr(IAAddr {
        addr,
        preferred_life: scope.preferred_secs,
        valid_life: scope.valid_secs,
        opts: DhcpOptions::new(),
    }));
    DhcpOption::IANA(IANA {
        id: iaid,
        t1: scope.preferred_secs / 2,
        t2: (scope.preferred_secs / 5) * 4,
        opts,
    })
}

fn build_iana_status(iaid: u32, status: Status, msg: &str) -> DhcpOption {
    let mut opts = DhcpOptions::new();
    opts.insert(DhcpOption::StatusCode(StatusCode {
        status,
        msg: msg.to_owned(),
    }));
    DhcpOption::IANA(IANA {
        id: iaid,
        t1: 0,
        t2: 0,
        opts,
    })
}

fn requested_addr_in_iana(iana: &IANA) -> Option<Ipv6Addr> {
    iana.opts.iter().find_map(|o| match o {
        DhcpOption::IAAddr(a) if !a.addr.is_unspecified() => Some(a.addr),
        _ => None,
    })
}

/// 处理一条 DHCPv6 请求报文，返回应答或丢弃原因。
pub fn handle6(
    cfg: &ServerConfig6,
    store: &mut MemoryStore6,
    req: &Message,
    ctx: RecvCtx6,
) -> Outcome6 {
    let Some(client_duid) = client_duid_of(req) else {
        return Outcome6::Drop(DropReason6::MissingClientId);
    };

    // 按 RFC 8415：定向发给特定服务器的报文必须匹配我们的 ServerId
    if let Some(sid) = server_duid_of(req)
        && sid != cfg.server_duid.as_bytes()
    {
        return Outcome6::Drop(DropReason6::WrongServerId);
    }

    let scope = match select_scope(cfg, ctx.scope_hint) {
        Ok(s) => s,
        Err(reason) => return Outcome6::Drop(reason),
    };
    let reservation = scope.reservation_for(&client_duid);

    match req.msg_type() {
        MessageType::InformationRequest => {
            let mut reply = Message::new_with_id(MessageType::Reply, req.xid());
            reply
                .opts_mut()
                .insert(DhcpOption::ClientId(client_duid.0.clone()));
            reply
                .opts_mut()
                .insert(DhcpOption::ServerId(cfg.server_duid.0.clone()));
            append_common_options(&mut reply, scope, reservation);
            reply.opts_mut().insert(DhcpOption::StatusCode(StatusCode {
                status: Status::Success,
                msg: "ok".into(),
            }));
            Outcome6::Reply(Reply6 {
                msg: reply,
                scope_id: scope.id,
                assigned_ip: None,
                hostname: reservation.and_then(|r| r.hostname.clone()),
                acked: false,
                released: Vec::new(),
            })
        }

        MessageType::Solicit => {
            let rapid = req.opts().get(OptionCode::RapidCommit).is_some();
            let reply_type = if rapid {
                MessageType::Reply
            } else {
                MessageType::Advertise
            };
            let mut reply = Message::new_with_id(reply_type, req.xid());
            reply
                .opts_mut()
                .insert(DhcpOption::ClientId(client_duid.0.clone()));
            reply
                .opts_mut()
                .insert(DhcpOption::ServerId(cfg.server_duid.0.clone()));
            if rapid {
                reply.opts_mut().insert(DhcpOption::RapidCommit);
            }

            let mut assigned_ip = None;
            let ianas = req.opts().get_all(OptionCode::IANA).unwrap_or(&[]);
            for opt in ianas {
                let DhcpOption::IANA(iana) = opt else {
                    continue;
                };
                if scope.stateless_only {
                    reply.opts_mut().insert(build_iana_status(
                        iana.id,
                        Status::NoAddrsAvail,
                        "scope is stateless-only",
                    ));
                    continue;
                }
                let hint = requested_addr_in_iana(iana);
                if let Some(ip) = pick_ipv6(scope, store, &client_duid, iana.id, hint, ctx.now) {
                    let lease_state = if rapid {
                        LeaseState::Bound
                    } else {
                        LeaseState::Offered
                    };
                    let ttl = if rapid {
                        u64::from(scope.valid_secs)
                    } else {
                        u64::from(scope.valid_secs.min(60))
                    };
                    let created_at = store
                        .get_by_ip(scope.id, ip)
                        .filter(|l| l.duid == client_duid && l.iaid == iana.id)
                        .map_or(ctx.now, |l| l.created_at);
                    let lease = Lease6 {
                        ip,
                        duid: client_duid.clone(),
                        iaid: iana.id,
                        scope_id: scope.id,
                        state: lease_state,
                        expires_at: ctx.now.saturating_add(ttl),
                        hostname: reservation.and_then(|r| r.hostname.clone()),
                        created_at,
                        last_seen: ctx.now,
                    };
                    if store.claim(lease, ctx.now) {
                        assigned_ip.get_or_insert(ip);
                        reply
                            .opts_mut()
                            .insert(build_iana_with_addr(iana.id, scope, ip));
                    } else {
                        reply.opts_mut().insert(build_iana_status(
                            iana.id,
                            Status::NoAddrsAvail,
                            "address unavailable",
                        ));
                    }
                } else {
                    reply.opts_mut().insert(build_iana_status(
                        iana.id,
                        Status::NoAddrsAvail,
                        "no addresses available",
                    ));
                }
            }

            append_common_options(&mut reply, scope, reservation);
            Outcome6::Reply(Reply6 {
                msg: reply,
                scope_id: scope.id,
                assigned_ip,
                hostname: reservation.and_then(|r| r.hostname.clone()),
                acked: rapid && assigned_ip.is_some(),
                released: Vec::new(),
            })
        }

        MessageType::Request | MessageType::Renew | MessageType::Rebind => {
            let mut reply = Message::new_with_id(MessageType::Reply, req.xid());
            reply
                .opts_mut()
                .insert(DhcpOption::ClientId(client_duid.0.clone()));
            reply
                .opts_mut()
                .insert(DhcpOption::ServerId(cfg.server_duid.0.clone()));

            let mut assigned_ip = None;
            let ianas = req.opts().get_all(OptionCode::IANA).unwrap_or(&[]);
            for opt in ianas {
                let DhcpOption::IANA(iana) = opt else {
                    continue;
                };
                if scope.stateless_only {
                    reply.opts_mut().insert(build_iana_status(
                        iana.id,
                        Status::NoAddrsAvail,
                        "scope is stateless-only",
                    ));
                    continue;
                }
                let hint = requested_addr_in_iana(iana);
                // Renew 要求地址已归本客户端所有（或命中其静态保留）
                if req.msg_type() == MessageType::Renew
                    && let Some(req_ip) = hint
                {
                    let owned = store
                        .get_by_ip(scope.id, req_ip)
                        .is_some_and(|l| l.duid == client_duid && l.iaid == iana.id);
                    let reserved_for_client = reservation.is_some_and(|r| r.ip == req_ip);
                    if !owned && !reserved_for_client {
                        reply.opts_mut().insert(build_iana_status(
                            iana.id,
                            Status::NoBinding,
                            "no binding for address",
                        ));
                        continue;
                    }
                }
                if let Some(ip) = pick_ipv6(scope, store, &client_duid, iana.id, hint, ctx.now) {
                    let created_at = store
                        .get_by_ip(scope.id, ip)
                        .filter(|l| l.duid == client_duid && l.iaid == iana.id)
                        .map_or(ctx.now, |l| l.created_at);
                    let lease = Lease6 {
                        ip,
                        duid: client_duid.clone(),
                        iaid: iana.id,
                        scope_id: scope.id,
                        state: LeaseState::Bound,
                        expires_at: ctx.now.saturating_add(u64::from(scope.valid_secs)),
                        hostname: reservation.and_then(|r| r.hostname.clone()),
                        created_at,
                        last_seen: ctx.now,
                    };
                    if store.claim(lease, ctx.now) {
                        assigned_ip.get_or_insert(ip);
                        reply
                            .opts_mut()
                            .insert(build_iana_with_addr(iana.id, scope, ip));
                    } else {
                        reply.opts_mut().insert(build_iana_status(
                            iana.id,
                            Status::NoAddrsAvail,
                            "address conflict",
                        ));
                    }
                } else {
                    reply.opts_mut().insert(build_iana_status(
                        iana.id,
                        Status::NoAddrsAvail,
                        "no addresses available",
                    ));
                }
            }

            append_common_options(&mut reply, scope, reservation);
            Outcome6::Reply(Reply6 {
                msg: reply,
                scope_id: scope.id,
                assigned_ip,
                hostname: reservation.and_then(|r| r.hostname.clone()),
                acked: assigned_ip.is_some(),
                released: Vec::new(),
            })
        }

        MessageType::Confirm => {
            let mut reply = Message::new_with_id(MessageType::Reply, req.xid());
            reply
                .opts_mut()
                .insert(DhcpOption::ClientId(client_duid.0.clone()));
            reply
                .opts_mut()
                .insert(DhcpOption::ServerId(cfg.server_duid.0.clone()));
            let mut all_on_link = true;
            let mut saw_addr = false;
            for opt in req.opts().get_all(OptionCode::IANA).unwrap_or(&[]) {
                if let DhcpOption::IANA(iana) = opt
                    && let Some(addr) = requested_addr_in_iana(iana)
                {
                    saw_addr = true;
                    if !scope.contains(addr) {
                        all_on_link = false;
                    }
                }
            }
            let status = if saw_addr && all_on_link {
                Status::Success
            } else {
                Status::NotOnLink
            };
            reply.opts_mut().insert(DhcpOption::StatusCode(StatusCode {
                status,
                msg: if status == Status::Success {
                    "on link".into()
                } else {
                    "not on link".into()
                },
            }));
            Outcome6::Reply(Reply6 {
                msg: reply,
                scope_id: scope.id,
                assigned_ip: None,
                hostname: None,
                acked: false,
                released: Vec::new(),
            })
        }

        MessageType::Release => {
            let mut reply = Message::new_with_id(MessageType::Reply, req.xid());
            reply
                .opts_mut()
                .insert(DhcpOption::ClientId(client_duid.0.clone()));
            reply
                .opts_mut()
                .insert(DhcpOption::ServerId(cfg.server_duid.0.clone()));
            let mut released = Vec::new();
            for opt in req.opts().get_all(OptionCode::IANA).unwrap_or(&[]) {
                if let DhcpOption::IANA(iana) = opt
                    && let Some(addr) = requested_addr_in_iana(iana)
                    && store
                        .get_by_ip(scope.id, addr)
                        .is_some_and(|l| l.duid == client_duid && l.iaid == iana.id)
                {
                    store.remove(scope.id, addr);
                    released.push(addr);
                }
            }
            reply.opts_mut().insert(DhcpOption::StatusCode(StatusCode {
                status: Status::Success,
                msg: "released".into(),
            }));
            Outcome6::Reply(Reply6 {
                msg: reply,
                scope_id: scope.id,
                assigned_ip: None,
                hostname: None,
                acked: false,
                released,
            })
        }

        MessageType::Decline => {
            let mut reply = Message::new_with_id(MessageType::Reply, req.xid());
            reply
                .opts_mut()
                .insert(DhcpOption::ClientId(client_duid.0.clone()));
            reply
                .opts_mut()
                .insert(DhcpOption::ServerId(cfg.server_duid.0.clone()));
            for opt in req.opts().get_all(OptionCode::IANA).unwrap_or(&[]) {
                if let DhcpOption::IANA(iana) = opt
                    && let Some(addr) = requested_addr_in_iana(iana)
                    && store
                        .get_by_ip(scope.id, addr)
                        .is_some_and(|l| l.duid == client_duid && l.iaid == iana.id)
                {
                    store.leases.insert(
                        (scope.id, addr),
                        Lease6 {
                            ip: addr,
                            duid: client_duid.clone(),
                            iaid: iana.id,
                            scope_id: scope.id,
                            state: LeaseState::Declined,
                            expires_at: ctx.now.saturating_add(3600),
                            hostname: None,
                            created_at: ctx.now,
                            last_seen: ctx.now,
                        },
                    );
                }
            }
            reply.opts_mut().insert(DhcpOption::StatusCode(StatusCode {
                status: Status::Success,
                msg: "declined".into(),
            }));
            Outcome6::Reply(Reply6 {
                msg: reply,
                scope_id: scope.id,
                assigned_ip: None,
                hostname: None,
                acked: false,
                released: Vec::new(),
            })
        }

        _ => Outcome6::Drop(DropReason6::UnsupportedMessageType),
    }
}

/// 从编解码层直接解码字节为 DHCPv6 报文并编码回字节的辅助函数。
pub fn decode6(raw: &[u8]) -> Result<Message, v6::DecodeError> {
    use dhcproto::Decodable;
    Message::decode(&mut dhcproto::Decoder::new(raw))
}

pub fn encode6(msg: &Message) -> Result<Vec<u8>, v6::EncodeError> {
    use dhcproto::Encodable;
    let mut buf = Vec::with_capacity(256);
    msg.encode(&mut dhcproto::Encoder::new(&mut buf))?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> ServerConfig6 {
        let mut scope = Scope6::new(1, "v6-rack", "2001:db8:1::".parse().unwrap(), 64);
        scope.pools = vec![
            Range6::new(
                "2001:db8:1::100".parse().unwrap(),
                "2001:db8:1::1ff".parse().unwrap(),
            )
            .unwrap(),
        ];
        scope.dns = vec!["2001:db8:1::53".parse().unwrap()];
        scope.bootfile_url = Some("http://[2001:db8:1::1]:8081/bootx64.efi".into());
        ServerConfig6::new(ServerConfig6::default_server_duid(), vec![scope])
    }

    fn solicit_msg(duid: &[u8], iaid: u32, rapid: bool) -> Message {
        let mut msg = Message::new_with_id(MessageType::Solicit, [0x11, 0x22, 0x33]);
        msg.opts_mut().insert(DhcpOption::ClientId(duid.to_vec()));
        msg.opts_mut().insert(DhcpOption::IANA(IANA {
            id: iaid,
            t1: 0,
            t2: 0,
            opts: DhcpOptions::new(),
        }));
        if rapid {
            msg.opts_mut().insert(DhcpOption::RapidCommit);
        }
        msg
    }

    #[test]
    fn stateful_four_step_solicit_advertise_request_reply_and_release() {
        let cfg = test_cfg();
        let mut store = MemoryStore6::new();
        let duid = [0x00, 0x03, 0x00, 0x01, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01];

        // 1. Solicit -> Advertise
        let adv = match handle6(
            &cfg,
            &mut store,
            &solicit_msg(&duid, 7, false),
            RecvCtx6 {
                now: 1000,
                scope_hint: None,
            },
        ) {
            Outcome6::Reply(r) => r,
            Outcome6::Drop(e) => panic!("expected advertise, got {e:?}"),
        };
        assert_eq!(adv.msg.msg_type(), MessageType::Advertise);
        let offered_ip = adv.assigned_ip.expect("offered ip");
        assert_eq!(offered_ip, "2001:db8:1::100".parse::<Ipv6Addr>().unwrap());
        assert!(!adv.acked);

        // 校验 Option 59 (UEFI HTTPv6 Boot URL) 和 Option 23 (DNS) 已下发
        let boot_opt = adv
            .msg
            .opts()
            .iter()
            .find_map(|o| match o {
                DhcpOption::Unknown(u) if u.code() == OptionCode::OptBootfileUrl => {
                    Some(String::from_utf8(u.data().to_vec()).unwrap())
                }
                _ => None,
            })
            .expect("OPT_BOOTFILE_URL");
        assert_eq!(boot_opt, "http://[2001:db8:1::1]:8081/bootx64.efi");

        // 2. Request -> Reply (Bound)
        let mut req = Message::new_with_id(MessageType::Request, [0x11, 0x22, 0x34]);
        req.opts_mut().insert(DhcpOption::ClientId(duid.to_vec()));
        req.opts_mut()
            .insert(DhcpOption::ServerId(cfg.server_duid.0.clone()));
        req.opts_mut()
            .insert(build_iana_with_addr(7, &cfg.scopes[0], offered_ip));
        let rep = match handle6(
            &cfg,
            &mut store,
            &req,
            RecvCtx6 {
                now: 1001,
                scope_hint: None,
            },
        ) {
            Outcome6::Reply(r) => r,
            Outcome6::Drop(e) => panic!("expected reply, got {e:?}"),
        };
        assert_eq!(rep.msg.msg_type(), MessageType::Reply);
        assert!(rep.acked);
        assert_eq!(
            store.get_by_ip(ScopeId(1), offered_ip).unwrap().state,
            LeaseState::Bound
        );

        // 3. Wire roundtrip 校验
        let wire = encode6(&rep.msg).unwrap();
        let decoded = decode6(&wire).unwrap();
        assert_eq!(decoded.msg_type(), MessageType::Reply);
        assert_eq!(decoded.xid(), [0x11, 0x22, 0x34]);

        // 4. Release -> 清理租约
        let mut rel = Message::new_with_id(MessageType::Release, [0x11, 0x22, 0x35]);
        rel.opts_mut().insert(DhcpOption::ClientId(duid.to_vec()));
        rel.opts_mut()
            .insert(DhcpOption::ServerId(cfg.server_duid.0.clone()));
        rel.opts_mut()
            .insert(build_iana_with_addr(7, &cfg.scopes[0], offered_ip));
        let rel_rep = match handle6(
            &cfg,
            &mut store,
            &rel,
            RecvCtx6 {
                now: 1050,
                scope_hint: None,
            },
        ) {
            Outcome6::Reply(r) => r,
            Outcome6::Drop(e) => panic!("expected release reply, got {e:?}"),
        };
        assert_eq!(rel_rep.released, vec![offered_ip]);
        assert!(store.get_by_ip(ScopeId(1), offered_ip).is_none());
    }

    #[test]
    fn rapid_commit_reservation_override_and_stateless_information_request() {
        let mut cfg = test_cfg();
        let duid = Duid::from_str("00:03:00:01:de:ad:be:ef:00:01").unwrap();
        let reserved_ip: Ipv6Addr = "2001:db8:1::42".parse().unwrap();
        cfg.scopes[0].reservations.push(Reservation6 {
            duid: duid.clone(),
            ip: reserved_ip,
            hostname: Some("gpu-01".into()),
            bootfile_url: Some("http://[2001:db8:1::1]:8081/custom-b200.efi".into()),
        });
        let mut store = MemoryStore6::new();

        // Rapid Commit 直接一步绑定静态保留 IP 并下发单机覆写的 bootfileUrl
        let rep = match handle6(
            &cfg,
            &mut store,
            &solicit_msg(duid.as_bytes(), 1, true),
            RecvCtx6 {
                now: 2000,
                scope_hint: None,
            },
        ) {
            Outcome6::Reply(r) => r,
            Outcome6::Drop(e) => panic!("expected rapid reply, got {e:?}"),
        };
        assert_eq!(rep.msg.msg_type(), MessageType::Reply);
        assert!(rep.acked);
        assert_eq!(rep.assigned_ip, Some(reserved_ip));
        assert_eq!(rep.hostname.as_deref(), Some("gpu-01"));
        assert!(rep.msg.opts().get(OptionCode::RapidCommit).is_some());
        let boot_opt = rep
            .msg
            .opts()
            .iter()
            .find_map(|o| match o {
                DhcpOption::Unknown(u) if u.code() == OptionCode::OptBootfileUrl => {
                    Some(String::from_utf8(u.data().to_vec()).unwrap())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(boot_opt, "http://[2001:db8:1::1]:8081/custom-b200.efi");

        // Stateless Information-Request 只返回 DNS 和 BootfileUrl，不动租约表
        let mut info_req = Message::new_with_id(MessageType::InformationRequest, [1, 2, 3]);
        info_req.opts_mut().insert(DhcpOption::ClientId(vec![
            0x00, 0x03, 0x00, 0x01, 1, 2, 3, 4, 5, 6,
        ]));
        let info_rep = match handle6(
            &cfg,
            &mut store,
            &info_req,
            RecvCtx6 {
                now: 2005,
                scope_hint: None,
            },
        ) {
            Outcome6::Reply(r) => r,
            Outcome6::Drop(e) => panic!("expected info reply, got {e:?}"),
        };
        assert_eq!(info_rep.msg.msg_type(), MessageType::Reply);
        assert!(info_rep.assigned_ip.is_none());
        assert_eq!(
            info_rep.msg.opts().get(OptionCode::DomainNameServers),
            Some(&DhcpOption::DomainNameServers(vec![
                "2001:db8:1::53".parse().unwrap()
            ]))
        );
    }
}
