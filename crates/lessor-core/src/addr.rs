//! 客户端标识与 IPv4 地址区间。

use core::fmt;
use std::net::Ipv4Addr;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// 以太网 MAC 地址。
///
/// 序列化成 `"ac:1f:6b:8e:00:01"` 而不是字节数组 —— 这个类型会直接出现在
/// 给前端的 JSON 里，字节数组既不可读也不便于在界面上搜索比对。
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MacAddr(pub [u8; 6]);

impl MacAddr {
    pub const ZERO: Self = Self([0; 6]);

    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; 6] = bytes.get(..6)?.try_into().ok()?;
        Some(Self(arr))
    }

    /// 厂商 OUI，用于识别虚拟网卡等。
    pub fn oui(&self) -> [u8; 3] {
        [self.0[0], self.0[1], self.0[2]]
    }

    /// 全零 —— 不是一个有效的客户端硬件地址。
    pub fn is_zero(&self) -> bool {
        self.0 == [0; 6]
    }

    pub fn is_locally_administered(&self) -> bool {
        self.0[0] & 0b0000_0010 != 0
    }
}

impl fmt::Display for MacAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

impl fmt::Debug for MacAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MacAddr({self})")
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("不是合法的 MAC 地址: {0}")]
pub struct ParseMacError(pub String);

impl FromStr for MacAddr {
    type Err = ParseMacError;

    /// 严格接受四种常见格式：`aa:bb:cc:dd:ee:ff`、`aa-bb-cc-dd-ee-ff`、
    /// `aabb.ccdd.eeff` 与 12 位裸十六进制，拒绝混入其他字符（如 IPv4 地址）。
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        let bytes = trimmed.as_bytes();
        let mut hex = [0u8; 12];
        let ok = match bytes.len() {
            12 => {
                hex.copy_from_slice(bytes);
                true
            }
            17 if bytes[2] == b':' || bytes[2] == b'-' => {
                let sep = bytes[2];
                let mut valid = true;
                for i in 0..6 {
                    if i > 0 && bytes[i * 3 - 1] != sep {
                        valid = false;
                        break;
                    }
                    hex[i * 2] = bytes[i * 3];
                    hex[i * 2 + 1] = bytes[i * 3 + 1];
                }
                valid
            }
            14 if bytes[4] == b'.' && bytes[9] == b'.' => {
                hex[0..4].copy_from_slice(&bytes[0..4]);
                hex[4..8].copy_from_slice(&bytes[5..9]);
                hex[8..12].copy_from_slice(&bytes[10..14]);
                true
            }
            _ => false,
        };
        if !ok {
            return Err(ParseMacError(s.to_owned()));
        }
        let mut out = [0u8; 6];
        for (i, byte) in out.iter_mut().enumerate() {
            let (Some(hi), Some(lo)) = (hex_nibble(hex[i * 2]), hex_nibble(hex[i * 2 + 1])) else {
                return Err(ParseMacError(s.to_owned()));
            };
            *byte = (hi << 4) | lo;
        }
        Ok(Self(out))
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

impl Serialize for MacAddr {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for MacAddr {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// 客户端身份。
///
/// RFC 2131 规定：客户端若送了 option 61（client identifier），服务端必须用它
/// 而不是 chaddr 来索引租约 —— 否则同一台机器换了网卡就会拿到不同的租约，
/// 而 PXE 引导过程中固件和操作系统用的标识往往不同。
///
/// `CircuitId` / `RemoteId` 只出现在**静态保留**里（RFC 3046 option 82 的
/// sub-option 1 / 2，由交换机 / 中继代理填写）：把地址绑在交换机端口上，
/// 而不是绑在某块网卡上 —— 换了主板 / 网卡的机器插回同一个端口，照样拿回
/// 规划好的地址。租约本身仍然按客户端自己的身份（option 61 / MAC）索引。
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "lowercase")]
pub enum ClientId {
    /// option 61 的原始字节，序列化为十六进制串
    Opt61(#[serde(with = "hex_bytes")] Vec<u8>),
    /// 回退到硬件地址
    Mac(MacAddr),
    /// option 82 sub-option 1（Agent Circuit ID）原始字节，序列化为十六进制串
    #[serde(rename = "circuit")]
    CircuitId(#[serde(with = "hex_bytes")] Vec<u8>),
    /// option 82 sub-option 2（Agent Remote ID）原始字节，序列化为十六进制串
    #[serde(rename = "remote")]
    RemoteId(#[serde(with = "hex_bytes")] Vec<u8>),
}

impl ClientId {
    /// RFC 2132 §9.14 的硬件类型 1：以太网。
    const HTYPE_ETHERNET: u8 = 0x01;

    /// 按 RFC 2131 的优先级构造：有 option 61 就用它，否则用 MAC。
    ///
    /// 有一处规范化很关键：绝大多数客户端（udhcpc、dhclient、各家 BMC
    /// 固件）发的 option 61 是 `01` + 6 字节 MAC —— 即 RFC 2132 §9.14
    /// 里"硬件类型 + 硬件地址"的形式。这与裸 MAC 指的是同一台设备，
    /// 必须归一，否则按 MAC 配的静态保留永远匹配不上这些客户端。
    pub fn from_parts(opt61: Option<&[u8]>, mac: MacAddr) -> Self {
        match opt61 {
            Some([Self::HTYPE_ETHERNET, rest @ ..]) if rest.len() == 6 => {
                Self::Mac(MacAddr(rest.try_into().expect("已确认长度为 6")))
            }
            Some(raw) if !raw.is_empty() => Self::Opt61(raw.to_vec()),
            _ => Self::Mac(mac),
        }
    }

    /// 是不是绑在交换机端口（option 82）上的标识。
    pub fn is_relay_agent_id(&self) -> bool {
        matches!(self, Self::CircuitId(_) | Self::RemoteId(_))
    }

    /// 与 `Display` 相同，但 option 82 标识一律用 `0x` 十六进制形式。
    ///
    /// 用在 CSV 之类对逗号、引号敏感的场合：`circuit:Gi1/0/1,vlan10`
    /// 这种可打印 ASCII 放进 CSV 会被拆成两列。十六进制形式同样能被
    /// [`ClientId::from_str`] 解析回来。
    pub fn to_hex_label(&self) -> String {
        match self {
            Self::CircuitId(raw) => format!("circuit:0x{}", hex_string(raw)),
            Self::RemoteId(raw) => format!("remote:0x{}", hex_string(raw)),
            other => other.to_string(),
        }
    }
}

fn hex_string(raw: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(raw.len() * 2);
    for b in raw {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// option 82 sub-option 的可读形式（不带 `circuit:` / `remote:` 前缀）。
///
/// 非空、全是可打印且非空白的 ASCII（`0x21..=0x7e`）、且不以 `0x` 开头时
/// 原样显示（交换机常见的 `Ethernet1/17`、`Gi1/0/24`）；否则显示 `0x` + 十六进制，
/// 保证 [`ClientId::from_str`] 能无歧义地解析回同样的字节。
pub fn relay_id_label(raw: &[u8]) -> String {
    let printable = !raw.is_empty()
        && raw.iter().all(|b| (0x21..=0x7e).contains(b))
        && !(raw.len() >= 2 && raw[0] == b'0' && (raw[1] == b'x' || raw[1] == b'X'));
    if printable {
        // 已确认全是 ASCII
        String::from_utf8_lossy(raw).into_owned()
    } else {
        format!("0x{}", hex_string(raw))
    }
}

impl fmt::Display for ClientId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mac(m) => write!(f, "{m}"),
            Self::Opt61(raw) => write!(f, "id:{}", hex_string(raw)),
            Self::CircuitId(raw) => write!(f, "circuit:{}", relay_id_label(raw)),
            Self::RemoteId(raw) => write!(f, "remote:{}", relay_id_label(raw)),
        }
    }
}

/// option 82 sub-option 与 option 61 的长度上限（DHCP 选项长度字段是 1 字节）。
const MAX_ID_LEN: usize = 255;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error(
    "不是合法的客户端标识: {0}（应为 MAC、id:<十六进制>、circuit:<文本|0x十六进制> 或 remote:<文本|0x十六进制>）"
)]
pub struct ParseClientIdError(pub String);

fn parse_hex_strict(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
        return None;
    }
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| Some((hex_nibble(pair[0])? << 4) | hex_nibble(pair[1])?))
        .collect()
}

/// `circuit:` / `remote:` 后面那一段：`0x` 开头按十六进制，否则按原样字节。
fn parse_relay_id(rest: &str) -> Option<Vec<u8>> {
    let rest = rest.trim();
    let raw = match rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
        Some(hex) => parse_hex_strict(hex)?,
        None => rest.as_bytes().to_vec(),
    };
    (!raw.is_empty() && raw.len() <= MAX_ID_LEN).then_some(raw)
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

impl FromStr for ClientId {
    type Err = ParseClientIdError;

    /// 接受 `Display` 产出的全部形式（API、CSV 导入、`lessorctl` 共用）：
    ///
    /// - MAC：`ac:1f:6b:8e:00:01` 等 [`MacAddr`] 支持的写法
    /// - option 61：`id:<十六进制>`（兼容旧写法 `opt61:<十六进制>`）
    /// - option 82：`circuit:<文本>`、`circuit:0x<十六进制>`、`remote:<文本>`、
    ///   `remote:0x<十六进制>`
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        let err = || ParseClientIdError(s.to_owned());
        if let Some(rest) = strip_prefix_ci(trimmed, "circuit:") {
            return parse_relay_id(rest).map(Self::CircuitId).ok_or_else(err);
        }
        if let Some(rest) = strip_prefix_ci(trimmed, "remote:") {
            return parse_relay_id(rest).map(Self::RemoteId).ok_or_else(err);
        }
        if let Some(hex) =
            strip_prefix_ci(trimmed, "id:").or_else(|| strip_prefix_ci(trimmed, "opt61:"))
        {
            return parse_hex_strict(hex.trim())
                .filter(|b| b.len() <= MAX_ID_LEN)
                .map(Self::Opt61)
                .ok_or_else(err);
        }
        trimmed.parse().map(Self::Mac).map_err(|_| err())
    }
}

mod hex_bytes {
    use std::fmt::Write as _;

    use serde::{Deserialize, Deserializer, Serializer};

    use super::hex_nibble;

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            let _ = write!(out, "{b:02x}");
        }
        s.serialize_str(&out)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        if s.is_empty() {
            return Err(serde::de::Error::custom("十六进制串不能为空"));
        }
        if !s.is_ascii() || !s.len().is_multiple_of(2) {
            return Err(serde::de::Error::custom(
                "十六进制串必须是偶数位 ASCII 十六进制字符",
            ));
        }
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len() / 2);
        for pair in bytes.as_chunks::<2>().0 {
            let (Some(hi), Some(lo)) = (hex_nibble(pair[0]), hex_nibble(pair[1])) else {
                return Err(serde::de::Error::custom("包含非法十六进制字符"));
            };
            out.push((hi << 4) | lo);
        }
        Ok(out)
    }
}

#[derive(Deserialize)]
struct RawRange {
    start: Ipv4Addr,
    end: Ipv4Addr,
}

/// 闭区间的 IPv4 地址范围。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(try_from = "RawRange")]
pub struct Range {
    pub start: Ipv4Addr,
    pub end: Ipv4Addr,
}

impl TryFrom<RawRange> for Range {
    type Error = String;

    fn try_from(raw: RawRange) -> Result<Self, Self::Error> {
        Self::new(raw.start, raw.end)
            .ok_or_else(|| format!("地址区间起始 {} 大于结束 {}", raw.start, raw.end))
    }
}

impl Range {
    /// `start` 必须不大于 `end`，否则返回 `None`。
    pub fn new(start: Ipv4Addr, end: Ipv4Addr) -> Option<Self> {
        (u32::from(start) <= u32::from(end)).then_some(Self { start, end })
    }

    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        let n = u32::from(ip);
        n >= u32::from(self.start) && n <= u32::from(self.end)
    }

    pub fn len(&self) -> u64 {
        u32::from(self.end)
            .checked_sub(u32::from(self.start))
            .map_or(0, |d| u64::from(d) + 1)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 两个区间是否相交。
    pub fn overlaps(&self, other: &Self) -> bool {
        u32::from(self.start) <= u32::from(other.end)
            && u32::from(other.start) <= u32::from(self.end)
    }

    pub fn iter(&self) -> impl Iterator<Item = Ipv4Addr> + use<> {
        (u32::from(self.start)..=u32::from(self.end)).map(Ipv4Addr::from)
    }
}

impl fmt::Display for Range {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.start, self.end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_display_and_oui() {
        let m = MacAddr([0xac, 0x1f, 0x6b, 0x8e, 0x00, 0x01]);
        assert_eq!(m.to_string(), "ac:1f:6b:8e:00:01");
        assert_eq!(m.oui(), [0xac, 0x1f, 0x6b]);
        assert!(!m.is_locally_administered());
        assert!(MacAddr([0x02, 0, 0, 0, 0, 1]).is_locally_administered());
        assert!(MacAddr::ZERO.is_zero());
    }

    #[test]
    fn mac_parses_common_formats() {
        let want = MacAddr([0xac, 0x1f, 0x6b, 0x8e, 0x00, 0x01]);
        for s in [
            "ac:1f:6b:8e:00:01",
            "AC-1F-6B-8E-00-01",
            "ac1f.6b8e.0001",
            "ac1f6b8e0001",
        ] {
            assert_eq!(s.parse::<MacAddr>().unwrap(), want, "解析失败: {s}");
        }
    }

    #[test]
    fn mac_rejects_wrong_length() {
        assert!("ac:1f:6b:8e:00".parse::<MacAddr>().is_err());
        assert!("ac:1f:6b:8e:00:01:02".parse::<MacAddr>().is_err());
        assert!("".parse::<MacAddr>().is_err());
        assert!("zz:zz:zz:zz:zz:zz".parse::<MacAddr>().is_err());
    }

    #[test]
    fn mac_json_is_a_readable_string() {
        let m = MacAddr([0xac, 0x1f, 0x6b, 0x8e, 0x00, 0x01]);
        let j = serde_json::to_string(&m).unwrap();
        assert_eq!(j, r#""ac:1f:6b:8e:00:01""#, "前端要能直接读");
        assert_eq!(serde_json::from_str::<MacAddr>(&j).unwrap(), m);
    }

    #[test]
    fn client_id_roundtrips_through_json() {
        for id in [
            ClientId::Mac(MacAddr([1, 2, 3, 4, 5, 6])),
            ClientId::Opt61(vec![0xff, 0xde, 0xad]),
        ] {
            let j = serde_json::to_string(&id).unwrap();
            assert_eq!(serde_json::from_str::<ClientId>(&j).unwrap(), id);
        }
    }

    #[test]
    fn client_id_prefers_option_61() {
        let mac = MacAddr([1, 2, 3, 4, 5, 6]);
        assert_eq!(
            ClientId::from_parts(Some(&[9, 9]), mac),
            ClientId::Opt61(vec![9, 9])
        );
        // 空的 option 61 视同没有
        assert_eq!(ClientId::from_parts(Some(&[]), mac), ClientId::Mac(mac));
        assert_eq!(ClientId::from_parts(None, mac), ClientId::Mac(mac));
    }

    #[test]
    fn ethernet_form_of_option_61_is_normalised_to_a_mac() {
        // udhcpc / dhclient / 多数 BMC 固件都发这个形式：01 + MAC。
        // 不归一的话，按 MAC 配的静态保留对它们全部失效。
        let mac = MacAddr([0x02, 0x42, 0xac, 0x1c, 0x05, 0x63]);
        let opt61 = [0x01, 0x02, 0x42, 0xac, 0x1c, 0x05, 0x63];
        assert_eq!(
            ClientId::from_parts(Some(&opt61), MacAddr::ZERO),
            ClientId::Mac(mac),
            "01 + MAC 应当等同于裸 MAC"
        );
    }

    #[test]
    fn other_option_61_forms_stay_opaque() {
        let mac = MacAddr([1, 2, 3, 4, 5, 6]);
        // 类型 0 表示"不是硬件地址"，内容由客户端自定，不能当 MAC 解
        assert!(matches!(
            ClientId::from_parts(Some(&[0x00, b'p', b'c', b'1']), mac),
            ClientId::Opt61(_)
        ));
        // 长度不对的以太网类型也不归一 —— 宁可保守
        assert!(matches!(
            ClientId::from_parts(Some(&[0x01, 1, 2, 3]), mac),
            ClientId::Opt61(_)
        ));
        // 其它硬件类型（如 InfiniBand 是 32）同样保持原样
        assert!(matches!(
            ClientId::from_parts(Some(&[32, 1, 2, 3, 4, 5, 6]), mac),
            ClientId::Opt61(_)
        ));
    }

    #[test]
    fn option82_ids_roundtrip_through_json_with_backward_compatible_tags() {
        let circuit = ClientId::CircuitId(b"Ethernet1/17".to_vec());
        let remote = ClientId::RemoteId(vec![0x00, 0x1b, 0x21]);
        assert_eq!(
            serde_json::to_string(&circuit).unwrap(),
            r#"{"kind":"circuit","value":"45746865726e6574312f3137"}"#
        );
        assert_eq!(
            serde_json::to_string(&remote).unwrap(),
            r#"{"kind":"remote","value":"001b21"}"#
        );
        for id in [circuit, remote] {
            let j = serde_json::to_string(&id).unwrap();
            assert_eq!(serde_json::from_str::<ClientId>(&j).unwrap(), id);
        }
        // 旧的标签不变
        assert_eq!(
            serde_json::from_str::<ClientId>(r#"{"kind":"mac","value":"01:02:03:04:05:06"}"#)
                .unwrap(),
            ClientId::Mac(MacAddr([1, 2, 3, 4, 5, 6]))
        );
        assert_eq!(
            serde_json::from_str::<ClientId>(r#"{"kind":"opt61","value":"ff01"}"#).unwrap(),
            ClientId::Opt61(vec![0xff, 0x01])
        );
        assert!(serde_json::from_str::<ClientId>(r#"{"kind":"circuit","value":""}"#).is_err());
    }

    #[test]
    fn option82_display_uses_ascii_only_when_unambiguous() {
        assert_eq!(
            ClientId::CircuitId(b"Ethernet1/17".to_vec()).to_string(),
            "circuit:Ethernet1/17"
        );
        assert_eq!(
            ClientId::RemoteId(b"sw-rack-07".to_vec()).to_string(),
            "remote:sw-rack-07"
        );
        // 含空白 / 控制字符 / 非 ASCII → 十六进制
        assert_eq!(
            ClientId::CircuitId(b"Gi1/0/1 v10".to_vec()).to_string(),
            "circuit:0x4769312f302f3120763130"
        );
        assert_eq!(
            ClientId::CircuitId(vec![0x00, 0x04, 0x00, 0x0a, 0x01, 0x11]).to_string(),
            "circuit:0x0004000a0111"
        );
        // 以 0x 开头的 ASCII 若原样显示，解析时会被当成十六进制 —— 必须转义
        assert_eq!(
            ClientId::RemoteId(b"0xdead".to_vec()).to_string(),
            "remote:0x307864656164"
        );
        assert_eq!(relay_id_label(b"Eth1"), "Eth1");
        assert_eq!(relay_id_label(&[0xff]), "0xff");
    }

    #[test]
    fn client_id_parses_every_display_form() {
        for id in [
            ClientId::Mac(MacAddr([0xac, 0x1f, 0x6b, 0x8e, 0, 1])),
            ClientId::Opt61(vec![0xff, 0x00, 0x01]),
            ClientId::CircuitId(b"Ethernet1/17".to_vec()),
            ClientId::CircuitId(vec![0, 4, 0, 10, 1, 0x11]),
            ClientId::RemoteId(b"0xdead".to_vec()),
            ClientId::RemoteId(b"has space".to_vec()),
        ] {
            assert_eq!(id.to_string().parse::<ClientId>().unwrap(), id, "{id}");
            assert_eq!(id.to_hex_label().parse::<ClientId>().unwrap(), id, "{id}");
        }
        assert_eq!(
            "circuit:0x0004000A0111".parse::<ClientId>().unwrap(),
            ClientId::CircuitId(vec![0, 4, 0, 10, 1, 0x11])
        );
        assert_eq!(
            " Remote:sw-07 ".parse::<ClientId>().unwrap(),
            ClientId::RemoteId(b"sw-07".to_vec())
        );
        assert_eq!(
            "opt61:ff01".parse::<ClientId>().unwrap(),
            ClientId::Opt61(vec![0xff, 0x01])
        );
        for bad in [
            "circuit:",
            "remote:   ",
            "circuit:0x",
            "circuit:0xabc",
            "remote:0xzz",
            "id:",
            "id:abc",
            "zz:zz",
            "",
        ] {
            assert!(bad.parse::<ClientId>().is_err(), "应当拒绝: {bad:?}");
        }
        let too_long = format!("circuit:{}", "a".repeat(256));
        assert!(too_long.parse::<ClientId>().is_err());
        assert_eq!(
            ClientId::CircuitId(b"Gi1/0/1,vlan10".to_vec()).to_hex_label(),
            "circuit:0x4769312f302f312c766c616e3130"
        );
    }

    #[test]
    fn range_rejects_inverted() {
        let a = Ipv4Addr::new(192, 168, 1, 10);
        let b = Ipv4Addr::new(192, 168, 1, 20);
        assert!(Range::new(a, b).is_some());
        assert!(Range::new(b, a).is_none());
    }

    #[test]
    fn range_contains_and_len() {
        let r = Range::new(Ipv4Addr::new(10, 0, 0, 5), Ipv4Addr::new(10, 0, 0, 9)).unwrap();
        assert_eq!(r.len(), 5);
        assert!(r.contains(Ipv4Addr::new(10, 0, 0, 5)));
        assert!(r.contains(Ipv4Addr::new(10, 0, 0, 9)));
        assert!(!r.contains(Ipv4Addr::new(10, 0, 0, 10)));
        assert_eq!(r.iter().count(), 5);
    }

    #[test]
    fn range_spanning_octet_boundary() {
        let r = Range::new(Ipv4Addr::new(10, 0, 0, 254), Ipv4Addr::new(10, 0, 1, 2)).unwrap();
        assert_eq!(r.len(), 5);
        assert!(r.contains(Ipv4Addr::new(10, 0, 1, 0)));
    }

    #[test]
    fn range_overlap_detection() {
        let a = Range::new(Ipv4Addr::new(10, 0, 0, 1), Ipv4Addr::new(10, 0, 0, 10)).unwrap();
        let touching =
            Range::new(Ipv4Addr::new(10, 0, 0, 10), Ipv4Addr::new(10, 0, 0, 20)).unwrap();
        let apart = Range::new(Ipv4Addr::new(10, 0, 0, 11), Ipv4Addr::new(10, 0, 0, 20)).unwrap();
        assert!(a.overlaps(&touching), "共用一个端点也算相交");
        assert!(!a.overlaps(&apart));
    }

    #[test]
    fn mac_rejects_ipv4_and_mixed_garbage() {
        assert!("192.168.100.123".parse::<MacAddr>().is_err());
        assert!("zz:aa:bb:cc:dd:ee:ff".parse::<MacAddr>().is_err());
        assert!("aa:bb-cc:dd:ee:ff".parse::<MacAddr>().is_err());
        assert!("aa:bb:cc:dd:ee:gg".parse::<MacAddr>().is_err());
        assert_eq!(
            "  aabb.ccdd.eeff  ".parse::<MacAddr>().unwrap(),
            MacAddr([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff])
        );
    }

    #[test]
    fn opt61_hex_deserialize_rejects_non_ascii_and_empty_without_panicking() {
        assert!(serde_json::from_str::<ClientId>(r#"{"kind":"opt61","value":"中文"}"#).is_err());
        assert!(serde_json::from_str::<ClientId>(r#"{"kind":"opt61","value":""}"#).is_err());
        assert!(serde_json::from_str::<ClientId>(r#"{"kind":"opt61","value":"+a"}"#).is_err());
        assert!(
            serde_json::from_str::<Range>(r#"{"start":"10.0.0.20","end":"10.0.0.10"}"#).is_err()
        );
    }
}
