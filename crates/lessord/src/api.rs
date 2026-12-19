//! HTTP / WebSocket 接口。
//!
//! 界面是纯客户端，不带任何特权 —— 网络相关的事全在这个进程里做完，
//! 前端只通过这套接口读状态、下命令。Web 端和 Tauri 桌面端加载的是同一份 UI。

use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{any, delete, get, patch, post};
use lessor_core::{Lease, LeaseState, ScopeId};
use lessor_net::Ipv4Cidr;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;
use tracing::debug;

use crate::config::{DiscoveryMode, DiscoverySettings, Listener};
use crate::state::{
    AppState, ConfigChangeError, DhcpLogEntry, DiscoveryTargetError, LeaseView, ScopeStatus, now,
};
use crate::ui::Assets;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .route("/api/state", get(get_state))
        .route("/api/logs", get(get_logs))
        .route("/api/audit", get(get_audit))
        .route("/api/leases", get(get_leases).delete(clear_leases))
        .route("/api/leases/probe", post(probe_leases))
        .route("/api/leases/{scope_id}/{ip}", delete(revoke_lease))
        .route("/api/interfaces", get(get_interfaces))
        .route("/api/settings", patch(patch_settings))
        .route("/api/ddns/test", post(post_ddns_test))
        .route("/api/webhooks/test", post(post_webhook_test))
        .route("/api/config/export", get(get_config_export))
        .route("/api/config/import", post(post_config_import))
        .route("/api/discover", post(post_discover))
        .route("/api/v1/devices", get(get_devices))
        .route("/api/v1/lease-candidates", get(get_relay_lease_candidates))
        .route("/api/v1/scopes/{id}/discover", post(post_scope_discover))
        .route("/api/v1/scopes/{id}/devices", get(get_scope_devices))
        .route("/api/scopes", get(get_scopes).post(post_scope))
        .route(
            "/api/scopes/{id}",
            get(get_scope).patch(patch_scope).delete(delete_scope),
        )
        .route(
            "/api/scopes/{id}/reservations",
            get(get_reservations).post(post_reservation),
        )
        .route(
            "/api/scopes/{id}/reservations.csv",
            get(get_reservations_csv),
        )
        .route(
            "/api/scopes/{id}/reservations/import",
            post(post_reservations_import),
        )
        .route(
            "/api/scopes/{id}/reservations/{client}",
            patch(patch_reservation).delete(delete_reservation),
        )
        .route(
            "/api/scopes/{id}/boot/http-url",
            get(get_scope_http_url).patch(patch_scope_http_url),
        )
        .route("/api/v6/scopes", get(get_scopes6).post(post_scope6))
        .route("/api/v6/scopes/{id}", delete(delete_scope6))
        .route("/api/v6/leases", get(get_leases6))
        .route("/api/events", get(events))
        .route("/api", any(api_not_found))
        .route("/api/{*rest}", any(api_not_found))
        // 写操作的守卫。放在路由之后、fallback 之前 ——
        // 前端资源和只读接口不受影响。
        .layer(axum::middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
        // 前端资源打包在二进制里，任何未匹配的路径都交给它 ——
        // 这样单页应用的前端路由才不会 404
        .fallback(serve_ui)
        // 所有 /api/*（及 /readyz）的 JSON 响应显式附带 charset=utf-8，
        // 避免 Windows PowerShell 5.1 等旧客户端按 ISO-8859-1 解析中文导致乱码
        .layer(axum::middleware::from_fn(ensure_json_utf8))
}

async fn ensure_json_utf8(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let path = req.uri().path();
    let is_api_or_ready = path == "/api" || path.starts_with("/api/") || path == "/readyz";
    let mut res = next.run(req).await;
    if is_api_or_ready
        && let Some(ct) = res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
        && ct
            .split(';')
            .next()
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        && !ct.to_ascii_lowercase().contains("charset=")
    {
        if ct.trim().eq_ignore_ascii_case("application/json") {
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/json; charset=utf-8"),
            );
        } else if let Ok(val) = axum::http::HeaderValue::from_str(&format!("{ct}; charset=utf-8")) {
            res.headers_mut().insert(header::CONTENT_TYPE, val);
        }
    }
    res
}

async fn healthz() -> &'static str {
    "ok"
}

async fn readyz(State(state): State<AppState>) -> Response {
    let health = state.readiness().await;
    let status = if health.ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(health)).into_response()
}

/// Prometheus 抓取端点。和管理接口同一个监听地址 ——
/// 默认只听 127.0.0.1，要被 Prometheus 抓就得显式 `--http 0.0.0.0:8080`。
async fn metrics(State(state): State<AppState>) -> Response {
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        state.metrics().await,
    )
        .into_response()
}

// ---------- RBAC 权限守卫与审计记录 ----------

fn extract_bearer_token(req: &axum::extract::Request) -> Option<String> {
    if let Some(tok) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    {
        return Some(tok.to_owned());
    }
    // 浏览器 WebSocket 无法自定义 Authorization 头；仅在 /api/events 上回退读取 ?token=...
    if req.uri().path() == "/api/events"
        && let Some(q) = req.uri().query()
    {
        for pair in q.split('&') {
            if let Some(val) = pair.strip_prefix("token=")
                && !val.is_empty()
            {
                return Some(val.to_owned());
            }
        }
    }
    None
}

/// 拦住三类风险并记录所有管理写操作审计日志：
///
/// 1. **DNS rebinding**：写操作校验 Host 头只允许 IP 字面量形式；
/// 2. **RBAC 分级越权**：支持 `--token`（admin）、`--operator-token`（operator）、
///    `--readonly-token`（viewer）。仅配 `--readonly-token` 时也保护 `/api/*` 只读接口；
/// 3. **操作审计**：所有 `/api/*` 写操作（含 401/403 拒绝）均记入审计日志。
async fn guard(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let is_api = path == "/api" || path.starts_with("/api/");
    let is_write = !matches!(method, axum::http::Method::GET | axum::http::Method::HEAD);

    if !is_write {
        if is_api && state.read_auth_required() {
            let presented = extract_bearer_token(&req);
            if state
                .check_auth(presented.as_deref(), crate::audit::Role::Viewer)
                .is_err()
            {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(ApiError {
                        error: "需要 Authorization: Bearer <token>".into(),
                    }),
                )
                    .into_response();
            }
        }
        return next.run(req).await;
    }

    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            req.uri()
                .authority()
                .map(axum::http::uri::Authority::as_str)
        });
    if !host.is_some_and(is_ip_literal_host) {
        if is_api {
            state.record_audit(crate::audit::AuditEntry {
                at: now(),
                role: "anonymous".into(),
                method: method.as_str().to_owned(),
                path,
                status: StatusCode::FORBIDDEN.as_u16(),
                ok: false,
                detail: Some("Host 不是 IP 字面量，拒绝可能的 DNS rebinding".into()),
            });
        }
        return (
            StatusCode::FORBIDDEN,
            Json(ApiError {
                error: "Host 必须是 IP 字面量 —— 拒绝可能的 DNS rebinding".into(),
            }),
        )
            .into_response();
    }

    let presented = extract_bearer_token(&req);
    let required = crate::audit::required_role(&method, &path);
    let role = match state.check_auth(presented.as_deref(), required) {
        Ok(role) => role,
        Err(crate::audit::AuthError::Unauthorized) => {
            if is_api {
                state.record_audit(crate::audit::AuditEntry {
                    at: now(),
                    role: "anonymous".into(),
                    method: method.as_str().to_owned(),
                    path,
                    status: StatusCode::UNAUTHORIZED.as_u16(),
                    ok: false,
                    detail: Some("缺少或无效的访问令牌".into()),
                });
            }
            return (
                StatusCode::UNAUTHORIZED,
                Json(ApiError {
                    error: "需要 Authorization: Bearer <token>".into(),
                }),
            )
                .into_response();
        }
        Err(crate::audit::AuthError::Forbidden { actual, required }) => {
            let msg = format!(
                "当前角色 {} 无权执行此操作，需要 {} 权限",
                actual.as_str(),
                required.as_str()
            );
            if is_api {
                state.record_audit(crate::audit::AuditEntry {
                    at: now(),
                    role: actual.as_str().to_owned(),
                    method: method.as_str().to_owned(),
                    path,
                    status: StatusCode::FORBIDDEN.as_u16(),
                    ok: false,
                    detail: Some(msg.clone()),
                });
            }
            return (StatusCode::FORBIDDEN, Json(ApiError { error: msg })).into_response();
        }
    };

    let res = next.run(req).await;
    if is_api {
        let status = res.status();
        state.record_audit(crate::audit::AuditEntry {
            at: now(),
            role: role.as_str().to_owned(),
            method: method.as_str().to_owned(),
            path,
            status: status.as_u16(),
            ok: status.is_success(),
            detail: None,
        });
    }
    res
}

#[derive(Serialize)]
struct ApiError {
    error: String,
}

/// 校验 HTTP Host / :authority 是否为合法的 IP 字面量（兼容无端口 IPv6 `[::1]`）。
fn is_ip_literal_host(raw: &str) -> bool {
    let host = raw.trim();
    if host.is_empty() {
        return false;
    }
    if let Some(rest) = host.strip_prefix('[') {
        let Some((v6, after)) = rest.split_once(']') else {
            return false;
        };
        if v6.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        return after.is_empty()
            || after
                .strip_prefix(':')
                .is_some_and(|port| port.parse::<u16>().is_ok());
    }
    match host.split_once(':') {
        Some((ip, port)) => ip.parse::<std::net::Ipv4Addr>().is_ok() && port.parse::<u16>().is_ok(),
        None => host.parse::<std::net::Ipv4Addr>().is_ok(),
    }
}

// ---------- 新建作用域 ----------

/// 界面上建作用域用的最小参数集。
///
/// 直连作用域的子网由 `serverIp` 和 `prefix` 推出；经中继的作用域则必须
/// 显式给 `subnet`，因为该网段没有本机网卡可供推导。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewScope {
    name: Option<String>,
    /// 本机用于接收中继单播、并作为 option 54 下发的监听地址。
    server_ip: Ipv4Addr,
    /// 仅 `viaRelay` 时使用的远端网段地址。
    subnet: Option<Ipv4Addr>,
    prefix: u8,
    pool_start: Ipv4Addr,
    pool_end: Ipv4Addr,
    router: Option<Ipv4Addr>,
    #[serde(default)]
    dns: Vec<Ipv4Addr>,
    domain: Option<String>,
    #[serde(default)]
    ntp_servers: Vec<Ipv4Addr>,
    #[serde(default)]
    domain_search: Vec<String>,
    #[serde(default)]
    static_routes: Vec<lessor_core::StaticRoute>,
    #[serde(default)]
    custom_options: Vec<lessor_core::CustomOption>,
    lease_secs: Option<u32>,
    #[serde(default)]
    via_relay: bool,
    /// 网络引导（PXE / iPXE / UEFI HTTP Boot）。不给则只发地址。
    #[serde(default)]
    boot: Option<lessor_core::BootConfig>,
    #[serde(default)]
    boot_policy: Option<lessor_core::BootPolicy>,
    #[serde(default)]
    reservation_identifiers: Option<Vec<lessor_core::ReservationIdentifier>>,
}

async fn post_scope(State(state): State<AppState>, Json(req): Json<NewScope>) -> Response {
    if req.prefix == 0 || req.prefix > 32 {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiError {
                error: "前缀长度要在 1-32 之间".into(),
            }),
        )
            .into_response();
    }
    let Some(pool) = lessor_core::addr::Range::new(req.pool_start, req.pool_end) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiError {
                error: "地址池起止顺序不对".into(),
            }),
        )
            .into_response();
    };

    let mask = u32::MAX
        .checked_shl(32 - u32::from(req.prefix))
        .unwrap_or(0);
    let subnet = Ipv4Addr::from(
        u32::from(if req.via_relay {
            let Some(subnet) = req.subnet else {
                return bad_request("经 DHCP 中继的作用域需要填写远端网段");
            };
            subnet
        } else {
            req.server_ip
        }) & mask,
    );

    let mut scope = lessor_core::Scope::new(
        0,
        req.name.unwrap_or_else(|| "新建".into()),
        subnet,
        req.prefix,
    );
    scope.pools = vec![pool];
    scope.router = req.router;
    scope.dns = req.dns;
    scope.domain = req
        .domain
        .map(|d| d.trim().to_owned())
        .filter(|d| !d.is_empty());
    scope.ntp_servers = req.ntp_servers;
    scope.domain_search = req.domain_search;
    scope.static_routes = req.static_routes;
    scope.custom_options = req.custom_options;
    scope.via_relay = req.via_relay;
    scope.boot = req.boot.filter(|b| !b.is_empty());
    if let Some(policy) = req.boot_policy {
        scope.boot_policy = policy;
    }
    if let Some(ids) = req.reservation_identifiers {
        scope.reservation_identifiers = ids;
    }
    if let Some(secs) = req.lease_secs {
        scope.lease_secs = secs;
        scope.offer_secs = 30.min(secs);
    }

    match state.add_scope(scope, req.server_ip).await {
        Ok(id) => (StatusCode::CREATED, Json(serde_json::json!({ "id": id }))).into_response(),
        Err(error) => config_change_error(error),
    }
}

// ---------- 改 / 删作用域、静态保留 ----------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScopePatchReq {
    name: Option<String>,
    enabled: Option<bool>,
    server_ip: Option<Ipv4Addr>,
    prefix: Option<u8>,
    pool_start: Option<Ipv4Addr>,
    pool_end: Option<Ipv4Addr>,
    /// 显式传 null 可以清掉网关，所以是双层 Option
    #[serde(default, deserialize_with = "double_option")]
    router: Option<Option<Ipv4Addr>>,
    dns: Option<Vec<Ipv4Addr>>,
    #[serde(default, deserialize_with = "double_option")]
    domain: Option<Option<String>>,
    ntp_servers: Option<Vec<Ipv4Addr>>,
    domain_search: Option<Vec<String>>,
    static_routes: Option<Vec<lessor_core::StaticRoute>>,
    custom_options: Option<Vec<lessor_core::CustomOption>>,
    lease_secs: Option<u32>,
    reservation_identifiers: Option<Vec<lessor_core::ReservationIdentifier>>,
    /// 网络引导参数。显式传 null 可以整块清掉。
    #[serde(default, deserialize_with = "double_option")]
    boot: Option<Option<lessor_core::BootConfig>>,
    boot_policy: Option<lessor_core::BootPolicy>,
}

/// 区分"字段没出现"和"字段显式为 null" —— 前者是不改，后者是清空。
fn double_option<'de, D, T>(de: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Deserialize::deserialize(de).map(Some)
}

async fn patch_scope(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    Json(req): Json<ScopePatchReq>,
) -> Response {
    // 地址池要么两端都给，要么都不给
    let pool = match (req.pool_start, req.pool_end) {
        (Some(a), Some(b)) => Some((a, b)),
        (None, None) => None,
        _ => {
            return bad_request("地址池要同时给起止两端");
        }
    };

    let patch = crate::state::ScopePatch {
        name: req.name,
        enabled: req.enabled,
        server_ip: req.server_ip,
        prefix: req.prefix,
        pool,
        router: req.router,
        dns: req.dns,
        domain: req.domain,
        ntp_servers: req.ntp_servers,
        domain_search: req.domain_search,
        static_routes: req.static_routes,
        custom_options: req.custom_options,
        lease_secs: req.lease_secs,
        reservation_identifiers: req.reservation_identifiers,
        boot: req.boot,
        boot_policy: req.boot_policy,
    };
    match state.patch_scope(ScopeId(id), patch).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => config_change_error(error),
    }
}

async fn delete_scope(State(state): State<AppState>, Path(id): Path<u32>) -> Response {
    match state.remove_scope(ScopeId(id)).await {
        Ok(dropped) => Json(serde_json::json!({ "droppedLeases": dropped })).into_response(),
        Err(error) => config_change_error(error),
    }
}

async fn get_scopes(State(state): State<AppState>) -> Json<Vec<ScopeStatus>> {
    Json(state.scope_status().await)
}

async fn get_scope(State(state): State<AppState>, Path(id): Path<u32>) -> Response {
    let scope_id = ScopeId(id);
    match state
        .scope_status()
        .await
        .into_iter()
        .find(|scope| scope.id == scope_id)
    {
        Some(scope) => Json(scope).into_response(),
        None => not_found(&format!("没有 {scope_id} 这个作用域")),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScopeHttpUrl {
    subnet: Ipv4Addr,
    prefix: u8,
    http_url: Option<String>,
}

async fn get_scope_http_url(State(state): State<AppState>, Path(id): Path<u32>) -> Response {
    let scope_id = ScopeId(id);
    match state.scope_http_url(scope_id).await {
        Some((subnet, prefix, http_url)) => Json(ScopeHttpUrl {
            subnet,
            prefix,
            http_url,
        })
        .into_response(),
        None => not_found(&format!("没有 {scope_id} 这个作用域")),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PatchHttpUrlReq {
    #[serde(default, deserialize_with = "double_option")]
    http_url: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    expected: Option<Option<String>>,
}

async fn patch_scope_http_url(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    Json(req): Json<PatchHttpUrlReq>,
) -> Response {
    let Some(http_url) = req.http_url else {
        return bad_request("缺少 httpUrl 字段");
    };
    match state
        .patch_scope_http_url(ScopeId(id), http_url, req.expected)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => config_change_error(error),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReservationItem {
    client: String,
    ip: Ipv4Addr,
    hostname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    boot: Option<lessor_core::ReservationBoot>,
}

async fn get_reservations(State(state): State<AppState>, Path(id): Path<u32>) -> Response {
    let scope_id = ScopeId(id);
    match state.scope_reservations(scope_id).await {
        Some(list) => {
            let items: Vec<ReservationItem> = list
                .into_iter()
                .map(|r| ReservationItem {
                    client: r.client.to_string(),
                    ip: r.ip,
                    hostname: r.hostname,
                    boot: r.boot,
                })
                .collect();
            Json(items).into_response()
        }
        None => not_found(&format!("没有 {scope_id} 这个作用域")),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewReservation {
    /// MAC、`id:` / `opt61:`、`circuit:` 或 `remote:` 客户端标识
    client: String,
    ip: Ipv4Addr,
    hostname: Option<String>,
    #[serde(default)]
    boot: Option<lessor_core::ReservationBoot>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReservationPatchReq {
    ip: Option<Ipv4Addr>,
    #[serde(default, deserialize_with = "double_option")]
    hostname: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    boot: Option<Option<lessor_core::ReservationBoot>>,
}

/// 解析界面 / API / CSV 传来的客户端标识。
/// 支持 MAC、`id:<hex>`（及旧写法 `opt61:<hex>`）、`circuit:<文本|0xhex>`、`remote:<文本|0xhex>`。
fn parse_client(s: &str) -> Option<lessor_core::ClientId> {
    s.parse().ok()
}

async fn post_reservation(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    Json(req): Json<NewReservation>,
) -> Response {
    let Some(client) = parse_client(&req.client) else {
        return bad_request(
            "客户端标识要写成 MAC（ac:1f:6b:…）、id:<十六进制>、circuit:<端口|0x十六进制> 或 remote:<标识|0x十六进制>",
        );
    };
    let r = lessor_core::scope::Reservation {
        client,
        ip: req.ip,
        hostname: req.hostname.filter(|h| !h.is_empty()),
        boot: req.boot,
    };
    match state.add_reservation(ScopeId(id), r).await {
        Ok(()) => StatusCode::CREATED.into_response(),
        Err(error) => config_change_error(error),
    }
}

async fn patch_reservation(
    State(state): State<AppState>,
    Path((id, client)): Path<(u32, String)>,
    Json(req): Json<ReservationPatchReq>,
) -> Response {
    let Some(client) = parse_client(&client) else {
        return bad_request("客户端标识不合法");
    };
    let patch = crate::state::ReservationPatch {
        ip: req.ip,
        hostname: req.hostname,
        boot: req.boot,
    };
    match state.patch_reservation(ScopeId(id), &client, patch).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => config_change_error(error),
    }
}

async fn delete_reservation(
    State(state): State<AppState>,
    Path((id, client)): Path<(u32, String)>,
) -> Response {
    let Some(client) = parse_client(&client) else {
        return bad_request("客户端标识不合法");
    };
    match state.remove_reservation(ScopeId(id), &client).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(ApiError {
                error: "没有这条保留".into(),
            }),
        )
            .into_response(),
        Err(error) => config_change_error(error),
    }
}

fn bad_request(msg: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(ApiError {
            error: msg.to_owned(),
        }),
    )
        .into_response()
}

fn not_found(msg: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ApiError {
            error: msg.to_owned(),
        }),
    )
        .into_response()
}

async fn api_not_found() -> Response {
    not_found("接口不存在")
}

fn config_change_error(error: ConfigChangeError) -> Response {
    let (status, error) = match error {
        ConfigChangeError::Invalid(problems) => (StatusCode::BAD_REQUEST, problems.join("；")),
        ConfigChangeError::NotFound(message) => (StatusCode::NOT_FOUND, message),
        ConfigChangeError::Conflict(message) => (StatusCode::CONFLICT, message),
        ConfigChangeError::Persist => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "配置保存失败，本次修改未生效。请检查配置目录权限、存储空间和服务日志后重试。".into(),
        ),
    };
    (status, Json(ApiError { error })).into_response()
}

// ---------- 状态 ----------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StateResponse {
    version: &'static str,
    started_at: u64,
    uptime_secs: u64,
    scopes: Vec<ScopeStatus>,
    listeners: Vec<Listener>,
    discovery: DiscoverySettings,
    #[serde(skip_serializing_if = "Option::is_none")]
    ddns: Option<crate::ddns::DdnsConfig>,
    webhooks: Vec<crate::webhook::WebhookConfig>,
    /// 写操作是否需要令牌。界面据此决定要不要提示输入。
    auth_required: bool,
    /// 只读接口是否也需要令牌（配置了 `--readonly-token` 时为 true）。
    read_auth_required: bool,
    /// 当前请求对应的角色（`admin` / `operator` / `viewer`，未携带有效令牌时为 `None`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<crate::audit::Role>,
    /// 是否处于 `--observe` 只看不答模式（前端与自动化据此避免触发主动发包接口）。
    observing: bool,
    /// "监听中但一个请求都没收到"时的提示；正常收包时为 `None`。
    ///
    /// 只写日志不够 —— 现场装机的人盯着的是界面，不是终端。
    quiet_note: Option<String>,
    /// 上面那条成立时该按什么顺序排查。界面直接展开给人看。
    quiet_hint: Option<&'static str>,
}

async fn get_state(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Json<StateResponse> {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let quiet_note = crate::health::quiet_note(&st);
    Json(StateResponse {
        version: env!("CARGO_PKG_VERSION"),
        started_at: st.started_at,
        uptime_secs: st.uptime_secs(),
        scopes: st.scope_status().await,
        listeners: st.listeners().await,
        discovery: st.discovery_settings().await,
        ddns: st.ddns_config().await.map(|d| d.redacted()),
        webhooks: st
            .webhooks_config()
            .await
            .into_iter()
            .map(|w| w.redacted())
            .collect(),
        auth_required: st.auth_enabled(),
        read_auth_required: st.read_auth_required(),
        role: st.effective_role(presented),
        observing: st.observing(),
        quiet_hint: quiet_note.is_some().then(crate::health::quiet_hint),
        quiet_note,
    })
}

async fn get_leases(State(st): State<AppState>) -> Json<Vec<LeaseView>> {
    Json(st.lease_views().await)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct LogsQuery {
    mac: Option<String>,
    scope_id: Option<u32>,
    limit: Option<usize>,
}

async fn get_logs(
    State(st): State<AppState>,
    Query(query): Query<LogsQuery>,
) -> Json<Vec<DhcpLogEntry>> {
    Json(
        st.dhcp_logs(
            query.mac.as_deref(),
            query.scope_id.map(ScopeId),
            query.limit,
        )
        .await,
    )
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct AuditQuery {
    role: Option<String>,
    method: Option<String>,
    path: Option<String>,
    limit: Option<usize>,
}

async fn get_audit(
    State(st): State<AppState>,
    Query(query): Query<AuditQuery>,
) -> Json<Vec<crate::audit::AuditEntry>> {
    Json(st.audit_entries(
        query.role.as_deref(),
        query.method.as_deref(),
        query.path.as_deref(),
        query.limit,
    ))
}

// ---------- DHCPv6 作用域与租约 ----------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewScope6 {
    name: Option<String>,
    prefix: std::net::Ipv6Addr,
    prefix_len: u8,
    #[serde(default)]
    pools: Vec<lessor_core::dhcp6::Range6>,
    #[serde(default)]
    reservations: Vec<lessor_core::dhcp6::Reservation6>,
    #[serde(default)]
    dns: Vec<std::net::Ipv6Addr>,
    bootfile_url: Option<String>,
    preferred_secs: Option<u32>,
    valid_secs: Option<u32>,
    #[serde(default)]
    stateless_only: bool,
    pd_prefix: Option<std::net::Ipv6Addr>,
    pd_prefix_len: Option<u8>,
    pd_delegated_len: Option<u8>,
}

async fn get_scopes6(State(st): State<AppState>) -> Json<Vec<crate::state::Scope6Status>> {
    Json(st.scopes6().await)
}

async fn post_scope6(State(st): State<AppState>, Json(req): Json<NewScope6>) -> Response {
    let mut scope = lessor_core::dhcp6::Scope6::new(
        0,
        req.name.unwrap_or_else(|| "v6".into()),
        req.prefix,
        req.prefix_len,
    );
    scope.pools = req.pools;
    scope.reservations = req.reservations;
    scope.dns = req.dns;
    scope.bootfile_url = req.bootfile_url.filter(|u| !u.trim().is_empty());
    if let Some(p) = req.preferred_secs {
        scope.preferred_secs = p;
    }
    if let Some(v) = req.valid_secs {
        scope.valid_secs = v;
    }
    scope.stateless_only = req.stateless_only;
    scope.pd_prefix = req.pd_prefix;
    scope.pd_prefix_len = req.pd_prefix_len;
    scope.pd_delegated_len = req.pd_delegated_len;
    match st.add_scope6(scope).await {
        Ok(id) => (StatusCode::CREATED, Json(serde_json::json!({ "id": id }))).into_response(),
        Err(error) => config_change_error(error),
    }
}

async fn delete_scope6(State(st): State<AppState>, Path(id): Path<u32>) -> Response {
    match st.remove_scope6(ScopeId(id)).await {
        Ok(dropped) => Json(serde_json::json!({ "droppedLeases": dropped })).into_response(),
        Err(error) => config_change_error(error),
    }
}

async fn get_leases6(State(st): State<AppState>) -> Json<Vec<lessor_core::dhcp6::Lease6>> {
    Json(st.leases6().await)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ClearLeasesQuery {
    scope_id: Option<u32>,
    #[serde(default)]
    offline_only: bool,
}

async fn clear_leases(
    State(st): State<AppState>,
    Query(query): Query<ClearLeasesQuery>,
) -> Json<serde_json::Value> {
    let cleared = st
        .clear_leases(query.scope_id.map(ScopeId), query.offline_only)
        .await;
    Json(serde_json::json!({ "cleared": cleared }))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ProbeLeasesRequest {
    scope_id: Option<u32>,
    timeout_ms: Option<u64>,
}

async fn probe_leases(
    State(st): State<AppState>,
    body: Option<Json<ProbeLeasesRequest>>,
) -> Response {
    if st.observing() {
        return (
            StatusCode::CONFLICT,
            Json(ApiError {
                error: "当前处于 --observe 只看不答模式，禁止主动探测租约".into(),
            }),
        )
            .into_response();
    }
    let req = body.map(|Json(v)| v).unwrap_or_default();
    let timeout = Duration::from_millis(req.timeout_ms.unwrap_or(450).clamp(150, 3_000));
    Json(st.probe_leases(req.scope_id.map(ScopeId), timeout).await).into_response()
}

// ---------- Relay 租约候选（给 bmc-provisioner 等自动化消费者） ----------

/// Relay 网段没有本机二层链路，不能做 ARP/IPMI 扫描来确认 BMC；但 DHCP ACK
/// 已经提供了 MAC 与当前地址。这个接口刻意只暴露 **已启用 Relay 作用域** 中
/// 尚未过期的 Bound 租约，调用方仍须以 Redfish 连接确认它确实是 BMC。
///
/// 这不是 `/api/leases` 的替代品：后者是管理界面的原始租约表，稳定的跨程序
/// 契约应有作用域元数据且不能混入 OFFER、过期和直连网段的普通客户端。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LeaseCandidatesQuery {
    scope_id: Option<u32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RelayLeaseCandidate {
    scope: ScopeReference,
    ip: Ipv4Addr,
    mac: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    hostname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vendor_class: Option<String>,
    expires_at: u64,
    first_seen: u64,
    last_seen: u64,
}

/// Read active relay leases as **candidates**, never as asserted BMC identities.
async fn get_relay_lease_candidates(
    State(state): State<AppState>,
    Query(query): Query<LeaseCandidatesQuery>,
) -> Json<Data<Vec<RelayLeaseCandidate>>> {
    let scopes: HashMap<ScopeId, ScopeReference> = state
        .scope_status()
        .await
        .into_iter()
        .filter(|scope| scope.enabled && scope.via_relay)
        .filter(|scope| query.scope_id.is_none_or(|id| scope.id == ScopeId(id)))
        .map(|scope| {
            (
                scope.id,
                ScopeReference {
                    id: scope.id,
                    name: scope.name,
                    subnet: scope.subnet,
                    prefix: scope.prefix,
                    server_ip: scope.server_ip,
                },
            )
        })
        .collect();
    let current = now();
    let mut candidates: Vec<_> = state
        .leases()
        .await
        .into_iter()
        .filter(|lease| lease.state == LeaseState::Bound && !lease.is_expired(current))
        .filter_map(|lease| {
            let scope = scopes.get(&lease.scope_id)?.clone();
            // 既支持纯 MAC 租约，也支持 OpenBMC / systemd-networkd 等发 Option 61 DUID 但保留硬件 MAC 的租约
            let mac = lease.hardware_mac()?;
            Some(RelayLeaseCandidate {
                scope,
                ip: lease.ip,
                mac: mac.to_string(),
                hostname: lease.hostname,
                vendor_class: lease.vendor_class,
                expires_at: lease.expires_at,
                first_seen: lease.created_at,
                last_seen: lease.last_seen,
            })
        })
        .collect();
    candidates.sort_by_key(|candidate| (candidate.scope.id, candidate.ip));
    Json(Data { data: candidates })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SettingsPatchRequest {
    discovery_mode: Option<DiscoveryMode>,
    discovery_interval_secs: Option<u64>,
    #[serde(default, deserialize_with = "double_option")]
    ddns: Option<Option<crate::ddns::DdnsConfig>>,
    webhooks: Option<Vec<crate::webhook::WebhookConfig>>,
}

async fn patch_settings(
    State(state): State<AppState>,
    Json(patch): Json<SettingsPatchRequest>,
) -> Response {
    match state
        .update_global_settings(
            patch.discovery_mode,
            patch.discovery_interval_secs,
            patch.ddns,
            patch.webhooks,
        )
        .await
    {
        Ok((discovery, ddns, webhooks)) => Json(serde_json::json!({
            "discovery": discovery,
            "ddns": ddns.map(|d| d.redacted()),
            "webhooks": webhooks.into_iter().map(|w| w.redacted()).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(error) => config_change_error(error),
    }
}

async fn post_ddns_test(
    State(state): State<AppState>,
    body: Option<Json<crate::ddns::DdnsConfig>>,
) -> Response {
    let mut cfg = match body {
        Some(Json(c)) => c,
        None => match state.ddns_config().await {
            Some(c) => c,
            None => return bad_request("尚未配置 DDNS"),
        },
    };
    if cfg.tsig_secret.as_deref() == Some("***") {
        cfg.tsig_secret = state.ddns_config().await.and_then(|old| old.tsig_secret);
    }
    if cfg.webhook_token.as_deref() == Some("***") {
        cfg.webhook_token = state.ddns_config().await.and_then(|old| old.webhook_token);
    }
    match crate::ddns::test_config(&cfg).await {
        Ok(detail) => Json(serde_json::json!({ "ok": true, "detail": detail })).into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(ApiError {
                error: format!("{err:#}"),
            }),
        )
            .into_response(),
    }
}

async fn post_webhook_test(
    State(state): State<AppState>,
    Json(mut cfg): Json<crate::webhook::WebhookConfig>,
) -> Response {
    cfg.enabled = true;
    if cfg.secret.as_deref() == Some("***") {
        cfg.secret = state
            .webhooks_config()
            .await
            .into_iter()
            .find(|old| old.url == cfg.url)
            .and_then(|old| old.secret);
    }
    match crate::webhook::send_test(&cfg).await {
        Ok(status) => Json(serde_json::json!({ "ok": true, "status": status })).into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(ApiError {
                error: format!("{err:#}"),
            }),
        )
            .into_response(),
    }
}

async fn get_config_export(State(state): State<AppState>) -> Response {
    let cfg = state.export_config().await;
    match serde_json::to_string_pretty(&cfg) {
        Ok(body) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/json; charset=utf-8"),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"lessor-config.json\"",
                ),
            ],
            body,
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: format!("导出配置失败：{err}"),
            }),
        )
            .into_response(),
    }
}

async fn post_config_import(
    State(state): State<AppState>,
    Json(cfg): Json<crate::config::Config>,
) -> Response {
    match state.import_config(cfg).await {
        Ok((scopes, scopes6, listeners)) => Json(serde_json::json!({
            "scopes": scopes,
            "scopes6": scopes6,
            "listeners": listeners,
        }))
        .into_response(),
        Err(err) => config_change_error(err),
    }
}

async fn get_reservations_csv(State(state): State<AppState>, Path(id): Path<u32>) -> Response {
    let scope_id = ScopeId(id);
    let Some(list) = state.scope_reservations(scope_id).await else {
        return not_found(&format!("没有 {scope_id} 这个作用域"));
    };
    let mut csv = String::from("client,ip,hostname,httpUrl,bootDisabled\n");
    for r in list {
        let host = r.hostname.as_deref().unwrap_or("");
        let http_url = r
            .boot
            .as_ref()
            .and_then(|b| b.http_url.as_deref())
            .unwrap_or("");
        let disabled = r.boot.as_ref().is_some_and(|b| b.disabled);
        let client_col = {
            let s = r.client.to_string();
            if s.contains(',') || s.contains('\n') || s.contains('\r') {
                r.client.to_hex_label()
            } else {
                s
            }
        };
        csv.push_str(&format!(
            "{},{},{},{},{}\n",
            client_col,
            r.ip,
            host,
            http_url,
            if disabled { "true" } else { "false" }
        ));
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"reservations.csv\"",
            ),
        ],
        csv,
    )
        .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportReservationsReq {
    csv: String,
    #[serde(default)]
    replace: bool,
    #[serde(default)]
    dry_run: bool,
}

async fn post_reservations_import(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    Json(req): Json<ImportReservationsReq>,
) -> Response {
    let mut parsed = Vec::new();
    let mut errs = Vec::new();
    for (idx, raw_line) in req.csv.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // 跳过表头行（如 client,ip,hostname... 或 mac,ip,...）
        let lower = line.to_ascii_lowercase();
        if parsed.is_empty() && (lower.starts_with("client,") || lower.starts_with("mac,")) {
            continue;
        }
        let cols: Vec<&str> = line.split(',').map(str::trim).collect();
        if cols.len() < 2 {
            errs.push(format!("第 {line_no} 行至少需要 client,ip 两列"));
            continue;
        }
        let Some(client) = parse_client(cols[0]) else {
            errs.push(format!("第 {line_no} 行客户端标识不合法：{}", cols[0]));
            continue;
        };
        let Ok(ip) = cols[1].parse::<Ipv4Addr>() else {
            errs.push(format!("第 {line_no} 行 IP 不合法：{}", cols[1]));
            continue;
        };
        let hostname = cols
            .get(2)
            .copied()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let http_url = cols
            .get(3)
            .copied()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let disabled = cols
            .get(4)
            .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes"));
        let boot = if disabled || http_url.is_some() {
            Some(lessor_core::ReservationBoot {
                disabled,
                http_url,
                ..Default::default()
            })
        } else {
            None
        };
        parsed.push(lessor_core::Reservation {
            client,
            ip,
            hostname,
            boot,
        });
    }
    if !errs.is_empty() {
        return bad_request(&errs.join("；"));
    }
    if parsed.is_empty() {
        return bad_request("CSV 中没有可导入的保留条目");
    }
    match state
        .import_reservations_bulk(ScopeId(id), parsed, req.replace, req.dry_run)
        .await
    {
        Ok(imported) => Json(serde_json::json!({
            "imported": imported,
            "replaced": req.replace,
            "dryRun": req.dry_run,
        }))
        .into_response(),
        Err(err) => config_change_error(err),
    }
}

async fn revoke_lease(
    State(st): State<AppState>,
    Path((scope_id, ip)): Path<(u32, Ipv4Addr)>,
) -> Response {
    if st.revoke(ScopeId(scope_id), ip).await {
        StatusCode::NO_CONTENT.into_response()
    } else {
        not_found("没有这条租约")
    }
}

// ---------- 网卡与发现 ----------

async fn get_interfaces() -> Response {
    match tokio::task::spawn_blocking(lessor_net::interfaces).await {
        Ok(Ok(list)) => Json(list).into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: e.to_string(),
            }),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: format!("网卡枚举任务失败：{e}"),
            }),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscoverRequest {
    /// 在哪个网段上找 —— 通常填本机某块网卡的地址
    addr: Ipv4Addr,
    prefix: u8,
    /// 是否逐个探测整个网段。默认开，网段过大时服务端会自动跳过。
    #[serde(default = "yes")]
    sweep: bool,
    /// 每轮等待毫秒数
    #[serde(default = "default_wait_ms")]
    wait_ms: u64,
}

fn yes() -> bool {
    true
}

fn default_wait_ms() -> u64 {
    1500
}

async fn post_discover(
    State(state): State<AppState>,
    Json(req): Json<DiscoverRequest>,
) -> Response {
    if state.observing() {
        return (
            StatusCode::CONFLICT,
            Json(ApiError {
                error: "当前处于 --observe 只看不答模式，禁止主动网络发现".into(),
            }),
        )
            .into_response();
    }
    if state.discovery_settings().await.mode == DiscoveryMode::Disabled {
        return (
            StatusCode::CONFLICT,
            Json(ApiError {
                error: "设备发现已在设置中禁用".into(),
            }),
        )
            .into_response();
    }
    if req.prefix == 0 || req.prefix > 32 {
        return bad_request("前缀长度必须在 1-32 之间");
    }
    let mut opts = discovery::Options::new(Ipv4Cidr {
        addr: req.addr,
        prefix: req.prefix,
    });
    opts.sweep = req.sweep;
    // 给个上限，避免前端传一个巨大的值把请求挂死
    opts.wait = Duration::from_millis(req.wait_ms.clamp(200, 10_000));

    Json(discovery::scan(opts).await).into_response()
}

// ---------- 面向自动化的作用域设备 API ----------

/// v1 设备类型是服务端的语义判断，不让 Ansible 自己从 MAC、厂商字符串或
/// 扫描来源猜测。当前 `bmc` 仅在 RMCP/IPMI 明确确认后给出，宁可漏报也不
/// 把普通邻居表项目误当成 BMC。
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum DeviceKind {
    Bmc,
    Device,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
enum DeviceConfidence {
    Confirmed,
    Low,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScopeDiscoverRequest {
    /// 是否逐个探测整个网段；默认开启，超过 discovery 的安全上限时会跳过。
    #[serde(default = "yes")]
    sweep: bool,
    #[serde(default = "default_wait_ms")]
    wait_ms: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DevicesQuery {
    kind: Option<DeviceKind>,
    scope_id: Option<ScopeId>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeviceRecord {
    ip: Ipv4Addr,
    #[serde(skip_serializing_if = "Option::is_none")]
    mac: Option<lessor_core::MacAddr>,
    kind: DeviceKind,
    confidence: DeviceConfidence,
    sources: Vec<discovery::Method>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    first_seen: u64,
    last_seen: u64,
    /// 如果设备地址是本服务在该作用域下发的，则把 DHCP 租约一并关联。
    #[serde(skip_serializing_if = "Option::is_none")]
    lease: Option<Lease>,
    /// True only for the address currently bound by this scope's DHCP service. Discovery history
    /// intentionally survives a rescan, so consumers must not mistake an old IP for the device's
    /// current DHCP address.
    active_lease: bool,
    /// The one address callers should use for this MAC: an active lease wins; otherwise the
    /// newest confirmed discovery survives daemon restarts where a client has not renewed yet.
    current_address: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScopeDevices {
    scope: ScopeReference,
    scanned_at: u64,
    devices: Vec<DeviceRecord>,
}

/// 发现记录的稳定归属是 scopeId；其他字段从当前作用域实时投影，改名或
/// 调整显示信息不会让缓存保留过期副本。
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScopeReference {
    id: ScopeId,
    name: String,
    subnet: Ipv4Addr,
    prefix: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_ip: Option<Ipv4Addr>,
}

#[derive(Serialize)]
struct Data<T> {
    data: T,
}

fn build_scope_devices(
    scope: lessor_core::Scope,
    server_ip: Option<Ipv4Addr>,
    discovery: crate::state::CachedDiscovery,
    leases: Vec<Lease>,
    kind: Option<DeviceKind>,
    current: u64,
) -> ScopeDevices {
    let active_leases: HashMap<Ipv4Addr, Lease> = leases
        .into_iter()
        .filter(|lease| lease.is_active(current))
        .map(|lease| (lease.ip, lease))
        .collect();
    let mut newest_by_identity: HashMap<String, (bool, u64, Ipv4Addr)> = HashMap::new();
    for cached in &discovery.devices {
        let active_lease = active_leases.contains_key(&cached.device.ip);
        let identity = cached
            .device
            .mac
            .map(|mac| mac.to_string())
            .unwrap_or_else(|| format!("ip:{}", cached.device.ip));
        let replace = newest_by_identity
            .get(&identity)
            .is_none_or(|(was_active, last_seen, _)| {
                (active_lease && !was_active)
                    || (active_lease == *was_active && cached.last_seen > *last_seen)
            });
        if replace {
            newest_by_identity.insert(identity, (active_lease, cached.last_seen, cached.device.ip));
        }
    }
    let current_addresses: HashSet<Ipv4Addr> = newest_by_identity
        .into_values()
        .map(|(_, _, ip)| ip)
        .collect();
    let devices = discovery
        .devices
        .into_iter()
        .map(|cached| {
            let device_kind = if cached.device.is_bmc {
                DeviceKind::Bmc
            } else {
                DeviceKind::Device
            };
            (cached, device_kind)
        })
        .filter(|(_, device_kind)| kind.is_none_or(|wanted| wanted == *device_kind))
        .map(|(cached, device_kind)| {
            let lease = active_leases.get(&cached.device.ip).cloned();
            DeviceRecord {
                ip: cached.device.ip,
                mac: cached.device.mac,
                kind: device_kind,
                confidence: if cached.device.is_bmc {
                    DeviceConfidence::Confirmed
                } else {
                    DeviceConfidence::Low
                },
                sources: cached.device.via,
                note: cached.device.note,
                first_seen: cached.first_seen,
                last_seen: cached.last_seen,
                active_lease: lease.is_some(),
                current_address: current_addresses.contains(&cached.device.ip),
                lease,
            }
        })
        .collect();
    ScopeDevices {
        scope: ScopeReference {
            id: scope.id,
            name: scope.name,
            subnet: scope.subnet,
            prefix: scope.prefix,
            server_ip,
        },
        scanned_at: discovery.scanned_at,
        devices,
    }
}

/// 聚合作用域设备缓存。GET 永远不发包；没有缓存的作用域不会出现在结果中，
/// 调用方可结合 /api/state 区分“尚未扫描”和“扫描为空”。
async fn get_devices(State(state): State<AppState>, Query(query): Query<DevicesQuery>) -> Response {
    let current = now();
    let collections: Vec<ScopeDevices> = state
        .discovery_snapshot(query.scope_id)
        .await
        .into_iter()
        .filter_map(|(scope, server_ip, discovery, leases)| {
            let discovery = discovery?;
            Some(build_scope_devices(
                scope, server_ip, discovery, leases, query.kind, current,
            ))
        })
        .collect();
    Json(Data { data: collections }).into_response()
}

async fn get_scope_devices(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    Query(query): Query<DevicesQuery>,
) -> Response {
    let scope_id = ScopeId(id);
    let current = now();
    let Some((scope, server_ip, discovery, leases)) = state
        .discovery_snapshot(Some(scope_id))
        .await
        .into_iter()
        .next()
    else {
        return not_found(&format!("没有 {scope_id} 这个作用域"));
    };
    match discovery {
        Some(discovery) => Json(Data {
            data: build_scope_devices(scope, server_ip, discovery, leases, query.kind, current),
        })
        .into_response(),
        None => not_found("这个作用域尚未执行设备发现"),
    }
}

async fn post_scope_discover(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    Json(req): Json<ScopeDiscoverRequest>,
) -> Response {
    if state.observing() {
        return (
            StatusCode::CONFLICT,
            Json(ApiError {
                error: "当前处于 --observe 只看不答模式，禁止主动网络发现".into(),
            }),
        )
            .into_response();
    }
    if state.discovery_settings().await.mode == DiscoveryMode::Disabled {
        return (
            StatusCode::CONFLICT,
            Json(ApiError {
                error: "设备发现已在设置中禁用".into(),
            }),
        )
            .into_response();
    }
    let scope_id = ScopeId(id);
    let target = match state.discovery_target(scope_id).await {
        Ok(target) => target,
        Err(DiscoveryTargetError::NotFound(_)) => {
            return (
                StatusCode::NOT_FOUND,
                Json(ApiError {
                    error: format!("没有 {scope_id} 这个作用域"),
                }),
            )
                .into_response();
        }
        Err(error) => {
            return (
                StatusCode::CONFLICT,
                Json(ApiError {
                    error: error.to_string(),
                }),
            )
                .into_response();
        }
    };

    let mut options = discovery::Options::new(target);
    options.sweep = req.sweep;
    options.wait = Duration::from_millis(req.wait_ms.clamp(200, 10_000));
    let devices = discovery::scan(options).await;
    state.record_discovery(scope_id, devices).await;

    let current = now();
    match state
        .discovery_snapshot(Some(scope_id))
        .await
        .into_iter()
        .next()
        .and_then(|(scope, server_ip, discovery, leases)| {
            Some(build_scope_devices(
                scope, server_ip, discovery?, leases, None, current,
            ))
        }) {
        Some(devices) => Json(Data { data: devices }).into_response(),
        // 作用域可能在扫描期间被删除；不要把旧扫描结果泄露给已经不存在的作用域。
        None => not_found(&format!("作用域 {scope_id} 在发现期间已删除")),
    }
}

// ---------- 事件流 ----------

async fn events(ws: WebSocketUpgrade, State(st): State<AppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| pump(socket, st))
}

/// 把事件流推给一个 WebSocket 客户端，直到对端断开。
async fn pump(mut socket: WebSocket, st: AppState) {
    let mut rx = st.subscribe();
    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Ok(ev) => {
                    let Ok(text) = serde_json::to_string(&ev) else { continue };
                    if socket.send(WsMessage::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                // 客户端太慢跟不上。丢掉的事件不重发 —— 保证 DHCP 主循环
                // 永远不会被一个卡住的浏览器拖住。
                Err(RecvError::Lagged(n)) => {
                    debug!(skipped = n, "WebSocket 客户端跟不上，已丢弃部分事件");
                    let notice = serde_json::json!({ "kind": "lagged", "skipped": n });
                    if socket
                        .send(WsMessage::Text(notice.to_string().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(RecvError::Closed) => break,
            },
            // 对端关闭或出错时结束这个连接
            incoming = socket.recv() => match incoming {
                None | Some(Err(_)) | Some(Ok(WsMessage::Close(_))) => break,
                Some(Ok(_)) => {}
            },
        }
    }
}

// ---------- 前端资源 ----------

async fn serve_ui(uri: Uri) -> Response {
    if uri.path() == "/api" || uri.path().starts_with("/api/") {
        return api_not_found().await;
    }

    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };

    if let Some(f) = Assets::get(path) {
        return (
            [(header::CONTENT_TYPE, f.metadata.mimetype())],
            Body::from(f.data.into_owned()),
        )
            .into_response();
    }

    // 单页应用的前端路由：非资源路径一律回 index.html，由前端接管
    if let Some(f) = Assets::get("index.html") {
        return (
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            Body::from(f.data.into_owned()),
        )
            .into_response();
    }

    // 没有构建过前端时给一份能用的说明，而不是空白的 404
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        concat!(
            "lessor ",
            env!("CARGO_PKG_VERSION"),
            "\n\n界面尚未构建。在 ui/ 目录执行 `bun install && bun run build`，\n",
            "然后重新编译 lessord。\n\n可用接口：\n",
            "  GET    /healthz\n",
            "  GET    /readyz\n",
            "  GET    /api/state\n",
            "  GET    /api/leases\n",
            "  DELETE /api/leases/{scope_id}/{ip}\n",
            "  GET    /api/interfaces\n",
            "  POST   /api/discover\n",
            "  GET    /api/events   (WebSocket)\n",
        ),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with_scope() -> AppState {
        let scope = lessor_core::Scope::new(1, "BMC direct", Ipv4Addr::new(192, 168, 1, 0), 24);
        AppState::new(crate::config::Config {
            listeners: Vec::new(),
            scopes: vec![scope],
            discovery: crate::config::DiscoverySettings::default(),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn readiness_tracks_the_lifetime_of_a_relay_listener() {
        let ip = Ipv4Addr::LOCALHOST;
        let mut scope = lessor_core::Scope::new(1, "remote", Ipv4Addr::new(192, 0, 2, 0), 24);
        scope.via_relay = true;
        let listener = Listener::for_local_address(ip).unwrap();
        let state = AppState::new(crate::config::Config {
            listeners: vec![listener.clone()],
            scopes: vec![scope],
            discovery: Default::default(),
            ..Default::default()
        });
        assert_eq!(
            readyz(State(state.clone())).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        let task = tokio::spawn(crate::dhcp::serve(
            state.clone(),
            listener,
            crate::dhcp::Ports {
                server: 0,
                client: 0,
            },
        ));
        tokio::time::timeout(Duration::from_secs(3), async {
            while !state.readiness().await.ready {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(readyz(State(state.clone())).await.status(), StatusCode::OK);
        assert!(!state.clone().with_observe(true).readiness().await.ready);
        task.abort();
        let _ = task.await;
        assert_eq!(
            readyz(State(state)).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn configuration_io_error_returns_500_without_publishing_changes() {
        use crate::config::Config;
        use lessor_core::{Range, Scope};
        let dir = std::env::temp_dir().join(format!(
            "lessor-api-persist-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());
        let path = dir.join("lessor.json");
        // A directory where the file should be deterministically exercises a failed atomic rename.
        std::fs::create_dir(&path).unwrap();
        let ip = Ipv4Addr::new(192, 0, 2, 1);
        let listener = Listener {
            server_ip: ip,
            iface: None,
        };
        let mut scope = Scope::new(1, "original", Ipv4Addr::new(192, 0, 2, 0), 24);
        scope.pools =
            vec![Range::new(Ipv4Addr::new(192, 0, 2, 10), Ipv4Addr::new(192, 0, 2, 20)).unwrap()];
        let original = "02:00:00:00:00:01";
        let second = "02:00:00:00:00:02";
        scope.reservations.push(lessor_core::Reservation {
            client: parse_client(original).unwrap(),
            ip: Ipv4Addr::new(192, 0, 2, 10),
            hostname: None,
            boot: None,
        });
        let state = AppState::new(Config {
            listeners: vec![listener],
            scopes: vec![scope],
            discovery: Default::default(),
            ..Default::default()
        })
        .with_config_path(Some(path.clone()));
        use dhcproto::v4::{DhcpOption, Message, MessageType, Opcode};
        let mut request = Message::default();
        request
            .set_opcode(Opcode::BootRequest)
            .set_chaddr(&[2, 0, 0, 0, 0, 1]);
        request
            .opts_mut()
            .insert(DhcpOption::MessageType(MessageType::Request));
        request
            .opts_mut()
            .insert(DhcpOption::RequestedIpAddress(Ipv4Addr::new(192, 0, 2, 10)));
        request.opts_mut().insert(DhcpOption::ServerIdentifier(ip));
        state.handle_packet(&request, ip).await;
        let leases = state.leases().await;
        assert_eq!(leases.len(), 1);
        let mut events = state.subscribe();
        let patch = || {
            Json(ScopePatchReq {
                name: Some("renamed".into()),
                enabled: None,
                server_ip: None,
                prefix: None,
                pool_start: None,
                pool_end: None,
                router: None,
                dns: None,
                domain: None,
                ntp_servers: None,
                domain_search: None,
                static_routes: None,
                custom_options: None,
                lease_secs: None,
                reservation_identifiers: None,
                boot: None,
                boot_policy: None,
            })
        };
        let responses = [
            post_scope(
                State(state.clone()),
                Json(NewScope {
                    server_ip: ip,
                    name: None,
                    subnet: Some(Ipv4Addr::new(198, 51, 100, 0)),
                    prefix: 24,
                    pool_start: Ipv4Addr::new(198, 51, 100, 10),
                    pool_end: Ipv4Addr::new(198, 51, 100, 20),
                    router: None,
                    dns: vec![],
                    domain: None,
                    ntp_servers: vec![],
                    domain_search: vec![],
                    static_routes: vec![],
                    custom_options: vec![],
                    lease_secs: None,
                    via_relay: true,
                    boot: None,
                    boot_policy: None,
                    reservation_identifiers: None,
                }),
            )
            .await,
            patch_scope(State(state.clone()), Path(1), patch()).await,
            delete_scope(State(state.clone()), Path(1)).await,
            post_reservation(
                State(state.clone()),
                Path(1),
                Json(NewReservation {
                    client: second.into(),
                    ip: Ipv4Addr::new(192, 0, 2, 11),
                    hostname: None,
                    boot: None,
                }),
            )
            .await,
            delete_reservation(State(state.clone()), Path((1, original.into()))).await,
            patch_settings(
                State(state.clone()),
                Json(SettingsPatchRequest {
                    discovery_mode: Some(DiscoveryMode::Disabled),
                    discovery_interval_secs: None,
                    ddns: None,
                    webhooks: None,
                }),
            )
            .await,
        ];
        for response in responses {
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            assert!(std::str::from_utf8(&body).unwrap().contains("配置保存失败"));
        }
        let (scopes, listeners) = state.scopes_and_listeners().await;
        assert_eq!(listeners.len(), 1);
        assert_eq!(scopes.len(), 1);
        assert_eq!(scopes[0].name, "original");
        assert_eq!(scopes[0].reservations.len(), 1);
        assert_eq!(
            scopes[0].reservations[0].client,
            parse_client(original).unwrap()
        );
        assert_eq!(state.discovery_settings().await.mode, DiscoveryMode::Manual);
        assert_eq!(state.leases().await, leases);
        assert!(events.try_recv().is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        std::fs::remove_dir(&path).unwrap();
        let (scope_response, discovery_response) = tokio::join!(
            patch_scope(State(state.clone()), Path(1), patch()),
            patch_settings(
                State(state.clone()),
                Json(SettingsPatchRequest {
                    discovery_mode: Some(DiscoveryMode::Disabled),
                    discovery_interval_secs: None,
                    ddns: None,
                    webhooks: None,
                })
            ),
        );
        assert_eq!(scope_response.status(), StatusCode::NO_CONTENT);
        assert_eq!(discovery_response.status(), StatusCode::OK);
        let saved = Config::load(&path).unwrap();
        assert_eq!(saved.scopes[0].name, "renamed");
        assert_eq!(saved.discovery.mode, DiscoveryMode::Disabled);
        assert_eq!(state.scopes_and_listeners().await.0[0].name, "renamed");
    }

    #[tokio::test]
    async fn bmc_filter_returns_only_rmcp_confirmed_devices() {
        let state = state_with_scope();
        let scope = ScopeId(1);
        state
            .record_discovery(
                scope,
                vec![
                    discovery::Device {
                        ip: Ipv4Addr::new(192, 168, 1, 101),
                        mac: None,
                        via: vec![discovery::Method::Rmcp],
                        is_bmc: true,
                        note: Some("回应 IPMI/RMCP".into()),
                    },
                    discovery::Device {
                        ip: Ipv4Addr::new(192, 168, 1, 102),
                        mac: None,
                        via: vec![discovery::Method::Probed],
                        is_bmc: false,
                        note: None,
                    },
                ],
            )
            .await;

        let current = now();
        let result = state
            .discovery_snapshot(Some(scope))
            .await
            .into_iter()
            .next()
            .and_then(|(s, server_ip, discovery, leases)| {
                Some(build_scope_devices(
                    s,
                    server_ip,
                    discovery?,
                    leases,
                    Some(DeviceKind::Bmc),
                    current,
                ))
            })
            .expect("已缓存的发现结果应可读取");
        assert_eq!(result.devices.len(), 1);
        assert_eq!(result.devices[0].ip, Ipv4Addr::new(192, 168, 1, 101));
        assert_eq!(result.devices[0].kind, DeviceKind::Bmc);
        assert!(matches!(
            result.devices[0].confidence,
            DeviceConfidence::Confirmed
        ));
    }

    async fn http_call(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> (u16, HashMap<String, String>, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let payload = body.unwrap_or("");
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        if body.is_some() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            ));
        }
        req.push_str("\r\n");
        req.push_str(payload);
        stream.write_all(req.as_bytes()).await.unwrap();

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8(raw).unwrap();
        let (head, resp_body) = text.split_once("\r\n\r\n").unwrap();
        let mut lines = head.lines();
        let status_line = lines.next().unwrap();
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        (status, headers, resp_body.to_owned())
    }

    #[tokio::test]
    async fn rest_read_write_consistency_cas_and_api_404() {
        let mut scope = lessor_core::Scope::new(1, "b200-pxe", Ipv4Addr::new(192, 168, 1, 0), 24);
        scope.pools.push(
            lessor_core::Range::new(
                Ipv4Addr::new(192, 168, 1, 10),
                Ipv4Addr::new(192, 168, 1, 20),
            )
            .unwrap(),
        );
        scope.reservations.push(lessor_core::Reservation {
            client: parse_client("ac:1f:6b:8e:00:01").unwrap(),
            ip: Ipv4Addr::new(192, 168, 1, 50),
            hostname: Some("node-01".into()),
            boot: None,
        });
        let state = AppState::new(crate::config::Config {
            listeners: Vec::new(),
            scopes: vec![scope],
            discovery: Default::default(),
            ..Default::default()
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router(state)).await;
        });

        // 1. GET /api/scopes 与 GET /api/scopes/{id}
        let (code, _, body) = http_call(addr, "GET", "/api/scopes", None).await;
        assert_eq!(code, 200);
        let scopes: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(scopes.as_array().unwrap().len(), 1);
        assert_eq!(scopes[0]["id"], 1);
        assert_eq!(scopes[0]["name"], "b200-pxe");

        let (code, _, body) = http_call(addr, "GET", "/api/scopes/1", None).await;
        assert_eq!(code, 200);
        let one: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(one["subnet"], "192.168.1.0");

        let (code, _, body) = http_call(addr, "GET", "/api/scopes/999", None).await;
        assert_eq!(code, 404);
        assert!(serde_json::from_str::<serde_json::Value>(&body).unwrap()["error"].is_string());

        // 2. GET /api/scopes/{id}/reservations 返回扁平字符串 client 兼容 ZeroRack 契约
        let (code, _, body) = http_call(addr, "GET", "/api/scopes/1/reservations", None).await;
        assert_eq!(code, 200);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            list,
            serde_json::json!([{
                "client": "ac:1f:6b:8e:00:01",
                "ip": "192.168.1.50",
                "hostname": "node-01"
            }])
        );

        let (code, _, _) = http_call(addr, "GET", "/api/scopes/999/reservations", None).await;
        assert_eq!(code, 404);

        // 3. GET / PATCH /api/scopes/{id}/boot/http-url 与 CAS 校验
        let (code, _, body) = http_call(addr, "GET", "/api/scopes/1/boot/http-url", None).await;
        assert_eq!(code, 200);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({
                "subnet": "192.168.1.0",
                "prefix": 24,
                "httpUrl": null
            })
        );

        let (code, _, _) = http_call(
            addr,
            "PATCH",
            "/api/scopes/1/boot/http-url",
            Some(r#"{"httpUrl":"http://192.168.1.1:8081/bootx64.efi","expected":null}"#),
        )
        .await;
        assert_eq!(code, 204);

        let (code, _, body) = http_call(addr, "GET", "/api/scopes/1/boot/http-url", None).await;
        assert_eq!(code, 200);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap()["httpUrl"],
            "http://192.168.1.1:8081/bootx64.efi"
        );

        // CAS 不匹配必须返回 409 Conflict 且不能覆盖原值
        let (code, _, body) = http_call(
            addr,
            "PATCH",
            "/api/scopes/1/boot/http-url",
            Some(r#"{"httpUrl":"http://192.168.1.1:8081/other.efi","expected":"http://stale"}"#),
        )
        .await;
        assert_eq!(code, 409);
        assert!(serde_json::from_str::<serde_json::Value>(&body).unwrap()["error"].is_string());

        let (code, _, body) = http_call(addr, "GET", "/api/scopes/1/boot/http-url", None).await;
        assert_eq!(code, 200);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap()["httpUrl"],
            "http://192.168.1.1:8081/bootx64.efi"
        );

        // CAS 匹配后可更新或清空
        let (code, _, _) = http_call(
            addr,
            "PATCH",
            "/api/scopes/1/boot/http-url",
            Some(r#"{"httpUrl":null,"expected":"http://192.168.1.1:8081/bootx64.efi"}"#),
        )
        .await;
        assert_eq!(code, 204);
        let (code, _, body) = http_call(addr, "GET", "/api/scopes/1/boot/http-url", None).await;
        assert_eq!(code, 200);
        assert!(serde_json::from_str::<serde_json::Value>(&body).unwrap()["httpUrl"].is_null());

        // 4. 所有未匹配的 /api/* 统一返回 JSON 404，绝不落入 SPA fallback 返回 200 text/html
        for (method, path) in [
            ("GET", "/api"),
            ("GET", "/api/nonexistent"),
            ("GET", "/api/scopes/1/unknown"),
            ("GET", "/api/v1/unknown"),
            ("POST", "/api/unknown"),
        ] {
            let (code, headers, body) = http_call(addr, method, path, None).await;
            assert_eq!(code, 404, "{method} {path} 应返回 404");
            let ct = headers
                .get("content-type")
                .map(String::as_str)
                .unwrap_or("");
            assert!(
                ct.starts_with("application/json"),
                "{method} {path} Content-Type 应为 JSON，实际 {ct}"
            );
            assert!(
                serde_json::from_str::<serde_json::Value>(&body).unwrap()["error"].is_string(),
                "{method} {path} 应返回 JSON 错误体"
            );
        }

        server.abort();
    }

    #[tokio::test]
    async fn scope_boot_policy_and_reservation_boot_override_roundtrip_via_api() {
        let mut scope = lessor_core::Scope::new(1, "hgx", Ipv4Addr::new(10, 8, 0, 0), 24);
        scope.pools.push(
            lessor_core::Range::new(Ipv4Addr::new(10, 8, 0, 10), Ipv4Addr::new(10, 8, 0, 50))
                .unwrap(),
        );
        let state = AppState::new(crate::config::Config {
            listeners: Vec::new(),
            scopes: vec![scope],
            discovery: Default::default(),
            ..Default::default()
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router(state)).await;
        });

        // 1. 切换作用域引导策略为 httpOnly
        let (code, _, _) = http_call(
            addr,
            "PATCH",
            "/api/scopes/1",
            Some(r#"{"bootPolicy":"httpOnly"}"#),
        )
        .await;
        assert_eq!(code, 204);
        let (code, _, body) = http_call(addr, "GET", "/api/scopes/1", None).await;
        assert_eq!(code, 200);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap()["bootPolicy"],
            "httpOnly"
        );

        // 2. 新增带单机 boot 覆盖的静态保留
        let (code, _, _) = http_call(
            addr,
            "POST",
            "/api/scopes/1/reservations",
            Some(r#"{"client":"ac:1f:6b:00:00:08","ip":"10.8.0.88","hostname":"b200-08","boot":{"httpUrl":"http://10.8.0.1:8081/node8.efi"}}"#),
        )
        .await;
        assert_eq!(code, 201);

        // 3. PATCH 修改为显式禁用网启
        let (code, _, _) = http_call(
            addr,
            "PATCH",
            "/api/scopes/1/reservations/ac:1f:6b:00:00:08",
            Some(r#"{"boot":{"disabled":true}}"#),
        )
        .await;
        assert_eq!(code, 204);

        let (code, _, body) = http_call(addr, "GET", "/api/scopes/1/reservations", None).await;
        assert_eq!(code, 200);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(list[0]["boot"]["disabled"], true);

        // 4. 非法 URL 被拒绝
        let (code, _, _) = http_call(
            addr,
            "PATCH",
            "/api/scopes/1/reservations/ac:1f:6b:00:00:08",
            Some(r#"{"boot":{"httpUrl":"ftp://invalid"}}"#),
        )
        .await;
        assert_eq!(code, 400);

        server.abort();
    }

    #[tokio::test]
    async fn logs_endpoint_filters_by_mac_scope_and_limit() {
        use dhcproto::v4::{DhcpOption, Message, MessageType, Opcode};

        let server_1 = Ipv4Addr::new(10, 8, 0, 1);
        let mut s1 = lessor_core::Scope::new(1, "s1", Ipv4Addr::new(10, 8, 0, 0), 24);
        s1.pools.push(
            lessor_core::Range::new(Ipv4Addr::new(10, 8, 0, 10), Ipv4Addr::new(10, 8, 0, 20))
                .unwrap(),
        );
        let server_2 = Ipv4Addr::new(10, 9, 0, 1);
        let mut s2 = lessor_core::Scope::new(2, "s2", Ipv4Addr::new(10, 9, 0, 0), 24);
        s2.pools.push(
            lessor_core::Range::new(Ipv4Addr::new(10, 9, 0, 10), Ipv4Addr::new(10, 9, 0, 20))
                .unwrap(),
        );

        let state = AppState::new(crate::config::Config {
            listeners: vec![
                Listener {
                    server_ip: server_1,
                    iface: None,
                },
                Listener {
                    server_ip: server_2,
                    iface: None,
                },
            ],
            scopes: vec![s1, s2],
            discovery: Default::default(),
            ..Default::default()
        });

        let mut d1 = Message::default();
        d1.set_opcode(Opcode::BootRequest)
            .set_chaddr(&[0xac, 0x1f, 0x6b, 0, 0, 1]);
        d1.opts_mut()
            .insert(DhcpOption::MessageType(MessageType::Discover));
        d1.opts_mut().insert(DhcpOption::ClassIdentifier(
            b"HTTPClient:Arch:00016:UNDI:003001".to_vec(),
        ));
        state.handle_packet(&d1, server_1).await;

        let mut d2 = Message::default();
        d2.set_opcode(Opcode::BootRequest)
            .set_chaddr(&[0xac, 0x1f, 0x6b, 0, 0, 2]);
        d2.opts_mut()
            .insert(DhcpOption::MessageType(MessageType::Discover));
        state.handle_packet(&d2, server_2).await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router(state)).await;
        });

        let (code, _, body) = http_call(addr, "GET", "/api/logs", None).await;
        assert_eq!(code, 200);
        let logs: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(logs.as_array().unwrap().len(), 2);
        assert_eq!(logs[0]["scopeId"], 2);
        assert_eq!(logs[1]["messageType"], "OFFER");
        assert_eq!(logs[1]["mac"], "ac:1f:6b:00:00:01");
        assert_eq!(logs[1]["vendorClass"], "HTTPClient:Arch:00016:UNDI:003001");
        assert_eq!(logs[1]["assignedIp"], "10.8.0.10");

        let (code, _, body) =
            http_call(addr, "GET", "/api/logs?mac=ac:1f:6b:00:00:01&limit=5", None).await;
        assert_eq!(code, 200);
        let filtered: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(filtered.as_array().unwrap().len(), 1);
        assert_eq!(filtered[0]["scopeId"], 1);

        let (code, _, body) = http_call(addr, "GET", "/api/logs?scopeId=2&limit=1", None).await;
        assert_eq!(code, 200);
        let by_scope: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(by_scope.as_array().unwrap().len(), 1);
        assert_eq!(by_scope[0]["mac"], "ac:1f:6b:00:00:02");

        server.abort();
    }

    #[tokio::test]
    async fn api_json_responses_include_utf8_charset() {
        let mut scope = lessor_core::Scope::new(1, "以太网", Ipv4Addr::new(10, 12, 0, 0), 24);
        scope.pools.push(
            lessor_core::Range::new(Ipv4Addr::new(10, 12, 0, 10), Ipv4Addr::new(10, 12, 0, 20))
                .unwrap(),
        );
        scope.reservations.push(lessor_core::Reservation {
            client: lessor_core::ClientId::Mac(lessor_core::MacAddr([0xac, 0x1f, 0x6b, 0, 0, 1])),
            ip: Ipv4Addr::new(10, 12, 0, 50),
            hostname: Some("中文主机".into()),
            boot: None,
        });
        let state = AppState::new(crate::config::Config {
            listeners: Vec::new(),
            scopes: vec![scope],
            discovery: Default::default(),
            ..Default::default()
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router(state)).await;
        });

        for path in [
            "/api/state",
            "/api/scopes",
            "/api/scopes/1",
            "/api/scopes/1/reservations",
            "/api/scopes/1/boot/http-url",
            "/api/logs",
            "/api/interfaces",
            "/api/nonexistent",
            "/api",
        ] {
            let (code, headers, body) = http_call(addr, "GET", path, None).await;
            assert!(
                code == 200
                    || (path.starts_with("/api/nonexistent") || path == "/api") && code == 404,
                "{path} 返回了意外状态码 {code}"
            );
            assert_eq!(
                headers.get("content-type").map(String::as_str),
                Some("application/json; charset=utf-8"),
                "{path} 必须附带 application/json; charset=utf-8"
            );
            if path == "/api/scopes" || path == "/api/scopes/1" || path == "/api/state" {
                assert!(body.contains("以太网"), "{path} 响应应完整保留中文名称");
            }
            if path == "/api/scopes/1/reservations" {
                assert!(body.contains("中文主机"));
            }
        }

        // CAS 冲突错误也应包含 charset=utf-8
        let (code, headers, _) = http_call(
            addr,
            "PATCH",
            "/api/scopes/1/boot/http-url",
            Some(r#"{"httpUrl":"http://10.12.0.1/boot.iso","expected":"http://stale"}"#),
        )
        .await;
        assert_eq!(code, 409);
        assert_eq!(
            headers.get("content-type").map(String::as_str),
            Some("application/json; charset=utf-8")
        );

        // /healthz 不应被改写为 application/json
        let (code, headers, body) = http_call(addr, "GET", "/healthz", None).await;
        assert_eq!(code, 200);
        assert_eq!(body, "ok");
        assert!(
            !headers
                .get("content-type")
                .is_some_and(|v| v.contains("application/json"))
        );

        // 带 token 的写操作未鉴权返回 401 JSON，也应包含 charset=utf-8
        let mut authed_scope =
            lessor_core::Scope::new(1, "以太网", Ipv4Addr::new(10, 12, 0, 0), 24);
        authed_scope.pools.push(
            lessor_core::Range::new(Ipv4Addr::new(10, 12, 0, 10), Ipv4Addr::new(10, 12, 0, 20))
                .unwrap(),
        );
        let authed_state = AppState::new(crate::config::Config {
            listeners: Vec::new(),
            scopes: vec![authed_scope],
            discovery: Default::default(),
            ..Default::default()
        })
        .with_token(Some("secret".into()));
        let auth_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let auth_addr = auth_listener.local_addr().unwrap();
        let auth_server = tokio::spawn(async move {
            let _ = axum::serve(auth_listener, router(authed_state)).await;
        });

        let (code, headers, _) = http_call(
            auth_addr,
            "POST",
            "/api/scopes/1/reservations",
            Some(r#"{"client":"ac:1f:6b:00:00:09","ip":"10.12.0.51"}"#),
        )
        .await;
        assert_eq!(code, 401);
        assert_eq!(
            headers.get("content-type").map(String::as_str),
            Some("application/json; charset=utf-8")
        );

        auth_server.abort();
        server.abort();
    }

    #[test]
    fn guard_accepts_ipv6_without_port_and_rejects_empty_or_domain_host() {
        assert!(is_ip_literal_host("127.0.0.1:8080"));
        assert!(is_ip_literal_host("127.0.0.1"));
        assert!(is_ip_literal_host("[::1]:8080"));
        assert!(is_ip_literal_host("[::1]"));
        assert!(!is_ip_literal_host(""));
        assert!(!is_ip_literal_host("localhost:8080"));
        assert!(!is_ip_literal_host("evil.example"));
        assert!(!is_ip_literal_host("[::1]:abc"));
    }

    #[tokio::test]
    async fn discover_respects_disabled_mode_and_revoke_returns_json_404() {
        let mut cfg = crate::config::Config {
            listeners: Vec::new(),
            scopes: Vec::new(),
            discovery: DiscoverySettings {
                mode: DiscoveryMode::Disabled,
                interval_secs: 600,
            },
            ..Default::default()
        };
        let mut scope = lessor_core::Scope::new(1, "s1", Ipv4Addr::new(10, 20, 0, 0), 24);
        scope.pools.push(
            lessor_core::Range::new(Ipv4Addr::new(10, 20, 0, 10), Ipv4Addr::new(10, 20, 0, 20))
                .unwrap(),
        );
        cfg.scopes.push(scope);
        let state = AppState::new(cfg);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router(state)).await;
        });

        let (code, headers, _) = http_call(
            addr,
            "POST",
            "/api/discover",
            Some(r#"{"addr":"10.20.0.1","prefix":24}"#),
        )
        .await;
        assert_eq!(code, 409);
        assert_eq!(
            headers.get("content-type").map(String::as_str),
            Some("application/json; charset=utf-8")
        );

        let (code, headers, body) =
            http_call(addr, "DELETE", "/api/leases/1/10.20.0.99", None).await;
        assert_eq!(code, 404);
        assert_eq!(
            headers.get("content-type").map(String::as_str),
            Some("application/json; charset=utf-8")
        );
        assert!(serde_json::from_str::<serde_json::Value>(&body).unwrap()["error"].is_string());

        let (code, headers, _) = http_call(addr, "GET", "/metrics", None).await;
        assert_eq!(code, 200);
        assert_eq!(
            headers.get("content-type").map(String::as_str),
            Some("text/plain; version=0.0.4; charset=utf-8")
        );

        server.abort();
    }

    #[tokio::test]
    async fn head_is_read_only_observe_blocks_active_probes_and_prefix_zero_rejected() {
        let mut scope = lessor_core::Scope::new(1, "s1", Ipv4Addr::new(10, 30, 0, 0), 24);
        scope.pools.push(
            lessor_core::Range::new(Ipv4Addr::new(10, 30, 0, 10), Ipv4Addr::new(10, 30, 0, 20))
                .unwrap(),
        );
        let state = AppState::new(crate::config::Config {
            listeners: Vec::new(),
            scopes: vec![scope.clone()],
            discovery: Default::default(),
            ..Default::default()
        })
        .with_token(Some("secret".into()))
        .with_observe(true);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router(state)).await;
        });

        // HEAD 免鉴权放行（监控探针常用 HEAD /healthz）
        let (code, _, _) = http_call(addr, "HEAD", "/healthz", None).await;
        assert_eq!(code, 200);
        let (code, _, _) = http_call(addr, "HEAD", "/api/state", None).await;
        assert_eq!(code, 200);

        // /api/state 暴露 observing = true
        let (code, _, body) = http_call(addr, "GET", "/api/state", None).await;
        assert_eq!(code, 200);
        let st_json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(st_json["observing"], true);

        // --observe 模式下主动探测接口全部返回 409 Conflict（带正确 token 跳过 401）
        let state2 = AppState::new(crate::config::Config {
            listeners: Vec::new(),
            scopes: vec![scope],
            discovery: Default::default(),
            ..Default::default()
        })
        .with_observe(true);
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let server2 = tokio::spawn(async move {
            let _ = axum::serve(listener2, router(state2)).await;
        });

        for (path, payload) in [
            ("/api/discover", r#"{"addr":"10.30.0.1","prefix":24}"#),
            ("/api/v1/scopes/1/discover", r#"{"sweep":false}"#),
            ("/api/leases/probe", r#"{}"#),
        ] {
            let (code, _, _) = http_call(addr2, "POST", path, Some(payload)).await;
            assert_eq!(code, 409, "{path} 在 observe 模式下必须返回 409");
        }

        // 非 observe 模式下 prefix=0 返回 400
        let state3 = AppState::new(crate::config::Config {
            listeners: Vec::new(),
            scopes: Vec::new(),
            discovery: Default::default(),
            ..Default::default()
        });
        let listener3 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr3 = listener3.local_addr().unwrap();
        let server3 = tokio::spawn(async move {
            let _ = axum::serve(listener3, router(state3)).await;
        });
        let (code, _, _) = http_call(
            addr3,
            "POST",
            "/api/discover",
            Some(r#"{"addr":"10.30.0.1","prefix":0}"#),
        )
        .await;
        assert_eq!(code, 400);

        server.abort();
        server2.abort();
        server3.abort();
    }

    async fn http_call_with_token(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let payload = body.unwrap_or("");
        let auth = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        let ct = if body.is_some() {
            "Content-Type: application/json\r\n"
        } else {
            ""
        };
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{auth}{ct}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            addr.port(),
            payload.len()
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let raw = String::from_utf8_lossy(&buf);
        let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let code: u16 = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (code, resp_body.to_owned())
    }

    #[tokio::test]
    async fn rbac_tokens_and_audit_log_enforce_roles_and_record_mutations() {
        let mut scope = lessor_core::Scope::new(1, "prod", Ipv4Addr::new(10, 40, 0, 0), 24);
        scope.pools = vec![
            lessor_core::Range::new(Ipv4Addr::new(10, 40, 0, 100), Ipv4Addr::new(10, 40, 0, 200))
                .unwrap(),
        ];
        let state = AppState::new(crate::config::Config {
            listeners: vec![Listener {
                server_ip: Ipv4Addr::new(10, 40, 0, 1),
                iface: None,
            }],
            scopes: vec![scope],
            discovery: Default::default(),
            ..Default::default()
        })
        .with_auth(crate::audit::AuthConfig::new(
            Some("adm-tok".into()),
            Some("op-tok".into()),
            Some("ro-tok".into()),
        ));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router(state)).await;
        });

        // /healthz 免鉴权，但配了 --readonly-token 后 /api/* 只读也要求令牌
        let (code, _) = http_call_with_token(addr, "GET", "/healthz", None, None).await;
        assert_eq!(code, 200);
        let (code, _) = http_call_with_token(addr, "GET", "/api/state", None, None).await;
        assert_eq!(code, 401);

        // Viewer 可读 /api/state 且返回 role=viewer，但不能加保留（403）
        let (code, body) =
            http_call_with_token(addr, "GET", "/api/state", Some("ro-tok"), None).await;
        assert_eq!(code, 200);
        let st: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(st["role"], "viewer");
        assert_eq!(st["readAuthRequired"], true);

        let res_body = r#"{"client":"aa:bb:cc:dd:ee:01","ip":"10.40.0.50","hostname":"node-1"}"#;
        let (code, _) = http_call_with_token(
            addr,
            "POST",
            "/api/scopes/1/reservations",
            Some("ro-tok"),
            Some(res_body),
        )
        .await;
        assert_eq!(code, 403);

        // Operator 可以加静态保留（201），但不能改全局设置或删作用域（403）
        let (code, _) = http_call_with_token(
            addr,
            "POST",
            "/api/scopes/1/reservations",
            Some("op-tok"),
            Some(res_body),
        )
        .await;
        assert_eq!(code, 201);

        let (code, _) = http_call_with_token(
            addr,
            "PATCH",
            "/api/settings",
            Some("op-tok"),
            Some(r#"{"mode":"disabled"}"#),
        )
        .await;
        assert_eq!(code, 403);

        // Admin 可以改全局设置（200）
        let (code, _) = http_call_with_token(
            addr,
            "PATCH",
            "/api/settings",
            Some("adm-tok"),
            Some(r#"{"mode":"disabled"}"#),
        )
        .await;
        assert_eq!(code, 200);

        // /api/audit 完整记录了上述 4 次写操作（含 2 次 403 与 2 次成功）
        let (code, audit_body) =
            http_call_with_token(addr, "GET", "/api/audit?limit=10", Some("ro-tok"), None).await;
        assert_eq!(code, 200);
        let entries: Vec<serde_json::Value> = serde_json::from_str(&audit_body).unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0]["role"], "admin");
        assert_eq!(entries[0]["status"], 200);
        assert_eq!(entries[1]["role"], "operator");
        assert_eq!(entries[1]["status"], 403);
        assert_eq!(entries[2]["role"], "operator");
        assert_eq!(entries[2]["status"], 201);
        assert_eq!(entries[3]["role"], "viewer");
        assert_eq!(entries[3]["status"], 403);

        server.abort();
    }

    #[tokio::test]
    async fn dhcp6_rest_endpoints_create_list_and_delete_scopes() {
        let state = AppState::new(crate::config::Config::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router(state)).await;
        });

        let payload = r#"{
            "name": "rack-v6",
            "prefix": "fd00:100::",
            "prefixLen": 64,
            "pools": [{"start": "fd00:100::10", "end": "fd00:100::ff"}],
            "dns": ["fd00:100::53"],
            "bootfileUrl": "http://[fd00:100::1]:8081/bootx64.efi"
        }"#;
        let (code, _, body) = http_call(addr, "POST", "/api/v6/scopes", Some(payload)).await;
        assert_eq!(code, 201, "body={body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(created["id"], 1);

        let (code, _, body) = http_call(addr, "GET", "/api/v6/scopes", None).await;
        assert_eq!(code, 200);
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["name"], "rack-v6");
        assert_eq!(list[0]["used"], 0);

        let (code, _, body) = http_call(addr, "GET", "/api/v6/leases", None).await;
        assert_eq!(code, 200);
        assert_eq!(body.trim(), "[]");

        let (code, _, _) = http_call(addr, "DELETE", "/api/v6/scopes/1", None).await;
        assert_eq!(code, 200);

        server.abort();
    }

    #[tokio::test]
    async fn csv_bulk_reservations_config_export_import_and_settings_redaction() {
        let mut scope = lessor_core::Scope::new(1, "rack", Ipv4Addr::new(10, 50, 0, 0), 24);
        scope.pools = vec![
            lessor_core::Range::new(Ipv4Addr::new(10, 50, 0, 100), Ipv4Addr::new(10, 50, 0, 200))
                .unwrap(),
        ];
        let state = AppState::new(crate::config::Config {
            listeners: vec![Listener {
                server_ip: Ipv4Addr::new(10, 50, 0, 1),
                iface: None,
            }],
            scopes: vec![scope],
            ..Default::default()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router(state)).await;
        });

        // 1. CSV 批量导入静态保留（dryRun + 真实写入 + CSV 导出）
        let csv_payload = serde_json::json!({
            "csv": "client,ip,hostname,httpUrl,bootDisabled\n00:11:22:33:44:01,10.50.0.11,b200-01,http://10.50.0.1:8081/boot.efi,false\n00:11:22:33:44:02,10.50.0.12,b200-02,,true\n",
            "replace": false,
            "dryRun": false
        })
        .to_string();
        let (code, _, body) = http_call(
            addr,
            "POST",
            "/api/scopes/1/reservations/import",
            Some(&csv_payload),
        )
        .await;
        assert_eq!(code, 200, "body={body}");
        assert!(body.contains(r#""imported":2"#));

        let (code, _, csv_out) =
            http_call(addr, "GET", "/api/scopes/1/reservations.csv", None).await;
        assert_eq!(code, 200);
        assert!(csv_out.contains("00:11:22:33:44:01,10.50.0.11,b200-01"));
        assert!(csv_out.contains("00:11:22:33:44:02,10.50.0.12,b200-02,,true"));

        // 2. PATCH /api/settings 保存 DDNS 与 Webhook，且 /api/state 对密钥脱敏
        let settings_payload = serde_json::json!({
            "ddns": {
                "enabled": true,
                "webhookUrl": "http://127.0.0.1:9999/ddns",
                "webhookToken": "super-secret-token",
                "ttl": 300
            },
            "webhooks": [{
                "enabled": true,
                "url": "http://127.0.0.1:9999/hook",
                "secret": "wh-secret",
                "events": ["lease.bound"]
            }]
        })
        .to_string();
        let (code, _, body) =
            http_call(addr, "PATCH", "/api/settings", Some(&settings_payload)).await;
        assert_eq!(code, 200, "body={body}");
        assert!(!body.contains("super-secret-token"));
        assert!(!body.contains("wh-secret"));
        assert!(body.contains("***"));

        // 3. 配置导出 + 回导校验
        let (code, _, exported) = http_call(addr, "GET", "/api/config/export", None).await;
        assert_eq!(code, 200);
        assert!(exported.contains("10.50.0.11"));
        let (code, _, imp_body) =
            http_call(addr, "POST", "/api/config/import", Some(&exported)).await;
        assert_eq!(code, 200, "imp_body={imp_body}");
        assert!(imp_body.contains(r#""scopes":1"#));

        server.abort();
    }

    #[tokio::test]
    async fn option82_reservations_advanced_options_and_sqlite_takeover_api_flow() {
        use dhcproto::v4::relay::{RelayAgentInformation, RelayInfo};
        use dhcproto::v4::{DhcpOption, Message, MessageType, Opcode};

        let sqlite = crate::sqlite::SqliteStore::open(std::path::Path::new(":memory:")).unwrap();
        let state = AppState::new(crate::config::Config {
            listeners: vec![Listener {
                server_ip: Ipv4Addr::new(10, 60, 0, 1),
                iface: None,
            }],
            scopes: Vec::new(),
            ..Default::default()
        })
        .with_store(crate::state::Store::Sqlite(sqlite));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_state = state.clone();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router(server_state)).await;
        });

        // 1. POST /api/scopes 含所有进阶 DHCPv4 选项 + reservationIdentifiers
        let create_payload = serde_json::json!({
            "name": "rack-opt82",
            "serverIp": "10.60.0.1",
            "subnet": "10.60.0.0",
            "prefix": 24,
            "poolStart": "10.60.0.100",
            "poolEnd": "10.60.0.120",
            "router": "10.60.0.1",
            "dns": ["10.60.0.53"],
            "domain": "rack.internal",
            "ntpServers": ["10.60.0.123"],
            "domainSearch": ["rack.internal", "corp.example"],
            "staticRoutes": [
                { "destination": "10.99.0.0", "prefix": 16, "gateway": "10.60.0.254" }
            ],
            "customOptions": [
                { "code": 26, "kind": "u16", "value": "9000" },
                { "code": 224, "kind": "string", "value": "tor-a" }
            ],
            "viaRelay": true
        })
        .to_string();
        let (code, _, body) = http_call(addr, "POST", "/api/scopes", Some(&create_payload)).await;
        assert_eq!(code, 201, "body={body}");

        // 2. GET /api/state 返回全部字段及默认 4 个 reservationIdentifiers
        let (code, _, state_body) = http_call(addr, "GET", "/api/state", None).await;
        assert_eq!(code, 200);
        let st: serde_json::Value = serde_json::from_str(&state_body).unwrap();
        let sc = &st["scopes"][0];
        assert_eq!(
            sc["reservationIdentifiers"],
            serde_json::json!(["client-id", "hw-address", "circuit-id", "remote-id"])
        );
        assert_eq!(sc["domain"], "rack.internal");
        assert_eq!(sc["ntpServers"], serde_json::json!(["10.60.0.123"]));
        assert_eq!(
            sc["domainSearch"],
            serde_json::json!(["rack.internal", "corp.example"])
        );
        assert_eq!(sc["staticRoutes"][0]["destination"], "10.99.0.0");
        assert_eq!(sc["staticRoutes"][0]["prefix"], 16);
        assert_eq!(sc["staticRoutes"][0]["gateway"], "10.60.0.254");
        assert_eq!(sc["customOptions"][0]["code"], 26);
        assert_eq!(sc["customOptions"][0]["kind"], "u16");
        assert_eq!(sc["customOptions"][0]["value"], "9000");

        // 3. PATCH /api/scopes/1 拒绝保留选项编号（如 53 / 82），接受合法更新
        let bad_patch = serde_json::json!({
            "customOptions": [{ "code": 82, "kind": "hex", "value": "0102" }]
        })
        .to_string();
        let (code, _, _) = http_call(addr, "PATCH", "/api/scopes/1", Some(&bad_patch)).await;
        assert_eq!(code, 400);

        let good_patch = serde_json::json!({
            "ntpServers": ["10.60.0.123", "10.60.0.124"],
            "customOptions": [{ "code": 150, "kind": "ip", "value": "10.60.0.2" }]
        })
        .to_string();
        let (code, _, body) = http_call(addr, "PATCH", "/api/scopes/1", Some(&good_patch)).await;
        assert_eq!(code, 204, "body={body}");

        // 4. 先让旧主板 MAC 01 在 SQLite 下拿到 .100，再为端口 Ethernet1/17 钉死 .100 并执行硬件更换接管
        let make_pkt =
            |kind: MessageType, mac_last: u8, req_ip: Option<Ipv4Addr>, port: Option<&[u8]>| {
                let mut m = Message::default();
                m.set_opcode(Opcode::BootRequest)
                    .set_giaddr(Ipv4Addr::new(10, 60, 0, 1))
                    .set_chaddr(&[0x02, 0, 0, 0, 0, mac_last]);
                m.opts_mut().insert(DhcpOption::MessageType(kind));
                if let Some(ip) = req_ip {
                    m.opts_mut().insert(DhcpOption::RequestedIpAddress(ip));
                    m.opts_mut()
                        .insert(DhcpOption::ServerIdentifier(Ipv4Addr::new(10, 60, 0, 1)));
                }
                if let Some(p) = port {
                    let mut info = RelayAgentInformation::default();
                    info.insert(RelayInfo::AgentCircuitId(p.to_vec()));
                    info.insert(RelayInfo::AgentRemoteId(b"sw-leaf-01".to_vec()));
                    m.opts_mut().insert(DhcpOption::RelayAgentInformation(info));
                }
                m
            };
        let srv_ip = Ipv4Addr::new(10, 60, 0, 1);
        let d_old = make_pkt(MessageType::Discover, 1, None, Some(b"Ethernet1/17"));
        let off_old = state.handle_packet(&d_old, srv_ip).await;
        assert_eq!(
            off_old.reply().unwrap().msg.yiaddr(),
            Ipv4Addr::new(10, 60, 0, 100)
        );
        let r_old = make_pkt(
            MessageType::Request,
            1,
            Some(Ipv4Addr::new(10, 60, 0, 100)),
            Some(b"Ethernet1/17"),
        );
        assert_eq!(
            state
                .handle_packet(&r_old, srv_ip)
                .await
                .reply()
                .unwrap()
                .msg
                .opts()
                .msg_type(),
            Some(MessageType::Ack)
        );

        // 通过 REST API 添加 Option 82 端口保留（绑定到当前端口已租出的 .100）
        let add_res = serde_json::json!({
            "client": "circuit:Ethernet1/17",
            "ip": "10.60.0.100",
            "hostname": "rack1-u17"
        })
        .to_string();
        let (code, _, body) =
            http_call(addr, "POST", "/api/scopes/1/reservations", Some(&add_res)).await;
        assert_eq!(code, 201, "body={body}");

        // PATCH /api/scopes/1/reservations/circuit%3AEthernet1%2F17 验证含斜杠的标识 URL 编码可更新
        let patch_res = serde_json::json!({ "hostname": "rack1-u17-v2" }).to_string();
        let (code, _, body) = http_call(
            addr,
            "PATCH",
            "/api/scopes/1/reservations/circuit%3AEthernet1%2F17",
            Some(&patch_res),
        )
        .await;
        assert_eq!(code, 204, "body={body}");

        // 新主板 MAC 02 接入同一端口 Ethernet1/17，通过 SQLite 原子接管 .100
        let d_new = make_pkt(MessageType::Discover, 2, None, Some(b"Ethernet1/17"));
        let off_new = state.handle_packet(&d_new, srv_ip).await;
        assert_eq!(
            off_new.reply().unwrap().msg.yiaddr(),
            Ipv4Addr::new(10, 60, 0, 100)
        );
        let r_new = make_pkt(
            MessageType::Request,
            2,
            Some(Ipv4Addr::new(10, 60, 0, 100)),
            Some(b"Ethernet1/17"),
        );
        let ack_new = state.handle_packet(&r_new, srv_ip).await;
        assert_eq!(
            ack_new.reply().unwrap().msg.opts().msg_type(),
            Some(MessageType::Ack)
        );
        let leases = state.leases().await;
        assert_eq!(leases.len(), 1);
        assert_eq!(
            leases[0].mac,
            Some(lessor_core::MacAddr([0x02, 0, 0, 0, 0, 2]))
        );

        // 5. GET /api/logs 返回 circuitId / remoteId 且支持按端口关键字过滤
        let (code, _, logs_body) =
            http_call(addr, "GET", "/api/logs?mac=Ethernet1%2F17&limit=10", None).await;
        assert_eq!(code, 200);
        let logs: Vec<serde_json::Value> = serde_json::from_str(&logs_body).unwrap();
        assert!(!logs.is_empty());
        assert_eq!(logs[0]["circuitId"], "Ethernet1/17");
        assert_eq!(logs[0]["remoteId"], "sw-leaf-01");
        assert_eq!(logs[0]["matchedReservation"], true);

        // 6. CSV 批量导入导出 Option 82（含普通端口名、十六进制 remote-id 与含逗号的特殊端口名）
        let csv_imp = serde_json::json!({
            "csv": "client,ip,hostname,httpUrl,bootDisabled\nremote:0x001b21,10.60.0.51,sw-01,,false\ncircuit:0x4769312f302f312c763130,10.60.0.52,comma-port,,false\n",
            "replace": false,
            "dryRun": false
        })
        .to_string();
        let (code, _, body) = http_call(
            addr,
            "POST",
            "/api/scopes/1/reservations/import",
            Some(&csv_imp),
        )
        .await;
        assert_eq!(code, 200, "body={body}");

        let (code, _, csv_out) =
            http_call(addr, "GET", "/api/scopes/1/reservations.csv", None).await;
        assert_eq!(code, 200);
        assert!(csv_out.contains("circuit:Ethernet1/17,10.60.0.100,rack1-u17-v2"));
        assert!(csv_out.contains("remote:0x001b21,10.60.0.51,sw-01"));
        assert!(csv_out.contains("circuit:0x4769312f302f312c763130,10.60.0.52,comma-port"));

        // 7. DELETE /api/scopes/1/reservations/circuit%3AEthernet1%2F17 成功删除
        let (code, _, _) = http_call(
            addr,
            "DELETE",
            "/api/scopes/1/reservations/circuit%3AEthernet1%2F17",
            None,
        )
        .await;
        assert_eq!(code, 204);

        server.abort();
    }
}
