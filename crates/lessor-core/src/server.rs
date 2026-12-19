//! 报文决策 —— 收到一个 DHCP 请求，决定回什么。
//!
//! 这里是整个服务端的大脑，实现 RFC 2131 §4.3。函数是纯的：
//! 输入报文 + 当前租约 + 时间，输出应答（或"不回"），副作用只有对存储的修改。
//! 没有 socket、没有时钟、没有日志 IO —— 因此每条规则都能单独测试。

use std::net::Ipv4Addr;

use dhcproto::v4::relay::{RelayCode, RelayInfo};
use dhcproto::v4::{DhcpOption, Message, MessageType, Opcode, OptionCode};

use crate::addr::{ClientId, MacAddr};
use crate::lease::{Lease, LeaseState, UnixTime};
use crate::scope::{BootClient, BootConfig, BootPolicy, ClientKeys, Reservation, Scope, ScopeId};
use crate::store::{AddressRequest, AllocSource, LeaseStore, allocate_for};

/// 应答该发到哪里。RFC 2131 §4.1 规定了这套优先级。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReplyDest {
    /// 经中继而来 —— 单播回中继的 67 端口
    Relay(Ipv4Addr),
    /// 客户端已有可用地址（续租）—— 单播到它的 68 端口
    Unicast(Ipv4Addr),
    /// 客户端还没有地址，且置了广播标志 —— 广播
    Broadcast,
    /// 客户端还没有地址但没置广播标志。严格按 RFC 应当单播到 yiaddr，
    /// 这需要手工写 ARP 表项；上层若做不到，退回广播也能工作。
    UnicastYiaddr(Ipv4Addr),
}

#[derive(Clone, Debug)]
pub struct Reply {
    pub msg: Message,
    pub dest: ReplyDest,
    /// 由哪个作用域产生 —— 上层记日志和统计要用。
    pub scope_id: ScopeId,
    /// 地址是怎么选出来的。NAK 和 INFORM 没有分配动作，故为 None。
    pub alloc_source: Option<AllocSource>,
    /// 请求报文携带的 Option 82 Sub-option 1（Agent Circuit ID）可读形式。
    pub circuit_id: Option<String>,
    /// 请求报文携带的 Option 82 Sub-option 2（Agent Remote ID）可读形式。
    pub remote_id: Option<String>,
}

/// 为什么没有应答。界面上"这台机器插上了却没反应"时，这是第一手线索。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DropReason {
    /// opcode 不是 BootRequest —— 可能是别的服务器的应答被我们收到了
    NotBootRequest,
    /// 缺 option 53，不是合法的 DHCP 报文
    NoMessageType,
    /// 服务端不处理的报文类型（OFFER / ACK / NAK 等）
    UnsupportedType,
    /// chaddr 全零且没有 option 61 —— 无法标识这个客户端
    UnidentifiableClient,
    /// 收包的网段（或中继地址）没有匹配的作用域
    NoMatchingScope,
    /// 匹配到的作用域被禁用了
    ScopeDisabled,
    /// 地址池耗尽。按 RFC 应当沉默，让客户端去问别的服务器
    PoolExhausted,
    /// 租约存储故障。必须让客户端重试，不能发送未经持久化的 ACK 或错误 NAK。
    StorageUnavailable,
    /// 客户端在多个 OFFER 里选了别人
    ChoseAnotherServer,
    /// DECLINE 缺少 option 50，不知道该隔离哪个地址
    DeclineWithoutAddress,
    /// DECLINE 的地址不属于当前作用域或正由其他客户端有效持有
    DeclineNotOwned,
    /// RELEASE 缺少 ciaddr
    ReleaseWithoutAddress,
    /// RELEASE 的地址不属于该客户端 —— 可能是伪造报文
    ReleaseNotOwned,
    /// 作用域引导策略拒绝该客户端类型（如 HTTP-only 模式下忽略 PXEClient）
    BootClientBlocked,
}

/// 一次处理的结果。
#[derive(Clone, Debug)]
pub enum Outcome {
    /// 要发出的应答
    Reply(Reply),
    /// 按协议处理了，但不需要回应（DECLINE / RELEASE）
    Handled(&'static str),
    /// 没有处理
    Drop(DropReason),
}

impl Outcome {
    pub fn reply(&self) -> Option<&Reply> {
        match self {
            Self::Reply(r) => Some(r),
            _ => None,
        }
    }

    pub fn drop_reason(&self) -> Option<DropReason> {
        match self {
            Self::Drop(r) => Some(*r),
            _ => None,
        }
    }

    pub fn circuit_id(&self) -> Option<&str> {
        self.reply().and_then(|r| r.circuit_id.as_deref())
    }

    pub fn remote_id(&self) -> Option<&str> {
        self.reply().and_then(|r| r.remote_id.as_deref())
    }
}

/// 收包上下文。时间和收包网卡的地址都由调用方注入。
#[derive(Clone, Copy, Debug)]
pub struct RecvCtx {
    pub now: UnixTime,
    /// 收到该报文的那块网卡上的本机地址。
    /// 既用来选作用域（非中继场景），也用作 option 54（server identifier）。
    pub server_ip: Ipv4Addr,
}

#[derive(Clone, Debug, Default)]
pub struct ServerConfig {
    pub scopes: Vec<Scope>,
}

impl ServerConfig {
    pub fn new(scopes: Vec<Scope>) -> Self {
        Self { scopes }
    }

    pub fn scope(&self, id: ScopeId) -> Option<&Scope> {
        self.scopes.iter().find(|s| s.id == id)
    }

    /// 选出该请求归属的作用域。
    ///
    /// 按三个线索依次判断客户端在哪个网段：
    ///
    /// 选作用域的优先级（RFC 2131 §4.3）：
    /// 1. **`giaddr`** —— 经中继来的报文，那是客户端所在网段的网关地址。
    /// 2. **`ciaddr`（仅限经中继作用域）** —— 被中继网段单播 RENEW 不经过中继、
    ///    不带 `giaddr`，只靠 `ciaddr` 命中对应 `via_relay` 作用域；而直连网段
    ///    客户端换插到另一张直连网卡时，不按旧 `ciaddr` 误选旧直连作用域，必须
    ///    落回收包网卡所在作用域并返回 NAK。
    /// 3. **收包监听器的本机地址** —— 直连的常规情况。
    fn select_matching<F>(&self, pred: F) -> Result<&Scope, DropReason>
    where
        F: Fn(&Scope) -> bool,
    {
        let mut saw_disabled = false;
        for scope in &self.scopes {
            if pred(scope) {
                if scope.enabled {
                    return Ok(scope);
                }
                saw_disabled = true;
            }
        }
        if saw_disabled {
            Err(DropReason::ScopeDisabled)
        } else {
            Err(DropReason::NoMatchingScope)
        }
    }

    pub fn select_scope(&self, req: &Message, ctx: &RecvCtx) -> Result<&Scope, DropReason> {
        if !req.giaddr().is_unspecified() {
            let key = req.giaddr();
            return self.select_matching(|s| s.contains(key));
        }
        if !req.ciaddr().is_unspecified() {
            let key = req.ciaddr();
            if self.scopes.iter().any(|s| s.via_relay && s.contains(key)) {
                return self.select_matching(|s| s.via_relay && s.contains(key));
            }
        }
        let key = ctx.server_ip;
        self.select_matching(|s| s.contains(key))
    }

    /// 返回报文落入的作用域 ID（优先启用作用域，若均被禁用则回退到首个网段匹配的作用域），用于日志过滤。
    pub fn matching_scope_id(&self, req: &Message, ctx: &RecvCtx) -> Option<ScopeId> {
        let find_id = |pred: &dyn Fn(&Scope) -> bool| {
            self.scopes
                .iter()
                .filter(|s| pred(s))
                .find(|s| s.enabled)
                .or_else(|| self.scopes.iter().find(|s| pred(s)))
                .map(|s| s.id)
        };
        if !req.giaddr().is_unspecified() {
            let key = req.giaddr();
            return find_id(&|s| s.contains(key));
        }
        if !req.ciaddr().is_unspecified() {
            let key = req.ciaddr();
            if let Some(id) = find_id(&|s| s.via_relay && s.contains(key)) {
                return Some(id);
            }
        }
        let key = ctx.server_ip;
        find_id(&|s| s.contains(key))
    }
}

/// 取客户端标识：有 option 61 就用它，否则回退到 chaddr（RFC 2131 §4.2）。
pub fn client_id_of(msg: &Message) -> Option<ClientId> {
    let opt61 = match msg.opts().get(OptionCode::ClientIdentifier) {
        Some(DhcpOption::ClientIdentifier(raw)) if !raw.is_empty() => Some(raw.as_slice()),
        _ => None,
    };
    let mac = MacAddr::from_slice(msg.chaddr()).unwrap_or(MacAddr::ZERO);
    // 既没有 option 61 又没有有效 MAC，无法索引租约
    if opt61.is_none() && mac.is_zero() {
        return None;
    }
    Some(ClientId::from_parts(opt61, mac))
}

/// 提取客户端硬件 MAC（优先读 chaddr，全零时回退到以太网类 ClientId）。
fn hardware_mac(msg: &Message, client: &ClientId) -> Option<MacAddr> {
    MacAddr::from_slice(msg.chaddr())
        .filter(|m| !m.is_zero())
        .or(match client {
            ClientId::Mac(m) if !m.is_zero() => Some(*m),
            _ => None,
        })
}

/// 公开给上层日志记录的硬件 MAC 提取入口。
pub fn hardware_mac_of(msg: &Message) -> Option<MacAddr> {
    client_id_of(msg)
        .and_then(|c| hardware_mac(msg, &c))
        .or_else(|| MacAddr::from_slice(msg.chaddr()).filter(|m| !m.is_zero()))
}

/// 提取请求报文中携带的 option 61 原始十六进制串（若存在且非空）。
pub fn option_61_hex(msg: &Message) -> Option<String> {
    use std::fmt::Write;
    match msg.opts().get(OptionCode::ClientIdentifier) {
        Some(DhcpOption::ClientIdentifier(raw)) if !raw.is_empty() => {
            let mut out = String::with_capacity(raw.len() * 2);
            for b in raw {
                let _ = write!(out, "{b:02x}");
            }
            Some(out)
        }
        _ => None,
    }
}

/// 请求里 option 82（RFC 3046）携带的某个 sub-option 原始字节。
fn relay_sub_option(msg: &Message, code: RelayCode) -> Option<&[u8]> {
    let Some(DhcpOption::RelayAgentInformation(info)) =
        msg.opts().get(OptionCode::RelayAgentInformation)
    else {
        return None;
    };
    match info.get(code)? {
        RelayInfo::AgentCircuitId(raw) | RelayInfo::AgentRemoteId(raw) if !raw.is_empty() => {
            Some(raw.as_slice())
        }
        _ => None,
    }
}

/// option 82 sub-option 1（Agent Circuit ID）：交换机把客户端接在哪个端口。
///
/// 不要求 `giaddr` 非零：二层 DHCP snooping 交换机插入 option 82 时常常不填
/// `giaddr`。伪造 option 82 的风险与伪造 MAC 同级，靠接入交换机丢弃客户端
/// 自带的 option 82（RFC 3046 §2.1 / §5）来防。
pub fn circuit_id_of(msg: &Message) -> Option<&[u8]> {
    relay_sub_option(msg, RelayCode::AgentCircuitId)
}

/// option 82 sub-option 2（Agent Remote ID）：通常是交换机自己的标识。
pub fn remote_id_of(msg: &Message) -> Option<&[u8]> {
    relay_sub_option(msg, RelayCode::AgentRemoteId)
}

/// circuit-id 的可读形式（如 `Ethernet1/17`，不可打印时为 `0x...`），给日志用。
pub fn circuit_id_label(msg: &Message) -> Option<String> {
    circuit_id_of(msg).map(crate::addr::relay_id_label)
}

/// remote-id 的可读形式，给日志用。
pub fn remote_id_label(msg: &Message) -> Option<String> {
    remote_id_of(msg).map(crate::addr::relay_id_label)
}

/// 一个请求用来匹配静态保留的全部标识。
fn client_keys<'a>(msg: &'a Message, client: &'a ClientId, mac: Option<MacAddr>) -> ClientKeys<'a> {
    ClientKeys::new(client, mac).with_relay(circuit_id_of(msg), remote_id_of(msg))
}

fn requested_ip(msg: &Message) -> Option<Ipv4Addr> {
    match msg.opts().get(OptionCode::RequestedIpAddress) {
        Some(DhcpOption::RequestedIpAddress(ip)) => Some(*ip),
        _ => None,
    }
}

fn server_ident(msg: &Message) -> Option<Ipv4Addr> {
    match msg.opts().get(OptionCode::ServerIdentifier) {
        Some(DhcpOption::ServerIdentifier(ip)) => Some(*ip),
        _ => None,
    }
}

fn hostname(msg: &Message) -> Option<String> {
    match msg.opts().get(OptionCode::Hostname) {
        Some(DhcpOption::Hostname(h)) if !h.is_empty() => Some(h.clone()),
        _ => None,
    }
}

/// BOOTP `file` 字段的容量。超过就只能走 option 67。
const BOOTP_FILE_LEN: usize = 128;

/// option 60。PXE 客户端会填 `PXEClient:Arch:00007:...`，
/// 据此可以区分固件阶段和操作系统阶段，也便于在界面上认出设备类型。
///
/// 公开出去是给实时日志用的：现场一屏 MAC 地址谁也认不出哪台是哪台，
/// 而 option 60 常常直接写着厂商和阶段（`PXEClient:Arch:00007:...`）。
pub fn vendor_class(msg: &Message) -> Option<String> {
    match msg.opts().get(OptionCode::ClassIdentifier) {
        Some(DhcpOption::ClassIdentifier(raw)) if !raw.is_empty() => {
            Some(String::from_utf8_lossy(raw).into_owned())
        }
        _ => None,
    }
}

/// 纯固件 PXE（`PXEClient`）动态池分配的租期上限（10 分钟）。
///
/// 多网口服务器重启时常依次在多个网口发出 PXEClient 请求，拿到地址后仅拉取
/// 几 MB 引导文件（或无引导目标即切换下一网口）。对无静态保留的动态 PXEClient
/// 自动收敛到 10 分钟租期，既足够完成 TFTP 引导，又能避免长租期作用域下僵尸 PXE
/// 租约长时间占池；HTTPClient / iPXE / initramfs / OS / 静态保留则使用完整作用域租期。
const PXE_DYNAMIC_LEASE_CAP_SECS: u32 = 600;

/// 计算本次应答实际下发的租期：受作用域上限与 PXE 动态短租期策略约束；请求 0 秒时回退默认上限。
fn effective_lease_secs(msg: &Message, scope: &Scope, has_reservation: bool) -> u32 {
    let cap = if !has_reservation && boot_client_of(msg) == BootClient::Pxe {
        scope.lease_secs.min(PXE_DYNAMIC_LEASE_CAP_SECS)
    } else {
        scope.lease_secs
    };
    match msg.opts().get(OptionCode::AddressLeaseTime) {
        Some(DhcpOption::AddressLeaseTime(secs)) if *secs > 0 => (*secs).min(cap),
        _ => cap,
    }
}

fn dest_for(req: &Message, yiaddr: Ipv4Addr) -> ReplyDest {
    if !req.giaddr().is_unspecified() {
        ReplyDest::Relay(req.giaddr())
    } else if !req.ciaddr().is_unspecified() {
        ReplyDest::Unicast(req.ciaddr())
    } else if req.flags().broadcast() {
        ReplyDest::Broadcast
    } else {
        ReplyDest::UnicastYiaddr(yiaddr)
    }
}

/// 搭好应答的公共骨架 —— 头部字段照抄请求，opcode 换成 BootReply。
fn base_reply(req: &Message, kind: MessageType, server_id: Ipv4Addr) -> Message {
    let mut m = Message::default();
    m.set_opcode(Opcode::BootReply)
        .set_htype(req.htype())
        .set_xid(req.xid())
        .set_flags(req.flags())
        .set_giaddr(req.giaddr())
        .set_chaddr(req.chaddr());
    m.opts_mut().insert(DhcpOption::MessageType(kind));
    m.opts_mut().insert(DhcpOption::ServerIdentifier(server_id));
    if let Some(id) = req.opts().get(OptionCode::ClientIdentifier) {
        m.opts_mut().insert(id.clone());
    }

    // option 82（中继代理信息）必须原样回带 —— RFC 3046 §2.2 的 MUST。
    //
    // 交换机在转发时把客户端接在哪个物理端口塞进这个选项，应答回来时靠它
    // 把包送回那个端口。不带回去，有的中继代理直接把应答丢掉：现象是
    // "服务端日志一行行已应答，客户端一个都收不到"，而且只在真交换机上
    // 出现，实验室里两台机器对着打是复现不出来的。
    //
    // 内容我们不解释、也不改，原样搬过去 —— 那是中继和它自己之间的约定。
    if let Some(relay_info) = req.opts().get(OptionCode::RelayAgentInformation) {
        m.opts_mut().insert(relay_info.clone());
    }
    m
}

/// option 77（user class）里有没有 `iPXE`。
///
/// RFC 3004 规定 option 77 是"长度前缀串"的列表，但 **iPXE 直接发裸字符串**。
/// 现实里两种都会遇到（有的中继或代理会替它重新封装），所以两种都认。
fn user_class_has_ipxe(raw: &[u8]) -> bool {
    const IPXE: &[u8] = b"iPXE";

    if raw.eq_ignore_ascii_case(IPXE) {
        return true;
    }

    let mut i = 0;
    while i < raw.len() {
        let n = raw[i] as usize;
        // 长度为 0 或越界，说明这不是长度前缀格式，别再往下猜
        if n == 0 || i + 1 + n > raw.len() {
            return false;
        }
        if raw[i + 1..i + 1 + n].eq_ignore_ascii_case(IPXE) {
            return true;
        }
        i += 1 + n;
    }
    false
}

/// 客户端自报的引导方式。
///
/// 判定顺序很重要，`BootClient::Ipxe` 的文档里写了为什么。
pub fn boot_client_of(req: &Message) -> BootClient {
    if let Some(DhcpOption::UserClass(raw)) = req.opts().get(OptionCode::UserClass)
        && user_class_has_ipxe(raw)
    {
        return BootClient::Ipxe;
    }

    match vendor_class(req) {
        Some(v) if v.starts_with("PXEClient") => BootClient::Pxe,
        // UEFI 规范里 HTTP Boot 客户端自报 `HTTPClient`，后面同样跟
        // `:Arch:xxxxx:UNDI:yyyzzz`
        Some(v) if v.starts_with("HTTPClient") => BootClient::HttpBoot,
        _ => BootClient::Plain,
    }
}

/// 按作用域与保留覆盖配置填入网络参数。
fn apply_scope_options(
    msg: &mut Message,
    req: &Message,
    scope: &Scope,
    reservation: Option<&Reservation>,
    lease_secs: u32,
) {
    let opts = msg.opts_mut();
    opts.insert(DhcpOption::AddressLeaseTime(lease_secs));
    // T1/T2 —— 不发的话客户端会自己按 0.5/0.875 推算，显式给出更可控
    opts.insert(DhcpOption::Renewal(lease_secs / 2));
    opts.insert(DhcpOption::Rebinding(lease_secs / 8 * 7));
    opts.insert(DhcpOption::SubnetMask(scope.netmask()));

    if let Some(gw) = scope.router {
        opts.insert(DhcpOption::Router(vec![gw]));
    }
    if !scope.dns.is_empty() {
        opts.insert(DhcpOption::DomainNameServer(scope.dns.clone()));
    }
    if let Some(d) = &scope.domain {
        opts.insert(DhcpOption::DomainName(d.clone()));
    }
    if let Some(host) = reservation
        .and_then(|r| r.hostname.as_deref())
        .filter(|h| !h.is_empty())
    {
        opts.insert(DhcpOption::Hostname(host.to_owned()));
    }

    let client = boot_client_of(req);
    let suppress_pxe =
        scope.boot_policy == BootPolicy::SuppressPxeBoot && client == BootClient::Pxe;
    let effective_boot: Option<BootConfig> = if suppress_pxe {
        None
    } else {
        match reservation.and_then(|r| r.boot.as_ref()) {
            Some(override_boot) => override_boot.resolve(scope.boot.as_ref()),
            None => scope.boot.clone(),
        }
    };

    if let Some(boot) = &effective_boot {
        if let Some(f) = boot.file_for(client) {
            msg.opts_mut()
                .insert(DhcpOption::BootfileName(f.as_bytes().to_vec()));

            // 同时写进 BOOTP 的 file 字段 —— 部分固件只读这里，不看 option 67。
            //
            // 但这个字段只有 128 字节，而 HTTP Boot 和 iPXE 的 URL 经常更长，
            // dhcproto 的 set_fname_str 超长会直接 panic（打崩整个收发循环）。
            // 放不下就只发 option 67：认这个字段的都是老式 TFTP 固件，
            // 它们的文件名本来就短，装不下的场景也用不着它。
            if f.len() <= BOOTP_FILE_LEN {
                msg.set_fname_str(f);
            }
        }
        if let Some(sn) = &boot.server_name {
            msg.opts_mut()
                .insert(DhcpOption::TFTPServerName(sn.clone().into_bytes()));
        }
        if let Some(ns) = boot.next_server {
            msg.set_siaddr(ns);
        }

        // UEFI 规范要求 HTTP Boot 的应答里带 option 60 = "HTTPClient"，
        // 固件靠它确认这个 URL 是给自己的；不回就不会去取。
        // 只在真的给了它 URL 时才声明 —— 空口声明和 PXEClient 那边一样有害。
        if client == BootClient::HttpBoot && boot.file_for(client).is_some() {
            msg.opts_mut()
                .insert(DhcpOption::ClassIdentifier(b"HTTPClient".to_vec()));
        }

        // option 60 = "PXEClient" 只在同时给了 PXE 厂商选项（option 43）时才回。
        //
        // 应答里出现 "PXEClient" 是在声明"我提供 PXE 引导服务"，固件据此
        // 转去 option 43 里找引导服务器列表 / 菜单。只声明却不给 43，固件
        // 会认为这是个残缺的 PXE 服务：它接受地址，却不去 TFTP 拉引导文件。
        //
        // 拿 VMware UEFI 固件实测的三组对照：
        //
        // | option 60 | option 43 | 结果                    |
        // |-----------|-----------|-------------------------|
        // | 无        | 无        | 正常引导到 GRUB         |
        // | 有        | 有        | 正常引导                |
        // | 有        | 无        | 拿到 ACK 后什么都不做   |
        //
        // 不做 PXE 菜单时，siaddr + BOOTP file 字段就够固件直接去拉引导
        // 文件了。isc-dhcp 和 dnsmasq 默认也是这个行为 —— MAAS 生成的
        // dhcpd.conf 里，UEFI（arch 00:07）那一支同样只给 filename。
        //
        // 另：别把"固件完全不接受 OFFER、一直重发 DISCOVER"算到这一项头上，
        // 那个症状的原因是应答的**源端口**不是 67，见 lessord 的 `socket_for`。
        if client == BootClient::Pxe && scope.has_pxe_vendor_options() {
            msg.opts_mut()
                .insert(DhcpOption::ClassIdentifier(b"PXEClient".to_vec()));
        }
    }

    // 作用域里配置的原始选项，覆盖上面的默认值
    for (code, value) in &scope.extra_options {
        msg.opts_mut()
            .insert(DhcpOption::Unknown(dhcproto::v4::UnknownOption::new(
                OptionCode::Unknown(*code),
                value.clone(),
            )));
    }

    // 进阶选项：option 42 / 119 / 121 与自定义选项。
    //
    // 和 router / dns / domain 一致：配了就总是下发，不看 option 55。
    // 不少固件和精简 DHCP 客户端的参数请求列表并不可靠，而多发一个客户端
    // 不认识的选项是无害的。线上字节来自 `options.rs` 的 RFC 编码器，
    // 用 Unknown 原样写入，不经 dhcproto 的类型化编码。
    // 放在 extra_options 之后：同编号时专门字段 / 自定义选项优先。
    for (code, value) in scope.advanced_options() {
        msg.opts_mut()
            .insert(DhcpOption::Unknown(dhcproto::v4::UnknownOption::new(
                OptionCode::from(code),
                value,
            )));
    }
}

/// 处理一个请求。会就地更新租约存储。
pub fn handle<S: LeaseStore + ?Sized>(
    cfg: &ServerConfig,
    store: &mut S,
    req: &Message,
    ctx: RecvCtx,
) -> Outcome {
    if req.opcode() != Opcode::BootRequest {
        return Outcome::Drop(DropReason::NotBootRequest);
    }
    let Some(kind) = req.opts().msg_type() else {
        return Outcome::Drop(DropReason::NoMessageType);
    };
    let Some(client) = client_id_of(req) else {
        return Outcome::Drop(DropReason::UnidentifiableClient);
    };
    let scope = match cfg.select_scope(req, &ctx) {
        Ok(s) => s,
        Err(why) => return Outcome::Drop(why),
    };

    if scope.boot_policy == BootPolicy::HttpOnly
        && boot_client_of(req) == BootClient::Pxe
        && matches!(
            kind,
            MessageType::Discover | MessageType::Request | MessageType::Inform
        )
    {
        return Outcome::Drop(DropReason::BootClientBlocked);
    }

    match kind {
        MessageType::Discover => on_discover(scope, store, req, &client, ctx),
        MessageType::Request => on_request(scope, store, req, &client, ctx),
        MessageType::Decline => on_decline(scope, store, req, &client, ctx),
        MessageType::Release => on_release(scope, store, req, &client),
        MessageType::Inform => on_inform(scope, req, &client, ctx),
        _ => Outcome::Drop(DropReason::UnsupportedType),
    }
}

fn on_discover<S: LeaseStore + ?Sized>(
    scope: &Scope,
    store: &mut S,
    req: &Message,
    client: &ClientId,
    ctx: RecvCtx,
) -> Outcome {
    // 挑地址的同时就占下来（短超时占位），防止并发的 DISCOVER 拿到同一个。
    // 客户端不跟进 REQUEST 的话，很快就会被回收。
    let mac = hardware_mac(req, client);
    let keys = client_keys(req, client, mac);
    let reservation = scope.reservation_for_keys(&keys);
    let lease_secs = effective_lease_secs(req, scope, reservation.is_some());
    let hostname = hostname(req).or_else(|| reservation.and_then(|r| r.hostname.clone()));
    let vendor_class = vendor_class(req);
    let alloc = allocate_for(
        scope,
        store,
        &keys,
        AddressRequest::Discover(requested_ip(req)),
        ctx.now,
        |ip| Lease {
            ip,
            client: client.clone(),
            mac,
            scope_id: scope.id,
            state: LeaseState::Offered,
            expires_at: ctx.now + u64::from(scope.offer_secs),
            hostname: hostname.clone(),
            vendor_class: vendor_class.clone(),
            created_at: ctx.now,
            last_seen: ctx.now,
        },
    );
    let alloc = match alloc {
        Ok(Some(alloc)) => alloc,
        Ok(None) => return Outcome::Drop(DropReason::PoolExhausted),
        Err(_) => return Outcome::Drop(DropReason::StorageUnavailable),
    };

    let mut msg = base_reply(req, MessageType::Offer, ctx.server_ip);
    msg.set_yiaddr(alloc.ip);
    apply_scope_options(&mut msg, req, scope, reservation, lease_secs);

    Outcome::Reply(Reply {
        msg,
        dest: dest_for(req, alloc.ip),
        scope_id: scope.id,
        alloc_source: Some(alloc.source),
        circuit_id: circuit_id_label(req),
        remote_id: remote_id_label(req),
    })
}

fn nak(scope_id: ScopeId, req: &Message, server_ip: Ipv4Addr, why: &str) -> Outcome {
    let mut msg = base_reply(req, MessageType::Nak, server_ip);
    msg.set_yiaddr(Ipv4Addr::UNSPECIFIED);
    msg.opts_mut().insert(DhcpOption::Message(why.to_string()));
    // NAK 必须广播 —— 客户端此刻的地址是错的，单播到不了
    let dest = if req.giaddr().is_unspecified() {
        ReplyDest::Broadcast
    } else {
        ReplyDest::Relay(req.giaddr())
    };
    Outcome::Reply(Reply {
        msg,
        dest,
        scope_id,
        alloc_source: None,
        circuit_id: circuit_id_label(req),
        remote_id: remote_id_label(req),
    })
}

fn on_request<S: LeaseStore + ?Sized>(
    scope: &Scope,
    store: &mut S,
    req: &Message,
    client: &ClientId,
    ctx: RecvCtx,
) -> Outcome {
    // SELECTING：客户端在多个 OFFER 里选了一个。不是选我们就闭嘴，
    // 同时把我们之前的 OFFER 占位释放掉。
    if let Some(chosen) = server_ident(req)
        && chosen != ctx.server_ip
    {
        if let Some(l) = store.get_by_client(scope.id, client)
            && l.state == LeaseState::Offered
        {
            let ip = l.ip;
            store.remove(scope.id, ip);
        }
        return Outcome::Drop(DropReason::ChoseAnotherServer);
    }

    // 客户端认为自己该拿的地址：
    // SELECTING / INIT-REBOOT 放在 option 50，RENEWING / REBINDING 放在 ciaddr。
    let claimed =
        requested_ip(req).or_else(|| (!req.ciaddr().is_unspecified()).then(|| req.ciaddr()));
    let Some(claimed) = claimed else {
        return nak(
            scope.id,
            req,
            ctx.server_ip,
            "REQUEST 里既没有 option 50 也没有 ciaddr",
        );
    };

    if !scope.contains(claimed) {
        // 客户端换网段了（比如笔记本从别的办公室回来），必须 NAK 让它重来
        return nak(scope.id, req, ctx.server_ip, "请求的地址不属于本子网");
    }

    // 续租要保留最初的分配时间，界面上才看得出这台机器跟了多久
    let existing = match store.try_get_by_client(scope.id, client) {
        Ok(lease) => lease,
        Err(_) => return Outcome::Drop(DropReason::StorageUnavailable),
    };
    let mac = hardware_mac(req, client).or_else(|| existing.as_ref().and_then(|l| l.mac));
    let keys = client_keys(req, client, mac);
    let matched = scope.reservation_match(&keys);
    let created_at = if let Some(l) = existing.as_ref() {
        l.created_at
    } else if scope
        .reservation_identifiers
        .contains(&crate::scope::ReservationIdentifier::HwAddress)
        && let (Some((res, _)), Some(hw)) = (matched, mac)
    {
        match store.try_get_by_ip(scope.id, res.ip) {
            Ok(Some(l)) if !l.is_expired(ctx.now) && l.hardware_mac() == Some(hw) => l.created_at,
            Ok(_) => ctx.now,
            Err(_) => return Outcome::Drop(DropReason::StorageUnavailable),
        }
    } else {
        ctx.now
    };

    let reservation = matched.map(|(r, _)| r);
    let lease_secs = effective_lease_secs(req, scope, reservation.is_some());
    // 续租报文常省略 Option 12 / 60；保留原有主机名和 vendor_class，避免租约元数据被清空。
    let hostname = hostname(req)
        .or_else(|| reservation.and_then(|r| r.hostname.clone()))
        .or_else(|| existing.as_ref().and_then(|l| l.hostname.clone()));
    let vendor_class =
        vendor_class(req).or_else(|| existing.as_ref().and_then(|l| l.vendor_class.clone()));
    let alloc = allocate_for(
        scope,
        store,
        &keys,
        AddressRequest::Request(claimed),
        ctx.now,
        |ip| Lease {
            ip,
            client: client.clone(),
            mac,
            scope_id: scope.id,
            state: LeaseState::Bound,
            expires_at: ctx.now + u64::from(lease_secs),
            hostname: hostname.clone(),
            vendor_class: vendor_class.clone(),
            created_at,
            last_seen: ctx.now,
        },
    );
    let alloc = match alloc {
        Ok(Some(alloc)) => alloc,
        Ok(None) => return nak(scope.id, req, ctx.server_ip, "该地址不可分配给此客户端"),
        Err(_) => return Outcome::Drop(DropReason::StorageUnavailable),
    };

    let mut msg = base_reply(req, MessageType::Ack, ctx.server_ip);
    msg.set_yiaddr(alloc.ip).set_ciaddr(req.ciaddr());
    apply_scope_options(&mut msg, req, scope, reservation, lease_secs);

    Outcome::Reply(Reply {
        msg,
        dest: dest_for(req, alloc.ip),
        scope_id: scope.id,
        alloc_source: Some(alloc.source),
        circuit_id: circuit_id_label(req),
        remote_id: remote_id_label(req),
    })
}

fn on_decline<S: LeaseStore + ?Sized>(
    scope: &Scope,
    store: &mut S,
    req: &Message,
    client: &ClientId,
    ctx: RecvCtx,
) -> Outcome {
    if let Some(sid) = server_ident(req)
        && sid != ctx.server_ip
    {
        return Outcome::Drop(DropReason::ChoseAnotherServer);
    }
    // 客户端 ARP 探测发现地址已被占用。把它隔离一段时间，别再发出去。
    let Some(bad) = requested_ip(req) else {
        return Outcome::Drop(DropReason::DeclineWithoutAddress);
    };
    if !scope.contains(bad) {
        return Outcome::Drop(DropReason::DeclineNotOwned);
    }
    match store.try_get_by_ip(scope.id, bad) {
        Ok(Some(l))
            if l.state == LeaseState::Bound && !l.is_expired(ctx.now) && &l.client != client =>
        {
            return Outcome::Drop(DropReason::DeclineNotOwned);
        }
        Ok(_) => {}
        Err(_) => return Outcome::Drop(DropReason::StorageUnavailable),
    }
    store.insert(Lease {
        ip: bad,
        client: client.clone(),
        mac: hardware_mac(req, client),
        scope_id: scope.id,
        state: LeaseState::Declined,
        expires_at: ctx.now + u64::from(scope.decline_quarantine_secs),
        hostname: None,
        vendor_class: None,
        created_at: ctx.now,
        last_seen: ctx.now,
    });
    Outcome::Handled("地址被客户端 DECLINE，已隔离")
}

fn on_release<S: LeaseStore + ?Sized>(
    scope: &Scope,
    store: &mut S,
    req: &Message,
    client: &ClientId,
) -> Outcome {
    // RELEASE 用 ciaddr 指明要归还的地址
    let ip = req.ciaddr();
    if ip.is_unspecified() {
        return Outcome::Drop(DropReason::ReleaseWithoutAddress);
    }
    // 只允许归还自己的租约，避免被伪造报文清掉别人的
    match store.get_by_ip(scope.id, ip) {
        Some(l) if &l.client == client => {
            store.remove(scope.id, ip);
            Outcome::Handled("租约已释放")
        }
        _ => Outcome::Drop(DropReason::ReleaseNotOwned),
    }
}

fn on_inform(scope: &Scope, req: &Message, client: &ClientId, ctx: RecvCtx) -> Outcome {
    // 客户端自己有地址，只想要网络参数。回 ACK 但不分配、不建租约。
    let mut msg = base_reply(req, MessageType::Ack, ctx.server_ip);
    msg.set_yiaddr(Ipv4Addr::UNSPECIFIED)
        .set_ciaddr(req.ciaddr());
    let mac = hardware_mac(req, client);
    let reservation = scope.reservation_for_keys(&client_keys(req, client, mac));
    apply_scope_options(&mut msg, req, scope, reservation, scope.lease_secs);
    // INFORM 的应答不能带租期
    msg.opts_mut().remove(OptionCode::AddressLeaseTime);
    msg.opts_mut().remove(OptionCode::Renewal);
    msg.opts_mut().remove(OptionCode::Rebinding);

    let dest = if !req.ciaddr().is_unspecified() {
        ReplyDest::Unicast(req.ciaddr())
    } else if !req.giaddr().is_unspecified() {
        ReplyDest::Relay(req.giaddr())
    } else {
        ReplyDest::Broadcast
    };
    Outcome::Reply(Reply {
        msg,
        dest,
        scope_id: scope.id,
        alloc_source: None,
        circuit_id: circuit_id_label(req),
        remote_id: remote_id_label(req),
    })
}
