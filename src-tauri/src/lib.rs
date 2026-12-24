//! 极涌 VortexDL v3 应用库：插件注册、命令挂载与 IPC 契约（阶段 C8）。
//!
//! IPC 面向前端（Vue）：
//! - Commands（`commands` 模块）：任务增删查/暂停/恢复/取消、设置读写、事件订阅、v2 配置导入
//! - Channel：任务事件流（引擎 Log/Progress/BtProgress/Finished，广播转发）
//! - `--headless <url> [out]`：无界面冒烟入口（main.rs 分发，见 [`run_smoke_headless`])

pub mod commands;
pub mod core;
pub mod logs;
pub mod engine;
pub mod store;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use engine::bt::BtEngine;
use engine::manager::TaskManager;
use store::{NewTask, Store};
use tokio::sync::OnceCell;

/// 应用共享状态（Tauri managed state）。
pub struct AppState {
    pub store: Store,
    pub manager: Arc<TaskManager>,
    /// BT 会话槽：与 TaskManager 共用，保证应用只有一个 BT 会话
    pub bt: OnceCell<Arc<BtEngine>>,
    /// 数据目录（日志落盘等派生文件的基础路径）
    pub data_dir: PathBuf,
}

impl AppState {
    /// 打开数据目录（创建子目录与数据库），v2 迁移由前端按需调 [`commands::import_v2_config`]。
    pub async fn open(data_dir: &Path) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(data_dir)?;
        let store = Store::open(&data_dir.join("vortexdl.db")).await?;
        store.reset_stale_downloading().await?;
        // 并行上限取设置（默认 3；设置页可运行时调整）
        let max_parallel = store
            .get_setting("max_concurrent")
            .await
            .ok()
            .flatten()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| *n >= 1)
            .unwrap_or(3);
        let manager = TaskManager::new(store.clone(), max_parallel, OnceCell::new());
        // 全局下载限速初值（0/缺失 = 不限）：共享限速器建好后立即按设置设定
        let global_limit = store
            .get_setting("global_limit_bps")
            .await
            .ok()
            .flatten()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        manager.set_global_download_limit(global_limit);
        let bt = manager.bt_slot();
        Ok(Arc::new(Self { store, manager, bt, data_dir: data_dir.to_path_buf() }))
    }

    /// 惰性创建 BT 会话：统一委托管理器（应用内唯一创建入口，避免两处各建一份初始化逻辑）。
    ///
    /// 首次创建后把生效参数写进 engine.log——DHT 节点长期为 0 时，先看这里的
    /// DHT/监听端口是否符合预期，能排掉一半"下不动"的疑问。
    pub async fn bt_engine(&self) -> Result<Arc<BtEngine>, String> {
        let first_create = self.bt.get().is_none();
        let result = self.manager.bt_engine().await;
        if first_create {
            let setting = |k: &'static str, d: &'static str| async move {
                self.store
                    .get_setting(k)
                    .await
                    .ok()
                    .flatten()
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| d.to_string())
            };
            match &result {
                Ok(_) => {
                    let port = setting("bt_listen_port", "随机").await;
                    let dht = setting("bt_enable_dht", "true").await;
                    let upnp = setting("bt_enable_upnp", "true").await;
                    logs::append_engine(
                        &self.data_dir,
                        "info",
                        &format!("BT 会话就绪：监听端口={port} DHT={dht} UPnP={upnp}"),
                    );
                }
                Err(e) => logs::append_engine(
                    &self.data_dir,
                    "error",
                    &format!("BT 会话创建失败: {e}"),
                ),
            }
        }
        result
    }
}

/// 设置默认值（前端打底 + 存储覆盖）。
pub fn default_settings() -> std::collections::HashMap<String, String> {
    let c = core::config::Config::default();
    // save_dir 默认取用户 Downloads 目录（Config::default 的 save_dir 为空串，不能当真实路径用）
    let fallback_save_dir = std::env::var("USERPROFILE")
        .map(|p| format!("{p}\\Downloads"))
        .unwrap_or_else(|_| c.save_dir.clone());
    let mut m = std::collections::HashMap::new();
    m.insert("proxy_port".into(), c.proxy_port.to_string());
    m.insert("save_dir".into(), fallback_save_dir);
    m.insert("engine".into(), "direct".into());
    m.insert("auto_open".into(), c.auto_open.to_string());
    m.insert("ghproxy_prefix".into(), c.ghproxy_prefix.clone());
    m.insert("kkgithub_host".into(), c.kkgithub_host.clone());
    m.insert("segments".into(), c.segments.to_string());
    m.insert("timeout_seconds".into(), c.timeout_seconds.to_string());
    m.insert("classify_enabled".into(), "true".into());
    m.insert("global_limit_bps".into(), "0".into());
    m.insert("bt_enable_dht".into(), "true".into());
    m.insert("bt_enable_upnp".into(), "true".into());
    m.insert("browser_takeover_enabled".into(), "true".into());
    m.insert("browser_takeover_port".into(), "24556".into());
    m.insert("browser_takeover_token".into(), String::new());
    m.insert("max_concurrent".into(), "3".into());
    m.insert("sound_enabled".into(), "true".into());
    m.insert("bt_upload_limit_bps".into(), "0".into());
    m.insert(
        "bt_extra_trackers".into(),
        engine::bt::DEFAULT_EXTRA_TRACKERS.into(),
    );
    m
}

// ────────────────────────── Native Messaging 拉起桩 ──────────────────────────

/// 浏览器按 Native Messaging 宿主启动时的拉起桩（main.rs 在首个参数为
/// `chrome-extension://...` 时调用）。
///
/// 宿主进程由浏览器用管道管理生命周期，界面不能挂在它下面：读掉一条消息后
/// 把真正的界面作为独立进程拉起（不带参数、断开全部标准流），回一条
/// `{"ok":true}` 再退出。软件已在运行时，新进程会被单实例插件拦下并唤起已有窗口。
pub fn run_native_wake_host() {
    use std::io::{Read, Write};
    let mut len_buf = [0u8; 4];
    let _ = std::io::stdin().read_exact(&mut len_buf);
    detach_std_handles();
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    let reply = br#"{"ok":true}"#;
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(&(reply.len() as u32).to_le_bytes());
    let _ = out.write_all(reply);
    let _ = out.flush();
}

/// 把本进程的标准流句柄标成不可继承：否则拉起的界面会继承浏览器的管道写端，
/// 宿主退出后管道仍不关闭，浏览器就一直读不到 EOF。
fn detach_std_handles() {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn SetHandleInformation(hobject: *mut std::ffi::c_void, dwmask: u32, dwflags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    for h in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        if !h.is_null() {
            unsafe {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

// ────────────────────────── headless 冒烟 ──────────────────────────
/// `--headless` 阻塞包装（main.rs 调用；内部起多线程运行时）。
pub fn run_smoke_headless_block(url: String, out: Option<PathBuf>) -> i32 {
    match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt.block_on(run_smoke_headless(url, out)),
        Err(e) => {
            eprintln!("[headless] 运行时创建失败: {e}");
            2
        }
    }
}

/// `--headless <url> [out]`：无界面下载一个 HTTP 资源，退出码报告成败。
/// 内存库 + 下载管理器直连，不复用 GUI 状态。
pub async fn run_smoke_headless(url: String, out: Option<PathBuf>) -> i32 {
    let store = match Store::open_memory().await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[headless] 数据库初始化失败: {e}");
            return 2;
        }
    };
    let manager = TaskManager::new(store.clone(), 2, OnceCell::new());
    let mut rx = manager.subscribe();

    let (dir, name) = match &out {
        Some(p) => (
            p.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from(".")),
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "headless-download.bin".into()),
        ),
        None => {
            let name = url
                .rsplit('/')
                .next()
                .unwrap_or("headless-download.bin")
                .split('?')
                .next()
                .unwrap_or("headless-download.bin")
                .to_string();
            (std::env::temp_dir(), name)
        }
    };

    let id = match manager
        .enqueue(NewTask {
            kind: store::TaskKind::Http,
            name: name.clone(),
            save_dir: dir.to_string_lossy().into_owned(),
            category: String::new(),
            urls: vec![url.clone()],
            segments: Some(core::config::DEFAULT_SEGMENTS as u32),
            limit_bps: None,
            use_clash: false,
        })
        .await
    {
        Ok(id) => id,
        Err(e) => {
            eprintln!("[headless] 建任务失败: {e}");
            return 2;
        }
    };

    println!("[headless] 开始下载: {url}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
    loop {
        if std::time::Instant::now() > deadline {
            eprintln!("[headless] 超时（10 分钟）");
            return 3;
        }
        match tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv()).await {
            Ok(Ok((tid, ev))) if tid == id => match ev {
                engine::TaskEvent::Finished { ok, reason } => {
                    if ok {
                        let t = store.get_task(&id).await.ok().flatten();
                        let size = t.as_ref().map(|t| t.received_bytes).unwrap_or(0);
                        let p = t
                            .as_ref()
                            .map(|t| Path::new(&t.save_dir).join(&t.name))
                            .unwrap_or_default();
                        println!("[headless] 完成: {} 字节 → {}", size, p.display());
                        return 0;
                    }
                    eprintln!("[headless] 失败: {reason}");
                    return 1;
                }
                engine::TaskEvent::Progress(p) => {
                    println!("[headless] {:.1}%  {:.2} MB/s", p.pct, p.speed_bps / 1024.0 / 1024.0);
                }
                engine::TaskEvent::Log(level, msg) => {
                    println!("[headless] [{level:?}] {msg}");
                }
                engine::TaskEvent::BtProgress(_) => {}
                engine::TaskEvent::Status(_) => {}
                engine::TaskEvent::NameResolved(_) => {}
                engine::TaskEvent::RelPathResolved(_) => {}
            },
            Ok(_) => {}
            Err(_) => continue,
        }
    }
}

// ────────────────────────── Tauri 应用装配 ──────────────────────────

/// 把 librqbit 的 tracing 日志落盘到 `logs/torrent-engine.log`。
///
/// BT 的 DHT 引导、tracker announce、peer 握手全部只通过 tracing 输出，
/// 不装订阅器就完全看不到，出了问题只能靠猜（例如 DHT 一直 0 节点）。
/// 注意：tracing 的写入端在启动时打开一次，跨零点后仍写入启动当天的文件。
fn init_engine_trace(data_dir: PathBuf) {
    use tracing_subscriber::{fmt, EnvFilter};

    let path = logs::daily_path(&data_dir, "torrent-engine.log");
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("warn,librqbit=debug,librqbit_dht=debug,librqbit_tracker_comms=debug")
    });
    let _ = fmt()
        .with_env_filter(filter)
        .with_writer(std::sync::Mutex::new(file))
        .with_ansi(false)
        .try_init();
}

/// 把 panic 落盘到 `logs/panic.log`：位置 + 消息 + 回溯。
///
/// release 构建是 windows 子系统，stderr 无处可去，不装这个钩子就完全查不到崩溃原因。
fn install_panic_log(data_dir: PathBuf) {
    std::panic::set_hook(Box::new(move |info| {
        let path = logs::daily_path(&data_dir, "panic.log");
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "unknown".to_string());
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "<非字符串 panic>".to_string());
        let body = format!(
            "{ts} panic at {loc}\n{msg}\n{}\n----\n",
            std::backtrace::Backtrace::force_capture()
        );
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = f.write_all(body.as_bytes());
        }
    }));
}

/// 退出流程已启动：此时窗口关闭请求不再被拦成"隐藏到托盘"。
static EXITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 显示主窗口并隐藏悬浮控件（托盘左键/菜单、悬浮控件点击都走这里）。
pub(crate) fn show_main(app: &tauri::AppHandle) {
    use tauri::Manager;
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
    if let Some(m) = app.get_webview_window("mini") {
        let _ = m.hide();
    }
}

/// 隐藏主窗口，并按设置决定是否弹出悬浮控件。
fn hide_to_tray(app: &tauri::AppHandle) {
    use tauri::Manager;
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
    refresh_mini_widget(app);
}

async fn setting_bool(state: &Arc<AppState>, key: &str, default: bool) -> bool {
    state
        .store
        .get_setting(key)
        .await
        .ok()
        .flatten()
        .and_then(|s| s.parse::<bool>().ok())
        .unwrap_or(default)
}

/// 悬浮控件是否该显示：总开关打开，且（不限制 或 当前有下载中的任务）。
async fn mini_widget_wanted(state: &Arc<AppState>) -> bool {
    if !setting_bool(state, "mini_widget_enabled", true).await {
        return false;
    }
    if !setting_bool(state, "mini_widget_active_only", false).await {
        return true;
    }
    state
        .store
        .list_tasks()
        .await
        .map(|list| {
            list.iter()
                .any(|t| matches!(t.status, store::TaskStatus::Downloading))
        })
        .unwrap_or(false)
}

/// 依据「主窗口是否隐藏 + 设置 + 是否有下载」同步悬浮控件的显隐。
fn refresh_mini_widget(app: &tauri::AppHandle) {
    use tauri::Manager;
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let Some(state) = app.try_state::<Arc<AppState>>() else {
            return;
        };
        let Some(mini) = app.get_webview_window("mini") else {
            return;
        };
        let main_hidden = app
            .get_webview_window("main")
            .and_then(|w| w.is_visible().ok())
            .map(|visible| !visible)
            .unwrap_or(false);
        if main_hidden && mini_widget_wanted(&state).await {
            let _ = mini.show();
        } else {
            let _ = mini.hide();
        }
    });
}

/// 设置变更后立即按新策略刷新悬浮控件。
#[tauri::command]
fn refresh_mini_widget_cmd(app: tauri::AppHandle) {
    refresh_mini_widget(&app);
}

/// 托盘图标与菜单：左键显示主界面，右键菜单含显示/退出（退出是唯一真正退出的入口）。
fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let show_item = MenuItem::with_id(app, "show", "显示主界面", true, None::<&str>)?;
    let exit_item = MenuItem::with_id(app, "exit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &exit_item])?;
    let mut builder = TrayIconBuilder::with_id("vortexdl-tray")
        .tooltip("极涌 VortexDL")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "show" => show_main(app),
            "exit" => {
                EXITING.store(true, std::sync::atomic::Ordering::Relaxed);
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

/// 悬浮控件初始位置：主显示器右下角（避开任务栏高度）。
fn position_mini_window(app: &tauri::App) {
    use tauri::Manager;
    let Some(mini) = app.get_webview_window("mini") else {
        return;
    };
    let Ok(Some(monitor)) = app.primary_monitor() else {
        return;
    };
    let Ok(size) = mini.outer_size() else {
        return;
    };
    let m_size = monitor.size();
    let m_pos = monitor.position();
    let x = m_pos.x + m_size.width as i32 - size.width as i32 - 24;
    let y = m_pos.y + m_size.height as i32 - size.height as i32 - 96;
    let _ = mini.set_position(tauri::PhysicalPosition::new(x, y));
}

/// 悬浮控件被点击：回到主界面。
#[tauri::command]
fn mini_open_main(app: tauri::AppHandle) {
    show_main(&app);
}

/// 悬浮控件展开时面板相对卡片的方向（前端据此决定卡片靠左还是靠右）。
#[derive(Clone, serde::Serialize)]
pub struct MiniAnchor {
    /// "end" = 卡片贴窗口右边（面板向左展开）；"start" = 卡片贴左边（面板向右）
    pub h: &'static str,
    /// "up" = 面板在卡片上方；"down" = 面板在下方
    pub v: &'static str,
}

/// 卡片在屏幕上的固定锚点（展开前的位置），收起时据此还原，避免卡片跳动。
static MINI_CARD_POS: std::sync::Mutex<Option<(i32, i32)>> = std::sync::Mutex::new(None);

/// 悬浮控件展开/收起。
///
/// 面板比卡片大得多，窗口尺寸要跟着变；同时按控件当前位置决定展开方向：
/// 右边放不下就向左展开、下边放不下就向上展开，并夹在显示器范围内。
#[tauri::command]
fn mini_set_expanded(app: tauri::AppHandle, expanded: bool) -> MiniAnchor {
    use tauri::{LogicalSize, Manager};

    let fallback = MiniAnchor { h: "start", v: "down" };
    let Some(mini) = app.get_webview_window("mini") else {
        return fallback;
    };
    let Ok(Some(monitor)) = app.primary_monitor() else {
        return fallback;
    };
    let (Ok(pos), Ok(size)) = (mini.outer_position(), mini.outer_size()) else {
        return fallback;
    };
    let scale = monitor.scale_factor();
    let card_w = (96.0 * scale) as i32;
    let card_h = (72.0 * scale) as i32;
    let exp_w = (404.0 * scale) as i32;
    let exp_h = (424.0 * scale) as i32;
    let m_pos = monitor.position();
    let m_size = monitor.size();
    let right = m_pos.x + m_size.width as i32;
    let bottom = m_pos.y + m_size.height as i32;

    // 展开/收起是程序移动窗口，屏蔽吸附判定
    SNAP_SUPPRESS.store(true, std::sync::atomic::Ordering::Relaxed);
    if expanded {
        // 记录卡片锚点：收起态窗口左上角就是卡片位置
        if let Ok(mut slot) = MINI_CARD_POS.lock() {
            *slot = Some((pos.x, pos.y));
        }
        let h = if pos.x + exp_w > right { "end" } else { "start" };
        let v = if pos.y + exp_h > bottom { "up" } else { "down" };
        let mut x = pos.x;
        if h == "end" {
            x = (pos.x + size.width as i32 - exp_w).max(m_pos.x);
        }
        let mut y = pos.y;
        if v == "up" {
            y = (pos.y + size.height as i32 - exp_h).max(m_pos.y);
        }
        let _ = mini.set_size(LogicalSize::new(404.0, 424.0));
        let _ = mini.set_position(tauri::PhysicalPosition::new(x, y));
        MiniAnchor { h, v }
    } else {
        let _ = mini.set_size(LogicalSize::new(96.0, 72.0));
        // 还原到卡片锚点；若锚点靠近边缘，夹回可见区
        if let Ok(slot) = MINI_CARD_POS.lock() {
            if let Some((cx, cy)) = *slot {
                let x = cx.clamp(m_pos.x, (right - card_w).max(m_pos.x));
                let y = cy.clamp(m_pos.y, (bottom - card_h).max(m_pos.y));
                let _ = mini.set_position(tauri::PhysicalPosition::new(x, y));
            }
        }
        fallback
    }
}

/// 拖拽结束后判定是否吸附到屏幕边缘（迅雷式：贴边只露一条，移上去再展开）。
static SNAP_SUPPRESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// 吸附判定改为轮询窗口位置。
///
/// 拖动走的是系统模态移动循环（startDragging），期间 WindowEvent::Moved 不一定会派发到
/// tao 的事件循环，靠事件会漏判；这里每 300ms 采样一次位置，停稳两拍后判定。
fn spawn_snap_watcher(app: tauri::AppHandle) {
    use std::sync::atomic::Ordering;
    use tauri::Manager;
    tauri::async_runtime::spawn(async move {
        let mut last: Option<(i32, i32)> = None;
        let mut still = 0u32;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let Some(mini) = app.get_webview_window("mini") else {
                continue;
            };
            let Ok(pos) = mini.outer_position() else {
                continue;
            };
            let cur = (pos.x, pos.y);
            // 非拖动态（含启动、展开/收起、已吸附）不参与判定
            if SNAP_SUPPRESS.load(Ordering::Relaxed) {
                last = Some(cur);
                still = 0;
                continue;
            }
            if last == Some(cur) {
                still += 1;
                if still >= 2 {
                    apply_snap(&app);
                    still = 0;
                }
            } else {
                last = Some(cur);
                still = 0;
            }
        }
    });
}

/// 吸附判定日志（拖拽松开后才会写，量很小；排查吸附不生效时用）。
fn snap_log(app: &tauri::AppHandle, msg: &str) {
    use tauri::Manager;
    if let Some(state) = app.try_state::<Arc<AppState>>() {
        crate::logs::append(&state.data_dir, "mini-snap.log", msg);
    }
}

/// 贴边：距离任一屏幕边缘 16px 内就吸附，只留 10px 在屏幕内。
fn apply_snap(app: &tauri::AppHandle) {
    use std::sync::atomic::Ordering;
    use tauri::Manager;
    let Some(mini) = app.get_webview_window("mini") else {
        return;
    };
    let Ok(Some(mon)) = app.primary_monitor() else {
        return;
    };
    let (Ok(pos), Ok(size)) = (mini.outer_position(), mini.outer_size()) else {
        return;
    };
    let m = mon.position();
    let ms = mon.size();
    let right = m.x + ms.width as i32;
    let bottom = m.y + ms.height as i32;
    const THRESHOLD: i32 = 16;
    const SLIVER: i32 = 22;

    let gaps = [
        (pos.x - m.x, 'l'),
        (right - (pos.x + size.width as i32), 'r'),
        (pos.y - m.y, 't'),
        (bottom - (pos.y + size.height as i32), 'b'),
    ];
    let (gap, edge) = gaps.into_iter().min_by_key(|(d, _)| *d).unwrap();
    snap_log(
        app,
        &format!(
            "pos=({},{}) size={}x{} monitor=({},{}) {}x{} gaps=({}, {}, {}, {}) -> edge={edge} gap={gap}",
            pos.x, pos.y, size.width, size.height,
            m.x, m.y, ms.width, ms.height,
            gaps[0].0, gaps[1].0, gaps[2].0, gaps[3].0
        ),
    );
    // 拖过头（窗口部分跑到屏幕外）也要能吸附回来，因此允许一定范围的负值
    if gap > THRESHOLD || gap < -THRESHOLD * 4 {
        return;
    }
    let (x, y) = match edge {
        'l' => (m.x - size.width as i32 + SLIVER, pos.y),
        'r' => (right - SLIVER, pos.y),
        't' => (pos.x, m.y - size.height as i32 + SLIVER),
        _ => (pos.x, bottom - SLIVER),
    };
    // 自己造成的移动不应再次触发吸附判定
    SNAP_SUPPRESS.store(true, Ordering::Relaxed);
    let _ = mini.set_position(tauri::PhysicalPosition::new(x, y));
    // 窗口比圆盘宽（Windows 有最小宽度），圆盘需贴向可见的那一侧
    use tauri::Emitter;
    let side = match edge {
        'l' => "left",
        'r' => "right",
        _ => "",
    };
    let _ = app.emit("mini:snapped", side);
}

/// 鼠标移入贴边状态：把窗口拉回屏幕内完整显示。
#[tauri::command]
fn mini_unsnap(app: tauri::AppHandle) {
    use std::sync::atomic::Ordering;
    use tauri::Manager;
    if !SNAP_SUPPRESS.load(Ordering::Relaxed) {
        return;
    }
    let Some(mini) = app.get_webview_window("mini") else {
        return;
    };
    let Ok(Some(mon)) = app.primary_monitor() else {
        return;
    };
    let (Ok(pos), Ok(size)) = (mini.outer_position(), mini.outer_size()) else {
        return;
    };
    let m = mon.position();
    let ms = mon.size();
    let right = m.x + ms.width as i32;
    let bottom = m.y + ms.height as i32;
    let mut x = pos.x;
    let mut y = pos.y;
    if pos.x < m.x {
        x = m.x + 8;
    } else if pos.x + size.width as i32 > right {
        x = right - size.width as i32 - 8;
    }
    if pos.y < m.y {
        y = m.y + 8;
    } else if pos.y + size.height as i32 > bottom {
        y = bottom - size.height as i32 - 8;
    }
    if x != pos.x || y != pos.y {
        let _ = mini.set_position(tauri::PhysicalPosition::new(x, y));
    }
    use tauri::Emitter;
    let _ = app.emit("mini:snapped", "");
}

/// 用户开始拖动：解除吸附抑制，允许松开后重新判定边缘。
#[tauri::command]
fn mini_drag_started() {
    SNAP_SUPPRESS.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// 悬浮控件里的「新建任务」：打开主界面并让前端弹出新建任务窗口。
#[tauri::command]
fn mini_open_new_task(app: tauri::AppHandle) {
    use tauri::Emitter;
    show_main(&app);
    let _ = app.emit("ui:new-task", ());
}

/// 标题栏最小化按钮：隐藏主窗口并弹出悬浮控件。
///
/// 不做真正的窗口最小化——无边框窗口的最小化按钮由前端自己处理，
/// 走这条显式命令比监听窗口 Resized 判断 is_minimized 更可靠
/// （后者在启动阶段会被窗口创建事件误触发）。
#[tauri::command]
fn hide_main_to_tray(app: tauri::AppHandle) {
    hide_to_tray(&app);
}

/// 悬浮控件的右键菜单（原生菜单，窗口只有 60×60 放不下自绘菜单）。
#[tauri::command]
fn show_mini_menu(app: tauri::AppHandle) -> Result<(), String> {
    use tauri::menu::{ContextMenu, MenuBuilder, MenuItemBuilder};
    use tauri::Manager;

    let mini = app
        .get_webview_window("mini")
        .ok_or_else(|| "悬浮控件窗口不存在".to_string())?;
    // popup 接收底层 Window，从 WebviewWindow 取其 window 句柄
    let window = mini.as_ref().window().clone();
    let open = MenuItemBuilder::with_id("mini-open", "打开主窗口")
        .build(&app)
        .map_err(|e| e.to_string())?;
    let hide = MenuItemBuilder::with_id("mini-hide", "隐藏悬浮小工具")
        .build(&app)
        .map_err(|e| e.to_string())?;
    let exit = MenuItemBuilder::with_id("mini-exit", "退出程序")
        .build(&app)
        .map_err(|e| e.to_string())?;
    let menu = MenuBuilder::new(&app)
        .items(&[&open, &hide, &exit])
        .build()
        .map_err(|e| e.to_string())?;
    menu.popup(window).map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            // 第二实例启动时唤起已有窗口（可能正处于托盘隐藏态，需先 show）
            show_main(app);
        }))
        .on_window_event(|window, event| {
            use tauri::Manager;
            if window.label() != "main" {
                return;
            }
            match event {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    if EXITING.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    // 关闭按钮 = 最小化到托盘；真正退出走托盘菜单
                    api.prevent_close();
                    hide_to_tray(window.app_handle());
                }
                _ => {}
            }
        })
        .on_menu_event(|app, event| {
            use tauri::Manager;
            match event.id().as_ref() {
                "mini-open" => show_main(app),
                "mini-hide" => {
                    if let Some(m) = app.get_webview_window("mini") {
                        let _ = m.hide();
                    }
                }
                "mini-exit" => {
                    EXITING.store(true, std::sync::atomic::Ordering::Relaxed);
                    app.exit(0);
                }
                _ => {}
            }
        })
        .setup(|app| {
            use tauri::Manager;
            let dir = app.path().app_data_dir()?;
            // release 版是 windows 子系统、没有控制台，panic 会被静默丢弃，
            // 表现为界面突然消失且日志无任何记录。先装上落盘钩子再初始化状态。
            install_panic_log(dir.clone());
            init_engine_trace(dir.clone());
            setup_tray(app)?;
            position_mini_window(app);
            spawn_snap_watcher(app.handle().clone());
            // 显式归一化启动状态：无论进程以何种方式拉起，主窗口都应是显示且未最小化，
            // 悬浮控件保持隐藏
            show_main(app.handle());
            let state = tauri::async_runtime::block_on(AppState::open(&dir))
                .map_err(|e| anyhow::anyhow!("应用状态初始化失败: {e}"))?;
            app.manage(state.clone());
            // 下载状态迁移时同步悬浮控件显隐（只关心状态事件，Progress 太频繁）
            let mut mini_events = state.manager.subscribe();
            let mini_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                while let Ok((_id, ev)) = mini_events.recv().await {
                    if matches!(
                        ev,
                        crate::engine::downloader::TaskEvent::Status(_)
                            | crate::engine::downloader::TaskEvent::Finished { .. }
                    ) {
                        refresh_mini_widget(&mini_handle);
                    }
                }
            });
            // 浏览器接管监听（127.0.0.1，端口走设置，默认 24556）
            engine::takeover::register_wake_protocol();
            let app_handle_for_takeover = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let port = engine::takeover::takeover_port(&state).await;
                let handle = app_handle_for_takeover.clone();
                if let Err(e) =
                    engine::takeover::run_listener(state.clone(), port, handle.clone()).await
                {
                    eprintln!("[takeover] 监听启动失败: {e}");
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_tasks,
            commands::create_http_task,
            commands::create_bt_task,
            commands::update_task,
            commands::restart_task,
            commands::pause_task,
            commands::resume_task,
            commands::cancel_task,
            commands::remove_task,
            commands::open_task_dir,
            commands::open_task_file,
            commands::check_missing_files,
            commands::probe_torrent_name,
            commands::task_detail_extra,
            mini_open_main,
            hide_main_to_tray,
            mini_set_expanded,
            mini_open_new_task,
            mini_unsnap,
            mini_drag_started,
            show_mini_menu,
            refresh_mini_widget_cmd,
            commands::get_settings,
            commands::set_setting,
            commands::import_v2_config,
            commands::subscribe_events,
            commands::detect_clash_port,
            commands::test_clash_proxy,
            commands::measure_channels,
            commands::set_max_parallel,
            commands::set_global_download_limit,
            commands::set_bt_upload_limit,
            commands::probe_url,
            commands::append_log_lines,
            commands::read_log_tail,
            commands::save_text_file,
            commands::resolve_takeover,
            commands::takeover_ui_ready,
            commands::install_browser_extension,
            commands::open_browser_extension_dir,
        ])
        .run(tauri::generate_context!())
        .expect("VortexDL 启动失败");
}
