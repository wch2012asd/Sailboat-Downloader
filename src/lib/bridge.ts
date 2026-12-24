// Tauri IPC 桥接层：Tauri 真实模式走 Commands/Channel；纯浏览器 dev 模式优雅回退（由 store 决定）
import type { BackendTask } from './backend-types';

export const isTauri = '__TAURI_INTERNALS__' in window;

async function invoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  const { invoke } = await import('@tauri-apps/api/core');
  return invoke<T>(cmd, args);
}

export interface BackendEvent {
  Log?: [string, string]; // [Level, message]
  Progress?: { downloaded: number; total: number; speed_bps: number; pct: number; segments: number[] };
  BtProgress?: {
    downloaded: number;
    total: number;
    down_bps: number;
    up_bps: number;
    pct: number;
    dht_nodes: number;
    dht_nodes_v6: number;
    peers_live: number;
    peers_connecting: number;
    peers_queued: number;
    peers_seen: number;
    peers_seeders: number;
    peers_dead: number;
    uploaded: number;
    eta_secs: number | null;
    engine_error: string | null;
  };
  /** 后端状态串：queued/downloading/paused/completed/failed/cancelled */
  Status?: string;
  /** BT 拿到种子元数据后的真实任务名 */
  NameResolved?: string;
  Finished?: { ok: boolean; reason: string };
}

export const api = {
  listTasks(): Promise<BackendTask[]> {
    return invoke('list_tasks');
  },
  createHttpTask(payload: {
    urls: string[];
    name: string;
    saveDir: string;
    segments?: number;
    limitBps?: number;
    useClash?: boolean;
  }): Promise<string> {
    // Tauri v2 命令参数要求 JS 侧驼峰命名（saveDir → Rust 的 save_dir）
    return invoke('create_http_task', payload);
  },
  createBtTask(payload: { source: string; saveDir: string }): Promise<string> {
    return invoke('create_bt_task', payload);
  },
  /** 编辑任务（HTTP）：名称/目录/线程数/Clash 通道/单任务限速；运行中会自动续传 */
  updateTask(payload: {
    id: string;
    name: string;
    saveDir: string;
    segments?: number;
    useClash: boolean;
    /** 单任务限速 B/s，0 = 不限（未传 = 不修改该字段） */
    limitBps?: number;
  }): Promise<void> {
    return invoke('update_task', payload);
  },
  /** 新建任务前探测资源元数据（预估大小 + 服务端建议文件名）；不可达返回 null */
  probeUrl(url: string, useClash?: boolean): Promise<{ total: number | null; filename: string | null } | null> {
    return invoke('probe_url', { url, useClash });
  },
  /** 日志批量落盘（行格式：时间戳\t级别\t消息） */
  appendLogLines(lines: string[]): Promise<void> {
    return invoke('append_log_lines', { lines });
  },
  /** 读回日志尾部（旧→新） */
  readLogTail(maxLines?: number): Promise<string[]> {
    return invoke('read_log_tail', { maxLines });
  },
  /** 导出文本到用户选择的路径 */
  saveTextFile(path: string, content: string): Promise<void> {
    return invoke('save_text_file', { path, content });
  },
  /** 浏览器接管：把用户在「新建任务」里的决定告诉桌面端（takeover=接管，browser=交还浏览器，cancel=两边都不下） */
  resolveTakeover(id: string, decision: 'takeover' | 'browser' | 'cancel'): Promise<void> {
    return invoke('resolve_takeover', { id, decision });
  },
  /** 界面就绪声明：取回冷启动期间积压的浏览器接管请求（此后新请求直接推送） */
  takeoverUiReady(): Promise<{ id: string; url: string; fileName: string }[]> {
    return invoke('takeover_ui_ready');
  },
  /** 一键安装浏览器插件：释放内嵌扩展到固定目录、预登记唤醒宿主并打开扩展管理页 */
  installBrowserExtension(): Promise<{ dir: string; opened: boolean }> {
    return invoke('install_browser_extension');
  },
  /** 打开已释放的插件目录（供加载已解压的扩展选取） */
  openBrowserExtensionDir(): Promise<void> {
    return invoke('open_browser_extension_dir');
  },
  /** 重新下载：清断点从零开始（保留任务 id 与已完成的最终文件） */
  restartTask(id: string): Promise<void> {
    return invoke('restart_task', { id });
  },
  pause(id: string): Promise<void> {
    return invoke('pause_task', { id });
  },
  resume(id: string): Promise<void> {
    return invoke('resume_task', { id });
  },
  cancel(id: string): Promise<void> {
    return invoke('cancel_task', { id });
  },
  remove(id: string, deleteFiles?: boolean): Promise<void> {
    return invoke('remove_task', { id, deleteFiles: deleteFiles ?? false });
  },
  openDir(id: string): Promise<void> {
    return invoke('open_task_dir', { id });
  },
  openFile(id: string): Promise<void> {
    return invoke('open_task_file', { id });
  },
  /** 已完成任务的落地文件是否还在；返回已缺失的任务 id */
  checkMissingFiles(): Promise<string[]> {
    return invoke('check_missing_files');
  },
  /** 任务详情附加数据：镜像源、BT 文件清单、BT peer 列表（只读） */
  taskDetailExtra(id: string): Promise<{
    sources: string[];
    files: { name: string; length: number; downloaded: number }[];
    peers: { addr: string; client: string | null; state: string; kind: string | null; fetched: number; uploaded: number }[];
  }> {
    return invoke('task_detail_extra', { id });
  },
  /** 读取本地 .torrent 的真实名称（种子元数据 info.name） */
  probeTorrentName(path: string): Promise<string> {
    return invoke('probe_torrent_name', { path });
  },
  /** 窗口获得/失去焦点（用于回到前台时重查文件是否还在） */
  async onWindowFocus(handler: (focused: boolean) => void): Promise<() => void> {
    const win = await api.getWindow();
    if (!win) return () => {};
    return win.onFocusChanged(({ payload }) => handler(payload));
  },
  /** 悬浮控件被点击：回到主界面（显隐逻辑在 Rust 侧，前端不需要窗口写权限） */
  miniOpenMain(): Promise<void> {
    return invoke('mini_open_main');
  },
  /** 悬浮控件展开/收起（窗口尺寸随之变化） */
  miniSetExpanded(expanded: boolean): Promise<{ h: 'start' | 'end'; v: 'down' | 'up' }> {
    return invoke('mini_set_expanded', { expanded });
  },
  /** 鼠标移入贴边状态的控件：拉回屏幕内 */
  miniUnsnap(): Promise<void> {
    return invoke('mini_unsnap');
  },
  /** 用户开始拖动：允许松开后重新判定边缘吸附 */
  miniDragStarted(): Promise<void> {
    return invoke('mini_drag_started');
  },
  /** 悬浮控件里点「新建任务」：回主界面并弹出新建任务窗 */
  miniOpenNewTask(): Promise<void> {
    return invoke('mini_open_new_task');
  },
  /** 标题栏最小化：隐藏主窗口并弹出悬浮控件 */
  hideMainToTray(): Promise<void> {
    return invoke('hide_main_to_tray');
  },
  /** 悬浮控件右键菜单（原生菜单，由 Rust 在光标处弹出） */
  showMiniMenu(): Promise<void> {
    return invoke('show_mini_menu');
  },
  /** 设置变更后按新策略立即刷新悬浮控件显隐 */
  refreshMiniWidget(): Promise<void> {
    return invoke('refresh_mini_widget_cmd');
  },
  /** 拖动当前窗口（悬浮控件按住拖动时调用） */
  async startDragging(): Promise<void> {
    const win = await api.getWindow();
    if (win) await win.startDragging();
  },
  /** 当前是否已设置开机自启（读插件状态，不落我们的设置库） */
  getAutostart(): Promise<boolean> {
    return invoke('plugin:autostart|is_enabled');
  },
  setAutostart(enabled: boolean): Promise<void> {
    return invoke(enabled ? 'plugin:autostart|enable' : 'plugin:autostart|disable');
  },
  async getSettings(): Promise<Record<string, string>> {
    return invoke('get_settings');
  },
  setSetting(key: string, value: string): Promise<void> {
    return invoke('set_setting', { key, value });
  },
  importV2Config(path: string): Promise<number> {
    return invoke('import_v2_config', { path });
  },
  /** 自动检测 Clash 端口（注册表 + 常见端口扫描）；未找到返回 null */
  detectClashPort(): Promise<number | null> {
    return invoke('detect_clash_port');
  },
  /** 实测 Clash 链路；tcp_open=true + ok=false = 端口通但经代理的请求失败（节点波动） */
  testClashProxy(port: number): Promise<{ ok: boolean; latency_ms: number | null; tcp_open: boolean }> {
    return invoke('test_clash_proxy', { port });
  },
  /** 并发测量全部 GitHub 加速通道；latency_ms 为 null 表示通道不可用 */
  measureChannels(): Promise<{ id: string; latency_ms: number | null }[]> {
    return invoke('measure_channels');
  },
  /** 设置同时下载任务数上限（≥1），运行时生效并返回生效值 */
  setMaxParallel(value: number): Promise<number> {
    return invoke('set_max_parallel', { value });
  },
  /** 全局下载限速（B/s，0 = 不限）：对所有在传任务立即生效（HTTP 共享限速器 + BT 会话） */
  setGlobalDownloadLimit(bps: number): Promise<void> {
    return invoke('set_global_download_limit', { bps });
  },
  /** BT 上传限速（B/s，0 = 不限），会话已创建则即时生效 */
  setBtUploadLimit(bps: number): Promise<void> {
    return invoke('set_bt_upload_limit', { bps });
  },
  /** 订阅引擎事件流；返回取消订阅函数 */
  async subscribeEvents(
    handler: (taskId: string, ev: BackendEvent) => void,
  ): Promise<() => void> {
    const { Channel } = await import('@tauri-apps/api/core');
    const channel = new Channel<[string, BackendEvent]>();
    channel.onmessage = (msg) => handler(msg[0], msg[1]);
    await invoke('subscribe_events', { onEvent: channel });
    return () => {
      // Channel 无显式关闭 API；前端侧忽略后续消息即可
      channel.onmessage = () => {};
    };
  },
  getWindow() {
    if (!isTauri) return null;
    // 动态导入，浏览器模式下不触发
    return import('@tauri-apps/api/window').then((m) => m.getCurrentWindow());
  },
};
