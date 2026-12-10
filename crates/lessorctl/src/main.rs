//! `lessorctl` 是面向 Ansible 等自动化工具的本机 API 客户端。
//!
//! DHCP socket 仍只由 `lessord` 持有：CLI 不另起一个服务端，也不复制发现
//! 逻辑。它只调用稳定的 `/api/v1` 接口，因此桌面端、CLI 和未来 MCP 能得
//! 到同一份作用域边界与 BMC 判定结果。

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

    /// lessord 启动时设置 --token 后所需的管理令牌。
    #[arg(long, env = "LESSOR_TOKEN", hide_env_values = true)]
    token: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 查询或等待某个作用域中的已分类设备。
    Device(DeviceArgs),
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

    async fn response_json(&self, response: reqwest::Response) -> Result<Value> {
        let status = response.status();
        let body = response.text().await.context("读取 lessord 响应失败")?;
        if !status.is_success() {
            let detail = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or(body);
            bail!("lessord 返回 {status}: {detail}");
        }
        serde_json::from_str(&body).context("lessord 返回的不是有效 JSON")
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
        let response = self
            .request(reqwest::Method::GET, &path)
            .send()
            .await
            .context("无法连接 lessord；请确认服务正在运行且 --endpoint 正确")?;
        self.response_json(response).await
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
                // POST /discover 响应已包含完整 /data/devices，直接按类型与 currentAddress 筛选，省去二次 GET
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
}
