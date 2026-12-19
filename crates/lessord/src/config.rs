//! 守护进程配置。
//!
//! 作用域描述"这个网段该怎么发地址"，监听器描述"本机在这个网段上是谁"。
//! 两者分开是因为同一份作用域配置可能被不同机器复用，而本机地址是机器相关的。

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use lessor_core::{Range, Reservation, Scope};
use serde::{Deserialize, Serialize};

/// 设备发现的运行策略。默认手动，DHCP 服务不应因为刚启动就主动扫网段。
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DiscoveryMode {
    /// 只在用户或 API 明确 POST 时发现。
    Manual,
    /// 按固定间隔做低噪音刷新（RMCP 广播 + 邻居表，不逐 IP 探测）。
    Periodic,
    /// 拒绝一切发现请求，包括手动 API 调用。
    Disabled,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverySettings {
    pub mode: DiscoveryMode,
    /// 周期模式下的间隔；最低五分钟，防止误配成扫描风暴。
    pub interval_secs: u64,
}

impl Default for DiscoverySettings {
    fn default() -> Self {
        Self {
            mode: DiscoveryMode::Manual,
            interval_secs: 15 * 60,
        }
    }
}

/// 一个监听点：本机在某个网段上的地址，以及（可选的）绑定到哪块网卡。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Listener {
    /// 本机在该网段上的地址。用作 option 54（server identifier），
    /// 也是选作用域和发包时的源地址。
    pub server_ip: Ipv4Addr,
    /// Linux 的 SO_BINDTODEVICE 网卡名。省略时按 server_ip 确定唯一归属。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub iface: Option<String>,
}

impl Listener {
    pub fn for_local_address(server_ip: Ipv4Addr) -> Result<Self> {
        let listener = Self {
            server_ip,
            iface: None,
        };
        #[cfg(target_os = "linux")]
        {
            let iface = Some(listener.linux_iface()?);
            Ok(Self { iface, ..listener })
        }
        #[cfg(not(target_os = "linux"))]
        {
            lessor_net::interface_with_address(server_ip)?
                .with_context(|| format!("本机没有监听地址 {server_ip}"))?;
            Ok(listener)
        }
    }

    #[cfg(any(target_os = "linux", test))]
    fn owning_interface<'a>(&self, interfaces: &'a [lessor_net::Interface]) -> Result<&'a str> {
        let mut owners = interfaces
            .iter()
            .filter(|iface| iface.ipv4.iter().any(|ip| ip.addr == self.server_ip));
        if let Some(name) = &self.iface {
            return owners
                .find(|iface| iface.name == *name)
                .map(|iface| iface.name.as_str())
                .with_context(|| format!("网卡 {name} 没有监听地址 {}", self.server_ip));
        }
        let owner = owners
            .next()
            .with_context(|| format!("本机没有监听地址 {}", self.server_ip))?;
        if owners.next().is_some() {
            bail!("多块网卡拥有监听地址 {}，请显式指定 iface", self.server_ip);
        }
        Ok(&owner.name)
    }

    #[cfg(target_os = "linux")]
    pub fn linux_iface(&self) -> Result<String> {
        Ok(self
            .owning_interface(&lessor_net::interfaces()?)?
            .to_owned())
    }
}

/// DHCP 按地址选作用域，giaddr 命中的远端子网往往没有任何本机监听地址。
pub fn scope_conflict<'a>(
    candidate: &Scope,
    others: impl Iterator<Item = &'a Scope>,
    listeners: &[Listener],
) -> Option<String> {
    for other in others {
        if candidate.enabled
            && other.enabled
            && (candidate.contains(other.subnet) || other.contains(candidate.subnet))
        {
            return Some(format!(
                "已启用的作用域「{}」({}/{}) 与「{}」({}/{}) 网段重叠",
                candidate.name,
                candidate.subnet,
                candidate.prefix,
                other.name,
                other.subnet,
                other.prefix
            ));
        }
        if listeners
            .iter()
            .any(|l| candidate.contains(l.server_ip) && other.contains(l.server_ip))
        {
            return Some(format!(
                "作用域「{}」与「{}」同时覆盖同一个监听地址",
                candidate.name, other.name
            ));
        }
    }
    None
}

/// DHCPv6 监听点：默认监听 `[::]`，可选指定链路本地/单播 IPv6 地址与网卡索引。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Listener6 {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub bind: Option<Ipv6Addr>,
    #[serde(default)]
    pub iface_index: u32,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub scope_id: Option<lessor_core::ScopeId>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    #[serde(default)]
    pub listeners: Vec<Listener>,
    #[serde(default)]
    pub scopes: Vec<Scope>,
    #[serde(default)]
    pub discovery: DiscoverySettings,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes6: Vec<lessor_core::dhcp6::Scope6>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub listeners6: Vec<Listener6>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ddns: Option<crate::ddns::DdnsConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub webhooks: Vec<crate::webhook::WebhookConfig>,
}

pub(crate) fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), sequence));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).context("无法创建临时文件")?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = written
        .context("无法写入临时文件")
        .and_then(|()| fs::rename(&tmp, path).context("无法替换目标文件"));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

impl Config {
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = serde_json::to_vec_pretty(self)?;
        write_file_atomic(path, &text)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("读不到配置文件 {}", path.display()))?;
        let cfg: Self = serde_json::from_str(&text)
            .with_context(|| format!("{} 不是合法的配置", path.display()))?;
        cfg.check()?;
        Ok(cfg)
    }

    /// 启动前的自检。作用域自身的问题交给 `Scope::validate`，
    /// 这里只管跨对象的一致性。
    pub fn check(&self) -> Result<()> {
        // 监听器可以为空，但仅当也没有作用域时 —— 那是"服务先起来、
        // 网卡和地址池都等界面上选"的形态（--serve-empty）。
        // 有作用域却没有监听器则是真的配错了：收得到请求也发不出应答。
        if self.listeners.is_empty() && !self.scopes.is_empty() {
            bail!("配了作用域却没有监听器 —— 收得到请求也发不出应答");
        }
        // 作用域可以为空 —— 桌面端/界面优先的用法是先把服务起起来，
        // 再在界面上建作用域。零作用域时不应答任何请求（NoMatchingScope），
        // 这是安全的：宁可不发地址，也不能乱发。

        let mut problems = Vec::new();

        let mut listener_ips = HashSet::new();
        for l in &self.listeners {
            if !listener_ips.insert(l.server_ip) {
                problems.push(format!("监听地址 {} 重复", l.server_ip));
            }
        }
        let mut scope_ids = HashSet::new();
        for s in &self.scopes {
            if !scope_ids.insert(s.id) {
                problems.push(format!("作用域 ID {} 重复", s.id));
            }
            for e in s.validate() {
                problems.push(format!("作用域 {}（{}）: {e}", s.name, s.id));
            }
            // 引导参数是界面上唯一能填自由文本的地方，URL 写错了固件不会
            // 报错、只会什么都不做。手写 --config 同样要过这一关。
            for e in s.boot_problems() {
                problems.push(format!("作用域 {}（{}）: {e}", s.name, s.id));
            }
        }

        // 每个作用域都该有一个本机地址落在它的网段里，否则收到请求也发不出应答。
        //
        // 例外是经中继服务的网段：本机在它上面本来就没有地址，应答单播回
        // giaddr 由中继放回线上。所以这类作用域必须显式标 viaRelay ——
        // 不能一刀切放开，否则"配漏了监听器"这个最常见的配置错误就没人拦了。
        for s in &self.scopes {
            if s.via_relay {
                continue;
            }
            if !self.listeners.iter().any(|l| s.contains(l.server_ip)) {
                problems.push(format!(
                    "作用域 {}（{}/{}）没有对应的监听器 —— \
                     需要一个 server_ip 落在这个网段内；\
                     如果这个网段是经 DHCP 中继服务的，请标上 viaRelay",
                    s.name, s.subnet, s.prefix
                ));
            }
        }

        // 监听地址是 DHCP server identifier，绝不能同时出现在可分配池或静态保留中。
        // 否则客户端拿到它后会触发 ARP 冲突，Windows 会把本机地址标成
        // Duplicate，服务端随即失去正常通信能力。
        for l in &self.listeners {
            for s in self
                .scopes
                .iter()
                .filter(|s| !s.via_relay && s.contains(l.server_ip))
            {
                let in_pool = s.pools.iter().any(|r| r.contains(l.server_ip));
                let excluded = s.exclusions.iter().any(|r| r.contains(l.server_ip));
                if in_pool && !excluded {
                    problems.push(format!(
                        "作用域 {} 的地址池包含监听地址 {} —— 请把它排除或改用其他地址池",
                        s.name, l.server_ip
                    ));
                }
                if s.is_reserved_ip(l.server_ip) {
                    problems.push(format!(
                        "作用域 {} 的静态保留不能使用服务端监听地址 {}",
                        s.name, l.server_ip
                    ));
                }
            }
        }

        for (i, scope) in self.scopes.iter().enumerate() {
            if let Some(error) = scope_conflict(scope, self.scopes[..i].iter(), &self.listeners) {
                problems.push(error);
            }
        }

        if self.discovery.mode == DiscoveryMode::Periodic
            && !(5 * 60..=24 * 60 * 60).contains(&self.discovery.interval_secs)
        {
            problems.push("周期扫描间隔必须在 5 分钟到 24 小时之间".into());
        }

        let mut scope6_ids = HashSet::new();
        for s6 in &self.scopes6 {
            if !scope6_ids.insert(s6.id) {
                problems.push(format!("DHCPv6 作用域 ID {} 重复", s6.id));
            }
            for e in s6.validate() {
                problems.push(format!("DHCPv6 作用域 {}（{}）: {e}", s6.name, s6.id));
            }
        }

        if let Some(ddns) = &self.ddns {
            problems.extend(ddns.validate());
        }
        for wh in &self.webhooks {
            problems.extend(wh.validate());
        }

        if !problems.is_empty() {
            bail!("配置有问题：\n  - {}", problems.join("\n  - "));
        }
        Ok(())
    }

    /// 从命令行参数拼一个单网段配置 —— 临时起一个 DHCP 时不必写配置文件。
    pub fn from_quick(o: Quick) -> Result<Self> {
        if o.prefix == 0 || o.prefix > 32 {
            bail!("前缀长度必须在 1-32 之间，收到 {}", o.prefix);
        }
        let mask = u32::MAX.checked_shl(32 - u32::from(o.prefix)).unwrap_or(0);
        // 没给本机地址就整个空着起 —— 网卡和地址池都在界面上选
        let Some(server_ip) = o.server_ip else {
            let cfg = Self {
                listeners: Vec::new(),
                scopes: Vec::new(),
                discovery: DiscoverySettings::default(),
                ..Self::default()
            };
            cfg.check()?;
            return Ok(cfg);
        };
        let subnet = Ipv4Addr::from(u32::from(server_ip) & mask);

        let mut scope = Scope::new(1, "quick", subnet, o.prefix);
        scope.pools = o.pool.into_iter().collect();
        scope.router = o.router;
        scope.dns = o.dns;
        scope.lease_secs = o.lease_secs;
        scope.reservations = o.reservations;
        scope.boot = o.boot;
        scope.extra_options = o.extra_options;
        // 临时场景通常希望地址尽快回收
        scope.offer_secs = 30.min(o.lease_secs);

        let cfg = Self {
            listeners: vec![Listener {
                server_ip,
                iface: o.iface,
            }],
            // 没给地址池就不建作用域 —— 监听器照常起，等界面上建
            scopes: if scope.pools.is_empty() {
                Vec::new()
            } else {
                vec![scope]
            },
            discovery: DiscoverySettings::default(),
            ..Self::default()
        };
        cfg.check()?;
        Ok(cfg)
    }
}

/// 不写配置文件时，用命令行参数直接描述一个单网段。
#[derive(Debug)]
pub struct Quick {
    /// 本机在该网段上的地址，子网由它和前缀推出。
    /// None 表示先不建监听器（`--serve-empty`），等界面上选网卡。
    pub server_ip: Option<Ipv4Addr>,
    pub prefix: u8,
    pub pool: Option<Range>,
    pub router: Option<Ipv4Addr>,
    pub dns: Vec<Ipv4Addr>,
    pub lease_secs: u32,
    pub iface: Option<String>,
    pub reservations: Vec<Reservation>,
    /// PXE / UEFI HTTP Boot 参数。不给的话不下发引导选项。
    pub boot: Option<lessor_core::BootConfig>,
    /// 额外的原始 DHCP 选项，本结构没有专门字段的都走这里。
    pub extra_options: Vec<(u8, Vec<u8>)>,
}

/// 命令行里 `192.168.88.10-192.168.88.20` 形式的区间。
pub fn parse_range(s: &str) -> Result<Range> {
    let (a, b) = s
        .split_once('-')
        .with_context(|| format!("地址区间要写成 起始-结束，收到的是 {s}"))?;
    let start: Ipv4Addr = a
        .trim()
        .parse()
        .with_context(|| format!("起始地址 {a} 不合法"))?;
    let end: Ipv4Addr = b
        .trim()
        .parse()
        .with_context(|| format!("结束地址 {b} 不合法"))?;
    Range::new(start, end).with_context(|| format!("起始地址不能大于结束地址：{s}"))
}

/// 命令行里的原始选项，形如 `43=060108ff`（编号=十六进制值）。
///
/// 有它就不用为每个冷门选项加一个参数 —— DHCP 选项有一百多个，
/// 专门字段只覆盖常用的那些。
pub fn parse_option(s: &str) -> Result<(u8, Vec<u8>)> {
    let (code, hex) = s
        .split_once('=')
        .with_context(|| format!("选项格式应为 编号=十六进制，收到 {s}"))?;
    let code: u8 = code
        .trim()
        .parse()
        .with_context(|| format!("选项编号 {code} 不合法（0-255）"))?;
    let hex: String = hex.chars().filter(|c| !c.is_whitespace()).collect();
    if !hex.len().is_multiple_of(2) {
        bail!("选项 {code} 的十六进制值长度必须是偶数：{hex}");
    }
    let bytes = crate::capture::from_hex(&hex)
        .with_context(|| format!("选项 {code} 的值不是合法十六进制：{hex}"))?;
    Ok((code, bytes))
}

/// 让 `Reservation` 能从 `客户端标识=IP` 或 `客户端标识=IP=主机名` 解析
/// （客户端标识支持 MAC、`id:<hex>`、`circuit:<文本|0xhex>`、`remote:<文本|0xhex>`）。
pub fn parse_reservation(s: &str) -> Result<Reservation> {
    let mut parts = s.split('=');
    let client = parts
        .next()
        .with_context(|| format!("保留项格式应为 客户端标识=IP[=主机名]，收到 {s}"))?;
    let ip = parts
        .next()
        .with_context(|| format!("保留项缺少 IP：{s}"))?;
    let hostname = parts
        .next()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_owned);
    if parts.next().is_some() {
        bail!("保留项格式应为 客户端标识=IP[=主机名]，包含多余的 '='：{s}");
    }
    Ok(Reservation {
        client: client.trim().parse()?,
        ip: ip
            .trim()
            .parse()
            .with_context(|| format!("IP {ip} 不合法"))?,
        hostname,
        boot: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(a: u8, b: u8, c: u8, d: u8) -> Ipv4Addr {
        Ipv4Addr::new(a, b, c, d)
    }

    fn quick() -> Config {
        Config::from_quick(Quick {
            server_ip: Some(ip(192, 168, 88, 1)),
            prefix: 24,
            pool: Range::new(ip(192, 168, 88, 10), ip(192, 168, 88, 20)),
            router: None,
            dns: vec![],
            lease_secs: 3600,
            iface: None,
            reservations: vec![],
            boot: None,
            extra_options: vec![],
        })
        .unwrap()
    }

    #[test]
    fn quick_config_derives_the_subnet_from_the_server_address() {
        let c = quick();
        assert_eq!(c.scopes[0].subnet, ip(192, 168, 88, 0));
        assert_eq!(c.scopes[0].prefix, 24);
        assert_eq!(c.listeners[0].server_ip, ip(192, 168, 88, 1));
    }

    #[test]
    fn duplicate_listener_and_scope_keys_are_rejected() {
        let mut cfg = quick();
        cfg.listeners.push(cfg.listeners[0].clone());
        let mut relay = Scope::new(cfg.scopes[0].id.0, "relay", ip(10, 2, 0, 0), 24);
        relay.via_relay = true;
        relay
            .pools
            .push(Range::new(ip(10, 2, 0, 10), ip(10, 2, 0, 20)).unwrap());
        cfg.scopes.push(relay);
        let error = cfg.check().unwrap_err().to_string();
        assert!(error.contains("监听地址") && error.contains("作用域 ID"));
    }

    #[test]
    fn linux_listener_requires_unique_or_explicit_address_owner() {
        let addr = ip(192, 0, 2, 1);
        let iface = |name: &str| lessor_net::Interface {
            name: name.into(),
            index: None,
            mac: None,
            ipv4: vec![lessor_net::Ipv4Cidr { addr, prefix: 24 }],
            is_loopback: false,
            has_address: true,
            link_state: lessor_net::LinkState::Up,
        };
        let mut listener = Listener {
            server_ip: addr,
            iface: None,
        };
        let ifaces = [iface("eth0"), iface("eth1")];
        assert_eq!(listener.owning_interface(&ifaces[..1]).unwrap(), "eth0");
        assert!(listener.owning_interface(&[]).is_err());
        assert!(listener.owning_interface(&ifaces).is_err());
        listener.iface = Some("eth1".into());
        assert_eq!(listener.owning_interface(&ifaces).unwrap(), "eth1");
        assert!(listener.owning_interface(&ifaces[..1]).is_err());
    }

    #[test]
    fn overlapping_remote_relay_cidrs_are_rejected_regardless_of_order() {
        let mut c = quick();
        let mut relay = Scope::new(2, "site", ip(10, 20, 0, 0), 16);
        relay.via_relay = true;
        relay.pools = vec![Range::new(ip(10, 20, 0, 10), ip(10, 20, 0, 20)).unwrap()];
        let mut rack = Scope::new(3, "rack", ip(10, 20, 1, 0), 24);
        rack.via_relay = true;
        rack.pools = vec![Range::new(ip(10, 20, 1, 10), ip(10, 20, 1, 20)).unwrap()];
        c.scopes.extend([relay, rack]);
        assert!(c.check().unwrap_err().to_string().contains("网段重叠"));
        c.scopes.reverse();
        assert!(c.check().unwrap_err().to_string().contains("网段重叠"));
        c.scopes[0].enabled = false;
        c.check().unwrap();
    }

    #[test]
    fn a_scope_without_a_listener_is_rejected() {
        let mut c = quick();
        c.listeners[0].server_ip = ip(10, 0, 0, 1);
        let err = c.check().unwrap_err().to_string();
        assert!(err.contains("没有对应的监听器"), "实际: {err}");
        // 报错要顺带指出中继这条路，否则跨网段部署的人会卡在这里
        assert!(err.contains("viaRelay"), "实际: {err}");
    }

    #[test]
    fn a_relayed_scope_may_have_no_listener_of_its_own() {
        // 经中继服务的网段，本机在它上面本来就没有地址 —— 那不是配漏了。
        // 标了 viaRelay 就该放行，否则跨网段根本配不出来。
        let mut c = quick();
        let mut relayed = lessor_core::Scope::new(2, "branch", ip(10, 20, 30, 0), 24);
        relayed.pools = vec![Range::new(ip(10, 20, 30, 100), ip(10, 20, 30, 200)).unwrap()];
        relayed.via_relay = true;
        c.scopes.push(relayed);
        assert!(c.check().is_ok(), "{:?}", c.check().unwrap_err());
    }

    #[test]
    fn a_relayed_scope_still_needs_someone_to_receive_packets() {
        // viaRelay 免掉的是"本网段要有监听器"，不是"一个监听器都不用有" ——
        // 中继会把报文单播到我们某个监听器上，没有监听器就谁也收不到。
        // 这条由既有的"配了作用域却没有监听器"兜住，这里钉住 viaRelay
        // 没有把它一并绕过去。
        let mut c = quick();
        c.scopes[0].via_relay = true;
        c.listeners.clear();
        let err = c.check().unwrap_err().to_string();
        assert!(err.contains("没有监听器"), "实际: {err}");
    }

    #[test]
    fn overlapping_scopes_on_one_listener_are_rejected() {
        let mut c = quick();
        let mut dup = c.scopes[0].clone();
        dup.id = lessor_core::ScopeId(2);
        dup.name = "另一个".into();
        c.scopes.push(dup);
        let err = c.check().unwrap_err().to_string();
        assert!(err.contains("网段重叠"), "实际: {err}");
    }

    #[test]
    fn scope_validation_errors_surface_in_check() {
        let mut c = quick();
        c.scopes[0].router = Some(ip(10, 9, 9, 1)); // 网关不在子网内
        let err = c.check().unwrap_err().to_string();
        assert!(err.contains("网关"), "实际: {err}");
    }

    #[test]
    fn range_parses_and_rejects_inverted() {
        let r = parse_range("192.168.88.10-192.168.88.20").unwrap();
        assert_eq!(r.start, ip(192, 168, 88, 10));
        assert_eq!(r.end, ip(192, 168, 88, 20));
        assert!(parse_range("192.168.88.20-192.168.88.10").is_err());
        assert!(parse_range("192.168.88.10").is_err());
    }

    #[test]
    fn option_parses_from_hex() {
        assert_eq!(
            parse_option("43=060108ff").unwrap(),
            (43, vec![0x06, 0x01, 0x08, 0xff])
        );
        assert_eq!(parse_option("252=").unwrap(), (252, vec![]));
        assert!(parse_option("43=abc").is_err(), "奇数长度应拒绝");
        assert!(parse_option("999=ff").is_err(), "编号超出 u8 应拒绝");
        assert!(parse_option("43=zz").is_err(), "非十六进制应拒绝");
        assert!(parse_option("43").is_err(), "缺少等号应拒绝");
    }

    #[test]
    fn reservation_parses_with_and_without_hostname() {
        let r = parse_reservation("ac:1f:6b:8e:00:01=192.168.88.50").unwrap();
        assert_eq!(r.ip, ip(192, 168, 88, 50));
        assert!(r.hostname.is_none());

        let r = parse_reservation("ac1f6b8e0001=192.168.88.51=bmc-01").unwrap();
        assert_eq!(r.hostname.as_deref(), Some("bmc-01"));

        let r_circ = parse_reservation("circuit:Ethernet1/17=192.168.88.52=rack1-u17").unwrap();
        assert_eq!(
            r_circ.client,
            lessor_core::ClientId::CircuitId(b"Ethernet1/17".to_vec())
        );
        assert_eq!(r_circ.ip, ip(192, 168, 88, 52));
        assert_eq!(r_circ.hostname.as_deref(), Some("rack1-u17"));

        let r_rem = parse_reservation("remote:0x001b21=192.168.88.53").unwrap();
        assert_eq!(
            r_rem.client,
            lessor_core::ClientId::RemoteId(vec![0x00, 0x1b, 0x21])
        );
        assert_eq!(r_rem.ip, ip(192, 168, 88, 53));
    }

    #[test]
    fn config_roundtrips_through_json() {
        let c = quick();
        let j = serde_json::to_string_pretty(&c).unwrap();
        let back: Config = serde_json::from_str(&j).unwrap();
        assert!(back.check().is_ok());
        assert_eq!(back.scopes[0].subnet, c.scopes[0].subnet);
    }

    /// `--serve-empty` 的形态：没有地址池时不建作用域，但监听器照常起。
    ///
    /// 这是"双击直接进界面"的前提 —— 服务先跑起来，作用域在界面上建。
    /// 零作用域时不应答任何请求（NoMatchingScope），所以是安全的。
    #[test]
    fn quick_without_pool_yields_a_listener_and_no_scope() {
        let c = Config::from_quick(Quick {
            server_ip: Some(ip(192, 168, 88, 1)),
            prefix: 24,
            pool: None,
            router: None,
            dns: Vec::new(),
            lease_secs: 3600,
            iface: None,
            reservations: Vec::new(),
            boot: None,
            extra_options: Vec::new(),
        })
        .expect("没有地址池也应当能起服务");

        assert!(c.scopes.is_empty(), "没给池就不该凭空造一个作用域");
        assert_eq!(
            c.listeners.len(),
            1,
            "监听器照常起，否则界面建完作用域也没人收包"
        );
    }

    /// 空作用域的配置必须能过自检 —— 否则 `--serve-empty` 起不来。
    #[test]
    fn empty_scopes_pass_the_check() {
        let c = Config {
            listeners: vec![Listener {
                server_ip: ip(192, 168, 88, 1),
                iface: None,
            }],
            scopes: Vec::new(),
            discovery: DiscoverySettings::default(),
            ..Config::default()
        };
        assert!(c.check().is_ok(), "零作用域是合法状态，不是配置错误");
    }

    #[test]
    fn reservation_on_listener_ip_is_rejected_while_out_of_pool_host_is_allowed() {
        let mut c = quick();
        c.scopes[0].reservations.push(Reservation {
            client: lessor_core::ClientId::Mac(lessor_core::MacAddr([1; 6])),
            ip: ip(192, 168, 88, 50), // 池 .10-.20 之外
            hostname: None,
            boot: None,
        });
        assert!(c.check().is_ok());

        c.scopes[0].reservations.push(Reservation {
            client: lessor_core::ClientId::Mac(lessor_core::MacAddr([2; 6])),
            ip: ip(192, 168, 88, 1), // listener server_ip
            hostname: None,
            boot: None,
        });
        let err = c.check().unwrap_err().to_string();
        assert!(err.contains("监听地址"), "实际: {err}");
    }

    #[test]
    fn parse_option_rejects_non_ascii_without_panicking_and_check_validates_discovery_interval() {
        assert!(parse_option("43=中文").is_err());
        assert!(parse_reservation("aa:bb:cc:dd:ee:ff=192.168.88.10=host=extra").is_err());
        let empty_host = parse_reservation("aa:bb:cc:dd:ee:ff=192.168.88.10=").unwrap();
        assert_eq!(empty_host.hostname, None);

        let mut c = quick();
        c.discovery.mode = DiscoveryMode::Periodic;
        c.discovery.interval_secs = 10;
        assert!(c.check().is_err());

        // prefix=0 与 >32 在 from_quick 中均应拒绝
        assert!(
            Config::from_quick(Quick {
                server_ip: Some(ip(192, 168, 88, 1)),
                prefix: 0,
                pool: None,
                router: None,
                dns: vec![],
                lease_secs: 3600,
                iface: None,
                reservations: vec![],
                boot: None,
                extra_options: vec![],
            })
            .is_err()
        );
    }
}
