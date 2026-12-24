//! Tauri IPC 命令集（阶段 C8）。
//! 独立子模块：规避 crate 根部命令宏命名空间冲突（tauri 已知行为）。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tauri::State;

use crate::store::{NewTask, TaskKind};
use crate::{store, AppState};

#[tauri::command]
pub async fn list_tasks(state: State<'_, Arc<AppState>>) -> Result<Vec<store::TaskRecord>, String> {
    state.store.list_tasks().await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn create_http_task(
    state: State<'_, Arc<AppState>>,
    urls: Vec<String>,
    name: String,
    save_dir: String,
    segments: Option<u32>,
    limit_bps: Option<u64>,
    use_clash: Option<bool>,
) -> Result<String, String> {
    if urls.is_empty() {
        return Err("至少需要一个下载地址".into());
    }
    let segments = segments.unwrap_or(crate::core::config::DEFAULT_SEGMENTS as u32);
    let use_clash = use_clash.unwrap_or(false);
    let id = state
        .manager
        .enqueue(NewTask {
            kind: TaskKind::Http,
            name: name.clone(),
            save_dir: save_dir.clone(),
            category: String::new(),
            urls: urls.clone(),
            segments: Some(segments),
            limit_bps,
            use_clash,
        })
        .await
        .map_err(|e| e.to_string())?;
    crate::logs::append_engine(
        &state.data_dir,
        "info",
        &format!(
            "新建 HTTP 任务: {name} | 目录={save_dir} | 分块={segments} | Clash={use_clash} | 源数={} | url={}",
            urls.len(),
            urls.first().map(String::as_str).unwrap_or(""),
        ),
    );
    Ok(id)
}

#[tauri::command]
pub async fn create_bt_task(
    state: State<'_, Arc<AppState>>,
    source: String,
    save_dir: String,
) -> Result<String, String> {
    if source.is_empty() {
        return Err("磁力/种子源不能为空".into());
    }
    // 触发 BT 会话初始化（失败提前报错，而不是挂起任务后才失败）
    state.bt_engine().await?;
    state
        .manager
        .enqueue(NewTask {
            kind: TaskKind::Bt,
            name: source
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or("BT 任务")
                .trim_start_matches("magnet:")
                .to_string(),
            save_dir,
            category: String::new(),
            urls: vec![source],
            segments: None,
            limit_bps: None,
            use_clash: false,
        })
        .await
        .map_err(|e| e.to_string())
}

/// 重新下载：取消当前传输 → 清除断点残留（part/sidecar，保留已完成的最终文件）→
/// 进度归零 → 重新入队下载。任务 id 与创建时间保持不变。
#[tauri::command]
pub async fn restart_task(state: State<'_, Arc<AppState>>, id: String) -> Result<(), String> {
    let record = state
        .store
        .get_task(&id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "任务不存在".to_string())?;
    // 运行中先取消并等待引擎退出（避免与旧任务的写盘竞争）
    state.manager.cancel(&id).await;
    for _ in 0..100 {
        let t = state.store.get_task(&id).await.map_err(|e| e.to_string())?;
        let settled = t
            .as_ref()
            .is_none_or(|t| !matches!(t.status, store::TaskStatus::Downloading));
        if settled {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // HTTP：清分段残留，从零开始；BT 交由 librqbit 重新校验已有文件
    if record.kind == store::TaskKind::Http {
        clear_resume_artifacts(Path::new(&record.save_dir), &record.name);
    }
    state
        .store
        .reset_task_progress(&id)
        .await
        .map_err(|e| e.to_string())?;
    state.manager.resume(&id).await;
    Ok(())
}

/// 仅清理断点残留（{name}.part* / .vdl.json / .ghdl.json），不动已下载的最终文件。
fn clear_resume_artifacts(save_dir: &Path, name: &str) {
    let dir = Path::new(save_dir);
    let prefix_part = format!("{name}.part");
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let n = file_name.to_string_lossy();
            if n.starts_with(&prefix_part)
                || n == format!("{name}.vdl.json")
                || n == format!("{name}.ghdl.json")
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// 一条加速通道的测速结果。
#[derive(serde::Serialize)]
pub struct ChannelLatency {
    pub id: String,
    /// 延迟毫秒；None = 通道不可用
    pub latency_ms: Option<u32>,
}

/// 并发测量全部 GitHub 加速通道（clash / ghproxy / kkgithub / moeyy / direct）。
/// 阻塞式探测放入线程池并行执行，不卡 UI。
#[tauri::command]
pub async fn measure_channels(state: State<'_, Arc<AppState>>) -> Result<Vec<ChannelLatency>, String> {
    let port = state
        .store
        .get_setting("proxy_port")
        .await
        .map_err(|e| e.to_string())?
        .and_then(|s| s.parse::<u16>().ok());
    let ghproxy = state
        .store
        .get_setting("ghproxy_prefix")
        .await
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| crate::core::config::DEFAULT_GHPROXY_PREFIX.into());
    let kkgithub = state
        .store
        .get_setting("kkgithub_host")
        .await
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| crate::core::config::DEFAULT_KKGITHUB_HOST.into());
    let mut handles = Vec::new();
    for c in crate::core::engines::CHANNELS.iter() {
        let (id, ghproxy, kkgithub) = (c.id, ghproxy.clone(), kkgithub.clone());
        handles.push(tokio::task::spawn_blocking(move || {
            crate::core::engines::measure_latency(id, port, &ghproxy, &kkgithub)
        }));
    }
    let mut out = Vec::with_capacity(handles.len());
    for (c, h) in crate::core::engines::CHANNELS.iter().zip(handles) {
        let latency_ms = match h.await {
            Ok(v) => v,
            Err(_) => None,
        };
        out.push(ChannelLatency {
            id: c.id.to_string(),
            latency_ms,
        });
    }
    Ok(out)
}

/// 设置同时下载任务数上限（≥1）：落库 + 运行时生效，调大后排队任务自动补位。
#[tauri::command]
pub async fn set_max_parallel(
    state: State<'_, Arc<AppState>>,
    value: u32,
) -> Result<u32, String> {
    let n = value.max(1) as usize;
    state
        .store
        .set_setting("max_concurrent", &n.to_string())
        .await
        .map_err(|e| e.to_string())?;
    state.manager.set_max_parallel(n);
    Ok(n as u32)
}

/// 全局下载限速（B/s，0 = 不限）：落库，并**立即生效**于所有在传任务——
/// HTTP 任务共享的限速器与 BT 会话的下载限速同步调整（乌龟限速开关同样走这里）。
#[tauri::command]
pub async fn set_global_download_limit(state: State<'_, Arc<AppState>>, bps: u64) -> Result<(), String> {
    state
        .store
        .set_setting("global_limit_bps", &bps.to_string())
        .await
        .map_err(|e| e.to_string())?;
    state.manager.set_global_download_limit(bps);
    if let Some(engine) = state.bt.get() {
        engine.set_download_limit(bps.min(u32::MAX as u64) as u32);
    }
    Ok(())
}

/// BT 上传限速（B/s，0 = 不限）：落库；BT 会话已创建则即时生效。
#[tauri::command]
pub async fn set_bt_upload_limit(state: State<'_, Arc<AppState>>, bps: u64) -> Result<(), String> {
    let bps = bps.min(u32::MAX as u64) as u32;
    state
        .store
        .set_setting("bt_upload_limit_bps", &bps.to_string())
        .await
        .map_err(|e| e.to_string())?;
    if let Some(engine) = state.bt.get() {
        engine.set_upload_limit(bps);
    }
    Ok(())
}

/// 编辑任务（HTTP）：更新名称/保存目录/线程数/Clash 通道/单任务限速。
/// 运行中的任务会先取消，字段落库后按需自动续传（part 断点保留，改名/改目录/改线程数将重新开始）。
#[tauri::command]
pub async fn update_task(
    state: State<'_, Arc<AppState>>,
    id: String,
    name: String,
    save_dir: String,
    segments: Option<u32>,
    use_clash: bool,
    limit_bps: Option<u64>,
) -> Result<(), String> {
    let record = state
        .store
        .get_task(&id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "任务不存在".to_string())?;
    if record.kind == store::TaskKind::Bt {
        return Err("BT 任务不支持编辑".into());
    }
    let name = name.trim();
    if name.is_empty() {
        return Err("文件名不能为空".into());
    }
    if save_dir.trim().is_empty() {
        return Err("保存目录不能为空".into());
    }
    let was_active = matches!(record.status, store::TaskStatus::Downloading);
    if was_active {
        state.manager.cancel(&id).await;
        for _ in 0..100 {
            let t = state.store.get_task(&id).await.map_err(|e| e.to_string())?;
            let settled = t
                .as_ref()
                .is_none_or(|t| !matches!(t.status, store::TaskStatus::Downloading));
            if settled {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
    state
        .store
        .update_task_fields(
            &id,
            name,
            save_dir.trim(),
            segments.map(|s| s as i64),
            use_clash,
            // 0 = 不限速（引擎按 >0 过滤）；None = 不修改该字段
            limit_bps.map(|v| v as i64),
        )
        .await
        .map_err(|e| e.to_string())?;
    // 编辑前在下载的：用新参数自动续传（resume 冷恢复路径会重新入队）
    if was_active {
        state.manager.resume(&id).await;
    }
    Ok(())
}

#[tauri::command]
pub async fn pause_task(state: State<'_, Arc<AppState>>, id: String) -> Result<(), String> {
    state.manager.pause(&id).await;
    Ok(())
}

#[tauri::command]
pub async fn resume_task(state: State<'_, Arc<AppState>>, id: String) -> Result<(), String> {
    state.manager.resume(&id).await;
    Ok(())
}

#[tauri::command]
pub async fn cancel_task(state: State<'_, Arc<AppState>>, id: String) -> Result<(), String> {
    state.manager.cancel(&id).await;
    Ok(())
}

#[tauri::command]
pub async fn remove_task(
    state: State<'_, Arc<AppState>>,
    id: String,
    delete_files: Option<bool>,
) -> Result<(), String> {
    // 运行中先取消；轮询等待引擎退出后再删行，避免竞态
    state.manager.cancel(&id).await;
    for _ in 0..100 {
        let t = state.store.get_task(&id).await.map_err(|e| e.to_string())?;
        let settled = t
            .as_ref()
            .is_none_or(|t| !matches!(t.status, store::TaskStatus::Downloading));
        if settled {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // 可选：删除已下载的源文件与分段残留（BT 任务的目录结构不同，仅删记录）
    if delete_files.unwrap_or(false) {
        if let Some(t) = state.store.get_task(&id).await.map_err(|e| e.to_string())? {
            if t.kind == store::TaskKind::Http {
                delete_task_artifacts(Path::new(&t.save_dir), &t.name);
            }
        }
    }
    state.store.delete_task(&id).await.map_err(|e| e.to_string())?;
    // BT 任务：把种子从会话摘掉（仅在会话已存在时处理，不为删除任务专门拉起会话）
    if let Some(engine) = state.manager.bt_engine_ready() {
        engine.remove(&id, false).await;
    }
    Ok(())
}

/// 删除任务的落地文件与分段残留（{name}.part* / .vdl.json / .ghdl.json）。
fn delete_task_artifacts(save_dir: &Path, name: &str) {
    let dir = Path::new(save_dir);
    let _ = std::fs::remove_file(dir.join(name));
    let prefix_part = format!("{name}.part");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let n = file_name.to_string_lossy();
        if n.starts_with(&prefix_part)
            || n == format!("{name}.vdl.json")
            || n == format!("{name}.ghdl.json")
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 任务详情面板的附加数据：镜像源、BT 文件列表、BT peer 列表。
#[derive(serde::Serialize)]
pub struct TaskDetailExtra {
    pub sources: Vec<String>,
    pub files: Vec<crate::engine::bt::BtFileRow>,
    pub peers: Vec<crate::engine::bt::BtPeerRow>,
}

/// 查询任务详情附加数据（只读，不会创建 BT 会话）。
///
/// 逐文件进度与逐 peer 统计都来自 librqbit；任务未启动过或引擎未创建时返回空列表。
#[tauri::command]
pub async fn task_detail_extra(
    state: State<'_, Arc<AppState>>,
    id: String,
) -> Result<TaskDetailExtra, String> {
    let sources = state
        .store
        .sources_of(&id)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|s| s.url)
        .collect::<Vec<_>>();
    let is_bt = matches!(
        state.store.get_task(&id).await.map_err(|e| e.to_string())?,
        Some(t) if matches!(t.kind, TaskKind::Bt)
    );
    let (mut files, peers) = if is_bt {
        state
            .manager
            .bt_engine_ready()
            .and_then(|e| e.task_snapshot(&id))
            .unwrap_or_default()
    } else {
        (Vec::new(), Vec::new())
    };
    // 引擎还没起来（任务未启动过）时，直接解析本地种子文件拿文件清单，
    // 这样详情面板在启动前也能看到要下哪些文件。
    if is_bt && files.is_empty() {
        if let Some(src) = sources.iter().find(|s| !s.starts_with("magnet:")) {
            if let Ok(bytes) = std::fs::read(src) {
                if let Ok(meta) = librqbit::torrent_from_bytes(&bytes) {
                    if let Ok(info) = meta.info.data.validate() {
                        files = info
                            .iter_file_details()
                            .map(|d| crate::engine::bt::BtFileRow {
                                name: d.filename.to_string(),
                                length: d.len,
                                downloaded: 0,
                            })
                            .collect();
                    }
                }
            }
        }
    }
    Ok(TaskDetailExtra {
        sources,
        files,
        peers,
    })
}

/// 读取本地 .torrent 文件的真实名称（种子元数据里的 info.name）。
///
/// 供「新建任务」在用户选中种子文件后预填重命名框——种子文件名往往是
/// `xxx [rutracker-69].torrent` 这类站点标记，真正的名字在元数据里。
#[tauri::command]
pub async fn probe_torrent_name(path: String) -> Result<String, String> {
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|e| format!("读取种子文件失败: {e}"))?;
    let meta = librqbit::torrent_from_bytes(&bytes).map_err(|e| format!("解析种子失败: {e}"))?;
    meta.info
        .data
        .name
        .and_then(|b| std::str::from_utf8(b.0).ok().map(str::to_string))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "种子里没有名称信息".to_string())
}

/// 从任务的 .torrent 源文件反推落盘相对路径（引擎句柄已不在内存时的兜底），成功则回写库。
///
/// 磁力链接没有本地种子文件，返回 None 由调用方回退到任务名。
async fn derive_bt_rel_path(store: &store::Store, id: &str) -> Option<String> {
    let source = store.sources_of(id).await.ok()?.first()?.url.clone();
    let bytes = tokio::fs::read(&source).await.ok()?;
    let rel = crate::engine::bt::rel_path_from_torrent(&bytes)?;
    let _ = store.set_rel_path(id, &rel).await;
    Some(rel)
}

/// 任务落盘路径：优先用引擎记录的 rel_path；BT 任务缺失时从种子文件反推。
///
/// HTTP 任务的落盘名恒等于任务名；BT 任务的落盘名来自种子内部，与显示名无关。
async fn payload_path(store: &store::Store, t: &store::TaskRecord) -> PathBuf {
    let rel = match &t.rel_path {
        Some(rel) => rel.clone(),
        None if matches!(t.kind, store::TaskKind::Bt) => {
            derive_bt_rel_path(store, &t.id).await.unwrap_or_else(|| t.name.clone())
        }
        None => t.name.clone(),
    };
    Path::new(&t.save_dir).join(rel)
}

/// 启动时校验：已完成任务的落地文件是否还在，返回已缺失的任务 id。
///
/// 文件可能被用户手工删除/移动，列表需要能标出来，否则「打开文件」只有点下去才知道。
#[tauri::command]
pub async fn check_missing_files(state: State<'_, Arc<AppState>>) -> Result<Vec<String>, String> {
    let tasks = state.store.list_tasks().await.map_err(|e| e.to_string())?;
    let mut missing = Vec::new();
    for t in tasks
        .into_iter()
        .filter(|t| matches!(t.status, store::TaskStatus::Completed))
    {
        if !payload_path(&state.store, &t).await.exists() {
            missing.push(t.id);
        }
    }
    Ok(missing)
}

/// 用系统默认程序打开任务文件；文件不存在时返回错误（前端回退打开目录）。
#[tauri::command]
pub async fn open_task_file(state: State<'_, Arc<AppState>>, id: String) -> Result<(), String> {
    let t = state
        .store
        .get_task(&id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "任务不存在".to_string())?;
    let path = payload_path(&state.store, &t).await;
    if !path.is_file() {
        return Err("文件不存在（尚未下载完成，或已被删除/移动）".into());
    }
    #[cfg(windows)]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", &path.to_string_lossy()])
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    Err("仅支持 Windows".into())
}

#[tauri::command]
pub async fn open_task_dir(state: State<'_, Arc<AppState>>, id: String) -> Result<(), String> {
    let t = state
        .store
        .get_task(&id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "任务不存在".to_string())?;
    let dir = payload_path(&state.store, &t).await;
    let dir = if dir.is_file() {
        dir.parent().map(Path::to_path_buf).unwrap_or(dir)
    } else {
        dir
    };
    #[cfg(windows)]
    std::process::Command::new("explorer")
        .arg(&dir)
        .spawn()
        .map_err(|e| e.to_string())?;
    #[cfg(not(windows))]
    {
        let _ = dir;
    }
    Ok(())
}

#[tauri::command]
pub async fn get_settings(
    state: State<'_, Arc<AppState>>,
) -> Result<std::collections::HashMap<String, String>, String> {
    // 默认值打底 + 已存储覆盖（前端可直接渲染全部设置项）
    let mut out = crate::default_settings();
    for (k, v) in state.store.list_settings().await.map_err(|e| e.to_string())? {
        out.insert(k, v);
    }
    Ok(out)
}

#[tauri::command]
pub async fn set_setting(
    state: State<'_, Arc<AppState>>,
    key: String,
    value: String,
) -> Result<(), String> {
    state
        .store
        .set_setting(&key, &value)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn import_v2_config(
    state: State<'_, Arc<AppState>>,
    path: String,
) -> Result<usize, String> {
    let cfg = store::import_read_config(Path::new(&path)).map_err(|e| e.to_string())?;
    store::migrate_v2_config(&state.store, &cfg)
        .await
        .map_err(|e| e.to_string())
}

/// 订阅任务事件流（引擎 Log/Progress/BtProgress/Finished）。
/// 每次调用注册一个前端接收通道；多次调用产生多份独立流。
#[tauri::command]
pub async fn subscribe_events(
    state: State<'_, Arc<AppState>>,
    on_event: tauri::ipc::Channel<(String, crate::engine::TaskEvent)>,
) -> Result<(), String> {
    let mut rx = state.manager.subscribe();
    tauri::async_runtime::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if on_event.send(ev).is_err() {
                break; // 前端通道已关闭
            }
        }
    });
    Ok(())
}

/// Clash 链路测试结果：区分「TCP 端口不通」与「端口通但经代理的测试请求失败」。
#[derive(serde::Serialize)]
pub struct ClashTestResult {
    pub ok: bool,
    pub latency_ms: Option<u32>,
    /// TCP 端口是否可达（true + ok=false = 端口通但经代理的请求失败，多为节点/网络波动）
    pub tcp_open: bool,
}

/// 自动检测 Clash 端口（注册表系统代理优先 + 常见端口扫描，v2 同款算法）。
/// 同步命令在线程池执行，不阻塞主线程。
#[tauri::command]
pub fn detect_clash_port() -> Option<u16> {
    crate::core::proxy::detect_clash().map(|(port, _)| port)
}

/// 经指定端口实测 Clash 链路。
#[tauri::command]
pub fn test_clash_proxy(port: u16) -> ClashTestResult {
    if !crate::core::proxy::port_open(port, "127.0.0.1") {
        return ClashTestResult { ok: false, latency_ms: None, tcp_open: false };
    }
    match crate::core::proxy::ping_proxy(port, "127.0.0.1") {
        Some(ms) => ClashTestResult { ok: true, latency_ms: Some(ms), tcp_open: true },
        None => ClashTestResult { ok: false, latency_ms: None, tcp_open: true },
    }
}

/// 未使用的辅助占位：保持 save_path 语义集中（headless 也用它）。
#[allow(dead_code)]
pub(crate) fn save_path_of(save_dir: &str, name: &str) -> PathBuf {
    Path::new(save_dir).join(name)
}

// ────────────────────────── URL 探测与日志持久化 ──────────────────────────

/// 新建任务前探测资源元数据（预估大小 + 服务端建议文件名）；不可达/404 返回 null。
/// `use_clash = true` 时经 Clash 端口探测（对齐任务创建时的真实链路）。
#[tauri::command]
pub async fn probe_url(
    state: State<'_, Arc<AppState>>,
    url: String,
    use_clash: Option<bool>,
) -> Result<Option<crate::engine::downloader::UrlMeta>, String> {
    let port = state
        .store
        .get_setting("proxy_port")
        .await
        .map_err(|e| e.to_string())?
        .and_then(|s| s.parse::<u16>().ok());
    let proxy = match (use_clash, port) {
        (Some(true), Some(p)) => Some(format!("http://127.0.0.1:{p}")),
        _ => None,
    };
    Ok(crate::engine::downloader::probe_url_meta(&url, proxy.as_deref(), 8).await)
}

/// 当日日志文件路径（`logs/YYYY-MM-DD/engine.log`）。
fn log_file_path(state: &AppState) -> PathBuf {
    crate::logs::daily_path(&state.data_dir, "engine.log")
}

/// 追加日志行（前端日志缓冲批量落盘；崩溃/重启后可读回）。
/// 行格式由前端组装：`时间戳\t级别\t消息`。
#[tauri::command]
pub async fn append_log_lines(
    state: State<'_, Arc<AppState>>,
    lines: Vec<String>,
) -> Result<(), String> {
    if lines.is_empty() {
        return Ok(());
    }
    let path = log_file_path(&state);
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| e.to_string())?;
        for line in &lines {
            writeln!(f, "{line}").map_err(|e| e.to_string())?;
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 读回日志尾部（旧→新，最多 `max_lines` 行）；文件不存在返回空。
/// 只读文件尾部 256KB，避免长期运行后大文件全量加载。
#[tauri::command]
pub async fn read_log_tail(
    state: State<'_, Arc<AppState>>,
    max_lines: Option<usize>,
) -> Result<Vec<String>, String> {
    // 当天没有日志时回退到最近一天，跨零点后仍能看到上一段记录
    let today = log_file_path(&state);
    let path = if today.exists() {
        today
    } else {
        crate::logs::latest_dir(&state.data_dir)
            .map(|d| d.join("engine.log"))
            .unwrap_or(today)
    };
    let max_lines = max_lines.unwrap_or(500).min(5000);
    tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
        use std::io::{Read, Seek, SeekFrom};
        if !path.exists() {
            return Ok(Vec::new());
        }
        let mut f = std::fs::File::open(&path).map_err(|e| e.to_string())?;
        let len = f.metadata().map_err(|e| e.to_string())?.len();
        let start = len.saturating_sub(256 * 1024);
        f.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
        let mut text = String::new();
        f.read_to_string(&mut text).map_err(|e| e.to_string())?;
        let mut lines: Vec<&str> = text.lines().collect();
        if start > 0 && !lines.is_empty() {
            // 截断起点落在行中间：丢弃首个残行
            lines.remove(0);
        }
        let skip = lines.len().saturating_sub(max_lines);
        Ok(lines.into_iter().skip(skip).map(str::to_string).collect())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 导出文本到用户选择的路径（日志导出用）。
#[tauri::command]
pub async fn save_text_file(path: String, content: String) -> Result<(), String> {
    tokio::fs::write(&path, content).await.map_err(|e| e.to_string())
}

/// 用户在「新建任务」里对浏览器接管做了决定：takeover 由 帆船 Sailboat 接管，
/// browser 交还浏览器下载，cancel 两边都不下（扩展据此取消或恢复浏览器那份）。
#[tauri::command]
pub fn resolve_takeover(id: String, decision: String) {
    crate::engine::takeover::resolve(&id, &decision);
}

/// 前端已注册接管事件监听：取回冷启动期间积压的接管请求（此后新请求直接推送）。
#[tauri::command]
pub fn takeover_ui_ready() -> Vec<serde_json::Value> {
    crate::engine::takeover::ui_ready()
}

/// 一键安装浏览器插件：释放内嵌扩展到固定目录、预登记唤醒宿主并打开浏览器扩展管理页。
#[tauri::command]
pub async fn install_browser_extension(
    state: State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, String> {
    let (dir, opened) = crate::engine::takeover::install_extension(&state).await?;
    Ok(serde_json::json!({ "dir": dir, "opened": opened }))
}

/// 在资源管理器中打开已释放的插件目录（供「加载已解压的扩展」选取）。
#[tauri::command]
pub async fn open_browser_extension_dir(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let dir = crate::engine::takeover::extension_dir(&state.data_dir);
    if !dir.is_dir() {
        return Err("插件尚未安装，请先点击「安装浏览器插件」".into());
    }
    #[cfg(windows)]
    std::process::Command::new("explorer")
        .arg(&dir)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}
