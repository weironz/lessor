//! lessor 的服务进程。
//!
//! DHCP 引擎和 HTTP 接口在同一个进程里：引擎必须特权运行（要绑 UDP 67），
//! 顺带开一个 HTTP 端口几乎是免费的。界面则是普通权限的纯客户端。

mod api;
mod audit;
mod boot;
mod capture;
mod config;
mod conflict;
mod ddns;
mod dhcp;
mod dhcp6;
mod discovery_refresh;
mod health;
mod link_watch;
mod postgres;
mod service;
mod sqlite;
mod state;
mod ui;
mod webhook;

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Parser;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::config::{Config, Listener};
use crate::dhcp::Ports;
use crate::state::AppState;

#[derive(Parser, Debug)]
#[command(name = "lessord", version, about = "lessor 的 DHCP 服务进程")]
struct Cli {
    /// 配置文件（JSON）。不给的话就用下面的快捷参数拼一个单网段配置。
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// 本机在该网段上的地址，同时用作 server-identifier
    #[arg(long, value_name = "IP")]
    listen: Option<Ipv4Addr>,

    /// 子网前缀长度（1-32）
    #[arg(long, default_value_t = 24, value_name = "LEN", value_parser = clap::value_parser!(u8).range(1..=32))]
    prefix: u8,

    /// 地址池，形如 192.168.88.10-192.168.88.20
    #[arg(long, value_name = "起始-结束")]
    pool: Option<String>,

    /// 下发给客户端的网关
    #[arg(long, value_name = "IP")]
    router: Option<Ipv4Addr>,

    /// 下发给客户端的 DNS，可重复
    #[arg(long, value_name = "IP")]
    dns: Vec<Ipv4Addr>,

    /// 租期（秒），默认 86400（24 小时）
    #[arg(long, default_value_t = 86400, value_name = "秒")]
    lease_secs: u32,

    /// 静态保留，形如 MAC=IP 或 MAC=IP=主机名，可重复
    #[arg(long = "reservation", value_name = "MAC=IP[=主机名]")]
    reservations: Vec<String>,

    /// 引导文件名（option 67）。给 PXE 固件和未自报身份的客户端。
    #[arg(long, value_name = "文件名")]
    boot_file: Option<String>,

    /// 引导文件所在的服务器地址，填进 siaddr
    #[arg(long, value_name = "IP")]
    next_server: Option<Ipv4Addr>,

    /// TFTP 服务器名（option 66）
    #[arg(long, value_name = "名称")]
    tftp_server: Option<String>,

    /// 给 UEFI HTTP Boot 客户端的引导 URL。它不走 TFTP，必须是完整 URL。
    #[arg(long, value_name = "URL")]
    http_boot_url: Option<String>,

    /// 给已经跑起来的 iPXE 的引导脚本 URL。不配的话 iPXE 会拿到和固件
    /// 一样的 --boot-file —— 那通常就是 iPXE 自己，会无限自举。
    #[arg(long, value_name = "URL")]
    ipxe_url: Option<String>,

    /// 引导文件目录。给了就起内置的只读 TFTP + HTTP 文件服务，并把还没配
    /// 引导目标的作用域指向本机。目录里放 ipxe.efi / bootx64.efi /
    /// boot.ipxe 即可，见 docs/boot-server.md。
    #[arg(long, value_name = "目录")]
    boot_dir: Option<PathBuf>,

    /// 引导文件 HTTP 服务的监听地址。默认取第一个 DHCP 监听器地址:8081。
    /// 这个服务只有静态文件，与管理接口分开，写操作守卫不适用于它。
    #[arg(long, value_name = "地址:端口")]
    boot_http: Option<SocketAddr>,

    /// 内置 TFTP 端口，默认 69。测试时可以用高位端口免特权。
    #[arg(long, default_value_t = 69, value_name = "端口")]
    tftp_port: u16,

    /// 内置 TFTP 绑定地址。默认与第一个 DHCP 监听器同地址 ——
    /// next-server 指向的就是它。
    #[arg(long, value_name = "IP")]
    tftp_bind: Option<Ipv4Addr>,

    /// 额外的原始 DHCP 选项，形如 43=060108ff（编号=十六进制），可重复
    #[arg(long = "option", value_name = "编号=十六进制")]
    options: Vec<String>,

    /// 指定 Linux 的 DHCP 监听网卡。省略时按 --listen 地址确定唯一网卡。
    #[arg(long, value_name = "网卡名")]
    iface: Option<String>,

    /// HTTP 接口监听地址。默认只听本机 —— 这是管理接口，不该暴露到网络上。
    #[arg(long, default_value = "127.0.0.1:8080", value_name = "地址:端口")]
    http: SocketAddr,

    /// DHCP 服务端口。改成高位端口可以免特权运行，便于测试。
    #[arg(long, default_value_t = 67, value_name = "端口")]
    dhcp_port: u16,

    /// DHCP 客户端端口，与上面配套使用。
    #[arg(long, default_value_t = 68, value_name = "端口")]
    client_port: u16,

    /// DHCPv6 服务端口，默认 547（配置了 scopes6/listeners6 时自动启用）。
    #[arg(long, default_value_t = 547, value_name = "端口")]
    dhcp6_port: u16,

    /// DHCPv6 客户端应答端口，默认 546。
    #[arg(long, default_value_t = 546, value_name = "端口")]
    client6_port: u16,

    /// 过期租约的回收间隔（秒）
    #[arg(long, default_value_t = 30, value_name = "秒", value_parser = clap::value_parser!(u64).range(1..))]
    reap_secs: u64,

    /// 不带作用域启动，等着在界面上建。桌面端与"界面优先"的用法走这条 ——
    /// 零作用域时不应答任何请求，安全。
    #[arg(long)]
    serve_empty: bool,

    /// 启动后自动打开浏览器指向本机控制台。
    /// 想要"双击即用"又不装桌面端时走这条。
    #[arg(long)]
    open: bool,

    /// 租约落到这个 sqlite 文件，重启不丢。常驻部署应当给上。
    /// 不给则租约只在内存里 —— 现场临时用正合适，关了不留痕。
    #[arg(long, value_name = "路径", conflicts_with = "lease_pg")]
    lease_db: Option<PathBuf>,

    /// 共享 PostgreSQL 租约库连接串（企业常驻多实例 HA，支持 sslmode=disable|prefer|require）。与 `--lease-db` 互斥。
    /// 例：postgres://lessor:pass@10.0.0.5:5432/lessor?sslmode=require
    #[arg(
        long,
        value_name = "DSN",
        env = "LESSOR_LEASE_PG",
        conflicts_with = "lease_db"
    )]
    lease_pg: Option<String>,

    /// PostgreSQL TLS 自定义 CA 证书（PEM 文件路径），用于企业内网自签名证书校验。
    #[arg(long, value_name = "PEM路径", env = "LESSOR_LEASE_PG_CA")]
    lease_pg_ca: Option<PathBuf>,

    /// 将作用域与静态保留等配置也同步存到共享 PostgreSQL（多实例无状态双活热同步）。
    #[arg(long, env = "LESSOR_PG_SHARED_CONFIG")]
    pg_shared_config: bool,

    /// 注册成 Linux systemd 系统服务后退出（Windows 请用 NSSM / WinSW / 任务计划程序托管）。
    /// 其余参数会被记进服务的启动命令行。
    #[arg(long)]
    install_service: bool,

    /// 注销系统服务后退出。
    #[arg(long)]
    uninstall_service: bool,

    /// 关掉 OFFER 前的地址冲突探测。
    ///
    /// 探测本身不需要特权也不在握手路径上，正常不该关；留这个开关是给
    /// 那些禁止主动探测的网络（有些安全策略会把 ARP 扫描当告警）。
    #[arg(long)]
    no_probe: bool,

    /// 把收到的每个报文原样存进这个文件（JSONL，含原始字节）。
    ///
    /// 给真机取证用：现场跑一遍，把文件带回来用 --replay 离线复现，
    /// 每个厂商怪癖都能钉成一条回归测试。捕获在解码之前发生 ——
    /// 解不出来的包恰恰最值钱。不需要抓包驱动，也不需要特权。
    #[arg(long, value_name = "路径")]
    capture: Option<PathBuf>,

    /// 只看不答：收包、记录、在界面上显示"本来会怎么答"，但一个字节都不发。
    ///
    /// 挂在**已经有 DHCP 的生产网段**上取证时必须开 —— 否则就是两个
    /// DHCP 抢答，机器可能装到一半失联。远程给真机 BMC 取怪癖走这条。
    #[arg(long)]
    observe: bool,

    /// 重放一个 --capture 出来的文件，逐条打印决策层的结论后退出。
    ///
    /// 走的是真正的 handle()，不是另写一套模拟。作用域取自 --config
    /// 或下面那些快捷参数。
    #[arg(long, value_name = "路径")]
    replay: Option<PathBuf>,

    /// 闲置这么多秒后自行退出。给现场临时使用：装完机走人，
    /// 不用记得回来关掉它。常驻部署不要开 —— 没人要地址不代表服务该消失。
    ///
    /// 下限 5 秒：再小的值只会在服务刚起来、客户端还没来得及发第一个
    /// DISCOVER 时就把自己关掉。
    #[arg(long, value_name = "秒", value_parser = clap::value_parser!(u64).range(5..))]
    idle_exit: Option<u64>,

    /// 管理接口的管理员访问令牌（admin）。给了就强制校验写操作，
    /// 不给则只有本机能用（默认只听 127.0.0.1）。
    #[arg(long, value_name = "TOKEN", env = "LESSOR_TOKEN")]
    token: Option<String>,

    /// 运维级访问令牌（operator）：可管理静态保留、httpUrl 切换、租约撤销/探测与设备发现，
    /// 但不能增删改作用域或全局设置。
    #[arg(long, value_name = "TOKEN", env = "LESSOR_OPERATOR_TOKEN")]
    operator_token: Option<String>,

    /// 只读访问令牌（viewer）。配置后所有 `/api/*` 只读接口与事件流也强制校验令牌。
    #[arg(long, value_name = "TOKEN", env = "LESSOR_READONLY_TOKEN")]
    readonly_token: Option<String>,

    /// 管理写操作审计日志落盘路径（JSONL 只追加格式）。不给时仅保留内存环形缓冲。
    #[arg(long, value_name = "路径", env = "LESSOR_AUDIT_LOG")]
    audit_log: Option<PathBuf>,
}

/// 解析命令行之后要交给主流程的一切。
struct Started {
    cfg: Config,
    ports: Ports,
    ports6: dhcp6::Ports6,
    http: SocketAddr,
    reap_secs: u64,
    token: Option<String>,
    operator_token: Option<String>,
    readonly_token: Option<String>,
    audit_log: Option<PathBuf>,
    open: bool,
    lease_db: Option<PathBuf>,
    lease_pg: Option<String>,
    lease_pg_ca: Option<PathBuf>,
    pg_shared_config: bool,
    config_path: Option<PathBuf>,
    no_probe: bool,
    idle_exit: Option<u64>,
    capture: Option<PathBuf>,
    observe: bool,
    boot: Option<boot::BootServe>,
}

impl Cli {
    fn into_config(self) -> Result<Started> {
        let ports = Ports {
            server: self.dhcp_port,
            client: self.client_port,
        };

        let cfg = match &self.config {
            // 文件不存在就按空配置起，然后把界面上的改动写进去。
            //
            // 这是容器部署的必经之路：数据卷第一次挂上来是空的，要求文件
            // 必须先存在的话，`docker compose up` 第一次必然失败，而人得先
            // 手工造一个 JSON 才能开始 —— 那正是"服务先跑起来、配置在界面上做"
            // 想避免的事（和 --serve-empty 是同一个取向）。
            //
            // 目录不存在仍然报错：那多半是路径写错了，静默建出来只会让人
            // 对着一个永远空的配置发愣。
            Some(path) if !path.exists() => {
                if let Some(dir) = path.parent()
                    && !dir.as_os_str().is_empty()
                    && !dir.exists()
                {
                    bail!("配置文件的目录不存在：{} —— 路径写对了吗？", dir.display());
                }
                info!(path = %path.display(), "配置文件还不存在，按空配置启动 —— 界面上建好作用域后会写到这里");
                Config::from_quick(config::Quick {
                    server_ip: None,
                    prefix: self.prefix,
                    pool: None,
                    router: None,
                    dns: Vec::new(),
                    lease_secs: self.lease_secs,
                    iface: None,
                    reservations: Vec::new(),
                    boot: None,
                    extra_options: Vec::new(),
                })?
            }
            Some(path) => Config::load(path)?,
            None => {
                // --serve-empty 时监听器也可以先不建：网卡在界面上选
                let listen = match (self.listen, self.serve_empty) {
                    (Some(ip), _) => Some(ip),
                    (None, true) => None,
                    (None, false) => bail!(
                        "没给 --config 时必须给 --listen（本机在该网段上的地址）；或者用 --serve-empty 先起服务，再在界面上选网卡"
                    ),
                };
                // --serve-empty 时允许没有地址池：先把服务和监听器起起来，
                // 作用域在界面上建
                let pool = match (self.pool.as_deref(), self.serve_empty) {
                    (Some(p), _) => Some(config::parse_range(p)?),
                    (None, true) => None,
                    (None, false) => bail!(
                        "没给 --config 时必须给 --pool（形如 192.168.88.10-192.168.88.20）；或者用 --serve-empty 先起服务，再在界面上建作用域"
                    ),
                };
                let reservations = self
                    .reservations
                    .iter()
                    .map(|r| config::parse_reservation(r))
                    .collect::<Result<Vec<_>>>()?;
                Config::from_quick(config::Quick {
                    server_ip: listen,
                    prefix: self.prefix,
                    pool,
                    router: self.router,
                    dns: self.dns.clone(),
                    lease_secs: self.lease_secs,
                    iface: self.iface.clone(),
                    reservations,
                    boot: {
                        let boot = lessor_core::BootConfig {
                            filename: self.boot_file.clone(),
                            next_server: self.next_server,
                            server_name: self.tftp_server.clone(),
                            http_url: self.http_boot_url.clone(),
                            ipxe_url: self.ipxe_url.clone(),
                        };
                        (!boot.is_empty()).then_some(boot)
                    },
                    extra_options: self
                        .options
                        .iter()
                        .map(|o| config::parse_option(o))
                        .collect::<Result<Vec<_>>>()?,
                })?
            }
        };
        // --boot-dir 是附加能力，不参与上面 --config / 快捷参数二选一：
        // 不管作用域是从文件读的还是命令行拼的，都能自带文件服务。
        let boot = match &self.boot_dir {
            None => None,
            Some(root) => {
                if !root.is_dir() {
                    bail!(
                        "--boot-dir {} 不是目录 —— 先把引导文件放进去",
                        root.display()
                    );
                }
                let Some(first) = cfg.listeners.first().map(|l| l.server_ip) else {
                    bail!(
                        "--boot-dir 需要至少一个 DHCP 监听器来确定 next-server 与绑定地址；\
                         先给 --listen，或在 --config 里写 listeners"
                    );
                };
                let http = self
                    .boot_http
                    .unwrap_or_else(|| SocketAddr::new(std::net::IpAddr::V4(first), 8081));
                Some(boot::BootServe {
                    root: root.clone(),
                    http,
                    tftp_bind: self.tftp_bind.unwrap_or(first),
                    tftp_port: self.tftp_port,
                    next_server: first,
                })
            }
        };

        Ok(Started {
            cfg,
            ports,
            ports6: dhcp6::Ports6 {
                server: self.dhcp6_port,
                client: self.client6_port,
            },
            http: self.http,
            reap_secs: self.reap_secs,
            token: self.token.clone(),
            operator_token: self.operator_token.clone(),
            readonly_token: self.readonly_token.clone(),
            audit_log: self.audit_log.clone(),
            open: self.open,
            lease_db: self.lease_db.clone(),
            lease_pg: self.lease_pg.clone(),
            lease_pg_ca: self.lease_pg_ca.clone(),
            pg_shared_config: self.pg_shared_config,
            config_path: self.config.clone(),
            no_probe: self.no_probe,
            idle_exit: self.idle_exit,
            capture: self.capture.clone(),
            observe: self.observe,
            boot,
        })
    }
}

/// 重放一个捕获文件，把结论打出来。
///
/// 无法解码的放在最后单独列 —— 那些才是要动手的地方，混在一长串
/// "正常"里会被划过去。
fn run_replay(path: &std::path::Path, scopes: Vec<lessor_core::Scope>) -> Result<()> {
    let results = capture::replay(path, scopes)?;
    if results.is_empty() {
        println!("{} 里没有记录。", path.display());
        return Ok(());
    }

    let mut odd = Vec::new();
    println!("共 {} 条：\n", results.len());
    for (line, verdict) in &results {
        match verdict {
            capture::Verdict::Decided(s) => println!("  #{line:<4} {s}"),
            capture::Verdict::Undecodable(s) => {
                println!("  #{line:<4} !! 无法解码");
                odd.push((line, s));
            }
        }
    }

    if odd.is_empty() {
        println!("\n全部能解码。");
        return Ok(());
    }
    println!("\n{} 条无法解码 —— 这些是要看的：\n", odd.len());
    for (line, s) in odd {
        println!("  #{line}: {s}\n");
    }
    Ok(())
}

/// 用系统默认程序打开一个 URL。
///
/// 不引第三方 crate：三个平台各有一条现成命令，加起来比一个依赖便宜。
fn open_browser(url: &str) -> std::io::Result<()> {
    use std::process::{Command, Stdio};

    let mut cmd = if cfg!(target_os = "windows") {
        // 走 cmd 的 start；第一个空参数是窗口标题占位，省掉它会把 URL 当标题
        let mut c = Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.arg(url);
        c
    } else {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("LESSOR_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    // 服务注册是一次性动作，装完就退，不进主循环
    let cli = Cli::parse();
    if cli.uninstall_service {
        return service::uninstall();
    }
    if cli.install_service {
        // 把除 --install-service 之外的参数原样传给服务
        let args: Vec<String> = std::env::args()
            .skip(1)
            .filter(|a| a != "--install-service")
            .collect();
        return service::install(&args);
    }

    // 重放同样是一次性动作：读文件、打结论、退出，不碰网络
    if let Some(path) = cli.replay.clone() {
        let scopes = cli.into_config()?.cfg.scopes;
        return run_replay(&path, scopes);
    }

    let Started {
        mut cfg,
        ports,
        ports6,
        http: http_addr,
        reap_secs,
        token,
        operator_token,
        readonly_token,
        audit_log,
        open,
        lease_db,
        lease_pg,
        lease_pg_ca,
        pg_shared_config,
        config_path,
        no_probe,
        idle_exit,
        capture: capture_path,
        observe,
        boot: boot_serve,
    } = cli.into_config()?;

    // --boot-dir：把引导目标指向本机，并备一份给界面上新建的作用域。
    // 必须在 AppState::new 之前改 cfg.scopes —— 决策层读的是这份配置。
    let default_boot = match &boot_serve {
        None => None,
        Some(b) => {
            let advertise = boot::advertised_addr(b.http, b.next_server);
            let p = boot::plan(&b.root, advertise, b.next_server);
            if p.found.is_empty() {
                warn!(
                    dir = %b.root.display(),
                    "引导目录里没认出 ipxe.efi / undionly.kpxe / bootx64.efi / boot.ipxe —— \
                     文件服务照常起，但 DHCP 暂时不会下发引导目标"
                );
                None
            } else {
                info!(files = ?p.found, "引导目录里找到这些文件");
                let filled = boot::fill_defaults(&mut cfg.scopes, &p.boot);
                info!(
                    filled,
                    tftp = %format!("{}:{}", b.tftp_bind, b.tftp_port),
                    http = %advertise,
                    "网络引导文件服务已配置；引导目标指向本机"
                );
                Some(p.boot)
            }
        }
    };

    // 非 Linux 上没有把 socket 钉在网卡上的办法，多监听器时无法判断
    // 包从哪块网卡进来，可能把请求算到错误的作用域上。
    if cfg.listeners.len() > 1 && !cfg!(target_os = "linux") {
        warn!(
            "配置了 {} 个监听器，但当前平台无法把 socket 绑定到网卡。\
             直连请求可能被归到错误的作用域；经中继的请求不受影响。",
            cfg.listeners.len()
        );
    }

    for s in &cfg.scopes {
        info!(
            scope = %s.name,
            subnet = %format!("{}/{}", s.subnet, s.prefix),
            capacity = s.capacity(),
            enabled = s.enabled,
            "载入作用域"
        );
    }

    for s in &cfg.scopes {
        if let Some(b) = &s.boot {
            info!(
                scope = %s.name,
                file = ?b.filename,
                next_server = ?b.next_server,
                http_url = ?b.http_url,
                ipxe_url = ?b.ipxe_url,
                "网络引导已配置"
            );
            // URL 写错、自举这类问题不会让服务起不来，但必须说出来 ——
            // 固件那边的失败形态是"什么都不做"
            for w in s.boot_warnings() {
                warn!(scope = %s.name, "{w}");
            }
            if let Some(p) = s.boot_problems().into_iter().next() {
                bail!("作用域 {} 的引导配置有问题：{p}", s.name);
            }
        }
    }

    if cfg.scopes.is_empty() {
        info!("没有作用域，暂不应答任何 DHCP 请求 —— 在界面上新建一个即可开始服务");
    }

    // 界面上新建作用域时，可能需要在新网卡上起一个监听器 ——
    // 通过这个 channel 送回来 spawn。
    let (new_listener_tx, mut new_listener_rx) = tokio::sync::mpsc::unbounded_channel();

    let discovery_path = config_path
        .as_ref()
        .map(|path| path.with_extension("discoveries.json"));
    let auth = audit::AuthConfig::new(token, operator_token, readonly_token);
    let audit = match &audit_log {
        Some(path) => {
            let log = audit::AuditLog::with_file(path)?;
            info!(path = %path.display(), "管理审计日志已启用");
            log
        }
        None => audit::AuditLog::memory(),
    };
    let mut state = AppState::new(cfg.clone())
        .with_auth(auth)
        .with_audit_log(audit)
        .with_listener_spawner(new_listener_tx)
        .with_config_path(config_path)
        .with_discovery_path(discovery_path)
        .with_default_boot(default_boot);

    let capture = match &capture_path {
        Some(p) => {
            let c = capture::Capture::open(p)?;
            info!(file = %p.display(), "报文捕获已开启 —— 收到的每个包都会原样存下来");
            Some(c)
        }
        None => None,
    };
    state = state
        .with_capture(capture)
        .with_observe(observe)
        .with_auto_probe(!no_probe && !observe);
    if observe {
        warn!("只看不答模式：会收包、会记录、界面上能看到本来会怎么答，但不会往网络上发任何东西");
    } else {
        let ddns_handle = ddns::DdnsHandle::spawn(cfg.ddns.clone(), state.counters.clone());
        let wh_handle = webhook::WebhookHandle::spawn(cfg.webhooks.clone(), state.counters.clone());
        if cfg.ddns.as_ref().is_some_and(|d| d.enabled) {
            info!("DDNS 异步联动已启用");
        }
        if cfg.webhooks.iter().any(|w| w.enabled) {
            info!("事件 Webhook 异步推送已启用");
        }
        state = state
            .with_ddns(Some(ddns_handle))
            .with_webhook(Some(wh_handle));
    }

    if let Some(path) = &lease_db {
        let store = sqlite::SqliteStore::open(path)
            .with_context(|| format!("租约库 {} 不可用", path.display()))?;
        let restored = store.count();
        state = state.with_store(state::Store::Sqlite(store));
        info!(db = %path.display(), leases = restored, "租约持久化已启用");
    } else if let Some(dsn) = &lease_pg {
        let store = postgres::PostgresStore::connect_with_ca(dsn, lease_pg_ca.as_deref())
            .with_context(|| format!("PostgreSQL 租约库 {} 不可用", postgres::redact_dsn(dsn)))?;
        let restored = store.count();
        if pg_shared_config {
            let mut initial_ver = 0;
            if let Ok(Some((ver, json))) = store.load_shared_config()
                && let Ok(mut remote_cfg) = serde_json::from_str::<Config>(&json)
            {
                if !cfg.listeners.is_empty() {
                    remote_cfg.listeners = cfg.listeners.clone();
                }
                if !cfg.listeners6.is_empty() {
                    remote_cfg.listeners6 = cfg.listeners6.clone();
                }
                cfg = remote_cfg;
                initial_ver = ver;
                info!(version = ver, "已从共享 PostgreSQL 载入集群配置");
            } else if let Ok(json) = serde_json::to_string_pretty(&cfg)
                && let Ok(ver) = store.save_shared_config(json, state::now())
            {
                initial_ver = ver;
                info!(version = ver, "已将初始配置写入共享 PostgreSQL");
            }
            state = state.with_pg_shared_config(store.clone(), initial_ver);
            state.replace_shared_config_on_boot(cfg.clone()).await;
        }
        state = state.with_store(state::Store::Postgres(store));
        info!(
            db = %postgres::redact_dsn(dsn),
            leases = restored,
            shared_config = pg_shared_config,
            "共享 PostgreSQL HA 租约存储已启用"
        );
    }

    let mut tasks = tokio::task::JoinSet::new();

    if pg_shared_config && lease_pg.is_some() {
        let st = state.clone();
        tasks.spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
            loop {
                tick.tick().await;
                let _ = st.poll_pg_shared_config().await;
            }
        });
    }

    // 引导文件服务。与管理接口分开监听，出错只记日志、不拖垮 DHCP 主循环 ——
    // 现场即使忘了放引导文件，发地址这件事也该照常能用。
    if let Some(b) = &boot_serve {
        let root = std::sync::Arc::new(b.root.clone());
        let addr = b.http;
        let r = root.clone();
        tasks.spawn(async move {
            if let Err(e) = boot::serve_http(addr, r).await {
                // {:#} 打完整因果链 —— 只打外层文案的话，"端口被占"
                // 这类真正的原因会被藏起来
                error!(error = %format!("{e:#}"), "引导文件 HTTP 服务退出，客户端拿不到引导文件");
                // 这个任务在 JoinSet 里，返回就会被当成"服务不完整"而整体退出。
                // 引导文件服务挂了不该连发地址一起停掉，所以挂在这儿不退。
                std::future::pending::<()>().await;
            }
        });
        let (bind, port) = (b.tftp_bind, b.tftp_port);
        tasks.spawn(async move {
            if let Err(e) = boot::serve_tftp(bind, port, root).await {
                error!(error = %format!("{e:#}"), "TFTP 服务退出，PXE 客户端拿不到引导文件");
                std::future::pending::<()>().await;
            }
        });
    }

    let spawn_listener =
        |tasks: &mut tokio::task::JoinSet<()>, st: AppState, listener: Listener| {
            tasks.spawn(dhcp::serve_forever(st, listener, ports));
        };

    if !cfg.listeners6.is_empty() {
        for l6 in cfg.listeners6.clone() {
            tasks.spawn(dhcp6::serve_forever(
                state.clone(),
                l6.bind.unwrap_or(std::net::Ipv6Addr::UNSPECIFIED),
                l6.scope_id,
                l6.iface_index,
                ports6,
            ));
        }
    } else if !cfg.scopes6.is_empty() {
        tasks.spawn(dhcp6::serve_forever(
            state.clone(),
            std::net::Ipv6Addr::UNSPECIFIED,
            None,
            0,
            ports6,
        ));
    }

    // 后面探测同段其他 DHCP 要用，先留一份监听信息
    let listen_probes: Vec<Listener> = cfg.listeners.clone();

    for listener in cfg.listeners {
        spawn_listener(&mut tasks, state.clone(), listener);
    }

    {
        // 运行时新增的监听器
        let st = state.clone();
        let mut extra = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            while let Some(l) = new_listener_rx.recv().await {
                info!(server_ip = %l.server_ip, "界面新增了作用域，起一个监听器");
                let st2 = st.clone();
                extra.spawn(dhcp::serve_forever(st2, l, ports));
            }
        });
    }

    {
        let st = state.clone();
        tasks.spawn(async move { dhcp::reaper(st, reap_secs).await });
    }

    if !observe {
        // 与 DHCP 数据路径隔离：定期刷新只是维护设备视图，绝不能影响发地址。
        // --observe 模式必须零发包，不能跑周期 RMCP/ARP 扫描。
        let st = state.clone();
        tasks.spawn(async move { discovery_refresh::run(st).await });
    }

    if !no_probe && !observe {
        // 后台持续探测地址占用。结果进缓存，分配路径只查缓存，
        // 所以不会拖慢握手。
        let st = state.clone();
        let occ = state.occupied.clone();
        tasks.spawn(async move {
            conflict::sweeper(st, occ, std::time::Duration::from_secs(60)).await;
        });

        // 直连网口插拔换机时，自动刷新该作用域租约的在线状态。
        let st = state.clone();
        tasks.spawn(async move { link_watch::run(st).await });

        // 启动时探一次同网段有没有别的 DHCP 服务器。
        // 这是安全红线：把 DHCP 插进已有 DHCP 的网段会让机器装到一半失联。
        for listener in listen_probes {
            tokio::spawn(async move {
                let bind = listener.server_ip;
                #[cfg(target_os = "linux")]
                let iface = listener.linux_iface().ok();
                #[cfg(not(target_os = "linux"))]
                let iface = listener.iface.clone();
                match conflict::detect_foreign_servers(
                    bind,
                    iface.as_deref(),
                    std::time::Duration::from_secs(3),
                )
                .await
                {
                    Ok(found) if !found.is_empty() => warn!(
                        servers = ?found,
                        "本网段已有其他 DHCP 服务器。两边同时发地址会互相干扰 —— \
                         确认这是你要的，否则请停掉其中一边"
                    ),
                    Ok(_) => info!(iface = %bind, "本网段未发现其他 DHCP 服务器"),
                    // 查不成必须说出来。这是条安全检查，闷掉之后人会以为
                    // "没告警就是没冲突" —— 假的全清信号比不查更糟
                    Err(e) => warn!(iface = %bind, error = %e, "同网段 DHCP 检查没能进行"),
                }
            });
        }
    }

    {
        let app = api::router(state.clone());
        let tcp = tokio::net::TcpListener::bind(http_addr)
            .await
            .with_context(|| format!("HTTP 监听 {http_addr} 失败"))?;
        info!(addr = %http_addr, "HTTP 接口已就绪");

        if open {
            // 监听已经建好了，这时候开浏览器不会扑空。
            // 绑 0.0.0.0 / :: 时浏览器打不开通配地址，改指本机回环地址。
            let browser_addr = match http_addr {
                std::net::SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
                    std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, v4.port()))
                }
                std::net::SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
                    std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, v6.port()))
                }
                other => other,
            };
            let url = format!("http://{browser_addr}/");
            if let Err(e) = open_browser(&url) {
                warn!(%url, error = %e, "打不开浏览器，请手工访问上面的地址");
            }
        }
        tasks.spawn(async move {
            if let Err(e) = axum::serve(tcp, app).await {
                error!(error = %e, "HTTP 服务退出");
            }
        });
    }

    {
        // "起来了但一个请求都没有"是现场第一大故障形态，而它安静得
        // 和"网段上还没有客户端"一模一样。到点了主动说一句。
        //
        // 刻意不放进 tasks：收到第一个包之后它就功成身退正常返回了，
        // 而 tasks 里任何一个任务结束都被当成故障。放进去的话，
        // 服务会在"跑满一分钟且有流量"之后把自己判死。
        let st = state.clone();
        tokio::spawn(health::watch_quiet(st));
    }

    // 空闲自动退出。没给 --idle-exit 时是一个永不返回的 future，
    // 让下面的 select 结构保持一致
    let idle = async {
        match idle_exit {
            Some(secs) => {
                health::wait_until_idle(state.clone(), std::time::Duration::from_secs(secs)).await
            }
            None => std::future::pending().await,
        }
    };

    tokio::select! {
        _ = health::shutdown_signal() => Ok(()),
        _ = idle => Ok(()),
        // 任务提前结束是故障，不能报 exit 0 —— systemd 的 Restart=on-failure
        // 和 Windows 服务的失败重启都只看退出码，报 0 就没人来救了
        _ = tasks.join_next() => Err(anyhow::anyhow!(
            "有任务提前退出，服务已不完整 —— 上面的日志里有原因"
        )),
    }
}
