//! BT 引擎封装（librqbit）：磁力/.torrent 任务接入统一任务模型。
//!
//! - 应用级共享一个 [`BtEngine`]（一个监听端口、一份 DHT 状态），多任务并存
//! - 进度经 [`TaskEvent::BtProgress`] 上报：↓/↑ 速率、DHT 节点数、百分比
//! - 默认完成即停做种（`session.pause` 停止上传）；分享比例上限留给设置层
//! - 暂停/取消：`ctrl` 状态映射到 session.pause/unpause

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use librqbit::{AddTorrent, AddTorrentOptions, ListenerOptions, Session, SessionOptions};
use tokio::sync::mpsc;

use crate::engine::downloader::{LogLevel, TaskControl, TaskEvent, TaskFail};

/// 内置公共 tracker（只列 HTTPS）。
///
/// 选型依据：`.torrent` 自带的 announce 常常不可用（如 rutracker 无 passkey 时服务端直接
/// 断开连接），而磁力链接的 `tr=` 参数普遍是 UDP tracker——代理/节点环境通常会丢弃 BT 的
/// UDP 报文。HTTPS announce 走 443，与网页流量同路径，实测在 Clash TUN + 节点下可达，
/// 且能返回真实 peer 列表。逐条以同一 info_hash 实测（2026-12）：均返回合法 bencode。
pub const DEFAULT_EXTRA_TRACKERS: &str = concat!(
    "https://1337.abcvg.info/announce\n",
    "https://tracker.aburaya.live/announce\n",
    "https://track3r.site/announce\n",
    "https://t1.hloli.org/announce\n",
    "https://tracker.nekomi.cn/announce\n",
    "https://004430.xyz/announce\n",
    "https://tr.nyacat.pw/announce\n",
    "https://tracker.foreverpirates.co/announce\n",
    "https://t.213891.xyz/announce",
);

/// 解析 tracker 设置文本：换行/逗号/空白分隔，保留 URL 原样。
pub fn parse_trackers(raw: &str) -> Vec<String> {
    raw.split(|c: char| c == '\n' || c == '\r' || c == ',' || c.is_whitespace())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// 从种子文件列表推导落盘相对路径：单文件 = 文件名，多文件 = 顶层目录名。
///
/// librqbit 把 output_folder（本应用恒为任务 save_dir）与种子内部路径直接拼接，
/// 所以这个相对路径才是磁盘上的真实位置——它通常不等于种子的显示名，
/// 存在性检测和「打开文件/目录」必须用它，否则已完成的任务会被误标为文件缺失。
fn rel_path_from_names(names: &[String]) -> Option<String> {
    let first = names.first()?;
    if names.len() == 1 {
        return Some(first.clone());
    }
    match std::path::Path::new(first).components().next() {
        Some(c) => Some(c.as_os_str().to_string_lossy().into_owned()),
        None => Some(first.clone()),
    }
}

/// 已加载句柄的落盘相对路径（元数据未就绪时为 None）。
fn rel_path_of(handle: &librqbit::ManagedTorrent) -> Option<String> {
    let meta = handle.metadata.load();
    let meta = meta.as_ref()?;
    let names: Vec<String> = meta
        .info
        .iter_file_details()
        .map(|d| d.filename.to_string())
        .collect();
    rel_path_from_names(&names)
}

/// 从 .torrent 字节推导落盘相对路径（应用重启后句柄不在内存时，供检测自愈用）。
pub fn rel_path_from_torrent(bytes: &[u8]) -> Option<String> {
    let meta = librqbit::torrent_from_bytes(bytes).ok()?;
    let info = meta.info.data.validate().ok()?;
    let names: Vec<String> = info.iter_file_details().map(|d| d.filename.to_string()).collect();
    rel_path_from_names(&names)
}

/// BT 任务输入。
pub struct BtSpec {
    /// 任务 id（用于把 librqbit 句柄与任务关联，供详情面板查询文件/peer）
    pub task_id: String,
    /// 磁力链接或 .torrent 文件路径
    pub source: String,
    pub save_dir: String,
    /// 注入的初始 peer（测试直连；生产走 DHT/Tracker）
    pub initial_peers: Vec<SocketAddr>,
    /// 追加到该任务的公共 tracker（与种子自带 announce 并存）
    pub extra_trackers: Vec<String>,
}

/// 详情面板：单个文件的名称/大小/已下载字节。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BtFileRow {
    pub name: String,
    pub length: u64,
    pub downloaded: u64,
}

/// 详情面板：单个 peer 的地址/客户端/连接方式/累计流量。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BtPeerRow {
    pub addr: String,
    pub client: Option<String>,
    pub state: String,
    pub kind: Option<String>,
    pub fetched: u64,
    pub uploaded: u64,
}

/// BT 进度快照（500ms 节流）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BtProgress {
    pub downloaded: u64,
    pub total: u64,
    pub down_bps: u64,
    pub up_bps: u64,
    pub pct: f64,
    /// DHT 路由表节点数（DHT 未启用 = 0）
    pub dht_nodes: u32,
    /// IPv6 DHT 路由表节点数
    pub dht_nodes_v6: u32,
    /// 已建立连接的 peer 数
    pub peers_live: u32,
    /// 正在连接中的 peer 数
    pub peers_connecting: u32,
    /// 已排队待连的 peer 数
    pub peers_queued: u32,
    /// 见过的 peer 总数（来自 tracker/DHT/PEX）
    pub peers_seen: u32,
    /// 已连接的做种 peer 数
    pub peers_seeders: u32,
    /// 连接失败（dead）的累计次数
    pub peers_dead: u32,
    /// 已上传字节
    pub uploaded: u64,
    /// 剩余时间（秒；无估算时为 None）
    pub eta_secs: Option<u64>,
    /// 引擎自身的错误描述（正常为 None）
    pub engine_error: Option<String>,
}

/// BT 会话封装（应用级共享）。
pub struct BtEngine {
    session: Arc<Session>,
    /// 任务 id → librqbit 句柄。详情面板据此取逐文件进度与逐 peer 统计；
    /// 任务移除后条目会失效，取用时以 None 处理即可。
    handles: std::sync::Mutex<std::collections::HashMap<String, Arc<librqbit::ManagedTorrent>>>,
}

impl BtEngine {
    /// 创建 BT 会话。
    ///
    /// `listen_port = None` 时由 librqbit 使用默认（随机端口）；
    /// `enable_upnp` 控制 UPnP 端口映射尝试。
    pub async fn new(
        default_dir: PathBuf,
        listen_port: Option<u16>,
        enable_dht: bool,
        enable_upnp: bool,
    ) -> anyhow::Result<Arc<Self>> {
        let opts = SessionOptions {
            dht: if enable_dht {
                Some(librqbit::DhtSessionConfig::default())
            } else {
                None
            },
            listen: Some(ListenerOptions {
                listen_addr: format!("0.0.0.0:{}", listen_port.unwrap_or(0))
                    .parse()
                    .map_err(|e| anyhow::anyhow!("BT 监听地址解析失败: {e}"))?,
                enable_upnp_port_forwarding: enable_upnp,
                ..Default::default()
            }),
            ..Default::default()
        };
        let session = Session::new_with_opts(default_dir, opts).await?;
        Ok(Arc::new(Self {
            session,
            handles: std::sync::Mutex::new(std::collections::HashMap::new()),
        }))
    }

    /// 会话级上传限速（B/s；0 = 不限）。运行时即时生效，作用于全部 BT 任务的上传通道。
    pub fn set_upload_limit(&self, bps: u32) {
        self.session
            .ratelimits
            .set_upload_bps(std::num::NonZeroU32::new(bps));
    }

    /// 会话级下载限速（B/s；0 = 不限）。运行时即时生效，约束全部 BT 任务的下载总速率。
    pub fn set_download_limit(&self, bps: u32) {
        self.session
            .ratelimits
            .set_download_bps(std::num::NonZeroU32::new(bps));
    }

    /// 从磁力/种子路径添加任务并返回句柄；重复添加返回已存在句柄。
    ///
    /// `extra_trackers` 追加在种子自带 announce 之后（librqbit 是 extend 而非替换），
    /// 空列表表示不改动词任务原有 tracker。
    pub async fn add(
        &self,
        task_id: &str,
        source: &str,
        save_dir: &str,
        initial_peers: Vec<SocketAddr>,
        extra_trackers: &[String],
    ) -> Result<std::sync::Arc<librqbit::ManagedTorrent>, TaskFail> {
        let mut opts = AddTorrentOptions {
            output_folder: Some(save_dir.to_string()),
            overwrite: true,
            ..Default::default()
        };
        if !initial_peers.is_empty() {
            opts.initial_peers = Some(initial_peers);
        }
        if !extra_trackers.is_empty() {
            opts.trackers = Some(extra_trackers.to_vec());
        }
        let add = AddTorrent::from_cli_argument(source)
            .map_err(|e| TaskFail::Failed(format!("BT 源解析失败: {e}")))?;
        let resp = self
            .session
            .add_torrent(add, Some(opts))
            .await
            .map_err(|e| TaskFail::Failed(format!("BT 任务添加失败: {e}")))?;
        let handle = resp
            .into_handle()
            .ok_or_else(|| TaskFail::Failed("BT 任务返回无效句柄".into()))?;
        if let Ok(mut map) = self.handles.lock() {
            map.insert(task_id.to_string(), handle.clone());
        }
        Ok(handle)
    }

    /// 任务被移除时把种子从会话里摘掉（否则它会一直驻留，占监听端口与文件句柄）。
    ///
    /// 同一 info_hash 被多个任务添加时共用一个句柄：还有别的任务在用就只删自己的映射。
    pub async fn remove(&self, task_id: &str, delete_files: bool) {
        let handle = {
            let Ok(mut map) = self.handles.lock() else {
                return;
            };
            let Some(handle) = map.remove(task_id) else {
                return;
            };
            if map.values().any(|o| o.id() == handle.id()) {
                return;
            }
            handle
        };
        let _ = self
            .session
            .delete(librqbit::api::TorrentIdOrHash::Id(handle.id()), delete_files)
            .await;
    }

    /// 逐文件进度 + 逐 peer 统计（详情面板用；句柄不存在返回 None）。
    pub fn task_snapshot(&self, task_id: &str) -> Option<(Vec<BtFileRow>, Vec<BtPeerRow>)> {
        let handle = self.handles.lock().ok()?.get(task_id).cloned()?;
        let stats = handle.stats();

        // 文件列表与逐文件已下载字节（file_progress 与 metadata 的文件顺序一致）
        let meta = handle.metadata.load();
        let files = meta
            .as_ref()
            .map(|m| {
                m.info
                    .iter_file_details()
                    .enumerate()
                    .map(|(i, d)| BtFileRow {
                        name: d.filename.to_string(),
                        length: d.len,
                        downloaded: stats.file_progress.get(i).copied().unwrap_or(0),
                    })
                    .collect()
            })
            .unwrap_or_default();

        // 逐 peer：地址、客户端、连接方式、状态、累计上下行
        let peers = handle
            .live()
            .map(|live| {
                live.per_peer_stats_snapshot(Default::default())
                    .peers
                    .into_iter()
                    .map(|(addr, st)| BtPeerRow {
                        addr,
                        client: st.client_name,
                        state: st.state.to_string(),
                        kind: st.conn_kind.map(|k| format!("{k:?}")),
                        fetched: st.counters.fetched_bytes,
                        uploaded: st.counters.uploaded_bytes,
                    })
                    .collect()
            })
            .unwrap_or_default();

        Some((files, peers))
    }
}

/// 执行一个 BT 任务；完成即停做种。
pub async fn run(
    engine: Arc<BtEngine>,
    spec: BtSpec,
    ctrl: TaskControl,
    tx: mpsc::UnboundedSender<TaskEvent>,
) -> Result<(), TaskFail> {
    let handle = engine
        .add(
            &spec.task_id,
            &spec.source,
            &spec.save_dir,
            spec.initial_peers,
            &spec.extra_trackers,
        )
        .await?;
    // 元数据等待（磁力链接需要先从 peer 拉取 metadata；.torrent 立即返回）
    handle
        .wait_until_initialized()
        .await
        .map_err(|e| TaskFail::Failed(format!("BT 元数据获取失败: {e}")))?;
    // 创建任务时用的是 .torrent 文件名或磁力链接的 dn，真正的名称在种子元数据里，
    // 拿到后让管理器把任务名改成它（详情面板/打开文件都依赖这个名字）
    if let Some(real_name) = handle.name().filter(|n| !n.is_empty()) {
        let _ = tx.send(TaskEvent::NameResolved(real_name));
    }
    // 落盘名与显示名是两回事（单文件种子的文件名可能完全不同），一并上报给管理器存库
    if let Some(rel) = rel_path_of(&handle) {
        let _ = tx.send(TaskEvent::RelPathResolved(rel));
    }

    log_evt(&tx, LogLevel::Info, format!("BT 任务开始: {}", handle.name().unwrap_or_default()));
    // 同一 info_hash 复用句柄时，上一次取消留下的暂停态会让新任务永远不动：
    // 下面的循环只在「本次运行暂停过」时才恢复，所以先显式恢复一次
    let _ = engine.session.unpause(&handle).await;
    let mut session_paused = false;
    loop {
        if !ctrl.wait_running().await {
            let _ = engine.session.pause(&handle).await;
            log_evt(&tx, LogLevel::Warn, "下载已取消".into());
            return Err(TaskFail::Cancelled);
        }
        // 暂停/恢复映射到 librqbit（暂停同时停上传）
        match ctrl.state() {
            crate::engine::downloader::Ctrl::Paused if !session_paused => {
                let _ = engine.session.pause(&handle).await;
                session_paused = true;
            }
            crate::engine::downloader::Ctrl::Running if session_paused => {
                let _ = engine.session.unpause(&handle).await;
                session_paused = false;
            }
            _ => {}
        }

        let st = handle.stats();
        let (down_bps, up_bps) = st
            .live
            .as_ref()
            .map(|l| (l.download_speed.as_bytes(), l.upload_speed.as_bytes()))
            .unwrap_or((0, 0));
        // 剩余时间：librqbit 的 DurationWithHumanReadable 内部字段不公开，按剩余字节/速率自算
        let eta_secs = if down_bps > 0 && st.total_bytes > st.progress_bytes {
            Some((st.total_bytes - st.progress_bytes) / down_bps)
        } else {
            None
        };
        // peer 统计是诊断"卡在 0%"的关键：seen=0 说明 tracker/DHT 没拿到任何 peer，
        // seen>0 但 live=0 说明连接被拒/被墙。librqbit 每 500ms 刷新一次快照。
        let peers = st.live.as_ref().map(|l| &l.snapshot.peer_stats);
        let dht_stats = engine.session.get_dht().map(|d| d.get_stats());
        let dht_nodes = dht_stats.as_ref().map(|s| s.routing_table_size as u32).unwrap_or(0);
        let dht_nodes_v6 = dht_stats
            .as_ref()
            .map(|s| s.routing_table_size_v6 as u32)
            .unwrap_or(0);
        let pct = if st.total_bytes > 0 {
            st.progress_bytes as f64 / st.total_bytes as f64 * 100.0
        } else {
            0.0
        };
        let _ = tx.send(TaskEvent::BtProgress(BtProgress {
            downloaded: st.progress_bytes,
            total: st.total_bytes,
            down_bps,
            up_bps,
            pct,
            dht_nodes,
            dht_nodes_v6,
            peers_live: peers.map(|p| p.live).unwrap_or(0),
            peers_connecting: peers.map(|p| p.connecting).unwrap_or(0),
            peers_queued: peers.map(|p| p.queued).unwrap_or(0),
            peers_seen: peers.map(|p| p.seen).unwrap_or(0),
            peers_seeders: peers.map(|p| p.live_seeders).unwrap_or(0),
            peers_dead: peers.map(|p| p.dead).unwrap_or(0),
            uploaded: st.uploaded_bytes,
            eta_secs,
            engine_error: st.error.clone(),
        }));

        if st.finished {
            // 默认完成即停做种：pause 同时停止上传
            let _ = engine.session.pause(&handle).await;
            let _ = tx.send(TaskEvent::Progress(crate::engine::downloader::Progress {
                downloaded: st.progress_bytes,
                total: st.total_bytes.max(st.progress_bytes),
                speed_bps: 0.0,
                pct: 100.0,
                    segments: Vec::new(),
            }));
            log_evt(
                &tx,
                LogLevel::Success,
                format!("下载完成: {} ({} 字节)", spec.save_dir, st.progress_bytes),
            );
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn log_evt(tx: &mpsc::UnboundedSender<TaskEvent>, level: LogLevel, msg: String) {
    let _ = tx.send(TaskEvent::Log(level, msg));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const SEED_PORT: u16 = 46123;
    const LEECH_PORT: u16 = 46124;
    const RESEED_SEED_PORT: u16 = 46125;
    const RESEED_LEECH_PORT: u16 = 46126;
    const REMOVE_PORT: u16 = 46127;

    async fn make_engine(port: u16, dir: PathBuf) -> Arc<BtEngine> {
        BtEngine::new(dir, Some(port), false, false).await.unwrap()
    }

    #[test]
    fn parse_trackers_splits_and_drops_blanks() {
        let got = parse_trackers("https://a/announce\n\nhttps://b/announce , https://c/announce");
        assert_eq!(
            got,
            vec![
                "https://a/announce".to_string(),
                "https://b/announce".to_string(),
                "https://c/announce".to_string()
            ]
        );
        assert!(parse_trackers("   \n  ").is_empty());
    }

    /// 回归：BT 任务的落盘名取自种子内部，与任务显示名无关；检测/打开都必须用它。
    #[test]
    fn rel_path_uses_file_name_for_single_and_top_dir_for_multi() {
        assert_eq!(rel_path_from_names(&["a.bin".into()]).as_deref(), Some("a.bin"));
        assert_eq!(
            rel_path_from_names(&["dir/a.bin".into(), "dir/b.bin".into()]).as_deref(),
            Some("dir")
        );
        assert_eq!(rel_path_from_names(&[]), None);
    }

    #[tokio::test]
    async fn rel_path_from_torrent_matches_inner_file_name() {
        let tmp = std::env::temp_dir().join(format!("vdl-bt-relpath-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        // 种子显示名与内部文件名刻意不同，模拟 rutracker 那类命名
        let payload = tmp.join("RealName.nup");
        std::fs::write(&payload, vec![7u8; 40 * 1024]).unwrap();
        let spawner = librqbit::spawn_utils::BlockingSpawner::new(2);
        let created = librqbit::create_torrent(
            &payload,
            librqbit::CreateTorrentOptions {
                name: Some("RealName.nup"),
                trackers: vec![],
                piece_length: Some(16 * 1024),
            },
            &spawner,
        )
        .await
        .unwrap();
        let bytes = created.as_bytes().unwrap();
        assert_eq!(rel_path_from_torrent(&bytes).as_deref(), Some("RealName.nup"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 联网诊断：用真实 .torrent + 内置公共 tracker 验证「tracker → peer → 下载」链路。
    /// 需要外网，故默认跳过：`cargo test --release --features custom-protocol --lib -- --ignored --nocapture bt_public`
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "需要外网与真实种子路径"]
    async fn bt_public_trackers_find_peers() {
        let torrent = std::env::var("VDL_TEST_TORRENT").expect("设置 VDL_TEST_TORRENT 指向 .torrent");
        let dir = std::env::temp_dir().join(format!("vdl-bt-public-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let engine = BtEngine::new(dir.clone(), None, true, false).await.unwrap();
        let handle = engine
            .add(
                "probe",
                &torrent,
                &dir.to_string_lossy(),
                vec![],
                &parse_trackers(DEFAULT_EXTRA_TRACKERS),
            )
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(90);
        loop {
            assert!(std::time::Instant::now() < deadline, "90s 内未发现 peer");
            let st = handle.stats();
            let seen = st
                .live
                .as_ref()
                .map(|l| l.snapshot.peer_stats.seen)
                .unwrap_or(0);
            let live = st
                .live
                .as_ref()
                .map(|l| l.snapshot.peer_stats.live)
                .unwrap_or(0);
            println!(
                "seen={seen} live={live} progress={} down={}",
                st.progress_bytes,
                st.live
                    .as_ref()
                    .map(|l| l.download_speed.to_string())
                    .unwrap_or_default()
            );
            if live > 0 && st.progress_bytes > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn wait_finished(
        rx: &mut mpsc::UnboundedReceiver<TaskEvent>,
        secs: u64,
    ) -> (bool, String, Vec<TaskEvent>) {
        let mut events = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(secs);
        loop {
            assert!(std::time::Instant::now() < deadline, "BT 测试超时");
            match tokio::time::timeout(Duration::from_secs(1), rx.recv()).await {
                Ok(Some(e)) => {
                    let done = matches!(&e, TaskEvent::Finished { .. });
                    events.push(e);
                    if done {
                        break;
                    }
                }
                Ok(None) => panic!("事件通道关闭"),
                Err(_) => continue,
            }
        }
        match events.last() {
            Some(TaskEvent::Finished { ok, reason, .. }) => (*ok, reason.clone(), events),
            _ => panic!("缺少 Finished 事件"),
        }
    }

    /// 离线端到端：本机种子（librqbit create_torrent）→ 磁力 leech（initial_peers 直连）。
    /// 验证：元数据获取、下载完成、文件一致、进度事件流。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn it_bt_seed_to_leech_via_magnet() {
        let tmp = std::env::temp_dir().join(format!("vdl-bt-{}-seed", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let payload_name = "payload.bin";
        let payload: Vec<u8> = (0..512 * 1024u32).map(|i| (i * 7 % 251) as u8).collect();
        let payload_path = tmp.join(payload_name);
        std::fs::write(&payload_path, &payload).unwrap();

        // 造种子（librqbit create_torrent）
        let spawner = librqbit::spawn_utils::BlockingSpawner::new(4);
        let created = librqbit::create_torrent(
            &payload_path,
            librqbit::CreateTorrentOptions {
                name: Some(payload_name),
                trackers: vec![],
                piece_length: Some(16 * 1024),
            },
            &spawner,
        )
        .await
        .unwrap();
        let torrent_file = tmp.join("payload.torrent");
        std::fs::write(&torrent_file, created.as_bytes().unwrap()).unwrap();
        let magnet = format!(
            "magnet:?xt=urn:btih:{}&dn={payload_name}",
            created.info_hash().as_string()
        );

        // 种子会话：挂载输出目录中的文件做种
        let seed_engine = make_engine(SEED_PORT, tmp.clone()).await;
        seed_engine
            .add(
                "seed",
                &torrent_file.to_string_lossy(),
                &tmp.to_string_lossy(),
                vec![],
                &[],
            )
            .await
            .unwrap();

        // leech 会话：磁力 + 注入种子 peer
        let leech_dir = std::env::temp_dir().join(format!("vdl-bt-{}-leech", std::process::id()));
        let _ = std::fs::remove_dir_all(&leech_dir);
        std::fs::create_dir_all(&leech_dir).unwrap();
        let leech_engine = make_engine(LEECH_PORT, leech_dir.clone()).await;
        let ctrl = TaskControl::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let spec = BtSpec {
            task_id: "leech".into(),
            source: magnet,
            save_dir: leech_dir.to_string_lossy().into_owned(),
            initial_peers: vec![SocketAddr::from((Ipv4Addr::LOCALHOST, SEED_PORT))],
            extra_trackers: Vec::new(),
        };
        let engine = leech_engine.clone();
        let handle = tokio::spawn(async move {
            let result = crate::engine::bt::run(engine, spec, ctrl.clone(), tx.clone()).await;
            let reason = match &result {
                Ok(()) => String::new(),
                Err(TaskFail::Cancelled) => "已取消".into(),
                Err(TaskFail::Failed(r)) => r.clone(),
            };
            let _ = tx.send(TaskEvent::Finished { ok: result.is_ok(), reason });
        });

        let (ok, reason, events) = wait_finished(&mut rx, 120).await;
        handle.abort();
        assert!(ok, "BT 下载失败: {reason}");
        assert!(
            events.iter().any(|e| matches!(e,
                TaskEvent::BtProgress(p) if p.down_bps > 0 || p.pct >= 100.0
            )),
            "应有 BtProgress 事件"
        );
        let got = std::fs::read(leech_dir.join(payload_name)).unwrap();
        assert_eq!(got, payload, "BT 下载内容应与源一致");
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::remove_dir_all(&leech_dir);
    }

    /// 回归：取消会把会话里的句柄留在暂停态；同一 info_hash 重新开始时必须先解除，
    /// 否则新任务永远停在 0%。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn it_bt_rerun_after_cancel_resumes_paused_handle() {
        let tmp = std::env::temp_dir().join(format!("vdl-bt-{}-reseed", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let payload_name = "payload.bin";
        let payload: Vec<u8> = (0..512 * 1024u32).map(|i| (i * 7 % 251) as u8).collect();
        let payload_path = tmp.join(payload_name);
        std::fs::write(&payload_path, &payload).unwrap();

        let spawner = librqbit::spawn_utils::BlockingSpawner::new(4);
        let created = librqbit::create_torrent(
            &payload_path,
            librqbit::CreateTorrentOptions {
                name: Some(payload_name),
                trackers: vec![],
                piece_length: Some(16 * 1024),
            },
            &spawner,
        )
        .await
        .unwrap();
        let torrent_file = tmp.join("payload.torrent");
        std::fs::write(&torrent_file, created.as_bytes().unwrap()).unwrap();
        let magnet = format!(
            "magnet:?xt=urn:btih:{}&dn={payload_name}",
            created.info_hash().as_string()
        );

        let seed_engine = make_engine(RESEED_SEED_PORT, tmp.clone()).await;
        seed_engine
            .add(
                "seed",
                &torrent_file.to_string_lossy(),
                &tmp.to_string_lossy(),
                vec![],
                &[],
            )
            .await
            .unwrap();

        let leech_dir = std::env::temp_dir().join(format!("vdl-bt-{}-releech", std::process::id()));
        let _ = std::fs::remove_dir_all(&leech_dir);
        std::fs::create_dir_all(&leech_dir).unwrap();
        let leech_engine = make_engine(RESEED_LEECH_PORT, leech_dir.clone()).await;
        let peers = vec![SocketAddr::from((Ipv4Addr::LOCALHOST, RESEED_SEED_PORT))];

        // 复现取消留下的现场：同一 info_hash 先加入并初始化，再把句柄暂停
        let stale = leech_engine
            .add(
                "leech",
                &magnet,
                &leech_dir.to_string_lossy(),
                peers.clone(),
                &[],
            )
            .await
            .unwrap();
        stale.wait_until_initialized().await.unwrap();
        leech_engine.session.pause(&stale).await.unwrap();

        let ctrl = TaskControl::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let spec = BtSpec {
            task_id: "leech".into(),
            source: magnet,
            save_dir: leech_dir.to_string_lossy().into_owned(),
            initial_peers: peers,
            extra_trackers: Vec::new(),
        };
        let engine = leech_engine.clone();
        let handle = tokio::spawn(async move {
            let result = crate::engine::bt::run(engine, spec, ctrl.clone(), tx.clone()).await;
            let reason = match &result {
                Ok(()) => String::new(),
                Err(TaskFail::Cancelled) => "已取消".into(),
                Err(TaskFail::Failed(r)) => r.clone(),
            };
            let _ = tx.send(TaskEvent::Finished { ok: result.is_ok(), reason });
        });

        let (ok, reason, _events) = wait_finished(&mut rx, 60).await;
        handle.abort();
        assert!(ok, "取消后重新开始应能恢复下载: {reason}");
        assert_eq!(std::fs::read(leech_dir.join(payload_name)).unwrap(), payload);
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::remove_dir_all(&leech_dir);
    }

    /// 回归：删除任务必须把种子从会话摘掉；同一种子被两个任务共用时只删自己的映射。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn it_remove_drops_torrent_from_session() {
        let tmp = std::env::temp_dir().join(format!("vdl-bt-{}-remove", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let payload_path = tmp.join("payload.bin");
        std::fs::write(&payload_path, vec![3u8; 64 * 1024]).unwrap();
        let spawner = librqbit::spawn_utils::BlockingSpawner::new(2);
        let created = librqbit::create_torrent(
            &payload_path,
            librqbit::CreateTorrentOptions {
                name: Some("payload.bin"),
                trackers: vec![],
                piece_length: Some(16 * 1024),
            },
            &spawner,
        )
        .await
        .unwrap();
        let torrent_file = tmp.join("payload.torrent");
        std::fs::write(&torrent_file, created.as_bytes().unwrap()).unwrap();

        let dir = std::env::temp_dir().join(format!("vdl-bt-{}-remove-out", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let engine = make_engine(REMOVE_PORT, dir.clone()).await;
        let src = torrent_file.to_string_lossy().to_string();
        let out = dir.to_string_lossy().to_string();

        let a = engine.add("task-a", &src, &out, vec![], &[]).await.unwrap();
        let b = engine.add("task-b", &src, &out, vec![], &[]).await.unwrap();
        assert_eq!(a.id(), b.id(), "同一 info_hash 应共用句柄");

        engine.remove("task-a", false).await;
        assert!(engine.task_snapshot("task-a").is_none(), "自己的映射应删除");
        assert!(
            engine
                .session
                .get(librqbit::api::TorrentIdOrHash::Id(a.id()))
                .is_some(),
            "还有任务在用，种子应留在会话里"
        );

        engine.remove("task-b", false).await;
        assert!(
            engine
                .session
                .get(librqbit::api::TorrentIdOrHash::Id(b.id()))
                .is_none(),
            "最后一个任务删除后种子应从会话移除"
        );
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
