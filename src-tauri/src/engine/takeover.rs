//! 浏览器接管：本地 HTTP 接口（127.0.0.1，token 鉴权）。
//!
//! 配套浏览器扩展（browser-extension/）监听浏览器下载并转发到这里；
//! 接口每请求读取设置（启用开关/token 即时生效），监听端口改动需重启应用。
//! 软件未运行时扩展连不上本接口，改用 `vortexdl://` 协议拉起（见 [`register_wake_protocol`]）。
//!
//! 转发只是「弹窗等用户确认」：浏览器那份下载由扩展保持暂停，等用户决定
//! （[`resolve`]）后扩展才取消或恢复它，见 `/api/takeover/status`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use tauri::Emitter;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};

use crate::store::{NewTask, TaskKind};
use crate::AppState;

/// 用户对一次接管的决定：扩展据此取消或恢复浏览器那份下载。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Decision {
    Pending,
    Takeover,
    Browser,
}

impl Decision {
    fn as_str(self) -> &'static str {
        match self {
            Decision::Pending => "pending",
            Decision::Takeover => "takeover",
            Decision::Browser => "browser",
        }
    }
}

/// 待用户决定的接管请求（id → 决定），扩展轮询 `/api/takeover/status` 读取。
///
/// 刻意不持久化：软件重启后记录丢失，未知 id 一律按「交还浏览器」处理——
/// 宁可重复下载一次，也不能把用户的文件清掉。
static PENDING: LazyLock<Mutex<HashMap<String, (Instant, Decision)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 超过这个时间还没人问的记录直接丢弃（扩展最长轮询 5 分钟）。
const PENDING_TTL: Duration = Duration::from_secs(600);

fn prune(map: &mut HashMap<String, (Instant, Decision)>) {
    map.retain(|_, (at, _)| at.elapsed() < PENDING_TTL);
}

/// 新建一条待确认的接管请求，返回给扩展轮询用的 id。
fn register_pending() -> String {
    let id = uuid::Uuid::new_v4().to_string();
    if let Ok(mut map) = PENDING.lock() {
        prune(&mut map);
        map.insert(id.clone(), (Instant::now(), Decision::Pending));
    }
    id
}

/// 用户在「新建任务」里做了决定：accept=true 由 VortexDL 接管，false 交还浏览器下载。
pub fn resolve(id: &str, accept: bool) {
    if let Ok(mut map) = PENDING.lock() {
        prune(&mut map);
        let decision = if accept {
            Decision::Takeover
        } else {
            Decision::Browser
        };
        map.insert(id.to_string(), (Instant::now(), decision));
    }
}

/// 读取决定；未知或已过期的 id 按「交还浏览器」处理。
fn decision_of(id: &str) -> Decision {
    if id.is_empty() {
        return Decision::Browser;
    }
    PENDING
        .lock()
        .ok()
        .and_then(|mut map| {
            prune(&mut map);
            map.get(id).map(|(_, d)| *d)
        })
        .unwrap_or(Decision::Browser)
}

/// 从设置生成默认 token（首启自动生成并持久化）。
pub async fn ensure_token(state: &Arc<AppState>) -> String {
    if let Some(t) = state
        .store
        .get_setting("browser_takeover_token")
        .await
        .ok()
        .flatten()
        .filter(|t| !t.is_empty())
    {
        return t;
    }
    let t = uuid::Uuid::new_v4().to_string();
    let _ = state.store.set_setting("browser_takeover_token", &t).await;
    t
}

/// 注册 `vortexdl://` 协议（HKCU\Software\Classes\vortexdl），供扩展在软件未运行时拉起本程序。
///
/// 每次启动都按当前 exe 重写：便携版换了目录、卸载残留的旧路径都会在下次启动被纠正。
/// 写入失败一律静默：协议只是拉起手段，不能影响启动。
pub fn register_wake_protocol() {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok((key, _)) = hkcu.create_subkey(r"Software\Classes\vortexdl") else {
        return;
    };
    let _ = key.set_value("", &"URL:VortexDL Protocol");
    let _ = key.set_value("URL Protocol", &"");
    if let Ok((icon, _)) = hkcu.create_subkey(r"Software\Classes\vortexdl\DefaultIcon") {
        let _ = icon.set_value("", &format!("\"{}\",0", exe.display()));
    }
    let Ok((cmd, _)) = hkcu.create_subkey(r"Software\Classes\vortexdl\shell\open\command") else {
        return;
    };
    let _ = cmd.set_value("", &format!("\"{}\" \"%1\"", exe.display()));
}

/// 启动接管监听（应用启动时调用一次；端口改动需重启）。
pub async fn run_listener(
    state: Arc<AppState>,
    port: u16,
    app: tauri::AppHandle,
) -> std::io::Result<()> {
    ensure_token(&state).await;
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            break;
        };
        let st = state.clone();
        let app = app.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_conn(st, app, stream).await {
                eprintln!("[takeover] 请求处理失败: {e}");
            }
        });
    }
    Ok(())
}

async fn handle_conn(
    state: Arc<AppState>,
    app: tauri::AppHandle,
    stream: TcpStream,
) -> std::io::Result<()> {
    let (mut reader, mut writer) = stream.into_split();
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let mut buf = tokio::io::BufReader::new(&mut reader);
    let mut first = String::new();
    buf.read_line(&mut first).await?;
    // 读完头部（忽略字段本身，只需要 Content-Length 与 token 头）
    let mut content_length = 0usize;
    let mut token_ok = false;
    loop {
        let mut line = String::new();
        if buf.read_line(&mut line).await? == 0 {
            break;
        }
        let t = line.trim_end();
        if t.is_empty() {
            break;
        }
        let lower = t.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            content_length = v.trim().parse().unwrap_or(0);
        }
        if let Some(v) = lower.strip_prefix("x-token:") {
            let want = state
                .store
                .get_setting("browser_takeover_token")
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            token_ok = v.trim() == want && !want.is_empty();
        }
    }
    let mut body = vec![0u8; content_length];
    buf.read_exact(&mut body).await?;

    let is_post = first.starts_with("POST ");
    let is_get = first.starts_with("GET ");
    let path = first.split_whitespace().nth(1).unwrap_or("");
    let bad = |e: String| {
        (
            "400 Bad Request",
            format!(
                r#"{{"ok":false,"error":{}}}"#,
                serde_json::to_string(&e).unwrap_or_default()
            ),
        )
    };
    // 状态轮询每秒一次：只有状态变了才留痕，否则 takeover.log 会被刷爆
    let mut quiet = false;
    let (status, payload) = if !token_ok {
        (
            "403 Forbidden",
            r#"{"ok":false,"error":"未授权的接管请求"}"#.to_string(),
        )
    } else if is_get && path.starts_with("/api/takeover/status") {
        let decision = handle_status(&state, path).await;
        quiet = decision == Decision::Pending.as_str();
        ("200 OK", format!(r#"{{"ok":true,"state":"{decision}"}}"#))
    } else if !is_post {
        bad("仅支持 POST 请求".into())
    } else if path.starts_with("/api/upload") {
        match handle_upload(state.clone(), path, body).await {
            Ok(id) => ("200 OK", format!(r#"{{"ok":true,"id":"{id}"}}"#)),
            Err(e) => bad(e),
        }
    } else {
        match handle_download(state.clone(), app.clone(), &String::from_utf8_lossy(&body)).await {
            // pending=true 表示已交给界面等用户确认（不是已入队）；id 供扩展轮询用户决定
            Ok(id) => (
                "200 OK",
                format!(r#"{{"ok":true,"pending":true,"id":"{id}"}}"#),
            ),
            Err(e) => bad(e),
        }
    };

    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    writer.write_all(head.as_bytes()).await?;
    writer.write_all(payload.as_bytes()).await?;
    writer.flush().await?;
    // 这条链路此前没有任何可观测点，出问题时无法判断扩展是否发起、在哪一步被拒，
    // 所以每个请求都留一行（logs/YYYY-MM-DD/takeover.log）。
    if !quiet {
        log_takeover(
            &state,
            &format!("{} token_ok={} -> {status} {payload}", path.trim(), token_ok),
        );
    }
    Ok(())
}

/// 追加一行接管日志到 `logs/YYYY-MM-DD/takeover.log`（失败静默：日志不能影响接管本身）。
fn log_takeover(state: &Arc<AppState>, line: &str) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    crate::logs::append(&state.data_dir, "takeover.log", &format!("{ts} {line}"));
}

/// 处理接管下载：把链接交给界面弹「新建任务」确认，不直接入队。
/// 返回请求 id，扩展靠它轮询用户最终决定（见 [`resolve`]）。
async fn handle_download(
    state: Arc<AppState>,
    app: tauri::AppHandle,
    body: &str,
) -> Result<String, String> {
    #[derive(serde::Deserialize)]
    struct Payload {
        url: String,
        #[serde(default)]
        filename: Option<String>,
    }
    let p: Payload =
        serde_json::from_str(body).map_err(|e| format!("请求体不是合法 JSON: {e}"))?;
    if p.url.trim().is_empty() {
        return Err("url 不能为空".into());
    }
    if !takeover_enabled(&state).await {
        return Err("浏览器接管已在设置中关闭".into());
    }
    // onCreated 时刻 filename 可能是空串或完整绝对路径：
    // 空串回退 URL 推导；绝对路径只取文件名段
    let name = p
        .filename
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| Path::new(s).file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            p.url
                .split('?')
                .next()
                .unwrap_or(&p.url)
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or("downloaded_file")
                .to_string()
        });

    // 不直接入队：把链接交给界面弹「新建任务」，由用户确认文件名/目录后再开始（迅雷式）。
    // 浏览器那份由扩展保持暂停，等用户决定（接管/交还）后才取消或恢复，
    // 所以这里必须先把请求 id 交给界面——用户点确认或放弃时前端要拿它来 [`resolve`]。
    // 主窗口平时是关闭即隐藏到托盘，只 unminimize + set_focus 不会让它出现，
    // 必须显式 show（并收起悬浮控件），否则弹窗要等用户自己点开窗口才看得到。
    let id = register_pending();
    crate::show_main(&app);
    app.emit(
        "takeover:new-task",
        serde_json::json!({ "id": id, "url": p.url, "fileName": name }),
    )
    .map_err(|e| format!("通知界面失败: {e}"))?;
    Ok(id)
}

/// 扩展轮询用户决定（`GET /api/takeover/status?id=...`）。
async fn handle_status(state: &Arc<AppState>, path: &str) -> &'static str {
    if !takeover_enabled(state).await {
        return Decision::Browser.as_str();
    }
    let id = path
        .split_once('?')
        .map(|(_, q)| q)
        .unwrap_or_default()
        .split('&')
        .find_map(|kv| kv.strip_prefix("id="))
        .unwrap_or_default();
    decision_of(id).as_str()
}

/// 处理 blob 等页面内存文件的上传：字节已随请求体送达，直接落盘并补一条已完成记录。
async fn handle_upload(state: Arc<AppState>, path: &str, body: Vec<u8>) -> Result<String, String> {
    if !takeover_enabled(&state).await {
        return Err("浏览器接管已在设置中关闭".into());
    }
    let raw = path
        .split_once('?')
        .map(|(_, q)| q)
        .unwrap_or_default()
        .split('&')
        .find_map(|kv| kv.strip_prefix("name="))
        .map(percent_decode)
        .unwrap_or_default();
    // 只取文件名段，防止路径穿越写入任意位置
    let name = Path::new(&raw)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .ok_or_else(|| "文件名无效".to_string())?
        .to_string();

    let mut task = state
        .manager
        .apply_classification(NewTask {
            kind: TaskKind::Http,
            name,
            save_dir: save_dir_of(&state).await,
            category: String::new(),
            urls: Vec::new(),
            segments: None,
            limit_bps: None,
            use_clash: false,
        })
        .await;
    let (name, target) = unique_path(&task.save_dir, &task.name);
    task.name = name;

    tokio::fs::write(&target, &body)
        .await
        .map_err(|e| format!("写入文件失败: {e}"))?;

    let size = body.len() as i64;
    let id = state.store.insert_task(&task).await.map_err(|e| e.to_string())?;
    let _ = state.store.update_progress(&id, size, Some(size)).await;
    state.manager.mark_completed(&id).await;
    Ok(id)
}

/// 保存目录（设置 save_dir，缺省 D:\Downloads）。
async fn save_dir_of(state: &Arc<AppState>) -> String {
    state
        .store
        .get_setting("save_dir")
        .await
        .ok()
        .flatten()
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "D:\\Downloads".into())
}

/// 接管总开关（设置 browser_takeover_enabled，缺省开）。
async fn takeover_enabled(state: &Arc<AppState>) -> bool {
    state
        .store
        .get_setting("browser_takeover_enabled")
        .await
        .ok()
        .flatten()
        .and_then(|s| s.parse::<bool>().ok())
        .unwrap_or(true)
}

/// 目标文件重名时依次尝试 "名 (1).ext"、"名 (2).ext"…
fn unique_path(dir: &str, name: &str) -> (String, PathBuf) {
    let base = Path::new(dir);
    let direct = base.join(name);
    if !direct.exists() {
        return (name.to_string(), direct);
    }
    let src = Path::new(name);
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = src.extension().and_then(|e| e.to_str());
    for n in 1..1000 {
        let cand = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        let p = base.join(&cand);
        if !p.exists() {
            return (cand, p);
        }
    }
    (name.to_string(), direct)
}

/// 百分号解码（encodeURIComponent 的输出；非法序列原样保留）。
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 启动监听所需的端口（设置 browser_takeover_port，默认 24556）。
pub async fn takeover_port(state: &Arc<AppState>) -> u16 {
    state
        .store
        .get_setting("browser_takeover_port")
        .await
        .ok()
        .flatten()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(24556)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_id_falls_back_to_browser() {
        // 记录丢失/过期/没带 id：一律交还浏览器，绝不能当作「已接管」去清浏览器那份
        assert_eq!(decision_of("no-such-id").as_str(), "browser");
        assert_eq!(decision_of("").as_str(), "browser");
    }

    #[test]
    fn resolve_flips_pending_decision() {
        let id = register_pending();
        assert_eq!(decision_of(&id).as_str(), "pending");
        resolve(&id, true);
        assert_eq!(decision_of(&id).as_str(), "takeover");
        resolve(&id, false);
        assert_eq!(decision_of(&id).as_str(), "browser");
    }
}
