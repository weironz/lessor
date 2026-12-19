use super::SqliteStore;
use dhcproto::v4::{DhcpOption, Message, MessageType, Opcode};
use lessor_core::{
    ClientId, DropReason, LeaseState, LeaseStore, MacAddr, MemoryStore, Range, RecvCtx,
    Reservation, Scope, ScopeId, ServerConfig, handle,
};
use std::{net::Ipv4Addr, path::Path};

const SCOPE: ScopeId = ScopeId(1);

fn ip(last: u8) -> Ipv4Addr {
    Ipv4Addr::new(192, 0, 2, last)
}

fn mac(client: u8) -> MacAddr {
    MacAddr([2, 0, 0, 0, 0, client])
}

fn config() -> ServerConfig {
    let mut scope = Scope::new(1, "pxe", ip(0), 24);
    scope.pools = vec![Range::new(ip(10), ip(12)).unwrap()];
    scope.lease_secs = 3600;
    scope.offer_secs = 30;
    ServerConfig::new(vec![scope])
}

fn packet(kind: MessageType, client: u8, want: Option<Ipv4Addr>) -> Message {
    let mut msg = Message::default();
    msg.set_opcode(Opcode::BootRequest)
        .set_chaddr(&mac(client).0);
    msg.opts_mut().insert(DhcpOption::MessageType(kind));
    if let Some(wanted) = want {
        msg.opts_mut()
            .insert(DhcpOption::RequestedIpAddress(wanted));
        msg.opts_mut().insert(DhcpOption::ServerIdentifier(ip(1)));
    }
    msg
}

fn ctx(now: u64) -> RecvCtx {
    RecvCtx {
        now,
        server_ip: ip(1),
    }
}

fn both_backends(mut check: impl FnMut(&mut dyn LeaseStore)) {
    check(&mut MemoryStore::new());
    check(&mut SqliteStore::open(Path::new(":memory:")).unwrap());
}

fn bind(cfg: &ServerConfig, store: &mut dyn LeaseStore) {
    let offer = handle(cfg, store, &packet(MessageType::Discover, 1, None), ctx(0));
    assert_eq!(offer.reply().unwrap().msg.yiaddr(), ip(10));
    let request = packet(MessageType::Request, 1, Some(ip(10)));
    let ack = handle(cfg, store, &request, ctx(1));
    assert_eq!(
        ack.reply().unwrap().msg.opts().msg_type(),
        Some(MessageType::Ack)
    );
}

#[test]
fn repeated_discovery_preserves_the_lease_until_its_acked_expiration() {
    both_backends(|store| {
        let cfg = config();
        bind(&cfg, store);
        let before = store.get_by_ip(SCOPE, ip(10)).unwrap();
        let retry = handle(
            &cfg,
            store,
            &packet(MessageType::Discover, 1, None),
            ctx(10),
        );
        assert_eq!(retry.reply().unwrap().msg.yiaddr(), ip(10));
        assert_eq!(before.state, LeaseState::Bound);
        assert_eq!(before.expires_at, 3601);
        assert_eq!(store.get_by_ip(SCOPE, ip(10)).unwrap(), before);
        let other = handle(
            &cfg,
            store,
            &packet(MessageType::Discover, 2, None),
            ctx(41),
        );
        assert_ne!(other.reply().unwrap().msg.yiaddr(), ip(10));
    });
}

#[test]
fn rejected_request_leaves_the_pool_unchanged() {
    both_backends(|store| {
        let cfg = config();
        bind(&cfg, store);
        let before = store.all();
        for wanted in [ip(10), ip(200)] {
            let request = packet(MessageType::Request, 2, Some(wanted));
            let nak = handle(&cfg, store, &request, ctx(5));
            assert_eq!(
                nak.reply().unwrap().msg.opts().msg_type(),
                Some(MessageType::Nak)
            );
            assert_eq!(store.all(), before);
        }
    });
}

#[test]
fn reservation_respects_the_prior_owners_ack() {
    both_backends(|store| {
        let mut cfg = config();
        bind(&cfg, store);
        cfg.scopes[0].reservations.push(Reservation {
            client: ClientId::Mac(mac(2)),
            ip: ip(10),
            hostname: None,
            boot: None,
        });
        let before = store.all();
        let discover = packet(MessageType::Discover, 2, None);
        assert!(handle(&cfg, store, &discover, ctx(4)).reply().is_none());
        let request = packet(MessageType::Request, 2, Some(ip(10)));
        let nak = handle(&cfg, store, &request, ctx(5));
        assert_eq!(
            nak.reply().unwrap().msg.opts().msg_type(),
            Some(MessageType::Nak)
        );
        assert_eq!(store.all(), before);
        let ack = handle(&cfg, store, &request, ctx(3601));
        assert_eq!(
            ack.reply().unwrap().msg.opts().msg_type(),
            Some(MessageType::Ack)
        );
        assert_eq!(
            store.get_by_ip(SCOPE, ip(10)).unwrap().client,
            ClientId::Mac(mac(2))
        );
    });
}

#[test]
fn declined_address_stays_quarantined_after_client_receives_another_offer() {
    both_backends(|store| {
        let cfg = config();
        bind(&cfg, store);
        let decline = packet(MessageType::Decline, 1, Some(ip(10)));
        handle(&cfg, store, &decline, ctx(6));
        let next = handle(&cfg, store, &packet(MessageType::Discover, 1, None), ctx(7));
        assert_ne!(next.reply().unwrap().msg.yiaddr(), ip(10));
        assert_eq!(
            store.get_by_ip(SCOPE, ip(10)).unwrap().state,
            LeaseState::Declined
        );
        let other = handle(&cfg, store, &packet(MessageType::Discover, 2, None), ctx(8));
        assert_ne!(other.reply().unwrap().msg.yiaddr(), ip(10));
    });
}

#[test]
fn sqlite_reopen_protects_the_committed_lease_and_preserves_creation_on_renewal() {
    use std::{
        fs,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };
    // Keep the database and any WAL/SHM siblings isolated even if an assertion fails.
    struct TestDirectory(PathBuf);
    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "lessor-lease-reopen-{}-{stamp}",
        std::process::id()
    ));
    fs::create_dir(&dir).unwrap();
    let dir = TestDirectory(dir);
    let path = dir.0.join("leases.db");
    let cfg = config();
    let before = {
        let mut first = SqliteStore::open(&path).unwrap();
        let offer = handle(
            &cfg,
            &mut first,
            &packet(MessageType::Discover, 1, None),
            ctx(100),
        );
        let request = packet(
            MessageType::Request,
            1,
            Some(offer.reply().unwrap().msg.yiaddr()),
        );
        assert_eq!(
            handle(&cfg, &mut first, &request, ctx(101))
                .reply()
                .unwrap()
                .msg
                .opts()
                .msg_type(),
            Some(MessageType::Ack)
        );
        first.get_by_ip(SCOPE, ip(10)).unwrap()
    };
    let mut reopened = SqliteStore::open(&path).unwrap();
    assert_eq!(before.created_at, 100);
    assert_eq!(reopened.get_by_ip(SCOPE, ip(10)).unwrap(), before);
    let other = packet(MessageType::Request, 2, Some(ip(10)));
    assert_eq!(
        handle(&cfg, &mut reopened, &other, ctx(1800))
            .reply()
            .unwrap()
            .msg
            .opts()
            .msg_type(),
        Some(MessageType::Nak)
    );
    assert_eq!(reopened.all(), vec![before.clone()]);
    let mut renew = packet(MessageType::Request, 1, None);
    renew.set_ciaddr(ip(10));
    let ack = handle(&cfg, &mut reopened, &renew, ctx(1901));
    assert_eq!(
        ack.reply().unwrap().msg.opts().msg_type(),
        Some(MessageType::Ack)
    );
    let after = reopened.get_by_ip(SCOPE, ip(10)).unwrap();
    assert_eq!(after.client, before.client);
    assert_eq!(after.created_at, before.created_at);
    assert_eq!(after.state, LeaseState::Bound);
    assert_eq!(after.expires_at, 5501);
}

#[test]
fn expired_unused_offer_does_not_hide_the_clients_original_binding() {
    both_backends(|store| {
        let mut cfg = config();
        let original = packet(MessageType::Request, 1, Some(ip(12)));
        assert_eq!(
            handle(&cfg, store, &original, ctx(1))
                .reply()
                .unwrap()
                .msg
                .opts()
                .msg_type(),
            Some(MessageType::Ack)
        );
        cfg.scopes[0].reservations.push(Reservation {
            client: ClientId::Mac(mac(1)),
            ip: ip(11),
            hostname: None,
            boot: None,
        });
        let discover = packet(MessageType::Discover, 1, None);
        assert_eq!(
            handle(&cfg, store, &discover, ctx(10))
                .reply()
                .unwrap()
                .msg
                .yiaddr(),
            ip(11)
        );
        // The temporary reservation was withdrawn; the client never acknowledged its OFFER.
        cfg.scopes[0].reservations.clear();
        store.reap(50);
        assert_eq!(
            handle(&cfg, store, &discover, ctx(51))
                .reply()
                .unwrap()
                .msg
                .yiaddr(),
            ip(12)
        );
    });
}

#[test]
fn sqlite_write_error_drops_discover_and_request_for_dynamic_and_reserved_ips() {
    let mut db = SqliteStore::open(Path::new(":memory:")).unwrap();
    db.lock().pragma_update(None, "query_only", true).unwrap();
    let mut cfg = config();
    for reserved in [false, true] {
        if reserved {
            cfg.scopes[0].reservations.push(Reservation {
                client: ClientId::Mac(mac(1)),
                ip: ip(10),
                hostname: None,
                boot: None,
            });
        }
        for msg in [
            packet(MessageType::Discover, 1, None),
            packet(MessageType::Request, 1, Some(ip(10))),
        ] {
            assert_eq!(
                handle(&cfg, &mut db, &msg, ctx(0)).drop_reason(),
                Some(DropReason::StorageUnavailable)
            );
        }
    }
    assert!(db.all().is_empty());
}

#[tokio::test]
async fn adding_a_conflicting_reservation_preserves_the_config_and_lease() {
    use crate::{
        config::Config,
        state::{AppState, Store},
    };
    for store in [
        Store::Memory(MemoryStore::new()),
        Store::Sqlite(SqliteStore::open(Path::new(":memory:")).unwrap()),
    ] {
        let state = AppState::new(Config {
            scopes: config().scopes,
            listeners: Vec::new(),
            discovery: Default::default(),
            ..Default::default()
        })
        .with_store(store);
        state
            .handle_packet(&packet(MessageType::Discover, 1, None), ip(1))
            .await;
        let ack = state
            .handle_packet(&packet(MessageType::Request, 1, Some(ip(10))), ip(1))
            .await;
        assert_eq!(
            ack.reply().unwrap().msg.opts().msg_type(),
            Some(MessageType::Ack)
        );
        let before = state.leases().await;
        let reservation = Reservation {
            client: ClientId::Mac(mac(2)),
            ip: ip(10),
            hostname: None,
            boot: None,
        };
        assert!(state.add_reservation(SCOPE, reservation).await.is_err());
        assert_eq!(state.leases().await, before);
        assert!(
            state.scopes_and_listeners().await.0[0]
                .reservations
                .is_empty()
        );
    }
}

#[test]
fn both_backends_support_mac_reservation_fallback_and_same_mac_takeover() {
    both_backends(|store| {
        let mut cfg = config();
        let res_ip = ip(12);
        let hw = mac(1);

        // 先按裸 MAC 拿到动态池 .10
        bind(&cfg, store);
        assert_eq!(store.get_by_ip(SCOPE, ip(10)).unwrap().mac, Some(hw));

        // 再配置静态保留 .12 并让同一硬件 MAC 切换为 RFC 4361 DUID 来请求
        cfg.scopes[0].reservations.push(Reservation {
            client: ClientId::Mac(hw),
            ip: res_ip,
            hostname: Some("b200".into()),
            boot: None,
        });
        let duid = vec![0xff, 0x01, 0x02, 0x03, 0x04];
        let mut disc = packet(MessageType::Discover, 1, None);
        disc.opts_mut()
            .insert(DhcpOption::ClientIdentifier(duid.clone()));
        let offer_out = handle(&cfg, store, &disc, ctx(20));
        let offer = offer_out.reply().unwrap();
        assert_eq!(offer.msg.yiaddr(), res_ip);
        assert!(store.get_by_ip(SCOPE, ip(10)).is_some());

        let mut req = packet(MessageType::Request, 1, Some(res_ip));
        req.opts_mut()
            .insert(DhcpOption::ClientIdentifier(duid.clone()));
        let ack_out = handle(&cfg, store, &req, ctx(21));
        let ack = ack_out.reply().unwrap();
        assert_eq!(ack.msg.opts().msg_type(), Some(MessageType::Ack));
        assert!(store.get_by_ip(SCOPE, ip(10)).is_none(), "旧动态租约应回收");
        let after = store.get_by_ip(SCOPE, res_ip).unwrap();
        assert_eq!(after.client, ClientId::Opt61(duid.clone()));
        assert_eq!(after.mac, Some(hw));

        // 同一 MAC 再次切换回裸 MAC（例如下次重启回到 UEFI），仍平滑接管保留 IP
        let back_disc = packet(MessageType::Discover, 1, None);
        assert_eq!(
            handle(&cfg, store, &back_disc, ctx(30))
                .reply()
                .unwrap()
                .msg
                .yiaddr(),
            res_ip
        );
        assert_eq!(
            store.get_by_ip(SCOPE, res_ip).unwrap().state,
            LeaseState::Bound
        );
        let back_req = packet(MessageType::Request, 1, Some(res_ip));
        let back_ack_out = handle(&cfg, store, &back_req, ctx(31));
        let back_ack = back_ack_out.reply().unwrap();
        assert_eq!(back_ack.msg.opts().msg_type(), Some(MessageType::Ack));
        assert_eq!(store.all().len(), 1);
        assert_eq!(
            store.get_by_ip(SCOPE, res_ip).unwrap().client,
            ClientId::Mac(hw)
        );
    });
}

#[test]
fn both_backends_support_option82_port_reservation_and_hardware_swap_takeover() {
    use dhcproto::v4::relay::{RelayAgentInformation, RelayInfo};

    let with_port = |mut msg: Message, port: &[u8]| -> Message {
        let mut info = RelayAgentInformation::default();
        info.insert(RelayInfo::AgentCircuitId(port.to_vec()));
        msg.opts_mut()
            .insert(DhcpOption::RelayAgentInformation(info));
        msg
    };

    both_backends(|store| {
        let mut cfg = config();
        let res_ip = ip(50);
        cfg.scopes[0].reservations.push(Reservation {
            client: ClientId::CircuitId(b"Ethernet1/17".to_vec()),
            ip: res_ip,
            hostname: Some("rack1-u17".into()),
            boot: None,
        });

        // 1. 旧服务器 MAC 1 接入 Ethernet1/17，获取并绑定 .50
        let d1 = with_port(packet(MessageType::Discover, 1, None), b"Ethernet1/17");
        assert_eq!(
            handle(&cfg, store, &d1, ctx(100))
                .reply()
                .unwrap()
                .msg
                .yiaddr(),
            res_ip
        );
        let r1 = with_port(
            packet(MessageType::Request, 1, Some(res_ip)),
            b"Ethernet1/17",
        );
        assert_eq!(
            handle(&cfg, store, &r1, ctx(101))
                .reply()
                .unwrap()
                .msg
                .opts()
                .msg_type(),
            Some(MessageType::Ack)
        );
        let bound_old = store.get_by_ip(SCOPE, res_ip).unwrap();
        assert_eq!(bound_old.state, LeaseState::Bound);
        assert_eq!(bound_old.client, ClientId::Mac(mac(1)));

        // 旧服务器重发 DISCOVER 时原 Bound 租约保持不被降级成 Offered
        assert_eq!(
            handle(&cfg, store, &d1, ctx(110))
                .reply()
                .unwrap()
                .msg
                .yiaddr(),
            res_ip
        );
        assert_eq!(store.get_by_ip(SCOPE, res_ip).unwrap(), bound_old);

        // 2. 硬件更换：全新 MAC 2 + 全新 Option 61 DUID 接入同一端口 Ethernet1/17
        let duid = vec![0xff, 0x09, 0x08, 0x07, 0x06];
        let mut d2 = with_port(packet(MessageType::Discover, 2, None), b"Ethernet1/17");
        d2.opts_mut()
            .insert(DhcpOption::ClientIdentifier(duid.clone()));
        let off2 = handle(&cfg, store, &d2, ctx(200)).reply().unwrap().clone();
        assert_eq!(off2.msg.yiaddr(), res_ip);

        let mut r2 = with_port(
            packet(MessageType::Request, 2, Some(res_ip)),
            b"Ethernet1/17",
        );
        r2.opts_mut()
            .insert(DhcpOption::ClientIdentifier(duid.clone()));
        let ack2 = handle(&cfg, store, &r2, ctx(201)).reply().unwrap().clone();
        assert_eq!(ack2.msg.opts().msg_type(), Some(MessageType::Ack));
        assert_eq!(ack2.msg.yiaddr(), res_ip);

        let after = store.get_by_ip(SCOPE, res_ip).unwrap();
        assert_eq!(after.state, LeaseState::Bound);
        assert_eq!(after.client, ClientId::Opt61(duid.clone()));
        assert_eq!(after.mac, Some(mac(2)));
        assert_eq!(store.all().len(), 1);
        assert!(store.get_by_client(SCOPE, &ClientId::Mac(mac(1))).is_none());

        // 3. 若该地址正被 DECLINE 隔离，端口保留仍不得覆盖隔离记录
        let mut dec = packet(MessageType::Decline, 2, Some(res_ip));
        dec.opts_mut().insert(DhcpOption::ClientIdentifier(duid));
        handle(&cfg, store, &dec, ctx(300));
        assert_eq!(
            store.get_by_ip(SCOPE, res_ip).unwrap().state,
            LeaseState::Declined
        );
        let d3 = with_port(packet(MessageType::Discover, 3, None), b"Ethernet1/17");
        assert_eq!(
            handle(&cfg, store, &d3, ctx(301)).drop_reason(),
            Some(DropReason::PoolExhausted)
        );
    });
}
