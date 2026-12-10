// 桌面外壳。
//
// **双击就该直接进界面** —— 不给用户看"连不上，请先手工启动服务"那种
// 把内部结构漏出来的页面。启动策略：
//
// 1. 先探测 lessord。已经在跑（系统服务、或远程 LESSOR_URL）→ 只当客户端，
//    不拉起、不接管、退出时也不碰它。
// 2. 没在跑 → **静默拉起**随包自带的 lessord（`--serve-empty`：不带作用域
//    启动，此时不应答任何 DHCP 请求，安全），然后直接进真界面。
//    "还没有作用域"这件事由界面自己用空状态表单处理，不属于外壳的职责。
//
// 所以外壳不收集任何配置参数 —— 选网卡、填地址池都发生在应用里面。
// 拉起的实例会把作用域配置和租约保存在当前用户的应用数据目录；窗口关闭时
// 服务仍会被回收（强杀由 Job Object 兜底），下次启动再从这些本地数据恢复。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{Manager, RunEvent, WebviewUrl, WebviewWindowBuilder};

/// 默认连本机的 lessord。可以用 `LESSOR_URL` 指向别处 ——
/// 比如机房里另一台机器上的服务。
const DEFAULT_URL: &str = "http://127.0.0.1:8080";

/// 由本外壳拉起的那个 lessord。窗口关闭时必须带走它 ——
/// 留下一个没人管的 DHCP 服务器比没有服务更糟。
struct LocalServer(Mutex<Option<Child>>);

/// 探一下目标地址上跑的是不是真 lessord。
///
/// 只做 TCP 建连容易在 8080 被其他本地服务占用时误 attach；这里发一个最简
/// HTTP `GET /api/state` 校验 200 状态码与 lessord JSON 特征字段，仍不引入额外 HTTP 客户端依赖。
fn is_up(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") {
        return false;
    }
    let hostport = rest.split('/').next().unwrap_or(rest);
    if hostport.is_empty() {
        return false;
    }
    let connect_target = if hostport.starts_with('[') {
        if hostport.contains("]:") {
            hostport.to_owned()
        } else {
            format!("{hostport}:80")
        }
    } else if hostport.contains(':') {
        hostport.to_owned()
    } else {
        format!("{hostport}:80")
    };
    let addrs: Vec<SocketAddr> = match std::net::ToSocketAddrs::to_socket_addrs(&connect_target) {
        Ok(it) => it.collect(),
        Err(_) => return false,
    };
    for addr in addrs {
        let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(400)) else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let req =
            format!("GET /api/state HTTP/1.1\r\nHost: {hostport}\r\nConnection: close\r\n\r\n");
        if stream.write_all(req.as_bytes()).is_err() {
            continue;
        }
        let mut resp = Vec::with_capacity(2048);
        let mut chunk = [0u8; 1024];
        while resp.len() < 4096 {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => resp.extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
        }
        let text = String::from_utf8_lossy(&resp);
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            continue;
        };
        let is_200 = head
            .lines()
            .next()
            .is_some_and(|l| l.starts_with("HTTP/1.1 200") || l.starts_with("HTTP/1.0 200"));
        if is_200 && body.contains("\"version\"") && body.contains("\"scopes\"") {
            return true;
        }
    }
    false
}

/// 随包自带的 lessord 在哪。
///
/// 安装后 Tauri 把 sidecar 放在主程序旁边；开发时退回工作区的 target 目录。
fn sidecar_path() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "lessord.exe"
    } else {
        "lessord"
    };
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();

    let mut candidates = vec![exe_dir.join(name)];
    // 开发时：ui/src-tauri/target/{debug,release}/ → 仓库根的 target/release
    for up in ["../../../../target/release", "../../../../target/debug"] {
        candidates.push(exe_dir.join(up).join(name));
    }
    candidates.into_iter().find(|p| p.exists())
}

/// Windows 上的"父死子亡"保险。
///
/// 正常关窗时 `RunEvent` 里会显式带走子进程，但**强杀外壳**（任务管理器
/// 结束进程、崩溃）走不到任何回调。那种情况下留下的是一个没人管、还在
/// 发地址的 DHCP 服务器 —— 在机房里这比服务没起来更麻烦。
///
/// Job Object 把清理交给内核：作业句柄随进程消亡而关闭，
/// `KILL_ON_JOB_CLOSE` 保证里面的进程一起走。绕不过去。
#[cfg(windows)]
mod jobkill {
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    struct Job(HANDLE);
    // 句柄只在创建时写入，之后仅作为参数传给 Win32 调用
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    static JOB: OnceLock<Option<Job>> = OnceLock::new();

    fn job() -> Option<HANDLE> {
        JOB.get_or_init(|| unsafe {
            let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if h.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(h);
                None
            } else {
                Some(Job(h))
            }
        })
        .as_ref()
        .map(|j| j.0)
    }

    /// 把子进程并入作业。失败不致命 —— 正常关窗那条路径仍然会清理。
    pub fn adopt(child: &std::process::Child) {
        use std::os::windows::io::AsRawHandle;
        if let Some(j) = job() {
            unsafe {
                AssignProcessToJobObject(j, child.as_raw_handle() as HANDLE);
            }
        }
    }
}

#[cfg(not(windows))]
mod jobkill {
    pub fn adopt(_child: &std::process::Child) {}
}

/// 挑一个 HTTP 端口。尽量用默认的 8080 —— 下次纯客户端模式还能直接连上；
/// 被占了就随机。
fn pick_http_port() -> u16 {
    for port in [8080u16, 0] {
        if let Ok(l) = TcpListener::bind(("127.0.0.1", port)) {
            if let Ok(a) = l.local_addr() {
                return a.port();
            }
        }
    }
    8080
}

/// 本机桌面实例所持有的数据文件。
///
/// 不放在安装目录：安装程序升级时会覆盖那里，而且普通用户通常没有写权限。
/// 这两个文件只属于外壳自行拉起的 lessord；`LESSOR_URL` 连到外部服务时，
/// 仍由外部服务自行决定配置与租约保存的位置。
fn local_data_paths(app: &tauri::AppHandle) -> Result<(PathBuf, PathBuf), String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|error| format!("找不到应用数据目录：{error}"))?;
    fs::create_dir_all(&dir)
        .map_err(|error| format!("无法创建应用数据目录 {}：{error}", dir.display()))?;
    Ok((dir.join("lessor.json"), dir.join("leases.sqlite3")))
}

/// 静默拉起一个不带作用域的本机实例，返回它的界面地址。
///
/// `--serve-empty` 让它在没有作用域时也把监听器和 HTTP 接口起起来 ——
/// 零作用域时不应答任何 DHCP 请求，所以这一步是安全的：
/// 用户还没选网卡，我们绝不能先替他往网络上发地址。
fn spawn_local(app: &tauri::AppHandle, state: &LocalServer) -> Result<String, String> {
    let bin = sidecar_path().ok_or("没找到随包自带的 lessord，可能安装不完整")?;
    let (config_path, lease_db_path) = local_data_paths(app)?;
    let port = pick_http_port();
    let http = format!("127.0.0.1:{port}");

    let mut cmd = Command::new(&bin);
    cmd.arg("--serve-empty")
        .arg("--config")
        .arg(config_path)
        .arg("--lease-db")
        .arg(lease_db_path)
        .arg("--http")
        .arg(&http)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // 别为子进程弹一个黑色控制台窗口出来
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|e| format!("启动失败: {e}"))?;
    // 强杀外壳时的兜底，正常退出路径见 main() 末尾
    jobkill::adopt(&child);

    // 等它把 HTTP 端口听起来。起不来的话把退出码带给用户，而不是干等超时。
    let url = format!("http://{http}");
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if is_up(&url) {
            break;
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("lessord 启动后立即退出（{status}）"));
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("等待服务就绪超时".into());
        }
        std::thread::sleep(Duration::from_millis(120));
    }

    if let Ok(mut guard) = state.0.lock() {
        *guard = Some(child);
    }
    Ok(url)
}

/// 装更新之前，把我们拉起的那个 lessord 停掉。
///
/// **Windows 上文件被占用就装不上去** —— 安装程序要覆盖
/// `lessord.exe`，而它此刻正在跑。不先停，安装要么失败，要么留下一个
/// 新旧混合的安装（新的外壳配旧的服务），后者更难查。
///
/// 只停我们自己拉起的那个。attach 上去的外部实例（系统服务、或者别人手工
/// 起的）不归这里管 —— 那是别人的进程，静悄悄杀掉别人的 DHCP 服务器，
/// 后果比更新失败严重得多。这种情况返回一句话让界面照实说。
#[tauri::command]
fn stop_local_server(state: tauri::State<'_, LocalServer>) -> Result<bool, String> {
    let Ok(mut guard) = state.0.lock() else {
        return Err("内部状态异常，没能停掉本机服务".into());
    };
    let Some(child) = guard.as_mut() else {
        // 我们没拉起过 —— 界面上连的是外部实例
        return Ok(false);
    };
    child.kill().map_err(|e| format!("停不掉本机服务：{e}"))?;
    let _ = child.wait();
    *guard = None;
    Ok(true)
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .invoke_handler(tauri::generate_handler![stop_local_server])
        .manage(LocalServer(Mutex::new(None)))
        .setup(|app| {
            let configured = std::env::var("LESSOR_URL")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let url = configured.clone().unwrap_or_else(|| DEFAULT_URL.to_owned());

            // 已经在跑就 attach；没在跑才自己拉一个起来。
            //
            // 用户显式用 LESSOR_URL 指了地址时一律不代劳 —— 那是别人的服务，
            // 起不起得来都不该由我们兜；连不上就让界面自己报错。
            let target = if configured.is_some() || is_up(&url) {
                url
            } else {
                let state = app.state::<LocalServer>();
                spawn_local(app.handle(), &state)
                    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?
            };

            let win = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(target.parse()?))
                .title("lessor")
                .inner_size(1180.0, 780.0)
                .min_inner_size(760.0, 520.0)
                .build()?;
            let _ = win;

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("桌面外壳启动失败")
        .run(|app, event| {
            // 把自己拉起的 lessord 带走。attach 上的外部服务不归这里管 ——
            // 那是别人的进程。
            //
            // 必须同时管 ExitRequested 和 Exit：关掉最后一个窗口时先来的是
            // ExitRequested，只监听 Exit 的话，进程可能在清理执行前就没了，
            // 留下一个没人管的 DHCP 服务器 —— 比没有服务更糟。
            if matches!(event, RunEvent::ExitRequested { .. } | RunEvent::Exit) {
                if let Some(state) = app.try_state::<LocalServer>() {
                    if let Ok(mut guard) = state.0.lock() {
                        if let Some(child) = guard.as_mut() {
                            let _ = child.kill();
                            let _ = child.wait();
                        }
                        *guard = None;
                    }
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn_mock_http(response: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn is_up_accepts_lessord_state_and_rejects_foreign_http_service() {
        let good = spawn_mock_http(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"version\":\"0.0.11\",\"scopes\":[]}",
        );
        assert!(is_up(&good));

        let foreign = spawn_mock_http(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<html><body>Other app on 8080</body></html>",
        );
        assert!(!is_up(&foreign));

        let not_found = spawn_mock_http("HTTP/1.1 404 Not Found\r\n\r\nnot found");
        assert!(!is_up(&not_found));
    }
}
