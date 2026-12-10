//! 各平台的地址配置。
//!
//! 这是本项目里唯一必须区分平台的地方。三家的差异不只是命令不同 ——
//! "还原成 DHCP" 在 Linux 上甚至没有统一答案，取决于谁在管这块网卡。
//!
//! 都需要特权（Windows 管理员 / Unix root）。

use std::net::Ipv4Addr;
use std::process::Command;

use serde::Serialize;
use tracing::debug;

use crate::{NetError, Result};

/// 网卡链路状态（网线插拔 / 物理载波）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkState {
    Up,
    Down,
    Unknown,
}

/// 从命令输出里认出"权限不足"。
///
/// 这些工具都不用退出码区分错误类型，只能看文本。各家措辞不同，
/// 而且 Windows 上还是本地化的 —— 中文系统上是"需要提升"，
/// 所以两种语言的关键词都要认。
fn looks_like_permission_error(text: &str) -> bool {
    const NEEDLES: &[&str] = &[
        // Windows（英文 / 中文）
        "requires elevation",
        "Access is denied",
        "需要提升",
        "拒绝访问",
        "以管理员",
        // Unix
        "Operation not permitted",
        "Permission denied",
        "must be root",
        "not permitted",
    ];
    NEEDLES.iter().any(|n| text.contains(n))
}

/// 跑一条命令，失败时把 stderr 带进错误里 —— 排查时没有这个几乎没法定位。
fn run(iface: &str, program: &str, args: &[&str]) -> Result<String> {
    debug!(program, ?args, "执行");
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| NetError::Configure {
            iface: iface.to_owned(),
            detail: format!("无法执行 {program}: {e}"),
        })?;
    if out.status.success() {
        return Ok(decode_cmd_output(&out.stdout));
    }

    // netsh 之类的工具会把错误写到 stdout 而不是 stderr，两边都要看
    let err = decode_cmd_output(&out.stderr);
    let msg = if err.trim().is_empty() {
        decode_cmd_output(&out.stdout)
    } else {
        err
    };
    let msg = msg.trim();

    if looks_like_permission_error(msg) {
        return Err(NetError::NeedsPrivilege {
            iface: iface.to_owned(),
        });
    }
    Err(NetError::Configure {
        iface: iface.to_owned(),
        detail: msg.to_owned(),
    })
}

fn decode_cmd_output(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    #[cfg(target_os = "windows")]
    if let Some(decoded) = imp::decode_oem(bytes) {
        return decoded;
    }
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn prefix_to_mask(prefix: u8) -> Ipv4Addr {
    let bits = if prefix >= 32 {
        u32::MAX
    } else {
        u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0)
    };
    Ipv4Addr::from(bits)
}

/// 把网卡设成静态地址。
pub fn set_static(iface: &str, addr: Ipv4Addr, prefix: u8) -> Result<()> {
    if prefix == 0 || prefix > 32 {
        return Err(NetError::Configure {
            iface: iface.to_owned(),
            detail: format!("子网前缀 /{prefix} 不合法（应为 1-32）"),
        });
    }
    imp::set_static(iface, addr, prefix)
}

/// 把网卡还原成自动获取。
pub fn restore_dhcp(iface: &str) -> Result<()> {
    imp::restore_dhcp(iface)
}

/// 读取网卡当前的链路状态（不需要特权）。
pub fn link_state(iface: &str, index: Option<u32>) -> LinkState {
    imp::link_state(iface, index)
}

#[cfg(target_os = "windows")]
mod imp {
    use super::*;

    const CP_OEMCP: u32 = 1;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            dw_flags: u32,
            lp_multi_byte_str: *const u8,
            cb_multi_byte: i32,
            lp_wide_char_str: *mut u16,
            cch_wide_char: i32,
        ) -> i32;
    }

    /// 中文 Windows 上 `netsh` 等控制台工具输出为 OEM 代码页（如 GBK/CP936），
    /// 直接按 UTF-8 解码会变成乱码从而导致权限错误关键词匹配失效。
    pub fn decode_oem(bytes: &[u8]) -> Option<String> {
        let len = i32::try_from(bytes.len()).ok()?;
        if len == 0 {
            return Some(String::new());
        }
        // SAFETY: 传入有效只读切片指针与精确字节长度查询所需 UTF-16 长度，随后写入同容量缓冲区。
        let needed = unsafe {
            MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0)
        };
        if needed <= 0 {
            return None;
        }
        let mut wide = vec![0u16; needed as usize];
        let written = unsafe {
            MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), needed)
        };
        if written <= 0 {
            return None;
        }
        wide.truncate(written as usize);
        Some(String::from_utf16_lossy(&wide))
    }

    pub fn set_static(iface: &str, addr: Ipv4Addr, prefix: u8) -> Result<()> {
        // netsh 比 PowerShell 快得多，而且不受执行策略影响。
        // 它是幂等的：同一地址重复设置不会报错。
        run(
            iface,
            "netsh",
            &[
                "interface",
                "ipv4",
                "set",
                "address",
                &format!("name={iface}"),
                "source=static",
                &format!("address={addr}"),
                &format!("mask={}", prefix_to_mask(prefix)),
            ],
        )?;
        Ok(())
    }

    pub fn restore_dhcp(iface: &str) -> Result<()> {
        run(
            iface,
            "netsh",
            &[
                "interface",
                "ipv4",
                "set",
                "address",
                &format!("name={iface}"),
                "source=dhcp",
            ],
        )?;
        // DNS 也一并还原，否则会留着上一次的静态设置
        let _ = run(
            iface,
            "netsh",
            &[
                "interface",
                "ipv4",
                "set",
                "dnsservers",
                &format!("name={iface}"),
                "source=dhcp",
            ],
        );
        Ok(())
    }

    /// Win32 `MIB_IFROW`（`ifmib.h`）。通过 `iphlpapi::GetIfEntry` 零子进程查询
    /// 网卡实时链路状态，避免轮询 `netsh` 产生进程开销。
    #[repr(C)]
    struct MibIfRow {
        wsz_name: [u16; 256],
        dw_index: u32,
        dw_type: u32,
        dw_mtu: u32,
        dw_speed: u32,
        dw_phys_addr_len: u32,
        b_phys_addr: [u8; 8],
        dw_admin_status: u32,
        dw_oper_status: u32,
        dw_last_change: u32,
        dw_in_octets: u32,
        dw_in_ucast_pkts: u32,
        dw_in_nucast_pkts: u32,
        dw_in_discards: u32,
        dw_in_errors: u32,
        dw_in_unknown_protos: u32,
        dw_out_octets: u32,
        dw_out_ucast_pkts: u32,
        dw_out_nucast_pkts: u32,
        dw_out_discards: u32,
        dw_out_errors: u32,
        dw_out_qlen: u32,
        dw_descr_len: u32,
        b_descr: [u8; 256],
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetIfEntry(p_if_row: *mut MibIfRow) -> u32;
    }

    const IF_OPER_STATUS_CONNECTED: u32 = 4;
    const IF_OPER_STATUS_OPERATIONAL: u32 = 5;

    pub fn link_state(_iface: &str, index: Option<u32>) -> LinkState {
        let Some(index) = index else {
            return LinkState::Unknown;
        };
        // SAFETY: `MibIfRow` 是纯 POD 结构体，全零初始化合法；写入 `dw_index` 后
        // 传入有效可变指针给 Win32 `GetIfEntry`，仅在返回 NO_ERROR(0) 时读取结果。
        let mut row: MibIfRow = unsafe { std::mem::zeroed() };
        row.dw_index = index;
        let status = unsafe { GetIfEntry(&mut row) };
        if status != 0 {
            return LinkState::Unknown;
        }
        match row.dw_oper_status {
            IF_OPER_STATUS_CONNECTED | IF_OPER_STATUS_OPERATIONAL => LinkState::Up,
            0..=3 => LinkState::Down,
            _ => LinkState::Unknown,
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;

    pub fn set_static(iface: &str, addr: Ipv4Addr, prefix: u8) -> Result<()> {
        // 先清掉已有 IPv4 地址（仅 -4，避免误清 IPv6 链路本地地址），否则会叠加上去
        let _ = run(iface, "ip", &["-4", "addr", "flush", "dev", iface]);
        run(
            iface,
            "ip",
            &["addr", "add", &format!("{addr}/{prefix}"), "dev", iface],
        )?;
        run(iface, "ip", &["link", "set", iface, "up"])?;
        Ok(())
    }

    pub fn restore_dhcp(iface: &str) -> Result<()> {
        // 清空 IPv4 失败（如无权限或网卡名错误）必须直接报错，不能静默返回成功
        run(iface, "ip", &["-4", "addr", "flush", "dev", iface])?;

        // "还原成 DHCP" 取决于谁在管这块网卡，按可能性依次尝试。
        // 救援盘之类的环境可能什么都没有，那清掉地址就算完成。
        for (prog, args) in [
            ("nmcli", vec!["device", "reapply", iface]),
            ("networkctl", vec!["reconfigure", iface]),
            ("dhclient", vec!["-1", iface]),
        ] {
            if run(iface, prog, &args).is_ok() {
                debug!(prog, "已交回给网络管理器");
                return Ok(());
            }
        }
        debug!("没找到网络管理器，仅清除了地址");
        Ok(())
    }

    pub fn link_state(iface: &str, _index: Option<u32>) -> LinkState {
        let base = format!("/sys/class/net/{iface}");
        if let Ok(carrier) = std::fs::read_to_string(format!("{base}/carrier")) {
            match carrier.trim() {
                "1" => return LinkState::Up,
                "0" => return LinkState::Down,
                _ => {}
            }
        }
        if let Ok(operstate) = std::fs::read_to_string(format!("{base}/operstate")) {
            return match operstate.trim() {
                "up" => LinkState::Up,
                "down" | "lowerlayerdown" | "notpresent" | "dormant" => LinkState::Down,
                _ => LinkState::Unknown,
            };
        }
        LinkState::Unknown
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;

    pub fn set_static(iface: &str, addr: Ipv4Addr, prefix: u8) -> Result<()> {
        run(
            iface,
            "ifconfig",
            &[
                iface,
                "inet",
                &addr.to_string(),
                "netmask",
                &prefix_to_mask(prefix).to_string(),
            ],
        )?;
        Ok(())
    }

    pub fn restore_dhcp(iface: &str) -> Result<()> {
        // ifconfig 设的地址不会被 networksetup 记住，直接让 DHCP 客户端重来
        run(iface, "ipconfig", &["set", iface, "DHCP"])?;
        Ok(())
    }

    pub fn link_state(iface: &str, _index: Option<u32>) -> LinkState {
        let Ok(out) = Command::new("ifconfig").arg(iface).output() else {
            return LinkState::Unknown;
        };
        if !out.status.success() {
            return LinkState::Unknown;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(status) = trimmed.strip_prefix("status:") {
                return match status.trim() {
                    "active" => LinkState::Up,
                    "inactive" => LinkState::Down,
                    _ => LinkState::Unknown,
                };
            }
        }
        LinkState::Unknown
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
mod imp {
    use super::*;

    pub fn set_static(_iface: &str, _addr: Ipv4Addr, _prefix: u8) -> Result<()> {
        Err(NetError::Unsupported)
    }

    pub fn restore_dhcp(_iface: &str) -> Result<()> {
        Err(NetError::Unsupported)
    }

    pub fn link_state(_iface: &str, _index: Option<u32>) -> LinkState {
        LinkState::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_errors_are_recognised_in_both_languages() {
        // Windows 的 netsh 输出是本地化的，中英文都得认 ——
        // 只认英文的话，中文系统上权限问题会被当成参数错误
        for text in [
            "The requested operation requires elevation.",
            "请求的操作需要提升。",
            "拒绝访问。",
            "Access is denied.",
            "ip: Operation not permitted",
            "RTNETLINK answers: Permission denied",
        ] {
            assert!(
                looks_like_permission_error(text),
                "应识别为权限问题: {text}"
            );
        }
    }

    #[test]
    fn ordinary_failures_are_not_mistaken_for_permission_errors() {
        for text in [
            "Element not found.",
            "找不到元素。",
            "Cannot find device \"eth9\"",
            "",
        ] {
            assert!(
                !looks_like_permission_error(text),
                "不该识别为权限问题: {text}"
            );
        }
    }

    #[test]
    fn errors_are_actionable() {
        // 用一个必然不存在的网卡名。非管理员身份下，netsh 会先撞上权限；
        // 管理员身份下才会走到"网卡不存在"。两种都要给得出下一步。
        let err = set_static("不存在的网卡xyz", Ipv4Addr::new(10, 254, 254, 1), 24)
            .expect_err("不存在的网卡不该配置成功");

        match &err {
            NetError::NeedsPrivilege { iface } => {
                assert_eq!(iface, "不存在的网卡xyz");
                assert!(err.is_privilege());
                assert!(err.hint().is_some(), "权限错误必须给出下一步");
            }
            NetError::Configure { iface, .. } => {
                assert_eq!(iface, "不存在的网卡xyz");
                assert!(!err.is_privilege());
            }
            NetError::Unsupported => {}
            other => panic!("意料之外的错误: {other:?}"),
        }
    }
}
