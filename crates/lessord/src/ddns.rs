//! 异步非阻塞 DDNS 联动（RFC 2136 动态更新 + 可选 HMAC-SHA256 TSIG + HTTP Webhook）。
//!
//! 设计原则：
//! - **永不阻塞 DHCP 握手路径**：租约 ACK / RELEASE / REVOKE 仅做 `try_send` 入队；
//! - **只看不答（`--observe`）下绝不外发**；
//! - **同时支持标准 RFC 2136 UDP 更新（含可选 RFC 2845/4635 TSIG）与通用 HTTP Webhook**
//!   （便于对接 BIND / Knot / PowerDNS / CoreDNS 或企业自研 CMDB/DNS 网关）；
//! - 成功与失败次数均暴露到 Prometheus `/metrics`（`lessor_ddns_updates_total` / `lessor_ddns_errors_total`）。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use lessor_core::ScopeId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::net::UdpSocket;
use tokio::sync::{RwLock, mpsc};
use tracing::{debug, warn};

use crate::state::Counters;

const DDNS_QUEUE_CAPACITY: usize = 256;
const DDNS_TIMEOUT: Duration = Duration::from_secs(3);

fn default_ttl() -> u32 {
    300
}

/// DDNS 联动配置（存放在 `Config.ddns`，缺省关闭以保持向后兼容）。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DdnsConfig {
    #[serde(default)]
    pub enabled: bool,
    /// RFC 2136 DNS 服务器 UDP 地址（如 `10.0.0.53:53`）。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub server: Option<SocketAddr>,
    /// 正向区域名（如 `rack.internal.`）。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub zone: Option<String>,
    /// 可选反向区域名（如 `0.10.in-addr.arpa.`），配了就同步维护 PTR 记录。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub reverse_zone: Option<String>,
    /// DNS 记录 TTL（秒），默认 300。
    #[serde(default = "default_ttl")]
    pub ttl: u32,
    /// 可选 TSIG 密钥名（RFC 2845/4635 HMAC-SHA256）。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tsig_key_name: Option<String>,
    /// 可选 TSIG 密钥（Base64 编码）。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tsig_secret: Option<String>,
    /// 可选 HTTP Webhook URL（每次租约变更 POST JSON 通知）。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub webhook_url: Option<String>,
    /// 可选 HTTP Webhook Bearer Token。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub webhook_token: Option<String>,
}

impl DdnsConfig {
    pub fn validate(&self) -> Vec<String> {
        let mut errs = Vec::new();
        if !self.enabled {
            return errs;
        }
        if self.ttl == 0 {
            errs.push("DDNS TTL 必须大于 0".into());
        }
        let has_rfc2136 =
            self.server.is_some() && self.zone.as_deref().is_some_and(|z| !z.trim().is_empty());
        let has_webhook = self
            .webhook_url
            .as_deref()
            .is_some_and(|u| u.starts_with("http://") || u.starts_with("https://"));
        if !has_rfc2136 && !has_webhook {
            errs.push(
                "启用 DDNS 时必须配置 RFC 2136（server + zone）或合法的 http(s):// webhookUrl"
                    .into(),
            );
        }
        if self.tsig_key_name.is_some() != self.tsig_secret.is_some() {
            errs.push("DDNS TSIG 必须同时提供 tsigKeyName 与 tsigSecret".into());
        }
        if let Some(secret) = &self.tsig_secret
            && decode_base64(secret).is_none()
        {
            errs.push("DDNS tsigSecret 不是合法的 Base64 编码".into());
        }
        errs
    }

    /// 返回脱敏副本（供 `/api/state` 展示给前端，不泄露 TSIG/Webhook 凭据）。
    pub fn redacted(&self) -> Self {
        let mut copy = self.clone();
        if copy.tsig_secret.as_deref().is_some_and(|s| !s.is_empty()) {
            copy.tsig_secret = Some("***".into());
        }
        if copy.webhook_token.as_deref().is_some_and(|s| !s.is_empty()) {
            copy.webhook_token = Some("***".into());
        }
        copy
    }
}

/// 测试 DDNS 配置可用性（向配置的 Webhook 发测试事件，或校验 RFC 2136 构造与连通性）。
pub async fn test_config(cfg: &DdnsConfig) -> Result<String> {
    let errs = cfg.validate();
    if !errs.is_empty() {
        bail!("{}", errs.join("；"));
    }
    if !cfg.enabled {
        bail!("DDNS 当前未启用");
    }
    let mut parts = Vec::new();
    if let (Some(server), Some(zone)) = (cfg.server, cfg.zone.as_deref()) {
        let tsig_secret = cfg.tsig_secret.as_deref().and_then(decode_base64);
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let tsig = match (cfg.tsig_key_name.as_deref(), tsig_secret.as_deref()) {
            (Some(name), Some(secret)) => Some((name, secret, now_secs)),
            _ => None,
        };
        // 发送空 UPDATE 报文（UPCOUNT=0）安全探测服务器与 TSIG 鉴权，不修改任何记录
        let pkt = build_update_packet(0x7e57, zone, &[], tsig)?;
        send_dns_update(server, 0x7e57, &pkt).await?;
        parts.push(format!("RFC 2136 ({server}) 连通"));
    }
    if let Some(url) = cfg.webhook_url.as_deref().filter(|u| !u.trim().is_empty()) {
        let client = reqwest::Client::builder()
            .timeout(DDNS_TIMEOUT)
            .build()
            .context("初始化 HTTP 客户端失败")?;
        let mut req = client.post(url).json(&WebhookPayload {
            action: "test",
            scope_id: ScopeId(0),
            hostname: Some("lessor-test"),
            fqdn: cfg
                .zone
                .as_deref()
                .and_then(|z| build_fqdn("lessor-test", z)),
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            ttl: cfg.ttl,
        });
        if let Some(tok) = cfg.webhook_token.as_deref().filter(|t| !t.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let resp = req.send().await.context("调用 DDNS Webhook 失败")?;
        if !resp.status().is_success() {
            bail!("DDNS Webhook 返回状态码 {}", resp.status());
        }
        parts.push(format!("Webhook ({}) 连通", resp.status().as_u16()));
    }
    Ok(parts.join("；"))
}

#[derive(Clone, Debug)]
enum DdnsEvent {
    Upsert {
        scope_id: ScopeId,
        hostname: String,
        ip: IpAddr,
    },
    Delete {
        scope_id: ScopeId,
        hostname: Option<String>,
        ip: IpAddr,
    },
}

/// 非阻塞 DDNS 句柄，挂在 `AppState` 上，支持运行时热更新配置。
#[derive(Clone)]
pub struct DdnsHandle {
    tx: mpsc::Sender<DdnsEvent>,
    cfg: Arc<RwLock<Option<DdnsConfig>>>,
    counters: Arc<Counters>,
}

impl DdnsHandle {
    /// 启动后台 DDNS 工作协程并返回非阻塞句柄。
    pub fn spawn(initial: Option<DdnsConfig>, counters: Arc<Counters>) -> Self {
        let (tx, rx) = mpsc::channel(DDNS_QUEUE_CAPACITY);
        let cfg = Arc::new(RwLock::new(initial));
        let worker_cfg = cfg.clone();
        let worker_counters = counters.clone();
        tokio::spawn(async move {
            worker_loop(worker_cfg, rx, worker_counters).await;
        });
        Self { tx, cfg, counters }
    }

    pub async fn update_config(&self, next: Option<DdnsConfig>) {
        *self.cfg.write().await = next;
    }

    fn is_active(&self) -> bool {
        self.cfg
            .try_read()
            .is_ok_and(|g| g.as_ref().is_some_and(|c| c.enabled))
    }

    pub fn enqueue_upsert(&self, scope_id: ScopeId, hostname: String, ip: IpAddr) {
        if hostname.trim().is_empty() || !self.is_active() {
            return;
        }
        if self
            .tx
            .try_send(DdnsEvent::Upsert {
                scope_id,
                hostname,
                ip,
            })
            .is_err()
        {
            Counters::bump(&self.counters.ddns_errors);
            warn!(%ip, "DDNS 异步队列已满，丢弃本次正向/反向记录更新");
        }
    }

    pub fn enqueue_delete(&self, scope_id: ScopeId, hostname: Option<String>, ip: IpAddr) {
        if !self.is_active() {
            return;
        }
        if self
            .tx
            .try_send(DdnsEvent::Delete {
                scope_id,
                hostname,
                ip,
            })
            .is_err()
        {
            Counters::bump(&self.counters.ddns_errors);
            warn!(%ip, "DDNS 异步队列已满，丢弃本次 DNS 记录删除");
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WebhookPayload<'a> {
    action: &'a str,
    scope_id: ScopeId,
    #[serde(skip_serializing_if = "Option::is_none")]
    hostname: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fqdn: Option<String>,
    ip: IpAddr,
    ttl: u32,
}

async fn worker_loop(
    cfg_lock: Arc<RwLock<Option<DdnsConfig>>>,
    mut rx: mpsc::Receiver<DdnsEvent>,
    counters: Arc<Counters>,
) {
    let http = reqwest::Client::builder()
        .timeout(DDNS_TIMEOUT)
        .build()
        .ok();
    let next_tx_id = AtomicU16::new(1);

    while let Some(ev) = rx.recv().await {
        let Some(cfg) = cfg_lock.read().await.clone().filter(|c| c.enabled) else {
            continue;
        };
        let tsig_secret = cfg.tsig_secret.as_deref().and_then(decode_base64);
        let res = process_event(
            &cfg,
            http.as_ref(),
            tsig_secret.as_deref(),
            &next_tx_id,
            &ev,
        )
        .await;
        match res {
            Ok(()) => Counters::bump(&counters.ddns_updates),
            Err(error) => {
                Counters::bump(&counters.ddns_errors);
                warn!(error = %format!("{error:#}"), ?ev, "DDNS 更新失败");
            }
        }
    }
}

async fn process_event(
    cfg: &DdnsConfig,
    http: Option<&reqwest::Client>,
    tsig_secret: Option<&[u8]>,
    next_tx_id: &AtomicU16,
    ev: &DdnsEvent,
) -> Result<()> {
    let (action, scope_id, raw_host, ip) = match ev {
        DdnsEvent::Upsert {
            scope_id,
            hostname,
            ip,
        } => ("upsert", *scope_id, Some(hostname.as_str()), *ip),
        DdnsEvent::Delete {
            scope_id,
            hostname,
            ip,
        } => ("delete", *scope_id, hostname.as_deref(), *ip),
    };

    let fqdn = raw_host.and_then(|h| cfg.zone.as_deref().and_then(|z| build_fqdn(h, z)));

    // 1. RFC 2136 UDP 动态更新
    if let (Some(server), Some(zone)) = (cfg.server, cfg.zone.as_deref()) {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let tsig = match (cfg.tsig_key_name.as_deref(), tsig_secret) {
            (Some(name), Some(secret)) => Some((name, secret, now_secs)),
            _ => None,
        };

        if let Some(name) = fqdn.as_deref() {
            let rtype = match ip {
                IpAddr::V4(_) => TYPE_A,
                IpAddr::V6(_) => TYPE_AAAA,
            };
            let actions = match ev {
                DdnsEvent::Upsert { .. } => vec![
                    UpdateRr::DeleteRrset {
                        name: name.to_owned(),
                        rtype,
                    },
                    UpdateRr::Add {
                        name: name.to_owned(),
                        rtype,
                        ttl: cfg.ttl,
                        rdata: match ip {
                            IpAddr::V4(v4) => v4.octets().to_vec(),
                            IpAddr::V6(v6) => v6.octets().to_vec(),
                        },
                    },
                ],
                DdnsEvent::Delete { .. } => vec![UpdateRr::DeleteRrset {
                    name: name.to_owned(),
                    rtype,
                }],
            };
            let tx_id = next_tx_id.fetch_add(1, Ordering::Relaxed);
            let pkt = build_update_packet(tx_id, zone, &actions, tsig)?;
            send_dns_update(server, tx_id, &pkt).await?;
            debug!(%server, %name, %ip, action, "RFC 2136 正向记录更新成功");
        }

        if let Some(rev_zone) = cfg.reverse_zone.as_deref().filter(|z| !z.trim().is_empty()) {
            let ptr_name = reverse_ptr_name(ip);
            let actions = match (ev, fqdn.as_deref()) {
                (DdnsEvent::Upsert { .. }, Some(target)) => vec![
                    UpdateRr::DeleteRrset {
                        name: ptr_name.clone(),
                        rtype: TYPE_PTR,
                    },
                    UpdateRr::Add {
                        name: ptr_name,
                        rtype: TYPE_PTR,
                        ttl: cfg.ttl,
                        rdata: encode_dns_name(target)?,
                    },
                ],
                (DdnsEvent::Delete { .. }, _) => vec![UpdateRr::DeleteRrset {
                    name: ptr_name,
                    rtype: TYPE_PTR,
                }],
                _ => Vec::new(),
            };
            if !actions.is_empty() {
                let tx_id = next_tx_id.fetch_add(1, Ordering::Relaxed);
                let pkt = build_update_packet(tx_id, rev_zone, &actions, tsig)?;
                send_dns_update(server, tx_id, &pkt).await?;
                debug!(%server, %ip, action, "RFC 2136 PTR 反向记录更新成功");
            }
        }
    }

    // 2. HTTP Webhook 联动
    if let (Some(url), Some(client)) = (cfg.webhook_url.as_deref(), http) {
        let mut req = client.post(url).json(&WebhookPayload {
            action,
            scope_id,
            hostname: raw_host,
            fqdn,
            ip,
            ttl: cfg.ttl,
        });
        if let Some(tok) = cfg.webhook_token.as_deref().filter(|t| !t.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let resp = req.send().await.context("调用 DDNS Webhook 失败")?;
        if !resp.status().is_success() {
            bail!("DDNS Webhook 返回异常状态码 {}", resp.status());
        }
        debug!(%url, %ip, action, "DDNS Webhook 通知成功");
    }

    Ok(())
}

async fn send_dns_update(server: SocketAddr, tx_id: u16, packet: &[u8]) -> Result<()> {
    let bind_addr: SocketAddr = match server {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    };
    let sock = UdpSocket::bind(bind_addr)
        .await
        .context("绑定 DDNS UDP socket 失败")?;
    sock.send_to(packet, server)
        .await
        .context("发送 RFC 2136 UPDATE 报文失败")?;
    let mut buf = [0u8; 512];
    let (n, _) = tokio::time::timeout(DDNS_TIMEOUT, sock.recv_from(&mut buf))
        .await
        .context("等待 DNS 服务器 UPDATE 响应超时")?
        .context("读取 DNS 服务器响应失败")?;
    let rcode = parse_update_rcode(&buf[..n], tx_id)?;
    if rcode != 0 {
        bail!("DNS 服务器拒绝 UPDATE（RCODE={rcode}）");
    }
    Ok(())
}

// ---------- RFC 2136 报文编码与 RFC 2845/4635 TSIG 签名 ----------

const TYPE_A: u16 = 1;
const TYPE_SOA: u16 = 6;
const TYPE_PTR: u16 = 12;
const TYPE_AAAA: u16 = 28;
const TYPE_TSIG: u16 = 250;
const CLASS_IN: u16 = 1;
const CLASS_ANY: u16 = 255;

#[derive(Clone, Debug)]
pub enum UpdateRr {
    DeleteRrset {
        name: String,
        rtype: u16,
    },
    Add {
        name: String,
        rtype: u16,
        ttl: u32,
        rdata: Vec<u8>,
    },
}

/// 将 DHCP 主机名清洗并拼成给定区域下的合法 FQDN。
pub fn build_fqdn(hostname: &str, zone: &str) -> Option<String> {
    let zone = zone.trim().trim_end_matches('.');
    if zone.is_empty() {
        return None;
    }
    let first_label = hostname.trim().split('.').next()?.trim();
    let cleaned: String = first_label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect::<String>()
        .trim_matches('-')
        .to_ascii_lowercase();
    if cleaned.is_empty() || cleaned.len() > 63 {
        return None;
    }
    Some(format!("{cleaned}.{zone}."))
}

/// 将 IPv4/IPv6 地址转成标准反向解析 PTR 域名。
pub fn reverse_ptr_name(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, d] = v4.octets();
            format!("{d}.{c}.{b}.{a}.in-addr.arpa.")
        }
        IpAddr::V6(v6) => {
            let mut out = String::with_capacity(73);
            for byte in v6.octets().iter().rev() {
                let lo = byte & 0x0f;
                let hi = (byte >> 4) & 0x0f;
                out.push_str(&format!("{lo:x}.{hi:x}."));
            }
            out.push_str("ip6.arpa.");
            out
        }
    }
}

pub fn encode_dns_name(name: &str) -> Result<Vec<u8>> {
    let trimmed = name.trim().trim_end_matches('.');
    let mut out = Vec::with_capacity(trimmed.len() + 2);
    if !trimmed.is_empty() {
        for label in trimmed.split('.') {
            if label.is_empty() || label.len() > 63 || !label.is_ascii() {
                bail!("非法 DNS 域名标签：{name}");
            }
            out.push(label.len() as u8);
            out.extend_from_slice(label.as_bytes());
        }
    }
    out.push(0);
    Ok(out)
}

/// 构造标准 RFC 2136 DNS UPDATE 报文；提供 `tsig` 时附加 HMAC-SHA256 TSIG RR。
pub fn build_update_packet(
    tx_id: u16,
    zone: &str,
    updates: &[UpdateRr],
    tsig: Option<(&str, &[u8], u64)>,
) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(256);
    // Header: ID, Flags (Opcode=5 UPDATE -> 0x2800), ZOCOUNT=1, PRCOUNT=0, UPCOUNT, ADCOUNT=0
    buf.extend_from_slice(&tx_id.to_be_bytes());
    buf.extend_from_slice(&0x2800u16.to_be_bytes());
    buf.extend_from_slice(&1u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&(updates.len() as u16).to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());

    // Zone section: ZNAME, ZTYPE=SOA, ZCLASS=IN
    buf.extend_from_slice(&encode_dns_name(zone)?);
    buf.extend_from_slice(&TYPE_SOA.to_be_bytes());
    buf.extend_from_slice(&CLASS_IN.to_be_bytes());

    // Update section
    for rr in updates {
        match rr {
            UpdateRr::DeleteRrset { name, rtype } => {
                buf.extend_from_slice(&encode_dns_name(name)?);
                buf.extend_from_slice(&rtype.to_be_bytes());
                buf.extend_from_slice(&CLASS_ANY.to_be_bytes());
                buf.extend_from_slice(&0u32.to_be_bytes());
                buf.extend_from_slice(&0u16.to_be_bytes());
            }
            UpdateRr::Add {
                name,
                rtype,
                ttl,
                rdata,
            } => {
                buf.extend_from_slice(&encode_dns_name(name)?);
                buf.extend_from_slice(&rtype.to_be_bytes());
                buf.extend_from_slice(&CLASS_IN.to_be_bytes());
                buf.extend_from_slice(&ttl.to_be_bytes());
                buf.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
                buf.extend_from_slice(rdata);
            }
        }
    }

    // Optional TSIG RR (RFC 2845 / RFC 4635 hmac-sha256.)
    if let Some((key_name, secret, time_signed)) = tsig {
        let key_wire = encode_dns_name(&key_name.to_ascii_lowercase())?;
        let alg_wire = encode_dns_name("hmac-sha256.")?;
        let fudge: u16 = 300;
        let time_bytes = time_signed.to_be_bytes(); // 取低 48 位 [2..8]

        // 计算 TSIG MAC：原始未签名报文（ADCOUNT=0）+ TSIG 变量
        let mut to_sign = Vec::with_capacity(buf.len() + key_wire.len() + alg_wire.len() + 24);
        to_sign.extend_from_slice(&buf);
        to_sign.extend_from_slice(&key_wire);
        to_sign.extend_from_slice(&CLASS_ANY.to_be_bytes());
        to_sign.extend_from_slice(&0u32.to_be_bytes()); // TTL=0
        to_sign.extend_from_slice(&alg_wire);
        to_sign.extend_from_slice(&time_bytes[2..8]);
        to_sign.extend_from_slice(&fudge.to_be_bytes());
        to_sign.extend_from_slice(&0u16.to_be_bytes()); // Error=0
        to_sign.extend_from_slice(&0u16.to_be_bytes()); // Other Len=0

        let mac = hmac_sha256(secret, &to_sign);

        let mut rdata = Vec::with_capacity(alg_wire.len() + 16 + mac.len());
        rdata.extend_from_slice(&alg_wire);
        rdata.extend_from_slice(&time_bytes[2..8]);
        rdata.extend_from_slice(&fudge.to_be_bytes());
        rdata.extend_from_slice(&(mac.len() as u16).to_be_bytes());
        rdata.extend_from_slice(&mac);
        rdata.extend_from_slice(&tx_id.to_be_bytes());
        rdata.extend_from_slice(&0u16.to_be_bytes()); // Error
        rdata.extend_from_slice(&0u16.to_be_bytes()); // Other Len

        // ADCOUNT 改为 1 并追加 TSIG RR
        buf[10..12].copy_from_slice(&1u16.to_be_bytes());
        buf.extend_from_slice(&key_wire);
        buf.extend_from_slice(&TYPE_TSIG.to_be_bytes());
        buf.extend_from_slice(&CLASS_ANY.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        buf.extend_from_slice(&rdata);
    }

    Ok(buf)
}

pub fn parse_update_rcode(resp: &[u8], expected_tx_id: u16) -> Result<u8> {
    if resp.len() < 12 {
        bail!("DNS 响应长度不足 12 字节");
    }
    let id = u16::from_be_bytes([resp[0], resp[1]]);
    if id != expected_tx_id {
        bail!("DNS 响应事务 ID 不匹配（期望 {expected_tx_id}，收到 {id}）");
    }
    let flags = u16::from_be_bytes([resp[2], resp[3]]);
    if (flags & 0x8000) == 0 {
        bail!("收到的不是 DNS 响应报文（QR=0）");
    }
    Ok((flags & 0x000f) as u8)
}

/// 标准 RFC 2104 HMAC-SHA256，直接复用 `sha2::Sha256`，无额外依赖。
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        let hashed = Sha256::digest(key);
        k[..32].copy_from_slice(&hashed);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut mac = [0u8; 32];
    mac.copy_from_slice(&out);
    mac
}

/// 标准 Base64 解码器（RFC 4648，供 TSIG secret 解码使用）。
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.is_empty() || !cleaned.len().is_multiple_of(4) {
        return None;
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(cleaned.len() / 4 * 3);
    for (idx, chunk) in cleaned.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (idx + 1) * 4 == cleaned.len();
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return None;
            }
            out.push((a << 2) | (b >> 4));
        } else if chunk[3] == b'=' {
            if !is_last {
                return None;
            }
            let c = val(chunk[2])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = val(chunk[2])?;
            let d = val(chunk[3])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;

    #[test]
    fn fqdn_ptr_base64_and_hmac_sha256_vector() {
        assert_eq!(
            build_fqdn("B200_Node-01.other", "rack.internal."),
            Some("b200node-01.rack.internal.".into())
        );
        assert_eq!(
            reverse_ptr_name(IpAddr::V4(Ipv4Addr::new(10, 2, 40, 15))),
            "15.40.2.10.in-addr.arpa."
        );
        assert_eq!(
            reverse_ptr_name(IpAddr::V6("2001:db8::1".parse().unwrap())),
            "1.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.8.b.d.0.1.0.0.2.ip6.arpa."
        );
        assert_eq!(
            decode_base64("aGVsbG8=").as_deref(),
            Some(b"hello".as_slice())
        );
        assert!(decode_base64("!!!").is_none());

        // RFC 4231 Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[tokio::test]
    async fn rfc2136_udp_update_with_tsig_and_http_webhook_end_to_end() {
        // 1. Mock UDP RFC 2136 DNS server
        let dns_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let dns_addr = dns_sock.local_addr().unwrap();
        let received_dns = Arc::new(tokio::sync::Mutex::new(Vec::<Vec<u8>>::new()));
        let recv_dns_clone = received_dns.clone();
        let dns_task = tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            loop {
                let Ok((n, peer)) = dns_sock.recv_from(&mut buf).await else {
                    break;
                };
                recv_dns_clone.lock().await.push(buf[..n].to_vec());
                // 回复 NOERROR (QR=1, Opcode=5 -> 0xa800)
                let mut resp = [0u8; 12];
                resp[0..2].copy_from_slice(&buf[0..2]);
                resp[2..4].copy_from_slice(&0xa800u16.to_be_bytes());
                let _ = dns_sock.send_to(&resp, peer).await;
            }
        });

        // 2. Mock HTTP Webhook server
        let webhook_events = Arc::new(tokio::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let wh_clone = webhook_events.clone();
        let app = axum::Router::new().route(
            "/ddns",
            post(
                move |headers: axum::http::HeaderMap,
                      axum::Json(v): axum::Json<serde_json::Value>| {
                    let wh = wh_clone.clone();
                    async move {
                        assert_eq!(
                            headers.get("authorization").and_then(|h| h.to_str().ok()),
                            Some("Bearer wh-secret")
                        );
                        wh.lock().await.push(v);
                        axum::http::StatusCode::OK
                    }
                },
            ),
        );
        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_task = tokio::spawn(async move {
            let _ = axum::serve(http_listener, app).await;
        });

        let cfg = DdnsConfig {
            enabled: true,
            server: Some(dns_addr),
            zone: Some("rack.internal.".into()),
            reverse_zone: Some("2.10.in-addr.arpa.".into()),
            ttl: 300,
            tsig_key_name: Some("lessor-key.".into()),
            tsig_secret: Some("c2VjcmV0a2V5MTIzNDU2".into()), // "secretkey123456"
            webhook_url: Some(format!("http://{http_addr}/ddns")),
            webhook_token: Some("wh-secret".into()),
        };
        assert!(cfg.validate().is_empty());

        let counters = Arc::new(Counters::default());
        let handle = DdnsHandle::spawn(Some(cfg), counters.clone());
        handle.enqueue_upsert(
            ScopeId(1),
            "b200-01".into(),
            IpAddr::V4(Ipv4Addr::new(10, 2, 40, 11)),
        );
        handle.enqueue_delete(
            ScopeId(1),
            Some("b200-01".into()),
            IpAddr::V4(Ipv4Addr::new(10, 2, 40, 11)),
        );

        for _ in 0..40 {
            if Counters::get(&counters.ddns_updates) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(Counters::get(&counters.ddns_updates), 2);
        assert_eq!(Counters::get(&counters.ddns_errors), 0);

        // 验证收到了 4 个 RFC 2136 UDP 包（upsert A + upsert PTR + delete A + delete PTR），且均携带 TSIG (ADCOUNT=1)
        let pkts = received_dns.lock().await;
        assert_eq!(pkts.len(), 4);
        for pkt in pkts.iter() {
            let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
            let adcount = u16::from_be_bytes([pkt[10], pkt[11]]);
            assert_eq!(flags, 0x2800, "必须是 RFC 2136 UPDATE (opcode=5)");
            assert_eq!(adcount, 1, "必须携带 1 条 TSIG Additional 记录");
        }

        // 验证 Webhook 收到 upsert 和 delete 两条 JSON 通知
        let wh = webhook_events.lock().await;
        assert_eq!(wh.len(), 2);
        assert_eq!(wh[0]["action"], "upsert");
        assert_eq!(wh[0]["fqdn"], "b200-01.rack.internal.");
        assert_eq!(wh[1]["action"], "delete");

        dns_task.abort();
        http_task.abort();
    }
}
