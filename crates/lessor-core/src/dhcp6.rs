//! DHCPv6 核心决策逻辑（RFC 8415 + RFC 5970 UEFI HTTPv6 Boot + Relay + IA_PD）。
//!
//! 与 DHCPv4 核心保持同一原则：纯函数、无 IO、无 async、不读时钟。
//! 支持：
//! - 有状态地址分配（`Solicit` / `Advertise` / `Request` / `Renew` / `Rebind` / `Confirm` / `Release` / `Decline`）；
//! - Rapid Commit（Option 14）二步快速分配；
//! - 前缀委派（IA_PD / IA_Prefix，RFC 8415 §21.21）；
//! - 跨三层中继（`Relay-Forw` / `Relay-Repl`，按 `link-address` 匹配作用域并透传 Option 18 `Interface-Id`）；
//! - 无状态配置下发（`InformationRequest` -> DNS Option 23 + UEFI HTTPv6 Boot Option 59）；
//! - 按 DUID 的静态保留与单机 `bootfileUrl` 覆写；
//! - `LeaseStore6` 存储抽象，统一对接内存、SQLite 与共享 PostgreSQL。

use std::collections::HashMap;
use std::fmt;
use std::net::Ipv6Addr;
use std::str::FromStr;

use dhcproto::v6::{
    self, DhcpOption, DhcpOptions, IAAddr, IANA, IAPD, IAPrefix, Message, MessageType, OptionCode,
    Status, StatusCode, UnknownOption,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::lease::{LeaseState, UnixTime};
use crate::scope::ScopeId;

const MAX_RELAY_DEPTH: usize = 8;
const OPT_RELAY_MSG: u16 = 9;
const OPT_INTERFACE_ID: u16 = 18;
const MSG_RELAY_FORW: u8 = 12;
const MSG_RELAY_REPL: u8 = 13;

/// DHCPv6 客户端/服务端唯一标识（DUID，RFC 8415 §11）。
/// 序列化为小写十六进制字符串，便于在 JSON 配置和 REST API 中直接读写。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Duid(pub Vec<u8>);

impl Duid {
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

fn default_host_prefix_len() -> u8 {
    128
}

/// 一个 IPv6 作用域配置（同时支持 IA_NA 地址分配、IA_PD 前缀委派与无状态配置）。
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
    /// 可选 IA_PD 前缀委派池基前缀（例如 `2001:db8:200::`）。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub pd_prefix: Option<Ipv6Addr>,
    /// 可选 IA_PD 基前缀长度（例如 `48`）。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub pd_prefix_len: Option<u8>,
    /// 每次委派给客户端的子前缀长度（例如 `56` 或 `64`，须严格大于 `pd_prefix_len`）。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub pd_delegated_len: Option<u8>,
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
            pd_prefix: None,
            pd_prefix_len: None,
            pd_delegated_len: None,
        }
    }

    pub fn mask_for(prefix_len: u8) -> u128 {
        if prefix_len == 0 {
            0
        } else if prefix_len >= 128 {
            u128::MAX
        } else {
            u128::MAX << (128 - u32::from(prefix_len))
        }
    }

    pub fn mask(&self) -> u128 {
        Self::mask_for(self.prefix_len)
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

    pub fn pd_config(&self) -> Option<(Ipv6Addr, u8, u8)> {
        let base = self.pd_prefix?;
        let base_len = self.pd_prefix_len?;
        let del_len = self.pd_delegated_len?;
        Some((base, base_len, del_len))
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
        let pd_any = self.pd_prefix.is_some()
            || self.pd_prefix_len.is_some()
            || self.pd_delegated_len.is_some();
        if pd_any {
            match self.pd_config() {
                Some((_, base_len, del_len)) => {
                    if base_len == 0 || base_len >= del_len || del_len > 128 {
                        errs.push(format!(
                            "IA_PD 前缀长度配置无效：基前缀 /{base_len} 必须小于委派长度 /{del_len}（≤128）"
                        ));
                    }
                }
                None => errs.push(
                    "IA_PD 配置不完整，须同时指定 pdPrefix、pdPrefixLen 与 pdDelegatedLen".into(),
                ),
            }
        }
        if !self.stateless_only
            && self.pools.is_empty()
            && self.reservations.is_empty()
            && self.pd_config().is_none()
        {
            errs.push("有状态 DHCPv6 作用域至少需要地址池、静态保留或 IA_PD 前缀委派池".into());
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

/// 一条 DHCPv6 租约（`prefix_len == 128` 为 IA_NA 单主机地址，`< 128` 为 IA_PD 委派前缀）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lease6 {
    pub ip: Ipv6Addr,
    #[serde(default = "default_host_prefix_len")]
    pub prefix_len: u8,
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

/// DHCPv6 租约存储抽象（由内存、SQLite 与 PostgreSQL 共同实现）。
pub trait LeaseStore6 {
    fn get_by_ip(&self, scope: ScopeId, ip: Ipv6Addr) -> Option<Lease6>;
    fn get_by_client(&self, scope: ScopeId, duid: &Duid, iaid: u32) -> Option<Lease6>;
    fn claim(&mut self, lease: Lease6, now: UnixTime) -> bool;
    fn remove(&mut self, scope: ScopeId, ip: Ipv6Addr) -> Option<Lease6>;
    fn all(&self) -> Vec<Lease6>;
    fn reap(&mut self, now: UnixTime) -> usize;
    fn clear_scope(&mut self, scope: ScopeId) -> usize;
    fn used_in(&self, scope: ScopeId, now: UnixTime) -> u64;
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
}

impl LeaseStore6 for MemoryStore6 {
    fn get_by_ip(&self, scope: ScopeId, ip: Ipv6Addr) -> Option<Lease6> {
        self.leases.get(&(scope, ip)).cloned()
    }

    fn get_by_client(&self, scope: ScopeId, duid: &Duid, iaid: u32) -> Option<Lease6> {
        self.leases
            .values()
            .filter(|l| l.scope_id == scope && &l.duid == duid && l.iaid == iaid)
            .max_by_key(|l| (l.state != LeaseState::Declined, l.last_seen))
            .cloned()
    }

    fn claim(&mut self, lease: Lease6, now: UnixTime) -> bool {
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

    fn remove(&mut self, scope: ScopeId, ip: Ipv6Addr) -> Option<Lease6> {
        self.leases.remove(&(scope, ip))
    }

    fn all(&self) -> Vec<Lease6> {
        let mut out: Vec<Lease6> = self.leases.values().cloned().collect();
        out.sort_by_key(|l| (l.scope_id, l.ip));
        out
    }

    fn reap(&mut self, now: UnixTime) -> usize {
        let before = self.leases.len();
        self.leases.retain(|_, l| !l.is_expired(now));
        before - self.leases.len()
    }

    fn clear_scope(&mut self, scope: ScopeId) -> usize {
        let before = self.leases.len();
        self.leases.retain(|(sid, _), _| *sid != scope);
        before - self.leases.len()
    }

    fn used_in(&self, scope: ScopeId, now: UnixTime) -> u64 {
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

    /// 默认 DUID-EN 标识。
    pub fn default_server_duid() -> Duid {
        Duid(vec![
            0x00, 0x02, 0x00, 0x00, 0x00, 0x00, b'l', b'e', b's', b's', b'o', b'r', b'6',
        ])
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RecvCtx6 {
    pub now: UnixTime,
    /// 可选指定接收该报文的作用域 ID（直连监听用）。
    pub scope_hint: Option<ScopeId>,
    /// 来自 Relay-Forw 的 `link-address`（跨三层中继选作用域优先匹配它）。
    pub link_addr: Option<Ipv6Addr>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason6 {
    MissingClientId,
    WrongServerId,
    UnsupportedMessageType,
    NoMatchingScope,
    ScopeDisabled,
    MalformedRelay,
}

#[derive(Clone, Debug)]
pub struct Reply6 {
    pub msg: Message,
    pub scope_id: ScopeId,
    pub assigned_ip: Option<Ipv6Addr>,
    pub delegated_prefix: Option<(Ipv6Addr, u8)>,
    pub hostname: Option<String>,
    pub acked: bool,
    pub released: Vec<Ipv6Addr>,
}

#[derive(Clone, Debug)]
pub enum Outcome6 {
    Reply(Reply6),
    Drop(DropReason6),
}

/// 原始 UDP 报文级处理结果（统一支持直连客户端与 Relay-Forw / Relay-Repl）。
#[derive(Clone, Debug)]
pub enum WireOutcome6 {
    Reply {
        bytes: Vec<u8>,
        is_relayed: bool,
        reply: Reply6,
    },
    Drop(DropReason6),
}

fn select_scope(
    cfg: &ServerConfig6,
    hint: Option<ScopeId>,
    link_addr: Option<Ipv6Addr>,
) -> Result<&Scope6, DropReason6> {
    if let Some(link) = link_addr
        && !link.is_unspecified()
        && !link.is_unicast_link_local()
    {
        let matched = cfg
            .scopes
            .iter()
            .filter(|s| s.contains(link))
            .max_by_key(|s| s.prefix_len);
        if let Some(s) = matched {
            return if s.enabled {
                Ok(s)
            } else {
                Err(DropReason6::ScopeDisabled)
            };
        }
        return Err(DropReason6::NoMatchingScope);
    }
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
    store: &dyn LeaseStore6,
    duid: &Duid,
    iaid: u32,
    requested: Option<Ipv6Addr>,
    now: UnixTime,
) -> Option<Ipv6Addr> {
    if let Some(res) = scope.reservation_for(duid) {
        let ok = match store.get_by_ip(scope.id, res.ip) {
            None => true,
            Some(l) => l.duid == *duid || l.is_available_for_others(now),
        };
        return ok.then_some(res.ip);
    }

    if let Some(existing) = store.get_by_client(scope.id, duid, iaid)
        && existing.prefix_len == 128
        && existing.state != LeaseState::Declined
        && scope.is_in_pool(existing.ip)
        && !scope.is_reserved_ip(existing.ip)
    {
        return Some(existing.ip);
    }

    if let Some(hint) = requested
        && scope.is_in_pool(hint)
        && !scope.is_reserved_ip(hint)
        && store
            .get_by_ip(scope.id, hint)
            .is_none_or(|l| l.is_available_for_others(now) || (l.duid == *duid && l.iaid == iaid))
    {
        return Some(hint);
    }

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

fn pick_pd_prefix(
    scope: &Scope6,
    store: &dyn LeaseStore6,
    duid: &Duid,
    iaid: u32,
    requested: Option<Ipv6Addr>,
    now: UnixTime,
) -> Option<(Ipv6Addr, u8)> {
    let (base, base_len, del_len) = scope.pd_config()?;
    if base_len == 0 || base_len >= del_len || del_len > 128 {
        return None;
    }
    let base_mask = Scope6::mask_for(base_len);
    let del_mask = Scope6::mask_for(del_len);
    let base_net = u128::from(base) & base_mask;
    let shift = 128 - u32::from(del_len);
    let step: u128 = 1u128.checked_shl(shift)?;
    let count_bits = u32::from(del_len - base_len);
    let max_prefixes: u128 = if count_bits >= 16 {
        65_536
    } else {
        1u128 << count_bits
    };

    // 1. 沿用客户端既有 IA_PD 租约
    if let Some(existing) = store.get_by_client(scope.id, duid, iaid)
        && existing.prefix_len == del_len
        && existing.state != LeaseState::Declined
        && (u128::from(existing.ip) & base_mask) == base_net
    {
        return Some((existing.ip, del_len));
    }

    // 2. 满足客户端偏好的前缀
    if let Some(hint) = requested {
        let aligned = Ipv6Addr::from(u128::from(hint) & del_mask);
        if (u128::from(aligned) & base_mask) == base_net
            && store.get_by_ip(scope.id, aligned).is_none_or(|l| {
                l.is_available_for_others(now) || (l.duid == *duid && l.iaid == iaid)
            })
        {
            return Some((aligned, del_len));
        }
    }

    // 3. 顺序分配可用子前缀
    for idx in 0..max_prefixes {
        let Some(offset) = idx.checked_mul(step) else {
            break;
        };
        let candidate = Ipv6Addr::from(base_net.wrapping_add(offset));
        if (u128::from(candidate) & base_mask) != base_net {
            break;
        }
        if store
            .get_by_ip(scope.id, candidate)
            .is_none_or(|l| l.is_available_for_others(now))
        {
            return Some((candidate, del_len));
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

fn build_iapd_with_prefix(
    iaid: u32,
    scope: &Scope6,
    prefix_ip: Ipv6Addr,
    prefix_len: u8,
) -> DhcpOption {
    let mut opts = DhcpOptions::new();
    opts.insert(DhcpOption::IAPrefix(IAPrefix {
        preferred_lifetime: scope.preferred_secs,
        valid_lifetime: scope.valid_secs,
        prefix_len,
        prefix_ip,
        opts: DhcpOptions::new(),
    }));
    DhcpOption::IAPD(IAPD {
        id: iaid,
        t1: scope.preferred_secs / 2,
        t2: (scope.preferred_secs / 5) * 4,
        opts,
    })
}

fn build_iapd_status(iaid: u32, status: Status, msg: &str) -> DhcpOption {
    let mut opts = DhcpOptions::new();
    opts.insert(DhcpOption::StatusCode(StatusCode {
        status,
        msg: msg.to_owned(),
    }));
    DhcpOption::IAPD(IAPD {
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

fn requested_prefix_in_iapd(iapd: &IAPD) -> Option<Ipv6Addr> {
    iapd.opts.iter().find_map(|o| match o {
        DhcpOption::IAPrefix(p) if !p.prefix_ip.is_unspecified() => Some(p.prefix_ip),
        _ => None,
    })
}

/// 处理一条已解码的 DHCPv6 客户端报文（直连或已剥离 Relay-Forw 外壳）。
pub fn handle6(
    cfg: &ServerConfig6,
    store: &mut dyn LeaseStore6,
    req: &Message,
    ctx: RecvCtx6,
) -> Outcome6 {
    let Some(client_duid) = client_duid_of(req) else {
        return Outcome6::Drop(DropReason6::MissingClientId);
    };

    if let Some(sid) = server_duid_of(req)
        && sid != cfg.server_duid.as_bytes()
    {
        return Outcome6::Drop(DropReason6::WrongServerId);
    }

    let scope = match select_scope(cfg, ctx.scope_hint, ctx.link_addr) {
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
                delegated_prefix: None,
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

            let mut assigned_ip = None;
            for opt in req.opts().get_all(OptionCode::IANA).unwrap_or(&[]) {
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
                    let created_at = store
                        .get_by_ip(scope.id, ip)
                        .filter(|l| l.duid == client_duid && l.iaid == iana.id)
                        .map_or(ctx.now, |l| l.created_at);
                    let lease = Lease6 {
                        ip,
                        prefix_len: 128,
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

            let mut delegated_prefix = None;
            for opt in req.opts().get_all(OptionCode::IAPD).unwrap_or(&[]) {
                let DhcpOption::IAPD(iapd) = opt else {
                    continue;
                };
                let hint = requested_prefix_in_iapd(iapd);
                if let Some((pfx, pfx_len)) =
                    pick_pd_prefix(scope, store, &client_duid, iapd.id, hint, ctx.now)
                {
                    let created_at = store
                        .get_by_ip(scope.id, pfx)
                        .filter(|l| l.duid == client_duid && l.iaid == iapd.id)
                        .map_or(ctx.now, |l| l.created_at);
                    let lease = Lease6 {
                        ip: pfx,
                        prefix_len: pfx_len,
                        duid: client_duid.clone(),
                        iaid: iapd.id,
                        scope_id: scope.id,
                        state: lease_state,
                        expires_at: ctx.now.saturating_add(ttl),
                        hostname: reservation.and_then(|r| r.hostname.clone()),
                        created_at,
                        last_seen: ctx.now,
                    };
                    if store.claim(lease, ctx.now) {
                        delegated_prefix.get_or_insert((pfx, pfx_len));
                        reply
                            .opts_mut()
                            .insert(build_iapd_with_prefix(iapd.id, scope, pfx, pfx_len));
                    } else {
                        reply.opts_mut().insert(build_iapd_status(
                            iapd.id,
                            Status::NoPrefixAvail,
                            "prefix unavailable",
                        ));
                    }
                } else {
                    reply.opts_mut().insert(build_iapd_status(
                        iapd.id,
                        Status::NoPrefixAvail,
                        "no prefixes available",
                    ));
                }
            }

            append_common_options(&mut reply, scope, reservation);
            Outcome6::Reply(Reply6 {
                msg: reply,
                scope_id: scope.id,
                assigned_ip,
                delegated_prefix,
                hostname: reservation.and_then(|r| r.hostname.clone()),
                acked: rapid && (assigned_ip.is_some() || delegated_prefix.is_some()),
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
            for opt in req.opts().get_all(OptionCode::IANA).unwrap_or(&[]) {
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
                        prefix_len: 128,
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

            let mut delegated_prefix = None;
            for opt in req.opts().get_all(OptionCode::IAPD).unwrap_or(&[]) {
                let DhcpOption::IAPD(iapd) = opt else {
                    continue;
                };
                let hint = requested_prefix_in_iapd(iapd);
                if req.msg_type() == MessageType::Renew
                    && let Some(req_pfx) = hint
                {
                    let owned = store
                        .get_by_ip(scope.id, req_pfx)
                        .is_some_and(|l| l.duid == client_duid && l.iaid == iapd.id);
                    if !owned {
                        reply.opts_mut().insert(build_iapd_status(
                            iapd.id,
                            Status::NoBinding,
                            "no binding for prefix",
                        ));
                        continue;
                    }
                }
                if let Some((pfx, pfx_len)) =
                    pick_pd_prefix(scope, store, &client_duid, iapd.id, hint, ctx.now)
                {
                    let created_at = store
                        .get_by_ip(scope.id, pfx)
                        .filter(|l| l.duid == client_duid && l.iaid == iapd.id)
                        .map_or(ctx.now, |l| l.created_at);
                    let lease = Lease6 {
                        ip: pfx,
                        prefix_len: pfx_len,
                        duid: client_duid.clone(),
                        iaid: iapd.id,
                        scope_id: scope.id,
                        state: LeaseState::Bound,
                        expires_at: ctx.now.saturating_add(u64::from(scope.valid_secs)),
                        hostname: reservation.and_then(|r| r.hostname.clone()),
                        created_at,
                        last_seen: ctx.now,
                    };
                    if store.claim(lease, ctx.now) {
                        delegated_prefix.get_or_insert((pfx, pfx_len));
                        reply
                            .opts_mut()
                            .insert(build_iapd_with_prefix(iapd.id, scope, pfx, pfx_len));
                    } else {
                        reply.opts_mut().insert(build_iapd_status(
                            iapd.id,
                            Status::NoPrefixAvail,
                            "prefix conflict",
                        ));
                    }
                } else {
                    reply.opts_mut().insert(build_iapd_status(
                        iapd.id,
                        Status::NoPrefixAvail,
                        "no prefixes available",
                    ));
                }
            }

            append_common_options(&mut reply, scope, reservation);
            Outcome6::Reply(Reply6 {
                msg: reply,
                scope_id: scope.id,
                assigned_ip,
                delegated_prefix,
                hostname: reservation.and_then(|r| r.hostname.clone()),
                acked: assigned_ip.is_some() || delegated_prefix.is_some(),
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
                delegated_prefix: None,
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
            for opt in req.opts().get_all(OptionCode::IAPD).unwrap_or(&[]) {
                if let DhcpOption::IAPD(iapd) = opt
                    && let Some(pfx) = requested_prefix_in_iapd(iapd)
                    && store
                        .get_by_ip(scope.id, pfx)
                        .is_some_and(|l| l.duid == client_duid && l.iaid == iapd.id)
                {
                    store.remove(scope.id, pfx);
                    released.push(pfx);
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
                delegated_prefix: None,
                hostname: reservation.and_then(|r| r.hostname.clone()),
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
                    let _ = store.claim(
                        Lease6 {
                            ip: addr,
                            prefix_len: 128,
                            duid: client_duid.clone(),
                            iaid: iana.id,
                            scope_id: scope.id,
                            state: LeaseState::Declined,
                            expires_at: ctx.now.saturating_add(3600),
                            hostname: None,
                            created_at: ctx.now,
                            last_seen: ctx.now,
                        },
                        ctx.now,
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
                delegated_prefix: None,
                hostname: None,
                acked: false,
                released: Vec::new(),
            })
        }

        _ => Outcome6::Drop(DropReason6::UnsupportedMessageType),
    }
}

// ---------- RFC 8415 §9 Relay-Forw / Relay-Repl 编解码与封装 ----------

#[derive(Clone, Debug)]
struct RelayHeader {
    hop_count: u8,
    link_addr: Ipv6Addr,
    peer_addr: Ipv6Addr,
    interface_id: Option<Vec<u8>>,
}

fn parse_relay_forw(raw: &[u8]) -> Option<(RelayHeader, &[u8])> {
    if raw.len() < 34 || raw[0] != MSG_RELAY_FORW {
        return None;
    }
    let hop_count = raw[1];
    let link_bytes: [u8; 16] = raw[2..18].try_into().ok()?;
    let peer_bytes: [u8; 16] = raw[18..34].try_into().ok()?;
    let mut pos = 34;
    let mut relay_msg: Option<&[u8]> = None;
    let mut interface_id: Option<Vec<u8>> = None;
    while pos + 4 <= raw.len() {
        let code = u16::from_be_bytes([raw[pos], raw[pos + 1]]);
        let len = usize::from(u16::from_be_bytes([raw[pos + 2], raw[pos + 3]]));
        pos += 4;
        if pos + len > raw.len() {
            return None;
        }
        let val = &raw[pos..pos + len];
        match code {
            OPT_RELAY_MSG => relay_msg = Some(val),
            OPT_INTERFACE_ID => interface_id = Some(val.to_vec()),
            _ => {}
        }
        pos += len;
    }
    let inner = relay_msg?;
    Some((
        RelayHeader {
            hop_count,
            link_addr: Ipv6Addr::from(link_bytes),
            peer_addr: Ipv6Addr::from(peer_bytes),
            interface_id,
        },
        inner,
    ))
}

/// 将内层响应包逐层封装为 `Relay-Repl`（RFC 8415 §19.1.2）。
pub fn wrap_relay_repl(
    hop_count: u8,
    link_addr: Ipv6Addr,
    peer_addr: Ipv6Addr,
    interface_id: Option<&[u8]>,
    inner: &[u8],
) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(34 + 4 + inner.len() + interface_id.map_or(0, |id| 4 + id.len()));
    out.push(MSG_RELAY_REPL);
    out.push(hop_count);
    out.extend_from_slice(&link_addr.octets());
    out.extend_from_slice(&peer_addr.octets());
    if let Some(id) = interface_id {
        out.extend_from_slice(&OPT_INTERFACE_ID.to_be_bytes());
        out.extend_from_slice(&(id.len() as u16).to_be_bytes());
        out.extend_from_slice(id);
    }
    out.extend_from_slice(&OPT_RELAY_MSG.to_be_bytes());
    out.extend_from_slice(&(inner.len() as u16).to_be_bytes());
    out.extend_from_slice(inner);
    out
}

/// 构造一条 `Relay-Forw` 报文（便于测试与工具模拟跨三层 DHCPv6 中继）。
pub fn wrap_relay_forw(
    hop_count: u8,
    link_addr: Ipv6Addr,
    peer_addr: Ipv6Addr,
    interface_id: Option<&[u8]>,
    inner: &[u8],
) -> Vec<u8> {
    let mut out = wrap_relay_repl(hop_count, link_addr, peer_addr, interface_id, inner);
    out[0] = MSG_RELAY_FORW;
    out
}

/// 处理原始 DHCPv6 UDP 负载：自动识别直连报文与多层 `Relay-Forw`，并返回可直接发送的字节流。
pub fn handle6_wire(
    cfg: &ServerConfig6,
    store: &mut dyn LeaseStore6,
    raw: &[u8],
    now: UnixTime,
    scope_hint: Option<ScopeId>,
) -> WireOutcome6 {
    let mut relays = Vec::new();
    let mut cur = raw;
    while cur.first().copied() == Some(MSG_RELAY_FORW) {
        if relays.len() >= MAX_RELAY_DEPTH {
            return WireOutcome6::Drop(DropReason6::MalformedRelay);
        }
        let Some((hdr, inner)) = parse_relay_forw(cur) else {
            return WireOutcome6::Drop(DropReason6::MalformedRelay);
        };
        relays.push(hdr);
        cur = inner;
    }

    let Ok(req) = decode6(cur) else {
        return WireOutcome6::Drop(DropReason6::MalformedRelay);
    };

    // 最内层非零非链路本地 link-address 决定目标网段
    let link_addr = relays
        .iter()
        .rev()
        .map(|r| r.link_addr)
        .find(|a| !a.is_unspecified() && !a.is_unicast_link_local());

    match handle6(
        cfg,
        store,
        &req,
        RecvCtx6 {
            now,
            scope_hint,
            link_addr,
        },
    ) {
        Outcome6::Drop(r) => WireOutcome6::Drop(r),
        Outcome6::Reply(reply) => {
            let Ok(mut payload) = encode6(&reply.msg) else {
                return WireOutcome6::Drop(DropReason6::MalformedRelay);
            };
            let is_relayed = !relays.is_empty();
            for hdr in relays.iter().rev() {
                payload = wrap_relay_repl(
                    hdr.hop_count,
                    hdr.link_addr,
                    hdr.peer_addr,
                    hdr.interface_id.as_deref(),
                    &payload,
                );
            }
            WireOutcome6::Reply {
                bytes: payload,
                is_relayed,
                reply,
            }
        }
    }
}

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
        scope.pd_prefix = Some("2001:db8:200::".parse().unwrap());
        scope.pd_prefix_len = Some(48);
        scope.pd_delegated_len = Some(56);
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

        let adv = match handle6(
            &cfg,
            &mut store,
            &solicit_msg(&duid, 7, false),
            RecvCtx6 {
                now: 1000,
                scope_hint: None,
                link_addr: None,
            },
        ) {
            Outcome6::Reply(r) => r,
            Outcome6::Drop(e) => panic!("expected advertise, got {e:?}"),
        };
        assert_eq!(adv.msg.msg_type(), MessageType::Advertise);
        let offered_ip = adv.assigned_ip.expect("offered ip");
        assert_eq!(offered_ip, "2001:db8:1::100".parse::<Ipv6Addr>().unwrap());
        assert!(!adv.acked);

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
                link_addr: None,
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
                link_addr: None,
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

        let rep = match handle6(
            &cfg,
            &mut store,
            &solicit_msg(duid.as_bytes(), 1, true),
            RecvCtx6 {
                now: 2000,
                scope_hint: None,
                link_addr: None,
            },
        ) {
            Outcome6::Reply(r) => r,
            Outcome6::Drop(e) => panic!("expected rapid reply, got {e:?}"),
        };
        assert_eq!(rep.msg.msg_type(), MessageType::Reply);
        assert!(rep.acked);
        assert_eq!(rep.assigned_ip, Some(reserved_ip));
        assert_eq!(rep.hostname.as_deref(), Some("gpu-01"));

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
                link_addr: None,
            },
        ) {
            Outcome6::Reply(r) => r,
            Outcome6::Drop(e) => panic!("expected info reply, got {e:?}"),
        };
        assert_eq!(info_rep.msg.msg_type(), MessageType::Reply);
        assert!(info_rep.assigned_ip.is_none());
    }

    #[test]
    fn relay_forw_matches_remote_scope_by_link_addr_and_delegates_ia_pd() {
        let mut cfg = test_cfg();
        let mut remote = Scope6::new(2, "rack-b", "2001:db8:99::".parse().unwrap(), 64);
        remote.pools = vec![
            Range6::new(
                "2001:db8:99::10".parse().unwrap(),
                "2001:db8:99::20".parse().unwrap(),
            )
            .unwrap(),
        ];
        remote.pd_prefix = Some("2001:db8:300::".parse().unwrap());
        remote.pd_prefix_len = Some(48);
        remote.pd_delegated_len = Some(56);
        cfg.scopes.push(remote);

        let mut store = MemoryStore6::new();
        let mut solicit = solicit_msg(&[0, 3, 0, 1, 9, 8, 7, 6, 5, 4], 10, true);
        solicit.opts_mut().insert(DhcpOption::IAPD(IAPD {
            id: 20,
            t1: 0,
            t2: 0,
            opts: DhcpOptions::new(),
        }));
        let inner = encode6(&solicit).unwrap();
        let link_addr: Ipv6Addr = "2001:db8:99::1".parse().unwrap();
        let peer_addr: Ipv6Addr = "fe80::1234".parse().unwrap();
        let iface_id = b"vlan99";
        let relayed = wrap_relay_forw(0, link_addr, peer_addr, Some(iface_id), &inner);

        let (bytes, is_relayed, reply) = match handle6_wire(&cfg, &mut store, &relayed, 3000, None)
        {
            WireOutcome6::Reply {
                bytes,
                is_relayed,
                reply,
            } => (bytes, is_relayed, reply),
            WireOutcome6::Drop(e) => panic!("expected relay reply, got {e:?}"),
        };
        assert!(is_relayed);
        assert_eq!(reply.scope_id, ScopeId(2));
        assert_eq!(reply.assigned_ip, Some("2001:db8:99::10".parse().unwrap()));
        assert_eq!(
            reply.delegated_prefix,
            Some(("2001:db8:300::".parse().unwrap(), 56))
        );
        // 解包 Relay-Repl 校验头部与 Interface-Id 完整保留
        assert_eq!(bytes[0], MSG_RELAY_REPL);
        assert_eq!(&bytes[2..18], &link_addr.octets());
        assert_eq!(&bytes[18..34], &peer_addr.octets());
        // 第二个客户端拿到下一个不重叠的 /56 (2001:db8:300:100::/56)
        let mut s2 = solicit_msg(&[0, 3, 0, 1, 1, 1, 1, 1, 1, 2], 11, true);
        s2.opts_mut().insert(DhcpOption::IAPD(IAPD {
            id: 21,
            t1: 0,
            t2: 0,
            opts: DhcpOptions::new(),
        }));
        let r2 = wrap_relay_forw(0, link_addr, peer_addr, None, &encode6(&s2).unwrap());
        match handle6_wire(&cfg, &mut store, &r2, 3001, None) {
            WireOutcome6::Reply { reply, .. } => {
                assert_eq!(
                    reply.delegated_prefix,
                    Some(("2001:db8:300:100::".parse().unwrap(), 56))
                );
            }
            WireOutcome6::Drop(e) => panic!("expected 2nd prefix, got {e:?}"),
        }
    }
}
