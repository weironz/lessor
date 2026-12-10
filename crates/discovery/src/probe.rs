//! 面向已知租约的亚秒级在线探测。
//!
//! 整段扫描（[`crate::scan`]）面向未知静态 IP，耗时在秒级且会受系统 ARP
//! 缓存残留影响；而“确认手里这几条租约里哪一台此刻正接在网线那头”只需要
//! 并发探这几个目标地址，几百毫秒就能出结果，且不依赖特权和 ARP 缓存：
//!
//! 1. **单播 RMCP Presence Ping（UDP 623）** —— 几十毫秒即可确认在线且是 BMC。
//! 2. **并发 TCP connect（443 / 80 / 22）** —— 兜底非 BMC 设备（HMC、主机 OS
//!    等）。建连成功或收到对端 `ConnectionRefused`（TCP RST）都证明对端此刻在
//!    网线另一端；已拔线的旧机器只会超时或路由不可达。

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::net::{TcpSocket, UdpSocket};
use tokio::task::JoinSet;

use crate::rmcp;

/// 常见管理与运维端口：BMC Web / Redfish（443、80）、SSH（22）。
pub const DEFAULT_TCP_PORTS: &[u16] = &[443, 80, 22];

/// 确认目标在线所用的方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ProbeMethod {
    /// 回应了 IPMI / RMCP Presence Ping
    Rmcp,
    /// TCP 探测收到建连成功或 RST 应答
    Tcp,
    /// ICMP Echo 应答（Windows 上通过无特权 `IcmpSendEcho2Ex` 发送）
    Icmp,
}

/// 单个目标的实时可达性结论。
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Reachability {
    pub ip: Ipv4Addr,
    pub online: bool,
    pub is_bmc: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<ProbeMethod>,
    /// 探测到已开放的 TCP 端口（如 443 / 80 / 22）。仅收到 RST 时为 `None`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u32>,
}

/// 并发探测一批已知主机此刻是否在线。
///
/// `bind` 为本机直连网卡的监听地址；提供时探测包从对应网卡发出，避免多网卡
/// 笔记本走错路由。
pub async fn probe_hosts(
    targets: &[Ipv4Addr],
    bind: Option<Ipv4Addr>,
    timeout: Duration,
) -> Vec<Reachability> {
    probe_hosts_with_ports(targets, bind, DEFAULT_TCP_PORTS, rmcp::PORT, timeout).await
}

/// 可定制探测端口的底层入口，主要便于单测在本地环回口确定性验证。
pub async fn probe_hosts_with_ports(
    targets: &[Ipv4Addr],
    bind: Option<Ipv4Addr>,
    tcp_ports: &[u16],
    rmcp_port: u16,
    timeout: Duration,
) -> Vec<Reachability> {
    let mut unique = Vec::with_capacity(targets.len());
    let mut seen = HashSet::with_capacity(targets.len());
    for &ip in targets {
        if seen.insert(ip) {
            unique.push(ip);
        }
    }
    if unique.is_empty() {
        return Vec::new();
    }

    let (rmcp_hits, tcp_hits, icmp_hits) = tokio::join!(
        probe_rmcp_hosts(&unique, bind, rmcp_port, timeout),
        probe_tcp_hosts(&unique, bind, tcp_ports, timeout),
        probe_icmp_hosts(&unique, bind, timeout),
    );

    unique
        .into_iter()
        .map(|ip| {
            let rmcp_hit = rmcp_hits.get(&ip).copied();
            let tcp_hit = tcp_hits.get(&ip).copied();
            let icmp_hit = icmp_hits.get(&ip).copied();
            match (rmcp_hit, tcp_hit, icmp_hit) {
                (Some((supports_ipmi, rmcp_rtt)), Some((tcp_port, tcp_rtt)), _) => Reachability {
                    ip,
                    online: true,
                    is_bmc: supports_ipmi,
                    via: Some(ProbeMethod::Rmcp),
                    port: tcp_port,
                    rtt_ms: Some(rmcp_rtt.min(tcp_rtt)),
                },
                (Some((supports_ipmi, rmcp_rtt)), None, icmp_rtt) => Reachability {
                    ip,
                    online: true,
                    is_bmc: supports_ipmi,
                    via: Some(ProbeMethod::Rmcp),
                    port: None,
                    rtt_ms: Some(icmp_rtt.map_or(rmcp_rtt, |r| rmcp_rtt.min(r))),
                },
                (None, Some((tcp_port, tcp_rtt)), _) => Reachability {
                    ip,
                    online: true,
                    is_bmc: false,
                    via: Some(ProbeMethod::Tcp),
                    port: tcp_port,
                    rtt_ms: Some(tcp_rtt),
                },
                (None, None, Some(icmp_rtt)) => Reachability {
                    ip,
                    online: true,
                    is_bmc: false,
                    via: Some(ProbeMethod::Icmp),
                    port: None,
                    rtt_ms: Some(icmp_rtt),
                },
                (None, None, None) => Reachability {
                    ip,
                    online: false,
                    is_bmc: false,
                    via: None,
                    port: None,
                    rtt_ms: None,
                },
            }
        })
        .collect()
}

/// 单播 RMCP Presence Ping：所有目标都回包时立即提前返回，不等满超时。
async fn probe_rmcp_hosts(
    targets: &[Ipv4Addr],
    bind: Option<Ipv4Addr>,
    port: u16,
    timeout: Duration,
) -> HashMap<Ipv4Addr, (bool, u32)> {
    let mut hits = HashMap::new();
    if targets.is_empty() || port == 0 {
        return hits;
    }

    let bind_ip = bind.unwrap_or(Ipv4Addr::UNSPECIFIED);
    let Ok(sock) = UdpSocket::bind(SocketAddr::new(IpAddr::V4(bind_ip), 0)).await else {
        return hits;
    };

    let tag = 0x51;
    let pkt = rmcp::ping(tag);
    let wanted: HashSet<Ipv4Addr> = targets.iter().copied().collect();
    let started = Instant::now();

    for &ip in targets {
        let _ = sock
            .send_to(&pkt, SocketAddr::new(IpAddr::V4(ip), port))
            .await;
    }

    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = [0u8; 256];
    while hits.len() < wanted.len() {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, sock.recv_from(&mut buf)).await {
            Err(_) => break,
            Ok(Err(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::Interrupted
                        | std::io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Ok(Err(_)) => break,
            Ok(Ok((n, from))) => {
                let IpAddr::V4(addr) = from.ip() else {
                    continue;
                };
                if !wanted.contains(&addr) || hits.contains_key(&addr) {
                    continue;
                }
                let Some(pong) = rmcp::parse_pong(&buf[..n]) else {
                    continue;
                };
                if pong.tag == tag {
                    let rtt_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
                    hits.insert(addr, (pong.supports_ipmi, rtt_ms));
                }
            }
        }
    }

    hits
}

#[derive(Clone, Copy)]
enum TcpOutcome {
    Open { port: u16, rtt_ms: u32 },
    Refused { rtt_ms: u32 },
    Unreachable,
}

async fn probe_tcp_hosts(
    targets: &[Ipv4Addr],
    bind: Option<Ipv4Addr>,
    ports: &[u16],
    timeout: Duration,
) -> HashMap<Ipv4Addr, (Option<u16>, u32)> {
    let mut hits = HashMap::new();
    if targets.is_empty() || ports.is_empty() {
        return hits;
    }

    let ports_owned = ports.to_vec();
    let mut set = JoinSet::new();
    for &ip in targets {
        let ports_for_host = ports_owned.clone();
        set.spawn(async move {
            (
                ip,
                probe_tcp_single(ip, bind, &ports_for_host, timeout).await,
            )
        });
    }

    while let Some(res) = set.join_next().await {
        if let Ok((ip, Some(hit))) = res {
            hits.insert(ip, hit);
        }
    }
    hits
}

/// 并发探单台主机的多个 TCP 端口。一旦有端口建连成功立即返回；若只收到
/// RST，说明主机在线但该端口未开，等其他端口在超时内给出结果或同样返回 RST。
async fn probe_tcp_single(
    ip: Ipv4Addr,
    bind: Option<Ipv4Addr>,
    ports: &[u16],
    timeout: Duration,
) -> Option<(Option<u16>, u32)> {
    let mut set = JoinSet::new();
    for &port in ports {
        set.spawn(async move { probe_tcp_port(ip, bind, port, timeout).await });
    }

    let mut refused_rtt: Option<u32> = None;
    while let Some(res) = set.join_next().await {
        match res {
            Ok(TcpOutcome::Open { port, rtt_ms }) => {
                set.abort_all();
                return Some((Some(port), rtt_ms));
            }
            Ok(TcpOutcome::Refused { rtt_ms }) => {
                refused_rtt = Some(refused_rtt.map_or(rtt_ms, |prev| prev.min(rtt_ms)));
            }
            Ok(TcpOutcome::Unreachable) | Err(_) => {}
        }
    }
    refused_rtt.map(|rtt| (None, rtt))
}

async fn probe_tcp_port(
    ip: Ipv4Addr,
    bind: Option<Ipv4Addr>,
    port: u16,
    timeout: Duration,
) -> TcpOutcome {
    let Ok(sock) = TcpSocket::new_v4() else {
        return TcpOutcome::Unreachable;
    };
    if let Some(local) = bind
        && sock.bind(SocketAddr::new(IpAddr::V4(local), 0)).is_err()
    {
        return TcpOutcome::Unreachable;
    }
    let started = Instant::now();
    match tokio::time::timeout(timeout, sock.connect(SocketAddr::new(IpAddr::V4(ip), port))).await {
        Ok(Ok(_stream)) => TcpOutcome::Open {
            port,
            rtt_ms: started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32,
        },
        Ok(Err(err)) if err.kind() == ErrorKind::ConnectionRefused => TcpOutcome::Refused {
            rtt_ms: started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32,
        },
        _ => TcpOutcome::Unreachable,
    }
}

/// Windows 无特权 ICMP Echo 探测。
///
/// Windows 的 TCP 协议栈在收到对端 RST 后仍会重传 SYN（总耗时约 2 秒），
/// 400ms 级别的 TCP 探测对“未开 443/80/22 的纯网络设备”（如 udhcp 管理口）
/// 会超时。`iphlpapi::IcmpSendEcho2Ex` 无需管理员权限、不读 ARP 缓存、
/// 毫秒级返回，正好补齐这块盲区。
#[cfg(windows)]
async fn probe_icmp_hosts(
    targets: &[Ipv4Addr],
    bind: Option<Ipv4Addr>,
    timeout: Duration,
) -> HashMap<Ipv4Addr, u32> {
    const MAX_ICMP_CONCURRENCY: usize = 64;
    let timeout_ms = timeout.as_millis().clamp(50, 10_000) as u32;
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_ICMP_CONCURRENCY));
    let mut set = JoinSet::new();
    for &ip in targets {
        let permit = sem.clone().acquire_owned().await;
        set.spawn_blocking(move || {
            let _permit = permit;
            (ip, windows_icmp_ping(ip, bind, timeout_ms))
        });
    }
    let mut hits = HashMap::new();
    while let Some(res) = set.join_next().await {
        if let Ok((ip, Some(rtt))) = res {
            hits.insert(ip, rtt);
        }
    }
    hits
}

#[cfg(windows)]
fn windows_icmp_ping(dest: Ipv4Addr, src: Option<Ipv4Addr>, timeout_ms: u32) -> Option<u32> {
    use std::ffi::c_void;

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn IcmpCreateFile() -> *mut c_void;
        fn IcmpCloseHandle(icmp_handle: *mut c_void) -> i32;
        fn IcmpSendEcho2Ex(
            icmp_handle: *mut c_void,
            event: *mut c_void,
            apc_routine: *const c_void,
            apc_context: *mut c_void,
            source_address: u32,
            destination_address: u32,
            request_data: *const c_void,
            request_size: u16,
            request_options: *const c_void,
            reply_buffer: *mut c_void,
            reply_size: u32,
            timeout: u32,
        ) -> u32;
    }

    const INVALID_HANDLE: *mut c_void = (-1isize) as *mut c_void;
    const IP_SUCCESS: u32 = 0;

    // SAFETY: Win32 `IcmpCreateFile` / `IcmpSendEcho2Ex` / `IcmpCloseHandle`
    // 均在有效句柄和足够大的对齐缓冲区上调用，并在返回前关闭句柄。
    let handle = unsafe { IcmpCreateFile() };
    if handle.is_null() || handle == INVALID_HANDLE {
        return None;
    }

    let payload = b"lessor";
    let mut reply_buf = [0u64; 32]; // 256 字节，远大于 ICMP_ECHO_REPLY + payload + 8
    let src_addr = src.map_or(0, |ip| u32::from_ne_bytes(ip.octets()));
    let dst_addr = u32::from_ne_bytes(dest.octets());

    let count = unsafe {
        IcmpSendEcho2Ex(
            handle,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null_mut(),
            src_addr,
            dst_addr,
            payload.as_ptr().cast::<c_void>(),
            payload.len() as u16,
            std::ptr::null(),
            reply_buf.as_mut_ptr().cast::<c_void>(),
            std::mem::size_of_val(&reply_buf) as u32,
            timeout_ms,
        )
    };
    unsafe {
        IcmpCloseHandle(handle);
    }

    if count == 0 {
        return None;
    }

    // `ICMP_ECHO_REPLY` 前三个字段在 32/64 位上均为 (Address: u32, Status: u32, RoundTripTime: u32)。
    let bytes = reply_buf.as_ptr().cast::<u32>();
    // SAFETY: `reply_buf` 为 256 字节 8 字节对齐，读取前 3 个 u32 在边界与对齐内。
    let status = unsafe { *bytes.add(1) };
    let rtt_ms = unsafe { *bytes.add(2) };
    (status == IP_SUCCESS).then_some(rtt_ms)
}

#[cfg(not(windows))]
async fn probe_icmp_hosts(
    _targets: &[Ipv4Addr],
    _bind: Option<Ipv4Addr>,
    _timeout: Duration,
) -> HashMap<Ipv4Addr, u32> {
    HashMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn rmcp_pong(tag: u8, ipmi: bool) -> Vec<u8> {
        let mut v = vec![
            0x06, 0x00, 0xFF, 0x06, 0x00, 0x00, 0x11, 0xBE, 0x40, tag, 0x00, 16,
        ];
        v.extend_from_slice(&0x0000_11BEu32.to_be_bytes());
        v.extend_from_slice(&[0; 4]);
        v.push(if ipmi { 0x81 } else { 0x01 });
        v.extend_from_slice(&[0; 7]);
        v
    }

    #[tokio::test]
    async fn tcp_open_port_marks_host_online_and_records_port() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept = tokio::spawn(async move {
            let _ = listener.accept().await;
        });

        let results = probe_hosts_with_ports(
            &[Ipv4Addr::LOCALHOST],
            Some(Ipv4Addr::LOCALHOST),
            &[port],
            0,
            Duration::from_millis(400),
        )
        .await;

        accept.abort();
        assert_eq!(results.len(), 1);
        assert!(results[0].online);
        assert!(!results[0].is_bmc);
        assert_eq!(results[0].via, Some(ProbeMethod::Tcp));
        assert_eq!(results[0].port, Some(port));
    }

    #[tokio::test]
    async fn closed_tcp_port_still_detects_live_host_quickly() {
        // 绑完立刻释放，拿到一个本机当前没有监听的端口：
        // - Linux/macOS：TCP connect 立刻收到 RST，由 TCP 判定在线；
        // - Windows：TCP RST 会被协议栈重传，由无特权 ICMP Echo 毫秒级判定在线。
        let closed_port = {
            let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            l.local_addr().unwrap().port()
        };

        let results = probe_hosts_with_ports(
            &[Ipv4Addr::LOCALHOST],
            Some(Ipv4Addr::LOCALHOST),
            &[closed_port],
            0,
            Duration::from_millis(400),
        )
        .await;

        assert_eq!(results.len(), 1);
        assert!(
            results[0].online,
            "存活主机即便目标端口未开也应快速判为在线"
        );
        assert!(matches!(
            results[0].via,
            Some(ProbeMethod::Tcp | ProbeMethod::Icmp)
        ));
        assert_eq!(results[0].port, None, "未开放的端口不该标成开放");
    }

    #[tokio::test]
    async fn rmcp_reply_marks_host_online_as_bmc() {
        let responder = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = responder.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            if let Ok((n, from)) = responder.recv_from(&mut buf).await
                && n >= 10
            {
                let tag = buf[9];
                let _ = responder.send_to(&rmcp_pong(tag, true), from).await;
            }
        });

        let results = probe_hosts_with_ports(
            &[Ipv4Addr::LOCALHOST],
            Some(Ipv4Addr::LOCALHOST),
            &[],
            port,
            Duration::from_millis(400),
        )
        .await;

        let _ = server.await;
        assert_eq!(results.len(), 1);
        assert!(results[0].online);
        assert!(results[0].is_bmc);
        assert_eq!(results[0].via, Some(ProbeMethod::Rmcp));
    }

    #[tokio::test]
    async fn empty_and_duplicate_targets_are_handled_cleanly() {
        assert!(
            probe_hosts_with_ports(&[], None, &[], 0, Duration::from_millis(50))
                .await
                .is_empty()
        );
        let results = probe_hosts_with_ports(
            &[Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST],
            Some(Ipv4Addr::LOCALHOST),
            &[],
            0,
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(results.len(), 1);
    }
}
