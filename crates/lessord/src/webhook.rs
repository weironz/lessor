//! 异步非阻塞事件 Webhook 推送。
//!
//! 用于把 DHCP 关键生命周期事件实时推送到外部装机编排平台（如 ZeroRack）或
//! IM 告警网关（飞书 / 钉钉 / 企微等），避免外部系统高频轮询 `/api/leases`。
//!
//! 特点：
//! - 有界队列 `try_send` 投递，绝不阻塞 DHCP 握手路径；
//! - `--observe` 模式下自动静默；
//! - 支持运行时通过 `PATCH /api/settings` 热更新订阅列表，无需重启；
//! - 支持可选 HMAC-SHA256 签名头 `X-Lessor-Signature: sha256=<hex>`。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use lessor_core::{ScopeId, UnixTime};
use serde::{Deserialize, Serialize};
use tokio::sync::{RwLock, mpsc};
use tracing::{debug, warn};

use crate::state::Counters;

const WEBHOOK_QUEUE_CAPACITY: usize = 256;
const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WebhookConfig {
    #[serde(default)]
    pub enabled: bool,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub secret: Option<String>,
    /// 订阅的事件列表（如 `lease.bound` / `pool.exhausted` / `ip.declined` / `pool.reclaimed`）。
    /// 留空表示接收全部事件。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<String>,
}

impl WebhookConfig {
    pub fn validate(&self) -> Vec<String> {
        let mut errs = Vec::new();
        if !self.enabled {
            return errs;
        }
        let url = self.url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            errs.push(format!(
                "Webhook URL 必须以 http:// 或 https:// 开头：{url}"
            ));
        }
        errs
    }

    pub fn matches_event(&self, event: &str) -> bool {
        self.enabled && (self.events.is_empty() || self.events.iter().any(|e| e == event))
    }

    /// 返回脱敏副本（供 `/api/state` 展示给前端，不泄露原始 secret）。
    pub fn redacted(&self) -> Self {
        let mut copy = self.clone();
        if copy.secret.as_deref().is_some_and(|s| !s.is_empty()) {
            copy.secret = Some("***".into());
        }
        copy
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookEvent {
    pub event: String,
    pub at: UnixTime,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<ScopeId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone)]
pub struct WebhookHandle {
    tx: mpsc::Sender<WebhookEvent>,
    configs: Arc<RwLock<Vec<WebhookConfig>>>,
    counters: Arc<Counters>,
}

impl WebhookHandle {
    pub fn spawn(initial: Vec<WebhookConfig>, counters: Arc<Counters>) -> Self {
        let (tx, rx) = mpsc::channel(WEBHOOK_QUEUE_CAPACITY);
        let configs = Arc::new(RwLock::new(initial));
        let worker_cfgs = configs.clone();
        let worker_counters = counters.clone();
        tokio::spawn(async move {
            worker_loop(rx, worker_cfgs, worker_counters).await;
        });
        Self {
            tx,
            configs,
            counters,
        }
    }

    pub async fn update_configs(&self, next: Vec<WebhookConfig>) {
        *self.configs.write().await = next;
    }

    pub fn emit(&self, ev: WebhookEvent) {
        // 快速无阻塞检查：没有任何配置时直接跳过入队
        if let Ok(g) = self.configs.try_read()
            && !g.iter().any(|c| c.matches_event(&ev.event))
        {
            return;
        }
        if self.tx.try_send(ev).is_err() {
            Counters::bump(&self.counters.webhook_errors);
            warn!("事件 Webhook 异步队列已满，丢弃本次推送");
        }
    }
}

fn sign_body(secret: &str, body: &[u8]) -> String {
    let mac = crate::ddns::hmac_sha256(secret.as_bytes(), body);
    let mut hex = String::with_capacity(7 + 64);
    hex.push_str("sha256=");
    for b in mac {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

pub async fn deliver_one(
    client: &reqwest::Client,
    cfg: &WebhookConfig,
    ev: &WebhookEvent,
) -> Result<u16> {
    let body = serde_json::to_vec(ev).context("序列化 Webhook 事件失败")?;
    let mut req = client
        .post(cfg.url.trim())
        .header("content-type", "application/json; charset=utf-8")
        .header("x-lessor-event", &ev.event);
    if let Some(secret) = cfg.secret.as_deref().filter(|s| !s.is_empty()) {
        req = req.header("x-lessor-signature", sign_body(secret, &body));
    }
    let resp = req
        .body(body)
        .send()
        .await
        .context("发送 Webhook 请求失败")?;
    let code = resp.status().as_u16();
    if !resp.status().is_success() {
        bail!("Webhook {} 返回异常状态码 {code}", cfg.url);
    }
    Ok(code)
}

pub async fn send_test(cfg: &WebhookConfig) -> Result<u16> {
    let errs = cfg.validate();
    if !errs.is_empty() {
        bail!("{}", errs.join("；"));
    }
    let client = reqwest::Client::builder()
        .timeout(WEBHOOK_TIMEOUT)
        .build()
        .context("初始化 HTTP 客户端失败")?;
    let ev = WebhookEvent {
        event: "lessor.test".into(),
        at: crate::state::now(),
        scope_id: None,
        ip: None,
        client: None,
        hostname: None,
        vendor_class: None,
        detail: Some("lessor Webhook 连通性测试".into()),
    };
    deliver_one(&client, cfg, &ev).await
}

async fn worker_loop(
    mut rx: mpsc::Receiver<WebhookEvent>,
    configs: Arc<RwLock<Vec<WebhookConfig>>>,
    counters: Arc<Counters>,
) {
    let Ok(client) = reqwest::Client::builder().timeout(WEBHOOK_TIMEOUT).build() else {
        return;
    };
    while let Some(ev) = rx.recv().await {
        let targets: Vec<WebhookConfig> = configs
            .read()
            .await
            .iter()
            .filter(|c| c.matches_event(&ev.event))
            .cloned()
            .collect();
        for target in targets {
            match deliver_one(&client, &target, &ev).await {
                Ok(code) => {
                    Counters::bump(&counters.webhook_deliveries);
                    debug!(url = %target.url, event = %ev.event, code, "Webhook 推送成功");
                }
                Err(error) => {
                    Counters::bump(&counters.webhook_errors);
                    warn!(url = %target.url, event = %ev.event, error = %format!("{error:#}"), "Webhook 推送失败");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;

    #[tokio::test]
    async fn webhook_dispatcher_delivers_signed_events_and_filters_by_subscription() {
        let captured = Arc::new(tokio::sync::Mutex::new(
            Vec::<(String, String, Vec<u8>)>::new(),
        ));
        let cap_clone = captured.clone();
        let app = axum::Router::new().route(
            "/hook",
            post(
                move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                    let cap = cap_clone.clone();
                    async move {
                        let ev = headers
                            .get("x-lessor-event")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        let sig = headers
                            .get("x-lessor-signature")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        cap.lock().await.push((ev, sig, body.to_vec()));
                        axum::http::StatusCode::OK
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let counters = Arc::new(Counters::default());
        let handle = WebhookHandle::spawn(
            vec![WebhookConfig {
                enabled: true,
                url: format!("http://{addr}/hook"),
                secret: Some("top-secret".into()),
                events: vec!["lease.bound".into(), "pool.exhausted".into()],
            }],
            counters.clone(),
        );

        handle.emit(WebhookEvent {
            event: "lease.bound".into(),
            at: 1000,
            scope_id: Some(ScopeId(1)),
            ip: Some("10.0.0.10".into()),
            client: Some("aa:bb:cc:dd:ee:01".into()),
            hostname: Some("b200-01".into()),
            vendor_class: Some("HTTPClient:Arch:00016".into()),
            detail: None,
        });
        // 未订阅的事件应被跳过
        handle.emit(WebhookEvent {
            event: "ip.declined".into(),
            at: 1001,
            scope_id: Some(ScopeId(1)),
            ip: Some("10.0.0.11".into()),
            client: None,
            hostname: None,
            vendor_class: None,
            detail: None,
        });

        for _ in 0..40 {
            if Counters::get(&counters.webhook_deliveries) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(Counters::get(&counters.webhook_deliveries), 1);
        assert_eq!(Counters::get(&counters.webhook_errors), 0);

        let items = captured.lock().await;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].0, "lease.bound");
        assert_eq!(items[0].1, sign_body("top-secret", &items[0].2));

        srv.abort();
    }
}
