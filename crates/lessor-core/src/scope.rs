//! 作用域 —— 一个被管理的子网及其下发的配置。

use core::fmt;
use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

use crate::addr::{ClientId, MacAddr, Range};
pub use crate::options::{CustomOption, CustomOptionKind, StaticRoute};
use crate::options::{
    OPT_CLASSLESS_STATIC_ROUTE, OPT_DOMAIN_SEARCH, OPT_NTP_SERVERS, encode_classless_routes,
    encode_domain_search, encode_ntp_servers,
};

/// 作用域的稳定标识。名字可以改，租约引用的是这个。
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub struct ScopeId(pub u32);

impl fmt::Display for ScopeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "scope#{}", self.0)
    }
}

/// 静态保留匹配客户端标识的优先级（参考 ISC Kea `host-reservation-identifiers`）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum ReservationIdentifier {
    #[serde(rename = "client-id")]
    ClientId,
    #[serde(rename = "hw-address")]
    HwAddress,
    /// RFC 3046 option 82 sub-option 1（交换机端口 / 电路标识）
    #[serde(rename = "circuit-id")]
    CircuitId,
    /// RFC 3046 option 82 sub-option 2（中继代理 / 交换机自身标识）
    #[serde(rename = "remote-id")]
    RemoteId,
}

impl ReservationIdentifier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClientId => "client-id",
            Self::HwAddress => "hw-address",
            Self::CircuitId => "circuit-id",
            Self::RemoteId => "remote-id",
        }
    }

    /// 按交换机端口（option 82）匹配。这类保留绑的是端口而不是硬件，
    /// 触发“硬件更换接管”。
    pub fn is_port_bound(self) -> bool {
        matches!(self, Self::CircuitId | Self::RemoteId)
    }
}

/// 默认先按 option 61、再按 MAC、最后按 option 82 的端口标识匹配。
///
/// 加上 circuit-id / remote-id 不影响旧配置：没有端口保留时这两项永远
/// 匹配不到任何东西；而新建的端口保留开箱即用，不必再去改匹配顺序。
pub fn default_reservation_identifiers() -> Vec<ReservationIdentifier> {
    vec![
        ReservationIdentifier::ClientId,
        ReservationIdentifier::HwAddress,
        ReservationIdentifier::CircuitId,
        ReservationIdentifier::RemoteId,
    ]
}

fn is_default_reservation_identifiers(ids: &[ReservationIdentifier]) -> bool {
    ids == default_reservation_identifiers()
}

/// 静态保留条目的单机网络引导覆盖配置。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationBoot {
    /// 显式禁用该保留客户端的网络引导选项下发（不发 Option 60/66/67/siaddr/file）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub server_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub next_server: Option<Ipv4Addr>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub http_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ipxe_url: Option<String>,
}

impl ReservationBoot {
    pub fn is_empty(&self) -> bool {
        !self.disabled
            && self.server_name.is_none()
            && self.filename.is_none()
            && self.next_server.is_none()
            && self.http_url.is_none()
            && self.ipxe_url.is_none()
    }

    pub fn problems(&self) -> Vec<String> {
        validate_boot_urls(self.http_url.as_deref(), self.ipxe_url.as_deref())
    }

    /// 结合作用域引导配置计算最终对该保留客户端生效的引导参数。
    /// 返回 `None` 表示禁用或没有任何可下发项。
    pub fn resolve(&self, scope_boot: Option<&BootConfig>) -> Option<BootConfig> {
        if self.disabled {
            return None;
        }
        let base = scope_boot.cloned().unwrap_or_default();
        let merged = BootConfig {
            server_name: self.server_name.clone().or(base.server_name),
            filename: self.filename.clone().or(base.filename),
            next_server: self.next_server.or(base.next_server),
            http_url: self.http_url.clone().or(base.http_url),
            ipxe_url: self.ipxe_url.clone().or(base.ipxe_url),
        };
        (!merged.is_empty()).then_some(merged)
    }
}

/// 一个请求里可用来匹配静态保留的全部标识。
#[derive(Clone, Copy, Debug)]
pub struct ClientKeys<'a> {
    /// option 61 或回退的 MAC
    pub client: &'a ClientId,
    /// 硬件 MAC（chaddr）
    pub mac: Option<MacAddr>,
    /// option 82 sub-option 1
    pub circuit_id: Option<&'a [u8]>,
    /// option 82 sub-option 2
    pub remote_id: Option<&'a [u8]>,
}

impl<'a> ClientKeys<'a> {
    pub fn new(client: &'a ClientId, mac: Option<MacAddr>) -> Self {
        Self {
            client,
            mac,
            circuit_id: None,
            remote_id: None,
        }
    }

    #[must_use]
    pub fn with_relay(mut self, circuit_id: Option<&'a [u8]>, remote_id: Option<&'a [u8]>) -> Self {
        self.circuit_id = circuit_id.filter(|b| !b.is_empty());
        self.remote_id = remote_id.filter(|b| !b.is_empty());
        self
    }

    /// 有效硬件 MAC：优先 chaddr，全零时回退到以太网类 ClientId。
    pub fn hardware_mac(&self) -> Option<MacAddr> {
        self.mac.filter(|m| !m.is_zero()).or(match self.client {
            ClientId::Mac(m) if !m.is_zero() => Some(*m),
            _ => None,
        })
    }
}

/// 静态保留：把某个客户端固定绑到某个地址。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reservation {
    pub client: ClientId,
    pub ip: Ipv4Addr,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub hostname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub boot: Option<ReservationBoot>,
}

/// 作用域的网络引导策略：控制 PXEClient 与 HTTPClient 的应答与选项下发。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BootPolicy {
    /// 默认：所有客户端正常应答并按客户端类型下发引导参数。
    #[default]
    All,
    /// 仅 HTTP Boot：忽略（不分配、不应答）裸 `PXEClient` 固件请求，
    /// 避免多网口服务器开机遍历 PXE 网口产生 offered 租约拖慢进入 HTTP Boot；
    /// `HTTPClient`、`iPXE` 与普通客户端（OS / initramfs）正常应答。
    HttpOnly,
    /// 静默 PXE 引导：仍为 `PXEClient` 分配 IP，但不下发任何引导选项（60/66/67/siaddr/file），
    /// 仅向 `HTTPClient` / `iPXE` 等下发引导参数。
    SuppressPxeBoot,
}

fn is_default_boot_policy(policy: &BootPolicy) -> bool {
    *policy == BootPolicy::All
}

/// 客户端自报的网络引导方式。
///
/// 三种客户端要的东西完全不同：PXE 固件要 TFTP 上的文件名，
/// HTTP Boot 固件要一个完整 URL，已经跑起来的 iPXE 要一个引导脚本。
/// 发错了轻则不引导，重则无限自举（见 [`BootClient::Ipxe`]）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BootClient {
    /// 没有自报任何引导身份 —— 普通客户端，或不发 option 60 的老固件
    #[default]
    Plain,
    /// PXE 固件。option 60 以 `PXEClient` 开头
    Pxe,
    /// UEFI HTTP Boot 固件。option 60 以 `HTTPClient` 开头
    HttpBoot,
    /// 已经被引导起来的 iPXE。option 77（user class）为 `iPXE`
    ///
    /// **必须先于 option 60 判定**：iPXE 自己也发 `PXEClient:Arch:...`，
    /// 只看 option 60 会把它当成固件，于是又把 `ipxe.efi` 发回去 ——
    /// 它加载完再来问，再被发一次，无限自举。
    Ipxe,
}

/// 网络引导参数（PXE / iPXE / UEFI HTTP Boot）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootConfig {
    /// option 66 —— TFTP 服务器名
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub server_name: Option<String>,
    /// option 67 —— 引导文件名。默认值，给 PXE 固件和没自报身份的客户端。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub filename: Option<String>,
    /// siaddr 字段里的下一跳服务器
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub next_server: Option<Ipv4Addr>,
    /// 给 UEFI HTTP Boot 客户端的引导 URL。必须是完整 URL，
    /// 它不会去 TFTP 取文件。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub http_url: Option<String>,
    /// 给已经跑起来的 iPXE 的引导脚本，通常是 `http://.../boot.ipxe`。
    /// 不配的话 iPXE 会拿到和固件一样的 [`BootConfig::filename`]，
    /// 那通常就是它自己 —— 无限自举。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ipxe_url: Option<String>,
}

impl BootConfig {
    /// 该给这类客户端发什么。`None` 表示没有它能用的东西，
    /// 那就干脆一个引导选项都不发 —— 发一个它用不了的比不发更糟。
    pub fn file_for(&self, client: BootClient) -> Option<&str> {
        match client {
            // 已经是 iPXE 了，要的是脚本。没配就退回默认值：
            // 行为和加这个特性之前一致，但很可能就是自举的那种配法。
            BootClient::Ipxe => self.ipxe_url.as_deref().or(self.filename.as_deref()),

            // HTTP Boot 固件只认 URL。没配专门的 URL 时，只有默认值
            // 本身就是 URL 才能用 —— 把 TFTP 文件名发给它没有意义，
            // 它会拿去当 URL 解析然后失败。
            BootClient::HttpBoot => self
                .http_url
                .as_deref()
                .or_else(|| self.filename.as_deref().filter(|f| looks_like_url(f))),

            BootClient::Pxe | BootClient::Plain => self.filename.as_deref(),
        }
    }

    /// 有没有配任何引导参数。
    pub fn is_empty(&self) -> bool {
        self.server_name.is_none()
            && self.filename.is_none()
            && self.next_server.is_none()
            && self.http_url.is_none()
            && self.ipxe_url.is_none()
    }

    /// 引导参数里的硬错误。
    ///
    /// URL 类字段必须是完整 URL：UEFI HTTP Boot 和 iPXE 拿到一个裸文件名
    /// 会当 URL 解析然后什么也不做 —— 现象是"地址拿到了，机器不动"，
    /// 现场极难联想到是配置写错了。所以启动时就拦下来。
    pub fn problems(&self) -> Vec<String> {
        validate_boot_urls(self.http_url.as_deref(), self.ipxe_url.as_deref())
    }

    /// 不阻止启动、但值得说出来的配置风险。
    ///
    /// 典型的是无限自举：固件拉起 iPXE，iPXE 再问一次 DHCP，如果没配
    /// 专门的脚本 URL 就会拿到和固件一样的引导文件 —— 也就是它自己。
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.ipxe_url.is_none()
            && let Some(f) = self.filename.as_deref()
        {
            let low = f.to_ascii_lowercase();
            if low.contains("ipxe") || low.ends_with(".kpxe") {
                out.push(format!(
                    "引导文件 {f} 看起来就是 iPXE 自己，却没有配 ipxeUrl —— \
                     iPXE 起来后会再拿到它，无限自举。给它一个脚本 URL。"
                ));
            }
        }
        out
    }
}

fn validate_boot_urls(http_url: Option<&str>, ipxe_url: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    for (field, value) in [("httpUrl", http_url), ("ipxeUrl", ipxe_url)] {
        if let Some(v) = value
            && !looks_like_url(v)
        {
            out.push(format!(
                "{field} 必须是 http:// 或 https:// 开头的完整 URL，收到 {v}"
            ));
        }
    }
    out
}

fn looks_like_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

/// 配置校验发现的问题。
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ScopeError {
    #[error("前缀长度 {0} 不合法（应为 1-32）")]
    BadPrefix(u8),
    #[error("{subnet} 不是 /{prefix} 的网络地址，主机位不为零")]
    NotANetworkAddress { subnet: Ipv4Addr, prefix: u8 },
    #[error("地址区间 {0} 起始大于结束")]
    InvertedRange(Range),
    #[error("地址池 {range} 超出子网 {subnet}/{prefix}")]
    PoolOutsideSubnet {
        range: Range,
        subnet: Ipv4Addr,
        prefix: u8,
    },
    #[error("地址池 {a} 与 {b} 相交")]
    PoolsOverlap { a: Range, b: Range },
    #[error("保留地址 {ip} 超出子网 {subnet}/{prefix}")]
    ReservationOutsideSubnet {
        ip: Ipv4Addr,
        subnet: Ipv4Addr,
        prefix: u8,
    },
    #[error("保留地址 {ip} 不能是子网 {subnet}/{prefix} 的网络或广播地址")]
    ReservationInvalidHost {
        ip: Ipv4Addr,
        subnet: Ipv4Addr,
        prefix: u8,
    },
    #[error("保留地址 {ip} 被 {count} 个客户端同时占用")]
    DuplicateReservation { ip: Ipv4Addr, count: usize },
    #[error("客户端 {client} 重复配置了 {count} 条静态保留")]
    DuplicateReservationClient { client: ClientId, count: usize },
    #[error("网关 {gw} 不在子网 {subnet}/{prefix} 内")]
    GatewayOutsideSubnet {
        gw: Ipv4Addr,
        subnet: Ipv4Addr,
        prefix: u8,
    },
    #[error("租期必须大于 0")]
    ZeroLease,
    #[error("OFFER 占位时长必须大于 0")]
    ZeroOffer,
    #[error("OFFER 占位时长 {offer}s 不应超过租期 {lease}s")]
    OfferLongerThanLease { offer: u32, lease: u32 },
    #[error("作用域没有任何可分配地址")]
    NoUsableAddresses,
    #[error(
        "静态保留匹配标识不能为空（至少包含 client-id、hw-address、circuit-id 或 remote-id 之一）"
    )]
    EmptyReservationIdentifiers,
    #[error(
        "保留 {client} 需要按 {identifier} 匹配，但 reservationIdentifiers 未启用 {identifier}，该保留永远不会生效"
    )]
    ReservationIdentifierDisabled {
        client: ClientId,
        identifier: &'static str,
    },
    #[error("NTP 服务器（option 42）配置不合法：{0}")]
    InvalidNtpServers(String),
    #[error("搜索域（option 119）配置不合法：{0}")]
    InvalidDomainSearch(String),
    #[error("静态路由（option 121）配置不合法：{0}")]
    InvalidStaticRoutes(String),
    #[error("自定义选项 {code} 是 DHCP 协议保留或由服务端管理的选项，不允许自定义")]
    ReservedCustomOption { code: u8 },
    #[error("自定义选项 {code} 重复配置了 {count} 次")]
    DuplicateCustomOption { code: u8, count: usize },
    #[error("自定义选项 {code} 不合法：{reason}")]
    InvalidCustomOption { code: u8, reason: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Scope {
    pub id: ScopeId,
    pub name: String,
    /// 关掉之后该作用域不再应答任何请求，但配置和租约都保留。
    pub enabled: bool,
    /// 网络地址，如 192.168.88.0
    pub subnet: Ipv4Addr,
    /// 前缀长度，如 24
    pub prefix: u8,
    /// 可分配区间，按顺序使用
    pub pools: Vec<Range>,
    /// 从池中剔除的区间（比如中间几个地址留给交换机）
    pub exclusions: Vec<Range>,
    pub reservations: Vec<Reservation>,
    /// 静态保留匹配客户端时的标识与优先级（默认先匹配 `client-id`，未命中时回退 `hw-address`）。
    #[serde(
        default = "default_reservation_identifiers",
        skip_serializing_if = "is_default_reservation_identifiers"
    )]
    pub reservation_identifiers: Vec<ReservationIdentifier>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub router: Option<Ipv4Addr>,
    #[serde(default)]
    pub dns: Vec<Ipv4Addr>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub domain: Option<String>,
    /// option 42（RFC 2132 §8.3）—— NTP 服务器
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ntp_servers: Vec<Ipv4Addr>,
    /// option 119（RFC 3397）—— DNS 搜索域
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domain_search: Vec<String>,
    /// option 121（RFC 3442）—— 无类静态路由。
    ///
    /// RFC 3442 规定客户端收到 option 121 时**必须忽略** option 3（router）。
    /// 所以配了网关又没在这里写 `0.0.0.0/0` 时，下发时会自动补一条
    /// 经网关的默认路由（见 [`Scope::effective_static_routes`]），否则客户端
    /// 会丢掉默认网关。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub static_routes: Vec<StaticRoute>,
    /// 自定义选项，按 `kind` 校验并编码；与专门字段同编号时以这里为准。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_options: Vec<CustomOption>,
    /// 这个网段的请求是经中继代理转过来的，本机在它上面没有地址。
    ///
    /// 跨网段服务靠中继（路由器上的 `ip helper-address`）：客户端网段的
    /// 网关把广播收下、`giaddr` 填成自己在那个网段上的地址、单播给我们。
    /// 这种作用域**没有也不该有本地监听器** —— 标出来是为了让配置校验
    /// 知道"缺监听器"是有意的，而不是配漏了。
    ///
    /// 下发给客户端的 option 54（server identifier）用的是收包那个监听器
    /// 的地址；客户端续租时直接单播过来，靠路由到达，不再经过中继。
    #[serde(default)]
    pub via_relay: bool,
    /// 正式租期
    pub lease_secs: u32,
    /// OFFER 的占位时长 —— 客户端没跟上 REQUEST 时地址要能尽快回收
    pub offer_secs: u32,
    /// 收到 DECLINE 后隔离该地址的时长
    pub decline_quarantine_secs: u32,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub boot: Option<BootConfig>,
    /// 引导客户端策略（如 HTTP-only 模式下忽略 PXEClient，或仅抑制 PXE 引导选项）。
    #[serde(default, skip_serializing_if = "is_default_boot_policy")]
    pub boot_policy: BootPolicy,
    /// 额外的原始选项 `(code, value)`，用于本结构没有专门字段的场景
    #[serde(default)]
    pub extra_options: Vec<(u8, Vec<u8>)>,
}

impl Scope {
    /// 一个够用的默认作用域，调用方按需覆盖字段。
    pub fn new(id: u32, name: impl Into<String>, subnet: Ipv4Addr, prefix: u8) -> Self {
        Self {
            id: ScopeId(id),
            name: name.into(),
            enabled: true,
            subnet,
            prefix,
            pools: Vec::new(),
            exclusions: Vec::new(),
            reservations: Vec::new(),
            reservation_identifiers: default_reservation_identifiers(),
            router: None,
            dns: Vec::new(),
            domain: None,
            ntp_servers: Vec::new(),
            domain_search: Vec::new(),
            static_routes: Vec::new(),
            custom_options: Vec::new(),
            via_relay: false,
            lease_secs: 86400,
            offer_secs: 30,
            decline_quarantine_secs: 3600,
            boot: None,
            boot_policy: BootPolicy::All,
            extra_options: Vec::new(),
        }
    }

    /// 这个作用域有没有配 PXE 厂商选项（option 43）。
    ///
    /// 决定应答里要不要声明 option 60 = "PXEClient"。只声明不给 43 的话，
    /// 固件会去找根本不存在的引导服务器列表，然后什么都不做 ——
    /// 详见 `server.rs` 里填充 option 60 那段的实测对照表。
    pub fn has_pxe_vendor_options(&self) -> bool {
        const VENDOR_SPECIFIC: u8 = 43;
        self.extra_options
            .iter()
            .any(|(code, value)| *code == VENDOR_SPECIFIC && !value.is_empty())
            || self
                .custom_options
                .iter()
                .any(|c| c.code == VENDOR_SPECIFIC && c.encode().is_ok_and(|v| !v.is_empty()))
    }

    /// 引导参数的问题单独收集：`ScopeError` 是地址/租期那一类枚举，
    /// 把 URL 格式错误塞进去不合适。配置加载和运行时改配置都走这里，
    /// 免得两条路径的校验再分叉。
    pub fn boot_problems(&self) -> Vec<String> {
        let mut out = self
            .boot
            .as_ref()
            .map_or_else(Vec::new, BootConfig::problems);
        for r in &self.reservations {
            if let Some(rb) = &r.boot {
                for p in rb.problems() {
                    out.push(format!("保留 {}：{p}", r.client));
                }
            }
        }
        out
    }

    /// 启动/改配置时值得告警但不拦下来的引导配置风险。
    pub fn boot_warnings(&self) -> Vec<String> {
        let mut out = self
            .boot
            .as_ref()
            .map_or_else(Vec::new, BootConfig::warnings);
        if self.boot.is_some() && self.lease_secs < 1800 {
            out.push(format!(
                "作用域 {} 当前租期仅 {}s：并发拉取 18+ GiB 大镜像时 initramfs 阶段无续租进程，建议设为 3600s 以上",
                self.name, self.lease_secs
            ));
        }
        out
    }

    pub fn netmask(&self) -> Ipv4Addr {
        let bits = if self.prefix >= 32 {
            u32::MAX
        } else {
            u32::MAX
                .checked_shl(32 - u32::from(self.prefix))
                .unwrap_or(0)
        };
        Ipv4Addr::from(bits)
    }

    pub fn broadcast(&self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.subnet) | !u32::from(self.netmask()))
    }

    /// 该地址是否属于本作用域的子网。
    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        let mask = u32::from(self.netmask());
        u32::from(ip) & mask == u32::from(self.subnet) & mask
    }

    /// 该地址是否是本作用域内合法的单播主机地址（在子网内，且非网络/广播地址）。
    pub fn is_valid_host(&self, ip: Ipv4Addr) -> bool {
        self.contains(ip) && (self.prefix >= 31 || (ip != self.subnet && ip != self.broadcast()))
    }

    /// 该地址是否已登记为静态保留地址。
    pub fn is_reserved_ip(&self, ip: Ipv4Addr) -> bool {
        self.reservations.iter().any(|r| r.ip == ip)
    }

    /// 该地址是否可被动态分配（在某个池内、不在排除区间内、且是合法主机地址）。
    pub fn is_poolable(&self, ip: Ipv4Addr) -> bool {
        self.pools.iter().any(|p| p.contains(ip))
            && !self.exclusions.iter().any(|e| e.contains(ip))
            && self.is_valid_host(ip)
    }

    pub fn reservation_for(&self, client: &ClientId, mac: Option<MacAddr>) -> Option<&Reservation> {
        self.reservation_match(&ClientKeys::new(client, mac))
            .map(|(r, _)| r)
    }

    /// 同 [`Scope::reservation_match`]，只要保留本身。
    pub fn reservation_for_keys(&self, keys: &ClientKeys<'_>) -> Option<&Reservation> {
        self.reservation_match(keys).map(|(r, _)| r)
    }

    /// 按 `reservation_identifiers` 的顺序，依次用 option 61、硬件 MAC、
    /// option 82 circuit-id、remote-id 匹配静态保留，返回命中的保留及其匹配方式。
    pub fn reservation_match(
        &self,
        keys: &ClientKeys<'_>,
    ) -> Option<(&Reservation, ReservationIdentifier)> {
        let hw = keys.hardware_mac();
        for kind in &self.reservation_identifiers {
            let found = match kind {
                ReservationIdentifier::ClientId => {
                    self.reservations.iter().find(|r| &r.client == keys.client)
                }
                ReservationIdentifier::HwAddress => hw.and_then(|m| {
                    self.reservations
                        .iter()
                        .find(|r| r.client == ClientId::Mac(m))
                }),
                ReservationIdentifier::CircuitId => keys.circuit_id.and_then(|want| {
                    self.reservations.iter().find(
                        |r| matches!(&r.client, ClientId::CircuitId(b) if b.as_slice() == want),
                    )
                }),
                ReservationIdentifier::RemoteId => keys.remote_id.and_then(|want| {
                    self.reservations.iter().find(
                        |r| matches!(&r.client, ClientId::RemoteId(b) if b.as_slice() == want),
                    )
                }),
            };
            if let Some(r) = found {
                return Some((r, *kind));
            }
        }
        None
    }

    /// 实际下发的 option 121 路由：配置的路由，加上（必要时）经 `router` 的默认路由。
    ///
    /// RFC 3442：客户端同时收到 option 121 与 option 3 时必须忽略 option 3。
    /// 不补这一条，配了几条内网路由的作用域会让所有客户端惄悄失去默认网关。
    pub fn effective_static_routes(&self) -> Vec<StaticRoute> {
        if self.static_routes.is_empty() {
            return Vec::new();
        }
        let mut routes = self.static_routes.clone();
        if let Some(gw) = self.router
            && !routes.iter().any(|r| r.prefix == 0)
        {
            routes.push(StaticRoute::default_via(gw));
        }
        routes
    }

    /// 本作用域要在 OFFER / ACK 里下发的进阶选项 `(编号, 线上字节)`：
    /// option 42、119、121 与自定义选项（后者排在最后，同编号时覆盖前者）。
    ///
    /// 编码失败的项（只可能来自绕过校验的配置）直接跳过 —— 宁可少发一个选项，
    /// 也不能发出半截字节。
    pub fn advanced_options(&self) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        if !self.ntp_servers.is_empty()
            && let Ok(v) = encode_ntp_servers(&self.ntp_servers)
        {
            out.push((OPT_NTP_SERVERS, v));
        }
        if !self.domain_search.is_empty()
            && let Ok(v) = encode_domain_search(&self.domain_search)
        {
            out.push((OPT_DOMAIN_SEARCH, v));
        }
        let routes = self.effective_static_routes();
        if !routes.is_empty()
            && let Ok(v) = encode_classless_routes(&routes)
        {
            out.push((OPT_CLASSLESS_STATIC_ROUTE, v));
        }
        for c in &self.custom_options {
            if CustomOption::is_reserved_code(c.code) {
                continue;
            }
            if let Ok(v) = c.encode() {
                out.push((c.code, v));
            }
        }
        out
    }

    /// 进阶选项（NTP / 搜索域 / 静态路由 / 自定义选项）的硬错误。
    pub fn option_problems(&self) -> Vec<ScopeError> {
        let mut errs = Vec::new();
        if !self.ntp_servers.is_empty()
            && let Err(e) = encode_ntp_servers(&self.ntp_servers)
        {
            errs.push(ScopeError::InvalidNtpServers(e));
        }
        if !self.domain_search.is_empty()
            && let Err(e) = encode_domain_search(&self.domain_search)
        {
            errs.push(ScopeError::InvalidDomainSearch(e));
        }
        if !self.static_routes.is_empty() {
            // 先报配置里写错的那条；都对再检查补上默认路由后的长度
            if let Err(e) = encode_classless_routes(&self.static_routes)
                .and_then(|_| encode_classless_routes(&self.effective_static_routes()))
            {
                errs.push(ScopeError::InvalidStaticRoutes(e));
            }
        }
        let mut counts: std::collections::BTreeMap<u8, usize> = std::collections::BTreeMap::new();
        for c in &self.custom_options {
            *counts.entry(c.code).or_default() += 1;
            if CustomOption::is_reserved_code(c.code) {
                errs.push(ScopeError::ReservedCustomOption { code: c.code });
            } else if let Err(reason) = c.encode() {
                errs.push(ScopeError::InvalidCustomOption {
                    code: c.code,
                    reason,
                });
            }
        }
        for (code, count) in counts {
            if count > 1 {
                errs.push(ScopeError::DuplicateCustomOption { code, count });
            }
        }
        errs
    }

    /// 该地址是否被某个静态保留占着（用于避免动态分配踩到保留地址）。
    pub fn is_reserved_for_other(
        &self,
        ip: Ipv4Addr,
        client: &ClientId,
        mac: Option<MacAddr>,
    ) -> bool {
        let mine = self.reservation_for(client, mac);
        self.reservations
            .iter()
            .any(|r| r.ip == ip && mine.is_none_or(|m| m.client != r.client))
    }

    /// 按顺序遍历所有可分配地址。
    pub fn poolable_addrs(&self) -> impl Iterator<Item = Ipv4Addr> + '_ {
        self.pools.iter().flat_map(Range::iter).filter(|ip| {
            !self.exclusions.iter().any(|e| e.contains(*ip)) && self.is_valid_host(*ip)
        })
    }

    /// 可动态分配的地址总数（已扣除排除区间、网络与广播地址），按区间运算 O((P+E) log(P+E))。
    pub fn capacity(&self) -> u64 {
        if self.prefix > 32 || self.pools.is_empty() {
            return 0;
        }
        let net = u64::from(u32::from(self.subnet));
        let bcast = u64::from(u32::from(self.broadcast()));
        let (host_lo, host_hi) = if self.prefix >= 31 {
            (net, bcast)
        } else {
            (net + 1, bcast.saturating_sub(1))
        };
        if host_lo > host_hi {
            return 0;
        }

        let merge = |mut spans: Vec<(u64, u64)>| -> Vec<(u64, u64)> {
            spans.sort_unstable();
            let mut merged: Vec<(u64, u64)> = Vec::with_capacity(spans.len());
            for (s, e) in spans {
                if let Some((_, last_e)) = merged.last_mut()
                    && s <= *last_e + 1
                {
                    *last_e = (*last_e).max(e);
                } else {
                    merged.push((s, e));
                }
            }
            merged
        };

        let pools = merge(
            self.pools
                .iter()
                .filter_map(|p| {
                    let s = u64::from(u32::from(p.start)).max(host_lo);
                    let e = u64::from(u32::from(p.end)).min(host_hi);
                    (s <= e).then_some((s, e))
                })
                .collect(),
        );
        if pools.is_empty() {
            return 0;
        }
        let excl = merge(
            self.exclusions
                .iter()
                .filter_map(|x| {
                    let s = u64::from(u32::from(x.start)).max(host_lo);
                    let e = u64::from(u32::from(x.end)).min(host_hi);
                    (s <= e).then_some((s, e))
                })
                .collect(),
        );

        let mut total = 0u64;
        let mut ei = 0usize;
        for (ps, pe) in pools {
            let mut cur = ps;
            while ei < excl.len() && excl[ei].1 < cur {
                ei += 1;
            }
            let mut j = ei;
            while j < excl.len() && excl[j].0 <= pe {
                let (xs, xe) = excl[j];
                if xs > cur {
                    total += xs - cur;
                }
                cur = xe + 1;
                if cur > pe {
                    break;
                }
                j += 1;
            }
            if cur <= pe {
                total += pe - cur + 1;
            }
        }
        total
    }

    /// 检查配置是否自洽。返回所有发现的问题，而不是遇到第一个就停 ——
    /// 界面上一次把问题列全，比让人改一个再报一个体验好。
    pub fn validate(&self) -> Vec<ScopeError> {
        let mut errs = Vec::new();

        if self.prefix == 0 || self.prefix > 32 {
            errs.push(ScopeError::BadPrefix(self.prefix));
            // 后面的检查都依赖掩码，前缀不合法就没法继续
            return errs;
        }

        if u32::from(self.subnet) & !u32::from(self.netmask()) != 0 {
            errs.push(ScopeError::NotANetworkAddress {
                subnet: self.subnet,
                prefix: self.prefix,
            });
        }

        for p in &self.pools {
            if p.is_empty() {
                errs.push(ScopeError::InvertedRange(*p));
                continue;
            }
            if !self.contains(p.start) || !self.contains(p.end) {
                errs.push(ScopeError::PoolOutsideSubnet {
                    range: *p,
                    subnet: self.subnet,
                    prefix: self.prefix,
                });
            }
        }
        for e in &self.exclusions {
            if e.is_empty() {
                errs.push(ScopeError::InvertedRange(*e));
            }
        }

        for (i, a) in self.pools.iter().enumerate() {
            if a.is_empty() {
                continue;
            }
            for b in &self.pools[i + 1..] {
                if !b.is_empty() && a.overlaps(b) {
                    errs.push(ScopeError::PoolsOverlap { a: *a, b: *b });
                }
            }
        }

        for r in &self.reservations {
            if !self.contains(r.ip) {
                errs.push(ScopeError::ReservationOutsideSubnet {
                    ip: r.ip,
                    subnet: self.subnet,
                    prefix: self.prefix,
                });
            } else if !self.is_valid_host(r.ip) {
                errs.push(ScopeError::ReservationInvalidHost {
                    ip: r.ip,
                    subnet: self.subnet,
                    prefix: self.prefix,
                });
            }
        }

        // 同一个地址或同一个客户端被重复保留 —— 一定是配置错误
        let mut seen_ips: std::collections::HashMap<Ipv4Addr, usize> =
            std::collections::HashMap::with_capacity(self.reservations.len());
        let mut ip_order: Vec<Ipv4Addr> = Vec::new();
        let mut seen_clients: std::collections::HashMap<&ClientId, usize> =
            std::collections::HashMap::with_capacity(self.reservations.len());
        let mut client_order: Vec<&ClientId> = Vec::new();
        for r in &self.reservations {
            let ip_count = seen_ips.entry(r.ip).or_insert_with(|| {
                ip_order.push(r.ip);
                0
            });
            *ip_count += 1;
            let client_count = seen_clients.entry(&r.client).or_insert_with(|| {
                client_order.push(&r.client);
                0
            });
            *client_count += 1;
        }
        for ip in ip_order {
            let count = seen_ips[&ip];
            if count > 1 {
                errs.push(ScopeError::DuplicateReservation { ip, count });
            }
        }
        for client in client_order {
            let count = seen_clients[client];
            if count > 1 {
                errs.push(ScopeError::DuplicateReservationClient {
                    client: client.clone(),
                    count,
                });
            }
        }

        if let Some(gw) = self.router
            && !self.contains(gw)
        {
            errs.push(ScopeError::GatewayOutsideSubnet {
                gw,
                subnet: self.subnet,
                prefix: self.prefix,
            });
        }

        if self.lease_secs == 0 {
            errs.push(ScopeError::ZeroLease);
        } else if self.offer_secs == 0 {
            errs.push(ScopeError::ZeroOffer);
        } else if self.offer_secs > self.lease_secs {
            errs.push(ScopeError::OfferLongerThanLease {
                offer: self.offer_secs,
                lease: self.lease_secs,
            });
        }

        // 保留地址不占池子，所以只有池为空且没有保留时才算完全不可用
        if self.capacity() == 0 && self.reservations.is_empty() {
            errs.push(ScopeError::NoUsableAddresses);
        }

        if self.reservation_identifiers.is_empty() {
            errs.push(ScopeError::EmptyReservationIdentifiers);
        }

        // 端口保留只能靠对应的标识匹配。只对 option 82 保留做这项检查 ——
        // 旧配置里 MAC / option 61 保留配合裁剪过的标识列表是有意为之的用法。
        for r in &self.reservations {
            let needed = match r.client {
                ClientId::CircuitId(_) => ReservationIdentifier::CircuitId,
                ClientId::RemoteId(_) => ReservationIdentifier::RemoteId,
                _ => continue,
            };
            if !self.reservation_identifiers.contains(&needed) {
                errs.push(ScopeError::ReservationIdentifierDisabled {
                    client: r.client.clone(),
                    identifier: needed.as_str(),
                });
            }
        }

        errs.extend(self.option_problems());

        errs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addr::MacAddr;

    fn ip(a: u8, b: u8, c: u8, d: u8) -> Ipv4Addr {
        Ipv4Addr::new(a, b, c, d)
    }

    fn scope24() -> Scope {
        let mut s = Scope::new(1, "lab", ip(192, 168, 88, 0), 24);
        s.pools = vec![Range::new(ip(192, 168, 88, 10), ip(192, 168, 88, 20)).unwrap()];
        s
    }

    #[test]
    fn netmask_and_broadcast() {
        let s = scope24();
        assert_eq!(s.netmask(), ip(255, 255, 255, 0));
        assert_eq!(s.broadcast(), ip(192, 168, 88, 255));

        let mut s30 = Scope::new(2, "p2p", ip(10, 0, 0, 0), 30);
        s30.prefix = 30;
        assert_eq!(s30.netmask(), ip(255, 255, 255, 252));
        assert_eq!(s30.broadcast(), ip(10, 0, 0, 3));

        let s32 = Scope::new(3, "host", ip(10, 0, 0, 1), 32);
        assert_eq!(s32.netmask(), ip(255, 255, 255, 255));
    }

    #[test]
    fn contains_only_own_subnet() {
        let s = scope24();
        assert!(s.contains(ip(192, 168, 88, 1)));
        assert!(!s.contains(ip(192, 168, 89, 1)));
    }

    #[test]
    fn exclusions_are_removed_from_pool() {
        let mut s = scope24();
        s.exclusions = vec![Range::new(ip(192, 168, 88, 15), ip(192, 168, 88, 16)).unwrap()];
        let addrs: Vec<_> = s.poolable_addrs().collect();
        assert_eq!(addrs.len(), 9, "11 个减去排除的 2 个");
        assert_eq!(s.capacity(), 9);
        assert!(!addrs.contains(&ip(192, 168, 88, 15)));
        assert!(addrs.contains(&ip(192, 168, 88, 14)));
    }

    #[test]
    fn network_and_broadcast_never_offered() {
        let mut s = Scope::new(4, "full", ip(10, 0, 0, 0), 24);
        s.pools = vec![Range::new(ip(10, 0, 0, 0), ip(10, 0, 0, 255)).unwrap()];
        assert_eq!(s.capacity(), 254);
        let addrs: Vec<_> = s.poolable_addrs().collect();
        assert!(!addrs.contains(&ip(10, 0, 0, 0)));
        assert!(!addrs.contains(&ip(10, 0, 0, 255)));
    }

    // ---------- 校验 ----------

    #[test]
    fn a_sane_scope_has_no_errors() {
        let mut s = scope24();
        s.router = Some(ip(192, 168, 88, 1));
        assert_eq!(s.validate(), vec![]);
    }

    #[test]
    fn catches_pool_outside_subnet() {
        let mut s = scope24();
        s.pools = vec![Range::new(ip(10, 0, 0, 1), ip(10, 0, 0, 5)).unwrap()];
        assert!(matches!(
            s.validate().as_slice(),
            [ScopeError::PoolOutsideSubnet { .. }, ..]
        ));
    }

    #[test]
    fn catches_overlapping_pools() {
        let mut s = scope24();
        s.pools = vec![
            Range::new(ip(192, 168, 88, 10), ip(192, 168, 88, 20)).unwrap(),
            Range::new(ip(192, 168, 88, 18), ip(192, 168, 88, 30)).unwrap(),
        ];
        assert!(
            s.validate()
                .iter()
                .any(|e| matches!(e, ScopeError::PoolsOverlap { .. }))
        );
    }

    #[test]
    fn catches_duplicate_reservation() {
        let mut s = scope24();
        s.reservations = vec![
            Reservation {
                client: ClientId::Mac(MacAddr([1; 6])),
                ip: ip(192, 168, 88, 50),
                hostname: None,
                boot: None,
            },
            Reservation {
                client: ClientId::Mac(MacAddr([2; 6])),
                ip: ip(192, 168, 88, 50),
                hostname: None,
                boot: None,
            },
        ];
        assert!(
            s.validate()
                .iter()
                .any(|e| matches!(e, ScopeError::DuplicateReservation { count: 2, .. }))
        );
    }

    #[test]
    fn catches_gateway_outside_subnet() {
        let mut s = scope24();
        s.router = Some(ip(10, 0, 0, 1));
        assert!(
            s.validate()
                .iter()
                .any(|e| matches!(e, ScopeError::GatewayOutsideSubnet { .. }))
        );
    }

    #[test]
    fn catches_non_network_address() {
        let mut s = scope24();
        s.subnet = ip(192, 168, 88, 7); // 主机位不为零
        assert!(
            s.validate()
                .iter()
                .any(|e| matches!(e, ScopeError::NotANetworkAddress { .. }))
        );
    }

    #[test]
    fn catches_offer_longer_than_lease() {
        let mut s = scope24();
        s.lease_secs = 60;
        s.offer_secs = 120;
        assert!(
            s.validate()
                .iter()
                .any(|e| matches!(e, ScopeError::OfferLongerThanLease { .. }))
        );
    }

    #[test]
    fn catches_empty_scope() {
        let mut s = scope24();
        s.pools.clear();
        assert!(
            s.validate()
                .iter()
                .any(|e| matches!(e, ScopeError::NoUsableAddresses))
        );
    }

    #[test]
    fn reservation_only_scope_is_valid() {
        let mut s = scope24();
        s.pools.clear();
        s.reservations = vec![Reservation {
            client: ClientId::Mac(MacAddr([1; 6])),
            ip: ip(192, 168, 88, 50),
            hostname: None,
            boot: None,
        }];
        assert_eq!(s.validate(), vec![], "只做静态保留、不设池是合法配置");
    }

    #[test]
    fn validate_reports_every_problem_at_once() {
        let mut s = scope24();
        s.pools = vec![Range::new(ip(10, 0, 0, 1), ip(10, 0, 0, 5)).unwrap()];
        s.router = Some(ip(172, 16, 0, 1));
        s.lease_secs = 0;
        assert!(s.validate().len() >= 3, "应一次列全，而不是报一个停一个");
    }

    #[test]
    fn reservation_matches_client_id_then_falls_back_to_hw_address() {
        let mac = MacAddr([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01]);
        let opt61 = ClientId::Opt61(vec![0xff, 1, 2, 3, 4]);
        let mut s = scope24();
        s.reservations.push(Reservation {
            client: ClientId::Mac(mac),
            ip: ip(192, 168, 88, 50),
            hostname: Some("hgx-01".into()),
            boot: None,
        });

        // 1. 默认配置 ["client-id", "hw-address"]：opt61 未命中时回退按 MAC 匹配
        assert_eq!(
            s.reservation_for(&opt61, Some(mac)).map(|r| r.ip),
            Some(ip(192, 168, 88, 50))
        );
        assert!(!s.is_reserved_for_other(ip(192, 168, 88, 50), &opt61, Some(mac)));

        // 2. 同时存在 opt61 与 mac 两条保留时，按配置优先级先命中 client-id
        s.reservations.push(Reservation {
            client: opt61.clone(),
            ip: ip(192, 168, 88, 60),
            hostname: None,
            boot: None,
        });
        assert_eq!(
            s.reservation_for(&opt61, Some(mac)).map(|r| r.ip),
            Some(ip(192, 168, 88, 60))
        );

        // 3. 调整为 ["hw-address", "client-id"] 则先命中 mac
        s.reservation_identifiers = vec![
            ReservationIdentifier::HwAddress,
            ReservationIdentifier::ClientId,
        ];
        assert_eq!(
            s.reservation_for(&opt61, Some(mac)).map(|r| r.ip),
            Some(ip(192, 168, 88, 50))
        );

        // 4. 仅 ["client-id"] 时禁用 MAC 回退
        s.reservations.pop();
        s.reservation_identifiers = vec![ReservationIdentifier::ClientId];
        assert_eq!(s.reservation_for(&opt61, Some(mac)), None);
        assert!(s.is_reserved_for_other(ip(192, 168, 88, 50), &opt61, Some(mac)));

        // 5. 空列表被校验拦截
        s.reservation_identifiers.clear();
        assert!(
            s.validate()
                .iter()
                .any(|e| matches!(e, ScopeError::EmptyReservationIdentifiers))
        );
    }

    #[test]
    fn reservation_allows_valid_subnet_ips_outside_pool_and_rejects_network_broadcast() {
        let mut s = scope24(); // pool: .10-.20
        // 池外合法主机地址 .50 允许保留
        s.reservations.push(Reservation {
            client: ClientId::Mac(MacAddr([1; 6])),
            ip: ip(192, 168, 88, 50),
            hostname: None,
            boot: None,
        });
        assert_eq!(s.validate(), vec![]);
        assert!(s.is_reserved_ip(ip(192, 168, 88, 50)));
        assert!(!s.is_poolable(ip(192, 168, 88, 50)));

        // 子网外、网络地址、广播地址均拦截
        s.reservations.push(Reservation {
            client: ClientId::Mac(MacAddr([2; 6])),
            ip: ip(192, 168, 88, 0),
            hostname: None,
            boot: None,
        });
        s.reservations.push(Reservation {
            client: ClientId::Mac(MacAddr([3; 6])),
            ip: ip(192, 168, 88, 255),
            hostname: None,
            boot: None,
        });
        let errs = s.validate();
        assert_eq!(
            errs.iter()
                .filter(|e| matches!(e, ScopeError::ReservationInvalidHost { .. }))
                .count(),
            2
        );
    }

    #[test]
    fn boot_warnings_flag_short_lease_for_large_images() {
        let mut s = scope24();
        s.lease_secs = 300;
        s.boot = Some(BootConfig {
            http_url: Some("http://192.168.88.1/boot.efi".into()),
            ..Default::default()
        });
        assert!(
            s.boot_warnings()
                .iter()
                .any(|w| w.contains("300s") && w.contains("3600s"))
        );

        s.lease_secs = 3600;
        assert!(s.boot_warnings().is_empty());
    }

    #[test]
    fn capacity_uses_interval_math_for_large_subnets_and_validates_duplicates() {
        let mut big = Scope::new(9, "big", ip(10, 0, 0, 0), 8);
        big.pools
            .push(Range::new(ip(10, 0, 0, 0), ip(10, 255, 255, 255)).unwrap());
        big.exclusions
            .push(Range::new(ip(10, 0, 0, 1), ip(10, 0, 0, 10)).unwrap());
        big.exclusions
            .push(Range::new(ip(10, 0, 0, 5), ip(10, 0, 0, 20)).unwrap());
        // 2^24 - 2 (网络和广播) - 20 (合并后的排除区间)
        assert_eq!(big.capacity(), (1u64 << 24) - 2 - 20);

        let mut p31 = Scope::new(10, "p31", ip(10, 0, 0, 0), 31);
        p31.pools
            .push(Range::new(ip(10, 0, 0, 0), ip(10, 0, 0, 1)).unwrap());
        assert_eq!(p31.capacity(), 2);
        assert!(p31.is_poolable(ip(10, 0, 0, 0)));
        assert!(p31.is_poolable(ip(10, 0, 0, 1)));

        let mut dup = scope24();
        dup.offer_secs = 0;
        dup.reservations.push(Reservation {
            client: ClientId::Mac(MacAddr([1; 6])),
            ip: ip(192, 168, 88, 20),
            hostname: None,
            boot: None,
        });
        dup.reservations.push(Reservation {
            client: ClientId::Mac(MacAddr([1; 6])),
            ip: ip(192, 168, 88, 21),
            hostname: None,
            boot: None,
        });
        let errs = dup.validate();
        assert!(errs.contains(&ScopeError::ZeroOffer));
        assert!(
            errs.iter()
                .any(|e| matches!(e, ScopeError::DuplicateReservationClient { count: 2, .. }))
        );

        let empty_url = BootConfig {
            http_url: Some(String::new()),
            ..Default::default()
        };
        assert!(!empty_url.problems().is_empty());
    }

    #[test]
    fn option82_reservation_matching_and_identifier_validation() {
        let mac = MacAddr([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01]);
        let client = ClientId::Mac(mac);
        let mut s = scope24();
        assert_eq!(
            s.reservation_identifiers,
            vec![
                ReservationIdentifier::ClientId,
                ReservationIdentifier::HwAddress,
                ReservationIdentifier::CircuitId,
                ReservationIdentifier::RemoteId,
            ]
        );
        s.reservations.push(Reservation {
            client: ClientId::CircuitId(b"Ethernet1/17".to_vec()),
            ip: ip(192, 168, 88, 50),
            hostname: Some("rack1-u17".into()),
            boot: None,
        });
        s.reservations.push(Reservation {
            client: ClientId::RemoteId(vec![0x00, 0x1b, 0x21]),
            ip: ip(192, 168, 88, 51),
            hostname: Some("sw-01".into()),
            boot: None,
        });
        assert_eq!(s.validate(), vec![]);

        let keys = ClientKeys::new(&client, Some(mac))
            .with_relay(Some(b"Ethernet1/17"), Some(&[0x00, 0x1b, 0x21]));
        // 默认优先 circuit-id
        let (r, id) = s.reservation_match(&keys).unwrap();
        assert_eq!(r.ip, ip(192, 168, 88, 50));
        assert_eq!(id, ReservationIdentifier::CircuitId);

        // 调整顺序让 remote-id 优先
        s.reservation_identifiers = vec![
            ReservationIdentifier::RemoteId,
            ReservationIdentifier::CircuitId,
        ];
        let (r, id) = s.reservation_match(&keys).unwrap();
        assert_eq!(r.ip, ip(192, 168, 88, 51));
        assert_eq!(id, ReservationIdentifier::RemoteId);

        // 禁用 circuit-id 时校验报错
        s.reservation_identifiers = vec![
            ReservationIdentifier::ClientId,
            ReservationIdentifier::HwAddress,
            ReservationIdentifier::RemoteId,
        ];
        assert!(s.validate().iter().any(|e| matches!(
            e,
            ScopeError::ReservationIdentifierDisabled {
                identifier: "circuit-id",
                ..
            }
        )));
    }

    #[test]
    fn advanced_options_validate_encode_and_keep_json_backward_compatible() {
        let mut s = scope24();
        s.router = Some(ip(192, 168, 88, 1));
        s.ntp_servers = vec![ip(192, 168, 88, 1)];
        s.domain_search = vec!["lab.internal".into(), "prod.example".into()];
        s.static_routes = vec![StaticRoute {
            destination: ip(10, 10, 0, 0),
            prefix: 16,
            gateway: ip(192, 168, 88, 254),
        }];
        s.custom_options = vec![
            CustomOption {
                code: 43,
                kind: CustomOptionKind::Hex,
                value: "060108ff".into(),
            },
            CustomOption {
                code: 150,
                kind: CustomOptionKind::Ip,
                value: "192.168.88.2".into(),
            },
        ];
        assert_eq!(s.validate(), vec![]);
        assert!(s.has_pxe_vendor_options());
        // 自动补一条 0.0.0.0/0 经 router 的默认路由（RFC 3442）
        let routes = s.effective_static_routes();
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[1], StaticRoute::default_via(ip(192, 168, 88, 1)));

        // 若已显式配了 /0 默认路由则不再重复补
        s.static_routes
            .push(StaticRoute::default_via(ip(192, 168, 88, 253)));
        assert_eq!(s.effective_static_routes().len(), 2);

        // JSON 省略空进阶字段以向后兼容旧配置
        let minimal = scope24();
        let j = serde_json::to_string(&minimal).unwrap();
        assert!(!j.contains("ntpServers"));
        assert!(!j.contains("domainSearch"));
        assert!(!j.contains("staticRoutes"));
        assert!(!j.contains("customOptions"));
        assert!(!j.contains("reservationIdentifiers"));
        let back: Scope = serde_json::from_str(&j).unwrap();
        assert_eq!(
            back.reservation_identifiers,
            default_reservation_identifiers()
        );

        // 非法配置全部被 validate 拦截
        let mut bad = scope24();
        bad.ntp_servers = vec![Ipv4Addr::UNSPECIFIED];
        bad.domain_search = vec!["bad_domain!".into()];
        bad.static_routes = vec![StaticRoute {
            destination: ip(10, 1, 2, 3),
            prefix: 16,
            gateway: ip(192, 168, 88, 1),
        }];
        bad.custom_options = vec![
            CustomOption {
                code: 53,
                kind: CustomOptionKind::U8,
                value: "5".into(),
            },
            CustomOption {
                code: 82,
                kind: CustomOptionKind::Hex,
                value: "0102".into(),
            },
            CustomOption {
                code: 224,
                kind: CustomOptionKind::U16,
                value: "99999".into(),
            },
            CustomOption {
                code: 224,
                kind: CustomOptionKind::U16,
                value: "1234".into(),
            },
        ];
        let errs = bad.validate();
        assert!(
            errs.iter()
                .any(|e| matches!(e, ScopeError::InvalidNtpServers(_)))
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, ScopeError::InvalidDomainSearch(_)))
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, ScopeError::InvalidStaticRoutes(_)))
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, ScopeError::ReservedCustomOption { code: 53 }))
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, ScopeError::ReservedCustomOption { code: 82 }))
        );
        assert!(
            errs.iter()
                .any(|e| matches!(e, ScopeError::InvalidCustomOption { code: 224, .. }))
        );
        assert!(errs.iter().any(|e| matches!(
            e,
            ScopeError::DuplicateCustomOption {
                code: 224,
                count: 2
            }
        )));
    }
}
