//! 浏览器接管：本地 HTTP 接口（127.0.0.1，token 鉴权）。
//!
//! 配套浏览器扩展（browser-extension/）监听浏览器下载并转发到这里；
//! 接口每请求读取设置（启用开关/token 即时生效），监听端口改动需重启应用。
//! 软件未运行时扩展需要先把它拉起来：首选 Native Messaging 宿主
//! （见 [`learn_extension_id`]，扩展在后台静默拉起），`sailboat://` 协议作兜底
//! （见 [`register_wake_protocol`]）。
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
    Cancel,
}

impl Decision {
    fn as_str(self) -> &'static str {
        match self {
            Decision::Pending => "pending",
            Decision::Takeover => "takeover",
            Decision::Browser => "browser",
            Decision::Cancel => "cancel",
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

/// 用户在「新建任务」里做了决定："takeover" 由 帆船 Sailboat 接管，"browser" 交还浏览器下载，
/// "cancel" 两边都不下（连同浏览器那份一起取消）。
pub fn resolve(id: &str, decision: &str) {
    let decision = match decision {
        "takeover" => Decision::Takeover,
        "cancel" => Decision::Cancel,
        _ => Decision::Browser,
    };
    if let Ok(mut map) = PENDING.lock() {
        prune(&mut map);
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

/// 注册 `sailboat://` 协议（HKCU\Software\Classes\sailboat），供扩展在软件未运行时拉起本程序。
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
    let Ok((key, _)) = hkcu.create_subkey(r"Software\Classes\sailboat") else {
        return;
    };
    let _ = key.set_value("", &"URL:Sailboat Protocol");
    let _ = key.set_value("URL Protocol", &"");
    if let Ok((icon, _)) = hkcu.create_subkey(r"Software\Classes\sailboat\DefaultIcon") {
        let _ = icon.set_value("", &format!("\"{}\",0", exe.display()));
    }
    let Ok((cmd, _)) = hkcu.create_subkey(r"Software\Classes\sailboat\shell\open\command") else {
        return;
    };
    let _ = cmd.set_value("", &format!("\"{}\" \"%1\"", exe.display()));
}

/// Native Messaging 宿主名：扩展 `sendNativeMessage` 与注册表键名都用它。
const NATIVE_HOST: &str = "com.sailboat.downloader.host";

/// 最近登记过的扩展 ID：状态轮询每秒都带同一个 ID，命中缓存就不再写库/写注册表。
static REGISTERED_EXT: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new(String::new()));

/// Chrome 扩展 ID：固定 32 位小写 a–p。
fn valid_extension_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// 写入 Native Messaging 宿主清单并注册到 Chrome/Edge/Chromium（HKCU）。
///
/// 清单的 `allowed_origins` 必须精确到扩展 ID（不允许通配），所以只能等扩展
/// 带着 `X-Extension-Id` 连上本机接口后再写。失败一律静默：只是拉起手段，
/// 不能影响正常接管。
fn write_native_host(manifest_path: &Path, exe: &Path, ext_id: &str) -> bool {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let manifest = serde_json::json!({
        "name": NATIVE_HOST,
        "description": "Sailboat Downloader wake host",
        "path": exe.to_string_lossy(),
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{ext_id}/")],
    });
    let Ok(bytes) = serde_json::to_vec_pretty(&manifest) else {
        return false;
    };
    if std::fs::write(manifest_path, bytes).is_err() {
        return false;
    }
    let manifest_str = manifest_path.to_string_lossy().into_owned();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let mut any = false;
    for base in [
        r"Software\Google\Chrome\NativeMessagingHosts",
        r"Software\Microsoft\Edge\NativeMessagingHosts",
        r"Software\Chromium\NativeMessagingHosts",
    ] {
        if let Ok((key, _)) = hkcu.create_subkey(format!(r"{base}\{NATIVE_HOST}")) {
            if key.set_value("", &manifest_str).is_ok() {
                any = true;
            }
        }
    }
    any
}

/// 记住扩展 ID 并登记 Native Messaging 宿主；ID 未变时直接返回（热路径无 IO）。
async fn learn_extension_id(state: &Arc<AppState>, ext_id: &str) {
    if !valid_extension_id(ext_id) {
        return;
    }
    if REGISTERED_EXT.lock().map(|g| g.as_str() == ext_id).unwrap_or(false) {
        return;
    }
    let _ = state.store.set_setting("browser_extension_id", ext_id).await;
    let manifest_path = state.data_dir.join(format!("{NATIVE_HOST}.json"));
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    if write_native_host(&manifest_path, &exe, ext_id) {
        log_takeover(state, &format!("已为扩展 {ext_id} 登记 Native Messaging 宿主"));
        if let Ok(mut g) = REGISTERED_EXT.lock() {
            *g = ext_id.to_string();
        }
    }
}

/// 界面桥：冷启动（被扩展拉起）时前端还没注册 `takeover:new-task` 监听，
/// 直接 emit 会丢事件，扩展只能空等 5 分钟超时后报错。界面就绪前先暂存，
/// 由前端调 [`ui_ready`] 取走；就绪后恢复直接推送。
#[derive(Default)]
struct UiQueue {
    ready: bool,
    queued: Vec<serde_json::Value>,
}

impl UiQueue {
    /// true = 界面已就绪，调用方应直接 emit；false = 已暂存。
    fn deliver_or_queue(&mut self, payload: serde_json::Value) -> bool {
        if self.ready {
            true
        } else {
            self.queued.push(payload);
            false
        }
    }

    fn mark_ready(&mut self) -> Vec<serde_json::Value> {
        self.ready = true;
        std::mem::take(&mut self.queued)
    }
}

static UI_QUEUE: LazyLock<Mutex<UiQueue>> = LazyLock::new(|| Mutex::new(UiQueue::default()));

/// 前端已注册事件监听：返回此前积压的接管请求，此后新请求直接推送。
pub fn ui_ready() -> Vec<serde_json::Value> {
    UI_QUEUE
        .lock()
        .map(|mut q| q.mark_ready())
        .unwrap_or_default()
}

fn deliver_or_queue(payload: serde_json::Value) -> bool {
    UI_QUEUE
        .lock()
        .map(|mut q| q.deliver_or_queue(payload))
        .unwrap_or(true)
}

/// 随程序内嵌的扩展文件（与仓库 browser-extension/ 构建时同步）
const EXTENSION_FILES: &[(&str, &str)] = &[
    ("manifest.json", include_str!("../../../browser-extension/manifest.json")),
    ("background.js", include_str!("../../../browser-extension/background.js")),
    ("content.js", include_str!("../../../browser-extension/content.js")),
    ("options.html", include_str!("../../../browser-extension/options.html")),
    ("options.js", include_str!("../../../browser-extension/options.js")),
];

/// 扩展释放目录（数据目录下的固定位置；该路径决定 Chrome/Edge 给它的扩展 ID）。
pub fn extension_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("browser-extension")
}

/// 计算 Chrome/Edge 给已解压扩展分配的 ID：SHA-256(路径的 UTF-16LE 字节) 前 16 字节，
/// 每个半字节映射到 a–p（Chromium `crx_file::id_util::GenerateIdForPath`）。
fn unpacked_extension_id(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for u in path.to_string_lossy().encode_utf16() {
        hasher.update(u.to_le_bytes());
    }
    let digest = hasher.finalize();
    let mut id = String::with_capacity(32);
    for b in &digest[..16] {
        id.push((b'a' + (b >> 4)) as char);
        id.push((b'a' + (b & 0x0f)) as char);
    }
    id
}

/// 释放内嵌扩展、预登记唤醒宿主并打开浏览器扩展管理页；返回 (扩展目录, 是否已拉起浏览器)。
pub async fn install_extension(state: &Arc<AppState>) -> Result<(String, bool), String> {
    let dir = extension_dir(&state.data_dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建扩展目录失败: {e}"))?;
    for (name, content) in EXTENSION_FILES {
        std::fs::write(dir.join(name), content)
            .map_err(|e| format!("写入扩展文件 {name} 失败: {e}"))?;
    }
    // 目录固定 → 扩展 ID 可提前算出并直接登记 Native Messaging 宿主：
    // 用户加载后第一次下载就能唤起桌面端，不依赖「扩展先连上接口再登记」。
    // 若实际 ID 与算法有出入，扩展首次请求带 X-Extension-Id 仍会自我纠正。
    let id = unpacked_extension_id(&dir);
    let _ = state.store.set_setting("browser_extension_id", &id).await;
    let manifest_path = state.data_dir.join(format!("{NATIVE_HOST}.json"));
    if let Ok(exe) = std::env::current_exe() {
        if write_native_host(&manifest_path, &exe, &id) {
            if let Ok(mut g) = REGISTERED_EXT.lock() {
                *g = id;
            }
        }
    }
    let opened = open_extensions_page();
    Ok((dir.to_string_lossy().into_owned(), opened))
}

/// 打开默认浏览器（Chrome/Edge）的扩展管理页；找不到浏览器返回 false。
fn open_extensions_page() -> bool {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    use winreg::RegKey;

    fn app_path(exe: &str) -> Option<PathBuf> {
        for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
            let path = RegKey::predef(root)
                .open_subkey(format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{exe}"))
                .and_then(|k| k.get_value::<String, _>(""));
            if let Ok(path) = path {
                let p = PathBuf::from(path.trim_matches('"'));
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        None
    }

    // 优先用户默认浏览器（仅当它是 Chrome/Edge 时），否则按 Chrome → Edge 顺序尝试
    let prog_id = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\http\UserChoice")
        .and_then(|k| k.get_value::<String, _>("ProgId"))
        .unwrap_or_default();
    let (first, second) = if prog_id.starts_with("MSEdge") {
        ("msedge.exe", "chrome.exe")
    } else {
        ("chrome.exe", "msedge.exe")
    };
    for exe in [first, second] {
        if let Some(path) = app_path(exe) {
            let url = if exe.starts_with("msedge") {
                "edge://extensions/"
            } else {
                "chrome://extensions/"
            };
            if std::process::Command::new(path)
                .arg(url)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .is_ok()
            {
                return true;
            }
        }
    }
    false
}

/// 启动接管监听（应用启动时调用一次；端口改动需重启）。
pub async fn run_listener(
    state: Arc<AppState>,
    port: u16,
    app: tauri::AppHandle,
) -> std::io::Result<()> {
    ensure_token(&state).await;
    // 已登记过扩展就按当前 exe 重写宿主登记：便携版换目录/升级后仍能被扩展拉起
    if let Some(id) = state.store.get_setting("browser_extension_id").await.ok().flatten() {
        learn_extension_id(&state, &id).await;
    }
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
    // 读完头部（只需要 Content-Length、token 与扩展 ID 头）
    let mut content_length = 0usize;
    let mut token_ok = false;
    let mut ext_id = String::new();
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
        if let Some(v) = lower.strip_prefix("x-extension-id:") {
            ext_id = v.trim().to_string();
        }
    }
    let mut body = vec![0u8; content_length];
    buf.read_exact(&mut body).await?;
    // token 校验通过才认扩展 ID：不能让本机任意进程借请求把宿主登记改成别的扩展
    if token_ok && !ext_id.is_empty() {
        learn_extension_id(&state, &ext_id).await;
    }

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
        .unwrap_or_else(|| name_from_url(&p.url));

    // 不直接入队：把链接交给界面弹「新建任务」，由用户确认文件名/目录后再开始（迅雷式）。
    // 浏览器那份由扩展保持暂停，等用户决定（接管/交还）后才取消或恢复，
    // 所以这里必须先把请求 id 交给界面——用户点确认或放弃时前端要拿它来 [`resolve`]。
    // 主窗口平时是关闭即隐藏到托盘，只 unminimize + set_focus 不会让它出现，
    // 必须显式 show（并收起悬浮控件），否则弹窗要等用户自己点开窗口才看得到。
    let id = register_pending();
    crate::show_main(&app);
    let payload = serde_json::json!({ "id": id, "url": p.url, "fileName": name });
    // 界面还没就绪（冷启动被扩展拉起）时先暂存，等前端调 ui_ready 取走，
    // 否则这次 emit 直接丢失、扩展空等到超时
    if deliver_or_queue(payload.clone()) {
        app.emit("takeover:new-task", payload)
            .map_err(|e| format!("通知界面失败: {e}"))?;
    }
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

/// URL 末段文件名（百分号解码，中文等非 ASCII 文件名才显示正常）；无末段回退默认名。
fn name_from_url(url: &str) -> String {
    url.split('?')
        .next()
        .unwrap_or(url)
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .map(percent_decode)
        .unwrap_or_else(|| "downloaded_file".to_string())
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
        resolve(&id, "takeover");
        assert_eq!(decision_of(&id).as_str(), "takeover");
        resolve(&id, "browser");
        assert_eq!(decision_of(&id).as_str(), "browser");
        resolve(&id, "cancel");
        assert_eq!(decision_of(&id).as_str(), "cancel");
    }

    #[test]
    fn url_fallback_name_is_percent_decoded() {
        assert_eq!(
            name_from_url(
                "https://example.com/files/%E7%AC%AC1%E6%9C%9F-%E7%A4%BA%E4%BE%8B%E8%B5%84%E6%96%99%E5%86%99%E5%8C%85.zip?token=1"
            ),
            "第1期-示例资料写包.zip"
        );
        assert_eq!(name_from_url("https://example.com/"), "downloaded_file");
    }

    #[test]
    fn unpacked_extension_id_matches_chromium_algorithm() {
        // 用本机 Chrome 实际为 D:\MP\github-downloader\browser-extension 分配的 ID 校验算法
        assert_eq!(
            unpacked_extension_id(Path::new(r"D:\MP\github-downloader\browser-extension")),
            "gjkofnkdnihfmpcjepafnbdfihdngdic"
        );
    }

    #[test]
    fn extension_id_must_be_32_chars_a_to_p() {
        assert!(valid_extension_id("abcdefghijklmnopabcdefghijklmnop"));
        assert!(!valid_extension_id(""));
        assert!(!valid_extension_id("abcdefghijklmnopabcdefghijklmno")); // 31 位
        assert!(!valid_extension_id("abcdefghijklmnopabcdefghijklmnopq")); // 33 位
        assert!(!valid_extension_id("abcdefghijklmnopabcdefghijklmnoZ")); // 非 a-p
    }

    #[test]
    fn early_takeover_payloads_wait_for_ui_ready() {
        let mut q = UiQueue::default();
        let p = serde_json::json!({ "id": "a" });
        assert!(!q.deliver_or_queue(p.clone()));
        assert!(!q.deliver_or_queue(serde_json::json!({ "id": "b" })));
        let early = q.mark_ready();
        assert_eq!(early.len(), 2);
        // 就绪后直接 emit，不再积压
        assert!(q.deliver_or_queue(p));
        assert!(q.mark_ready().is_empty());
    }
}
