<script setup lang="ts">
// 任务详情侧栏：右侧抽屉 + 分标签展示。
// 数据分两部分：
//  - 实时字段（大小/速度/状态）直接用 store 里的任务对象，随事件流更新；
//  - 文件清单、镜像源、BT peer 走 task_detail_extra 命令轮询（BT 才有 peer）。
import { computed, onBeforeUnmount, ref, watch } from 'vue';
import {
  Check,
  CheckCircle2,
  Copy,
  ExternalLink,
  FolderOpen,
  Pause,
  X,
} from 'lucide-vue-next';
import { useAppStore } from '../stores/app';
import SegmentPipe from './SegmentPipe.vue';
import { api, isTauri } from '../lib/bridge';
import { formatBytes, formatDate, formatEta, formatSpeed } from '../utils/format';
import type { DownloadTask } from '../types';

const props = defineProps<{ task: DownloadTask | null }>();
const emit = defineEmits<{ (e: 'close'): void }>();

const store = useAppStore();

type Tab = 'detail' | 'files' | 'sources' | 'segments' | 'peers';
const activeTab = ref<Tab>('detail');

const extra = ref<{
  sources: string[];
  files: { name: string; length: number; downloaded: number }[];
  peers: { addr: string; client: string | null; state: string; kind: string | null; fetched: number; uploaded: number }[];
}>({ sources: [], files: [], peers: [] });

const samples = ref<number[]>([]);
const nowTick = ref(Date.now());
let dataTimer: ReturnType<typeof setInterval> | null = null;
let sampleTimer: ReturnType<typeof setInterval> | null = null;
let tickTimer: ReturnType<typeof setInterval> | null = null;

const isBt = computed(() => props.task?.kind === 'bt');

const tabs = computed(() => {
  const t = props.task;
  if (!t) return [] as { id: Tab; label: string }[];
  const list: { id: Tab; label: string }[] = [{ id: 'detail', label: '下载详情' }];
  if (t.kind === 'bt') {
    list.push({ id: 'files', label: `文件 (${extra.value.files.length})` });
    list.push({ id: 'peers', label: `节点 (${extra.value.peers.length})` });
  } else {
    list.push({ id: 'files', label: '文件 (1)' });
    list.push({ id: 'sources', label: `镜像源 (${extra.value.sources.length})` });
    list.push({ id: 'segments', label: `分块 (${t.segments.length})` });
  }
  return list;
});

const percent = computed(() => {
  const t = props.task;
  if (!t) return 0;
  if (t.totalSize <= 0) return t.status === 'completed' ? 100 : 0;
  return Math.min(100, Math.floor((t.downloadedSize / t.totalSize) * 100));
});

const statusText = computed(() => {
  const t = props.task;
  if (!t) return '';
  switch (t.status) {
    case 'completed':
      return '下载已完成';
    case 'downloading':
      return '正在下载';
    case 'paused':
      return '已暂停';
    case 'error':
      return t.errorMessage || '下载异常';
    case 'cancelled':
      return '已取消';
    default:
      return '等待开始';
  }
});

const statusTone = computed(() => {
  const s = props.task?.status;
  if (s === 'completed') return 'text-emerald-600 dark:text-emerald-400';
  if (s === 'error') return 'text-rose-500';
  if (s === 'downloading') return 'text-blue-600 dark:text-blue-400';
  return 'text-slate-500 dark:text-slate-400';
});

const sourceLabel = computed(() => {
  const t = props.task;
  if (!t) return '';
  if (t.kind === 'bt') return t.url.startsWith('magnet:') ? 'BT 磁力链接' : 'BT 种子文件';
  return extra.value.sources.length > 1 ? `HTTPS 多源镜像` : 'HTTPS';
});

const elapsedText = computed(() => {
  const t = props.task;
  if (!t) return '--';
  const end = t.status === 'downloading' ? nowTick.value : (t.completedAt ?? nowTick.value);
  const secs = Math.max(0, Math.floor((end - t.createdAt) / 1000));
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  if (h > 0) return `${h} 小时 ${m} 分`;
  if (m > 0) return `${m} 分 ${s} 秒`;
  return `${s} 秒`;
});

const etaText = computed(() => {
  const t = props.task;
  if (!t) return '--';
  if (t.status === 'completed') return '已完成';
  if (t.kind === 'bt' && t.bt?.etaSecs != null) return formatEta(t.bt.etaSecs, 1);
  return formatEta(Math.max(0, t.totalSize - t.downloadedSize), t.speed);
});

const peakSpeed = computed(() => (samples.value.length ? Math.max(...samples.value) : 0));

/** 速度曲线：把样本归一化到 0..100 × 0..40 的坐标 */
const chartPath = computed(() => {
  const data = samples.value;
  if (data.length < 2) return '';
  const max = Math.max(peakSpeed.value, 1);
  const step = 100 / Math.max(1, data.length - 1);
  return data
    .map((v, i) => `${i === 0 ? 'M' : 'L'} ${(i * step).toFixed(2)} ${(40 - (v / max) * 38).toFixed(2)}`)
    .join(' ');
});

const copied = ref(false);

async function copyUrl() {
  const url = props.task?.url;
  if (!url) return;
  try {
    await navigator.clipboard.writeText(url);
    copied.value = true;
    setTimeout(() => (copied.value = false), 1200);
  } catch {
    store.addToast('复制失败：剪贴板不可用', 'error');
  }
}

async function loadExtra() {
  const task = props.task;
  if (!task || !isTauri) return;
  try {
    extra.value = await api.taskDetailExtra(task.id);
  } catch {
    // 详情数据拿不到不影响主体展示（任务可能刚结束或引擎未创建）
  }
}

function resetTimers() {
  for (const t of [dataTimer, sampleTimer, tickTimer]) if (t) clearInterval(t);
  dataTimer = sampleTimer = tickTimer = null;
}

watch(
  () => props.task?.id,
  (id) => {
    resetTimers();
    samples.value = [];
    extra.value = { sources: [], files: [], peers: [] };
    if (!id) return;
    activeTab.value = 'detail';
    void loadExtra();
    nowTick.value = Date.now();
    // 文件/peer 每 2s 刷新（peer 会持续变化）；速度曲线每秒采样一次
    dataTimer = setInterval(loadExtra, 2000);
    sampleTimer = setInterval(() => {
      const t = props.task;
      if (t?.status !== 'downloading') return;
      samples.value = [...samples.value.slice(-59), t.speed];
    }, 1000);
    tickTimer = setInterval(() => (nowTick.value = Date.now()), 1000);
  },
  { immediate: true },
);

onBeforeUnmount(resetTimers);

/** 微矩阵：把每个分段的真实已下字节铺成小格子，而不是按总进度臆造 */
const pieceMap = computed(() => {
  const t = props.task;
  if (!t) return null;
  const segCount = Math.max(1, t.segments.length);
  const bytes = t.segmentBytes ?? [];
  // 总格子数控制在 200~400，兼顾信息密度与渲染开销
  const perSeg = Math.max(4, Math.floor(320 / segCount));
  if (!t.totalSize || segCount === 0) return null;
  const segLen = Math.floor(t.totalSize / segCount);
  if (segLen <= 0) return null;
  const cellBytes = Math.max(1, Math.floor(segLen / perSeg));
  const cells: ('done' | 'active' | 'idle')[] = [];
  for (let s = 0; s < segCount; s++) {
    const got = bytes[s] ?? 0;
    for (let c = 0; c < perSeg; c++) {
      const from = c * cellBytes;
      if (got >= from + cellBytes) cells.push('done');
      else if (got > from) cells.push('active');
      else cells.push('idle');
    }
  }
  const done = cells.filter((c) => c === 'done').length;
  return { cells, perSeg, cellBytes, total: cells.length, done };
});

function segClass(status: string) {
  if (status === 'completed') return 'bg-blue-500 dark:bg-blue-400';
  if (status === 'active') return 'bg-sky-400';
  return 'bg-slate-200 dark:bg-slate-700';
}
</script>

<template>
  <aside
    v-if="task"
    class="flex h-full w-[420px] shrink-0 flex-col overflow-hidden border-l border-slate-200 bg-white dark:border-slate-800 dark:bg-slate-900"
  >
    <!-- 头部 -->
    <header class="flex items-start gap-3 border-b border-slate-100 px-4 py-3.5 dark:border-slate-800">
      <div class="flex h-9 w-9 shrink-0 items-center justify-center rounded-lg border border-amber-500/30 bg-amber-500/10 font-mono text-[9px] font-bold uppercase text-amber-600 dark:text-amber-400">
        {{ (task.name.split('.').pop() || '').slice(0, 4) }}
      </div>
      <div class="min-w-0 flex-1">
        <h3 class="truncate text-[13px] font-semibold text-slate-900 dark:text-slate-100" :title="task.name">
          {{ task.name }}
        </h3>
        <p class="mt-0.5 truncate font-mono text-[10px] text-slate-400">
          {{ sourceLabel }} · {{ formatBytes(task.totalSize) }} · {{ task.threads }} 线程
        </p>
      </div>
      <button
        class="cursor-pointer rounded-md p-1 text-slate-400 transition-colors hover:bg-slate-100 hover:text-slate-700 dark:hover:bg-slate-800 dark:hover:text-slate-200"
        title="关闭"
        @click="emit('close')"
      >
        <X class="h-4 w-4" />
      </button>
    </header>

    <!-- 状态与总进度 -->
    <div class="space-y-2 border-b border-slate-100 px-4 py-3 dark:border-slate-800">
      <div class="flex items-center justify-between text-xs">
        <span class="flex items-center gap-1.5 font-semibold" :class="statusTone">
          <CheckCircle2 v-if="task.status === 'completed'" class="h-3.5 w-3.5" />
          <Pause v-else-if="task.status === 'paused'" class="h-3.5 w-3.5" />
          {{ statusText }}
        </span>
        <span class="font-mono font-bold tabular-nums text-slate-700 dark:text-slate-200">{{ percent }}%</span>
      </div>
      <SegmentPipe :task="task" />
    </div>

    <!-- 标签 -->
    <nav class="flex shrink-0 gap-4 border-b border-slate-100 px-4 dark:border-slate-800">
      <button
        v-for="t in tabs"
        :key="t.id"
        class="cursor-pointer border-b-2 py-2 text-[11px] font-medium transition-colors"
        :class="
          activeTab === t.id
            ? 'border-blue-500 text-blue-600 dark:text-blue-400'
            : 'border-transparent text-slate-500 hover:text-slate-700 dark:text-slate-400 dark:hover:text-slate-200'
        "
        @click="activeTab = t.id"
      >
        {{ t.label }}
      </button>
    </nav>

    <div class="min-h-0 flex-1 overflow-y-auto px-4 py-3">
      <!-- 下载详情 -->
      <div v-if="activeTab === 'detail'" class="space-y-3">
        <div class="grid grid-cols-2 gap-2">
          <div class="rounded-lg border border-slate-200 p-2.5 dark:border-slate-800">
            <div class="text-[10px] text-slate-400">实时下载速度</div>
            <div class="mt-0.5 font-mono text-sm font-bold text-slate-800 dark:text-slate-100">
              {{ formatSpeed(task.status === 'downloading' ? task.speed : 0) }}
            </div>
            <div class="text-[10px] text-slate-400">峰值 {{ formatSpeed(peakSpeed) }}</div>
          </div>
          <div class="rounded-lg border border-slate-200 p-2.5 dark:border-slate-800">
            <div class="text-[10px] text-slate-400">已下载 / 总大小</div>
            <div class="mt-0.5 font-mono text-sm font-bold text-slate-800 dark:text-slate-100">
              {{ formatBytes(task.downloadedSize) }}
            </div>
            <div class="text-[10px] text-slate-400">
              共 {{ formatBytes(task.totalSize) }} · 剩 {{ formatBytes(Math.max(0, task.totalSize - task.downloadedSize)) }}
            </div>
          </div>
          <div class="rounded-lg border border-slate-200 p-2.5 dark:border-slate-800">
            <div class="text-[10px] text-slate-400">预计剩余 / 已用时间</div>
            <div class="mt-0.5 font-mono text-sm font-bold text-slate-800 dark:text-slate-100">{{ etaText }}</div>
            <div class="text-[10px] text-slate-400">已用 {{ elapsedText }}</div>
          </div>
          <div class="rounded-lg border border-slate-200 p-2.5 dark:border-slate-800">
            <div class="text-[10px] text-slate-400">
              {{ isBt ? '已上传 / ETA' : '连接通道 / 线程' }}
            </div>
            <div class="mt-0.5 font-mono text-sm font-bold text-slate-800 dark:text-slate-100">
              {{ isBt ? formatBytes(task.bt?.uploaded ?? 0) : `${task.threads} 活跃线程` }}
            </div>
            <div class="text-[10px] text-slate-400">
              {{ task.useClash ? '经 Clash 代理' : '直连' }}
            </div>
          </div>
        </div>

        <div class="rounded-lg border border-slate-200 p-2.5 dark:border-slate-800">
          <div class="flex items-center justify-between text-[10px] text-slate-400">
            <span>实时速度曲线</span>
            <span class="font-mono">峰值 {{ formatSpeed(peakSpeed) }}</span>
          </div>
          <svg v-if="chartPath" viewBox="0 0 100 40" preserveAspectRatio="none" class="mt-2 h-16 w-full">
            <path :d="`${chartPath} L 100 40 L 0 40 Z`" class="fill-blue-500/10" />
            <path :d="chartPath" fill="none" stroke-width="1" class="stroke-blue-500" vector-effect="non-scaling-stroke" />
          </svg>
          <div v-else class="mt-2 flex h-16 items-center justify-center text-[10px] text-slate-400">
            下载开始后显示
          </div>
        </div>

        <div class="rounded-lg border border-slate-200 p-2.5 text-[10px] dark:border-slate-800">
          <div class="flex justify-between text-slate-400">
            <span>保存目录</span>
            <span class="font-mono">{{ task.savePath }}</span>
          </div>
          <div class="mt-1 flex justify-between text-slate-400">
            <span>创建时间</span>
            <span class="font-mono">{{ formatDate(task.createdAt) }}</span>
          </div>
        </div>
      </div>

      <!-- 文件 -->
      <div v-else-if="activeTab === 'files'" class="space-y-2">
        <div v-if="isBt && extra.files.length" class="space-y-2">
          <div v-for="f in extra.files" :key="f.name" class="rounded-lg border border-slate-200 p-2.5 dark:border-slate-800">
            <div class="flex items-center justify-between gap-2">
              <span class="truncate font-mono text-[11px] text-slate-700 dark:text-slate-200" :title="f.name">{{ f.name }}</span>
              <span class="shrink-0 font-mono text-[10px] text-slate-400">{{ formatBytes(f.length) }}</span>
            </div>
            <div class="mt-1.5 h-1 overflow-hidden rounded-full bg-slate-100 dark:bg-slate-800">
              <div class="h-full bg-blue-500" :style="{ width: `${f.length ? Math.min(100, (f.downloaded / f.length) * 100) : 0}%` }" />
            </div>
          </div>
        </div>
        <div v-else-if="isBt" class="py-8 text-center text-[11px] text-slate-400">
          任务启动后才能列出种子内的文件
        </div>
        <div v-else class="rounded-lg border border-slate-200 p-2.5 dark:border-slate-800">
          <div class="flex items-center justify-between gap-2">
            <span class="truncate font-mono text-[11px] text-slate-700 dark:text-slate-200">{{ task.name }}</span>
            <span class="shrink-0 font-mono text-[10px] text-slate-400">{{ formatBytes(task.totalSize) }}</span>
          </div>
          <div class="mt-1.5 h-1 overflow-hidden rounded-full bg-slate-100 dark:bg-slate-800">
            <div class="h-full bg-blue-500" :style="{ width: `${percent}%` }" />
          </div>
        </div>
      </div>

      <!-- 镜像源 -->
      <div v-else-if="activeTab === 'sources'" class="space-y-2">
        <div v-if="!extra.sources.length" class="py-8 text-center text-[11px] text-slate-400">没有额外镜像源</div>
        <div
          v-for="(s, i) in extra.sources"
          :key="s"
          class="flex items-center gap-2 rounded-lg border border-slate-200 p-2.5 dark:border-slate-800"
        >
          <span
            class="shrink-0 rounded px-1.5 py-0.5 font-mono text-[9px]"
            :class="i === 0 ? 'bg-blue-500/15 text-blue-600 dark:text-blue-400' : 'bg-slate-100 text-slate-500 dark:bg-slate-800 dark:text-slate-400'"
          >
            {{ i === 0 ? '主源' : `镜像 ${i}` }}
          </span>
          <span class="min-w-0 flex-1 truncate font-mono text-[10px] text-slate-600 dark:text-slate-300" :title="s">{{ s }}</span>
        </div>
      </div>

      <!-- 分块：微矩阵 -->
      <div v-else-if="activeTab === 'segments'" class="space-y-3">
        <div class="flex items-center justify-between text-[11px] text-slate-500 dark:text-slate-400">
          <span>
            线程 {{ task.segments.length }} · 完成
            {{ task.segments.filter((s) => s.status === 'completed').length }} · 活跃
            {{ task.segments.filter((s) => s.status === 'active').length }}
          </span>
          <span class="font-mono">{{ percent }}%</span>
        </div>

        <div v-if="pieceMap" class="rounded-lg border border-slate-200 p-2.5 dark:border-slate-800">
          <div class="flex items-center justify-between text-[10px] text-slate-400">
            <span>Piece Map</span>
            <span class="font-mono">{{ percent }}%</span>
          </div>
          <div class="mt-2 grid gap-[3px]" :style="{ gridTemplateColumns: `repeat(${pieceMap.perSeg}, minmax(0, 1fr))` }">
            <span
              v-for="(c, i) in pieceMap.cells"
              :key="i"
              class="aspect-square rounded-[2px]"
              :class="
                c === 'done'
                  ? 'bg-blue-500 dark:bg-blue-400'
                  : c === 'active'
                    ? 'bg-sky-400'
                    : 'bg-slate-200 dark:bg-slate-700'
              "
            />
          </div>
          <div class="mt-2 flex items-center justify-between font-mono text-[10px] text-slate-400">
            <span>{{ pieceMap.done }} / {{ pieceMap.total }} 分块</span>
            <span>单块 ≈ {{ formatBytes(pieceMap.cellBytes) }}</span>
          </div>
          <div class="mt-1.5 flex items-center gap-3 text-[10px] text-slate-400">
            <span class="flex items-center gap-1"><i class="h-2 w-2 rounded-[2px] bg-blue-500" />已完成</span>
            <span class="flex items-center gap-1"><i class="h-2 w-2 rounded-[2px] bg-sky-400" />传输中</span>
            <span class="flex items-center gap-1"><i class="h-2 w-2 rounded-[2px] bg-slate-200 dark:bg-slate-700" />等待</span>
          </div>
        </div>
        <div v-else class="py-8 text-center text-[11px] text-slate-400">下载开始后显示分块矩阵</div>
      </div>

      <!-- 节点（BT） -->
      <div v-else-if="activeTab === 'peers'" class="space-y-3">
        <div class="grid grid-cols-4 gap-2 text-center">
          <div class="rounded-lg border border-slate-200 p-2 dark:border-slate-800">
            <div class="font-mono text-sm font-bold text-slate-800 dark:text-slate-100">{{ task.bt?.peersLive ?? 0 }}</div>
            <div class="text-[10px] text-slate-400">已连接</div>
          </div>
          <div class="rounded-lg border border-slate-200 p-2 dark:border-slate-800">
            <div class="font-mono text-sm font-bold text-slate-800 dark:text-slate-100">{{ task.bt?.peersSeen ?? 0 }}</div>
            <div class="text-[10px] text-slate-400">发现的</div>
          </div>
          <div class="rounded-lg border border-slate-200 p-2 dark:border-slate-800">
            <div class="font-mono text-sm font-bold text-slate-800 dark:text-slate-100">{{ task.bt?.peersSeeders ?? 0 }}</div>
            <div class="text-[10px] text-slate-400">做种</div>
          </div>
          <div class="rounded-lg border border-slate-200 p-2 dark:border-slate-800">
            <div class="font-mono text-sm font-bold text-slate-800 dark:text-slate-100">{{ task.bt?.dhtNodes ?? 0 }}</div>
            <div class="text-[10px] text-slate-400">DHT 路由表</div>
          </div>
        </div>

        <p
          v-if="(task.bt?.peersSeen ?? 0) > 0 && (task.bt?.peersLive ?? 0) === 0"
          class="rounded-lg border border-amber-300/40 bg-amber-500/10 px-2.5 py-2 text-[10px] leading-relaxed text-amber-600 dark:text-amber-300"
        >
          已发现 {{ task.bt?.peersSeen }} 个节点但一个都没连上（累计失败 {{ task.bt?.peersDead ?? 0 }} 次）。
          这通常是网络侧拦截了 BitTorrent：DHT/UDP tracker 报文被静默丢弃，或 peer 的 TCP 握手无响应。
          可在 Clash 中为本程序加 DIRECT 直连规则（或临时关闭 TUN）后重试；rutracker 一类站点还需登录下载带 passkey 的种子。
        </p>

        <p v-if="task.bt?.engineError" class="rounded-lg border border-rose-500/30 bg-rose-500/10 px-2.5 py-1.5 text-[10px] text-rose-600 dark:text-rose-400">
          {{ task.bt.engineError }}
        </p>

        <div v-if="!extra.peers.length" class="py-8 text-center text-[11px] text-slate-400">
          暂无已连接节点
        </div>
        <div
          v-for="p in extra.peers"
          :key="p.addr"
          class="rounded-lg border border-slate-200 p-2.5 dark:border-slate-800"
        >
          <div class="flex items-center justify-between gap-2">
            <span class="truncate font-mono text-[11px] text-slate-700 dark:text-slate-200">{{ p.addr }}</span>
            <span class="shrink-0 font-mono text-[10px] text-slate-400">{{ p.kind || p.state }}</span>
          </div>
          <div class="mt-1 flex items-center justify-between font-mono text-[10px] text-slate-400">
            <span class="truncate">{{ p.client || '未知客户端' }}</span>
            <span>↓{{ formatBytes(p.fetched) }} ↑{{ formatBytes(p.uploaded) }}</span>
          </div>
        </div>
      </div>
    </div>

    <!-- 底部操作 -->
    <footer class="flex items-center gap-2 border-t border-slate-100 px-4 py-3 dark:border-slate-800">
      <button
        class="flex flex-1 cursor-pointer items-center justify-center gap-1.5 rounded-lg bg-blue-600 px-3 py-2 text-[11px] font-semibold text-white transition-colors hover:bg-blue-700"
        @click="store.openFolder(task.id)"
      >
        <FolderOpen class="h-3.5 w-3.5" /> 打开文件位置
      </button>
      <button
        class="cursor-pointer rounded-lg border border-slate-200 p-2 text-slate-500 transition-colors hover:bg-slate-100 dark:border-slate-700 dark:text-slate-400 dark:hover:bg-slate-800"
        title="打开文件"
        @click="store.openFile(task.id)"
      >
        <ExternalLink class="h-3.5 w-3.5" />
      </button>
      <button
        class="cursor-pointer rounded-lg border border-slate-200 p-2 text-slate-500 transition-colors hover:bg-slate-100 dark:border-slate-700 dark:text-slate-400 dark:hover:bg-slate-800"
        title="复制链接"
        @click="copyUrl"
      >
        <Check v-if="copied" class="h-3.5 w-3.5 text-emerald-500" />
        <Copy v-else class="h-3.5 w-3.5" />
      </button>
    </footer>
  </aside>
</template>