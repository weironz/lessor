//! 共享状态与事件流。

use lessor_core::store::{StoreError, Takeover};
use std::collections::{HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use lessor_core::{
    AllocSource, DropReason, Lease, LeaseStore, MemoryStore, Outcome, ScopeId, ServerConfig,
    UnixTime,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{RwLock, broadcast};

use crate::config::{Config, DiscoveryMode, DiscoverySettings, Listener};

pub fn now() -> UnixTime {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 一次报文处理的结果。界面上的实时日志就是这个流。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PacketEvent {
    pub at: UnixTime,
    /// 客户端标识的可读形式
    pub client: String,
    /// 收到的报文类型：DISCOVER / REQUEST / …
    pub request: String,
    /// 我们做了什么：OFFER / ACK / NAK / DROP / HANDLED
    pub result: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<ScopeId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip: Option<Ipv4Addr>,
    /// 丢弃原因，或地址是怎么选出来的
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// 客户端自报的 option 60。现场一屏 MAC 谁也认不出哪台是哪台，
    /// 而这个字段常常直接写着厂商和阶段 —— 尤其是分不清"这台是固件在
    /// 要地址还是系统装好了在要地址"的时候。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor_class: Option<String>,
    /// Option 82 Sub-option 1（Agent Circuit ID）可读形式。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub circuit_id: Option<String>,
    /// Option 82 Sub-option 2（Agent Remote ID）可读形式。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_id: Option<String>,
}

/// 内存环形缓冲中保留的最大结构化 DHCP 事务日志条数。
const DHCP_LOG_CAPACITY: usize = 2000;

/// 结构化 DHCP 事务日志（供 `GET /api/logs` 查询）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DhcpLogEntry {
    pub at: UnixTime,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<ScopeId>,
    /// 客户端请求类型：DISCOVER / REQUEST / DECLINE / RELEASE / INFORM
    pub request: String,
    /// 服务端处理结果：OFFER / ACK / NAK / DROP / HANDLED
    pub result: &'static str,
    /// 报文类型摘要（应答类为 OFFER/ACK/NAK，否则为请求类型）
    pub message_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mac: Option<lessor_core::MacAddr>,
    pub client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opt61: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub circuit_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assigned_ip: Option<Ipv4Addr>,
    pub matched_reservation: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Event {
    /// 处理了一个报文
    Packet(PacketEvent),
    /// 租约表发生变化，前端应重新拉取
    LeasesChanged,
    /// 作用域发生变化，前端应重新拉取
    ScopesChanged,
    /// 设置发生变化，前端应重新拉取。
    SettingsChanged,
    /// 设备发现缓存发生变化；这不是 DHCP 事件，消费者只需刷新设备视图。
    DevicesChanged,
    /// 定期清理回收了若干条过期租约
    Reaped { count: usize },
}

/// 报文类型的可读名，如 DISCOVER。
pub fn request_label(req: &dhcproto::v4::Message) -> String {
    req.opts()
        .msg_type()
        .map_or_else(|| "?".to_owned(), |t| format!("{t:?}").to_uppercase())
}

/// 应答类型的可读名，如 OFFER / ACK / NAK。
pub fn reply_label(msg: &dhcproto::v4::Message) -> &'static str {
    match msg.opts().msg_type() {
        Some(dhcproto::v4::MessageType::Offer) => "OFFER",
        Some(dhcproto::v4::MessageType::Ack) => "ACK",
        Some(dhcproto::v4::MessageType::Nak) => "NAK",
        _ => "REPLY",
    }
}

/// NAK 里带的拒绝原因（option 56）。被拒绝时这是最该展示的信息 ——
/// 光看到 NAK 不知道为什么，等于没有线索。
pub fn reject_reason(msg: &dhcproto::v4::Message) -> Option<String> {
    match msg.opts().get(dhcproto::v4::OptionCode::Message) {
        Some(dhcproto::v4::DhcpOption::Message(m)) if !m.is_empty() => Some(m.clone()),
        _ => None,
    }
}

/// 客户端标识的可读形式。
pub fn client_label(req: &dhcproto::v4::Message) -> String {
    lessor_core::server::client_id_of(req).map_or_else(|| "?".to_owned(), |c| c.to_string())
}

pub fn drop_reason_text(r: DropReason) -> &'static str {
    match r {
        DropReason::NotBootRequest => "不是 BootRequest",
        DropReason::NoMessageType => "缺少 option 53",
        DropReason::UnsupportedType => "服务端不处理该报文类型",
        DropReason::UnidentifiableClient => "既无有效 MAC 也无 option 61",
        DropReason::NoMatchingScope => "该网段没有配置作用域",
        DropReason::ScopeDisabled => "作用域已禁用",
        DropReason::PoolExhausted => "地址池已耗尽",
        DropReason::StorageUnavailable => "租约存储不可用，等待客户端重试",
        DropReason::ChoseAnotherServer => "客户端选了别的服务器",
        DropReason::DeclineWithoutAddress => "DECLINE 缺少 option 50",
        DropReason::DeclineNotOwned => "DECLINE 的地址不在本作用域或已被他人持有",
        DropReason::ReleaseWithoutAddress => "RELEASE 缺少 ciaddr",
        DropReason::ReleaseNotOwned => "RELEASE 的地址不属于该客户端",
        DropReason::BootClientBlocked => {
            "引导策略忽略当前引导客户端（如 HTTP-only 模式下的 PXEClient）"
        }
    }
}

pub fn alloc_source_text(s: AllocSource) -> &'static str {
    match s {
        AllocSource::Existing => "沿用原地址",
        AllocSource::Reservation => "静态保留",
        AllocSource::Requested => "满足客户端请求",
        AllocSource::Pool => "池分配",
    }
}

/// 租约存储的两种形态。
///
/// 现场默认内存（关了就走，不留痕）；常驻用 sqlite。用枚举而不是
/// `Box<dyn LeaseStore>` 是因为分派点只有一个、后端数量有限，
/// 枚举更直白，也避免了 trait object 对未来 async 后端的约束。
pub enum Store {
    Memory(MemoryStore),
    Sqlite(crate::sqlite::SqliteStore),
    Postgres(crate::postgres::PostgresStore),
}

/// 存储 + 冲突探测结果。
///
/// `LeaseStore` 的 `is_occupied_elsewhere` 需要探测数据，但探测不属于
/// 存储的职责 —— 用这层包装把两者拼起来，core 因此不必知道 discovery
/// 的存在。
pub struct StoreWithProbe {
    pub store: Store,
    pub occupied: crate::conflict::Occupied,
}

impl LeaseStore for StoreWithProbe {
    fn try_get_by_ip(&self, scope: ScopeId, ip: Ipv4Addr) -> Result<Option<Lease>, StoreError> {
        self.store.try_get_by_ip(scope, ip)
    }
    fn try_get_by_client(
        &self,
        scope: ScopeId,
        client: &lessor_core::ClientId,
    ) -> Result<Option<Lease>, StoreError> {
        self.store.try_get_by_client(scope, client)
    }
    fn get_by_ip(&self, scope: ScopeId, ip: Ipv4Addr) -> Option<Lease> {
        self.store.get_by_ip(scope, ip)
    }
    fn get_by_client(&self, scope: ScopeId, client: &lessor_core::ClientId) -> Option<Lease> {
        self.store.get_by_client(scope, client)
    }
    fn insert(&mut self, lease: Lease) {
        self.store.insert(lease);
    }
    fn try_claim(&mut self, lease: Lease, now: UnixTime) -> Result<bool, StoreError> {
        self.store.try_claim(lease, now)
    }
    fn try_claim_for_reservation(
        &mut self,
        lease: Lease,
        now: UnixTime,
        takeover: Takeover,
    ) -> Result<bool, StoreError> {
        self.store.try_claim_for_reservation(lease, now, takeover)
    }
    fn remove(&mut self, scope: ScopeId, ip: Ipv4Addr) -> Option<Lease> {
        self.store.remove(scope, ip)
    }
    fn all(&self) -> Vec<Lease> {
        self.store.all()
    }
    fn reap(&mut self, now: UnixTime) -> usize {
        self.store.reap(now)
    }
    fn clear_scope(&mut self, scope: ScopeId) -> usize {
        self.store.clear_scope(scope)
    }
    fn is_occupied_elsewhere(&self, ip: Ipv4Addr) -> bool {
        self.occupied.is_taken(ip)
    }
}

impl LeaseStore for Store {
    fn try_get_by_ip(&self, scope: ScopeId, ip: Ipv4Addr) -> Result<Option<Lease>, StoreError> {
        match self {
            Self::Memory(s) => s.try_get_by_ip(scope, ip),
            Self::Sqlite(s) => s.try_get_by_ip(scope, ip),
            Self::Postgres(s) => s.try_get_by_ip(scope, ip),
        }
    }
    fn try_get_by_client(
        &self,
        scope: ScopeId,
        client: &lessor_core::ClientId,
    ) -> Result<Option<Lease>, StoreError> {
        match self {
            Self::Memory(s) => s.try_get_by_client(scope, client),
            Self::Sqlite(s) => s.try_get_by_client(scope, client),
            Self::Postgres(s) => s.try_get_by_client(scope, client),
        }
    }
    fn get_by_ip(&self, scope: ScopeId, ip: Ipv4Addr) -> Option<Lease> {
        match self {
            Self::Memory(s) => s.get_by_ip(scope, ip),
            Self::Sqlite(s) => s.get_by_ip(scope, ip),
            Self::Postgres(s) => s.get_by_ip(scope, ip),
        }
    }
    fn get_by_client(&self, scope: ScopeId, client: &lessor_core::ClientId) -> Option<Lease> {
        match self {
            Self::Memory(s) => s.get_by_client(scope, client),
            Self::Sqlite(s) => s.get_by_client(scope, client),
            Self::Postgres(s) => s.get_by_client(scope, client),
        }
    }
    fn insert(&mut self, lease: Lease) {
        match self {
            Self::Memory(s) => s.insert(lease),
            Self::Sqlite(s) => s.insert(lease),
            Self::Postgres(s) => s.insert(lease),
        }
    }
    fn try_claim(&mut self, lease: Lease, now: UnixTime) -> Result<bool, StoreError> {
        match self {
            Self::Memory(s) => s.try_claim(lease, now),
            Self::Sqlite(s) => s.try_claim(lease, now),
            Self::Postgres(s) => s.try_claim(lease, now),
        }
    }
    fn try_claim_for_reservation(
        &mut self,
        lease: Lease,
        now: UnixTime,
        takeover: Takeover,
    ) -> Result<bool, StoreError> {
        match self {
            Self::Memory(s) => s.try_claim_for_reservation(lease, now, takeover),
            Self::Sqlite(s) => s.try_claim_for_reservation(lease, now, takeover),
            Self::Postgres(s) => s.try_claim_for_reservation(lease, now, takeover),
        }
    }
    fn remove(&mut self, scope: ScopeId, ip: Ipv4Addr) -> Option<Lease> {
        match self {
            Self::Memory(s) => s.remove(scope, ip),
            Self::Sqlite(s) => s.remove(scope, ip),
            Self::Postgres(s) => s.remove(scope, ip),
        }
    }
    fn all(&self) -> Vec<Lease> {
        match self {
            Self::Memory(s) => s.all(),
            Self::Sqlite(s) => s.all(),
            Self::Postgres(s) => s.all(),
        }
    }
    fn reap(&mut self, now: UnixTime) -> usize {
        match self {
            Self::Memory(s) => s.reap(now),
            Self::Sqlite(s) => s.reap(now),
            Self::Postgres(s) => s.reap(now),
        }
    }
    fn clear_scope(&mut self, scope: ScopeId) -> usize {
        match self {
            Self::Memory(s) => s.clear_scope(scope),
            Self::Sqlite(s) => s.clear_scope(scope),
            Self::Postgres(s) => s.clear_scope(scope),
        }
    }
}

impl Store {
    fn used_in(&self, scope: ScopeId, now: UnixTime) -> u64 {
        match self {
            Self::Memory(s) => s.used_in(scope, now),
            Self::Sqlite(s) => s.used_in(scope, now),
            Self::Postgres(s) => s.used_in(scope, now),
        }
    }
}

/// DHCPv6 租约存储后端：与 IPv4 共享 SQLite / PostgreSQL 实例，内存模式下用独立表。
pub enum Store6 {
    Memory(lessor_core::dhcp6::MemoryStore6),
    Sqlite(crate::sqlite::SqliteStore),
    Postgres(crate::postgres::PostgresStore),
}

impl lessor_core::dhcp6::LeaseStore6 for Store6 {
    fn get_by_ip(
        &self,
        scope: ScopeId,
        ip: std::net::Ipv6Addr,
    ) -> Option<lessor_core::dhcp6::Lease6> {
        use lessor_core::dhcp6::LeaseStore6;
        match self {
            Self::Memory(s) => LeaseStore6::get_by_ip(s, scope, ip),
            Self::Sqlite(s) => LeaseStore6::get_by_ip(s, scope, ip),
            Self::Postgres(s) => LeaseStore6::get_by_ip(s, scope, ip),
        }
    }
    fn get_by_client(
        &self,
        scope: ScopeId,
        duid: &lessor_core::dhcp6::Duid,
        iaid: u32,
    ) -> Option<lessor_core::dhcp6::Lease6> {
        use lessor_core::dhcp6::LeaseStore6;
        match self {
            Self::Memory(s) => LeaseStore6::get_by_client(s, scope, duid, iaid),
            Self::Sqlite(s) => LeaseStore6::get_by_client(s, scope, duid, iaid),
            Self::Postgres(s) => LeaseStore6::get_by_client(s, scope, duid, iaid),
        }
    }
    fn claim(&mut self, lease: lessor_core::dhcp6::Lease6, now: UnixTime) -> bool {
        use lessor_core::dhcp6::LeaseStore6;
        match self {
            Self::Memory(s) => LeaseStore6::claim(s, lease, now),
            Self::Sqlite(s) => LeaseStore6::claim(s, lease, now),
            Self::Postgres(s) => LeaseStore6::claim(s, lease, now),
        }
    }
    fn remove(
        &mut self,
        scope: ScopeId,
        ip: std::net::Ipv6Addr,
    ) -> Option<lessor_core::dhcp6::Lease6> {
        use lessor_core::dhcp6::LeaseStore6;
        match self {
            Self::Memory(s) => LeaseStore6::remove(s, scope, ip),
            Self::Sqlite(s) => LeaseStore6::remove(s, scope, ip),
            Self::Postgres(s) => LeaseStore6::remove(s, scope, ip),
        }
    }
    fn all(&self) -> Vec<lessor_core::dhcp6::Lease6> {
        use lessor_core::dhcp6::LeaseStore6;
        match self {
            Self::Memory(s) => LeaseStore6::all(s),
            Self::Sqlite(s) => LeaseStore6::all(s),
            Self::Postgres(s) => LeaseStore6::all(s),
        }
    }
    fn reap(&mut self, now: UnixTime) -> usize {
        use lessor_core::dhcp6::LeaseStore6;
        match self {
            Self::Memory(s) => LeaseStore6::reap(s, now),
            Self::Sqlite(s) => LeaseStore6::reap(s, now),
            Self::Postgres(s) => LeaseStore6::reap(s, now),
        }
    }
    fn clear_scope(&mut self, scope: ScopeId) -> usize {
        use lessor_core::dhcp6::LeaseStore6;
        match self {
            Self::Memory(s) => LeaseStore6::clear_scope(s, scope),
            Self::Sqlite(s) => LeaseStore6::clear_scope(s, scope),
            Self::Postgres(s) => LeaseStore6::clear_scope(s, scope),
        }
    }
    fn used_in(&self, scope: ScopeId, now: UnixTime) -> u64 {
        use lessor_core::dhcp6::LeaseStore6;
        match self {
            Self::Memory(s) => LeaseStore6::used_in(s, scope, now),
            Self::Sqlite(s) => LeaseStore6::used_in(s, scope, now),
            Self::Postgres(s) => LeaseStore6::used_in(s, scope, now),
        }
    }
}

struct Inner {
    server: ServerConfig,
    listeners: Vec<Listener>,
    store: StoreWithProbe,
    discoveries: HashMap<ScopeId, CachedDiscovery>,
    discovery_settings: DiscoverySettings,
    server6: lessor_core::dhcp6::ServerConfig6,
    listeners6: Vec<crate::config::Listener6>,
    store6: Store6,
    ddns_cfg: Option<crate::ddns::DdnsConfig>,
    webhooks_cfg: Vec<crate::webhook::WebhookConfig>,
}

impl Inner {
    fn config(&self) -> Config {
        Config {
            listeners: self.listeners.clone(),
            scopes: self.server.scopes.clone(),
            discovery: self.discovery_settings.clone(),
            scopes6: self.server6.scopes.clone(),
            listeners6: self.listeners6.clone(),
            ddns: self.ddns_cfg.clone(),
            webhooks: self.webhooks_cfg.clone(),
        }
    }
}

#[derive(Debug)]
pub enum ConfigChangeError {
    Invalid(Vec<String>),
    NotFound(String),
    Conflict(String),
    Persist,
}

/// 多久没有再次看见的设备会从缓存中清掉。保留窗口让短暂丢包不会把刚
/// 找到的 BMC 从列表中抹掉，同时 `last_seen` 能诚实地告诉调用方新鲜度。
const DISCOVERY_RETENTION_SECS: UnixTime = 24 * 60 * 60;

/// 最近一次面向某个作用域的设备发现。缓存和作用域绑定，避免 GET 请求
/// 意外触发网络扫描；自动化可以明确 POST 一次发现，再稳定地读取结果。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedDevice {
    pub device: discovery::Device,
    pub first_seen: UnixTime,
    pub last_seen: UnixTime,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedDiscovery {
    pub scanned_at: UnixTime,
    pub devices: Vec<CachedDevice>,
}

/// 发现缓存是运行状态而不是 DHCP 配置，单独存放，避免每次定期刷新都改动
/// 人工维护的作用域文件。数组而不是 JSON map，因 ScopeId 在 JSON 中不应
/// 被偷偷转换成字符串键。
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiscoveryCacheFile {
    discoveries: Vec<PersistedDiscovery>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PersistedDiscovery {
    scope_id: ScopeId,
    scanned_at: UnixTime,
    devices: Vec<CachedDevice>,
}

#[derive(Debug)]
pub enum DiscoveryTargetError {
    NotFound(ScopeId),
    Disabled(ScopeId),
    ViaRelay(ScopeId),
    NoListener(ScopeId),
}

impl std::fmt::Display for DiscoveryTargetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "没有 {id} 这个作用域"),
            Self::Disabled(id) => write!(f, "作用域 {id} 已禁用"),
            Self::ViaRelay(id) => write!(f, "作用域 {id} 通过 DHCP relay 服务，不能做二层设备发现"),
            Self::NoListener(id) => write!(f, "作用域 {id} 没有本机监听地址"),
        }
    }
}

/// 运行计数。常驻部署要能回答"它到底在干活吗" ——
/// 日志会滚掉，这些数字不会。
#[derive(Debug, Default)]
pub struct Counters {
    pub packets: std::sync::atomic::AtomicU64,
    pub sent: std::sync::atomic::AtomicU64,
    pub send_errors: std::sync::atomic::AtomicU64,
    pub lease_errors: std::sync::atomic::AtomicU64,
    pub last_lease_error_at: std::sync::atomic::AtomicU64,
    pub offers: std::sync::atomic::AtomicU64,
    pub acks: std::sync::atomic::AtomicU64,
    pub naks: std::sync::atomic::AtomicU64,
    pub drops: std::sync::atomic::AtomicU64,
    pub ddns_updates: std::sync::atomic::AtomicU64,
    pub ddns_errors: std::sync::atomic::AtomicU64,
    pub webhook_deliveries: std::sync::atomic::AtomicU64,
    pub webhook_errors: std::sync::atomic::AtomicU64,
    /// 最后一次收到报文的时刻（Unix 秒）。0 表示一个都没收到过。
    ///
    /// "监听中但一个请求都没有"是现场最常见的故障形态，而它和"网段上
    /// 暂时没有客户端"从服务端看长得一模一样。这个时间戳是唯一能把两者
    /// 分开的依据，也是空闲自动退出的判据。
    pub last_packet_at: std::sync::atomic::AtomicU64,
    /// 最后一次收到报文时距离进程启动的单调毫秒数（>= 1）；0 表示尚未收过包。
    /// 用于 --idle-exit 计时，免疫系统时钟 NTP 跳变。
    pub last_packet_elapsed_ms: std::sync::atomic::AtomicU64,
}

impl Counters {
    pub(crate) fn bump(c: &std::sync::atomic::AtomicU64) {
        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    pub fn get(c: &std::sync::atomic::AtomicU64) -> u64 {
        c.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// 单条租约的实时连通性探测结果（不落盘，反映“此刻网线那头是否在线”）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseReachability {
    pub online: bool,
    pub is_bmc: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<discovery::ProbeMethod>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u32>,
    pub checked_at: UnixTime,
}

/// 给界面和管理接口返回的租约视图：在核心 `Lease` 上附加实时在线探测结果。
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseView {
    #[serde(flatten)]
    pub lease: Lease,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reachability: Option<LeaseReachability>,
}

#[derive(Clone)]
pub struct AppState {
    inner: Arc<RwLock<Inner>>,
    events: broadcast::Sender<Event>,
    pub started_at: UnixTime,
    /// 单调启动时刻，用于 uptime / quiet_note / --idle-exit，免疫系统时钟跳变。
    pub started_instant: tokio::time::Instant,
    /// 串行化配置修改与持久化，允许磁盘 fsync 在释放 `inner` 锁之后进行，不阻塞 DHCP 握手。
    config_edit_lock: Arc<tokio::sync::Mutex<()>>,
    /// 管理接口三级访问令牌（向后兼容单 `--token`）。
    auth: crate::audit::AuthConfig,
    /// 管理写操作审计日志（内存环形缓冲 + 可选 JSONL 落盘）。
    audit: crate::audit::AuditLog,
    /// 运行时新增监听器的请求出口。界面上建完作用域后，得真的有人在
    /// 那块网卡上收包，否则作用域建了也是摆设。
    new_listener: Option<tokio::sync::mpsc::UnboundedSender<Listener>>,
    /// 配置文件路径。给了的话，界面上的每次改动都会写回去 ——
    /// 常驻服务重启后配置还在，否则界面改的东西活不过一次重启。
    config_path: Option<Arc<std::path::Path>>,
    /// 与配置文件相邻的发现状态文件。没有配置文件的临时运行不落盘。
    discovery_path: Option<Arc<std::path::Path>>,
    pub counters: Arc<Counters>,
    pub bound_listeners: Arc<crate::health::BoundListeners>,
    /// 已知被静态占用的地址。后台探测填充，分配路径只读 ——
    /// 查缓存是纳秒级的，不会拖慢握手。
    pub occupied: crate::conflict::Occupied,
    /// 已知租约的最近一次在线探测结果。单独加锁，探测绝不阻塞 DHCP 握手。
    lease_probes: Arc<RwLock<HashMap<(ScopeId, Ipv4Addr), LeaseReachability>>>,
    /// 结构化 DHCP 事务环形缓冲（最新记录在队尾）。
    logs: Arc<RwLock<VecDeque<DhcpLogEntry>>>,
    /// 串行化发现缓存落盘，防止并发写入踩坏临时文件或旧快照覆盖新快照。
    discovery_persist_lock: Arc<tokio::sync::Mutex<()>>,
    /// 按作用域隔离的防抖代际号：短时间内连续 ACK（如同一台 B200 的 BMC + HMC 同时拿地址）
    /// 合并成一轮探测，同时不同作用域之间互不取消。
    probe_gen: Arc<std::sync::Mutex<HashMap<ScopeId, u64>>>,
    /// 地址池紧张/耗尽时自动探测并回收离线租约的冷却记录（按作用域限频，防止探测风暴）。
    last_pool_reclaim: Arc<std::sync::Mutex<HashMap<ScopeId, tokio::time::Instant>>>,
    /// 是否在 ACK / 链路变化后自动发起单作用域快速在线探测。
    /// 默认关闭，保证单测与 `--no-probe` / `--observe` 下零主动发包。
    auto_probe: bool,
    /// 开了 --capture 时，收到的每个包都原样存一份。给真机 BMC 取证用。
    capture: Option<Arc<crate::capture::Capture>>,
    /// 只看不答。挂在生产网段上取证时必须开 —— 那儿已经有别人在发地址了。
    observe: bool,
    /// `--boot-dir` 推出来的引导目标。界面上新建的作用域没有显式配引导
    /// 时沿用它，免得"命令行起了文件服务，界面上建的作用域却不下发"。
    default_boot: Option<Arc<lessor_core::BootConfig>>,
    /// 异步非阻塞 DDNS 更新句柄（关闭或 `--observe` 时为 `None`）。
    ddns: Option<crate::ddns::DdnsHandle>,
    /// 异步非阻塞事件 Webhook 分发句柄（`--observe` 时为 `None`）。
    webhook: Option<crate::webhook::WebhookHandle>,
    /// 多实例共享 PostgreSQL 配置存储（启用 `--pg-shared-config` 时设置）。
    pg_config_store: Option<crate::postgres::PostgresStore>,
    /// 最近一次同步到本实例的共享配置版本号。
    pg_config_version: Arc<std::sync::atomic::AtomicU64>,
}

/// 作用域可改的部分。`None` 表示不动这一项。
#[derive(Debug, Default)]
pub struct ScopePatch {
    pub name: Option<String>,
    pub enabled: Option<bool>,
    /// 直连作用域切换本机监听地址（同步重算网段、排除项与旧网段租约）。
    pub server_ip: Option<Ipv4Addr>,
    /// 配合 `server_ip` 使用的新前缀长度；省略时沿用原前缀。
    pub prefix: Option<u8>,
    pub pool: Option<(Ipv4Addr, Ipv4Addr)>,
    pub router: Option<Option<Ipv4Addr>>,
    pub dns: Option<Vec<Ipv4Addr>>,
    pub domain: Option<Option<String>>,
    pub ntp_servers: Option<Vec<Ipv4Addr>>,
    pub domain_search: Option<Vec<String>>,
    pub static_routes: Option<Vec<lessor_core::StaticRoute>>,
    pub custom_options: Option<Vec<lessor_core::CustomOption>>,
    pub lease_secs: Option<u32>,
    pub reservation_identifiers: Option<Vec<lessor_core::ReservationIdentifier>>,
    /// 网络引导参数。`Some(None)` 是显式清空。
    pub boot: Option<Option<lessor_core::BootConfig>>,
    pub boot_policy: Option<lessor_core::BootPolicy>,
}

/// DHCPv6 作用域运行时快照。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Scope6Status {
    #[serde(flatten)]
    pub scope: lessor_core::dhcp6::Scope6,
    pub used: u64,
}

/// 静态保留条目局部更新参数。
#[derive(Debug, Default)]
pub struct ReservationPatch {
    pub ip: Option<Ipv4Addr>,
    pub hostname: Option<Option<String>>,
    pub boot: Option<Option<lessor_core::ReservationBoot>>,
}

/// 作用域的运行时快照，给界面用。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopeStatus {
    pub id: ScopeId,
    pub name: String,
    pub enabled: bool,
    pub subnet: Ipv4Addr,
    pub prefix: u8,
    pub capacity: u64,
    pub used: u64,
    pub reservations: usize,
    pub reservation_identifiers: Vec<lessor_core::ReservationIdentifier>,
    /// 当前界面只支持编辑一个连续地址池。多池的导入配置仍保留，状态接口
    /// 只投影第一个，避免编辑一个卡片时悄悄覆盖其余池。
    pub pool_start: Option<Ipv4Addr>,
    pub pool_end: Option<Ipv4Addr>,
    pub router: Option<Ipv4Addr>,
    pub dns: Vec<Ipv4Addr>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    pub ntp_servers: Vec<Ipv4Addr>,
    pub domain_search: Vec<String>,
    pub static_routes: Vec<lessor_core::StaticRoute>,
    pub custom_options: Vec<lessor_core::CustomOption>,
    pub lease_secs: u32,
    /// 本机在该网段上的地址。经中继服务的网段这里是 `None` ——
    /// 那不是配漏了，见下面的 `via_relay`。
    pub server_ip: Option<Ipv4Addr>,
    /// 监听地址是否仍挂在本机上。网卡被换走、地址被改掉时，配置会保留，
    /// 但这台机器已经无法在该地址上接收 DHCP 广播。
    pub listener_present: bool,
    /// 这个网段是经 DHCP 中继服务的。界面据此把"没有本机地址"标成
    /// 有意为之，而不是显示成一个说不清的空值。
    pub via_relay: bool,
    /// 网络引导参数。界面上的摘要据此显示 —— 只写不能读的话，
    /// 改一个 URL 就得把整块重填一遍。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot: Option<lessor_core::BootConfig>,
    pub boot_policy: lessor_core::BootPolicy,
}

impl AppState {
    /// 设置管理接口令牌（管理员级别，向后兼容）。给了就强制校验写操作。
    #[cfg(test)]
    #[must_use]
    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.auth = crate::audit::AuthConfig::new(token, None, None);
        self
    }

    /// 配置三级 RBAC 访问令牌（admin / operator / viewer）。
    #[must_use]
    pub fn with_auth(mut self, auth: crate::audit::AuthConfig) -> Self {
        self.auth = auth;
        self
    }

    /// 配置管理审计日志存储。
    #[must_use]
    pub fn with_audit_log(mut self, audit: crate::audit::AuditLog) -> Self {
        self.audit = audit;
        self
    }

    pub fn check_auth(
        &self,
        presented: Option<&str>,
        required: crate::audit::Role,
    ) -> Result<crate::audit::Role, crate::audit::AuthError> {
        self.auth.check(presented, required)
    }

    pub fn auth_enabled(&self) -> bool {
        self.auth.auth_enabled()
    }

    pub fn read_auth_required(&self) -> bool {
        self.auth.read_auth_required()
    }

    pub fn effective_role(&self, presented: Option<&str>) -> Option<crate::audit::Role> {
        self.auth.effective_role(presented)
    }

    pub fn record_audit(&self, entry: crate::audit::AuditEntry) {
        self.audit.record(entry);
    }

    pub fn audit_entries(
        &self,
        role: Option<&str>,
        method: Option<&str>,
        path_prefix: Option<&str>,
        limit: Option<usize>,
    ) -> Vec<crate::audit::AuditEntry> {
        self.audit.query(role, method, path_prefix, limit)
    }

    /// 只看不答。
    #[must_use]
    pub fn with_observe(mut self, observe: bool) -> Self {
        self.observe = observe;
        self
    }

    /// 开启或关闭 ACK 后的自动租约在线探测。
    #[must_use]
    pub fn with_auto_probe(mut self, enabled: bool) -> Self {
        self.auto_probe = enabled;
        self
    }

    /// 是不是只看不答。
    pub fn observing(&self) -> bool {
        self.observe
    }

    /// 开启报文捕获。
    #[must_use]
    pub fn with_capture(mut self, cap: Option<crate::capture::Capture>) -> Self {
        self.capture = cap.map(Arc::new);
        self
    }

    /// 正在捕获的话给出句柄。
    pub fn capture(&self) -> Option<&crate::capture::Capture> {
        self.capture.as_deref()
    }

    /// 换用 sqlite / postgres 存储。IPv4 与 IPv6 租约自动共享同一持久化后端。
    #[must_use]
    pub fn with_store(self, store: Store) -> Self {
        // 构造期独占，不会有别的持有者
        if let Ok(mut g) = self.inner.try_write() {
            g.store6 = match &store {
                Store::Memory(_) => Store6::Memory(lessor_core::dhcp6::MemoryStore6::new()),
                Store::Sqlite(db) => Store6::Sqlite(db.clone()),
                Store::Postgres(db) => Store6::Postgres(db.clone()),
            };
            g.store.store = store;
        }
        self
    }

    pub fn new(cfg: Config) -> Self {
        // 容量给足，慢速的 WebSocket 客户端掉几条事件也不该拖住 DHCP 主循环
        let (events, _) = broadcast::channel(512);
        let occupied = crate::conflict::Occupied::default();
        let discovery_settings = cfg.discovery.clone();
        Self {
            inner: Arc::new(RwLock::new(Inner {
                server: ServerConfig::new(cfg.scopes),
                listeners: cfg.listeners,
                store: StoreWithProbe {
                    store: Store::Memory(MemoryStore::new()),
                    occupied: occupied.clone(),
                },
                discoveries: HashMap::new(),
                discovery_settings,
                server6: lessor_core::dhcp6::ServerConfig6::new(
                    lessor_core::dhcp6::ServerConfig6::default_server_duid(),
                    cfg.scopes6,
                ),
                listeners6: cfg.listeners6,
                store6: Store6::Memory(lessor_core::dhcp6::MemoryStore6::new()),
                ddns_cfg: cfg.ddns,
                webhooks_cfg: cfg.webhooks,
            })),
            events,
            started_at: now(),
            started_instant: tokio::time::Instant::now(),
            config_edit_lock: Arc::new(tokio::sync::Mutex::new(())),
            auth: crate::audit::AuthConfig::default(),
            audit: crate::audit::AuditLog::memory(),
            new_listener: None,
            config_path: None,
            discovery_path: None,
            counters: Arc::new(Counters::default()),
            bound_listeners: Arc::default(),
            occupied,
            lease_probes: Arc::new(RwLock::new(HashMap::new())),
            logs: Arc::new(RwLock::new(VecDeque::with_capacity(256))),
            discovery_persist_lock: Arc::new(tokio::sync::Mutex::new(())),
            probe_gen: Arc::new(std::sync::Mutex::new(HashMap::new())),
            last_pool_reclaim: Arc::new(std::sync::Mutex::new(HashMap::new())),
            auto_probe: false,
            capture: None,
            observe: false,
            default_boot: None,
            ddns: None,
            webhook: None,
            pg_config_store: None,
            pg_config_version: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    #[must_use]
    pub fn with_webhook(mut self, webhook: Option<crate::webhook::WebhookHandle>) -> Self {
        self.webhook = webhook;
        self
    }

    /// 开启多实例共享 PostgreSQL 配置同步（保存时写库，后台检测版本变化热加载）。
    #[must_use]
    pub fn with_pg_shared_config(
        mut self,
        store: crate::postgres::PostgresStore,
        initial_version: u64,
    ) -> Self {
        self.pg_config_store = Some(store);
        self.pg_config_version
            .store(initial_version, std::sync::atomic::Ordering::Relaxed);
        self
    }

    pub async fn replace_shared_config_on_boot(&self, next: Config) {
        let mut g = self.inner.write().await;
        Self::publish_config(&mut g, next);
    }

    /// 检查共享 PostgreSQL 配置版本号是否被其他实例推进；若推进则热刷新共享字段
    /// （保留本机 `listeners` / `listeners6` 以支持多节点不同网卡 IP 双活）。
    pub async fn poll_pg_shared_config(&self) -> bool {
        let Some(pg) = self.pg_config_store.clone() else {
            return false;
        };
        let current_ver = self
            .pg_config_version
            .load(std::sync::atomic::Ordering::Relaxed);
        let pg_check = pg.clone();
        let remote_ver =
            match tokio::task::spawn_blocking(move || pg_check.shared_config_version()).await {
                Ok(Ok(Some(v))) if v > current_ver => v,
                _ => return false,
            };
        let loaded = match tokio::task::spawn_blocking(move || pg.load_shared_config()).await {
            Ok(Ok(Some((ver, json)))) => (ver, json),
            _ => return false,
        };
        let Ok(mut remote_cfg) = serde_json::from_str::<Config>(&loaded.1) else {
            tracing::warn!(
                version = remote_ver,
                "共享 PostgreSQL 配置反序列化失败，忽略本次同步"
            );
            return false;
        };
        let _edit = self.config_edit_lock.lock().await;
        let local_listeners = {
            let g = self.inner.read().await;
            (g.listeners.clone(), g.listeners6.clone())
        };
        // 多节点双活时每个节点听各自本机网卡 IP；仅保留本地非空监听器列表
        if !local_listeners.0.is_empty() {
            remote_cfg.listeners = local_listeners.0;
        }
        if !local_listeners.1.is_empty() {
            remote_cfg.listeners6 = local_listeners.1;
        }
        {
            let mut g = self.inner.write().await;
            Self::publish_config(&mut g, remote_cfg);
        }
        self.pg_config_version
            .store(loaded.0, std::sync::atomic::Ordering::Relaxed);
        self.emit(Event::ScopesChanged);
        self.emit(Event::SettingsChanged);
        tracing::info!(version = loaded.0, "已从共享 PostgreSQL 热同步配置变更");
        true
    }

    #[must_use]
    pub fn with_ddns(mut self, ddns: Option<crate::ddns::DdnsHandle>) -> Self {
        self.ddns = ddns;
        self
    }

    /// `--boot-dir` 推出来的引导目标。运行时新建的作用域没显式配引导时，
    /// 沿用它 —— 否则命令行起了文件服务，界面上建的作用域却不下发引导目标。
    #[must_use]
    pub fn with_default_boot(mut self, boot: Option<lessor_core::BootConfig>) -> Self {
        self.default_boot = boot.map(Arc::new);
        self
    }

    /// 让配置改动写回这个文件。常驻部署应当给上。
    #[must_use]
    pub fn with_config_path(mut self, path: Option<std::path::PathBuf>) -> Self {
        self.config_path = path.map(Into::into);
        self
    }

    /// 设置并载入发现状态。状态中已经被删除的作用域会被忽略，不能因为
    /// 旧缓存“复活”为设备归属。
    #[must_use]
    pub fn with_discovery_path(mut self, path: Option<std::path::PathBuf>) -> Self {
        self.discovery_path = path.map(Into::into);
        let Some(path) = &self.discovery_path else {
            return self;
        };
        let text = match std::fs::read_to_string(path.as_ref()) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return self,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "发现缓存无法读取，将从空缓存开始");
                return self;
            }
        };
        let saved: DiscoveryCacheFile = match serde_json::from_str(&text) {
            Ok(saved) => saved,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "发现缓存格式无效，将从空缓存开始");
                return self;
            }
        };
        let valid_ids: std::collections::HashSet<ScopeId> = self
            .inner
            .try_read()
            .map(|g| g.server.scopes.iter().map(|scope| scope.id).collect())
            .unwrap_or_default();
        if let Ok(mut g) = self.inner.try_write() {
            g.discoveries = saved
                .discoveries
                .into_iter()
                .filter(|item| valid_ids.contains(&item.scope_id))
                .map(|item| {
                    (
                        item.scope_id,
                        CachedDiscovery {
                            scanned_at: item.scanned_at,
                            devices: item.devices,
                        },
                    )
                })
                .collect();
        }
        self
    }

    /// 进程已运行时长（秒，基于单调时钟）。
    pub fn uptime_secs(&self) -> u64 {
        self.started_instant.elapsed().as_secs()
    }

    /// 记录一次收到 DHCP 报文的活动时刻（同时更新 Unix 时间戳与单调时钟）。
    pub fn record_packet_activity(&self, at: UnixTime) {
        self.counters
            .last_packet_at
            .store(at, std::sync::atomic::Ordering::Relaxed);
        let elapsed_ms =
            u64::try_from(self.started_instant.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.counters
            .last_packet_elapsed_ms
            .store(elapsed_ms.max(1), std::sync::atomic::Ordering::Relaxed);
    }

    /// 把配置原子写回文件（放到阻塞线程池执行，绝不在持有 `inner` 写锁时做磁盘 fsync）。
    ///
    /// 先写临时文件再原子改名 —— 直接覆盖的话，写到一半掉电会留下
    /// 半个 JSON，下次启动直接起不来。
    async fn persist_config(&self, next: &Config) -> Result<(), ConfigChangeError> {
        if let Some(pg) = self.pg_config_store.clone() {
            let json =
                serde_json::to_string_pretty(next).map_err(|_| ConfigChangeError::Persist)?;
            let at = now();
            match tokio::task::spawn_blocking(move || pg.save_shared_config(json, at)).await {
                Ok(Ok(ver)) => {
                    self.pg_config_version
                        .store(ver, std::sync::atomic::Ordering::Relaxed);
                }
                Ok(Err(_)) | Err(_) => {
                    tracing::error!("写入共享 PostgreSQL 配置表失败");
                    return Err(ConfigChangeError::Persist);
                }
            }
        }
        let Some(path) = self.config_path.clone() else {
            return Ok(());
        };
        let snapshot = next.clone();
        let write_path = path.to_path_buf();
        match tokio::task::spawn_blocking(move || snapshot.save(&write_path)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                tracing::error!(path = %path.display(), %error, "配置保存失败");
                Err(ConfigChangeError::Persist)
            }
            Err(error) => {
                tracing::error!(path = %path.display(), %error, "配置保存任务异常中止");
                Err(ConfigChangeError::Persist)
            }
        }
    }

    /// 把已落盘的配置发布到内存状态。调用方已持有 `config_edit_lock`。
    fn publish_config(current: &mut Inner, next: Config) {
        current.listeners = next.listeners;
        current.server.scopes = next.scopes;
        current.discovery_settings = next.discovery;
        current.server6.scopes = next.scopes6;
        current.listeners6 = next.listeners6;
        current.ddns_cfg = next.ddns;
        current.webhooks_cfg = next.webhooks;
    }

    /// 原子写入设备发现状态。发现失败不影响 DHCP；下次扫描会再写一次。
    async fn persist_discoveries(&self) {
        let Some(path) = self.discovery_path.clone() else {
            return;
        };
        let _guard = self.discovery_persist_lock.lock().await;
        let g = self.inner.read().await;
        let cache = DiscoveryCacheFile {
            discoveries: g
                .discoveries
                .iter()
                .map(|(scope_id, discovery)| PersistedDiscovery {
                    scope_id: *scope_id,
                    scanned_at: discovery.scanned_at,
                    devices: discovery.devices.clone(),
                })
                .collect(),
        };
        drop(g);
        let Ok(bytes) = serde_json::to_vec_pretty(&cache) else {
            tracing::error!("发现缓存无法序列化，改动没有写回");
            return;
        };
        let write_path = path.to_path_buf();
        match tokio::task::spawn_blocking(move || {
            crate::config::write_file_atomic(&write_path, &bytes)
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::error!(path = %path.display(), error = %e, "发现缓存写回失败");
            }
            Err(e) => {
                tracing::error!(path = %path.display(), error = %e, "发现缓存写入任务异常中止");
            }
        }
    }

    /// 注册运行时新增监听器的出口。`main` 持有接收端并把它们 spawn 起来。
    #[must_use]
    pub fn with_listener_spawner(
        mut self,
        tx: tokio::sync::mpsc::UnboundedSender<Listener>,
    ) -> Self {
        self.new_listener = Some(tx);
        self
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// 发事件。没有订阅者时会返回错误，那是正常情况，忽略即可。
    pub fn emit(&self, ev: Event) {
        let _ = self.events.send(ev);
    }

    /// 处理一个 DHCP 报文，返回决策结果，并把事件推给订阅者。
    pub async fn handle_packet(&self, req: &dhcproto::v4::Message, server_ip: Ipv4Addr) -> Outcome {
        let at = now();
        let mut g = self.inner.write().await;
        let ctx = lessor_core::RecvCtx { now: at, server_ip };
        // 拆开借用：配置只读、存储可写，两者是 Inner 的不同字段
        let Inner { server, store, .. } = &mut *g;
        let matched_scope_id = server.matching_scope_id(req, &ctx);
        let outcome = lessor_core::handle(server, store, req, ctx);
        drop(g);

        Counters::bump(&self.counters.packets);
        self.record_packet_activity(at);
        match &outcome {
            Outcome::Reply(r) => match reply_label(&r.msg) {
                "OFFER" => Counters::bump(&self.counters.offers),
                "ACK" => Counters::bump(&self.counters.acks),
                "NAK" => Counters::bump(&self.counters.naks),
                _ => {}
            },
            Outcome::Drop(reason) => {
                Counters::bump(&self.counters.drops);
                if *reason == DropReason::StorageUnavailable {
                    Counters::bump(&self.counters.lease_errors);
                    self.counters
                        .last_lease_error_at
                        .store(at, std::sync::atomic::Ordering::Relaxed);
                }
            }
            Outcome::Handled(_) => {}
        }

        let request = request_label(req);
        let client = client_label(req);
        let mac = lessor_core::server::hardware_mac_of(req);
        let opt61 = lessor_core::server::option_61_hex(req);
        let circuit_id = lessor_core::server::circuit_id_label(req);
        let remote_id = lessor_core::server::remote_id_label(req);
        let vendor_class = lessor_core::server::vendor_class(req);

        let (matched_reservation, ev) = match &outcome {
            Outcome::Reply(r) => {
                let kind = reply_label(&r.msg);
                let matched_reservation = matches!(r.alloc_source, Some(AllocSource::Reservation));
                (
                    matched_reservation,
                    PacketEvent {
                        at,
                        client,
                        request,
                        result: kind,
                        scope_id: Some(r.scope_id),
                        ip: (!r.msg.yiaddr().is_unspecified()).then(|| r.msg.yiaddr()),
                        // NAK 用拒绝原因，其余用地址是怎么选出来的
                        detail: reject_reason(&r.msg)
                            .or_else(|| r.alloc_source.map(|s| alloc_source_text(s).to_owned())),
                        vendor_class,
                        circuit_id: circuit_id.clone(),
                        remote_id: remote_id.clone(),
                    },
                )
            }
            Outcome::Handled(note) => (
                false,
                PacketEvent {
                    at,
                    client,
                    request,
                    result: "HANDLED",
                    scope_id: matched_scope_id,
                    ip: None,
                    detail: Some((*note).to_owned()),
                    vendor_class,
                    circuit_id: circuit_id.clone(),
                    remote_id: remote_id.clone(),
                },
            ),
            Outcome::Drop(r) => (
                false,
                PacketEvent {
                    at,
                    client,
                    request,
                    result: "DROP",
                    scope_id: matched_scope_id,
                    ip: None,
                    // 池满时多半是因为一批地址被静态占用挡住了 —— 把占用者
                    // 说出来，否则界面上只有"地址池已耗尽"，没法排查
                    detail: Some(match r {
                        DropReason::PoolExhausted => {
                            let blocked = self.occupied.blocked_summary();
                            if blocked.is_empty() {
                                drop_reason_text(*r).to_owned()
                            } else {
                                format!("{}（{blocked}）", drop_reason_text(*r))
                            }
                        }
                        _ => drop_reason_text(*r).to_owned(),
                    }),
                    // 没应答的时候最需要知道是什么设备 —— 那正是要排查的那一台
                    vendor_class,
                    circuit_id: circuit_id.clone(),
                    remote_id: remote_id.clone(),
                },
            ),
        };

        let log_entry = DhcpLogEntry {
            at,
            scope_id: ev.scope_id,
            request: ev.request.clone(),
            result: ev.result,
            message_type: match ev.result {
                "OFFER" | "ACK" | "NAK" => ev.result.to_owned(),
                _ => ev.request.clone(),
            },
            mac,
            client_id: ev.client.clone(),
            opt61,
            circuit_id,
            remote_id,
            vendor_class: ev.vendor_class.clone(),
            assigned_ip: ev.ip,
            matched_reservation,
            reason: ev.detail.clone(),
        };
        {
            let mut logs = self.logs.write().await;
            if logs.len() >= DHCP_LOG_CAPACITY {
                logs.pop_front();
            }
            logs.push_back(log_entry);
        }

        let ack_target = match &outcome {
            Outcome::Reply(r)
                if reply_label(&r.msg) == "ACK" && !r.msg.yiaddr().is_unspecified() =>
            {
                Some((r.scope_id, r.msg.yiaddr()))
            }
            _ => None,
        };
        if let Some((scope_id, ip)) = ack_target {
            let lease_snap = self.inner.read().await.store.get_by_ip(scope_id, ip);
            if !self.observe
                && let Some(ddns) = &self.ddns
                && let Some(host) = lease_snap.as_ref().and_then(|l| l.hostname.clone())
            {
                ddns.enqueue_upsert(scope_id, host, std::net::IpAddr::V4(ip));
            }
            if !self.observe
                && let Some(wh) = &self.webhook
            {
                wh.emit(crate::webhook::WebhookEvent {
                    event: "lease.bound".into(),
                    at,
                    scope_id: Some(scope_id),
                    ip: Some(ip.to_string()),
                    client: lease_snap
                        .as_ref()
                        .map(|l| l.client.to_string())
                        .or_else(|| Some(ev.client.clone())),
                    hostname: lease_snap.as_ref().and_then(|l| l.hostname.clone()),
                    vendor_class: ev.vendor_class.clone(),
                    detail: ev.detail.clone(),
                });
            }
            let mut probes = self.lease_probes.write().await;
            let prev = probes.get(&(scope_id, ip)).cloned();
            probes.insert(
                (scope_id, ip),
                LeaseReachability {
                    online: true,
                    is_bmc: prev.as_ref().is_some_and(|p| p.is_bmc),
                    via: prev.as_ref().and_then(|p| p.via),
                    port: prev.as_ref().and_then(|p| p.port),
                    rtt_ms: prev.as_ref().and_then(|p| p.rtt_ms),
                    checked_at: at,
                },
            );
            drop(probes);
            if self.auto_probe {
                self.schedule_scope_probe(scope_id, std::time::Duration::from_millis(800));
            }
        }
        if matches!(outcome, Outcome::Handled(_))
            && req.opts().msg_type() == Some(dhcproto::v4::MessageType::Release)
            && !req.ciaddr().is_unspecified()
            && !self.observe
            && let (Some(ddns), Some(scope_id)) = (&self.ddns, matched_scope_id)
        {
            let host = match req.opts().get(dhcproto::v4::OptionCode::Hostname) {
                Some(dhcproto::v4::DhcpOption::Hostname(h)) if !h.is_empty() => Some(h.clone()),
                _ => None,
            };
            ddns.enqueue_delete(scope_id, host, std::net::IpAddr::V4(req.ciaddr()));
        }
        if matches!(outcome, Outcome::Handled(_))
            && req.opts().msg_type() == Some(dhcproto::v4::MessageType::Decline)
            && !self.observe
            && let Some(wh) = &self.webhook
        {
            let declined_ip = match req.opts().get(dhcproto::v4::OptionCode::RequestedIpAddress) {
                Some(dhcproto::v4::DhcpOption::RequestedIpAddress(ip)) => Some(ip.to_string()),
                _ => None,
            };
            wh.emit(crate::webhook::WebhookEvent {
                event: "ip.declined".into(),
                at,
                scope_id: matched_scope_id,
                ip: declined_ip,
                client: Some(ev.client.clone()),
                hostname: None,
                vendor_class: ev.vendor_class.clone(),
                detail: Some("客户端上报地址冲突（DECLINE）".into()),
            });
        }
        if matches!(outcome, Outcome::Drop(DropReason::PoolExhausted)) {
            if !self.observe
                && let Some(wh) = &self.webhook
            {
                wh.emit(crate::webhook::WebhookEvent {
                    event: "pool.exhausted".into(),
                    at,
                    scope_id: matched_scope_id,
                    ip: None,
                    client: Some(ev.client.clone()),
                    hostname: None,
                    vendor_class: ev.vendor_class.clone(),
                    detail: ev.detail.clone(),
                });
            }
            if let Some(scope_id) = matched_scope_id
                && self.auto_probe
            {
                self.schedule_pool_reclaim(scope_id);
            }
        }

        let changed = !matches!(outcome, Outcome::Drop(_));
        self.emit(Event::Packet(ev));
        if changed {
            self.emit(Event::LeasesChanged);
        }
        outcome
    }

    /// 延迟并防抖地发起一次单作用域在线探测。
    ///
    /// 同一台 B200 上电或插线时，主板 BMC 和 HMC 往往会在几百毫秒内先后拿完
    /// 地址；合并成一次探测既减少冗余包，又能顺便把已拔掉的旧机器标成离线。
    pub fn schedule_scope_probe(&self, scope_id: ScopeId, delay: std::time::Duration) {
        let token = {
            let mut gens = self.probe_gen.lock().unwrap_or_else(|e| e.into_inner());
            let entry = gens.entry(scope_id).or_insert(0);
            *entry = entry.wrapping_add(1);
            *entry
        };
        let state = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let current = state
                .probe_gen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&scope_id)
                .copied();
            if current != Some(token) {
                return;
            }
            let _ = state
                .probe_leases(Some(scope_id), std::time::Duration::from_millis(450))
                .await;
        });
    }

    /// 地址池耗尽时触发一次限频的后台在线探测与离线动态租约回收。
    ///
    /// 仅在开启主动探测（非 `--no-probe` / `--observe`）且为直连作用域时执行；
    /// 每次触发后对同一作用域冷却 15 秒，避免客户端重传 DISCOVER 引发探测风暴。
    pub fn schedule_pool_reclaim(&self, scope_id: ScopeId) {
        const COOLDOWN: std::time::Duration = std::time::Duration::from_secs(15);
        if !self.auto_probe || self.observe {
            return;
        }
        let now_inst = tokio::time::Instant::now();
        {
            let mut last = self
                .last_pool_reclaim
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if last
                .get(&scope_id)
                .is_some_and(|prev| now_inst.saturating_duration_since(*prev) < COOLDOWN)
            {
                return;
            }
            last.insert(scope_id, now_inst);
        }
        let state = self.clone();
        tokio::spawn(async move {
            let _ = state
                .reclaim_offline_leases(scope_id, std::time::Duration::from_millis(450))
                .await;
        });
    }

    /// 探测直连作用域内的租约并回收已确认离线的动态租约。
    ///
    /// 保护边界：
    /// - 仅针对直连（非 `via_relay`）作用域；
    /// - 仅回收 `Bound` 状态的非静态保留租约（不动 `Declined` 隔离记录、不动静态保留）；
    /// - 保留 120 秒宽限期（`last_seen` 在 2 分钟内的不回收，避免重启切换阶段误踢）；
    /// - 仍在线的设备（含 initramfs 阶段下载大镜像）绝不回收。
    pub async fn reclaim_offline_leases(
        &self,
        scope_id: ScopeId,
        timeout: std::time::Duration,
    ) -> usize {
        const RECLAIM_GRACE_SECS: u64 = 120;
        if self.observe {
            return 0;
        }
        let is_direct = {
            let g = self.inner.read().await;
            g.server.scope(scope_id).is_some_and(|s| !s.via_relay)
        };
        if !is_direct {
            return 0;
        }
        let _ = self.probe_leases(Some(scope_id), timeout).await;
        self.reclaim_confirmed_offline_leases(scope_id, RECLAIM_GRACE_SECS)
            .await
    }

    /// 根据当前 `lease_probes` 快照，回收指定直连作用域中已确认离线且超过宽限期的动态租约。
    pub(crate) async fn reclaim_confirmed_offline_leases(
        &self,
        scope_id: ScopeId,
        min_age_secs: u64,
    ) -> usize {
        let offline_ips: Vec<Ipv4Addr> = {
            let probes = self.lease_probes.read().await;
            probes
                .iter()
                .filter(|((sid, _), st)| *sid == scope_id && !st.online)
                .map(|((_, ip), _)| *ip)
                .collect()
        };
        if offline_ips.is_empty() {
            return 0;
        }

        let current = now();
        let mut evicted = Vec::new();
        {
            let mut g = self.inner.write().await;
            let Some(scope) = g.server.scope(scope_id).cloned() else {
                return 0;
            };
            if scope.via_relay {
                return 0;
            }
            for ip in offline_ips {
                if scope.is_reserved_ip(ip) {
                    continue;
                }
                let Some(lease) = g.store.get_by_ip(scope_id, ip) else {
                    continue;
                };
                if lease.state != lessor_core::LeaseState::Bound {
                    continue;
                }
                if current.saturating_sub(lease.last_seen) < min_age_secs {
                    continue;
                }
                if g.store.remove(scope_id, ip).is_some() {
                    evicted.push(ip);
                }
            }
        }

        if !evicted.is_empty() {
            let mut probes = self.lease_probes.write().await;
            for ip in &evicted {
                probes.remove(&(scope_id, *ip));
            }
            drop(probes);
            tracing::info!(
                %scope_id,
                reclaimed = evicted.len(),
                "地址池紧张，已自动回收确认离线的动态租约"
            );
            self.emit(Event::LeasesChanged);
        }
        evicted.len()
    }

    pub async fn leases(&self) -> Vec<Lease> {
        let g = self.inner.read().await;
        g.store.all()
    }

    /// 按最近时间倒序读取结构化 DHCP 事务日志，支持按 MAC、作用域与条数过滤。
    pub async fn dhcp_logs(
        &self,
        mac: Option<&str>,
        scope_id: Option<ScopeId>,
        limit: Option<usize>,
    ) -> Vec<DhcpLogEntry> {
        let max_items = limit.unwrap_or(200).min(DHCP_LOG_CAPACITY);
        if max_items == 0 {
            return Vec::new();
        }
        let mac_filter = mac.map(str::trim).filter(|s| !s.is_empty());
        let parsed_mac = mac_filter.and_then(|s| s.parse::<lessor_core::MacAddr>().ok());
        let parsed_mac_str = parsed_mac.map(|m| m.to_string());
        let mac_sub = mac_filter.map(|s| s.to_ascii_lowercase());

        let logs = self.logs.read().await;
        logs.iter()
            .rev()
            .filter(|entry| scope_id.is_none_or(|want| entry.scope_id == Some(want)))
            .filter(
                |entry| match (parsed_mac, parsed_mac_str.as_deref(), mac_sub.as_deref()) {
                    (Some(want), Some(want_str), _) => {
                        entry.mac == Some(want) || entry.client_id.eq_ignore_ascii_case(want_str)
                    }
                    (_, _, Some(sub)) => {
                        entry.mac.is_some_and(|m| m.to_string().contains(sub))
                            || entry.client_id.to_ascii_lowercase().contains(sub)
                            || entry
                                .opt61
                                .as_deref()
                                .is_some_and(|o| o.to_ascii_lowercase().contains(sub))
                            || entry
                                .circuit_id
                                .as_deref()
                                .is_some_and(|c| c.to_ascii_lowercase().contains(sub))
                            || entry
                                .remote_id
                                .as_deref()
                                .is_some_and(|r| r.to_ascii_lowercase().contains(sub))
                    }
                    _ => true,
                },
            )
            .take(max_items)
            .cloned()
            .collect()
    }

    /// 返回附带实时在线状态的租约视图，供管理界面和探测接口使用。
    pub async fn lease_views(&self) -> Vec<LeaseView> {
        let leases = self.leases().await;
        let probes = self.lease_probes.read().await;
        leases
            .into_iter()
            .map(|lease| {
                let reachability = probes.get(&(lease.scope_id, lease.ip)).cloned();
                LeaseView {
                    lease,
                    reachability,
                }
            })
            .collect()
    }

    /// 并发探测已有租约此刻是否在线（RMCP UDP 623 + TCP 443/80/22）。
    ///
    /// 只探测当前租约表里的地址，不做整段扫描；单次调用通常在几百毫秒内返回。
    pub async fn probe_leases(
        &self,
        scope_id: Option<ScopeId>,
        timeout: std::time::Duration,
    ) -> Vec<LeaseView> {
        let (all_leases, scopes, listeners) = {
            let g = self.inner.read().await;
            (g.store.all(), g.server.scopes.clone(), g.listeners.clone())
        };

        let mut by_scope: HashMap<ScopeId, Vec<Ipv4Addr>> = HashMap::new();
        for lease in &all_leases {
            if scope_id.is_some_and(|want| lease.scope_id != want) {
                continue;
            }
            if matches!(
                lease.state,
                lessor_core::LeaseState::Free | lessor_core::LeaseState::Declined
            ) {
                continue;
            }
            by_scope.entry(lease.scope_id).or_default().push(lease.ip);
        }

        let mut jobs = tokio::task::JoinSet::new();
        for (sid, ips) in by_scope {
            let bind = scopes
                .iter()
                .find(|s| s.id == sid && !s.via_relay)
                .and_then(|s| {
                    listeners
                        .iter()
                        .find(|l| s.contains(l.server_ip))
                        .map(|l| l.server_ip)
                });
            jobs.spawn(async move {
                let results = discovery::probe_hosts(&ips, bind, timeout).await;
                (sid, results)
            });
        }

        let mut updates: Vec<(ScopeId, discovery::Reachability)> = Vec::new();
        while let Some(res) = jobs.join_next().await {
            if let Ok((sid, list)) = res {
                for item in list {
                    updates.push((sid, item));
                }
            }
        }
        let checked_at = now();

        // 重新从存储取有效租约键集合，避免清掉探测期间刚完成 ACK 的新租约在线状态
        let valid_keys: std::collections::HashSet<(ScopeId, Ipv4Addr)> = self
            .leases()
            .await
            .into_iter()
            .map(|l| (l.scope_id, l.ip))
            .collect();
        {
            let mut probes = self.lease_probes.write().await;
            probes.retain(|k, _| valid_keys.contains(k));
            for (sid, item) in updates {
                if !valid_keys.contains(&(sid, item.ip)) {
                    continue;
                }
                probes.insert(
                    (sid, item.ip),
                    LeaseReachability {
                        online: item.online,
                        is_bmc: item.is_bmc,
                        via: item.via,
                        port: item.port,
                        rtt_ms: item.rtt_ms,
                        checked_at,
                    },
                );
            }
        }

        self.emit(Event::LeasesChanged);
        self.lease_views().await
    }

    /// 网卡链路断开（拔线）时，把该作用域下所有租约立即标为离线。
    pub async fn mark_scope_leases_offline(&self, scope_id: ScopeId) {
        let ips: Vec<Ipv4Addr> = self
            .leases()
            .await
            .into_iter()
            .filter(|l| l.scope_id == scope_id)
            .map(|l| l.ip)
            .collect();
        if ips.is_empty() {
            return;
        }
        let checked_at = now();
        {
            let mut probes = self.lease_probes.write().await;
            for ip in ips {
                let prev_is_bmc = probes.get(&(scope_id, ip)).is_some_and(|p| p.is_bmc);
                probes.insert(
                    (scope_id, ip),
                    LeaseReachability {
                        online: false,
                        is_bmc: prev_is_bmc,
                        via: None,
                        port: None,
                        rtt_ms: None,
                        checked_at,
                    },
                );
            }
        }
        self.emit(Event::LeasesChanged);
    }

    /// 获取一次“在这个作用域上扫描”所需的本机监听地址。
    ///
    /// 经 DHCP relay 的作用域没有直接二层链路，不能伪装成直连扫描；禁用
    /// 的作用域也不应被自动化当成正在提供服务。
    pub async fn discovery_target(
        &self,
        id: ScopeId,
    ) -> Result<lessor_net::Ipv4Cidr, DiscoveryTargetError> {
        let g = self.inner.read().await;
        let scope = g
            .server
            .scopes
            .iter()
            .find(|scope| scope.id == id)
            .ok_or(DiscoveryTargetError::NotFound(id))?;
        if !scope.enabled {
            return Err(DiscoveryTargetError::Disabled(id));
        }
        if scope.via_relay {
            return Err(DiscoveryTargetError::ViaRelay(id));
        }
        let listener = g
            .listeners
            .iter()
            .find(|listener| scope.contains(listener.server_ip))
            .ok_or(DiscoveryTargetError::NoListener(id))?;
        Ok(lessor_net::Ipv4Cidr {
            addr: listener.server_ip,
            prefix: scope.prefix,
        })
    }

    pub async fn record_discovery(&self, id: ScopeId, devices: Vec<discovery::Device>) {
        let mut g = self.inner.write().await;
        if !g.server.scopes.iter().any(|scope| scope.id == id) {
            return;
        }
        let seen_at = now();
        let previous = g.discoveries.remove(&id).unwrap_or(CachedDiscovery {
            scanned_at: 0,
            devices: Vec::new(),
        });
        let mut old: HashMap<Ipv4Addr, CachedDevice> = previous
            .devices
            .into_iter()
            .map(|device| (device.device.ip, device))
            .collect();
        let mut merged = Vec::new();
        for mut device in devices {
            let first_seen = match old.remove(&device.ip) {
                Some(previous) => {
                    if device.mac.is_none() {
                        device.mac = previous.device.mac;
                    }
                    device.is_bmc |= previous.device.is_bmc;
                    for source in previous.device.via {
                        if !device.via.contains(&source) {
                            device.via.push(source);
                        }
                    }
                    if device.note.is_none() {
                        device.note = previous.device.note;
                    }
                    previous.first_seen
                }
                None => seen_at,
            };
            merged.push(CachedDevice {
                device,
                first_seen,
                last_seen: seen_at,
            });
        }
        // 轻量巡检没有收到响应不代表设备已经消失；保留最近一天的已知结果，
        // 让使用者依据 lastSeen 判断是否需要重扫。
        merged.extend(
            old.into_values().filter(|device| {
                seen_at.saturating_sub(device.last_seen) <= DISCOVERY_RETENTION_SECS
            }),
        );
        merged.sort_by_key(|device| (!device.device.is_bmc, u32::from(device.device.ip)));
        g.discoveries.insert(
            id,
            CachedDiscovery {
                scanned_at: seen_at,
                devices: merged,
            },
        );
        drop(g);
        self.persist_discoveries().await;
        self.emit(Event::DevicesChanged);
    }

    #[cfg(test)]
    pub async fn discovered_devices(&self, id: ScopeId) -> Option<(CachedDiscovery, Vec<Lease>)> {
        let g = self.inner.read().await;
        let discovery = g.discoveries.get(&id)?.clone();
        let leases = g
            .store
            .all()
            .into_iter()
            .filter(|lease| lease.scope_id == id)
            .collect();
        Some((discovery, leases))
    }

    pub async fn discovery_settings(&self) -> DiscoverySettings {
        self.inner.read().await.discovery_settings.clone()
    }

    pub async fn ddns_config(&self) -> Option<crate::ddns::DdnsConfig> {
        self.inner.read().await.ddns_cfg.clone()
    }

    pub async fn webhooks_config(&self) -> Vec<crate::webhook::WebhookConfig> {
        self.inner.read().await.webhooks_cfg.clone()
    }

    /// 导出完整配置快照（用于备份/迁移）。
    pub async fn export_config(&self) -> Config {
        self.inner.read().await.config()
    }

    /// 校验并原子导入整份配置快照。
    pub async fn import_config(
        &self,
        next: Config,
    ) -> Result<(usize, usize, usize), ConfigChangeError> {
        if let Err(err) = next.check() {
            return Err(ConfigChangeError::Invalid(vec![err.to_string()]));
        }
        let _edit = self.config_edit_lock.lock().await;
        let summary = (next.scopes.len(), next.scopes6.len(), next.listeners.len());
        let ddns_next = next.ddns.clone();
        let wh_next = next.webhooks.clone();
        let new_listeners = next.listeners.clone();
        self.persist_config(&next).await?;
        let old_ips: std::collections::HashSet<Ipv4Addr> = {
            let mut g = self.inner.write().await;
            let prev: std::collections::HashSet<Ipv4Addr> =
                g.listeners.iter().map(|l| l.server_ip).collect();
            Self::publish_config(&mut g, next);
            prev
        };
        if let Some(ddns) = &self.ddns {
            ddns.update_config(ddns_next).await;
        }
        if let Some(wh) = &self.webhook {
            wh.update_configs(wh_next).await;
        }
        if let Some(tx) = &self.new_listener {
            for l in new_listeners {
                if !old_ips.contains(&l.server_ip) {
                    let _ = tx.send(l);
                }
            }
        }
        self.emit(Event::ScopesChanged);
        self.emit(Event::SettingsChanged);
        Ok(summary)
    }

    /// 更新发现 / DDNS / Webhook 等全局设置，立即生效且原子落盘。
    pub async fn update_global_settings(
        &self,
        mode: Option<DiscoveryMode>,
        interval_secs: Option<u64>,
        ddns: Option<Option<crate::ddns::DdnsConfig>>,
        webhooks: Option<Vec<crate::webhook::WebhookConfig>>,
    ) -> Result<
        (
            DiscoverySettings,
            Option<crate::ddns::DdnsConfig>,
            Vec<crate::webhook::WebhookConfig>,
        ),
        ConfigChangeError,
    > {
        let _edit = self.config_edit_lock.lock().await;
        let mut next = self.inner.read().await.config();
        next.discovery.mode = mode.unwrap_or(next.discovery.mode);
        next.discovery.interval_secs = interval_secs.unwrap_or(next.discovery.interval_secs);
        if next.discovery.mode == DiscoveryMode::Periodic
            && !(5 * 60..=24 * 60 * 60).contains(&next.discovery.interval_secs)
        {
            return Err(ConfigChangeError::Invalid(vec![
                "周期扫描间隔必须在 5 分钟到 24 小时之间".into(),
            ]));
        }

        if let Some(new_ddns) = ddns {
            let merged = new_ddns.map(|mut d| {
                if d.tsig_secret.as_deref() == Some("***") {
                    d.tsig_secret = next.ddns.as_ref().and_then(|old| old.tsig_secret.clone());
                }
                if d.webhook_token.as_deref() == Some("***") {
                    d.webhook_token = next.ddns.as_ref().and_then(|old| old.webhook_token.clone());
                }
                d
            });
            if let Some(d) = &merged {
                let errs = d.validate();
                if !errs.is_empty() {
                    return Err(ConfigChangeError::Invalid(errs));
                }
            }
            next.ddns = merged;
        }

        if let Some(new_wh) = webhooks {
            let merged: Vec<crate::webhook::WebhookConfig> = new_wh
                .into_iter()
                .map(|mut w| {
                    if w.secret.as_deref() == Some("***") {
                        w.secret = next
                            .webhooks
                            .iter()
                            .find(|old| old.url == w.url)
                            .and_then(|old| old.secret.clone());
                    }
                    w
                })
                .collect();
            let mut errs = Vec::new();
            for w in &merged {
                errs.extend(w.validate());
            }
            if !errs.is_empty() {
                return Err(ConfigChangeError::Invalid(errs));
            }
            next.webhooks = merged;
        }

        let disc_out = next.discovery.clone();
        let ddns_out = next.ddns.clone();
        let wh_out = next.webhooks.clone();
        self.persist_config(&next).await?;
        {
            let mut g = self.inner.write().await;
            Self::publish_config(&mut g, next);
        }
        if let Some(ddns_handle) = &self.ddns {
            ddns_handle.update_config(ddns_out.clone()).await;
        }
        if let Some(wh_handle) = &self.webhook {
            wh_handle.update_configs(wh_out.clone()).await;
        }
        self.emit(Event::SettingsChanged);
        Ok((disc_out, ddns_out, wh_out))
    }

    /// 批量导入静态保留（先整批校验，全部合法再原子落盘；支持 `dry_run` 与 `replace`）。
    pub async fn import_reservations_bulk(
        &self,
        id: ScopeId,
        items: Vec<lessor_core::Reservation>,
        replace: bool,
        dry_run: bool,
    ) -> Result<usize, ConfigChangeError> {
        let _edit = self.config_edit_lock.lock().await;
        let mut next = {
            let g = self.inner.read().await;
            for item in &items {
                Self::ensure_reservation_ip_usable(&g, id, &item.client, item.ip)?;
            }
            g.config()
        };
        let Some(scope) = next.scopes.iter_mut().find(|s| s.id == id) else {
            return Err(ConfigChangeError::NotFound(format!("没有 {id} 这个作用域")));
        };
        if replace {
            scope.reservations.clear();
        }
        for mut r in items.clone() {
            r.boot = r.boot.filter(|b| !b.is_empty());
            scope.reservations.retain(|x| x.client != r.client);
            scope.reservations.push(r);
        }
        let mut problems: Vec<String> = scope.validate().iter().map(ToString::to_string).collect();
        problems.extend(scope.boot_problems());
        if !problems.is_empty() {
            return Err(ConfigChangeError::Invalid(problems));
        }
        let count = items.len();
        if dry_run {
            return Ok(count);
        }
        self.persist_config(&next).await?;
        {
            let mut g = self.inner.write().await;
            Self::publish_config(&mut g, next);
        }
        self.emit(Event::ScopesChanged);
        Ok(count)
    }

    /// 更新发现策略。周期模式下至少五分钟，避免把一次 BMC 定位误配成
    /// 不停扫网段；手动模式的间隔仅保留为下次切到周期模式时使用。
    #[cfg(test)]
    pub async fn set_discovery_settings(
        &self,
        mode: Option<DiscoveryMode>,
        interval_secs: Option<u64>,
    ) -> Result<DiscoverySettings, ConfigChangeError> {
        let _edit = self.config_edit_lock.lock().await;
        let mut next = self.inner.read().await.config();
        let settings = &mut next.discovery;
        settings.mode = mode.unwrap_or(settings.mode);
        settings.interval_secs = interval_secs.unwrap_or(settings.interval_secs);
        if settings.mode == DiscoveryMode::Periodic
            && !(5 * 60..=24 * 60 * 60).contains(&settings.interval_secs)
        {
            return Err(ConfigChangeError::Invalid(vec![
                "周期扫描间隔必须在 5 分钟到 24 小时之间".into(),
            ]));
        }
        let settings = settings.clone();
        self.persist_config(&next).await?;
        {
            let mut g = self.inner.write().await;
            Self::publish_config(&mut g, next);
        }
        self.emit(Event::SettingsChanged);
        Ok(settings)
    }

    /// 后台轻量刷新用的直连作用域。它刻意排除 relay、禁用或已经丢失
    /// 监听器的作用域，不能对无关网段发探测包。
    pub async fn discovery_targets(&self) -> Vec<(ScopeId, lessor_net::Ipv4Cidr)> {
        let g = self.inner.read().await;
        g.server
            .scopes
            .iter()
            .filter(|scope| scope.enabled && !scope.via_relay)
            .filter_map(|scope| {
                g.listeners
                    .iter()
                    .find(|listener| scope.contains(listener.server_ip))
                    .map(|listener| {
                        (
                            scope.id,
                            lessor_net::Ipv4Cidr {
                                addr: listener.server_ip,
                                prefix: scope.prefix,
                            },
                        )
                    })
            })
            .collect()
    }

    /// 一次快照取出所有（或单个）作用域元数据、发现缓存和租约，
    /// 供 `/api/v1/devices` 与 `/api/v1/scopes/{id}/devices` 避免 N×(N+1) 次状态查询与网卡枚举。
    pub async fn discovery_snapshot(
        &self,
        scope_id: Option<ScopeId>,
    ) -> Vec<(
        lessor_core::Scope,
        Option<Ipv4Addr>,
        Option<CachedDiscovery>,
        Vec<Lease>,
    )> {
        let g = self.inner.read().await;
        let all_leases = g.store.all();
        let mut leases_by_scope: HashMap<ScopeId, Vec<Lease>> = HashMap::new();
        for lease in all_leases {
            if scope_id.is_none_or(|want| lease.scope_id == want) {
                leases_by_scope
                    .entry(lease.scope_id)
                    .or_default()
                    .push(lease);
            }
        }
        g.server
            .scopes
            .iter()
            .filter(|s| scope_id.is_none_or(|want| s.id == want))
            .map(|s| {
                let server_ip = g
                    .listeners
                    .iter()
                    .find(|l| s.contains(l.server_ip))
                    .map(|l| l.server_ip);
                let discovery = g.discoveries.get(&s.id).cloned();
                let leases = leases_by_scope.remove(&s.id).unwrap_or_default();
                (s.clone(), server_ip, discovery, leases)
            })
            .collect()
    }

    /// 检查给定本机监听地址是否仍在当前配置中（`patch_scope` 移除旧监听器后用于优雅退出旧任务）。
    pub async fn has_listener(&self, server_ip: Ipv4Addr) -> bool {
        self.inner
            .read()
            .await
            .listeners
            .iter()
            .any(|l| l.server_ip == server_ip)
    }

    pub async fn scope_status(&self) -> Vec<ScopeStatus> {
        // 先在读锁内快速拍完作用域与占用计数，释放锁后再在阻塞线程池枚举一次网卡，
        // 避免在持锁期间做 N 次同步系统调用阻塞 DHCP 收包路径。
        let mut rows: Vec<ScopeStatus> = {
            let g = self.inner.read().await;
            let t = now();
            g.server
                .scopes
                .iter()
                .map(|s| {
                    let server_ip = g
                        .listeners
                        .iter()
                        .find(|l| s.contains(l.server_ip))
                        .map(|l| l.server_ip);
                    ScopeStatus {
                        id: s.id,
                        name: s.name.clone(),
                        enabled: s.enabled,
                        subnet: s.subnet,
                        prefix: s.prefix,
                        capacity: s.capacity(),
                        used: g.store.store.used_in(s.id, t),
                        reservations: s.reservations.len(),
                        reservation_identifiers: s.reservation_identifiers.clone(),
                        pool_start: s.pools.first().map(|pool| pool.start),
                        pool_end: s.pools.first().map(|pool| pool.end),
                        router: s.router,
                        dns: s.dns.clone(),
                        domain: s.domain.clone(),
                        ntp_servers: s.ntp_servers.clone(),
                        domain_search: s.domain_search.clone(),
                        static_routes: s.static_routes.clone(),
                        custom_options: s.custom_options.clone(),
                        lease_secs: s.lease_secs,
                        server_ip,
                        listener_present: false,
                        via_relay: s.via_relay,
                        boot: s.boot.clone(),
                        boot_policy: s.boot_policy,
                    }
                })
                .collect()
        };

        if rows.iter().any(|r| r.server_ip.is_some()) {
            let local_ips: Option<std::collections::HashSet<Ipv4Addr>> =
                tokio::task::spawn_blocking(lessor_net::interfaces)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .map(|ifaces| {
                        ifaces
                            .into_iter()
                            .flat_map(|i| i.ipv4.into_iter().map(|c| c.addr))
                            .collect()
                    });
            for row in &mut rows {
                row.listener_present = row.server_ip.is_some_and(|ip| {
                    // 枚举网卡失败时不武断报警，仅明确找不到该地址才标 false
                    local_ips.as_ref().is_none_or(|set| set.contains(&ip))
                });
            }
        }

        rows
    }

    /// Prometheus 文本格式的指标。
    ///
    /// 不引 prometheus crate：就这几个计数器，手写比多一个依赖便宜，
    /// 格式也简单到不会写错。
    pub async fn metrics(&self) -> String {
        use std::fmt::Write;
        let c = &self.counters;
        let scopes = self.scope_status().await;
        let mut out = String::new();

        let counters = [
            (
                "lessor_lease_storage_errors_total",
                "租约存储故障导致未应答的报文数",
                Counters::get(&c.lease_errors),
            ),
            (
                "lessor_packets_total",
                "收到并处理的 DHCP 报文数",
                Counters::get(&c.packets),
            ),
            (
                "lessor_offers_total",
                "生成的 OFFER 数",
                Counters::get(&c.offers),
            ),
            ("lessor_acks_total", "生成的 ACK 数", Counters::get(&c.acks)),
            ("lessor_naks_total", "生成的 NAK 数", Counters::get(&c.naks)),
            (
                "lessor_replies_sent_total",
                "交给 UDP socket 发送成功的应答数",
                Counters::get(&c.sent),
            ),
            (
                "lessor_reply_errors_total",
                "编码或发送失败的应答数",
                Counters::get(&c.send_errors),
            ),
            (
                "lessor_drops_total",
                "未应答的报文数",
                Counters::get(&c.drops),
            ),
            (
                "lessor_ddns_updates_total",
                "成功完成的 DDNS 更新数",
                Counters::get(&c.ddns_updates),
            ),
            (
                "lessor_ddns_errors_total",
                "DDNS 更新失败或队列丢弃数",
                Counters::get(&c.ddns_errors),
            ),
            (
                "lessor_webhook_deliveries_total",
                "成功送达的事件 Webhook 数",
                Counters::get(&c.webhook_deliveries),
            ),
            (
                "lessor_webhook_errors_total",
                "事件 Webhook 投递失败或队列丢弃数",
                Counters::get(&c.webhook_errors),
            ),
        ];
        for (name, help, v) in counters {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} counter");
            let _ = writeln!(out, "{name} {v}");
        }

        let _ = writeln!(out, "# HELP lessor_uptime_seconds 进程已运行时长");
        let _ = writeln!(out, "# TYPE lessor_uptime_seconds gauge");
        let _ = writeln!(out, "lessor_uptime_seconds {}", self.uptime_secs());

        // 按作用域的容量与占用 —— 告警最常用的就是"池要满了"
        let escape_label = |v: &str| {
            let mut out = String::with_capacity(v.len());
            for ch in v.chars() {
                match ch {
                    '\\' => out.push_str("\\\\"),
                    '"' => out.push_str("\\\""),
                    '\n' => out.push_str("\\n"),
                    other => out.push(other),
                }
            }
            out
        };
        let _ = writeln!(out, "# HELP lessor_scope_capacity 作用域可分配地址总数");
        let _ = writeln!(out, "# TYPE lessor_scope_capacity gauge");
        for s in &scopes {
            let _ = writeln!(
                out,
                "lessor_scope_capacity{{scope_id=\"{}\",scope=\"{}\"}} {}",
                s.id.0,
                escape_label(&s.name),
                s.capacity
            );
        }
        let _ = writeln!(out, "# HELP lessor_scope_used 作用域已占用地址数");
        let _ = writeln!(out, "# TYPE lessor_scope_used gauge");
        for s in &scopes {
            let _ = writeln!(
                out,
                "lessor_scope_used{{scope_id=\"{}\",scope=\"{}\"}} {}",
                s.id.0,
                escape_label(&s.name),
                s.used
            );
        }
        out
    }

    pub async fn readiness(&self) -> crate::health::Readiness {
        use crate::health::{ListenerHealth, Readiness};
        enum WriteProbe {
            None,
            Sqlite(crate::sqlite::SqliteStore),
            Postgres(crate::postgres::PostgresStore),
        }
        let (enabled_count, all_direct_have_listener, listeners, lease_store, probe_handle) = {
            let g = self.inner.read().await;
            let enabled: Vec<_> = g
                .server
                .scopes
                .iter()
                .filter(|scope| scope.enabled)
                .collect();
            // Remote scopes can receive traffic through any configured listener.
            let listeners: Vec<_> = g
                .listeners
                .iter()
                .map(|l| ListenerHealth {
                    server_ip: l.server_ip,
                    bound: self.bound_listeners.contains(l.server_ip),
                    required: enabled
                        .iter()
                        .any(|s| s.via_relay || s.contains(l.server_ip)),
                })
                .collect();
            let all_direct_have_listener = enabled
                .iter()
                .all(|s| s.via_relay || listeners.iter().any(|l| s.contains(l.server_ip)));
            let (lease_store, probe_handle) = match &g.store.store {
                Store::Memory(_) => ("memory", WriteProbe::None),
                Store::Sqlite(db) => ("sqlite", WriteProbe::Sqlite(db.clone())),
                Store::Postgres(db) => ("postgres", WriteProbe::Postgres(db.clone())),
            };
            (
                enabled.len(),
                all_direct_have_listener,
                listeners,
                lease_store,
                probe_handle,
            )
        };
        let writable = match probe_handle {
            WriteProbe::None => true,
            WriteProbe::Sqlite(db) => tokio::task::spawn_blocking(move || db.check_writable())
                .await
                .unwrap_or(false),
            WriteProbe::Postgres(db) => tokio::task::spawn_blocking(move || db.check_writable())
                .await
                .unwrap_or(false),
        };
        let ready = !self.observe
            && writable
            && enabled_count > 0
            && !listeners.is_empty()
            && listeners.iter().all(|l| !l.required || l.bound)
            && all_direct_have_listener;
        let last_lease_error_at = Counters::get(&self.counters.last_lease_error_at);
        Readiness {
            ready,
            observing: self.observe,
            enabled_scopes: enabled_count,
            listeners,
            lease_store,
            writable,
            last_lease_error_at: (last_lease_error_at != 0).then_some(last_lease_error_at),
        }
    }

    /// 作用域与监听器的快照 —— 后台探测要用。
    pub async fn scopes_and_listeners(&self) -> (Vec<lessor_core::Scope>, Vec<Listener>) {
        let g = self.inner.read().await;
        (g.server.scopes.clone(), g.listeners.clone())
    }

    pub async fn listeners(&self) -> Vec<Listener> {
        let mut listeners = self.inner.read().await.listeners.clone();
        if listeners.iter().all(|l| l.iface.is_some()) {
            return listeners;
        }
        // 一次性在阻塞线程中枚举网卡并按 IP 反查归属网卡，避免逐个阻塞异步线程。
        let ifaces = tokio::task::spawn_blocking(lessor_net::interfaces)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        for listener in &mut listeners {
            if listener.iface.is_none() {
                let mut owners = ifaces
                    .iter()
                    .filter(|i| i.ipv4.iter().any(|c| c.addr == listener.server_ip))
                    .map(|i| i.name.as_str());
                if let Some(first) = owners.next()
                    && (cfg!(not(target_os = "linux")) || owners.next().is_none())
                {
                    listener.iface = Some(first.to_owned());
                }
            }
        }
        listeners
    }

    /// 运行时新建作用域。
    ///
    /// 会先跑 `Scope::validate` 与跨对象检查。直连作用域必须有落在该网段的
    /// 监听器；经中继作用域只要指定一个本机监听地址即可。
    pub async fn add_scope(
        &self,
        mut scope: lessor_core::Scope,
        server_ip: Ipv4Addr,
    ) -> Result<ScopeId, ConfigChangeError> {
        // 运行时新建的作用域也要能装机：没有显式配引导参数时沿用
        // --boot-dir 推出来的那份，和启动时载入的作用域保持一致。
        if scope.boot.is_none() {
            scope.boot = self.default_boot.as_deref().cloned();
        }

        let _edit = self.config_edit_lock.lock().await;
        let mut next = self.inner.read().await.config();

        let mut problems = Vec::new();
        if !scope.via_relay && !scope.contains(server_ip) {
            problems.push(format!(
                "监听地址 {server_ip} 不在作用域 {}/{} 内",
                scope.subnet, scope.prefix
            ));
        }

        // 该网段还没有监听器时自动补一个：本机在这个网段上的地址就是
        // 它的 server_ip。找不到才是真的错 —— 那说明这台机器根本不在
        // 用户填的网段里，建了作用域也收不到包。
        let mut listener_to_start = None;
        if !next.listeners.iter().any(|l| l.server_ip == server_ip) {
            match tokio::task::spawn_blocking(move || Listener::for_local_address(server_ip)).await
            {
                Ok(Ok(listener)) => listener_to_start = Some(listener),
                Ok(Err(error)) => problems.push(error.to_string()),
                Err(error) => problems.push(format!("校验本机监听地址失败：{error}")),
            }
        }

        // 直连时服务端自己的地址永远不能被分给客户端。经中继时 server_ip
        // 在另一个网段，不能把它误塞进这个远端地址池的排除项。
        if !scope.via_relay && !scope.exclusions.iter().any(|r| r.contains(server_ip)) {
            scope
                .exclusions
                .push(lessor_core::Range::new(server_ip, server_ip).expect("单地址范围总是有效"));
        }
        let mut listeners = next.listeners.clone();
        listeners.extend(listener_to_start.iter().cloned());
        if !scope.via_relay {
            let matching_ips: Vec<Ipv4Addr> = listeners
                .iter()
                .filter(|l| scope.contains(l.server_ip))
                .map(|l| l.server_ip)
                .collect();
            for ip in matching_ips {
                if scope.pools.iter().any(|r| r.contains(ip))
                    && !scope.exclusions.iter().any(|r| r.contains(ip))
                {
                    scope
                        .exclusions
                        .push(lessor_core::Range::new(ip, ip).expect("单地址范围总是有效"));
                }
                if scope.is_reserved_ip(ip) {
                    problems.push(format!(
                        "作用域 {} 的静态保留不能使用服务端监听地址 {}",
                        scope.name, ip
                    ));
                }
            }
        }
        problems.extend(scope.validate().iter().map(ToString::to_string));
        problems.extend(scope.boot_problems());
        if let Some(error) = crate::config::scope_conflict(&scope, next.scopes.iter(), &listeners) {
            problems.push(error);
        }
        if !problems.is_empty() {
            return Err(ConfigChangeError::Invalid(problems));
        }

        // id 由服务端分配，前端不该猜
        let last_id = next.scopes.iter().map(|s| s.id.0).max().unwrap_or(0);
        let id = ScopeId(
            last_id
                .checked_add(1)
                .ok_or_else(|| ConfigChangeError::Invalid(vec!["作用域 ID 已耗尽".to_owned()]))?,
        );
        scope.id = id;
        next.scopes.push(scope);
        next.listeners = listeners;
        self.persist_config(&next).await?;
        {
            let mut g = self.inner.write().await;
            Self::publish_config(&mut g, next);
        }

        // 真正把收包任务起起来。发不出去（main 已退出）时作用域仍然建了，
        // 但收不到包 —— 这种情况只在关停途中出现。
        if let (Some(tx), Some(l)) = (&self.new_listener, listener_to_start) {
            let _ = tx.send(l);
        }

        self.emit(Event::ScopesChanged);
        Ok(id)
    }

    pub async fn scope_reservations(&self, id: ScopeId) -> Option<Vec<lessor_core::Reservation>> {
        let g = self.inner.read().await;
        g.server.scope(id).map(|scope| scope.reservations.clone())
    }

    pub async fn scope_http_url(&self, id: ScopeId) -> Option<(Ipv4Addr, u8, Option<String>)> {
        let g = self.inner.read().await;
        g.server.scope(id).map(|scope| {
            (
                scope.subnet,
                scope.prefix,
                scope.boot.as_ref().and_then(|b| b.http_url.clone()),
            )
        })
    }

    pub async fn patch_scope_http_url(
        &self,
        id: ScopeId,
        http_url: Option<String>,
        expected: Option<Option<String>>,
    ) -> Result<(), ConfigChangeError> {
        let _edit = self.config_edit_lock.lock().await;
        let mut config = self.inner.read().await.config();
        let Some(index) = config.scopes.iter().position(|s| s.id == id) else {
            return Err(ConfigChangeError::NotFound(format!("没有 {id} 这个作用域")));
        };
        let mut next = config.scopes[index].clone();
        if let Some(exp) = expected {
            let current = next.boot.as_ref().and_then(|b| b.http_url.as_deref());
            let exp_norm = exp.as_deref().map(str::trim).filter(|s| !s.is_empty());
            if current != exp_norm {
                return Err(ConfigChangeError::Conflict(format!(
                    "httpUrl 已被并发修改：当前为 {}，期望为 {}",
                    current.unwrap_or("null"),
                    exp_norm.unwrap_or("null")
                )));
            }
        }

        let next_url = http_url
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        match next_url {
            Some(url) => {
                let boot = next.boot.get_or_insert_with(Default::default);
                boot.http_url = Some(url);
            }
            None => {
                if let Some(boot) = next.boot.as_mut() {
                    boot.http_url = None;
                    if boot.is_empty() {
                        next.boot = None;
                    }
                }
            }
        }

        let problems = next.boot_problems();
        if !problems.is_empty() {
            return Err(ConfigChangeError::Invalid(problems));
        }

        config.scopes[index] = next;
        self.persist_config(&config).await?;
        {
            let mut g = self.inner.write().await;
            Self::publish_config(&mut g, config);
        }

        self.emit(Event::ScopesChanged);
        Ok(())
    }

    /// 改一个作用域的可变部分。
    ///
    /// 直连作用域允许原地切换本机监听地址与前缀：会自动拉起新监听器、
    /// 更新子网与指向旧本机地址的引导参数，并清理旧网段的租约与越界保留。
    pub async fn patch_scope(
        &self,
        id: ScopeId,
        patch: ScopePatch,
    ) -> Result<(), ConfigChangeError> {
        let _edit = self.config_edit_lock.lock().await;
        let mut config = self.inner.read().await.config();
        let Some(index) = config.scopes.iter().position(|s| s.id == id) else {
            return Err(ConfigChangeError::NotFound(format!("没有 {id} 这个作用域")));
        };

        // 改在副本上验证，通过了才落回去 —— 免得校验失败时留下半改的状态
        let mut next = config.scopes[index].clone();
        let old_subnet = next.subnet;
        let old_prefix = next.prefix;
        let old_server_ip = (!next.via_relay)
            .then(|| {
                config
                    .listeners
                    .iter()
                    .find(|l| next.contains(l.server_ip))
                    .map(|l| l.server_ip)
            })
            .flatten();

        let mut problems: Vec<String> = Vec::new();
        let mut listeners = config.listeners.clone();
        let mut listener_to_start: Option<Listener> = None;

        if patch.server_ip.is_some() || patch.prefix.is_some() {
            if next.via_relay {
                problems.push("经 DHCP 中继的作用域不支持原地修改网段和监听地址".into());
            } else {
                let new_prefix = patch.prefix.unwrap_or(next.prefix);
                if new_prefix == 0 || new_prefix > 32 {
                    problems.push("前缀长度要在 1-32 之间".into());
                } else if let Some(new_ip) = patch.server_ip.or(old_server_ip) {
                    let mask = u32::MAX
                        .checked_shl(32 - u32::from(new_prefix))
                        .unwrap_or(0);
                    let new_subnet = Ipv4Addr::from(u32::from(new_ip) & mask);
                    let subnet_changed = new_subnet != old_subnet || new_prefix != old_prefix;
                    let listener_changed = old_server_ip != Some(new_ip);

                    if subnet_changed || listener_changed {
                        if !listeners.iter().any(|l| l.server_ip == new_ip) {
                            match tokio::task::spawn_blocking(move || {
                                Listener::for_local_address(new_ip)
                            })
                            .await
                            {
                                Ok(Ok(l)) => {
                                    listeners.push(l.clone());
                                    listener_to_start = Some(l);
                                }
                                Ok(Err(error)) => problems.push(error.to_string()),
                                Err(error) => {
                                    problems.push(format!("校验本机监听地址失败：{error}"))
                                }
                            }
                        }

                        next.subnet = new_subnet;
                        next.prefix = new_prefix;
                        let in_new_subnet =
                            |ip: Ipv4Addr| (u32::from(ip) & mask) == u32::from(new_subnet);

                        // 移除旧本机地址的单点排除和跨网段残留排除，再确保新本机地址被排除。
                        next.exclusions.retain(|r| {
                            let is_old_self = old_server_ip
                                .is_some_and(|old| r.start == old && r.end == old && old != new_ip);
                            !is_old_self && in_new_subnet(r.start) && in_new_subnet(r.end)
                        });
                        if !next.exclusions.iter().any(|r| r.contains(new_ip)) {
                            next.exclusions.push(
                                lessor_core::Range::new(new_ip, new_ip)
                                    .expect("单地址范围总是有效"),
                            );
                        }

                        // 越出新子网或与新监听地址冲突的静态保留已无效，随网段切换一并清理。
                        next.reservations
                            .retain(|r| in_new_subnet(r.ip) && r.ip != new_ip);

                        // 若引导参数仍指向旧本机地址且本次未显式改 boot，自动改写到新本机地址。
                        if patch.boot.is_none()
                            && let (Some(old_ip), Some(boot)) = (old_server_ip, next.boot.as_mut())
                            && old_ip != new_ip
                        {
                            rewrite_boot_host(boot, old_ip, new_ip);
                        }

                        // 旧监听器若不再被其他作用域使用，顺手清理，避免监听器表残留死地址。
                        if let Some(old_ip) = old_server_ip
                            && old_ip != new_ip
                        {
                            let still_used = config
                                .scopes
                                .iter()
                                .filter(|s| s.id != id)
                                .any(|s| s.via_relay || s.contains(old_ip));
                            if !still_used {
                                listeners.retain(|l| l.server_ip != old_ip);
                            }
                        }
                    }
                } else {
                    problems.push("需要指定新的本机监听地址".into());
                }
            }
        }

        if let Some(name) = patch.name {
            next.name = name;
        }
        if let Some(enabled) = patch.enabled {
            next.enabled = enabled;
        }
        if let Some((start, end)) = patch.pool {
            let Some(range) = lessor_core::Range::new(start, end) else {
                return Err(ConfigChangeError::Invalid(vec![
                    "地址池起止顺序不对".into(),
                ]));
            };
            next.pools = vec![range];
        }
        if let Some(router) = patch.router {
            next.router = router;
        }
        if let Some(dns) = patch.dns {
            next.dns = dns;
        }
        if let Some(domain) = patch.domain {
            next.domain = domain
                .map(|d| d.trim().to_owned())
                .filter(|d| !d.is_empty());
        }
        if let Some(ntp_servers) = patch.ntp_servers {
            next.ntp_servers = ntp_servers;
        }
        if let Some(domain_search) = patch.domain_search {
            next.domain_search = domain_search;
        }
        if let Some(static_routes) = patch.static_routes {
            next.static_routes = static_routes;
        }
        if let Some(custom_options) = patch.custom_options {
            next.custom_options = custom_options;
        }
        if let Some(secs) = patch.lease_secs {
            next.lease_secs = secs;
            next.offer_secs = next.offer_secs.min(secs);
        }
        if let Some(ids) = patch.reservation_identifiers {
            next.reservation_identifiers = ids;
        }
        if let Some(boot) = patch.boot {
            next.boot = boot.filter(|b| !b.is_empty());
        }
        if let Some(policy) = patch.boot_policy {
            next.boot_policy = policy;
        }

        if !next.via_relay {
            // 确保落在该直连作用域内的监听地址始终在排除列表中，防止持久化后下次启动 Config::load 失败
            let matching_ips: Vec<Ipv4Addr> = listeners
                .iter()
                .filter(|l| next.contains(l.server_ip))
                .map(|l| l.server_ip)
                .collect();
            for ip in matching_ips {
                if next.pools.iter().any(|r| r.contains(ip))
                    && !next.exclusions.iter().any(|r| r.contains(ip))
                {
                    next.exclusions
                        .push(lessor_core::Range::new(ip, ip).expect("单地址范围总是有效"));
                }
                if next.is_reserved_ip(ip) {
                    problems.push(format!(
                        "作用域 {} 的静态保留不能使用服务端监听地址 {}",
                        next.name, ip
                    ));
                }
            }
        }

        problems.extend(next.validate().iter().map(ToString::to_string));
        problems.extend(next.boot_problems());
        if let Some(error) = crate::config::scope_conflict(
            &next,
            config.scopes.iter().filter(|s| s.id != id),
            &listeners,
        ) {
            problems.push(error);
        }
        if !problems.is_empty() {
            return Err(ConfigChangeError::Invalid(problems));
        }

        let subnet_changed = next.subnet != old_subnet || next.prefix != old_prefix;
        config.scopes[index] = next;
        config.listeners = listeners;
        self.persist_config(&config).await?;

        let dropped_leases = {
            let mut g = self.inner.write().await;
            Self::publish_config(&mut g, config);
            if subnet_changed {
                g.discoveries.remove(&id);
                g.store.clear_scope(id)
            } else {
                0
            }
        };

        if let (Some(tx), Some(l)) = (&self.new_listener, listener_to_start) {
            let _ = tx.send(l);
        }

        if subnet_changed {
            self.lease_probes
                .write()
                .await
                .retain(|(sid, _), _| *sid != id);
            self.persist_discoveries().await;
            if dropped_leases > 0 {
                self.emit(Event::LeasesChanged);
            }
            self.emit(Event::DevicesChanged);
        }

        self.emit(Event::ScopesChanged);
        Ok(())
    }

    /// 删一个作用域，连同它的租约。
    ///
    /// 监听器留着不动：它只是"在这块网卡上收包"，没有作用域时收到的请求
    /// 会以 NoMatchingScope 落地，界面上看得见。贸然关掉反而会让同网段
    /// 新建的作用域收不到包。
    pub async fn remove_scope(&self, id: ScopeId) -> Result<usize, ConfigChangeError> {
        let _edit = self.config_edit_lock.lock().await;
        let mut next = self.inner.read().await.config();
        let before = next.scopes.len();
        next.scopes.retain(|s| s.id != id);
        if next.scopes.len() == before {
            return Err(ConfigChangeError::NotFound(format!("没有 {id} 这个作用域")));
        }
        self.persist_config(&next).await?;
        let dropped = {
            let mut g = self.inner.write().await;
            Self::publish_config(&mut g, next);
            g.discoveries.remove(&id);
            g.store.clear_scope(id)
        };

        self.lease_probes
            .write()
            .await
            .retain(|(sid, _), _| *sid != id);
        self.persist_discoveries().await;
        self.emit(Event::ScopesChanged);
        if dropped > 0 {
            self.emit(Event::LeasesChanged);
        }
        Ok(dropped)
    }

    fn ensure_reservation_ip_usable(
        g: &Inner,
        id: ScopeId,
        client: &lessor_core::ClientId,
        ip: Ipv4Addr,
    ) -> Result<(), ConfigChangeError> {
        let Some(scope) = g.server.scope(id) else {
            return Err(ConfigChangeError::NotFound(format!("没有 {id} 这个作用域")));
        };
        if !scope.via_relay
            && g.listeners
                .iter()
                .any(|l| scope.contains(l.server_ip) && l.server_ip == ip)
        {
            return Err(ConfigChangeError::Invalid(vec![format!(
                "静态保留不能使用服务端监听地址 {ip}"
            )]));
        }
        let held = g
            .store
            .try_get_by_ip(id, ip)
            .map_err(|_| ConfigChangeError::Invalid(vec!["租约库不可读，请稍后重试".to_owned()]))?;
        let at = now();
        if let Some(lease) = held {
            let same_mac = match (client, lease.hardware_mac()) {
                (lessor_core::ClientId::Mac(m), Some(hw)) => *m == hw,
                _ => false,
            };
            // Option 82 端口保留绑的是物理交换机端口，允许接管当前端口上旧硬件的有效租约
            // （仍严格尊重 DECLINE 地址冲突隔离期）。
            if !lease.is_expired(at)
                && (lease.state == lessor_core::LeaseState::Declined
                    || (lease.is_active(at)
                        && !client.is_relay_agent_id()
                        && &lease.client != client
                        && !same_mac))
            {
                return Err(ConfigChangeError::Invalid(vec![format!(
                    "{ip} 已被占用或正在冲突隔离，请等待释放或到期后再设置保留"
                )]));
            }
        }
        Ok(())
    }

    /// 加一条静态保留。现场把 BMC 钉死到规划地址就靠它。
    pub async fn add_reservation(
        &self,
        id: ScopeId,
        mut r: lessor_core::scope::Reservation,
    ) -> Result<(), ConfigChangeError> {
        r.boot = r.boot.filter(|b| !b.is_empty());
        let _edit = self.config_edit_lock.lock().await;
        let mut next = {
            let g = self.inner.read().await;
            Self::ensure_reservation_ip_usable(&g, id, &r.client, r.ip)?;
            g.config()
        };
        let Some(scope) = next.scopes.iter_mut().find(|s| s.id == id) else {
            return Err(ConfigChangeError::NotFound(format!("没有 {id} 这个作用域")));
        };

        // 同一个客户端只保留一条，重复配等于改
        scope.reservations.retain(|x| x.client != r.client);
        scope.reservations.push(r);

        let mut problems: Vec<String> = scope.validate().iter().map(ToString::to_string).collect();
        problems.extend(scope.boot_problems());
        if !problems.is_empty() {
            return Err(ConfigChangeError::Invalid(problems));
        }
        self.persist_config(&next).await?;
        {
            let mut g = self.inner.write().await;
            Self::publish_config(&mut g, next);
        }

        self.emit(Event::ScopesChanged);
        Ok(())
    }

    /// 局部修改已有静态保留（例如装机完成后单独关闭或覆写该 MAC 的网启选项）。
    pub async fn patch_reservation(
        &self,
        id: ScopeId,
        client: &lessor_core::ClientId,
        patch: ReservationPatch,
    ) -> Result<(), ConfigChangeError> {
        let _edit = self.config_edit_lock.lock().await;
        let mut next = {
            let g = self.inner.read().await;
            let Some(existing_scope) = g.server.scope(id) else {
                return Err(ConfigChangeError::NotFound(format!("没有 {id} 这个作用域")));
            };
            if !existing_scope
                .reservations
                .iter()
                .any(|x| &x.client == client)
            {
                return Err(ConfigChangeError::NotFound("没有这条保留".into()));
            }
            if let Some(new_ip) = patch.ip {
                Self::ensure_reservation_ip_usable(&g, id, client, new_ip)?;
            }
            g.config()
        };
        let scope = next
            .scopes
            .iter_mut()
            .find(|s| s.id == id)
            .expect("已确认作用域存在");
        let res = scope
            .reservations
            .iter_mut()
            .find(|x| &x.client == client)
            .expect("已确认保留条目存在");

        if let Some(new_ip) = patch.ip {
            res.ip = new_ip;
        }
        if let Some(hostname) = patch.hostname {
            res.hostname = hostname.filter(|h| !h.is_empty());
        }
        if let Some(boot) = patch.boot {
            res.boot = boot.filter(|b| !b.is_empty());
        }

        let mut problems: Vec<String> = scope.validate().iter().map(ToString::to_string).collect();
        problems.extend(scope.boot_problems());
        if !problems.is_empty() {
            return Err(ConfigChangeError::Invalid(problems));
        }
        self.persist_config(&next).await?;
        {
            let mut g = self.inner.write().await;
            Self::publish_config(&mut g, next);
        }

        self.emit(Event::ScopesChanged);
        Ok(())
    }

    /// 删一条静态保留。已经发出去的租约不动 —— 到期自然回收。
    pub async fn remove_reservation(
        &self,
        id: ScopeId,
        client: &lessor_core::ClientId,
    ) -> Result<bool, ConfigChangeError> {
        let _edit = self.config_edit_lock.lock().await;
        let mut next = self.inner.read().await.config();
        let Some(scope) = next.scopes.iter_mut().find(|s| s.id == id) else {
            return Err(ConfigChangeError::NotFound(format!("没有 {id} 这个作用域")));
        };
        let before = scope.reservations.len();
        scope.reservations.retain(|x| &x.client != client);
        let removed = scope.reservations.len() != before;
        if removed {
            self.persist_config(&next).await?;
            {
                let mut g = self.inner.write().await;
                Self::publish_config(&mut g, next);
            }
            self.emit(Event::ScopesChanged);
        }
        Ok(removed)
    }

    /// 手工撤销一条租约。返回是否真的删掉了。
    pub async fn revoke(&self, scope: ScopeId, ip: Ipv4Addr) -> bool {
        let removed = self.inner.write().await.store.remove(scope, ip);
        if let Some(lease) = removed {
            if !self.observe
                && let Some(ddns) = &self.ddns
            {
                ddns.enqueue_delete(scope, lease.hostname, std::net::IpAddr::V4(ip));
            }
            self.lease_probes.write().await.remove(&(scope, ip));
            self.emit(Event::LeasesChanged);
            return true;
        }
        false
    }

    /// 批量清理租约：可按作用域过滤，也可只清理最近一次探测确认离线的租约。
    pub async fn clear_leases(&self, scope: Option<ScopeId>, offline_only: bool) -> usize {
        if offline_only {
            let offline_keys: Vec<(ScopeId, Ipv4Addr)> = {
                let probes = self.lease_probes.read().await;
                probes
                    .iter()
                    .filter(|((sid, _), status)| {
                        !status.online && scope.is_none_or(|want| *sid == want)
                    })
                    .map(|(k, _)| *k)
                    .collect()
            };
            if offline_keys.is_empty() {
                return 0;
            }
            let mut cleared = 0;
            {
                let mut g = self.inner.write().await;
                for (sid, ip) in &offline_keys {
                    if g.store.remove(*sid, *ip).is_some() {
                        cleared += 1;
                    }
                }
            }
            if cleared > 0 {
                let mut probes = self.lease_probes.write().await;
                for key in offline_keys {
                    probes.remove(&key);
                }
                drop(probes);
                self.emit(Event::LeasesChanged);
            }
            return cleared;
        }

        let cleared = {
            let mut g = self.inner.write().await;
            match scope {
                Some(id) => g.store.clear_scope(id),
                None => {
                    let sids: std::collections::HashSet<ScopeId> =
                        g.store.all().into_iter().map(|l| l.scope_id).collect();
                    let mut total = 0;
                    for sid in sids {
                        total += g.store.clear_scope(sid);
                    }
                    total
                }
            }
        };

        if cleared > 0 {
            let mut probes = self.lease_probes.write().await;
            match scope {
                Some(id) => probes.retain(|(sid, _), _| *sid != id),
                None => probes.clear(),
            }
            drop(probes);
            self.emit(Event::LeasesChanged);
        }
        cleared
    }

    /// 清掉过期租约。返回清理条数。
    pub async fn reap(&self) -> usize {
        use lessor_core::dhcp6::LeaseStore6;
        let (n, remaining) = {
            let mut g = self.inner.write().await;
            let t = now();
            let n4 = g.store.reap(t);
            let n6 = g.store6.reap(t);
            let n = n4 + n6;
            let remaining: std::collections::HashSet<(ScopeId, Ipv4Addr)> = if n4 > 0 {
                g.store
                    .all()
                    .into_iter()
                    .map(|l| (l.scope_id, l.ip))
                    .collect()
            } else {
                std::collections::HashSet::new()
            };
            (n, remaining)
        };
        if n > 0 {
            self.lease_probes
                .write()
                .await
                .retain(|k, _| remaining.contains(k));
            self.emit(Event::Reaped { count: n });
            self.emit(Event::LeasesChanged);
        }
        n
    }

    // ---------- DHCPv6 ----------

    pub async fn handle_packet6_wire(
        &self,
        raw: &[u8],
        scope_hint: Option<ScopeId>,
    ) -> lessor_core::dhcp6::WireOutcome6 {
        let at = now();
        self.record_packet_activity(at);
        let outcome = {
            let mut g = self.inner.write().await;
            let Inner {
                server6, store6, ..
            } = &mut *g;
            lessor_core::dhcp6::handle6_wire(server6, store6, raw, at, scope_hint)
        };
        if let lessor_core::dhcp6::WireOutcome6::Reply { ref reply, .. } = outcome {
            if !self.observe
                && let Some(ddns) = &self.ddns
            {
                if reply.acked
                    && let (Some(ip), Some(host)) = (reply.assigned_ip, reply.hostname.clone())
                {
                    ddns.enqueue_upsert(reply.scope_id, host, std::net::IpAddr::V6(ip));
                }
                for ip in &reply.released {
                    ddns.enqueue_delete(
                        reply.scope_id,
                        reply.hostname.clone(),
                        std::net::IpAddr::V6(*ip),
                    );
                }
            }
            self.emit(Event::LeasesChanged);
        }
        outcome
    }

    pub async fn scopes6(&self) -> Vec<Scope6Status> {
        use lessor_core::dhcp6::LeaseStore6;
        let g = self.inner.read().await;
        let t = now();
        g.server6
            .scopes
            .iter()
            .map(|s| Scope6Status {
                scope: s.clone(),
                used: g.store6.used_in(s.id, t),
            })
            .collect()
    }

    pub async fn leases6(&self) -> Vec<lessor_core::dhcp6::Lease6> {
        use lessor_core::dhcp6::LeaseStore6;
        self.inner.read().await.store6.all()
    }

    pub async fn add_scope6(
        &self,
        mut scope: lessor_core::dhcp6::Scope6,
    ) -> Result<ScopeId, ConfigChangeError> {
        let _edit = self.config_edit_lock.lock().await;
        let mut next = self.inner.read().await.config();
        let problems = scope.validate();
        if !problems.is_empty() {
            return Err(ConfigChangeError::Invalid(problems));
        }
        let last_id = next.scopes6.iter().map(|s| s.id.0).max().unwrap_or(0);
        let id =
            ScopeId(last_id.checked_add(1).ok_or_else(|| {
                ConfigChangeError::Invalid(vec!["DHCPv6 作用域 ID 已耗尽".into()])
            })?);
        scope.id = id;
        next.scopes6.push(scope);
        self.persist_config(&next).await?;
        {
            let mut g = self.inner.write().await;
            Self::publish_config(&mut g, next);
        }
        self.emit(Event::ScopesChanged);
        Ok(id)
    }

    pub async fn remove_scope6(&self, id: ScopeId) -> Result<usize, ConfigChangeError> {
        let _edit = self.config_edit_lock.lock().await;
        let mut next = self.inner.read().await.config();
        let before = next.scopes6.len();
        next.scopes6.retain(|s| s.id != id);
        if next.scopes6.len() == before {
            return Err(ConfigChangeError::NotFound(format!(
                "没有 DHCPv6 作用域 {id}"
            )));
        }
        self.persist_config(&next).await?;
        let dropped = {
            use lessor_core::dhcp6::LeaseStore6;
            let mut g = self.inner.write().await;
            Self::publish_config(&mut g, next);
            g.store6.clear_scope(id)
        };
        self.emit(Event::ScopesChanged);
        if dropped > 0 {
            self.emit(Event::LeasesChanged);
        }
        Ok(dropped)
    }
}

/// 直连作用域切换本机地址时，把仍指向旧本机 IP 的引导参数同步更新到新 IP。
fn rewrite_boot_host(boot: &mut lessor_core::BootConfig, old_ip: Ipv4Addr, new_ip: Ipv4Addr) {
    if boot.next_server == Some(old_ip) {
        boot.next_server = Some(new_ip);
    }
    let old_s = old_ip.to_string();
    let new_s = new_ip.to_string();
    if boot.server_name.as_deref() == Some(old_s.as_str()) {
        boot.server_name = Some(new_s.clone());
    }
    for field in [&mut boot.filename, &mut boot.http_url, &mut boot.ipxe_url] {
        if let Some(url) = field.as_mut() {
            let prefix = format!("://{old_s}");
            if let Some(pos) = url.find(&prefix) {
                let after = pos + prefix.len();
                let boundary = url
                    .as_bytes()
                    .get(after)
                    .is_none_or(|b| matches!(b, b':' | b'/' | b'?' | b'#'));
                if boundary {
                    url.replace_range(pos + 3..after, &new_s);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with_scope(id: u32) -> Config {
        Config {
            listeners: Vec::new(),
            scopes: vec![lessor_core::Scope::new(
                id,
                "BMC direct",
                Ipv4Addr::new(192, 168, 1, 0),
                24,
            )],
            discovery: DiscoverySettings::default(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn overlapping_relay_scopes_cannot_both_be_enabled_through_api() {
        let server_ip = Ipv4Addr::LOCALHOST;
        let mut cfg = config_with_scope(1);
        cfg.listeners.push(Listener {
            server_ip,
            iface: None,
        });
        let subnet = Ipv4Addr::new(10, 20, 0, 0);
        let mut relay = lessor_core::Scope::new(2, "rack", subnet, 24);
        relay.via_relay = true;
        relay.pools.push(
            lessor_core::Range::new(Ipv4Addr::new(10, 20, 0, 10), Ipv4Addr::new(10, 20, 0, 20))
                .unwrap(),
        );
        let state = AppState::new(cfg);
        let first = state.add_scope(relay.clone(), server_ip).await.unwrap();
        relay.name = "site".into();
        relay.prefix = 16;
        assert!(state.add_scope(relay.clone(), server_ip).await.is_err());
        relay.enabled = false;
        let staged = state.add_scope(relay, server_ip).await.unwrap();
        let toggle = |enabled| ScopePatch {
            enabled: Some(enabled),
            ..Default::default()
        };
        assert!(state.patch_scope(staged, toggle(true)).await.is_err());
        assert!(
            !state
                .scopes_and_listeners()
                .await
                .0
                .iter()
                .find(|s| s.id == staged)
                .unwrap()
                .enabled
        );
        state.patch_scope(first, toggle(false)).await.unwrap();
        state.patch_scope(staged, toggle(true)).await.unwrap();
    }

    #[tokio::test]
    async fn discovery_cache_survives_restart_and_keeps_scope_identity() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应在 epoch 后")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "lessor-discovery-cache-{}-{nonce}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let first = AppState::new(config_with_scope(7)).with_discovery_path(Some(path.clone()));
        first
            .record_discovery(
                ScopeId(7),
                vec![discovery::Device {
                    ip: Ipv4Addr::new(192, 168, 1, 120),
                    mac: None,
                    via: vec![discovery::Method::Rmcp],
                    is_bmc: true,
                    note: Some("回应 IPMI/RMCP".into()),
                }],
            )
            .await;

        let restarted = AppState::new(config_with_scope(7)).with_discovery_path(Some(path.clone()));
        let (cached, _) = restarted
            .discovered_devices(ScopeId(7))
            .await
            .expect("重启后应恢复同一作用域的缓存");
        assert_eq!(cached.devices.len(), 1);
        assert_eq!(cached.devices[0].device.ip, Ipv4Addr::new(192, 168, 1, 120));
        assert!(cached.devices[0].device.is_bmc);

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn periodic_discovery_rejects_an_unsafe_interval() {
        let state = AppState::new(config_with_scope(1));
        let err = state
            .set_discovery_settings(Some(DiscoveryMode::Periodic), Some(60))
            .await
            .expect_err("一分钟周期会形成不必要的扫描噪音");
        assert!(
            matches!(err, ConfigChangeError::Invalid(problems) if problems[0].contains("5 分钟"))
        );
        assert_eq!(state.discovery_settings().await.mode, DiscoveryMode::Manual);
    }

    #[tokio::test]
    async fn clear_leases_supports_offline_only_and_full_clear() {
        let mut scope = lessor_core::Scope::new(1, "direct", Ipv4Addr::new(10, 2, 10, 0), 24);
        scope.pools.push(
            lessor_core::Range::new(Ipv4Addr::new(10, 2, 10, 3), Ipv4Addr::new(10, 2, 10, 10))
                .unwrap(),
        );
        let state = AppState::new(Config {
            listeners: vec![Listener {
                server_ip: Ipv4Addr::new(10, 2, 10, 1),
                iface: None,
            }],
            scopes: vec![scope],
            discovery: DiscoverySettings::default(),
            ..Default::default()
        });

        let bind_client = |chaddr: [u8; 6], ip: Ipv4Addr| {
            use dhcproto::v4::{DhcpOption, Message, MessageType, Opcode};
            let mut req = Message::default();
            req.set_opcode(Opcode::BootRequest).set_chaddr(&chaddr);
            req.opts_mut()
                .insert(DhcpOption::MessageType(MessageType::Request));
            req.opts_mut().insert(DhcpOption::RequestedIpAddress(ip));
            req.opts_mut()
                .insert(DhcpOption::ServerIdentifier(Ipv4Addr::new(10, 2, 10, 1)));
            req
        };

        let server_ip = Ipv4Addr::new(10, 2, 10, 1);
        state
            .handle_packet(
                &bind_client([0x9c, 0x6b, 0, 0, 0, 1], Ipv4Addr::new(10, 2, 10, 3)),
                server_ip,
            )
            .await;
        state
            .handle_packet(
                &bind_client([0x9c, 0x6b, 0, 0, 0, 2], Ipv4Addr::new(10, 2, 10, 4)),
                server_ip,
            )
            .await;

        // 模拟拔线后再有一台新机器上线
        state.mark_scope_leases_offline(ScopeId(1)).await;
        state
            .handle_packet(
                &bind_client([0x9c, 0x6b, 0, 0, 0, 3], Ipv4Addr::new(10, 2, 10, 5)),
                server_ip,
            )
            .await;

        let views = state.lease_views().await;
        assert_eq!(views.len(), 3);
        let online_ips: Vec<Ipv4Addr> = views
            .iter()
            .filter(|v| v.reachability.as_ref().is_some_and(|r| r.online))
            .map(|v| v.lease.ip)
            .collect();
        assert_eq!(online_ips, vec![Ipv4Addr::new(10, 2, 10, 5)]);

        // 仅清理离线：只删 .3 和 .4，保留当前在线的 .5
        assert_eq!(state.clear_leases(Some(ScopeId(1)), true).await, 2);
        let remaining = state.leases().await;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].ip, Ipv4Addr::new(10, 2, 10, 5));

        // 全部清空
        assert_eq!(state.clear_leases(None, false).await, 1);
        assert!(state.leases().await.is_empty());
    }

    #[tokio::test]
    async fn patch_scope_can_switch_direct_subnet_and_listener_in_place() {
        let old_ip = Ipv4Addr::new(10, 2, 10, 234);
        let new_ip = Ipv4Addr::LOCALHOST;
        let mut scope = lessor_core::Scope::new(1, "以太网", Ipv4Addr::new(10, 2, 10, 0), 24);
        scope.pools.push(
            lessor_core::Range::new(Ipv4Addr::new(10, 2, 10, 2), Ipv4Addr::new(10, 2, 10, 99))
                .unwrap(),
        );
        scope
            .exclusions
            .push(lessor_core::Range::new(old_ip, old_ip).unwrap());
        scope.router = Some(old_ip);
        scope.reservations.push(lessor_core::Reservation {
            client: lessor_core::ClientId::Mac(lessor_core::MacAddr([1, 2, 3, 4, 5, 6])),
            ip: Ipv4Addr::new(10, 2, 10, 50),
            hostname: None,
            boot: None,
        });
        scope.boot = Some(lessor_core::BootConfig {
            next_server: Some(old_ip),
            http_url: Some("http://10.2.10.234:8088/boot/ipxe.efi".into()),
            ..Default::default()
        });

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let state = AppState::new(Config {
            listeners: vec![Listener {
                server_ip: old_ip,
                iface: None,
            }],
            scopes: vec![scope],
            discovery: DiscoverySettings::default(),
            ..Default::default()
        })
        .with_listener_spawner(tx);

        // 先在旧网段发一条租约
        {
            use dhcproto::v4::{DhcpOption, Message, MessageType, Opcode};
            let mut req = Message::default();
            req.set_opcode(Opcode::BootRequest)
                .set_chaddr(&[1, 2, 3, 4, 5, 6]);
            req.opts_mut()
                .insert(DhcpOption::MessageType(MessageType::Request));
            req.opts_mut()
                .insert(DhcpOption::RequestedIpAddress(Ipv4Addr::new(10, 2, 10, 50)));
            req.opts_mut().insert(DhcpOption::ServerIdentifier(old_ip));
            state.handle_packet(&req, old_ip).await;
            assert_eq!(state.leases().await.len(), 1);
        }

        state
            .patch_scope(
                ScopeId(1),
                ScopePatch {
                    server_ip: Some(new_ip),
                    prefix: Some(24),
                    pool: Some((Ipv4Addr::new(127, 0, 0, 10), Ipv4Addr::new(127, 0, 0, 50))),
                    router: Some(Some(new_ip)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let (scopes, listeners) = state.scopes_and_listeners().await;
        assert_eq!(scopes[0].subnet, Ipv4Addr::new(127, 0, 0, 0));
        assert_eq!(scopes[0].prefix, 24);
        assert_eq!(scopes[0].router, Some(new_ip));
        assert!(
            scopes[0].reservations.is_empty(),
            "越界旧静态保留应自动清理"
        );
        assert!(
            scopes[0].exclusions.iter().any(|r| r.contains(new_ip)),
            "新本机地址必须被排除在地址池外"
        );
        let boot = scopes[0].boot.as_ref().unwrap();
        assert_eq!(boot.next_server, Some(new_ip));
        assert_eq!(
            boot.http_url.as_deref(),
            Some("http://127.0.0.1:8088/boot/ipxe.efi")
        );
        assert_eq!(listeners.len(), 1);
        assert_eq!(listeners[0].server_ip, new_ip);
        assert_eq!(rx.try_recv().unwrap().server_ip, new_ip);
        assert!(state.leases().await.is_empty(), "旧网段租约应自动清空");
    }

    #[tokio::test]
    async fn add_reservation_by_mac_allows_ip_held_by_same_mac_opt61_lease() {
        let server_ip = Ipv4Addr::new(10, 2, 10, 1);
        let mut scope = lessor_core::Scope::new(1, "direct", Ipv4Addr::new(10, 2, 10, 0), 24);
        scope.pools.push(
            lessor_core::Range::new(Ipv4Addr::new(10, 2, 10, 10), Ipv4Addr::new(10, 2, 10, 20))
                .unwrap(),
        );
        let state = AppState::new(Config {
            listeners: vec![Listener {
                server_ip,
                iface: None,
            }],
            scopes: vec![scope],
            discovery: DiscoverySettings::default(),
            ..Default::default()
        });

        let mac = [0x9c, 0x6b, 0x00, 0xb5, 0xfe, 0x9b];
        let duid = vec![0xff, 0x01, 0x02, 0x03, 0x04];
        {
            use dhcproto::v4::{DhcpOption, Message, MessageType, Opcode};
            let mut req = Message::default();
            req.set_opcode(Opcode::BootRequest).set_chaddr(&mac);
            req.opts_mut()
                .insert(DhcpOption::MessageType(MessageType::Request));
            req.opts_mut()
                .insert(DhcpOption::ClientIdentifier(duid.clone()));
            req.opts_mut()
                .insert(DhcpOption::RequestedIpAddress(Ipv4Addr::new(10, 2, 10, 10)));
            req.opts_mut()
                .insert(DhcpOption::ServerIdentifier(server_ip));
            let ack = state.handle_packet(&req, server_ip).await;
            assert!(ack.reply().is_some());
        }

        // 同一 MAC 已经以 Opt61 持有 .10，此时按 MAC 补加保留到 .10 应被允许
        state
            .add_reservation(
                ScopeId(1),
                lessor_core::Reservation {
                    client: lessor_core::ClientId::Mac(lessor_core::MacAddr(mac)),
                    ip: Ipv4Addr::new(10, 2, 10, 10),
                    hostname: Some("node-10".into()),
                    boot: None,
                },
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn add_reservation_allows_out_of_pool_host_and_rejects_server_ip() {
        let server_ip = Ipv4Addr::new(10, 2, 10, 1);
        let mut scope = lessor_core::Scope::new(1, "direct", Ipv4Addr::new(10, 2, 10, 0), 24);
        scope.pools.push(
            lessor_core::Range::new(Ipv4Addr::new(10, 2, 10, 10), Ipv4Addr::new(10, 2, 10, 20))
                .unwrap(),
        );
        let state = AppState::new(Config {
            listeners: vec![Listener {
                server_ip,
                iface: None,
            }],
            scopes: vec![scope],
            discovery: DiscoverySettings::default(),
            ..Default::default()
        });

        // 池外合法主机 .50 允许
        state
            .add_reservation(
                ScopeId(1),
                lessor_core::Reservation {
                    client: lessor_core::ClientId::Mac(lessor_core::MacAddr([1; 6])),
                    ip: Ipv4Addr::new(10, 2, 10, 50),
                    hostname: None,
                    boot: None,
                },
            )
            .await
            .unwrap();

        // 服务端监听地址 .1 拒绝
        let err = state
            .add_reservation(
                ScopeId(1),
                lessor_core::Reservation {
                    client: lessor_core::ClientId::Mac(lessor_core::MacAddr([2; 6])),
                    ip: server_ip,
                    hostname: None,
                    boot: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ConfigChangeError::Invalid(_)));
    }

    #[tokio::test]
    async fn dhcp_logs_record_transactions_filter_and_ring_buffer_cap() {
        use dhcproto::v4::{DhcpOption, Message, MessageType, Opcode};

        let server_1 = Ipv4Addr::new(10, 2, 10, 1);
        let mut scope_1 = lessor_core::Scope::new(1, "s1", Ipv4Addr::new(10, 2, 10, 0), 24);
        scope_1.boot_policy = lessor_core::BootPolicy::HttpOnly;
        scope_1.pools.push(
            lessor_core::Range::new(Ipv4Addr::new(10, 2, 10, 10), Ipv4Addr::new(10, 2, 10, 50))
                .unwrap(),
        );
        scope_1.reservations.push(lessor_core::Reservation {
            client: lessor_core::ClientId::Mac(lessor_core::MacAddr([0xac, 0x1f, 0x6b, 0, 0, 1])),
            ip: Ipv4Addr::new(10, 2, 10, 88),
            hostname: Some("b200-01".into()),
            boot: None,
        });

        let server_2 = Ipv4Addr::new(10, 2, 20, 1);
        let mut scope_2 = lessor_core::Scope::new(2, "s2", Ipv4Addr::new(10, 2, 20, 0), 24);
        scope_2.pools.push(
            lessor_core::Range::new(Ipv4Addr::new(10, 2, 20, 10), Ipv4Addr::new(10, 2, 20, 50))
                .unwrap(),
        );

        let state = AppState::new(Config {
            listeners: vec![
                Listener {
                    server_ip: server_1,
                    iface: None,
                },
                Listener {
                    server_ip: server_2,
                    iface: None,
                },
            ],
            scopes: vec![scope_1, scope_2],
            discovery: DiscoverySettings::default(),
            ..Default::default()
        });

        // 1. Scope 1: HTTPClient DISCOVER（命中 MAC 保留） + Option 61 REQUEST/ACK
        let mut discover = Message::default();
        discover
            .set_opcode(Opcode::BootRequest)
            .set_chaddr(&[0xac, 0x1f, 0x6b, 0, 0, 1]);
        discover
            .opts_mut()
            .insert(DhcpOption::MessageType(MessageType::Discover));
        discover.opts_mut().insert(DhcpOption::ClassIdentifier(
            b"HTTPClient:Arch:00016:UNDI:003001".to_vec(),
        ));
        state.handle_packet(&discover, server_1).await;

        let mut request = Message::default();
        request
            .set_opcode(Opcode::BootRequest)
            .set_chaddr(&[0xac, 0x1f, 0x6b, 0, 0, 1]);
        request
            .opts_mut()
            .insert(DhcpOption::MessageType(MessageType::Request));
        request
            .opts_mut()
            .insert(DhcpOption::RequestedIpAddress(Ipv4Addr::new(10, 2, 10, 88)));
        request
            .opts_mut()
            .insert(DhcpOption::ServerIdentifier(server_1));
        request
            .opts_mut()
            .insert(DhcpOption::ClientIdentifier(vec![0xff, 0x00, 0x01, 0x02]));
        request
            .opts_mut()
            .insert(DhcpOption::ClassIdentifier(b"systemd-networkd".to_vec()));
        state.handle_packet(&request, server_1).await;

        // 2. Scope 1: PXEClient 被 HttpOnly 拦截
        let mut pxe_drop = Message::default();
        pxe_drop
            .set_opcode(Opcode::BootRequest)
            .set_chaddr(&[0xac, 0x1f, 0x6b, 0, 0, 2]);
        pxe_drop
            .opts_mut()
            .insert(DhcpOption::MessageType(MessageType::Discover));
        pxe_drop.opts_mut().insert(DhcpOption::ClassIdentifier(
            b"PXEClient:Arch:00007:UNDI:003016".to_vec(),
        ));
        state.handle_packet(&pxe_drop, server_1).await;

        // 3. Scope 2: NAK（请求非法地址）
        let mut nak = Message::default();
        nak.set_opcode(Opcode::BootRequest)
            .set_chaddr(&[0xaa, 0xbb, 0xcc, 0, 0, 9]);
        nak.opts_mut()
            .insert(DhcpOption::MessageType(MessageType::Request));
        nak.opts_mut()
            .insert(DhcpOption::RequestedIpAddress(Ipv4Addr::new(10, 9, 9, 9)));
        nak.opts_mut()
            .insert(DhcpOption::ServerIdentifier(server_2));
        state.handle_packet(&nak, server_2).await;

        let all = state.dhcp_logs(None, None, None).await;
        assert_eq!(all.len(), 4);
        assert_eq!(all[0].message_type, "NAK");
        assert_eq!(all[0].scope_id, Some(ScopeId(2)));
        assert_eq!(all[1].result, "DROP");
        assert_eq!(all[1].message_type, "DISCOVER");
        assert!(all[1].reason.is_some());
        assert_eq!(all[2].message_type, "ACK");
        assert_eq!(all[2].assigned_ip, Some(Ipv4Addr::new(10, 2, 10, 88)));
        assert!(all[2].matched_reservation);
        assert_eq!(all[2].opt61.as_deref(), Some("ff000102"));
        assert_eq!(all[2].vendor_class.as_deref(), Some("systemd-networkd"));
        assert_eq!(all[3].message_type, "OFFER");
        assert_eq!(
            all[3].mac,
            Some(lessor_core::MacAddr([0xac, 0x1f, 0x6b, 0, 0, 1]))
        );

        let by_mac = state.dhcp_logs(Some("ac:1f:6b:00:00:01"), None, None).await;
        assert_eq!(by_mac.len(), 2);
        let by_opt61 = state.dhcp_logs(Some("ff000102"), None, None).await;
        assert_eq!(by_opt61.len(), 1);
        let by_scope = state.dhcp_logs(None, Some(ScopeId(2)), None).await;
        assert_eq!(by_scope.len(), 1);
        let limited = state.dhcp_logs(None, None, Some(2)).await;
        assert_eq!(limited.len(), 2);

        // 4. 环形缓冲上限验证：再灌入 DHCP_LOG_CAPACITY + 5 条报文，总量固定为 DHCP_LOG_CAPACITY
        for i in 0..(DHCP_LOG_CAPACITY + 5) {
            let mut drop_msg = Message::default();
            drop_msg.set_opcode(Opcode::BootRequest).set_chaddr(&[
                0xde,
                0xad,
                0xbe,
                0xef,
                ((i >> 8) & 0xff) as u8,
                (i & 0xff) as u8,
            ]);
            drop_msg
                .opts_mut()
                .insert(DhcpOption::MessageType(MessageType::Discover));
            drop_msg.opts_mut().insert(DhcpOption::ClassIdentifier(
                b"PXEClient:Arch:00007:UNDI:003016".to_vec(),
            ));
            state.handle_packet(&drop_msg, server_1).await;
        }
        let capped = state
            .dhcp_logs(None, None, Some(DHCP_LOG_CAPACITY + 50))
            .await;
        assert_eq!(capped.len(), DHCP_LOG_CAPACITY);
    }

    #[tokio::test]
    async fn reclaim_confirmed_offline_leases_protects_online_recent_reserved_and_relay() {
        let mut direct = lessor_core::Scope::new(1, "direct", Ipv4Addr::new(10, 50, 0, 0), 24);
        direct.pools = vec![
            lessor_core::Range::new(Ipv4Addr::new(10, 50, 0, 10), Ipv4Addr::new(10, 50, 0, 20))
                .unwrap(),
        ];
        direct.reservations.push(lessor_core::Reservation {
            client: lessor_core::ClientId::Mac(lessor_core::MacAddr([0, 0, 0, 0, 0, 13])),
            ip: Ipv4Addr::new(10, 50, 0, 13),
            hostname: None,
            boot: None,
        });
        let mut relay = lessor_core::Scope::new(2, "relay", Ipv4Addr::new(10, 51, 0, 0), 24);
        relay.via_relay = true;
        relay.pools = vec![
            lessor_core::Range::new(Ipv4Addr::new(10, 51, 0, 10), Ipv4Addr::new(10, 51, 0, 20))
                .unwrap(),
        ];

        let state = AppState::new(Config {
            listeners: vec![Listener {
                server_ip: Ipv4Addr::new(10, 50, 0, 1),
                iface: None,
            }],
            scopes: vec![direct, relay],
            discovery: Default::default(),
            ..Default::default()
        });

        let at = now();
        let make_lease =
            |sid: u32, ip: Ipv4Addr, id: u8, st: lessor_core::LeaseState, seen: u64| {
                lessor_core::Lease {
                    ip,
                    client: lessor_core::ClientId::Mac(lessor_core::MacAddr([0, 0, 0, 0, 0, id])),
                    mac: Some(lessor_core::MacAddr([0, 0, 0, 0, 0, id])),
                    scope_id: ScopeId(sid),
                    state: st,
                    expires_at: at + 86400,
                    hostname: None,
                    vendor_class: None,
                    created_at: seen,
                    last_seen: seen,
                }
            };

        {
            let mut g = state.inner.write().await;
            // .10: 已离线且超过 120s 宽限期 → 应被回收
            g.store.insert(make_lease(
                1,
                Ipv4Addr::new(10, 50, 0, 10),
                10,
                lessor_core::LeaseState::Bound,
                at.saturating_sub(300),
            ));
            // .11: 在线 → 绝不回收
            g.store.insert(make_lease(
                1,
                Ipv4Addr::new(10, 50, 0, 11),
                11,
                lessor_core::LeaseState::Bound,
                at.saturating_sub(300),
            ));
            // .12: 刚活跃（30s 前）→ 宽限期内不回收
            g.store.insert(make_lease(
                1,
                Ipv4Addr::new(10, 50, 0, 12),
                12,
                lessor_core::LeaseState::Bound,
                at.saturating_sub(30),
            ));
            // .13: 静态保留 → 不回收
            g.store.insert(make_lease(
                1,
                Ipv4Addr::new(10, 50, 0, 13),
                13,
                lessor_core::LeaseState::Bound,
                at.saturating_sub(300),
            ));
            // .14: Declined 隔离记录 → 不回收
            g.store.insert(make_lease(
                1,
                Ipv4Addr::new(10, 50, 0, 14),
                14,
                lessor_core::LeaseState::Declined,
                at.saturating_sub(300),
            ));
            // Scope 2 (relay) .10: 中继作用域不做离线回收
            g.store.insert(make_lease(
                2,
                Ipv4Addr::new(10, 51, 0, 10),
                20,
                lessor_core::LeaseState::Bound,
                at.saturating_sub(300),
            ));
        }

        {
            let mut probes = state.lease_probes.write().await;
            let offline = LeaseReachability {
                online: false,
                is_bmc: false,
                via: None,
                port: None,
                rtt_ms: None,
                checked_at: at,
            };
            let online = LeaseReachability {
                online: true,
                is_bmc: false,
                via: Some(discovery::ProbeMethod::Icmp),
                port: None,
                rtt_ms: Some(1),
                checked_at: at,
            };
            probes.insert((ScopeId(1), Ipv4Addr::new(10, 50, 0, 10)), offline.clone());
            probes.insert((ScopeId(1), Ipv4Addr::new(10, 50, 0, 11)), online);
            probes.insert((ScopeId(1), Ipv4Addr::new(10, 50, 0, 12)), offline.clone());
            probes.insert((ScopeId(1), Ipv4Addr::new(10, 50, 0, 13)), offline.clone());
            probes.insert((ScopeId(1), Ipv4Addr::new(10, 50, 0, 14)), offline.clone());
            probes.insert((ScopeId(2), Ipv4Addr::new(10, 51, 0, 10)), offline);
        }

        assert_eq!(
            state
                .reclaim_confirmed_offline_leases(ScopeId(1), 120)
                .await,
            1
        );
        assert_eq!(
            state
                .reclaim_confirmed_offline_leases(ScopeId(2), 120)
                .await,
            0
        );

        let remaining: std::collections::HashSet<(ScopeId, Ipv4Addr)> = state
            .leases()
            .await
            .into_iter()
            .map(|l| (l.scope_id, l.ip))
            .collect();
        assert!(!remaining.contains(&(ScopeId(1), Ipv4Addr::new(10, 50, 0, 10))));
        assert!(remaining.contains(&(ScopeId(1), Ipv4Addr::new(10, 50, 0, 11))));
        assert!(remaining.contains(&(ScopeId(1), Ipv4Addr::new(10, 50, 0, 12))));
        assert!(remaining.contains(&(ScopeId(1), Ipv4Addr::new(10, 50, 0, 13))));
        assert!(remaining.contains(&(ScopeId(1), Ipv4Addr::new(10, 50, 0, 14))));
        assert!(remaining.contains(&(ScopeId(2), Ipv4Addr::new(10, 51, 0, 10))));
    }
}
