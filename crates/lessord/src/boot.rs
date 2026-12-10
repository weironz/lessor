//! 现场装机的引导文件服务：内置只读 TFTP 与 HTTP 静态文件。
//!
//! lessor 原本只负责用 DHCP 告诉客户端"去哪儿拿引导文件"，文件本身得由
//! 外部的 MAAS / dnsmasq / Python 脚本提供。现场形态是"带一台笔记本、
//! 插上网线就开机装"，再要求另搭一套文件服务器就不成立。
//!
//! 边界：**只做只读分发**，目录里有什么发什么。不生成 GRUB 菜单、不管
//! 内核 initrd 从哪来、不做装机内容层 —— 那仍归 MAAS。
//!
//! 两个服务刻意与管理接口分开监听：管理接口默认只听本机且写操作有守卫，
//! 而引导文件必须能被网段上的固件取到，是公开的只读路径。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use futures_core::Stream;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{Semaphore, mpsc};
use tracing::{info, warn};

/// `--boot-dir` 这一组服务的启动参数。
#[derive(Clone, Debug)]
pub struct BootServe {
    pub root: PathBuf,
    pub http: SocketAddr,
    pub tftp_bind: Ipv4Addr,
    pub tftp_port: u16,
    /// DHCP 监听器地址，也就是下发给客户端的 next-server。
    pub next_server: Ipv4Addr,
}

// ---------------------------------------------------------------- 引导目标

/// 目录里认得的几种引导文件。**只有确实存在的文件才会被下发** ——
/// 把固件指向一个不存在的文件，它只会一直等到超时，比不下发更难排查。
const IPXE_EFI: &str = "ipxe.efi";
const UNDI: &str = "undionly.kpxe";
const SHIM: &str = "bootx64.efi";
const IPXE_SCRIPT: &str = "boot.ipxe";

#[derive(Clone, Debug)]
pub struct BootPlan {
    pub boot: lessor_core::BootConfig,
    /// 目录里认出来的文件，启动日志里列给人看。
    pub found: Vec<&'static str>,
}

/// 按目录内容推导默认引导目标。
///
/// `advertise` 是客户端真正能访问到的 HTTP 地址（监听地址可能是
/// 0.0.0.0，那样不能写进 URL）；`next_server` 是 TFTP / siaddr 的地址。
pub fn plan(root: &Path, advertise: SocketAddr, next_server: Ipv4Addr) -> BootPlan {
    let has = |n: &str| root.join(n).is_file();
    let mut found = Vec::new();
    for n in [IPXE_EFI, UNDI, SHIM, IPXE_SCRIPT] {
        if has(n) {
            found.push(n);
        }
    }

    let url = |n: &str| format!("http://{advertise}/{n}");
    let filename = if has(IPXE_EFI) {
        Some(IPXE_EFI)
    } else if has(UNDI) {
        Some(UNDI)
    } else if has(SHIM) {
        Some(SHIM)
    } else {
        None
    };

    let has_any = !found.is_empty();
    BootPlan {
        boot: lessor_core::BootConfig {
            server_name: has_any.then(|| next_server.to_string()),
            filename: filename.map(str::to_owned),
            next_server: has_any.then_some(next_server),
            http_url: has(SHIM).then(|| url(SHIM)),
            ipxe_url: has(IPXE_SCRIPT).then(|| url(IPXE_SCRIPT)),
        },
        found,
    }
}

/// 把默认引导参数补进还没配引导的作用域。已经显式配过的原样不动 ——
/// `--config` 里手写的目标优先于自动推导。
pub fn fill_defaults(scopes: &mut [lessor_core::Scope], boot: &lessor_core::BootConfig) -> usize {
    let mut filled = 0;
    for s in scopes {
        if s.boot.is_none() {
            s.boot = Some(boot.clone());
            filled += 1;
        }
    }
    filled
}

/// 监听地址是 0.0.0.0 / :: 时，URL 里得换成客户端够得着的那个地址。
pub fn advertised_addr(http: SocketAddr, next_server: Ipv4Addr) -> SocketAddr {
    match http.ip() {
        IpAddr::V4(v4) if !v4.is_unspecified() => http,
        _ => SocketAddr::new(next_server.into(), http.port()),
    }
}

// ---------------------------------------------------------------- HTTP

#[derive(Clone)]
struct HttpState {
    root: Arc<PathBuf>,
}

/// 只有静态文件，没有 /api、没有写操作、没有守卫。
pub fn http_router(root: Arc<PathBuf>) -> Router {
    let root = Arc::new(canonical_root(&root));
    Router::new()
        .fallback(serve_file)
        .with_state(HttpState { root })
}

/// 把 URL 路径转成目录内的相对路径。拒绝 `..`、绝对路径、反斜杠
/// （Windows 上 `..\` 也是穿越），空路径不给索引。
fn safe_relative(path: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains('\\') || seg.contains('\0') {
            return None;
        }
        out.push(seg);
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// 解析到真实路径，并保证它仍在根目录之下 —— 光挡住 `..` 挡不住符号链接。
async fn resolve(root_canon: &Path, rel: PathBuf) -> Option<PathBuf> {
    let file_canon = tokio::fs::canonicalize(root_canon.join(rel)).await.ok()?;
    file_canon.starts_with(root_canon).then_some(file_canon)
}

fn canonical_root(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

fn mime_for(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "ipxe" | "cfg" | "conf" | "txt" | "json" | "yaml" | "yml" | "sh" => {
            "text/plain; charset=utf-8"
        }
        _ => "application/octet-stream",
    }
}

/// HTTP 流式读块大小（64 KiB）与通道缓冲块数，既能打满网卡吞吐又将单连接内存占用压在 ~256 KiB 内。
const HTTP_STREAM_CHUNK: usize = 64 * 1024;
const HTTP_STREAM_QUEUE: usize = 4;

struct FileChunkStream {
    rx: mpsc::Receiver<std::io::Result<Bytes>>,
}

impl Stream for FileChunkStream {
    type Item = std::io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

fn stream_file_body(mut file: tokio::fs::File) -> Body {
    let (tx, rx) = mpsc::channel(HTTP_STREAM_QUEUE);
    tokio::spawn(async move {
        let mut buf = vec![0u8; HTTP_STREAM_CHUNK];
        loop {
            match file.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if tx
                        .send(Ok(Bytes::copy_from_slice(&buf[..n])))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(err)).await;
                    break;
                }
            }
        }
    });
    Body::from_stream(FileChunkStream { rx })
}

async fn serve_file(method: Method, State(st): State<HttpState>, uri: Uri) -> Response {
    if !matches!(method, Method::GET | Method::HEAD) {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, HEAD")],
            "method not allowed",
        )
            .into_response();
    }
    let Some(rel) = safe_relative(uri.path()) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let Some(path) = resolve(&st.root, rel).await else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let Ok(file) = tokio::fs::File::open(&path).await else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let Ok(meta) = file.metadata().await else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    if !meta.is_file() {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let len = meta.len();
    let body = if method == Method::HEAD || len == 0 {
        Body::empty()
    } else {
        stream_file_body(file)
    };
    (
        [
            (header::CONTENT_TYPE, mime_for(&path).to_owned()),
            (header::CONTENT_LENGTH, len.to_string()),
        ],
        body,
    )
        .into_response()
}

pub async fn serve_http(addr: SocketAddr, root: Arc<PathBuf>) -> Result<()> {
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("引导文件 HTTP 监听 {addr} 失败"))?;
    info!(addr = %addr, "引导文件 HTTP 服务已就绪（只读，与管理接口分开）");
    axum::serve(listener, http_router(root))
        .await
        .context("引导文件 HTTP 服务异常退出")
}

// ---------------------------------------------------------------- TFTP

const RRQ: u16 = 1;
const DATA: u16 = 3;
const ACK: u16 = 4;
const ERROR: u16 = 5;
const OACK: u16 = 6;
/// TFTP 并发传输上限，防止大量重复 RRQ 或异常扫包耗尽端口与文件描述符。
const MAX_TFTP_TRANSFERS: usize = 64;

/// TFTP 只实现读（RRQ）—— 装机不需要客户端往服务器写任何东西。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadRequest {
    pub filename: String,
    /// 协商后的实际块大小（默认 512）
    pub blksize: usize,
    /// 客户端有没有请求 blksize。即便它请求的正好是 512，也得回 OACK 确认
    pub blksize_requested: bool,
    pub tsize: bool,
}

impl ReadRequest {
    fn needs_oack(&self) -> bool {
        self.blksize_requested || self.tsize
    }
}

/// 解析 RRQ。纯函数，报文怎么奇怪都能单独测。
pub fn parse_rrq(pkt: &[u8]) -> Result<ReadRequest, String> {
    if pkt.len() < 6 {
        return Err("报文太短".into());
    }
    if u16::from_be_bytes([pkt[0], pkt[1]]) != RRQ {
        return Err("不是 RRQ（只支持读）".into());
    }
    let fields: Vec<&[u8]> = pkt[2..].split(|b| *b == 0).collect();
    // 合法的 RRQ 以 NUL 结尾，所以最后一段必须是空的
    if fields.len() < 3 || !fields.last().is_some_and(|f| f.is_empty()) {
        return Err("RRQ 字段没有以 NUL 结尾".into());
    }
    let strings: Vec<String> = fields[..fields.len() - 1]
        .iter()
        .map(|f| String::from_utf8_lossy(f).into_owned())
        .collect();
    let filename = strings[0].clone();
    let mode = strings.get(1).cloned().unwrap_or_default();
    if !mode.eq_ignore_ascii_case("octet") {
        return Err(format!("只支持 octet 模式，收到 {mode}"));
    }

    let mut blksize = 512usize;
    let mut blksize_requested = false;
    let mut tsize = false;
    for pair in strings[2..].chunks(2) {
        if pair.len() < 2 {
            break;
        }
        match pair[0].to_ascii_lowercase().as_str() {
            "blksize" => {
                let n: usize = pair[1]
                    .parse()
                    .map_err(|_| format!("blksize 不合法：{}", pair[1]))?;
                // 上限 8192：再大容易触发 IP 分片，固件侧反而更容易丢
                blksize = n.clamp(8, 8192);
                blksize_requested = true;
            }
            "tsize" => tsize = true,
            // 不认识的选项忽略即可 —— 不协商它，客户端会按默认值处理
            _ => {}
        }
    }
    Ok(ReadRequest {
        filename,
        blksize,
        blksize_requested,
        tsize,
    })
}

/// TFTP 文件名可以带子目录（`efi/boot/bootx64.efi`），但不能越出根目录。
pub fn safe_name(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('\\') || name.contains('\0') {
        return None;
    }
    let p = Path::new(name);
    if p.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => out.push(s),
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

fn data_pkt(block: u16, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(4 + payload.len());
    v.extend_from_slice(&DATA.to_be_bytes());
    v.extend_from_slice(&block.to_be_bytes());
    v.extend_from_slice(payload);
    v
}

/// 只有测试需要构造 ACK；服务端方向是解析 ACK，不是发。
#[cfg(test)]
fn ack_pkt(block: u16) -> Vec<u8> {
    [ACK.to_be_bytes(), block.to_be_bytes()].concat()
}

/// OACK 只回客户端**请求过的**选项 —— RFC 2347 不允许服务端凭空加一个，
/// 有些固件收到没要过的选项会直接放弃这次传输。
fn oack_pkt(req: &ReadRequest, size: u64) -> Vec<u8> {
    let mut pairs: Vec<(&str, String)> = Vec::new();
    if req.blksize_requested {
        pairs.push(("blksize", req.blksize.to_string()));
    }
    if req.tsize {
        pairs.push(("tsize", size.to_string()));
    }
    let mut v = OACK.to_be_bytes().to_vec();
    for (k, val) in pairs {
        v.extend_from_slice(k.as_bytes());
        v.push(0);
        v.extend_from_slice(val.as_bytes());
        v.push(0);
    }
    v
}

fn error_pkt(code: u16, msg: &str) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&ERROR.to_be_bytes());
    v.extend_from_slice(&code.to_be_bytes());
    v.extend_from_slice(msg.as_bytes());
    v.push(0);
    v
}

fn ack_block(pkt: &[u8]) -> Option<u16> {
    (pkt.len() >= 4 && u16::from_be_bytes([pkt[0], pkt[1]]) == ACK)
        .then(|| u16::from_be_bytes([pkt[2], pkt[3]]))
}

fn is_error_pkt(pkt: &[u8]) -> bool {
    pkt.len() >= 4 && u16::from_be_bytes([pkt[0], pkt[1]]) == ERROR
}

fn is_transient_udp(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::ConnectionReset
    )
}

/// 发一个包、等对应块号的 ACK。超时重传三次 —— 现场网线上丢包是常态。
///
/// 遵循 RFC 1123 §4.2.3.1：忽略重复/乱序 ACK 与无关来源包，不因重复 ACK
/// 立即重传（避免 Sorcerer's Apprentice）；收到对端 ERROR 时立刻中止。
async fn send_await_ack(sock: &UdpSocket, pkt: &[u8], expect: u16, peer: SocketAddr) -> bool {
    let mut buf = [0u8; 512];
    for _ in 0..3 {
        if sock.send_to(pkt, peer).await.is_err() {
            return false;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            match tokio::time::timeout(left, sock.recv_from(&mut buf)).await {
                Err(_) => break,
                Ok(Ok((n, from))) if from == peer => {
                    if ack_block(&buf[..n]) == Some(expect) {
                        return true;
                    }
                    if is_error_pkt(&buf[..n]) {
                        return false;
                    }
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) if is_transient_udp(&e) => {}
                Ok(Err(_)) => return false,
            }
        }
    }
    false
}

/// 一次传输。每个 RRQ 用一个新的 TID socket —— TFTP 就是这么设计的，
/// 主 socket 始终留在 69 上接新请求。
async fn transfer(root: Arc<PathBuf>, bind: Ipv4Addr, req: ReadRequest, peer: SocketAddr) {
    let Ok(sock) = UdpSocket::bind((bind, 0)).await else {
        warn!(error = "无法创建传输 socket", "TFTP 传输中止");
        return;
    };
    let Some(rel) = safe_name(&req.filename) else {
        let _ = sock.send_to(&error_pkt(2, "invalid filename"), peer).await;
        return;
    };
    let Some(path) = resolve(&root, rel).await else {
        let _ = sock.send_to(&error_pkt(1, "file not found"), peer).await;
        warn!(file = %req.filename, "TFTP 找不到文件");
        return;
    };
    let Ok(mut file) = tokio::fs::File::open(&path).await else {
        let _ = sock.send_to(&error_pkt(2, "cannot read file"), peer).await;
        return;
    };
    let Ok(meta) = file.metadata().await else {
        let _ = sock.send_to(&error_pkt(2, "cannot read file"), peer).await;
        return;
    };
    if !meta.is_file() {
        let _ = sock.send_to(&error_pkt(1, "file not found"), peer).await;
        return;
    }
    let total_size = meta.len();

    // 协商过的选项必须先收到 ACK(0)，否则固件会把第一个 DATA 当成 OACK 的应答
    if req.needs_oack() && !send_await_ack(&sock, &oack_pkt(&req, total_size), 0, peer).await {
        warn!(file = %req.filename, "TFTP 选项协商没有应答");
        return;
    }

    // 流式分块发送，避免把几十 MB 的内核/initrd 整份读进内存。
    // RFC 1350：文件大小恰好为 blksize 整数倍（含 0 字节文件）时，必须再发一个 0 字节 DATA 结束包。
    let mut chunk = vec![0u8; req.blksize];
    let mut block: u16 = 0;
    let mut total_sent: u64 = 0;
    loop {
        let mut filled = 0;
        while filled < req.blksize {
            match file.read(&mut chunk[filled..]).await {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => {
                    let _ = sock.send_to(&error_pkt(2, "cannot read file"), peer).await;
                    warn!(file = %req.filename, "TFTP 读取文件失败");
                    return;
                }
            }
        }
        // 块号是 16 位，超过 32 MB 的文件会回绕 —— 内核/initrd 常有这么大
        block = block.wrapping_add(1);
        if !send_await_ack(&sock, &data_pkt(block, &chunk[..filled]), block, peer).await {
            warn!(file = %req.filename, block, "TFTP 传输中断（ACK 超时或对端中止）");
            return;
        }
        total_sent += filled as u64;
        if filled < req.blksize {
            break;
        }
    }
    info!(file = %req.filename, bytes = total_sent, blksize = req.blksize, "TFTP 发送完成");
}

pub async fn serve_tftp(bind: Ipv4Addr, port: u16, root: Arc<PathBuf>) -> Result<()> {
    let root = Arc::new(canonical_root(&root));
    let sock = UdpSocket::bind((bind, port)).await.with_context(|| {
        format!(
            "TFTP 监听 {bind}:{port} 失败 —— Linux 上 69 是特权端口，\
             给二进制 setcap cap_net_bind_service+ep，或用 --tftp-port 换高位端口"
        )
    })?;
    info!(addr = %format!("{bind}:{port}"), "TFTP 服务已就绪（只读 RRQ）");

    let permits = Arc::new(Semaphore::new(MAX_TFTP_TRANSFERS));
    let mut buf = vec![0u8; 2048];
    loop {
        let (n, peer) = match sock.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(e) if is_transient_udp(&e) => continue,
            Err(e) => return Err(anyhow::Error::new(e).context("TFTP 收包失败")),
        };
        let pkt = buf[..n].to_vec();
        match parse_rrq(&pkt) {
            Ok(req) => {
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    warn!(from = %peer, file = %req.filename, "TFTP 并发传输已达上限，拒绝新请求");
                    let _ = sock.send_to(&error_pkt(0, "server busy"), peer).await;
                    continue;
                };
                let r = root.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    transfer(r, bind, req, peer).await;
                });
            }
            Err(e) => {
                warn!(error = %e, from = %peer, "忽略一个无法解析的 TFTP 报文");
                let _ = sock
                    .send_to(&error_pkt(4, "illegal TFTP operation"), peer)
                    .await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rrq(fields: &[&str]) -> Vec<u8> {
        let mut v = RRQ.to_be_bytes().to_vec();
        for f in fields {
            v.extend_from_slice(f.as_bytes());
            v.push(0);
        }
        v
    }

    #[test]
    fn parses_a_plain_rrq() {
        let req = parse_rrq(&rrq(&["bootx64.efi", "octet"])).unwrap();
        assert_eq!(req.filename, "bootx64.efi");
        assert_eq!(req.blksize, 512);
        assert!(!req.blksize_requested);
        assert!(!req.tsize);
    }

    #[test]
    fn parses_option_negotiation_and_clamps_blksize() {
        let req = parse_rrq(&rrq(&[
            "ipxe.efi", "octet", "blksize", "1468", "tsize", "0",
        ]))
        .unwrap();
        assert_eq!(req.blksize, 1468);
        assert!(req.blksize_requested);
        assert!(req.tsize);

        // 客户端可能要一个会触发 IP 分片的块大小，服务端说了算
        assert_eq!(
            parse_rrq(&rrq(&["x", "octet", "blksize", "65535"]))
                .unwrap()
                .blksize,
            8192
        );
        assert_eq!(
            parse_rrq(&rrq(&["x", "octet", "blksize", "1"]))
                .unwrap()
                .blksize,
            8
        );
    }

    #[test]
    fn oack_only_echoes_requested_options() {
        let mut req = parse_rrq(&rrq(&["x", "octet", "blksize", "1468"])).unwrap();
        assert!(req.needs_oack());
        let body = String::from_utf8_lossy(&oack_pkt(&req, 1234)[2..]).into_owned();
        assert!(body.contains("blksize"));
        assert!(!body.contains("tsize"));

        req.tsize = true;
        let body = String::from_utf8_lossy(&oack_pkt(&req, 1234)[2..]).into_owned();
        assert!(body.contains("tsize"));
        assert!(body.contains("1234"));
    }

    #[test]
    fn a_requested_default_blksize_still_needs_an_oack() {
        let req = parse_rrq(&rrq(&["x", "octet", "blksize", "512"])).unwrap();
        assert_eq!(req.blksize, 512);
        assert!(req.needs_oack());
    }

    #[test]
    fn rejects_bad_rrq() {
        assert!(parse_rrq(&[]).is_err());
        assert!(parse_rrq(&rrq(&["x", "netascii"])).is_err());
        assert!(parse_rrq(&[0, 3, 1, 2, 3, 4]).is_err()); // DATA，不是 RRQ
        assert!(parse_rrq(&[0, 1, b'x', 0, b'o', b'c']).is_err()); // 没以 NUL 结尾
        assert!(parse_rrq(&rrq(&["x", "octet", "blksize", "abc"])).is_err());
    }

    #[test]
    fn filenames_cannot_escape_the_root() {
        assert_eq!(
            safe_name("efi/boot/bootx64.efi").unwrap(),
            Path::new("efi/boot/bootx64.efi")
        );
        for bad in [
            "",
            "../secret",
            "a/../../secret",
            "/etc/passwd",
            r"..\secret",
            "C:\\secret",
        ] {
            assert!(safe_name(bad).is_none(), "{bad} 不该被放行");
        }
    }

    #[test]
    fn http_paths_cannot_escape_the_root() {
        assert_eq!(safe_relative("/boot.ipxe").unwrap(), Path::new("boot.ipxe"));
        assert_eq!(safe_relative("/efi/./x").unwrap(), Path::new("efi/x"));
        for bad in ["/", "", "/../secret", "/a/../secret", r"/..\secret"] {
            assert!(safe_relative(bad).is_none(), "{bad} 不该被放行");
        }
    }

    #[test]
    fn block_numbers_wrap_at_16_bits() {
        let pkt = data_pkt(0, b"x");
        assert_eq!(&pkt[..4], &[0, 3, 0, 0]);
        assert_eq!(ack_block(&ack_pkt(0)), Some(0));
        assert_eq!(ack_block(&ack_pkt(65535)), Some(u16::MAX));
        assert_eq!(ack_block(&[0, 3, 0, 0]), None);
        assert_eq!(((65536_usize + 1) % 65536) as u16, 1);
    }

    #[test]
    fn plan_only_advertises_files_that_exist() {
        let dir = std::env::temp_dir().join(format!("lessor-boot-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let empty = plan(
            &dir,
            "192.168.88.1:8081".parse().unwrap(),
            "192.168.88.1".parse().unwrap(),
        );
        assert!(empty.found.is_empty());
        assert!(empty.boot.filename.is_none());
        assert!(empty.boot.ipxe_url.is_none());

        std::fs::write(dir.join(IPXE_EFI), b"efi").unwrap();
        std::fs::write(dir.join(IPXE_SCRIPT), b"#!ipxe").unwrap();
        let p = plan(
            &dir,
            "192.168.88.1:8081".parse().unwrap(),
            "192.168.88.1".parse().unwrap(),
        );
        assert_eq!(p.boot.filename.as_deref(), Some(IPXE_EFI));
        assert_eq!(
            p.boot.ipxe_url.as_deref(),
            Some("http://192.168.88.1:8081/boot.ipxe")
        );
        assert_eq!(p.boot.next_server.unwrap().to_string(), "192.168.88.1");
        assert!(p.boot.http_url.is_none()); // bootx64.efi 不在，不指向不存在的文件

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fill_defaults_does_not_overwrite_an_explicit_boot_config() {
        let mut scopes = vec![
            lessor_core::Scope::new(1, "a", "10.0.0.0".parse().unwrap(), 24),
            lessor_core::Scope::new(2, "b", "10.0.1.0".parse().unwrap(), 24),
        ];
        scopes[1].boot = Some(lessor_core::BootConfig {
            filename: Some("custom.efi".into()),
            ..Default::default()
        });
        let default = lessor_core::BootConfig {
            filename: Some("ipxe.efi".into()),
            ..Default::default()
        };
        assert_eq!(fill_defaults(&mut scopes, &default), 1);
        assert_eq!(
            scopes[0].boot.as_ref().unwrap().filename.as_deref(),
            Some("ipxe.efi")
        );
        assert_eq!(
            scopes[1].boot.as_ref().unwrap().filename.as_deref(),
            Some("custom.efi")
        );
    }

    #[test]
    fn unspecified_bind_is_advertised_as_the_dhcp_address() {
        let a = advertised_addr(
            "0.0.0.0:8081".parse().unwrap(),
            "192.168.88.1".parse().unwrap(),
        );
        assert_eq!(a.to_string(), "192.168.88.1:8081");
        let b = advertised_addr(
            "192.168.88.1:8081".parse().unwrap(),
            "10.0.0.1".parse().unwrap(),
        );
        assert_eq!(b.to_string(), "192.168.88.1:8081");
    }

    /// 真 UDP 走一遍：选项协商 → 分块 → ACK → 重组，字节完全一致。
    /// 不测的话，"块号回绕 / OACK 必须先 ACK(0)" 这类错误只有拿真固件才看得见。
    #[tokio::test]
    async fn tftp_transfer_roundtrip_over_udp() {
        let dir = std::env::temp_dir().join(format!("lessor-tftp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let payload: Vec<u8> = (0..37u8).collect();
        std::fs::write(dir.join("boot.ipxe"), &payload).unwrap();

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer = client.local_addr().unwrap();
        let req = ReadRequest {
            filename: "boot.ipxe".into(),
            blksize: 8,
            blksize_requested: true,
            tsize: true,
        };
        let root = Arc::new(canonical_root(&dir));
        let handle = tokio::spawn(async move {
            transfer(root, Ipv4Addr::LOCALHOST, req, peer).await;
        });

        let mut buf = [0u8; 512];
        // 收一个包，返回 (长度, 对端 TID)。写成函数而不是闭包 ——
        // 闭包会长期借用 buf，后面解析包内容就拿不到了。
        async fn recv(client: &UdpSocket, buf: &mut [u8]) -> (usize, SocketAddr) {
            tokio::time::timeout(Duration::from_secs(3), client.recv_from(buf))
                .await
                .expect("等 TFTP 包超时")
                .expect("收包失败")
        }

        // OACK 必须先回 ACK(0)
        let (n, tid) = recv(&client, &mut buf).await;
        assert_eq!(u16::from_be_bytes([buf[0], buf[1]]), OACK);
        assert!(String::from_utf8_lossy(&buf[2..n]).contains("blksize"));
        client.send_to(&ack_pkt(0), tid).await.unwrap();

        let mut got = Vec::new();
        loop {
            let (n, from) = recv(&client, &mut buf).await;
            assert_eq!(u16::from_be_bytes([buf[0], buf[1]]), DATA);
            let block = u16::from_be_bytes([buf[2], buf[3]]);
            let chunk = buf[4..n].to_vec();
            got.extend_from_slice(&chunk);
            client.send_to(&ack_pkt(block), from).await.unwrap();
            if chunk.len() < 8 {
                break;
            }
        }
        assert_eq!(got, payload);
        handle.await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn tftp_exact_block_multiple_sends_zero_byte_terminator() {
        let dir = std::env::temp_dir().join(format!("lessor-tftp-exact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let payload: Vec<u8> = (0..16u8).collect(); // 恰好 2 * 8 字节
        std::fs::write(dir.join("exact.efi"), &payload).unwrap();

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer = client.local_addr().unwrap();
        let req = ReadRequest {
            filename: "exact.efi".into(),
            blksize: 8,
            blksize_requested: false,
            tsize: false,
        };
        let root = Arc::new(canonical_root(&dir));
        let handle = tokio::spawn(async move {
            transfer(root, Ipv4Addr::LOCALHOST, req, peer).await;
        });

        let mut buf = [0u8; 512];
        let mut got = Vec::new();
        let mut packets = 0usize;
        loop {
            let (n, from) =
                tokio::time::timeout(Duration::from_secs(3), client.recv_from(&mut buf))
                    .await
                    .expect("等待 0 字节结束包超时")
                    .expect("收包失败");
            assert_eq!(u16::from_be_bytes([buf[0], buf[1]]), DATA);
            let block = u16::from_be_bytes([buf[2], buf[3]]);
            let chunk = &buf[4..n];
            packets += 1;
            got.extend_from_slice(chunk);
            client.send_to(&ack_pkt(block), from).await.unwrap();
            if chunk.len() < 8 {
                assert!(
                    chunk.is_empty(),
                    "整块对齐的文件最后一个 DATA 必须为 0 字节"
                );
                break;
            }
        }
        assert_eq!(packets, 3);
        assert_eq!(got, payload);
        handle.await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn http_boot_server_streams_get_supports_head_and_rejects_post() {
        use tokio::io::AsyncWriteExt;

        let dir = std::env::temp_dir().join(format!("lessor-http-stream-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 大于单块 HTTP_STREAM_CHUNK（64 KiB），确保跨多块流式发送完整无损
        let payload: Vec<u8> = (0..(HTTP_STREAM_CHUNK * 2 + 137))
            .map(|i| (i % 251) as u8)
            .collect();
        std::fs::write(dir.join("bootx64.efi"), &payload).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let root = Arc::new(dir.clone());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, http_router(root)).await;
        });

        async fn raw_req(addr: SocketAddr, method: &str, path: &str) -> (u16, String, Vec<u8>) {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let req =
                format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.unwrap();
            let pos = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
            let head = String::from_utf8_lossy(&raw[..pos]).into_owned();
            let status: u16 = head
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            (status, head, raw[pos + 4..].to_vec())
        }

        let (status, head, body) = raw_req(addr, "HEAD", "/bootx64.efi").await;
        assert_eq!(status, 200);
        assert!(
            head.to_ascii_lowercase()
                .contains(&format!("content-length: {}", payload.len()))
        );
        assert!(body.is_empty(), "HEAD 不应返回消息体");

        let (status, head, body) = raw_req(addr, "GET", "/bootx64.efi").await;
        assert_eq!(status, 200);
        assert!(
            head.to_ascii_lowercase()
                .contains(&format!("content-length: {}", payload.len()))
        );
        assert_eq!(body, payload);

        let (status, _, _) = raw_req(addr, "POST", "/bootx64.efi").await;
        assert_eq!(status, 405);

        server.abort();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
