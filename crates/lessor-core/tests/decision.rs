//! 报文决策的行为测试 —— 覆盖 RFC 2131 §4.3 里每条容易写错的规则。

use std::net::Ipv4Addr;

use dhcproto::v4::{DhcpOption, Flags, Message, MessageType, Opcode, OptionCode};

use lessor_core::addr::Range;
use lessor_core::lease::{Lease, LeaseState};
use lessor_core::scope::Reservation;
use lessor_core::{
    ClientId, DropReason, LeaseStore, MacAddr, MemoryStore, RecvCtx, ReplyDest, Scope, ScopeId,
    ServerConfig, handle,
};

const SERVER: Ipv4Addr = Ipv4Addr::new(192, 168, 88, 1);
const SID: ScopeId = ScopeId(1);

fn ip(d: u8) -> Ipv4Addr {
    Ipv4Addr::new(192, 168, 88, d)
}

fn mac(n: u8) -> [u8; 6] {
    [0xac, 0x1f, 0x6b, 0, 0, n]
}

fn lab_scope() -> Scope {
    let mut s = Scope::new(1, "lab", Ipv4Addr::new(192, 168, 88, 0), 24);
    s.pools = vec![Range::new(ip(10), ip(12)).unwrap()];
    s.router = Some(SERVER);
    s.dns = vec![Ipv4Addr::new(223, 5, 5, 5)];
    s.lease_secs = 3600;
    s.offer_secs = 30;
    s.decline_quarantine_secs = 600;
    s
}

fn cfg() -> ServerConfig {
    ServerConfig::new(vec![lab_scope()])
}

fn ctx(now: u64) -> RecvCtx {
    RecvCtx {
        now,
        server_ip: SERVER,
    }
}

/// 构造一个客户端请求。
fn req(kind: MessageType, client: u8) -> Message {
    let mut m = Message::default();
    m.set_opcode(Opcode::BootRequest)
        .set_xid(0xDEAD_BEEF)
        .set_flags(Flags::default().set_broadcast())
        .set_chaddr(&mac(client));
    m.opts_mut().insert(DhcpOption::MessageType(kind));
    m
}

fn msg_type(m: &Message) -> MessageType {
    m.opts().msg_type().expect("应答必须带 option 53")
}

#[test]
fn replies_echo_the_client_identifier_only_when_supplied() {
    let cfg = cfg();
    for id in [None, Some(vec![0xff, 4, 3, 2, 1])] {
        let mut store = MemoryStore::new();
        for (mut msg, expected) in [
            (req(MessageType::Discover, 1), MessageType::Offer),
            (request_selecting(1, ip(10), SERVER), MessageType::Ack),
            (
                request_selecting(1, Ipv4Addr::new(10, 1, 2, 3), SERVER),
                MessageType::Nak,
            ),
        ] {
            if let Some(raw) = &id {
                msg.opts_mut()
                    .insert(DhcpOption::ClientIdentifier(raw.clone()));
            }
            let result = handle(&cfg, &mut store, &msg, ctx(0));
            let reply = &result.reply().unwrap().msg;
            assert_eq!(msg_type(reply), expected);
            assert_eq!(
                reply.opts().get(OptionCode::ClientIdentifier),
                msg.opts().get(OptionCode::ClientIdentifier)
            );
        }
    }
}

fn opt_u32(m: &Message, code: OptionCode) -> Option<u32> {
    match m.opts().get(code) {
        Some(DhcpOption::AddressLeaseTime(v)) => Some(*v),
        Some(DhcpOption::Renewal(v)) => Some(*v),
        Some(DhcpOption::Rebinding(v)) => Some(*v),
        _ => None,
    }
}

fn bound(ip_addr: Ipv4Addr, client: u8, expires: u64) -> Lease {
    Lease {
        ip: ip_addr,
        client: ClientId::Mac(MacAddr(mac(client))),
        mac: Some(MacAddr(mac(client))),
        scope_id: SID,
        state: LeaseState::Bound,
        expires_at: expires,
        hostname: None,
        vendor_class: None,
        created_at: 0,
        last_seen: 0,
    }
}

// ---------- DISCOVER ----------

#[test]
fn discover_gets_offer_with_scope_options() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    let out = handle(&c, &mut t, &req(MessageType::Discover, 1), ctx(100));
    let r = out.reply().expect("应当回 OFFER");

    assert_eq!(msg_type(&r.msg), MessageType::Offer);
    assert_eq!(r.msg.yiaddr(), ip(10));
    assert_eq!(r.msg.opcode(), Opcode::BootReply);
    assert_eq!(r.msg.xid(), 0xDEAD_BEEF, "xid 必须原样带回");
    assert_eq!(r.scope_id, SID);
    assert_eq!(
        r.msg.opts().get(OptionCode::SubnetMask),
        Some(&DhcpOption::SubnetMask(Ipv4Addr::new(255, 255, 255, 0)))
    );
    assert_eq!(
        r.msg.opts().get(OptionCode::Router),
        Some(&DhcpOption::Router(vec![SERVER]))
    );
    assert_eq!(opt_u32(&r.msg, OptionCode::AddressLeaseTime), Some(3600));
    assert_eq!(
        opt_u32(&r.msg, OptionCode::Renewal),
        Some(1800),
        "T1 = 一半"
    );
    assert_eq!(
        opt_u32(&r.msg, OptionCode::Rebinding),
        Some(3150),
        "T2 = 7/8"
    );
}

#[test]
fn offer_is_a_short_lived_placeholder() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    handle(&c, &mut t, &req(MessageType::Discover, 1), ctx(100));

    let l = t.get_by_ip(SID, ip(10)).expect("OFFER 应当占位");
    assert_eq!(l.state, LeaseState::Offered);
    assert_eq!(l.expires_at, 130, "占位只保留 offer_secs，不是整个租期");
}

#[test]
fn concurrent_discovers_get_different_addresses() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    let a = handle(&c, &mut t, &req(MessageType::Discover, 1), ctx(0));
    let b = handle(&c, &mut t, &req(MessageType::Discover, 2), ctx(0));
    assert_ne!(
        a.reply().unwrap().msg.yiaddr(),
        b.reply().unwrap().msg.yiaddr(),
        "占位机制必须防止重复分配"
    );
}

#[test]
fn pool_exhaustion_is_silent_not_nak() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    for i in 1..=3 {
        handle(&c, &mut t, &req(MessageType::Discover, i), ctx(0));
    }
    let out = handle(&c, &mut t, &req(MessageType::Discover, 9), ctx(0));
    assert_eq!(
        out.drop_reason(),
        Some(DropReason::PoolExhausted),
        "池满时应沉默，让客户端去问别的服务器"
    );
}

// ---------- REQUEST ----------

fn request_selecting(client: u8, want: Ipv4Addr, server: Ipv4Addr) -> Message {
    let mut m = req(MessageType::Request, client);
    m.opts_mut().insert(DhcpOption::RequestedIpAddress(want));
    m.opts_mut().insert(DhcpOption::ServerIdentifier(server));
    m
}

#[test]
fn request_selecting_us_gets_ack_and_binds() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    handle(&c, &mut t, &req(MessageType::Discover, 1), ctx(0));
    let out = handle(&c, &mut t, &request_selecting(1, ip(10), SERVER), ctx(0));
    let r = out.reply().expect("应当回 ACK");

    assert_eq!(msg_type(&r.msg), MessageType::Ack);
    assert_eq!(r.msg.yiaddr(), ip(10));
    let l = t.get_by_ip(SID, ip(10)).unwrap();
    assert_eq!(l.state, LeaseState::Bound);
    assert_eq!(l.expires_at, 3600);
}

#[test]
fn request_selecting_another_server_releases_our_offer() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    handle(&c, &mut t, &req(MessageType::Discover, 1), ctx(0));
    assert!(t.get_by_ip(SID, ip(10)).is_some());

    let other = Ipv4Addr::new(192, 168, 88, 254);
    let out = handle(&c, &mut t, &request_selecting(1, ip(10), other), ctx(0));

    assert_eq!(out.drop_reason(), Some(DropReason::ChoseAnotherServer));
    assert!(
        t.get_by_ip(SID, ip(10)).is_none(),
        "占位必须释放，否则地址会被白白占住"
    );
}

#[test]
fn request_for_foreign_subnet_gets_nak() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    // 地址不在本子网，但报文本身是从本网段收到的
    let mut m = req(MessageType::Request, 1);
    m.opts_mut()
        .insert(DhcpOption::RequestedIpAddress(Ipv4Addr::new(10, 9, 9, 9)));
    m.opts_mut().insert(DhcpOption::ServerIdentifier(SERVER));

    let out = handle(&c, &mut t, &m, ctx(0));
    let r = out.reply().expect("应当回 NAK");
    assert_eq!(msg_type(&r.msg), MessageType::Nak);
    assert!(r.msg.yiaddr().is_unspecified(), "NAK 的 yiaddr 必须为 0");
    assert_eq!(r.dest, ReplyDest::Broadcast, "NAK 必须广播");
}

#[test]
fn request_for_someone_elses_address_gets_nak() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    t.insert(bound(ip(10), 1, 9999));
    let out = handle(&c, &mut t, &request_selecting(2, ip(10), SERVER), ctx(0));
    assert_eq!(
        msg_type(&out.reply().expect("应当回 NAK").msg),
        MessageType::Nak
    );
}

#[test]
fn renewing_via_ciaddr_gets_ack_and_unicast() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    t.insert(bound(ip(11), 1, 1000));

    // RENEWING：没有 option 50 和 54，地址放在 ciaddr
    let mut m = req(MessageType::Request, 1);
    m.set_ciaddr(ip(11)).set_flags(Flags::default());

    let out = handle(&c, &mut t, &m, ctx(500));
    let r = out.reply().expect("应当回 ACK");
    assert_eq!(msg_type(&r.msg), MessageType::Ack);
    assert_eq!(r.msg.yiaddr(), ip(11));
    assert_eq!(r.dest, ReplyDest::Unicast(ip(11)), "续租应单播回客户端");
    assert_eq!(t.get_by_ip(SID, ip(11)).unwrap().expires_at, 500 + 3600);
}

#[test]
fn renewal_preserves_the_original_created_at() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    let mut l = bound(ip(11), 1, 1000);
    l.created_at = 42;
    t.insert(l);

    let mut m = req(MessageType::Request, 1);
    m.set_ciaddr(ip(11));
    handle(&c, &mut t, &m, ctx(500));

    let l = t.get_by_ip(SID, ip(11)).unwrap();
    assert_eq!(l.created_at, 42, "首次分配时间不该被续租重置");
    assert_eq!(l.last_seen, 500);
}

#[test]
fn request_without_address_information_gets_nak() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    let out = handle(&c, &mut t, &req(MessageType::Request, 1), ctx(0));
    assert_eq!(
        msg_type(&out.reply().expect("应当回 NAK").msg),
        MessageType::Nak
    );
}

#[test]
fn client_requested_lease_is_capped_by_scope() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    let mut m = request_selecting(1, ip(10), SERVER);
    m.opts_mut().insert(DhcpOption::AddressLeaseTime(86400));
    let out = handle(&c, &mut t, &m, ctx(0));
    assert_eq!(
        opt_u32(&out.reply().unwrap().msg, OptionCode::AddressLeaseTime),
        Some(3600),
        "客户端不能要到超过作用域上限的租期"
    );
}

// ---------- DECLINE / RELEASE ----------

#[test]
fn decline_quarantines_the_address() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    let mut m = req(MessageType::Decline, 1);
    m.opts_mut().insert(DhcpOption::RequestedIpAddress(ip(10)));

    let out = handle(&c, &mut t, &m, ctx(100));
    assert!(out.reply().is_none(), "DECLINE 不需要回应");

    let l = t.get_by_ip(SID, ip(10)).unwrap();
    assert_eq!(l.state, LeaseState::Declined);
    assert_eq!(l.expires_at, 700, "隔离到 now + decline_quarantine_secs");

    // 隔离期内不能再发出去
    let out = handle(&c, &mut t, &req(MessageType::Discover, 2), ctx(100));
    assert_eq!(out.reply().unwrap().msg.yiaddr(), ip(11));
}

#[test]
fn release_frees_the_lease() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    t.insert(bound(ip(10), 1, 9999));

    let mut m = req(MessageType::Release, 1);
    m.set_ciaddr(ip(10));
    handle(&c, &mut t, &m, ctx(0));
    assert!(t.get_by_ip(SID, ip(10)).is_none());
}

#[test]
fn release_from_wrong_client_is_ignored() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    t.insert(bound(ip(10), 1, 9999));

    // 客户端 2 试图归还客户端 1 的地址
    let mut m = req(MessageType::Release, 2);
    m.set_ciaddr(ip(10));
    let out = handle(&c, &mut t, &m, ctx(0));

    assert_eq!(out.drop_reason(), Some(DropReason::ReleaseNotOwned));
    assert!(
        t.get_by_ip(SID, ip(10)).is_some(),
        "伪造的 RELEASE 不能清掉别人的租约"
    );
}

// ---------- INFORM ----------

#[test]
fn inform_returns_options_without_a_lease() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    let mut m = req(MessageType::Inform, 1);
    m.set_ciaddr(Ipv4Addr::new(192, 168, 88, 77));

    let out = handle(&c, &mut t, &m, ctx(0));
    let r = out.reply().expect("应当回 ACK");
    assert_eq!(msg_type(&r.msg), MessageType::Ack);
    assert!(r.msg.yiaddr().is_unspecified(), "INFORM 不分配地址");
    assert!(
        r.msg.opts().get(OptionCode::AddressLeaseTime).is_none(),
        "INFORM 的应答不能带租期"
    );
    assert!(r.msg.opts().get(OptionCode::SubnetMask).is_some());
    assert!(t.is_empty(), "INFORM 不应产生租约");
}

// ---------- 客户端标识 ----------

#[test]
fn option_61_takes_precedence_over_chaddr() {
    let (c, mut t) = (cfg(), MemoryStore::new());

    // 同一个 option 61，但 chaddr 不同 —— 应视为同一个客户端
    // （PXE 固件与操作系统的常见情形）
    let id = vec![0xff, 1, 2, 3, 4];
    let mut a = req(MessageType::Discover, 1);
    a.opts_mut()
        .insert(DhcpOption::ClientIdentifier(id.clone()));
    let mut b = req(MessageType::Discover, 99);
    b.opts_mut().insert(DhcpOption::ClientIdentifier(id));

    let ra = handle(&c, &mut t, &a, ctx(0));
    let rb = handle(&c, &mut t, &b, ctx(0));
    assert_eq!(
        ra.reply().unwrap().msg.yiaddr(),
        rb.reply().unwrap().msg.yiaddr(),
        "同一 option 61 应拿到同一地址"
    );
    assert_eq!(t.len(), 1);
}

#[test]
fn client_with_neither_mac_nor_option_61_is_dropped() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    let mut m = Message::default();
    m.set_opcode(Opcode::BootRequest).set_chaddr(&[0u8; 6]);
    m.opts_mut()
        .insert(DhcpOption::MessageType(MessageType::Discover));

    let out = handle(&c, &mut t, &m, ctx(0));
    assert_eq!(out.drop_reason(), Some(DropReason::UnidentifiableClient));
}

#[test]
fn vendor_class_is_recorded_on_the_lease() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    let mut m = req(MessageType::Discover, 1);
    m.opts_mut().insert(DhcpOption::ClassIdentifier(
        b"PXEClient:Arch:00007:UNDI:003016".to_vec(),
    ));

    handle(&c, &mut t, &m, ctx(0));
    let l = t.get_by_ip(SID, ip(10)).unwrap();
    assert_eq!(
        l.vendor_class.as_deref(),
        Some("PXEClient:Arch:00007:UNDI:003016")
    );
    assert!(l.is_pxe(), "应能识别出这是 PXE 客户端");
}

// ---------- 保留 ----------

#[test]
fn reservation_is_honoured_end_to_end() {
    let mut s = lab_scope();
    s.reservations = vec![Reservation {
        client: ClientId::Mac(MacAddr(mac(7))),
        ip: ip(12),
        hostname: Some("bmc-07".into()),
        boot: None,
    }];
    let c = ServerConfig::new(vec![s]);
    let mut t = MemoryStore::new();

    let out = handle(&c, &mut t, &req(MessageType::Discover, 7), ctx(0));
    assert_eq!(out.reply().unwrap().msg.yiaddr(), ip(12));

    let out = handle(&c, &mut t, &request_selecting(7, ip(12), SERVER), ctx(0));
    assert_eq!(msg_type(&out.reply().unwrap().msg), MessageType::Ack);
}

// ---------- 多作用域 ----------

fn two_scope_cfg() -> ServerConfig {
    let mut a = lab_scope(); // 192.168.88.0/24, id 1
    a.name = "net-a".into();

    let mut b = Scope::new(2, "net-b", Ipv4Addr::new(10, 20, 0, 0), 24);
    b.pools = vec![Range::new(Ipv4Addr::new(10, 20, 0, 50), Ipv4Addr::new(10, 20, 0, 60)).unwrap()];
    b.router = Some(Ipv4Addr::new(10, 20, 0, 1));

    ServerConfig::new(vec![a, b])
}

#[test]
fn scope_is_selected_by_the_receiving_interface() {
    let (c, mut t) = (two_scope_cfg(), MemoryStore::new());

    let out = handle(&c, &mut t, &req(MessageType::Discover, 1), ctx(0));
    let r = out.reply().unwrap();
    assert_eq!(r.scope_id, ScopeId(1));
    assert_eq!(r.msg.yiaddr(), ip(10));

    // 换一块网卡收包 —— 应当落到另一个作用域
    let out = handle(
        &c,
        &mut t,
        &req(MessageType::Discover, 2),
        RecvCtx {
            now: 0,
            server_ip: Ipv4Addr::new(10, 20, 0, 1),
        },
    );
    let r = out.reply().unwrap();
    assert_eq!(r.scope_id, ScopeId(2));
    assert_eq!(r.msg.yiaddr(), Ipv4Addr::new(10, 20, 0, 50));
}

#[test]
fn relayed_request_selects_scope_by_giaddr_and_replies_to_relay() {
    let (c, mut t) = (two_scope_cfg(), MemoryStore::new());
    let relay = Ipv4Addr::new(10, 20, 0, 1);

    // 报文从 88 网段的网卡进来，但 giaddr 指向 10.20 网段
    let mut m = req(MessageType::Discover, 1);
    m.set_giaddr(relay);

    let out = handle(&c, &mut t, &m, ctx(0));
    let r = out.reply().unwrap();
    assert_eq!(r.scope_id, ScopeId(2), "跨网段时必须按 giaddr 选作用域");
    assert_eq!(r.msg.yiaddr(), Ipv4Addr::new(10, 20, 0, 50));
    assert_eq!(r.dest, ReplyDest::Relay(relay));
    assert_eq!(r.msg.giaddr(), relay, "giaddr 必须原样带回");
}

#[test]
fn request_from_an_unknown_network_is_dropped() {
    let (c, mut t) = (two_scope_cfg(), MemoryStore::new());
    let out = handle(
        &c,
        &mut t,
        &req(MessageType::Discover, 1),
        RecvCtx {
            now: 0,
            server_ip: Ipv4Addr::new(172, 16, 9, 1),
        },
    );
    assert_eq!(out.drop_reason(), Some(DropReason::NoMatchingScope));
}

#[test]
fn a_disabled_scope_serves_nobody() {
    let mut s = lab_scope();
    s.enabled = false;
    let c = ServerConfig::new(vec![s]);
    let mut t = MemoryStore::new();

    let out = handle(&c, &mut t, &req(MessageType::Discover, 1), ctx(0));
    assert_eq!(out.drop_reason(), Some(DropReason::ScopeDisabled));
    assert!(t.is_empty(), "禁用的作用域不应产生任何租约");
}

#[test]
fn leases_carry_the_scope_that_issued_them() {
    let (c, mut t) = (two_scope_cfg(), MemoryStore::new());
    handle(&c, &mut t, &req(MessageType::Discover, 1), ctx(0));
    handle(
        &c,
        &mut t,
        &req(MessageType::Discover, 2),
        RecvCtx {
            now: 0,
            server_ip: Ipv4Addr::new(10, 20, 0, 1),
        },
    );

    assert_eq!(
        t.get_by_ip(ScopeId(1), ip(10)).unwrap().scope_id,
        ScopeId(1)
    );
    assert_eq!(
        t.get_by_ip(ScopeId(2), Ipv4Addr::new(10, 20, 0, 50))
            .unwrap()
            .scope_id,
        ScopeId(2)
    );
    assert_eq!(t.len(), 2);
}

// ---------- 畸形报文 ----------

#[test]
fn message_without_option_53_is_ignored() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    let mut m = Message::default();
    m.set_opcode(Opcode::BootRequest).set_chaddr(&mac(1));
    assert_eq!(
        handle(&c, &mut t, &m, ctx(0)).drop_reason(),
        Some(DropReason::NoMessageType)
    );
}

#[test]
fn bootreply_from_a_rogue_is_ignored() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    let mut m = req(MessageType::Discover, 1);
    m.set_opcode(Opcode::BootReply);
    assert_eq!(
        handle(&c, &mut t, &m, ctx(0)).drop_reason(),
        Some(DropReason::NotBootRequest)
    );
}

#[test]
fn server_side_message_types_are_not_processed() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    for kind in [MessageType::Offer, MessageType::Ack, MessageType::Nak] {
        let out = handle(&c, &mut t, &req(kind, 1), ctx(0));
        assert_eq!(out.drop_reason(), Some(DropReason::UnsupportedType));
    }
}

// ---------- PXE ----------

fn pxe_scope() -> Scope {
    let mut s = lab_scope();
    s.boot = Some(lessor_core::BootConfig {
        filename: Some("bootx64.efi".into()),
        server_name: Some("tftp.lab".into()),
        next_server: Some(SERVER),
        ..Default::default()
    });
    s
}

/// 带 option 60 的 PXE 固件请求。
fn pxe_req(kind: MessageType, client: u8) -> Message {
    let mut m = req(kind, client);
    m.opts_mut().insert(DhcpOption::ClassIdentifier(
        b"PXEClient:Arch:00007:UNDI:003016".to_vec(),
    ));
    m
}

/// PXE 厂商选项（option 43），值取自 PXE 规范的 PXE_DISCOVERY_CONTROL：
/// `06 01 08` = 跳过引导服务器发现，直接用报文里的 filename。
const PXE_DISCOVERY_CONTROL: [u8; 4] = [0x06, 0x01, 0x08, 0xff];

#[test]
fn pxe_offer_echoes_option_60_only_with_vendor_options() {
    // 声明 "PXEClient" 等于告诉固件"我提供 PXE 引导服务"，固件随即去
    // option 43 里找引导服务器列表。只声明不给 43，实测 VMware 的 UEFI
    // 固件会接受地址却不去 TFTP —— 机器停在那里，日志上一切正常。
    //
    // 不做 PXE 菜单时正确的做法是压根别声明：siaddr + BOOTP file 就够了。
    let mut t = MemoryStore::new();

    let c = ServerConfig::new(vec![pxe_scope()]);
    let out = handle(&c, &mut t, &pxe_req(MessageType::Discover, 1), ctx(0));
    let r = out.reply().expect("应当回 OFFER");
    assert_eq!(
        r.msg.opts().get(OptionCode::ClassIdentifier),
        None,
        "没配 option 43 就不该声明 PXEClient"
    );

    let mut scope = pxe_scope();
    scope
        .extra_options
        .push((43, PXE_DISCOVERY_CONTROL.to_vec()));
    let c = ServerConfig::new(vec![scope]);
    let mut t = MemoryStore::new();
    let out = handle(&c, &mut t, &pxe_req(MessageType::Discover, 2), ctx(0));
    let r = out.reply().expect("应当回 OFFER");
    assert_eq!(
        r.msg.opts().get(OptionCode::ClassIdentifier),
        Some(&DhcpOption::ClassIdentifier(b"PXEClient".to_vec())),
        "配了 option 43 就该声明 PXEClient"
    );
}

#[test]
fn non_pxe_clients_never_get_option_60() {
    // 普通客户端没发 option 60，就算作用域配了 PXE 厂商选项也不该收到 ——
    // 回一个它看不懂的厂商类别没有意义。
    let mut scope = pxe_scope();
    scope
        .extra_options
        .push((43, PXE_DISCOVERY_CONTROL.to_vec()));
    let c = ServerConfig::new(vec![scope]);
    let mut t = MemoryStore::new();

    let out = handle(&c, &mut t, &req(MessageType::Discover, 3), ctx(0));
    let r = out.reply().expect("应当回 OFFER");
    assert_eq!(r.msg.opts().get(OptionCode::ClassIdentifier), None);
}

#[test]
fn pxe_offer_carries_boot_parameters() {
    let c = ServerConfig::new(vec![pxe_scope()]);
    let mut t = MemoryStore::new();
    let out = handle(&c, &mut t, &pxe_req(MessageType::Discover, 1), ctx(0));
    let r = out.reply().unwrap();

    assert_eq!(
        r.msg.opts().get(OptionCode::BootfileName),
        Some(&DhcpOption::BootfileName(b"bootx64.efi".to_vec())),
    );
    assert_eq!(
        r.msg.opts().get(OptionCode::TFTPServerName),
        Some(&DhcpOption::TFTPServerName(b"tftp.lab".to_vec())),
    );
    assert_eq!(r.msg.siaddr(), SERVER, "next-server 要填进 siaddr");
    assert_eq!(
        r.msg.fname_str().map(|s| s.unwrap().trim_end_matches('\0')),
        Some("bootx64.efi"),
        "部分固件只读 BOOTP 的 file 字段，不看 option 67"
    );
}

#[test]
fn a_plain_client_is_not_told_about_pxe() {
    // 普通客户端不该收到 PXEClient 标识 —— 那是给固件看的
    let c = ServerConfig::new(vec![pxe_scope()]);
    let mut t = MemoryStore::new();
    let out = handle(&c, &mut t, &req(MessageType::Discover, 1), ctx(0));
    let r = out.reply().unwrap();
    assert!(r.msg.opts().get(OptionCode::ClassIdentifier).is_none());
}

#[test]
fn no_boot_config_means_no_boot_options() {
    // 作用域没配引导参数时，即使来的是 PXE 固件也不该乱发选项
    let c = cfg();
    let mut t = MemoryStore::new();
    let out = handle(&c, &mut t, &pxe_req(MessageType::Discover, 1), ctx(0));
    let r = out.reply().unwrap();
    assert!(r.msg.opts().get(OptionCode::BootfileName).is_none());
    assert!(r.msg.opts().get(OptionCode::ClassIdentifier).is_none());
}

// ---------- iPXE 与 UEFI HTTP Boot ----------

/// HTTP Boot 固件的请求。option 60 的格式和 PXE 一样，只是换了个前缀。
fn http_boot_req(kind: MessageType, client: u8) -> Message {
    let mut m = req(kind, client);
    m.opts_mut().insert(DhcpOption::ClassIdentifier(
        b"HTTPClient:Arch:00016:UNDI:003000".to_vec(),
    ));
    m
}

/// 已经跑起来的 iPXE：**同时**发 option 60 = PXEClient 和 option 77 = iPXE。
/// 前者是它继承自固件的身份，后者才是它真正的自报家门。
fn ipxe_req(kind: MessageType, client: u8, user_class: &[u8]) -> Message {
    let mut m = pxe_req(kind, client);
    m.opts_mut()
        .insert(DhcpOption::UserClass(user_class.to_vec()));
    m
}

fn boot_scope_with(http: Option<&str>, ipxe: Option<&str>) -> Scope {
    let mut s = pxe_scope();
    let boot = s.boot.as_mut().unwrap();
    boot.http_url = http.map(Into::into);
    boot.ipxe_url = ipxe.map(Into::into);
    s
}

fn bootfile_of(r: &lessor_core::Reply) -> Option<String> {
    match r.msg.opts().get(OptionCode::BootfileName) {
        Some(DhcpOption::BootfileName(v)) => Some(String::from_utf8_lossy(v).into_owned()),
        _ => None,
    }
}

#[test]
fn ipxe_is_recognised_before_the_pxe_vendor_class() {
    // iPXE 自己也发 option 60 = PXEClient:Arch:...。只按 option 60 判，
    // 就会把它当成固件，于是又把 ipxe.efi 发回去 —— 它加载完再来问，
    // 再被发一次，无限自举。option 77 必须先判。
    let c = ServerConfig::new(vec![boot_scope_with(
        None,
        Some("http://10.0.0.1/boot.ipxe"),
    )]);
    let mut t = MemoryStore::new();

    let m = ipxe_req(MessageType::Discover, 1, b"iPXE");
    assert_eq!(
        lessor_core::boot_client_of(&m),
        lessor_core::BootClient::Ipxe
    );

    let r = handle(&c, &mut t, &m, ctx(0))
        .reply()
        .cloned()
        .expect("应当回 OFFER");
    assert_eq!(
        bootfile_of(&r).as_deref(),
        Some("http://10.0.0.1/boot.ipxe"),
        "iPXE 该拿到脚本，而不是它自己"
    );
}

#[test]
fn ipxe_user_class_is_read_in_both_wire_forms() {
    // RFC 3004 规定 option 77 是长度前缀串的列表，iPXE 却发裸字符串。
    // 两种都得认，否则经过某些中继之后就识别不出来了。
    for raw in [b"iPXE".to_vec(), vec![4, b'i', b'P', b'X', b'E']] {
        let m = ipxe_req(MessageType::Discover, 1, &raw);
        assert_eq!(
            lessor_core::boot_client_of(&m),
            lessor_core::BootClient::Ipxe,
            "没认出 option 77: {raw:?}"
        );
    }
}

#[test]
fn a_pxe_firmware_without_user_class_is_not_mistaken_for_ipxe() {
    let m = pxe_req(MessageType::Discover, 1);
    assert_eq!(
        lessor_core::boot_client_of(&m),
        lessor_core::BootClient::Pxe
    );

    // 别的 user class 也不该被当成 iPXE
    let m = ipxe_req(MessageType::Discover, 1, b"anaconda");
    assert_eq!(
        lessor_core::boot_client_of(&m),
        lessor_core::BootClient::Pxe
    );
}

#[test]
fn ipxe_without_its_own_url_falls_back_to_the_default() {
    // 没配 ipxe_url 时保持加这个特性之前的行为 —— 但这通常就是自举的配法，
    // 文档里说明了。这里钉住行为，避免哪天悄悄变成"什么都不发"。
    let c = ServerConfig::new(vec![boot_scope_with(None, None)]);
    let mut t = MemoryStore::new();
    let m = ipxe_req(MessageType::Discover, 1, b"iPXE");
    let r = handle(&c, &mut t, &m, ctx(0)).reply().cloned().unwrap();
    assert_eq!(bootfile_of(&r).as_deref(), Some("bootx64.efi"));
}

#[test]
fn http_boot_gets_the_url_and_the_required_vendor_class() {
    // UEFI 规范要求应答里带 option 60 = "HTTPClient"，固件靠它确认
    // 这个 URL 是给自己的；不回就不会去取。
    let c = ServerConfig::new(vec![boot_scope_with(
        Some("http://10.0.0.1/boot.efi"),
        None,
    )]);
    let mut t = MemoryStore::new();

    let m = http_boot_req(MessageType::Discover, 1);
    assert_eq!(
        lessor_core::boot_client_of(&m),
        lessor_core::BootClient::HttpBoot
    );

    let r = handle(&c, &mut t, &m, ctx(0)).reply().cloned().unwrap();
    assert_eq!(bootfile_of(&r).as_deref(), Some("http://10.0.0.1/boot.efi"));
    assert_eq!(
        r.msg.opts().get(OptionCode::ClassIdentifier),
        Some(&DhcpOption::ClassIdentifier(b"HTTPClient".to_vec())),
    );
}

#[test]
fn http_boot_gets_nothing_when_only_a_tftp_filename_is_configured() {
    // 把 "bootx64.efi" 发给 HTTP Boot 固件没有意义 —— 它会拿去当 URL
    // 解析然后失败。什么都不发，至少它能去试别的启动项。
    let c = ServerConfig::new(vec![pxe_scope()]);
    let mut t = MemoryStore::new();
    let r = handle(&c, &mut t, &http_boot_req(MessageType::Discover, 1), ctx(0))
        .reply()
        .cloned()
        .unwrap();

    assert_eq!(bootfile_of(&r), None, "没有它能用的 URL 就别发引导文件");
    assert_eq!(
        r.msg.opts().get(OptionCode::ClassIdentifier),
        None,
        "没给 URL 就不该声明 HTTPClient —— 空口声明和 PXEClient 那边一样有害"
    );
}

#[test]
fn a_url_in_boot_file_is_usable_by_http_boot() {
    // 只配了一个 --boot-file 但它本身就是 URL 的话，HTTP Boot 能直接用
    let mut s = pxe_scope();
    s.boot.as_mut().unwrap().filename = Some("http://10.0.0.1/boot.efi".into());
    let c = ServerConfig::new(vec![s]);
    let mut t = MemoryStore::new();
    let r = handle(&c, &mut t, &http_boot_req(MessageType::Discover, 1), ctx(0))
        .reply()
        .cloned()
        .unwrap();
    assert_eq!(bootfile_of(&r).as_deref(), Some("http://10.0.0.1/boot.efi"));
}

#[test]
fn long_urls_do_not_reach_the_bootp_file_field() {
    // BOOTP 的 file 字段只有 128 字节，dhcproto 的 set_fname_str 超长会
    // 直接 panic —— 那会打崩整个收发循环。HTTP Boot 和 iPXE 的 URL
    // 经常超过 128 字节，所以这不是个理论问题。
    let long = format!("http://10.0.0.1/{}/boot.efi", "x".repeat(200));
    assert!(long.len() > 128);

    let c = ServerConfig::new(vec![boot_scope_with(Some(&long), None)]);
    let mut t = MemoryStore::new();
    let r = handle(&c, &mut t, &http_boot_req(MessageType::Discover, 1), ctx(0))
        .reply()
        .cloned()
        .unwrap();

    assert_eq!(
        bootfile_of(&r).as_deref(),
        Some(long.as_str()),
        "option 67 照发"
    );
    assert!(
        r.msg.fname_str().is_none(),
        "放不下就别往 BOOTP file 字段塞"
    );
}

#[test]
fn plain_clients_still_get_the_default_boot_file() {
    // 不自报身份的客户端（老式 BOOTP 固件）行为不变
    let c = ServerConfig::new(vec![boot_scope_with(
        Some("http://x/1"),
        Some("http://x/2"),
    )]);
    let mut t = MemoryStore::new();
    let r = handle(&c, &mut t, &req(MessageType::Discover, 1), ctx(0))
        .reply()
        .cloned()
        .unwrap();
    assert_eq!(bootfile_of(&r).as_deref(), Some("bootx64.efi"));
}

// ---------- 删作用域要带走它的租约 ----------

#[test]
fn clearing_a_scope_drops_its_leases_and_frees_the_client_index() {
    // 删作用域时留着租约会让"已用"统计和界面出现指向不存在作用域的
    // 幽灵记录；客户端索引也必须一起清，否则同一客户端换到新作用域时
    // 会被旧索引带偏。
    let (c, mut t) = (cfg(), MemoryStore::new());
    handle(&c, &mut t, &req(MessageType::Discover, 1), ctx(0));
    handle(&c, &mut t, &request_selecting(1, ip(10), SERVER), ctx(0));
    assert_eq!(t.len(), 1);

    let dropped = t.clear_scope(SID);
    assert_eq!(dropped, 1);
    assert!(t.all().is_empty(), "租约应当清空");
    assert!(
        t.get_by_client(SID, &ClientId::Mac(MacAddr(mac(1))))
            .is_none(),
        "客户端索引也要清，否则会留下悬空指向"
    );
    assert_eq!(t.used_in(SID, 0), 0);
}

#[test]
fn clearing_one_scope_leaves_others_alone() {
    let mut other = lab_scope();
    other.id = ScopeId(2);
    other.subnet = Ipv4Addr::new(10, 0, 0, 0);
    other.pools =
        vec![Range::new(Ipv4Addr::new(10, 0, 0, 10), Ipv4Addr::new(10, 0, 0, 12)).unwrap()];

    let mut t = MemoryStore::new();
    t.insert(bound(ip(10), 1, 9999));
    t.insert(Lease {
        ip: Ipv4Addr::new(10, 0, 0, 10),
        client: ClientId::Mac(MacAddr(mac(2))),
        mac: Some(MacAddr(mac(2))),
        scope_id: ScopeId(2),
        state: LeaseState::Bound,
        expires_at: 9999,
        hostname: None,
        vendor_class: None,
        created_at: 0,
        last_seen: 0,
    });

    assert_eq!(t.clear_scope(SID), 1);
    assert_eq!(t.len(), 1, "另一个作用域的租约不该被牵连");
    assert!(
        t.get_by_ip(ScopeId(2), Ipv4Addr::new(10, 0, 0, 10))
            .is_some()
    );
}

// ---------- 跨网段：DHCP 中继 ----------
//
// 客户端和服务器不在同一个二层时，靠路由器上的中继代理
// （`ip helper-address`）转发：网关把广播收下、把 giaddr 填成自己在客户端
// 网段上的地址、单播给我们；我们按 giaddr 判断客户端在哪个网段，
// 从那个网段的池里分地址，再单播回 giaddr:67 由中继放回线上。
//
// 既有测试覆盖了中继来的 DISCOVER（按 giaddr 选作用域、应答回中继）。
// 这里补的是它没覆盖的两处：完整握手，以及**续租** —— 后者是真出过
// 问题的地方，见下。

/// 中继代理在被服务网段上的地址 —— 也就是那个网段的网关。
const RELAY: Ipv4Addr = Ipv4Addr::new(10, 20, 30, 1);

fn relayed_ip(d: u8) -> Ipv4Addr {
    Ipv4Addr::new(10, 20, 30, d)
}

/// 一个经中继服务的网段。本机在它上面没有任何地址。
fn relayed_scope() -> Scope {
    let mut s = Scope::new(2, "branch", Ipv4Addr::new(10, 20, 30, 0), 24);
    s.pools = vec![Range::new(relayed_ip(100), relayed_ip(102)).unwrap()];
    s.router = Some(RELAY);
    s.via_relay = true;
    s.lease_secs = 3600;
    s.offer_secs = 30;
    s.decline_quarantine_secs = 600;
    s
}

/// 直连网段 + 经中继网段并存 —— 真实部署就是这样。
fn cfg_with_relay() -> ServerConfig {
    ServerConfig::new(vec![lab_scope(), relayed_scope()])
}

/// 把一个请求变成"经中继转发过来的"。
fn via_relay(mut m: Message) -> Message {
    m.set_giaddr(RELAY);
    // 中继转发时会递增 hops，且不置广播标志 —— 应答是单播给中继的
    m.set_hops(1).set_flags(Flags::default());
    m
}

#[test]
fn renewal_from_a_relayed_client_finds_its_own_scope() {
    // 这条钉的是最容易漏的一处：**续租不经过中继**。客户端 RENEW 时
    // 直接单播给服务器，报文里没有 giaddr、只有 ciaddr。只按
    // "giaddr 否则收包地址" 判断的话，会选中收包监听器所在的那个别的
    // 网段，然后因为"请求的地址不属于本子网"回 NAK —— 一个正在正常
    // 工作的客户端会被迫丢掉租约重来。
    let (c, mut t) = (cfg_with_relay(), MemoryStore::new());
    let held = relayed_ip(100);
    t.insert(Lease {
        ip: held,
        client: ClientId::Mac(MacAddr(mac(1))),
        mac: Some(MacAddr(mac(1))),
        scope_id: ScopeId(2),
        state: LeaseState::Bound,
        expires_at: 4000,
        hostname: None,
        vendor_class: None,
        created_at: 0,
        last_seen: 0,
    });

    // 注意：没有 giaddr（不经中继），只有 ciaddr
    let mut m = req(MessageType::Request, 1);
    m.set_ciaddr(held);
    let out = handle(&c, &mut t, &m, ctx(2000));

    let r = out.reply().expect("续租应当被 ACK，而不是 NAK 或丢弃");
    assert_eq!(
        msg_type(&r.msg),
        MessageType::Ack,
        "不能 NAK 一个有效的租约"
    );
    assert_eq!(r.msg.yiaddr(), held);
    assert_eq!(r.scope_id, ScopeId(2), "必须选中被中继的那个作用域");
}

#[test]
fn relayed_request_after_offer_is_acked() {
    // 完整走一遍：中继来的 DISCOVER → OFFER → REQUEST → ACK
    let (c, mut t) = (cfg_with_relay(), MemoryStore::new());
    let offer = handle(
        &c,
        &mut t,
        &via_relay(req(MessageType::Discover, 1)),
        ctx(100),
    );
    let offered = offer.reply().unwrap().msg.yiaddr();

    let mut m = via_relay(req(MessageType::Request, 1));
    m.opts_mut().insert(DhcpOption::RequestedIpAddress(offered));
    m.opts_mut().insert(DhcpOption::ServerIdentifier(SERVER));
    let out = handle(&c, &mut t, &m, ctx(101));

    let r = out.reply().expect("应当回 ACK");
    assert_eq!(msg_type(&r.msg), MessageType::Ack);
    assert_eq!(r.msg.yiaddr(), offered);
    assert_eq!(r.dest, ReplyDest::Relay(RELAY));
}

#[test]
fn option_82_is_echoed_back_verbatim() {
    // RFC 3046 §2.2 的 MUST：应答必须原样带回中继代理信息。
    //
    // 交换机把"客户端接在哪个物理端口"塞进 option 82，应答回来时靠它把包
    // 送回那个端口。不带回去，有的中继代理会直接丢掉应答 —— 现象是服务端
    // 日志一行行"已应答"、客户端一个都收不到，而且只在真交换机上出现。
    use dhcproto::v4::relay::{RelayAgentInformation, RelayInfo};

    let mut info = RelayAgentInformation::default();
    info.insert(RelayInfo::AgentCircuitId(b"Gi1/0/24".to_vec()));
    info.insert(RelayInfo::AgentRemoteId(b"sw-rack7".to_vec()));

    let (c, mut t) = (cfg_with_relay(), MemoryStore::new());
    let mut m = via_relay(req(MessageType::Discover, 1));
    m.opts_mut()
        .insert(DhcpOption::RelayAgentInformation(info.clone()));

    let out = handle(&c, &mut t, &m, ctx(100));
    let r = out.reply().expect("应当回 OFFER");

    assert_eq!(
        r.msg.opts().get(OptionCode::RelayAgentInformation),
        Some(&DhcpOption::RelayAgentInformation(info)),
        "option 82 必须一个字节不改地带回去"
    );
}

#[test]
fn option_82_is_echoed_on_nak_too() {
    // "所有应答"包括 NAK —— 客户端换网段后拿到的正是 NAK，
    // 那一条送不回去的话它会一直重试到超时。
    use dhcproto::v4::relay::{RelayAgentInformation, RelayInfo};

    let mut info = RelayAgentInformation::default();
    info.insert(RelayInfo::AgentCircuitId(b"Gi1/0/24".to_vec()));

    let (c, mut t) = (cfg_with_relay(), MemoryStore::new());
    let mut m = via_relay(req(MessageType::Request, 1));
    // 请求一个不属于该网段的地址 —— 必然 NAK
    m.opts_mut()
        .insert(DhcpOption::RequestedIpAddress(Ipv4Addr::new(172, 16, 0, 9)));
    m.opts_mut()
        .insert(DhcpOption::RelayAgentInformation(info.clone()));

    let out = handle(&c, &mut t, &m, ctx(100));
    let r = out.reply().expect("应当回 NAK");
    assert_eq!(msg_type(&r.msg), MessageType::Nak);
    assert_eq!(
        r.msg.opts().get(OptionCode::RelayAgentInformation),
        Some(&DhcpOption::RelayAgentInformation(info)),
    );
}

#[test]
fn direct_clients_get_no_option_82() {
    // 没有中继的时候不能凭空造一个出来
    let (c, mut t) = (cfg(), MemoryStore::new());
    let out = handle(&c, &mut t, &req(MessageType::Discover, 1), ctx(100));
    let r = out.reply().unwrap();
    assert_eq!(r.msg.opts().get(OptionCode::RelayAgentInformation), None);
}

#[test]
fn option_61_duid_lease_still_preserves_hardware_mac() {
    // OpenBMC / systemd-networkd 发 RFC 4361 DUID（0xff + IAID + DUID），
    // 租约索引仍走 option 61，同时保留 chaddr 里的硬件 MAC 方便现场核对。
    let (c, mut t) = (cfg(), MemoryStore::new());
    let duid = vec![
        0xff, 0xb6, 0x22, 0x0f, 0xeb, 0x00, 0x02, 0x00, 0x00, 0xab, 0x11,
    ];

    let mut d = req(MessageType::Discover, 7);
    d.opts_mut()
        .insert(DhcpOption::ClientIdentifier(duid.clone()));
    let offered = handle(&c, &mut t, &d, ctx(100))
        .reply()
        .unwrap()
        .msg
        .yiaddr();

    let mut r = req(MessageType::Request, 7);
    r.opts_mut()
        .insert(DhcpOption::ClientIdentifier(duid.clone()));
    r.opts_mut().insert(DhcpOption::RequestedIpAddress(offered));
    r.opts_mut().insert(DhcpOption::ServerIdentifier(SERVER));
    let out = handle(&c, &mut t, &r, ctx(101));
    let ack = out.reply().unwrap();
    assert_eq!(msg_type(&ack.msg), MessageType::Ack);

    let lease = t.get_by_ip(SID, offered).unwrap();
    assert_eq!(lease.client, ClientId::Opt61(duid));
    assert_eq!(lease.mac, Some(MacAddr(mac(7))));
}

#[test]
fn uefi_to_ubuntu_duid_transition_hits_mac_reservation_and_takes_over_smoothly() {
    // 复现 B200 装机完整链路：UEFI HTTPClient（无 opt61）→ Linux ipconfig（无 opt61）
    // → Ubuntu systemd-networkd（RFC 4361 DUID opt61），同一 MAC 平滑复用保留 IP。
    let mut s = lab_scope();
    let res_ip = ip(12);
    s.reservations.push(Reservation {
        client: ClientId::Mac(MacAddr(mac(7))),
        ip: res_ip,
        hostname: Some("b200-01".into()),
        boot: None,
    });
    let c = ServerConfig::new(vec![s]);
    let mut t = MemoryStore::new();

    // 阶段 1：UEFI HTTPClient 拿到保留 IP
    let mut d1 = http_boot_req(MessageType::Discover, 7);
    assert_eq!(
        handle(&c, &mut t, &d1, ctx(100))
            .reply()
            .unwrap()
            .msg
            .yiaddr(),
        res_ip
    );
    let r1 = request_selecting(7, res_ip, SERVER);
    assert_eq!(
        msg_type(&handle(&c, &mut t, &r1, ctx(101)).reply().unwrap().msg),
        MessageType::Ack
    );
    assert_eq!(t.get_by_ip(SID, res_ip).unwrap().created_at, 100);

    // 阶段 2：Ubuntu systemd-networkd 带同一 chaddr + RFC 4361 DUID 发 DISCOVER
    let duid = vec![
        0xff, 0x2d, 0x1a, 0xa1, 0x33, 0x00, 0x02, 0x00, 0x00, 0xab, 0x11,
    ];
    d1 = req(MessageType::Discover, 7);
    d1.opts_mut()
        .insert(DhcpOption::ClientIdentifier(duid.clone()));
    let offer_out = handle(&c, &mut t, &d1, ctx(200));
    let offer = offer_out.reply().unwrap();
    assert_eq!(
        offer.msg.yiaddr(),
        res_ip,
        "DUID 应通过 MAC 回退命中静态保留"
    );
    assert_eq!(
        t.get_by_ip(SID, res_ip).unwrap().state,
        LeaseState::Bound,
        "DISCOVER 不应把原 Bound 降级为短超时 Offered"
    );

    // REQUEST 确认后由新 ClientId 平滑接管，且只保留一条租约、沿用原 created_at
    let mut r2 = req(MessageType::Request, 7);
    r2.opts_mut()
        .insert(DhcpOption::ClientIdentifier(duid.clone()));
    r2.opts_mut().insert(DhcpOption::RequestedIpAddress(res_ip));
    r2.opts_mut().insert(DhcpOption::ServerIdentifier(SERVER));
    let ack_out = handle(&c, &mut t, &r2, ctx(201));
    let ack = ack_out.reply().unwrap();
    assert_eq!(msg_type(&ack.msg), MessageType::Ack);
    assert_eq!(ack.msg.yiaddr(), res_ip);

    let all = t.all();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].client, ClientId::Opt61(duid));
    assert_eq!(all[0].mac, Some(MacAddr(mac(7))));
    assert_eq!(all[0].created_at, 100);
}

#[test]
fn reservation_takeover_reclaims_prior_dynamic_lease_of_same_mac() {
    // 若同一 MAC 之前因未命中保留先拿过动态池 IP，切换后命中保留时必须回收旧租约。
    let mut s = lab_scope();
    let c_no_res = ServerConfig::new(vec![s.clone()]);
    let mut t = MemoryStore::new();

    // 先以裸 MAC 拿到动态池 .10
    handle(&c_no_res, &mut t, &req(MessageType::Discover, 7), ctx(10));
    handle(
        &c_no_res,
        &mut t,
        &request_selecting(7, ip(10), SERVER),
        ctx(11),
    );
    assert_eq!(t.get_by_ip(SID, ip(10)).unwrap().mac, Some(MacAddr(mac(7))));

    // 配置 MAC 静态保留 .12 后，同一网卡改用 opt61 DUID 来请求
    s.reservations.push(Reservation {
        client: ClientId::Mac(MacAddr(mac(7))),
        ip: ip(12),
        hostname: None,
        boot: None,
    });
    let c = ServerConfig::new(vec![s]);
    let duid = vec![0xff, 1, 2, 3, 4, 5];

    let mut d = req(MessageType::Discover, 7);
    d.opts_mut()
        .insert(DhcpOption::ClientIdentifier(duid.clone()));
    let offer_out = handle(&c, &mut t, &d, ctx(20));
    let offer = offer_out.reply().unwrap();
    assert_eq!(offer.msg.yiaddr(), ip(12));
    // OFFER 阶段旧 Bound .10 暂不破坏
    assert!(t.get_by_ip(SID, ip(10)).is_some());

    let mut r = req(MessageType::Request, 7);
    r.opts_mut()
        .insert(DhcpOption::ClientIdentifier(duid.clone()));
    r.opts_mut().insert(DhcpOption::RequestedIpAddress(ip(12)));
    r.opts_mut().insert(DhcpOption::ServerIdentifier(SERVER));
    let ack_out = handle(&c, &mut t, &r, ctx(21));
    let ack = ack_out.reply().unwrap();
    assert_eq!(msg_type(&ack.msg), MessageType::Ack);
    assert_eq!(ack.msg.yiaddr(), ip(12));

    // 旧动态租约 .10 必须被回收，同 MAC 绝不同时占用两个 IP
    assert!(t.get_by_ip(SID, ip(10)).is_none(), "旧动态租约应被回收");
    assert_eq!(t.all().len(), 1);
    assert_eq!(
        t.get_by_ip(SID, ip(12)).unwrap().client,
        ClientId::Opt61(duid)
    );
}

#[test]
fn different_mac_cannot_take_over_another_macs_active_reservation_lease() {
    let mut s = lab_scope();
    s.reservations.push(Reservation {
        client: ClientId::Mac(MacAddr(mac(7))),
        ip: ip(12),
        hostname: None,
        boot: None,
    });
    let c = ServerConfig::new(vec![s]);
    let mut t = MemoryStore::new();

    // 先由客户端 8 持有 .12（例如设置保留前就已经拿了 .12）
    t.insert(bound(ip(12), 8, 5000));

    // 客户端 7 带 opt61（chaddr = mac(7)）不能抢走客户端 8 的未过期租约
    let duid = vec![0xff, 9, 9, 9];
    let mut d = req(MessageType::Discover, 7);
    d.opts_mut()
        .insert(DhcpOption::ClientIdentifier(duid.clone()));
    assert!(handle(&c, &mut t, &d, ctx(100)).reply().is_none());

    let mut r = req(MessageType::Request, 7);
    r.opts_mut().insert(DhcpOption::ClientIdentifier(duid));
    r.opts_mut().insert(DhcpOption::RequestedIpAddress(ip(12)));
    r.opts_mut().insert(DhcpOption::ServerIdentifier(SERVER));
    assert_eq!(
        msg_type(&handle(&c, &mut t, &r, ctx(101)).reply().unwrap().msg),
        MessageType::Nak
    );
}

#[test]
fn disabling_hw_address_fallback_keeps_opt61_isolated() {
    let mut s = lab_scope();
    s.reservation_identifiers = vec![lessor_core::ReservationIdentifier::ClientId];
    s.reservations.push(Reservation {
        client: ClientId::Mac(MacAddr(mac(7))),
        ip: ip(12),
        hostname: None,
        boot: None,
    });
    let c = ServerConfig::new(vec![s]);
    let mut t = MemoryStore::new();

    let duid = vec![0xff, 7, 7, 7];
    let mut d = req(MessageType::Discover, 7);
    d.opts_mut().insert(DhcpOption::ClientIdentifier(duid));
    let offer_out = handle(&c, &mut t, &d, ctx(10));
    let offer = offer_out.reply().unwrap();
    assert_eq!(
        offer.msg.yiaddr(),
        ip(10),
        "禁用 hw-address 回退时不应命中 MAC 保留"
    );
}

#[test]
fn http_only_boot_policy_ignores_pxe_without_polluting_leases_and_serves_http_boot() {
    let mut s = boot_scope_with(Some("http://10.0.0.1/ubuntu.efi"), None);
    s.boot_policy = lessor_core::BootPolicy::HttpOnly;
    let c = ServerConfig::new(vec![s]);
    let mut t = MemoryStore::new();

    // 多网口服务器先尝试 PXEClient:Arch:00007，必须直接忽略且不能留下 offered 租约
    let pxe = pxe_req(MessageType::Discover, 1);
    assert_eq!(
        handle(&c, &mut t, &pxe, ctx(10)).drop_reason(),
        Some(DropReason::BootClientBlocked)
    );
    assert!(
        t.is_empty(),
        "HttpOnly 下不得为 PXEClient 创建 offered 租约"
    );

    // HTTPClient:Arch:00016 正常获取地址与 HTTP Boot 选项
    let http_disc = http_boot_req(MessageType::Discover, 2);
    let offer_out = handle(&c, &mut t, &http_disc, ctx(11));
    let offer = offer_out.reply().unwrap();
    assert_eq!(
        bootfile_of(offer).as_deref(),
        Some("http://10.0.0.1/ubuntu.efi")
    );
    assert_eq!(
        offer.msg.opts().get(OptionCode::ClassIdentifier),
        Some(&DhcpOption::ClassIdentifier(b"HTTPClient".to_vec()))
    );

    // 已经拉起来的 iPXE（带 option 77）与普通 OS 客户端（无 option 60）均不被误拦
    let ipxe_disc = ipxe_req(MessageType::Discover, 3, b"iPXE");
    assert!(handle(&c, &mut t, &ipxe_disc, ctx(12)).reply().is_some());
    let plain_disc = req(MessageType::Discover, 4);
    assert!(handle(&c, &mut t, &plain_disc, ctx(13)).reply().is_some());
}

#[test]
fn suppress_pxe_boot_policy_gives_ip_to_pxe_without_boot_options() {
    let mut s = boot_scope_with(Some("http://10.0.0.1/ubuntu.efi"), None);
    s.extra_options.push((43, PXE_DISCOVERY_CONTROL.to_vec()));
    s.boot_policy = lessor_core::BootPolicy::SuppressPxeBoot;
    let c = ServerConfig::new(vec![s]);
    let mut t = MemoryStore::new();

    let out = handle(&c, &mut t, &pxe_req(MessageType::Discover, 1), ctx(10));
    let r = out.reply().unwrap();
    assert_eq!(bootfile_of(r), None);
    assert_eq!(r.msg.opts().get(OptionCode::ClassIdentifier), None);
    assert!(r.msg.siaddr().is_unspecified());

    let http_out = handle(
        &c,
        &mut t,
        &http_boot_req(MessageType::Discover, 2),
        ctx(11),
    );
    let http_r = http_out.reply().unwrap();
    assert_eq!(
        bootfile_of(http_r).as_deref(),
        Some("http://10.0.0.1/ubuntu.efi")
    );
    assert_eq!(
        http_r.msg.opts().get(OptionCode::ClassIdentifier),
        Some(&DhcpOption::ClassIdentifier(b"HTTPClient".to_vec()))
    );
}

#[test]
fn reservation_boot_override_can_replace_http_url_or_disable_boot_for_mac() {
    let mut s = boot_scope_with(Some("http://10.0.0.1/default.efi"), None);
    // 机器 7 覆写专用 httpUrl
    s.reservations.push(Reservation {
        client: ClientId::Mac(MacAddr(mac(7))),
        ip: ip(11),
        hostname: Some("custom-host".into()),
        boot: Some(lessor_core::ReservationBoot {
            http_url: Some("http://10.0.0.1/custom-node7.efi".into()),
            ..Default::default()
        }),
    });
    // 机器 8 已落盘，显式禁用网启选项下发
    s.reservations.push(Reservation {
        client: ClientId::Mac(MacAddr(mac(8))),
        ip: ip(12),
        hostname: Some("installed-host".into()),
        boot: Some(lessor_core::ReservationBoot {
            disabled: true,
            ..Default::default()
        }),
    });

    let c = ServerConfig::new(vec![s]);
    let mut t = MemoryStore::new();

    // 1. 机器 7 通过 DUID（MAC 回退命中）也拿到覆写的 httpUrl
    let duid7 = vec![0xff, 7, 7, 7];
    let mut d7 = http_boot_req(MessageType::Discover, 7);
    d7.opts_mut().insert(DhcpOption::ClientIdentifier(duid7));
    let r7_out = handle(&c, &mut t, &d7, ctx(10));
    let r7 = r7_out.reply().unwrap();
    assert_eq!(r7.msg.yiaddr(), ip(11));
    assert_eq!(
        bootfile_of(r7).as_deref(),
        Some("http://10.0.0.1/custom-node7.efi")
    );
    assert_eq!(
        r7.msg.opts().get(OptionCode::ClassIdentifier),
        Some(&DhcpOption::ClassIdentifier(b"HTTPClient".to_vec()))
    );

    // 2. 机器 8 拿到保留 IP .12，但任何网启选项均不下发
    let d8 = http_boot_req(MessageType::Discover, 8);
    let r8_out = handle(&c, &mut t, &d8, ctx(11));
    let r8 = r8_out.reply().unwrap();
    assert_eq!(r8.msg.yiaddr(), ip(12));
    assert_eq!(bootfile_of(r8), None);
    assert_eq!(r8.msg.opts().get(OptionCode::ClassIdentifier), None);
    assert_eq!(r8.msg.opts().get(OptionCode::TFTPServerName), None);
    assert!(r8.msg.siaddr().is_unspecified());
    assert!(r8.msg.fname_str().is_none());
}

#[test]
fn reservations_outside_pool_and_pool_isolation_work_together() {
    // 动态池仅 192.168.88.10-.11，同时静态保留覆盖池外 .50 与池内 .10
    let mut s = lab_scope();
    s.pools = vec![Range::new(ip(10), ip(11)).unwrap()];
    s.reservations = vec![
        Reservation {
            client: ClientId::Mac(MacAddr(mac(1))),
            ip: ip(50), // 动态池之外的合法子网 IP
            hostname: Some("out-of-pool".into()),
            boot: None,
        },
        Reservation {
            client: ClientId::Mac(MacAddr(mac(2))),
            ip: ip(10), // 落在动态池内的保留 IP
            hostname: Some("in-pool".into()),
            boot: None,
        },
    ];
    let c = ServerConfig::new(vec![s]);
    let mut t = MemoryStore::new();

    // 1. 保留在池外的机器 1 拿到 .50
    let o1 = handle(&c, &mut t, &req(MessageType::Discover, 1), ctx(10));
    assert_eq!(o1.reply().unwrap().msg.yiaddr(), ip(50));

    // 2. 未保留的机器 3 必须跳过池内保留 .10，且只能拿到唯一空闲的 .11
    let mut d3 = req(MessageType::Discover, 3);
    d3.opts_mut().insert(DhcpOption::RequestedIpAddress(ip(10)));
    let o3 = handle(&c, &mut t, &d3, ctx(11));
    assert_eq!(o3.reply().unwrap().msg.yiaddr(), ip(11));

    // 3. 若未保留机器 4 请求池外保留 .50，必须被忽略并耗尽池（绝不发保留 IP）
    let mut d4 = req(MessageType::Discover, 4);
    d4.opts_mut().insert(DhcpOption::RequestedIpAddress(ip(50)));
    assert_eq!(
        handle(&c, &mut t, &d4, ctx(12)).drop_reason(),
        Some(DropReason::PoolExhausted)
    );
}

#[test]
fn decline_rejects_foreign_server_out_of_subnet_and_other_clients_bound_lease() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    t.insert(bound(ip(10), 1, 9999));

    // 1. 指定了别的 ServerIdentifier -> 忽略
    let mut d_other_srv = req(MessageType::Decline, 2);
    d_other_srv
        .opts_mut()
        .insert(DhcpOption::RequestedIpAddress(ip(11)));
    d_other_srv
        .opts_mut()
        .insert(DhcpOption::ServerIdentifier(Ipv4Addr::new(
            192, 168, 88, 254,
        )));
    assert_eq!(
        handle(&c, &mut t, &d_other_srv, ctx(10)).drop_reason(),
        Some(DropReason::ChoseAnotherServer)
    );

    // 2. 跨子网地址 -> 拒绝
    let mut d_foreign = req(MessageType::Decline, 2);
    d_foreign
        .opts_mut()
        .insert(DhcpOption::RequestedIpAddress(Ipv4Addr::new(10, 0, 0, 5)));
    assert_eq!(
        handle(&c, &mut t, &d_foreign, ctx(10)).drop_reason(),
        Some(DropReason::DeclineNotOwned)
    );

    // 3. 伪造 DECLINE 攻击别人活跃 Bound 租约 -> 拒绝且保留原主租约
    let mut d_spoof = req(MessageType::Decline, 2);
    d_spoof
        .opts_mut()
        .insert(DhcpOption::RequestedIpAddress(ip(10)));
    assert_eq!(
        handle(&c, &mut t, &d_spoof, ctx(10)).drop_reason(),
        Some(DropReason::DeclineNotOwned)
    );
    assert_eq!(t.get_by_ip(SID, ip(10)).unwrap().state, LeaseState::Bound);
}

#[test]
fn zero_requested_lease_falls_back_to_scope_default_and_relayed_inform_replies_to_relay() {
    let (c, mut t) = (cfg(), MemoryStore::new());
    let mut d = req(MessageType::Discover, 1);
    d.opts_mut().insert(DhcpOption::AddressLeaseTime(0));
    let o = handle(&c, &mut t, &d, ctx(10)).reply().unwrap().clone();
    assert_eq!(
        o.msg.opts().get(OptionCode::AddressLeaseTime),
        Some(&DhcpOption::AddressLeaseTime(lab_scope().lease_secs))
    );

    let mut relay_scope = lab_scope();
    relay_scope.subnet = Ipv4Addr::new(10, 50, 0, 0);
    relay_scope.pools =
        vec![Range::new(Ipv4Addr::new(10, 50, 0, 10), Ipv4Addr::new(10, 50, 0, 20)).unwrap()];
    relay_scope.router = Some(Ipv4Addr::new(10, 50, 0, 1));
    relay_scope.via_relay = true;
    let rc = ServerConfig::new(vec![relay_scope]);
    let mut inf = req(MessageType::Inform, 1);
    inf.set_giaddr(Ipv4Addr::new(10, 50, 0, 1));
    let reply = handle(&rc, &mut t, &inf, ctx(10)).reply().unwrap().clone();
    assert_eq!(reply.dest, ReplyDest::Relay(Ipv4Addr::new(10, 50, 0, 1)));
}

#[test]
fn reservation_hostname_is_sent_as_option_12_and_renewal_preserves_metadata() {
    let mut s = lab_scope();
    s.reservations.push(Reservation {
        client: ClientId::Mac(MacAddr(mac(1))),
        ip: ip(50),
        hostname: Some("b200-node01".into()),
        boot: None,
    });
    let c = ServerConfig::new(vec![s]);
    let mut t = MemoryStore::new();

    // 首次 REQUEST 携带 vendor_class，不带 Option 12
    let mut r1 = request_selecting(1, ip(50), SERVER);
    r1.opts_mut().insert(DhcpOption::ClassIdentifier(
        b"HTTPClient:Arch:00016:UNDI:003001".to_vec(),
    ));
    let ack1 = handle(&c, &mut t, &r1, ctx(10)).reply().unwrap().clone();
    assert_eq!(
        ack1.msg.opts().get(OptionCode::Hostname),
        Some(&DhcpOption::Hostname("b200-node01".into())),
        "静态保留配置了 hostname 时应下发 Option 12"
    );

    // 续租请求省略 Option 12 与 Option 60，租约上的 hostname 与 vendor_class 应保留
    let mut renew = req(MessageType::Request, 1);
    renew.set_ciaddr(ip(50));
    let ack2 = handle(&c, &mut t, &renew, ctx(1800))
        .reply()
        .unwrap()
        .clone();
    assert_eq!(msg_type(&ack2.msg), MessageType::Ack);
    let lease = t.get_by_ip(SID, ip(50)).unwrap();
    assert_eq!(lease.hostname.as_deref(), Some("b200-node01"));
    assert_eq!(
        lease.vendor_class.as_deref(),
        Some("HTTPClient:Arch:00016:UNDI:003001")
    );
}

#[test]
fn direct_client_moving_subnets_with_stale_ciaddr_gets_nak_on_receiving_scope() {
    let s1 = lab_scope(); // 192.168.88.0/24 (direct, server 192.168.88.1)
    let mut s2 = Scope::new(2, "nic2", Ipv4Addr::new(10, 40, 0, 0), 24);
    s2.pools =
        vec![Range::new(Ipv4Addr::new(10, 40, 0, 10), Ipv4Addr::new(10, 40, 0, 20)).unwrap()];
    s2.lease_secs = 3600;
    s2.offer_secs = 30;

    let c = ServerConfig::new(vec![s1, s2]);
    let mut t = MemoryStore::new();

    // 机器原在 nic2 (10.40.0.10)，插到 nic1 (SERVER = 192.168.88.1) 发 REBINDING REQUEST
    let mut rebind = req(MessageType::Request, 1);
    rebind.set_ciaddr(Ipv4Addr::new(10, 40, 0, 10));
    let out = handle(&c, &mut t, &rebind, ctx(100));
    let reply = out.reply().expect("应命中收包网卡所属直连作用域并回 NAK");
    assert_eq!(reply.scope_id, ScopeId(1));
    assert_eq!(msg_type(&reply.msg), MessageType::Nak);
}

#[test]
fn dynamic_pxe_client_gets_short_lease_while_http_os_and_reserved_keep_full_lease() {
    let mut s = lab_scope();
    s.lease_secs = 86400;
    s.reservations.push(Reservation {
        client: ClientId::Mac(MacAddr(mac(9))),
        ip: ip(50),
        hostname: None,
        boot: None,
    });
    let c = ServerConfig::new(vec![s]);
    let mut t = MemoryStore::new();

    // 1. 动态 PXEClient 限制在 600s（10 分钟）
    let pxe_disc = pxe_req(MessageType::Discover, 1);
    let pxe_off = handle(&c, &mut t, &pxe_disc, ctx(100))
        .reply()
        .unwrap()
        .clone();
    assert_eq!(
        opt_u32(&pxe_off.msg, OptionCode::AddressLeaseTime),
        Some(600)
    );
    let mut pxe_r = pxe_req(MessageType::Request, 1);
    pxe_r
        .opts_mut()
        .insert(DhcpOption::RequestedIpAddress(pxe_off.msg.yiaddr()));
    pxe_r
        .opts_mut()
        .insert(DhcpOption::ServerIdentifier(SERVER));
    let pxe_ack = handle(&c, &mut t, &pxe_r, ctx(101))
        .reply()
        .unwrap()
        .clone();
    assert_eq!(
        opt_u32(&pxe_ack.msg, OptionCode::AddressLeaseTime),
        Some(600)
    );
    assert_eq!(
        t.get_by_ip(SID, pxe_ack.msg.yiaddr()).unwrap().expires_at,
        101 + 600
    );

    // 2. HTTPClient 保留完整 24h 租期，覆盖大镜像下载
    let mut http_disc = req(MessageType::Discover, 2);
    http_disc.opts_mut().insert(DhcpOption::ClassIdentifier(
        b"HTTPClient:Arch:00016:UNDI:003001".to_vec(),
    ));
    let http_off = handle(&c, &mut t, &http_disc, ctx(102))
        .reply()
        .unwrap()
        .clone();
    assert_eq!(
        opt_u32(&http_off.msg, OptionCode::AddressLeaseTime),
        Some(86400)
    );

    // 3. 普通 OS / initramfs 保留完整 24h 租期
    let plain_off = handle(&c, &mut t, &req(MessageType::Discover, 3), ctx(103))
        .reply()
        .unwrap()
        .clone();
    assert_eq!(
        opt_u32(&plain_off.msg, OptionCode::AddressLeaseTime),
        Some(86400)
    );

    // 4. 命中静态保留的 PXEClient 保留完整 24h 租期
    let res_pxe_off = handle(&c, &mut t, &pxe_req(MessageType::Discover, 9), ctx(104))
        .reply()
        .unwrap()
        .clone();
    assert_eq!(res_pxe_off.msg.yiaddr(), ip(50));
    assert_eq!(
        opt_u32(&res_pxe_off.msg, OptionCode::AddressLeaseTime),
        Some(86400)
    );
}

// ---------- Option 82 交换机端口绑定 & 硬件更换接管（RFC 3046） ----------

fn with_opt82(mut m: Message, circuit: Option<&[u8]>, remote: Option<&[u8]>) -> Message {
    use dhcproto::v4::relay::{RelayAgentInformation, RelayInfo};
    let mut info = RelayAgentInformation::default();
    if let Some(c) = circuit {
        info.insert(RelayInfo::AgentCircuitId(c.to_vec()));
    }
    if let Some(r) = remote {
        info.insert(RelayInfo::AgentRemoteId(r.to_vec()));
    }
    m.opts_mut().insert(DhcpOption::RelayAgentInformation(info));
    m
}

#[test]
fn option82_circuit_and_remote_id_reservations_match_echo_and_take_over_on_hardware_swap() {
    let mut s = lab_scope();
    let port_ip = ip(50);
    let remote_ip = ip(51);
    s.reservations.push(Reservation {
        client: ClientId::CircuitId(b"Ethernet1/17".to_vec()),
        ip: port_ip,
        hostname: Some("rack1-u17".into()),
        boot: None,
    });
    s.reservations.push(Reservation {
        client: ClientId::RemoteId(vec![0x00, 0x1b, 0x21, 0xaa]),
        ip: remote_ip,
        hostname: Some("sw-edge".into()),
        boot: None,
    });
    let c = ServerConfig::new(vec![s]);
    let mut t = MemoryStore::new();

    // 1. 旧服务器（MAC 1）插在 Ethernet1/17 上拿到保留 IP .50
    let d1 = with_opt82(
        req(MessageType::Discover, 1),
        Some(b"Ethernet1/17"),
        Some(b"tor-sw-01"),
    );
    let off1 = handle(&c, &mut t, &d1, ctx(100));
    assert_eq!(off1.circuit_id(), Some("Ethernet1/17"));
    assert_eq!(off1.remote_id(), Some("tor-sw-01"));
    let off1_r = off1.reply().unwrap();
    assert_eq!(off1_r.msg.yiaddr(), port_ip);
    assert_eq!(
        off1_r.alloc_source,
        Some(lessor_core::AllocSource::Reservation)
    );
    assert_eq!(
        off1_r.msg.opts().get(OptionCode::RelayAgentInformation),
        d1.opts().get(OptionCode::RelayAgentInformation)
    );

    let r1 = with_opt82(
        request_selecting(1, port_ip, SERVER),
        Some(b"Ethernet1/17"),
        Some(b"tor-sw-01"),
    );
    let ack1 = handle(&c, &mut t, &r1, ctx(101));
    assert_eq!(msg_type(&ack1.reply().unwrap().msg), MessageType::Ack);
    assert_eq!(
        ack1.reply()
            .unwrap()
            .msg
            .opts()
            .get(OptionCode::RelayAgentInformation),
        r1.opts().get(OptionCode::RelayAgentInformation)
    );
    assert_eq!(
        t.get_by_ip(SID, port_ip).unwrap().client,
        ClientId::Mac(MacAddr(mac(1)))
    );

    // 2. 硬件故障换主板：全新 MAC 2 + 全新 Option 61 DUID 插回 Ethernet1/17，
    //    在旧租约远未到期（t=200 < 3701）时必须直接接管 .50！
    let new_duid = vec![0xff, 0xaa, 0xbb, 0xcc, 0xdd, 0xee];
    let mut d2 = with_opt82(
        req(MessageType::Discover, 2),
        Some(b"Ethernet1/17"),
        Some(b"tor-sw-01"),
    );
    d2.opts_mut()
        .insert(DhcpOption::ClientIdentifier(new_duid.clone()));
    let off2 = handle(&c, &mut t, &d2, ctx(200));
    let off2_r = off2.reply().expect("硬件更换后应立即 OFFER 端口保留 IP");
    assert_eq!(off2_r.msg.yiaddr(), port_ip);
    assert_eq!(
        off2_r.alloc_source,
        Some(lessor_core::AllocSource::Reservation)
    );

    let mut r2 = with_opt82(
        request_selecting(2, port_ip, SERVER),
        Some(b"Ethernet1/17"),
        Some(b"tor-sw-01"),
    );
    r2.opts_mut()
        .insert(DhcpOption::ClientIdentifier(new_duid.clone()));
    let ack2 = handle(&c, &mut t, &r2, ctx(201));
    let ack2_r = ack2.reply().expect("硬件更换后应立即 ACK 端口保留 IP");
    assert_eq!(msg_type(&ack2_r.msg), MessageType::Ack);
    assert_eq!(ack2_r.msg.yiaddr(), port_ip);
    let lease = t.get_by_ip(SID, port_ip).unwrap();
    assert_eq!(lease.client, ClientId::Opt61(new_duid.clone()));
    assert_eq!(lease.mac, Some(MacAddr(mac(2))));
    assert!(
        t.get_by_client(SID, &ClientId::Mac(MacAddr(mac(1))))
            .is_none(),
        "旧硬件索引必须清理"
    );

    // 3. Remote-ID 原始二进制字节也能匹配，并按 0x 十六进制暴露可读标签
    let d3 = with_opt82(
        req(MessageType::Discover, 3),
        None,
        Some(&[0x00, 0x1b, 0x21, 0xaa]),
    );
    let off3 = handle(&c, &mut t, &d3, ctx(300));
    assert_eq!(off3.remote_id(), Some("0x001b21aa"));
    assert_eq!(off3.reply().unwrap().msg.yiaddr(), remote_ip);

    // 4. 即使命中 Option 82 端口保留，若 IP 处于 DECLINE 冲突隔离期仍须遵守隔离
    let mut dec = req(MessageType::Decline, 2);
    dec.opts_mut()
        .insert(DhcpOption::ClientIdentifier(new_duid));
    dec.opts_mut()
        .insert(DhcpOption::RequestedIpAddress(port_ip));
    dec.opts_mut().insert(DhcpOption::ServerIdentifier(SERVER));
    assert!(matches!(
        handle(&c, &mut t, &dec, ctx(400)),
        lessor_core::Outcome::Handled(_)
    ));
    let d4 = with_opt82(req(MessageType::Discover, 4), Some(b"Ethernet1/17"), None);
    assert_eq!(
        handle(&c, &mut t, &d4, ctx(401)).drop_reason(),
        Some(DropReason::PoolExhausted),
        "DECLINE 隔离期内不得强行分配端口保留地址"
    );
}

// ---------- 进阶与自定义 DHCPv4 选项线上字节验证 ----------

/// 直接从编码后的 DHCPv4 线上报文提取所有 TLV 选项 `(code, bytes)`。
fn parse_wire_options(msg: &Message) -> Vec<(u8, Vec<u8>)> {
    use dhcproto::Encodable;
    let wire = msg.to_vec().expect("应答报文应可正常编码");
    assert!(wire.len() > 240);
    assert_eq!(&wire[236..240], &[99, 130, 83, 99], "DHCP magic cookie");
    let mut i = 240;
    let mut out = Vec::new();
    while i < wire.len() {
        let code = wire[i];
        i += 1;
        if code == 0 {
            continue;
        }
        if code == 255 {
            break;
        }
        let len = usize::from(wire[i]);
        i += 1;
        out.push((code, wire[i..i + len].to_vec()));
        i += len;
    }
    out
}

#[test]
fn advanced_and_custom_dhcp_options_emit_exact_rfc_wire_bytes_in_offer_and_ack() {
    use lessor_core::{CustomOption, CustomOptionKind, StaticRoute};

    let mut s = lab_scope();
    s.router = Some(ip(1));
    s.ntp_servers = vec![ip(1), Ipv4Addr::new(10, 0, 0, 123)];
    s.domain_search = vec!["lab.local".into(), "dc1.example.com.".into()];
    s.static_routes = vec![
        StaticRoute {
            destination: Ipv4Addr::new(10, 17, 0, 0),
            prefix: 16,
            gateway: ip(254),
        },
        StaticRoute {
            destination: Ipv4Addr::new(172, 16, 1, 128),
            prefix: 25,
            gateway: ip(253),
        },
    ];
    s.custom_options = vec![
        CustomOption {
            code: 26,
            kind: CustomOptionKind::U16,
            value: "9000".into(),
        },
        CustomOption {
            code: 150,
            kind: CustomOptionKind::Ips,
            value: "192.168.88.2, 192.168.88.3".into(),
        },
        CustomOption {
            code: 224,
            kind: CustomOptionKind::String,
            value: "rack-a".into(),
        },
        CustomOption {
            code: 225,
            kind: CustomOptionKind::Hex,
            value: "deadbeef".into(),
        },
        CustomOption {
            code: 226,
            kind: CustomOptionKind::U8,
            value: "7".into(),
        },
        CustomOption {
            code: 227,
            kind: CustomOptionKind::U32,
            value: "86400".into(),
        },
        CustomOption {
            code: 228,
            kind: CustomOptionKind::Ip,
            value: "10.9.8.7".into(),
        },
    ];
    assert_eq!(s.validate(), vec![]);

    let c = ServerConfig::new(vec![s]);
    let mut t = MemoryStore::new();

    let off = handle(&c, &mut t, &req(MessageType::Discover, 1), ctx(100))
        .reply()
        .unwrap()
        .clone();
    let ack = handle(
        &c,
        &mut t,
        &request_selecting(1, off.msg.yiaddr(), SERVER),
        ctx(101),
    )
    .reply()
    .unwrap()
    .clone();

    let want_opt42 = vec![192, 168, 88, 1, 10, 0, 0, 123];
    let want_opt119 = [
        &[3u8][..],
        b"lab",
        &[5],
        b"local",
        &[0],
        &[3],
        b"dc1",
        &[7],
        b"example",
        &[3],
        b"com",
        &[0],
    ]
    .concat();
    // 10.17.0.0/16 via 192.168.88.254 + 172.16.1.128/25 via 192.168.88.253 + 自动补默认路由 0/0 via 192.168.88.1
    let want_opt121 = vec![
        16, 10, 17, 192, 168, 88, 254, //
        25, 172, 16, 1, 128, 192, 168, 88, 253, //
        0, 192, 168, 88, 1,
    ];

    for (label, msg) in [("OFFER", &off.msg), ("ACK", &ack.msg)] {
        let opts = parse_wire_options(msg);
        let get = |code: u8| -> Option<&[u8]> {
            opts.iter()
                .find(|(c, _)| *c == code)
                .map(|(_, v)| v.as_slice())
        };
        assert_eq!(get(42), Some(want_opt42.as_slice()), "{label} opt 42");
        assert_eq!(get(119), Some(want_opt119.as_slice()), "{label} opt 119");
        assert_eq!(get(121), Some(want_opt121.as_slice()), "{label} opt 121");
        assert_eq!(
            get(26),
            Some(&[0x23, 0x28][..]),
            "{label} opt 26 (MTU 9000)"
        );
        assert_eq!(
            get(150),
            Some(&[192, 168, 88, 2, 192, 168, 88, 3][..]),
            "{label} opt 150"
        );
        assert_eq!(get(224), Some(&b"rack-a"[..]), "{label} opt 224");
        assert_eq!(
            get(225),
            Some(&[0xde, 0xad, 0xbe, 0xef][..]),
            "{label} opt 225"
        );
        assert_eq!(get(226), Some(&[7][..]), "{label} opt 226");
        assert_eq!(
            get(227),
            Some(&86400u32.to_be_bytes()[..]),
            "{label} opt 227"
        );
        assert_eq!(get(228), Some(&[10, 9, 8, 7][..]), "{label} opt 228");
    }
}
