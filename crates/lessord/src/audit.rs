//! RBAC 权限分级与管理接口审计日志。
//!
//! 权限分三级，向后兼容既有的 `--token`：
//! - `admin`（`--token` / `LESSOR_TOKEN`）：全部权限，包括作用域增删改、全局设置；
//! - `operator`（`--operator-token` / `LESSOR_OPERATOR_TOKEN`）：现场运维与装机流水线权限，
//!   可管理静态保留、单作用域 `httpUrl` CAS 切换、租约撤销/清理/探测、设备发现；
//! - `viewer`（`--readonly-token` / `LESSOR_READONLY_TOKEN`）：只读权限。一旦配置了
//!   `--readonly-token`，所有 `/api/*` 只读接口与 WebSocket 也要求至少 `viewer` 令牌；
//!   未配置 `--readonly-token` 时保持既有默认行为（只读开放，写操作校验）。
//!
//! 所有管理写操作（包括 401/403 拒绝与 4xx/5xx 失败）都会记入内存环形缓冲，
//! 配置 `--audit-log <JSONL路径>` 时同时以只追加模式落盘。

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use axum::http::Method;
use lessor_core::UnixTime;
use serde::{Deserialize, Serialize};

const AUDIT_CAPACITY: usize = 2000;

/// 管理接口角色分级，按权限从低到高排序：`Viewer < Operator < Admin`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Viewer,
    Operator,
    Admin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Admin => "admin",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthError {
    /// 缺少令牌或令牌无效（HTTP 401）。
    Unauthorized,
    /// 令牌有效但角色权限不足（HTTP 403）。
    Forbidden { actual: Role, required: Role },
}

/// 三级访问令牌配置。
#[derive(Clone, Debug, Default)]
pub struct AuthConfig {
    admin: Option<Arc<str>>,
    operator: Option<Arc<str>>,
    readonly: Option<Arc<str>>,
}

fn normalize_token(token: Option<String>) -> Option<Arc<str>> {
    token.and_then(|t| {
        let trimmed = t.trim();
        (!trimmed.is_empty()).then(|| Arc::<str>::from(trimmed))
    })
}

/// 常量时间字节比较，避免因提前返回泄露令牌前缀。
fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

impl AuthConfig {
    pub fn new(admin: Option<String>, operator: Option<String>, readonly: Option<String>) -> Self {
        Self {
            admin: normalize_token(admin),
            operator: normalize_token(operator),
            readonly: normalize_token(readonly),
        }
    }

    /// 是否启用了任意令牌鉴权（至少配置了一个令牌）。
    pub fn auth_enabled(&self) -> bool {
        self.admin.is_some() || self.operator.is_some() || self.readonly.is_some()
    }

    /// 是否要求只读 `/api/*` 也携带令牌（配置了 `--readonly-token` 时开启）。
    pub fn read_auth_required(&self) -> bool {
        self.readonly.is_some()
    }

    /// 根据提交的 Bearer 令牌解析对应角色；未匹配任何令牌时返回 `None`。
    pub fn authenticate(&self, presented: Option<&str>) -> Option<Role> {
        let p = presented?;
        let is_admin = self.admin.as_deref().is_some_and(|t| ct_eq(p, t));
        let is_operator = self.operator.as_deref().is_some_and(|t| ct_eq(p, t));
        let is_viewer = self.readonly.as_deref().is_some_and(|t| ct_eq(p, t));
        if is_admin {
            Some(Role::Admin)
        } else if is_operator {
            Some(Role::Operator)
        } else if is_viewer {
            Some(Role::Viewer)
        } else {
            None
        }
    }

    /// 校验调用方是否满足目标角色要求，并返回实际角色。
    pub fn check(&self, presented: Option<&str>, required: Role) -> Result<Role, AuthError> {
        if !self.auth_enabled() {
            return Ok(Role::Admin);
        }
        if required == Role::Viewer && !self.read_auth_required() {
            return Ok(self.authenticate(presented).unwrap_or(Role::Viewer));
        }
        let Some(actual) = self.authenticate(presented) else {
            return Err(AuthError::Unauthorized);
        };
        if actual >= required {
            Ok(actual)
        } else {
            Err(AuthError::Forbidden { actual, required })
        }
    }

    /// 返回当前请求对应的有效角色（用于 `/api/state` 展示给前端）。
    pub fn effective_role(&self, presented: Option<&str>) -> Option<Role> {
        if !self.auth_enabled() {
            Some(Role::Admin)
        } else {
            self.authenticate(presented)
        }
    }
}

/// 根据 HTTP 方法与路径判定所需的最低角色。
pub fn required_role(method: &Method, path: &str) -> Role {
    if matches!(*method, Method::GET | Method::HEAD) {
        return Role::Viewer;
    }

    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        // 租约撤销 / 批量清理 / 在线探测
        ["api", "leases"] if *method == Method::DELETE => Role::Operator,
        ["api", "leases", _, _] if *method == Method::DELETE => Role::Operator,
        ["api", "leases", "probe"] if *method == Method::POST => Role::Operator,
        // 设备发现触发
        ["api", "discover"] if *method == Method::POST => Role::Operator,
        ["api", "v1", "scopes", _, "discover"] if *method == Method::POST => Role::Operator,
        // 静态保留 CRUD / 批量导入 与装机 HTTP Boot URL CAS 切换
        ["api", "scopes", _, "reservations"] if *method == Method::POST => Role::Operator,
        ["api", "scopes", _, "reservations", "import"] if *method == Method::POST => Role::Operator,
        ["api", "scopes", _, "reservations", _]
            if matches!(*method, Method::PATCH | Method::DELETE) =>
        {
            Role::Operator
        }
        ["api", "scopes", _, "boot", "http-url"] if *method == Method::PATCH => Role::Operator,
        // 其余写操作（作用域增删改、全局设置、DHCPv6 作用域等）均需管理员
        _ => Role::Admin,
    }
}

/// 一条结构化管理审计记录。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    pub at: UnixTime,
    pub role: String,
    pub method: String,
    pub path: String,
    pub status: u16,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub detail: Option<String>,
}

/// 管理操作审计日志：内存环形缓冲 + 可选只追加 JSONL 文件。
#[derive(Clone, Default)]
pub struct AuditLog {
    entries: Arc<Mutex<VecDeque<AuditEntry>>>,
    file: Option<Arc<Mutex<File>>>,
}

impl AuditLog {
    pub fn memory() -> Self {
        Self::default()
    }

    pub fn with_file(path: &Path) -> Result<Self> {
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts
            .open(path)
            .with_context(|| format!("无法打开审计日志文件 {}", path.display()))?;
        Ok(Self {
            entries: Arc::new(Mutex::new(VecDeque::with_capacity(256))),
            file: Some(Arc::new(Mutex::new(file))),
        })
    }

    pub fn record(&self, entry: AuditEntry) {
        if let Some(file) = &self.file
            && let Ok(line) = serde_json::to_string(&entry)
        {
            let mut guard = file.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(error) = writeln!(&mut *guard, "{line}").and_then(|()| guard.flush()) {
                tracing::warn!(%error, "写入审计日志文件失败");
            }
        }
        let mut buf = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if buf.len() >= AUDIT_CAPACITY {
            buf.pop_front();
        }
        buf.push_back(entry);
    }

    pub fn query(
        &self,
        role: Option<&str>,
        method: Option<&str>,
        path_prefix: Option<&str>,
        limit: Option<usize>,
    ) -> Vec<AuditEntry> {
        let limit = limit.unwrap_or(100).clamp(1, 500);
        let role_filter = role.map(|r| r.trim().to_ascii_lowercase());
        let method_filter = method.map(|m| m.trim().to_ascii_uppercase());
        let path_filter = path_prefix.map(str::trim).filter(|p| !p.is_empty());

        let buf = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        buf.iter()
            .rev()
            .filter(|e| {
                if let Some(r) = &role_filter
                    && !r.is_empty()
                    && e.role != *r
                {
                    return false;
                }
                if let Some(m) = &method_filter
                    && !m.is_empty()
                    && e.method != *m
                {
                    return false;
                }
                if let Some(prefix) = path_filter
                    && !e.path.starts_with(prefix)
                {
                    return false;
                }
                true
            })
            .take(limit)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rbac_matrix_separates_admin_operator_and_viewer() {
        let auth = AuthConfig::new(
            Some("adm-key".into()),
            Some("op-key".into()),
            Some("ro-key".into()),
        );
        assert!(auth.auth_enabled());
        assert!(auth.read_auth_required());

        // 未携带令牌全部 401
        assert_eq!(auth.check(None, Role::Viewer), Err(AuthError::Unauthorized));
        assert_eq!(
            auth.check(Some("wrong"), Role::Operator),
            Err(AuthError::Unauthorized)
        );

        // Viewer 只能读，写操作 403
        assert_eq!(auth.check(Some("ro-key"), Role::Viewer), Ok(Role::Viewer));
        assert_eq!(
            auth.check(Some("ro-key"), Role::Operator),
            Err(AuthError::Forbidden {
                actual: Role::Viewer,
                required: Role::Operator
            })
        );

        // Operator 可读可执行运维写，但不能动管理员写
        assert_eq!(auth.check(Some("op-key"), Role::Viewer), Ok(Role::Operator));
        assert_eq!(
            auth.check(Some("op-key"), Role::Operator),
            Ok(Role::Operator)
        );
        assert_eq!(
            auth.check(Some("op-key"), Role::Admin),
            Err(AuthError::Forbidden {
                actual: Role::Operator,
                required: Role::Admin
            })
        );

        // Admin 全通
        assert_eq!(auth.check(Some("adm-key"), Role::Admin), Ok(Role::Admin));
    }

    #[test]
    fn legacy_admin_token_alone_keeps_reads_open() {
        let auth = AuthConfig::new(Some("only-admin".into()), None, None);
        assert!(auth.auth_enabled());
        assert!(!auth.read_auth_required());
        assert_eq!(auth.check(None, Role::Viewer), Ok(Role::Viewer));
        assert_eq!(
            auth.check(None, Role::Operator),
            Err(AuthError::Unauthorized)
        );
        assert_eq!(auth.check(Some("only-admin"), Role::Admin), Ok(Role::Admin));
    }

    #[test]
    fn route_role_classification_matches_operations_boundary() {
        assert_eq!(required_role(&Method::GET, "/api/scopes"), Role::Viewer);
        assert_eq!(required_role(&Method::POST, "/api/scopes"), Role::Admin);
        assert_eq!(required_role(&Method::PATCH, "/api/scopes/1"), Role::Admin);
        assert_eq!(required_role(&Method::DELETE, "/api/scopes/1"), Role::Admin);
        assert_eq!(required_role(&Method::PATCH, "/api/settings"), Role::Admin);

        assert_eq!(
            required_role(&Method::POST, "/api/scopes/1/reservations"),
            Role::Operator
        );
        assert_eq!(
            required_role(
                &Method::PATCH,
                "/api/scopes/1/reservations/aa:bb:cc:dd:ee:ff"
            ),
            Role::Operator
        );
        assert_eq!(
            required_role(
                &Method::DELETE,
                "/api/scopes/1/reservations/aa:bb:cc:dd:ee:ff"
            ),
            Role::Operator
        );
        assert_eq!(
            required_role(&Method::PATCH, "/api/scopes/1/boot/http-url"),
            Role::Operator
        );
        assert_eq!(
            required_role(&Method::DELETE, "/api/leases"),
            Role::Operator
        );
        assert_eq!(
            required_role(&Method::DELETE, "/api/leases/1/10.0.0.5"),
            Role::Operator
        );
        assert_eq!(
            required_role(&Method::POST, "/api/leases/probe"),
            Role::Operator
        );
        assert_eq!(
            required_role(&Method::POST, "/api/v1/scopes/1/discover"),
            Role::Operator
        );
    }

    #[test]
    fn audit_log_records_filters_and_persists_jsonl() {
        let path = std::env::temp_dir().join(format!(
            "lessor-audit-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _cleanup = Cleanup(path.clone());

        let log = AuditLog::with_file(&path).unwrap();
        log.record(AuditEntry {
            at: 100,
            role: "operator".into(),
            method: "POST".into(),
            path: "/api/scopes/1/reservations".into(),
            status: 201,
            ok: true,
            detail: None,
        });
        log.record(AuditEntry {
            at: 101,
            role: "operator".into(),
            method: "DELETE".into(),
            path: "/api/scopes/1".into(),
            status: 403,
            ok: false,
            detail: Some("权限不足".into()),
        });

        let all = log.query(None, None, None, None);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].at, 101);
        assert_eq!(
            log.query(Some("operator"), Some("DELETE"), None, None)
                .len(),
            1
        );
        assert_eq!(
            log.query(None, None, Some("/api/scopes/1/reservations"), None)
                .len(),
            1
        );

        let raw = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 2);
        let parsed: AuditEntry = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(parsed.status, 403);
    }
}
