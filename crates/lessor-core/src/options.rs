//! 作用域可下发的进阶 DHCPv4 选项：NTP（option 42）、DNS 搜索域（option 119）、
//! 无类静态路由（option 121）与运维自定义选项。
//!
//! 这里只做两件事：**校验**与**按 RFC 精确编码成线上字节**。编码结果由
//! `server.rs` 原样放进 OFFER / ACK（以及 INFORM 的 ACK），不经过 dhcproto 的
//! 类型化选项 —— 线上字节完全由本模块决定，测试可以逐字节钉死。
//!
//! 单个 DHCP 选项的长度字段只有 1 字节（RFC 2132 §2），这里不做 RFC 3396 的
//! 长选项拆分：编码超过 255 字节的配置在校验阶段就拒绝，而不是在线上被截断。

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

/// RFC 2132 §8.3 —— NTP 服务器列表。
pub const OPT_NTP_SERVERS: u8 = 42;
/// RFC 3397 —— DNS 搜索域列表。
pub const OPT_DOMAIN_SEARCH: u8 = 119;
/// RFC 3442 —— 无类静态路由。
pub const OPT_CLASSLESS_STATIC_ROUTE: u8 = 121;

/// 单个选项的最大载荷长度。
pub const MAX_OPTION_LEN: usize = 255;

/// 不允许出现在 `customOptions` 里的选项编号。
///
/// 这些要么是协议的骨架（Pad / End / 报文类型 / 服务器标识 / 选项重载），
/// 要么由服务端按租约状态机动态生成（请求地址 / 租期 / T1 / T2），要么是
/// 客户端才该发的（参数请求列表 / 客户端标识），要么必须原样回带（option 82）。
/// 让人在配置里覆盖它们，轻则客户端拿到自相矛盾的租期，重则报文解析错位。
pub const RESERVED_CUSTOM_OPTION_CODES: &[u8] = &[
    0,   // Pad
    50,  // Requested IP Address
    51,  // IP Address Lease Time
    52,  // Option Overload —— 改变 sname/file 字段的解析方式
    53,  // DHCP Message Type
    54,  // Server Identifier
    55,  // Parameter Request List
    58,  // Renewal (T1) Time
    59,  // Rebinding (T2) Time
    61,  // Client Identifier
    82,  // Relay Agent Information —— 只能原样回带
    255, // End
];

/// RFC 3442 的一条无类静态路由：`destination/prefix via gateway`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StaticRoute {
    pub destination: Ipv4Addr,
    pub prefix: u8,
    /// `0.0.0.0` 表示目的网段与客户端同链路（RFC 3442 允许，主流客户端按直连处理）。
    pub gateway: Ipv4Addr,
}

impl StaticRoute {
    /// 默认路由 `0.0.0.0/0 via gateway`。
    pub fn default_via(gateway: Ipv4Addr) -> Self {
        Self {
            destination: Ipv4Addr::UNSPECIFIED,
            prefix: 0,
            gateway,
        }
    }

    fn mask(prefix: u8) -> u32 {
        if prefix == 0 {
            0
        } else {
            u32::MAX << (32 - u32::from(prefix.min(32)))
        }
    }

    /// 这条路由本身的硬错误。主机位不为零直接拒绝而不是悄悄截掉 ——
    /// `10.1.2.3/16` 多半是把地址和网段写混了，静默改成 `10.1.0.0/16`
    /// 会让人以为配的就是自己写的那条。
    pub fn problem(&self) -> Option<String> {
        if self.prefix > 32 {
            return Some(format!(
                "{}/{} 的前缀长度必须在 0-32 之间",
                self.destination, self.prefix
            ));
        }
        let dest = u32::from(self.destination);
        let masked = dest & Self::mask(self.prefix);
        if masked != dest {
            return Some(format!(
                "{}/{} 的主机位不为零（网段地址应为 {}/{}）",
                self.destination,
                self.prefix,
                Ipv4Addr::from(masked),
                self.prefix
            ));
        }
        if self.gateway.is_broadcast() || self.gateway.is_multicast() {
            return Some(format!(
                "{}/{} 的网关 {} 不能是广播或组播地址",
                self.destination, self.prefix, self.gateway
            ));
        }
        None
    }

    /// RFC 3442 §3 的线上编码：`prefix`、目的网段的有效字节（`ceil(prefix/8)` 个）、
    /// 网关 4 字节。例如 `10.17.0.0/16 via 10.0.0.1` → `10 0a 11 0a 00 00 01`。
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        let significant = usize::from(self.prefix.min(32)).div_ceil(8);
        out.push(self.prefix);
        out.extend_from_slice(&self.destination.octets()[..significant]);
        out.extend_from_slice(&self.gateway.octets());
    }
}

impl std::fmt::Display for StaticRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}/{} via {}",
            self.destination, self.prefix, self.gateway
        )
    }
}

/// 自定义选项值的解释方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CustomOptionKind {
    /// 原始字节，十六进制书写；允许 `0x` 前缀与 `:` / `-` / 空白分隔，可以为空（零长度选项）
    Hex,
    /// UTF-8 文本，原样作为字节下发
    String,
    /// 单个 IPv4 地址（4 字节）
    Ip,
    /// 逗号或空白分隔的 IPv4 地址列表（每个 4 字节）
    Ips,
    /// 1 字节无符号整数（十进制或 `0x` 十六进制）
    U8,
    /// 2 字节无符号整数，网络字节序
    U16,
    /// 4 字节无符号整数，网络字节序
    U32,
}

/// 运维自定义的 DHCPv4 选项：本结构体没有专门字段的选项都走这里。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomOption {
    pub code: u8,
    pub kind: CustomOptionKind,
    pub value: String,
}

impl CustomOption {
    /// 编号是否被保留（见 [`RESERVED_CUSTOM_OPTION_CODES`]）。
    pub fn is_reserved_code(code: u8) -> bool {
        RESERVED_CUSTOM_OPTION_CODES.contains(&code)
    }

    /// 按 `kind` 把 `value` 编码成线上字节；不合法时给出可直接展示的原因。
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        let bytes = match self.kind {
            CustomOptionKind::Hex => parse_hex_value(&self.value)?,
            CustomOptionKind::String => {
                if self.value.is_empty() {
                    return Err("string 类型的值不能为空".into());
                }
                self.value.as_bytes().to_vec()
            }
            CustomOptionKind::Ip => {
                let ip: Ipv4Addr = self
                    .value
                    .trim()
                    .parse()
                    .map_err(|_| format!("{:?} 不是合法的 IPv4 地址", self.value))?;
                ip.octets().to_vec()
            }
            CustomOptionKind::Ips => {
                let mut out = Vec::new();
                for part in self
                    .value
                    .split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|p| !p.is_empty())
                {
                    let ip: Ipv4Addr = part
                        .parse()
                        .map_err(|_| format!("{part:?} 不是合法的 IPv4 地址"))?;
                    out.extend_from_slice(&ip.octets());
                }
                if out.is_empty() {
                    return Err("ips 类型至少需要一个 IPv4 地址".into());
                }
                out
            }
            CustomOptionKind::U8 => {
                let n = parse_uint(&self.value, u64::from(u8::MAX), "u8")?;
                vec![n as u8]
            }
            CustomOptionKind::U16 => {
                let n = parse_uint(&self.value, u64::from(u16::MAX), "u16")?;
                (n as u16).to_be_bytes().to_vec()
            }
            CustomOptionKind::U32 => {
                let n = parse_uint(&self.value, u64::from(u32::MAX), "u32")?;
                (n as u32).to_be_bytes().to_vec()
            }
        };
        if bytes.len() > MAX_OPTION_LEN {
            return Err(format!(
                "编码后 {} 字节，超过单个 DHCP 选项 {MAX_OPTION_LEN} 字节上限",
                bytes.len()
            ));
        }
        Ok(bytes)
    }
}

fn parse_hex_value(raw: &str) -> Result<Vec<u8>, String> {
    let trimmed = raw.trim();
    let body = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    let digits: Vec<u8> = body
        .bytes()
        .filter(|b| !(b.is_ascii_whitespace() || *b == b':' || *b == b'-'))
        .collect();
    if !digits.len().is_multiple_of(2) {
        return Err(format!("十六进制值 {raw:?} 的位数必须是偶数"));
    }
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let hi = (pair[0] as char).to_digit(16);
            let lo = (pair[1] as char).to_digit(16);
            match (hi, lo) {
                (Some(h), Some(l)) => Ok(((h << 4) | l) as u8),
                _ => Err(format!("十六进制值 {raw:?} 含有非法字符")),
            }
        })
        .collect()
}

fn parse_uint(raw: &str, max: u64, kind: &str) -> Result<u64, String> {
    let s = raw.trim();
    let parsed = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => s.parse::<u64>(),
    };
    match parsed {
        Ok(n) if n <= max => Ok(n),
        Ok(_) => Err(format!("{raw:?} 超出 {kind} 的取值范围 0-{max}")),
        Err(_) => Err(format!("{raw:?} 不是合法的 {kind} 整数")),
    }
}

/// option 42：地址依次拼接，每个 4 字节（RFC 2132 §8.3，最少 1 个）。
pub fn encode_ntp_servers(servers: &[Ipv4Addr]) -> Result<Vec<u8>, String> {
    if servers.is_empty() {
        return Err("至少需要一个地址".into());
    }
    let mut out = Vec::with_capacity(servers.len() * 4);
    for s in servers {
        if s.is_unspecified() || s.is_broadcast() {
            return Err(format!("{s} 不是可用的服务器地址"));
        }
        out.extend_from_slice(&s.octets());
    }
    if out.len() > MAX_OPTION_LEN {
        return Err(format!(
            "最多 {} 个地址（编码后不能超过 {MAX_OPTION_LEN} 字节）",
            MAX_OPTION_LEN / 4
        ));
    }
    Ok(out)
}

/// 校验一个域名并编码成 DNS 线上格式（RFC 1035 §3.1）：逐个 label 写
/// `长度 + 字节`，最后以 `0x00`（根）结束。末尾一个 `.` 视为绝对域名的写法，允许。
///
/// 只接受 LDH 规则（字母、数字、连字符，label 不以连字符开头或结尾）——
/// 搜索域会被客户端拼到主机名后面去解析，写错了的现象是\"短名解析不出来\"，
/// 现场很难联想到是 DHCP 下发的搜索域有问题。
pub fn encode_dns_name(name: &str) -> Result<Vec<u8>, String> {
    let trimmed = name.trim();
    let body = trimmed.strip_suffix('.').unwrap_or(trimmed);
    if body.is_empty() {
        return Err(format!("{name:?} 不是合法的域名：不能为空"));
    }
    if body.len() > 253 {
        return Err(format!("{name:?} 不是合法的域名：总长度超过 253 字符"));
    }
    let mut out = Vec::with_capacity(body.len() + 2);
    for label in body.split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > 63 {
            return Err(format!("{name:?} 不是合法的域名：每一段长度须在 1-63 之间"));
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
            || bytes[0] == b'-'
            || bytes[bytes.len() - 1] == b'-'
        {
            return Err(format!(
                "{name:?} 不是合法的域名：只能包含字母、数字和连字符，且不能以连字符开头或结尾"
            ));
        }
        out.push(bytes.len() as u8);
        out.extend_from_slice(bytes);
    }
    out.push(0);
    Ok(out)
}

/// option 119（RFC 3397）：每个域名按 DNS 线上格式依次拼接、各自以 `0x00` 结尾。
///
/// RFC 3397 允许 RFC 1035 的压缩指针，但不要求；不压缩的编码对所有客户端都
/// 合法，也更容易逐字节核对。重复的搜索域（忽略大小写）直接拒绝。
pub fn encode_domain_search(domains: &[String]) -> Result<Vec<u8>, String> {
    if domains.is_empty() {
        return Err("至少需要一个域名".into());
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for d in domains {
        let encoded = encode_dns_name(d)?;
        let key = d.trim().trim_end_matches('.').to_ascii_lowercase();
        if !seen.insert(key) {
            return Err(format!("{d:?} 重复"));
        }
        out.extend_from_slice(&encoded);
    }
    if out.len() > MAX_OPTION_LEN {
        return Err(format!(
            "编码后 {} 字节，超过单个 DHCP 选项 {MAX_OPTION_LEN} 字节上限",
            out.len()
        ));
    }
    Ok(out)
}

/// option 121（RFC 3442）：每条路由按 [`StaticRoute::encode_into`] 依次拼接。
pub fn encode_classless_routes(routes: &[StaticRoute]) -> Result<Vec<u8>, String> {
    if routes.is_empty() {
        return Err("至少需要一条路由".into());
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for r in routes {
        if let Some(p) = r.problem() {
            return Err(p);
        }
        if !seen.insert((r.destination, r.prefix)) {
            return Err(format!("目的网段 {}/{} 重复", r.destination, r.prefix));
        }
        r.encode_into(&mut out);
    }
    if out.len() > MAX_OPTION_LEN {
        return Err(format!(
            "编码后 {} 字节，超过单个 DHCP 选项 {MAX_OPTION_LEN} 字节上限",
            out.len()
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(a: u8, b: u8, c: u8, d: u8) -> Ipv4Addr {
        Ipv4Addr::new(a, b, c, d)
    }

    #[test]
    fn rfc2132_option42_is_concatenated_addresses() {
        assert_eq!(
            encode_ntp_servers(&[ip(192, 168, 88, 1), ip(10, 0, 0, 123)]).unwrap(),
            vec![192, 168, 88, 1, 10, 0, 0, 123]
        );
        assert!(encode_ntp_servers(&[]).is_err());
        assert!(encode_ntp_servers(&[Ipv4Addr::UNSPECIFIED]).is_err());
        assert!(encode_ntp_servers(&[Ipv4Addr::BROADCAST]).is_err());
        assert!(encode_ntp_servers(&vec![ip(10, 0, 0, 1); 63]).is_ok());
        assert!(encode_ntp_servers(&vec![ip(10, 0, 0, 1); 64]).is_err());
    }

    #[test]
    fn rfc3397_option119_matches_the_rfc_example_without_compression() {
        // RFC 3397 §3 的例子：eng.apple.com. 与 marketing.apple.com.（这里不压缩）
        let wire =
            encode_domain_search(&["eng.apple.com".into(), "marketing.apple.com.".into()]).unwrap();
        let mut want = vec![3];
        want.extend_from_slice(b"eng");
        want.push(5);
        want.extend_from_slice(b"apple");
        want.push(3);
        want.extend_from_slice(b"com");
        want.push(0);
        want.push(9);
        want.extend_from_slice(b"marketing");
        want.push(5);
        want.extend_from_slice(b"apple");
        want.push(3);
        want.extend_from_slice(b"com");
        want.push(0);
        assert_eq!(wire, want);
        assert_eq!(
            encode_dns_name("lab.local").unwrap(),
            [&[3u8][..], b"lab", &[5], b"local", &[0]].concat()
        );
    }

    #[test]
    fn option119_rejects_invalid_names_duplicates_and_overflow() {
        for bad in [
            "",
            ".",
            "a..b",
            "-lead.example",
            "trail-.example",
            "under_score.example",
            "空格.example",
            "has space.example",
        ] {
            assert!(encode_dns_name(bad).is_err(), "应当拒绝 {bad:?}");
        }
        assert!(encode_dns_name(&format!("{}.com", "a".repeat(64))).is_err());
        assert!(encode_dns_name(&format!("{}.com", "a".repeat(63))).is_ok());
        assert!(
            encode_domain_search(&["Lab.Example".into(), "lab.example.".into()]).is_err(),
            "忽略大小写与末尾点后重复"
        );
        let many: Vec<String> = (0..20).map(|i| format!("zone{i:02}.example.net")).collect();
        assert!(
            encode_domain_search(&many)
                .unwrap_err()
                .contains("255 字节上限")
        );
    }

    #[test]
    fn rfc3442_option121_uses_significant_octets_only() {
        let routes = [
            // RFC 3442 §3 表中的例子
            StaticRoute {
                destination: ip(0, 0, 0, 0),
                prefix: 0,
                gateway: ip(10, 0, 0, 1),
            },
            StaticRoute {
                destination: ip(10, 0, 0, 0),
                prefix: 8,
                gateway: ip(10, 0, 0, 2),
            },
            StaticRoute {
                destination: ip(10, 17, 0, 0),
                prefix: 16,
                gateway: ip(10, 0, 0, 3),
            },
            StaticRoute {
                destination: ip(10, 27, 129, 0),
                prefix: 24,
                gateway: ip(10, 0, 0, 4),
            },
            StaticRoute {
                destination: ip(10, 229, 0, 128),
                prefix: 25,
                gateway: ip(10, 0, 0, 5),
            },
            StaticRoute {
                destination: ip(10, 198, 122, 47),
                prefix: 32,
                gateway: ip(10, 0, 0, 6),
            },
        ];
        assert_eq!(
            encode_classless_routes(&routes).unwrap(),
            vec![
                0, 10, 0, 0, 1, //
                8, 10, 10, 0, 0, 2, //
                16, 10, 17, 10, 0, 0, 3, //
                24, 10, 27, 129, 10, 0, 0, 4, //
                25, 10, 229, 0, 128, 10, 0, 0, 5, //
                32, 10, 198, 122, 47, 10, 0, 0, 6,
            ]
        );
    }

    #[test]
    fn option121_rejects_host_bits_bad_prefix_and_duplicates() {
        let host_bits = StaticRoute {
            destination: ip(10, 1, 2, 3),
            prefix: 16,
            gateway: ip(10, 0, 0, 1),
        };
        assert!(host_bits.problem().unwrap().contains("10.1.0.0/16"));
        let bad_prefix = StaticRoute {
            destination: ip(10, 0, 0, 0),
            prefix: 33,
            gateway: ip(10, 0, 0, 1),
        };
        assert!(bad_prefix.problem().is_some());
        let bcast_gw = StaticRoute {
            destination: ip(10, 0, 0, 0),
            prefix: 8,
            gateway: Ipv4Addr::BROADCAST,
        };
        assert!(bcast_gw.problem().is_some());
        let ok = StaticRoute {
            destination: ip(10, 0, 0, 0),
            prefix: 8,
            gateway: Ipv4Addr::UNSPECIFIED,
        };
        assert!(ok.problem().is_none(), "0.0.0.0 网关表示同链路");
        assert!(encode_classless_routes(&[ok, ok]).is_err());
        assert!(encode_classless_routes(&[]).is_err());
    }

    fn opt(code: u8, kind: CustomOptionKind, value: &str) -> CustomOption {
        CustomOption {
            code,
            kind,
            value: value.into(),
        }
    }

    #[test]
    fn custom_option_kinds_encode_exact_bytes() {
        use CustomOptionKind::*;
        assert_eq!(
            opt(43, Hex, "0x01:04:c0-a8 58 01").encode().unwrap(),
            vec![1, 4, 0xc0, 0xa8, 0x58, 1]
        );
        assert_eq!(opt(80, Hex, "").encode().unwrap(), Vec::<u8>::new());
        assert_eq!(
            opt(66, String, "tftp.lab").encode().unwrap(),
            b"tftp.lab".to_vec()
        );
        assert_eq!(
            opt(150, Ip, " 10.0.0.9 ").encode().unwrap(),
            vec![10, 0, 0, 9]
        );
        assert_eq!(
            opt(44, Ips, "10.0.0.1, 10.0.0.2 10.0.0.3")
                .encode()
                .unwrap(),
            vec![10, 0, 0, 1, 10, 0, 0, 2, 10, 0, 0, 3]
        );
        assert_eq!(opt(19, U8, "1").encode().unwrap(), vec![1]);
        assert_eq!(opt(26, U16, "1500").encode().unwrap(), vec![0x05, 0xdc]);
        assert_eq!(opt(26, U16, "0x05DC").encode().unwrap(), vec![0x05, 0xdc]);
        assert_eq!(
            opt(2, U32, "4294967295").encode().unwrap(),
            vec![0xff, 0xff, 0xff, 0xff]
        );
    }

    #[test]
    fn custom_option_rejects_bad_values() {
        use CustomOptionKind::*;
        for bad in [
            opt(43, Hex, "abc"),
            opt(43, Hex, "zz"),
            opt(66, String, ""),
            opt(150, Ip, "10.0.0"),
            opt(44, Ips, " , "),
            opt(44, Ips, "10.0.0.1,nope"),
            opt(19, U8, "256"),
            opt(19, U8, "-1"),
            opt(26, U16, "65536"),
            opt(2, U32, "4294967296"),
            opt(2, U32, "ten"),
            opt(224, String, &"x".repeat(256)),
            opt(224, Hex, &"ab".repeat(256)),
        ] {
            assert!(bad.encode().is_err(), "应当拒绝 {bad:?}");
        }
        assert!(opt(224, String, &"x".repeat(255)).encode().is_ok());
    }

    #[test]
    fn reserved_codes_cover_protocol_critical_options() {
        for code in [0u8, 50, 51, 52, 53, 54, 55, 58, 59, 61, 82, 255] {
            assert!(CustomOption::is_reserved_code(code), "{code}");
        }
        for code in [1u8, 3, 6, 15, 42, 43, 66, 67, 119, 121, 150, 224] {
            assert!(!CustomOption::is_reserved_code(code), "{code}");
        }
    }

    #[test]
    fn json_shape_matches_the_api_contract() {
        let route: StaticRoute = serde_json::from_str(
            r#"{"destination":"10.10.0.0","prefix":16,"gateway":"192.168.88.254"}"#,
        )
        .unwrap();
        assert_eq!(route.to_string(), "10.10.0.0/16 via 192.168.88.254");
        let custom: CustomOption =
            serde_json::from_str(r#"{"code":150,"kind":"ips","value":"10.0.0.1,10.0.0.2"}"#)
                .unwrap();
        assert_eq!(custom.kind, CustomOptionKind::Ips);
        assert_eq!(
            serde_json::to_string(&custom).unwrap(),
            r#"{"code":150,"kind":"ips","value":"10.0.0.1,10.0.0.2"}"#
        );
        for kind in ["hex", "string", "ip", "ips", "u8", "u16", "u32"] {
            let j = format!(r#"{{"code":224,"kind":"{kind}","value":"1"}}"#);
            assert!(serde_json::from_str::<CustomOption>(&j).is_ok(), "{kind}");
        }
        assert!(
            serde_json::from_str::<CustomOption>(r#"{"code":224,"kind":"u64","value":"1"}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<CustomOption>(r#"{"code":256,"kind":"u8","value":"1"}"#)
                .is_err()
        );
    }
}
