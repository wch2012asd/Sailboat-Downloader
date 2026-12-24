// 应用状态中枢：任务/设置/日志/筛选/聚合统计。
// 双模式：Tauri 真实 IPC（list_tasks/Commands/事件流）与纯浏览器 dev（mock 种子 + 模拟节拍）。
import { defineStore } from 'pinia';
import { isTauri, api } from '../lib/bridge';
import type { BackendEvent } from '../lib/bridge';
import type { BackendTask } from '../lib/backend-types';
import { MOCK_TASKS } from '../data/mockTasks';
import { getFileCategory } from '../utils/format';
import type {
  AppSettings,
  DownloadTask,
  EngineLog,
  NewTaskPayload,
  TaskCategory,
  TaskSegment,
  ToastMessage,
  ViewFilter,
} from '../types';

const DEFAULT_SETTINGS: AppSettings = {
  maxConcurrent: 3,
  defaultSavePath: 'D:\\Downloads',
  defaultThreads: 8,
  globalDownloadLimit: 0,
  globalUploadLimit: 0,
  soundEnabled: true,
  autoOpen: false,
  theme: 'dark',
  dhtEnabled: true,
  btPort: 6881,
  btTrackers: '',
  proxyPort: 7890,
  browserTakeoverEnabled: true,
  browserTakeoverPort: 24556,
  browserTakeoverToken: '',
  engine: 'direct',
  ghproxyPrefix: 'https://ghproxy.net/',
  kkgithubHost: 'https://kkgithub.com',
  classifyEnabled: true,
  miniWidgetEnabled: true,
  miniWidgetActiveOnly: false,
  categoryDirs: { archive: '', app: '', video: '', doc: '' },
  turtleMode: false,
};

// 完成提示音用的 AudioContext：不放 Pinia state（非序列化对象，避免被响应式代理）
let audioCtx: AudioContext | null = null;

// 日志落盘缓冲：低频日志攒批 1s 一批写后端文件，崩溃/重启后可读回
let logBuf: string[] = [];
let logTimer: ReturnType<typeof setTimeout> | null = null;
function flushLogBuf() {
  logTimer = null;
  if (logBuf.length === 0) return;
  const lines = logBuf;
  logBuf = [];
  api.appendLogLines(lines).catch(() => {});
}

const STATUS_MAP: Record<BackendTask['status'], DownloadTask['status']> = {
  queued: 'waiting',
  downloading: 'downloading',
  paused: 'paused',
  completed: 'completed',
  failed: 'error',
  cancelled: 'cancelled',
};

const CATEGORY_MAP: Record<string, TaskCategory> = {
  archive: 'archive',
  app: 'software',
  video: 'video',
  doc: 'document',
};

/** 已完成/在途分段按顺序填充（等分段语义下与真实分段进度视觉一致；真实分段快照走 IPC 后替换） */
function deriveSegments(total: number, downloaded: number, count: number): TaskSegment[] {
  if (total <= 0) return []; // 总大小未知：不定态进度，由 UI 处理
  const c = Math.max(1, count);
  const chunk = Math.floor(total / c);
  const segs: TaskSegment[] = [];
  for (let i = 0; i < c; i++) {
    const startByte = i * chunk;
    const endByte = i === c - 1 ? total : (i + 1) * chunk;
    const segTotal = endByte - startByte;
    let segDownloaded = 0;
    if (downloaded >= endByte) segDownloaded = segTotal;
    else if (downloaded > startByte) segDownloaded = downloaded - startByte;
    const isComplete = segDownloaded >= segTotal;
    const active = !isComplete && segDownloaded > 0;
    segs.push({
      id: i + 1,
      startByte,
      endByte,
      downloadedBytes: segDownloaded,
      speed: 0,
      latencyMs: 18,
      status: isComplete ? 'completed' : active ? 'active' : 'idle',
    });
  }
  return segs;
}

/** 真实逐段字节（后端从 .part 读取）→ 分段状态；段长按等分近似（后端 plan_segments 只差 1 字节） */
function segmentsFromBytes(total: number, bytes: number[]): TaskSegment[] {
  if (total <= 0 || bytes.length === 0) return [];
  const c = bytes.length;
  const chunk = Math.floor(total / c);
  return bytes.map((got, i) => {
    const startByte = i * chunk;
    const endByte = i === c - 1 ? total : (i + 1) * chunk;
    const segTotal = endByte - startByte;
    const downloadedBytes = Math.min(got, segTotal);
    const isComplete = downloadedBytes >= segTotal;
    return {
      id: i + 1,
      startByte,
      endByte,
      downloadedBytes,
      speed: 0,
      latencyMs: 0,
      status: isComplete ? 'completed' : downloadedBytes > 0 ? 'active' : 'idle',
    };
  });
}

function backendToTask(bt: BackendTask): DownloadTask {
  const total = bt.total_bytes ?? 0;
  const threads = bt.segments ?? 8;
  return {
    id: bt.id,
    name: bt.name,
    url: bt.url ?? '',
    category: CATEGORY_MAP[bt.category] ?? 'document',
    status: STATUS_MAP[bt.status] ?? 'waiting',
    totalSize: total,
    downloadedSize: bt.received_bytes,
    speed: 0,
    threads,
    segments: deriveSegments(total, bt.received_bytes, threads),
    createdAt: bt.created_at,
    completedAt: bt.finished_at ?? undefined,
    savePath: bt.save_dir,
    isTorrent: bt.kind === 'bt',
    errorMessage: bt.error ?? undefined,
    supportsRange: true,
    priority: 'normal',
    kind: bt.kind,
    useClash: bt.use_clash,
    limitBps: bt.limit_bps ?? undefined,
  };
}

export const useAppStore = defineStore('app', {
  state: () => ({
    tasks: [] as DownloadTask[],
    /** 落地文件已不在磁盘上的任务 id（启动、回到前台、操作失败时校验） */
    missingFileIds: [] as string[],
    settings: { ...DEFAULT_SETTINGS },
    logs: [] as EngineLog[],
    speedHistory: Array(40).fill(0) as number[],
    searchQuery: '',
    viewFilter: 'downloading' as ViewFilter,
    categoryFilter: 'all' as TaskCategory | 'all',
    toasts: [] as ToastMessage[],
    initialized: false,
    dhtNodes: null as number | null,
    /** Clash 链路状态（30s 巡检；浏览器 dev 模式为演示值） */
    clash: {
      checking: false,
      ok: false,
      latencyMs: null as number | null,
    },
  }),

  getters: {
    turtleMode: (s) => s.settings.turtleMode,
    filteredTasks(s): DownloadTask[] {
      return s.tasks
        .filter((t) => {
          if (this.viewFilter === 'downloading' && t.status !== 'downloading') return false;
          if (this.viewFilter === 'completed' && t.status !== 'completed') return false;
          if (this.viewFilter === 'paused' && t.status !== 'paused' && t.status !== 'error') return false;
          if (this.categoryFilter !== 'all' && t.category !== this.categoryFilter) return false;
          const q = this.searchQuery.toLowerCase().trim();
          if (q) {
            const hit =
              t.name.toLowerCase().includes(q) ||
              t.url.toLowerCase().includes(q) ||
              t.category.toLowerCase().includes(q);
            if (!hit) return false;
          }
          return true;
        })
        .sort((a, b) => b.createdAt - a.createdAt);
    },
    aggregateStats(s) {
      let totalSpeed = 0;
      let totalUploadSpeed = 0;
      let activeCount = 0;
      let completedCount = 0;
      let pausedCount = 0;
      for (const t of s.tasks) {
        if (t.status === 'downloading') {
          totalSpeed += t.speed;
          totalUploadSpeed += t.uploadSpeed ?? 0;
          activeCount++;
        } else if (t.status === 'completed') completedCount++;
        else if (t.status === 'paused') pausedCount++;
      }
      return { totalSpeed, totalUploadSpeed, activeCount, completedCount, pausedCount, totalCount: s.tasks.length };
    },
  },

  actions: {
    async init() {
      if (this.initialized) return;
      this.initialized = true;
      this.addLog('帆船 Sailboat 多线程下载引擎内核初始化完成', 'info');
      if (isTauri) {
        await this.restoreLogs();
        await this.loadFromBackend();
        await this.loadSettingsFromBackend();
        await api.subscribeEvents((tid, ev: BackendEvent) => this.onBackendEvent(tid, ev));
        this.startMissingFileWatcher();
        // 回到前台时立刻重查一次（巡检之外的即时补充）；注册失败不影响巡检
        void api
          .onWindowFocus((focused) => {
            if (focused) void this.checkMissingFiles();
          })
          .catch(() => {});
        this.addLog('已连接本地下载内核（Tauri IPC）', 'info');
        this.startClashWatcher();
      } else {
        // 浏览器 dev 模式：演示数据 + 模拟节拍
        this.tasks = MOCK_TASKS.map((t) => ({ ...t }));
        this.clash = { checking: false, ok: true, latencyMs: 18 };
        this.addLog('DHT 路由表加载就绪: 488 个节点已加入分布式网络', 'info');
        this.addLog('加载现有下载任务队列 (共 8 个任务)', 'info');
        this.startSimulation();
      }
      this.startSpeedTicker();
      this.applyTheme();
    },

    /** Clash 链路巡检：立即一次 + 每 30s 复检（对齐 v2 周期） */
    async startClashWatcher() {
      const check = async () => {
        this.clash.checking = true;
        try {
          const r = await api.testClashProxy(this.settings.proxyPort);
          this.clash = {
            checking: false,
            ok: r.ok,
            latencyMs: r.latency_ms,
          };
        } catch {
          this.clash = { checking: false, ok: false, latencyMs: null };
        }
      };
      await check();
      setInterval(check, 30000);
    },

    async loadFromBackend() {
      const list = await api.listTasks();
      this.tasks = list.map(backendToTask);
    },

    async loadSettingsFromBackend() {
      try {
        const raw = await api.getSettings();
        const num = (k: string, d: number) => {
          const v = raw[k] !== undefined ? parseFloat(raw[k]) : NaN;
          return Number.isFinite(v) ? v : d;
        };
        this.settings = {
          ...this.settings,
          // 空字符串（首启默认库）回退到默认下载目录，避免建任务写目录失败
          defaultSavePath: raw.save_dir || this.settings.defaultSavePath,
          defaultThreads: num('segments', this.settings.defaultThreads),
          globalDownloadLimit: num('global_limit_bps', this.settings.globalDownloadLimit * 1024) / 1024,
          dhtEnabled: (raw.bt_enable_dht ?? 'true') === 'true',
          btPort: num('bt_listen_port', this.settings.btPort),
          btTrackers: raw.bt_extra_trackers ?? this.settings.btTrackers,
          proxyPort: num('proxy_port', this.settings.proxyPort),
          browserTakeoverEnabled:
            (raw.browser_takeover_enabled ?? 'true') === 'true',
          browserTakeoverPort: num('browser_takeover_port', this.settings.browserTakeoverPort),
          browserTakeoverToken: raw.browser_takeover_token ?? '',
          engine: raw.engine || this.settings.engine,
          ghproxyPrefix: raw.ghproxy_prefix || this.settings.ghproxyPrefix,
          kkgithubHost: raw.kkgithub_host || this.settings.kkgithubHost,
          maxConcurrent: num('max_concurrent', this.settings.maxConcurrent),
          soundEnabled: (raw.sound_enabled ?? 'true') === 'true',
          autoOpen: (raw.auto_open ?? 'false') === 'true',
          miniWidgetEnabled: (raw.mini_widget_enabled ?? 'true') === 'true',
          miniWidgetActiveOnly: (raw.mini_widget_active_only ?? 'false') === 'true',
          globalUploadLimit: num('bt_upload_limit_bps', this.settings.globalUploadLimit * 1024) / 1024,
          classifyEnabled: (raw.classify_enabled ?? 'true') === 'true',
          categoryDirs: {
            archive: raw.dir_archive ?? '',
            app: raw.dir_app ?? '',
            video: raw.dir_video ?? '',
            doc: raw.dir_doc ?? '',
          },
          theme: (raw.theme_dark ?? 'true') === 'false' ? 'light' : 'dark',
        };
        this.settings.turtleMode = this.settings.globalDownloadLimit === 1024;
      } catch {
        // 设置读取失败保持默认
      }
    },

    /** 浏览器 dev 模式：800ms 模拟节拍（对齐设计稿模拟引擎） */
    startSimulation() {
      setInterval(() => {
        let totalCurrentSpeed = 0;
        for (const t of this.tasks) {
          if (t.status !== 'downloading') continue;
          const maxSpeed = this.settings.turtleMode ? 1024 * 1024 : 35 * 1024 * 1024;
          const variance = (Math.random() - 0.48) * 0.2;
          const base = t.speed > 0 ? t.speed : 15 * 1024 * 1024;
          const newSpeed = Math.max(500000, Math.min(maxSpeed, Math.floor(base * (1 + variance))));
          totalCurrentSpeed += newSpeed;
          const delta = Math.floor(newSpeed * 0.8);
          const newDownloaded = Math.min(t.totalSize, t.downloadedSize + delta);
          t.speed = newSpeed;
          t.downloadedSize = newDownloaded;
          // 分段顺序填充
          const remaining = t.segments.filter((s) => s.downloadedBytes < s.endByte - s.startByte);
          const segDelta = Math.floor(delta / (remaining.length || 1));
          for (const seg of t.segments) {
            const segTotal = seg.endByte - seg.startByte;
            if (seg.downloadedBytes >= segTotal) {
              seg.status = 'completed';
              seg.speed = 0;
              continue;
            }
            seg.downloadedBytes = Math.min(segTotal, seg.downloadedBytes + segDelta);
            const isDone = seg.downloadedBytes >= segTotal;
            seg.status = isDone ? 'completed' : 'active';
            seg.speed = isDone ? 0 : Math.floor(newSpeed / (t.segments.length || 1));
          }
          if (newDownloaded >= t.totalSize) {
            t.status = 'completed';
            t.speed = 0;
            t.downloadedSize = t.totalSize;
            t.completedAt = Date.now();
            this.addLog(`任务 [${t.name}] 下载完成！校验和已自动校验成功。`, 'info', t.id);
          }
        }
        this.speedHistory = [...this.speedHistory.slice(1), totalCurrentSpeed];
      }, 800);
    },

    onBackendEvent(tid: string, ev: BackendEvent) {
      if (ev.Log) {
        const [lv, msg] = ev.Log;
        const level = lv === 'Warn' ? 'warn' : lv === 'Error' ? 'error' : 'info';
        this.addLog(msg, level, tid);
        return;
      }
      const t = this.tasks.find((x) => x.id === tid);
      if (ev.Progress) {
        if (t) {
          t.downloadedSize = ev.Progress.downloaded;
          t.speed = ev.Progress.speed_bps;
          if (ev.Progress.total > 0) t.totalSize = ev.Progress.total;
          // 真实逐段字节（后端从 .part 读取），分块矩阵据此着色；
          // 单流/BT 不上报分段快照，清掉旧值避免矩阵停留在上一次分段的状态
          const segBytes = ev.Progress.segments?.length ? ev.Progress.segments : undefined;
          t.segmentBytes = segBytes;
          // 状态广播漏网兜底：有进度事件流动 = 引擎正在传输
          if (t.status !== 'completed' && t.status !== 'paused') t.status = 'downloading';
          t.segments = segBytes
            ? segmentsFromBytes(t.totalSize, segBytes)
            : deriveSegments(t.totalSize, t.downloadedSize, t.segments.length || t.threads);
        }
        return;
      }
      if (ev.NameResolved) {
        if (t) t.name = ev.NameResolved;
        return;
      }
      if (ev.BtProgress) {
        if (t) {
          t.downloadedSize = ev.BtProgress.downloaded;
          t.totalSize = ev.BtProgress.total;
          t.speed = ev.BtProgress.down_bps;
          t.uploadSpeed = ev.BtProgress.up_bps;
          if (t.status !== 'completed' && t.status !== 'paused') t.status = 'downloading';
          // BT 诊断信息：详情面板据此显示真实 peer 状态（0% 时用来定位卡点）
          t.bt = {
            peersLive: ev.BtProgress.peers_live,
            peersConnecting: ev.BtProgress.peers_connecting,
            peersQueued: ev.BtProgress.peers_queued,
            peersSeen: ev.BtProgress.peers_seen,
            peersSeeders: ev.BtProgress.peers_seeders,
            peersDead: ev.BtProgress.peers_dead,
            uploaded: ev.BtProgress.uploaded,
            etaSecs: ev.BtProgress.eta_secs,
            dhtNodes: ev.BtProgress.dht_nodes + ev.BtProgress.dht_nodes_v6,
            engineError: ev.BtProgress.engine_error,
          };
        }
        if (ev.BtProgress.dht_nodes > 0) this.dhtNodes = ev.BtProgress.dht_nodes;
        return;
      }
      if (ev.Status) {
        // 管理器状态迁移广播：waiting/downloading/paused/completed/error/cancelled
        if (t) {
          const map: Record<string, DownloadTask['status']> = {
            queued: 'waiting',
            downloading: 'downloading',
            paused: 'paused',
            completed: 'completed',
            failed: 'error',
            cancelled: 'cancelled',
          };
          t.status = map[ev.Status] ?? t.status;
        }
        return;
      }
      if (ev.Finished) {
        // 引擎收尾：以最新后端状态为准刷新该任务
        api
          .listTasks()
          .then((list) => {
            const bt = list.find((x) => x.id === tid);
            if (!bt) return;
            const idx = this.tasks.findIndex((x) => x.id === tid);
            if (idx >= 0) this.tasks[idx] = backendToTask(bt);
          })
          .catch(() => {});
        if (ev.Finished.ok) {
          this.playDoneSound();
          if (this.settings.autoOpen) api.openDir(tid).catch(() => {});
        } else if (ev.Finished.reason) {
          this.addToast(`任务失败: ${ev.Finished.reason}`, 'error');
        }
      }
    },

    /** 波形节拍：固定 500ms 采样聚合速度——空闲时平线在 0 基线，波形永远"活" */
    startSpeedTicker() {
      setInterval(() => {
        this.speedHistory = [
          ...this.speedHistory.slice(1),
          this.aggregateStats.totalSpeed,
        ];
      }, 500);
    },

    /** 文件存在性巡检：立即一次 + 每 20s 复检。
     *  只对已完成任务做 stat，开销可忽略；不依赖窗口焦点事件，也不做目录监听。 */
    startMissingFileWatcher() {
      void this.checkMissingFiles();
      setInterval(() => void this.checkMissingFiles(), 20000);
    },

    applyTheme() {
      if (this.settings.theme === 'dark') document.documentElement.classList.add('dark');
      else document.documentElement.classList.remove('dark');
    },

    addLog(message: string, level: EngineLog['level'] = 'info', taskId?: string) {
      const ts = new Date();
      this.logs.unshift({
        id: Math.random().toString(36).substring(2, 9),
        timestamp: ts.toLocaleTimeString('zh-CN', { hour12: false }),
        level,
        message,
        taskId,
      });
      if (this.logs.length > 200) this.logs.length = 200;
      // 落盘（ISO 时间戳便于跨天检索；消息压成单行）
      if (isTauri) {
        logBuf.push(`${ts.toISOString()}\t${level}\t${message.replace(/[\r\n]+/g, ' ')}`);
        logTimer ??= setTimeout(flushLogBuf, 1000);
      }
    },

    /** 启动时读回日志尾部（文件旧→新 → 界面新在前）；解析失败的行跳过 */
    async restoreLogs() {
      if (!isTauri) return;
      try {
        const lines = await api.readLogTail(200);
        const restored: EngineLog[] = [];
        for (const line of lines) {
          const [ts, lv, ...rest] = line.split('\t');
          const message = rest.join('\t');
          if (!ts || !lv || !message) continue;
          if (lv !== 'info' && lv !== 'warn' && lv !== 'error' && lv !== 'debug') continue;
          restored.push({
            id: Math.random().toString(36).substring(2, 9),
            timestamp: new Date(ts).toLocaleTimeString('zh-CN', { hour12: false }),
            level: lv,
            message,
          });
        }
        restored.reverse();
        this.logs = [...restored, ...this.logs];
      } catch {
        // 读回失败不影响运行
      }
    },

    addToast(text: string, type: ToastMessage['type'] = 'success') {
      const id = Math.random().toString(36).substring(2, 9);
      this.toasts.push({ id, type, text });
      setTimeout(() => this.dismissToast(id), 2800);
    },

    /** 完成提示音：Web Audio 合成的柔和双音（无音频依赖；音频不可用时静默跳过）。 */
    playDoneSound() {
      if (!this.settings.soundEnabled) return;
      try {
        const ctx = audioCtx ?? (audioCtx = new AudioContext());
        if (ctx.state === 'suspended') void ctx.resume();
        const t0 = ctx.currentTime;
        [880, 1174.7].forEach((freq, i) => {
          const osc = ctx.createOscillator();
          const gain = ctx.createGain();
          const start = t0 + i * 0.14;
          osc.type = 'sine';
          osc.frequency.value = freq;
          gain.gain.setValueAtTime(0, start);
          gain.gain.linearRampToValueAtTime(0.12, start + 0.02);
          gain.gain.exponentialRampToValueAtTime(0.0001, start + 0.22);
          osc.connect(gain).connect(ctx.destination);
          osc.start(start);
          osc.stop(start + 0.25);
        });
      } catch {
        // 音频设备不可用：提示音非关键功能，忽略
      }
    },

    /** 预热音频上下文：需在用户手势内调用一次，否则自动播放策略会拦截后续提示音。 */
    prewarmAudio() {
      try {
        const ctx = audioCtx ?? (audioCtx = new AudioContext());
        if (ctx.state === 'suspended') void ctx.resume();
      } catch {
        // 忽略
      }
    },

    dismissToast(id: string) {
      this.toasts = this.toasts.filter((t) => t.id !== id);
    },

    async toggleTaskStatus(id: string) {
      const t = this.tasks.find((x) => x.id === id);
      if (!t) return;
      if (t.status === 'downloading') {
        t.status = 'paused';
        t.speed = 0;
        if (isTauri) await api.pause(id);
        this.addLog('任务已暂停', 'info', id);
      } else if (t.status === 'paused' || t.status === 'error' || t.status === 'waiting') {
        t.status = 'downloading';
        t.errorMessage = undefined;
        if (isTauri) await api.resume(id);
        this.addLog('任务已恢复连接并开始分配多线程分块', 'info', id);
      }
    },

    async deleteTask(id: string, deleteFiles = false) {
      if (isTauri) await api.remove(id, deleteFiles);
      else if (deleteFiles) {
        // 浏览器演示模式不落盘，仅移除记录
      }
      this.tasks = this.tasks.filter((t) => t.id !== id);
      this.addLog(deleteFiles ? '任务与源文件已删除' : '任务已被移除', 'warn', id);
    },

    async openFile(id: string) {
      if (!isTauri) {
        this.addToast('浏览器演示模式不支持打开文件', 'info');
        return;
      }
      try {
        await api.openFile(id);
      } catch (e) {
        // 打不开多半是文件已被删除/移动：就地标记，不必等下一次校验
        if (!this.missingFileIds.includes(id)) this.missingFileIds.push(id);
        this.addToast(`${String(e)}，已改为打开所在文件夹`, 'info');
        await this.openFolder(id);
      }
    },

    /** 校验已完成任务的落地文件是否还在（只做 stat，可频繁调用） */
    async checkMissingFiles() {
      if (!isTauri) return;
      try {
        const ids = await api.checkMissingFiles();
        const added = ids.filter((id) => !this.missingFileIds.includes(id));
        this.missingFileIds = ids;
        if (added.length > 0) {
          this.addLog(`检测到 ${added.length} 个任务的落地文件已不存在`, 'warn');
        }
      } catch {
        // 校验失败不影响主流程
      }
    },

    async openFolder(id: string) {
      if (!isTauri) {
        this.addToast('浏览器演示模式不支持打开文件夹', 'info');
        return;
      }
      try {
        await api.openDir(id);
      } catch (e) {
        this.addToast(`打开文件夹失败: ${String(e)}`, 'error');
      }
    },

    /** 对已有任务切换 Clash 通道：取消当前传输 → 翻转 use_clash → 同源重建（断点续传保留） */
    async toggleTaskClash(task: DownloadTask) {
      if (!isTauri) {
        this.addToast('浏览器演示模式不支持切换通道', 'info');
        return;
      }
      const next = !task.useClash;
      await api.cancel(task.id);
      // 等引擎退出（最多 10s）
      for (let i = 0; i < 100; i++) {
        const list = await api.listTasks();
        const t = list.find((x) => x.id === task.id);
        if (!t || t.status !== 'downloading') break;
        await new Promise((r) => setTimeout(r, 100));
      }
      await api.remove(task.id, false);
      const newId = await api.createHttpTask({
        urls: [task.url],
        name: task.name,
        saveDir: task.savePath,
        segments: task.threads,
        limitBps: task.limitBps ?? undefined,
        useClash: next,
      });
      const list = await api.listTasks();
      const idx = this.tasks.findIndex((x) => x.id === task.id);
      const bt = list.find((x) => x.id === newId);
      if (bt && idx >= 0) this.tasks[idx] = backendToTask(bt);
      this.addLog(
        next ? '已切换为 Clash 代理通道，断点续传中' : '已切换为直连通道，断点续传中',
        'info',
        newId,
      );
    },

    async restartTask(id: string) {
      // 重新下载：后端清断点从零开始（HTTP）/ 重新校验（BT），任务 id 不变
      if (isTauri) {
        try {
          await api.restartTask(id);
          await this.loadFromBackend();
          this.addLog('任务已重新开始下载', 'info', id);
          this.addToast('已重新开始下载', 'info');
        } catch (e) {
          this.addToast(`重新下载失败: ${String(e)}`, 'error');
        }
      } else {
        const t = this.tasks.find((x) => x.id === id);
        if (t) {
          t.status = 'downloading';
          t.downloadedSize = 0;
          t.speed = 15000000;
          t.errorMessage = undefined;
        }
        this.addLog('重新发起下载任务', 'info', id);
      }
    },

    async pauseAll() {
      for (const t of this.tasks.filter((x) => x.status === 'downloading')) {
        t.status = 'paused';
        t.speed = 0;
        if (isTauri) await api.pause(t.id);
      }
      this.addLog('全局操作：已暂停全部进行中的任务', 'info');
    },

    async resumeAll() {
      for (const t of this.tasks.filter((x) => x.status === 'paused')) {
        t.status = 'downloading';
        if (isTauri) await api.resume(t.id);
      }
      this.addLog('全局操作：已恢复队列中所有暂停的任务', 'info');
    },

    async clearCompleted() {
      const completed = this.tasks.filter((t) => t.status === 'completed');
      for (const t of completed) {
        if (isTauri) await api.remove(t.id);
      }
      this.tasks = this.tasks.filter((t) => t.status !== 'completed');
      this.addLog('已清除所有已完成任务记录', 'info');
    },

    async addTask(payload: NewTaskPayload) {
      if (isTauri) {
        let newId: string | undefined;
        if (payload.isTorrent) {
          newId = await api.createBtTask({ source: payload.url, saveDir: payload.savePath ?? this.settings.defaultSavePath });
        } else {
          newId = await api.createHttpTask({
            urls: [payload.url, ...(payload.mirrors ?? [])],
            name: payload.name,
            saveDir: payload.savePath ?? this.settings.defaultSavePath,
            segments: payload.threads ?? this.settings.defaultThreads,
            limitBps: payload.limitBps,
            useClash: payload.useClash ?? false,
          });
        }
        // autoStart=false：创建后立即暂停（引擎默认入队即启动）
        if (payload.autoStart === false && newId) await api.pause(newId);
        await this.loadFromBackend();
      } else {
        const size = payload.totalSize ?? Math.floor(Math.random() * 2000000000 + 100000000);
        const threads = payload.threads ?? this.settings.defaultThreads;
        const category = payload.category ?? getFileCategory(payload.name);
        const segs: TaskSegment[] = [];
        const chunk = Math.floor(size / threads);
        for (let i = 0; i < threads; i++) {
          segs.push({
            id: i + 1,
            startByte: i * chunk,
            endByte: i === threads - 1 ? size : (i + 1) * chunk,
            downloadedBytes: 0,
            speed: 0,
            latencyMs: 18,
            status: 'idle',
          });
        }
        this.tasks.unshift({
          id: `task-${Date.now()}`,
          name: payload.name,
          url: payload.url,
          category,
          status: payload.autoStart !== false ? 'downloading' : 'paused',
          totalSize: size,
          downloadedSize: 0,
          speed: payload.autoStart !== false ? 12000000 : 0,
          threads,
          segments: segs,
          createdAt: Date.now(),
          savePath: payload.savePath ?? this.settings.defaultSavePath,
          isTorrent: payload.isTorrent,
          priority: 'normal',
          kind: payload.isTorrent ? 'bt' : 'http',
          useClash: payload.useClash ?? false,
        });
      }
      this.addLog(`成功创建新下载任务: ${payload.name}`, 'info');
    },

    async updateSettings(partial: Partial<AppSettings>) {
      const prev = { ...this.settings };
      this.settings = { ...prev, ...partial };
      this.applyTheme();
      if (!isTauri) return;
      try {
        if (partial.defaultSavePath !== undefined) await api.setSetting('save_dir', partial.defaultSavePath);
        if (partial.defaultThreads !== undefined) await api.setSetting('segments', String(partial.defaultThreads));
        if (partial.globalDownloadLimit !== undefined) {
          // 走统一命令：对正在下载的任务立即生效（HTTP 共享限速器 + BT 会话）
          const bps = Math.max(0, Math.round(partial.globalDownloadLimit * 1024));
          await api.setGlobalDownloadLimit(bps);
        }
        if (partial.theme !== undefined) await api.setSetting('theme_dark', String(partial.theme === 'dark'));
        if (partial.dhtEnabled !== undefined) await api.setSetting('bt_enable_dht', String(partial.dhtEnabled));
        if (partial.btPort !== undefined) await api.setSetting('bt_listen_port', String(partial.btPort));
        if (partial.btTrackers !== undefined) await api.setSetting('bt_extra_trackers', partial.btTrackers);
        if (partial.proxyPort !== undefined) await api.setSetting('proxy_port', String(partial.proxyPort));
        if (partial.browserTakeoverEnabled !== undefined)
          await api.setSetting('browser_takeover_enabled', String(partial.browserTakeoverEnabled));
        if (partial.browserTakeoverPort !== undefined)
          await api.setSetting('browser_takeover_port', String(partial.browserTakeoverPort));
        if (partial.browserTakeoverToken !== undefined)
          await api.setSetting('browser_takeover_token', partial.browserTakeoverToken);
        if (partial.engine !== undefined) await api.setSetting('engine', partial.engine);
        if (partial.ghproxyPrefix !== undefined)
          await api.setSetting('ghproxy_prefix', partial.ghproxyPrefix);
        if (partial.kkgithubHost !== undefined)
          await api.setSetting('kkgithub_host', partial.kkgithubHost);
        if (partial.maxConcurrent !== undefined) {
          const applied = await api.setMaxParallel(Math.max(1, Math.round(partial.maxConcurrent)));
          this.settings.maxConcurrent = applied;
        }
        if (partial.soundEnabled !== undefined)
          await api.setSetting('sound_enabled', String(partial.soundEnabled));
        if (partial.autoOpen !== undefined) await api.setSetting('auto_open', String(partial.autoOpen));
        if (partial.miniWidgetEnabled !== undefined || partial.miniWidgetActiveOnly !== undefined) {
          if (partial.miniWidgetEnabled !== undefined)
            await api.setSetting('mini_widget_enabled', String(partial.miniWidgetEnabled));
          if (partial.miniWidgetActiveOnly !== undefined)
            await api.setSetting('mini_widget_active_only', String(partial.miniWidgetActiveOnly));
          // 立即按新策略生效（控件可能正显示着）
          await api.refreshMiniWidget();
        }
        if (partial.globalUploadLimit !== undefined) {
          const bps = Math.max(0, Math.round(partial.globalUploadLimit * 1024));
          await api.setBtUploadLimit(bps);
        }
        if (partial.classifyEnabled !== undefined)
          await api.setSetting('classify_enabled', String(partial.classifyEnabled));
        if (partial.categoryDirs !== undefined) {
          await api.setSetting('dir_archive', partial.categoryDirs.archive);
          await api.setSetting('dir_app', partial.categoryDirs.app);
          await api.setSetting('dir_video', partial.categoryDirs.video);
          await api.setSetting('dir_doc', partial.categoryDirs.doc);
        }
      } catch (e) {
        this.addToast(`设置保存失败: ${String(e)}`, 'error');
      }
    },

    async toggleTurtleMode() {
      const next = !this.settings.turtleMode;
      this.settings.turtleMode = next;
      this.addLog(next ? '乌龟限速模式已开启 (全局限速 1 MB/s)' : '乌龟限速模式已关闭 (全速下载)', 'warn');
      if (isTauri) await api.setGlobalDownloadLimit(next ? 1_048_576 : 0);
    },
  },
});
