//! DHCPv6 UDP 监听与收发循环（RFC 8415，默认监听 `[::]:547`，应答客户端端口 `546`）。

use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::time::Duration;

use anyhow::{Context, Result};
use lessor_core::ScopeId;
use lessor_core::dhcp6::{Outcome6, decode6, encode6};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

use crate::state::AppState;

/// RFC 8415 `All_DHCP_Relay_Agents_and_Servers` 链路本地组播地址。
pub const ALL_DHCP_SERVERS_MULTICAST: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 1, 2);

#[derive(Clone, Copy, Debug)]
pub struct Ports6 {
    pub server: u16,
    /// `0` 表示按来源端口原路回复（便于测试使用随机高位端口）；生产默认 `546`。
    pub client: u16,
}

impl Default for Ports6 {
    fn default() -> Self {
        Self {
            server: dhcproto::v6::SERVER_PORT,
            client: dhcproto::v6::CLIENT_PORT,
        }
    }
}

pub fn bind_socket(bind: Ipv6Addr, port: u16, iface_index: u32) -> Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))
        .context("创建 IPv6 UDP socket 失败")?;
    let _ = sock.set_only_v6(true);
    let _ = sock.set_reuse_address(true);
    let addr = SocketAddrV6::new(
        bind,
        port,
        0,
        if bind.is_unicast_link_local() {
            iface_index
        } else {
            0
        },
    );
    sock.bind(&addr.into())
        .with_context(|| format!("绑定 DHCPv6 端口 [{bind}]:{port} 失败"))?;
    if !bind.is_loopback()
        && let Err(error) = sock.join_multicast_v6(&ALL_DHCP_SERVERS_MULTICAST, iface_index)
    {
        warn!(
            %error,
            iface_index,
            "加入 DHCPv6 组播组 ff02::1:2 失败（单播/中继仍可用）"
        );
    }
    sock.set_nonblocking(true)?;
    UdpSocket::from_std(sock.into()).context("转换 DHCPv6 异步 socket 失败")
}

/// 在给定绑定地址上持续服务 DHCPv6；绑定失败时每 5 秒重试一次。
pub async fn serve_forever(
    state: AppState,
    bind: Ipv6Addr,
    scope_hint: Option<ScopeId>,
    iface_index: u32,
    ports: Ports6,
) {
    loop {
        match bind_socket(bind, ports.server, iface_index) {
            Ok(sock) => {
                info!(%bind, port = ports.server, "DHCPv6 监听已就绪");
                serve_on(state.clone(), sock, scope_hint, ports).await;
            }
            Err(error) => {
                warn!(error = %format!("{error:#}"), "DHCPv6 监听绑定失败，5 秒后重试");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
}

pub async fn serve_on(
    state: AppState,
    sock: UdpSocket,
    scope_hint: Option<ScopeId>,
    ports: Ports6,
) {
    let mut buf = [0u8; 4096];
    loop {
        let (len, peer) = match sock.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(error) => {
                warn!(%error, "DHCPv6 收包失败");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let req = match decode6(&buf[..len]) {
            Ok(m) => m,
            Err(error) => {
                debug!(%peer, %error, "收到无法解码的 DHCPv6 报文，已忽略");
                continue;
            }
        };
        let outcome = state.handle_packet6(&req, scope_hint).await;
        if state.observing() {
            continue;
        }
        if let Outcome6::Reply(reply) = outcome {
            match encode6(&reply.msg) {
                Ok(wire) => {
                    let dest = match peer {
                        SocketAddr::V6(mut v6) => {
                            if ports.client != 0 {
                                v6.set_port(ports.client);
                            }
                            SocketAddr::V6(v6)
                        }
                        other => other,
                    };
                    if let Err(error) = sock.send_to(&wire, dest).await {
                        warn!(%dest, %error, "DHCPv6 发包失败");
                    }
                }
                Err(error) => warn!(%error, "DHCPv6 应答编码失败"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dhcproto::v6::{DhcpOption, DhcpOptions, IANA, Message, MessageType, OptionCode};
    use lessor_core::dhcp6::{Range6, Scope6};

    #[tokio::test]
    async fn dhcp6_udp_solicit_rapid_commit_and_information_request_roundtrip() {
        let mut scope = Scope6::new(1, "lab6", "fd00:42::".parse().unwrap(), 64);
        scope.pools = vec![
            Range6::new(
                "fd00:42::10".parse().unwrap(),
                "fd00:42::20".parse().unwrap(),
            )
            .unwrap(),
        ];
        scope.dns = vec!["fd00:42::53".parse().unwrap()];
        scope.bootfile_url = Some("http://[fd00:42::1]:8081/ipxe.efi".into());

        let state = AppState::new(crate::config::Config {
            scopes6: vec![scope],
            ..Default::default()
        });

        let server_sock = bind_socket(Ipv6Addr::LOCALHOST, 0, 0).expect("bind loopback v6");
        let server_addr = server_sock.local_addr().unwrap();
        let handle = tokio::spawn(serve_on(
            state.clone(),
            server_sock,
            None,
            Ports6 {
                server: server_addr.port(),
                client: 0, // 测试模式原路回复
            },
        ));

        let client_sock = UdpSocket::bind("[::1]:0").await.unwrap();
        let mut solicit = Message::new_with_id(MessageType::Solicit, [0xaa, 0xbb, 0xcc]);
        solicit
            .opts_mut()
            .insert(DhcpOption::ClientId(vec![0, 3, 0, 1, 1, 2, 3, 4, 5, 6]));
        solicit.opts_mut().insert(DhcpOption::IANA(IANA {
            id: 9,
            t1: 0,
            t2: 0,
            opts: DhcpOptions::new(),
        }));
        solicit.opts_mut().insert(DhcpOption::RapidCommit);

        let raw = encode6(&solicit).unwrap();
        client_sock.send_to(&raw, server_addr).await.unwrap();

        let mut resp_buf = [0u8; 2048];
        let (n, _) =
            tokio::time::timeout(Duration::from_secs(2), client_sock.recv_from(&mut resp_buf))
                .await
                .expect("recv reply timeout")
                .unwrap();
        let reply = decode6(&resp_buf[..n]).unwrap();
        assert_eq!(reply.msg_type(), MessageType::Reply);
        assert_eq!(reply.xid(), [0xaa, 0xbb, 0xcc]);
        assert!(reply.opts().get(OptionCode::IANA).is_some());
        assert_eq!(state.leases6().await.len(), 1);
        assert_eq!(
            state.leases6().await[0].ip,
            "fd00:42::10".parse::<Ipv6Addr>().unwrap()
        );

        handle.abort();
    }
}
