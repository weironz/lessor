//! `lessorctl` 是面向 Ansible / ZeroRack 等自动化工具的命令行客户端。
//!
//! DHCP socket 仍只由 `lessord` 持有：CLI 不另起服务端，而是统一调用稳定的
//! `/api/*` 与 `/api/v1/*` 管理接口，覆盖设备发现、DHCP 事务日志、操作审计、
//! 静态保留（含 CSV 批量导入导出）、DHCPv6 与配置备份恢复。

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use reqwest::Client;
use serde_json::{Value, json};

const EXIT_NOT_FOUND: u8 = 3;

#[derive(Parser)]
#[command(name = "lessorctl", version, about = "lessor 自动化命令行客户端")]
struct Cli {
    /// lessord 的本机管理接口地址。
    #[arg(long, env = "LESSOR_URL", default_value = "http://127.0.0.1:8080")]
    endpoint: String,

    /// lessord 启用鉴权后所需的 Bearer 令牌（支持管理员 / 运维 / 只读三级令牌）。
    #[arg(long, env = "LESSOR_TOKEN", hide_env_values = true)]
    token: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 查询或等待某个作用域中的已分类设备。
    Device(DeviceArgs),
    /// 查询结构化 DHCP 事务日志（GET /api/logs）。
    Logs {
        #[arg(long)]
        mac: Option<String>,
        #[arg(long)]
        scope: Option<u32>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// 查询管理操作审计日志（GET /api/audit）。
    Audit {
        #[arg(long)]
        role: Option<String>,
        #[arg(long)]
        method: Option<String>,
        #[arg(long)]
        path: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// 管理指定作用域的静态保留（列表 / 新增 / 删除 / CSV 批量导入导出）。
    Reservations(ReservationsArgs),
    /// 查询 DHCPv6 作用域与租约。
    V6(V6Args),
    /// 导出或导入完整 JSON 配置文件。
    Config(ConfigArgs),
}

#[derive(Args)]
struct DeviceArgs {
    #[command(subcommand)]
    command: DeviceCommand,
}

#[derive(Subcommand)]
enum DeviceCommand {
    /// 读取最近一次发现缓存；不会触发任何网络扫描。
    List {
        /// lessor 作用域 ID（在 /api/state 的 scopes[].id 中可见）。
        #[arg(long)]
        scope: u32,

        /// 只读取该类型的设备。
        #[arg(long, value_enum)]
        kind: Option<DeviceKind>,
    },
    /// 在这个作用域上重复发现，直到找到目标类型或超时。
    Wait {
        /// lessor 作用域 ID（在 /api/state 的 scopes[].id 中可见）。
        #[arg(long)]
        scope: u32,

        /// 要等待的设备类型。BMC 仅在 RMCP/IPMI 明确确认后返回。
        #[arg(long, value_enum, default_value_t = DeviceKind::Bmc)]
        kind: DeviceKind,

        /// 总等待时长（秒）。超时以退出码 3 结束，便于 Ansible 判断“未发现”。
        #[arg(long, default_value_t = 60)]
        timeout: u64,

        /// 两轮发现之间的间隔（毫秒）。
        #[arg(long, default_value_t = 1500)]
        interval_ms: u64,

        /// 每轮发现等待 RMCP/邻居表结果的时间（毫秒）。
        #[arg(long, default_value_t = 800)]
        scan_wait_ms: u64,
    },
}

#[derive(Args)]
struct ReservationsArgs {
    #[command(subcommand)]
    command: ReservationsCommand,
}

#[derive(Subcommand)]
enum ReservationsCommand {
    /// 列出作用域全部静态保留（JSON）。
    List {
        #[arg(long)]
        scope: u32,
    },
    /// 新增或更新一条静态保留。
    Add {
        #[arg(long)]
        scope: u32,
        /// 客户端标识：MAC、`id:<十六进制>`、`circuit:<端口|0x十六进制>` 或 `remote:<标识|0x十六进制>`。
        #[arg(long)]
        client: String,
        #[arg(long)]
        ip: String,
        #[arg(long)]
        hostname: Option<String>,
        #[arg(long)]
        http_url: Option<String>,
        #[arg(long)]
        disable_boot: bool,
    },
    /// 删除一条静态保留。
    Rm {
        #[arg(long)]
        scope: u32,
        /// 客户端标识：MAC、`id:<十六进制>`、`circuit:<端口|0x十六进制>` 或 `remote:<标识|0x十六进制>`。
        #[arg(long)]
        client: String,
    },
    /// 批量导入 CSV 文件中的静态保留。
    Import {
        #[arg(long)]
        scope: u32,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        replace: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// 导出作用域静态保留为 CSV。
    Export {
        #[arg(long)]
        scope: u32,
    },
}

#[derive(Args)]
struct V6Args {
    #[command(subcommand)]
    command: V6Command,
}

#[derive(Subcommand)]
enum V6Command {
    /// 列出所有 DHCPv6 作用域。
    Scopes,
    /// 列出所有 DHCPv6 租约（含 IA_NA 与 IA_PD）。
    Leases,
}

#[derive(Args)]
struct ConfigArgs {
    #[command(subcommand)]
    command: ConfigCommand,
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// 导出完整 JSON 配置到 stdout。
    Export,
    /// 从本地 JSON 文件校验并导入完整配置。
    Import {
        #[arg(long)]
        file: PathBuf,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
#[value(rename_all = "lower")]
enum DeviceKind {
    Bmc,
    Device,
}

impl DeviceKind {
    fn as_api(self) -> &'static str {
        match self {
            Self::Bmc => "bmc",
            Self::Device => "device",
        }
    }
}

struct ApiClient {
    http: Client,
    endpoint: String,
    token: Option<String>,
}

fn is_loopback_endpoint(endpoint: &str) -> bool {
    let rest = endpoint
        .trim()
        .strip_prefix("http://")
        .or_else(|| endpoint.trim().strip_prefix("https://"))
        .unwrap_or(endpoint.trim());
    let authority = rest.split('/').next().unwrap_or_default();
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn encode_query_param(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn build_query(pairs: &[(&str, Option<String>)]) -> String {
    let items: Vec<String> = pairs
        .iter()
        .filter_map(|(k, v)| {
            v.as_deref()
                .filter(|s| !s.is_empty())
                .map(|val| format!("{k}={}", encode_query_param(val)))
        })
        .collect();
    if items.is_empty() {
        String::new()
    } else {
        format!("?{}", items.join("&"))
    }
}

impl ApiClient {
    fn new(endpoint: String, token: Option<String>) -> Result<Self> {
        let mut builder = Client::builder().timeout(Duration::from_secs(15));
        // 本机回环接口不走环境变量 HTTP_PROXY，避免跳板机配了代理时连不上 127.0.0.1
        if is_loopback_endpoint(&endpoint) {
            builder = builder.no_proxy();
        }
        Ok(Self {
            http: builder.build().context("无法初始化 HTTP 客户端")?,
            endpoint: endpoint.trim_end_matches('/').to_owned(),
            token,
        })
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let request = self
            .http
            .request(method, format!("{}{path}", self.endpoint));
        match &self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    async fn response_text(&self, response: reqwest::Response) -> Result<String> {
        let status = response.status();
        let body = response.text().await.context("读取 lessord 响应失败")?;
        if !status.is_success() {
            let detail = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or(body);
            bail!("lessord 返回 {status}: {detail}");
        }
        Ok(body)
    }

    async fn response_json(&self, response: reqwest::Response) -> Result<Value> {
        let status = response.status();
        let body = self.response_text(response).await?;
        if status == reqwest::StatusCode::NO_CONTENT || body.trim().is_empty() {
            return Ok(json!({ "ok": true }));
        }
        serde_json::from_str(&body).context("lessord 返回的不是有效 JSON")
    }

    async fn get_json(&self, path: &str) -> Result<Value> {
        let response = self
            .request(reqwest::Method::GET, path)
            .send()
            .await
            .context("无法连接 lessord；请确认服务正在运行且 --endpoint 正确")?;
        self.response_json(response).await
    }

    async fn get_text(&self, path: &str) -> Result<String> {
        let response = self
            .request(reqwest::Method::GET, path)
            .send()
            .await
            .context("无法连接 lessord；请确认服务正在运行且 --endpoint 正确")?;
        self.response_text(response).await
    }

    async fn post_json(&self, path: &str, body: &Value) -> Result<Value> {
        let response = self
            .request(reqwest::Method::POST, path)
            .json(body)
            .send()
            .await
            .context("无法连接 lessord；请确认服务正在运行且 --endpoint 正确")?;
        self.response_json(response).await
    }

    async fn delete_json(&self, path: &str) -> Result<Value> {
        let response = self
            .request(reqwest::Method::DELETE, path)
            .send()
            .await
            .context("无法连接 lessord；请确认服务正在运行且 --endpoint 正确")?;
        self.response_json(response).await
    }

    async fn discover(&self, scope: u32, scan_wait_ms: u64) -> Result<Value> {
        let req_timeout = Duration::from_millis(
            scan_wait_ms
                .clamp(200, 10_000)
                .saturating_mul(2)
                .saturating_add(10_000),
        )
        .max(Duration::from_secs(15));
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/api/v1/scopes/{scope}/discover"),
            )
            .timeout(req_timeout)
            .json(&json!({ "sweep": true, "waitMs": scan_wait_ms }))
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    anyhow::anyhow!("等待 lessord 发现扫描超时（>{}s）", req_timeout.as_secs())
                } else {
                    anyhow::Error::new(e)
                        .context("无法连接 lessord；请确认服务正在运行且 --endpoint 正确")
                }
            })?;
        self.response_json(response).await
    }

    async fn devices(&self, scope: u32, kind: Option<DeviceKind>) -> Result<Value> {
        let mut path = format!("/api/v1/scopes/{scope}/devices");
        if let Some(kind) = kind {
            path.push_str("?kind=");
            path.push_str(kind.as_api());
        }
        self.get_json(&path).await
    }
}

fn print_json(value: &Value) -> Result<()> {
    println!(
        "{}",
        serde_json::to_string(value).context("序列化 JSON 输出失败")?
    );
    Ok(())
}

async fn run(cli: Cli) -> Result<ExitCode> {
    let api = ApiClient::new(cli.endpoint, cli.token)?;
    match cli.command {
        Command::Device(DeviceArgs {
            command: DeviceCommand::List { scope, kind },
        }) => {
            print_json(&api.devices(scope, kind).await?)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Device(DeviceArgs {
            command:
                DeviceCommand::Wait {
                    scope,
                    kind,
                    timeout,
                    interval_ms,
                    scan_wait_ms,
                },
        }) => {
            let started = Instant::now();
            let timeout = Duration::from_secs(timeout);
            loop {
                let devices = api.discover(scope, scan_wait_ms).await?;
                if let Some(device) = pick_current_device(&devices, Some(kind)) {
                    print_json(device)?;
                    return Ok(ExitCode::SUCCESS);
                }

                let remaining = timeout.saturating_sub(started.elapsed());
                let sleep_for = Duration::from_millis(interval_ms);
                if remaining.is_zero() || remaining <= sleep_for {
                    return Ok(ExitCode::from(EXIT_NOT_FOUND));
                }
                tokio::time::sleep(sleep_for).await;
            }
        }
        Command::Logs { mac, scope, limit } => {
            let q = build_query(&[
                ("mac", mac),
                ("scopeId", scope.map(|s| s.to_string())),
                ("limit", Some(limit.to_string())),
            ]);
            print_json(&api.get_json(&format!("/api/logs{q}")).await?)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Audit {
            role,
            method,
            path,
            limit,
        } => {
            let q = build_query(&[
                ("role", role),
                ("method", method),
                ("path", path),
                ("limit", Some(limit.to_string())),
            ]);
            print_json(&api.get_json(&format!("/api/audit{q}")).await?)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Reservations(ReservationsArgs { command }) => match command {
            ReservationsCommand::List { scope } => {
                print_json(
                    &api.get_json(&format!("/api/scopes/{scope}/reservations"))
                        .await?,
                )?;
                Ok(ExitCode::SUCCESS)
            }
            ReservationsCommand::Add {
                scope,
                client,
                ip,
                hostname,
                http_url,
                disable_boot,
            } => {
                let mut body = json!({
                    "client": client,
                    "ip": ip,
                    "hostname": hostname.unwrap_or_default(),
                });
                if disable_boot || http_url.is_some() {
                    body["boot"] = json!({
                        "disabled": disable_boot,
                        "httpUrl": http_url,
                    });
                }
                print_json(
                    &api.post_json(&format!("/api/scopes/{scope}/reservations"), &body)
                        .await?,
                )?;
                Ok(ExitCode::SUCCESS)
            }
            ReservationsCommand::Rm { scope, client } => {
                let enc = encode_query_param(&client);
                print_json(
                    &api.delete_json(&format!("/api/scopes/{scope}/reservations/{enc}"))
                        .await?,
                )?;
                Ok(ExitCode::SUCCESS)
            }
            ReservationsCommand::Import {
                scope,
                file,
                replace,
                dry_run,
            } => {
                let csv = std::fs::read_to_string(&file)
                    .with_context(|| format!("无法读取 CSV 文件 {}", file.display()))?;
                let body = json!({
                    "csv": csv,
                    "replace": replace,
                    "dryRun": dry_run,
                });
                print_json(
                    &api.post_json(&format!("/api/scopes/{scope}/reservations/import"), &body)
                        .await?,
                )?;
                Ok(ExitCode::SUCCESS)
            }
            ReservationsCommand::Export { scope } => {
                let csv = api
                    .get_text(&format!("/api/scopes/{scope}/reservations.csv"))
                    .await?;
                print!("{csv}");
                Ok(ExitCode::SUCCESS)
            }
        },
        Command::V6(V6Args { command }) => match command {
            V6Command::Scopes => {
                print_json(&api.get_json("/api/v6/scopes").await?)?;
                Ok(ExitCode::SUCCESS)
            }
            V6Command::Leases => {
                print_json(&api.get_json("/api/v6/leases").await?)?;
                Ok(ExitCode::SUCCESS)
            }
        },
        Command::Config(ConfigArgs { command }) => match command {
            ConfigCommand::Export => {
                let text = api.get_text("/api/config/export").await?;
                println!("{text}");
                Ok(ExitCode::SUCCESS)
            }
            ConfigCommand::Import { file } => {
                let raw = std::fs::read_to_string(&file)
                    .with_context(|| format!("无法读取配置文件 {}", file.display()))?;
                let cfg: Value = serde_json::from_str(&raw)
                    .with_context(|| format!("{} 不是合法的 JSON 配置", file.display()))?;
                print_json(&api.post_json("/api/config/import", &cfg).await?)?;
                Ok(ExitCode::SUCCESS)
            }
        },
    }
}

fn pick_current_device(devices: &Value, kind: Option<DeviceKind>) -> Option<&Value> {
    let list = devices.pointer("/data/devices").and_then(Value::as_array)?;
    let matches_kind =
        |d: &&Value| kind.is_none_or(|k| d.get("kind").and_then(Value::as_str) == Some(k.as_api()));
    list.iter()
        .filter(matches_kind)
        .find(|d| d.get("currentAddress").and_then(Value::as_bool) == Some(true))
        .or_else(|| {
            list.iter()
                .filter(matches_kind)
                .find(|d| d.get("currentAddress").is_none())
        })
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_kind_matches_the_v1_query_value() {
        assert_eq!(DeviceKind::Bmc.as_api(), "bmc");
        assert_eq!(DeviceKind::Device.as_api(), "device");
    }

    #[test]
    fn pick_current_device_prefers_current_address_over_historical_first_entry() {
        let payload = json!({
            "data": {
                "devices": [
                    { "ip": "10.0.0.5", "kind": "device", "currentAddress": true },
                    { "ip": "10.0.0.10", "kind": "bmc", "currentAddress": false },
                    { "ip": "10.0.0.20", "kind": "bmc", "currentAddress": true }
                ]
            }
        });
        assert_eq!(
            pick_current_device(&payload, Some(DeviceKind::Bmc))
                .and_then(|d| d.get("ip"))
                .and_then(Value::as_str),
            Some("10.0.0.20")
        );
        assert!(is_loopback_endpoint("http://127.0.0.1:8080"));
        assert!(is_loopback_endpoint("http://localhost:8080"));
        assert!(is_loopback_endpoint("http://[::1]:8080"));
        assert!(!is_loopback_endpoint("http://10.0.0.1:8080"));
    }

    #[test]
    fn query_builder_encodes_mac_and_path_filters() {
        assert_eq!(
            build_query(&[
                ("mac", Some("aa:bb:cc:dd:ee:ff".into())),
                ("scopeId", Some("1".into())),
                ("limit", Some("50".into())),
            ]),
            "?mac=aa%3Abb%3Acc%3Add%3Aee%3Aff&scopeId=1&limit=50"
        );
        assert_eq!(build_query(&[("role", None)]), "");
    }

    #[test]
    fn cli_parses_new_subcommands() {
        assert!(Cli::try_parse_from(["lessorctl", "logs", "--mac", "aa:bb:cc:dd:ee:ff"]).is_ok());
        assert!(Cli::try_parse_from(["lessorctl", "audit", "--role", "operator"]).is_ok());
        assert!(Cli::try_parse_from(["lessorctl", "reservations", "list", "--scope", "1"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "lessorctl",
                "reservations",
                "add",
                "--scope",
                "1",
                "--client",
                "circuit:Ethernet1/17",
                "--ip",
                "192.168.88.50",
                "--hostname",
                "rack1-u17",
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "lessorctl",
                "reservations",
                "rm",
                "--scope",
                "1",
                "--client",
                "circuit:Ethernet1/17",
            ])
            .is_ok()
        );
        assert_eq!(
            encode_query_param("circuit:Ethernet1/17"),
            "circuit%3AEthernet1%2F17"
        );
        assert_eq!(encode_query_param("remote:0x001b21"), "remote%3A0x001b21");
        assert!(Cli::try_parse_from(["lessorctl", "v6", "scopes"]).is_ok());
        assert!(Cli::try_parse_from(["lessorctl", "v6", "leases"]).is_ok());
        assert!(Cli::try_parse_from(["lessorctl", "config", "export"]).is_ok());
    }
}
