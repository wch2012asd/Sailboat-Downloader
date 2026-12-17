<script setup lang="ts">
// 任务流列表：状态×格式筛选条 + 任务卡片（扩展名徽标/分段流管/行内操作/展开遥测架）
import { onBeforeUnmount, onMounted, ref } from 'vue';
import {
  Play, Pause, RotateCw, FolderOpen, Trash2, Copy, ChevronDown, ChevronRight,
  CheckCircle2, Check, Film, Archive, Package, FileText, Magnet, Archive as ArchiveIcon,
  Pencil, FileWarning, Loader2, AlertCircle, Clock,
} from 'lucide-vue-next';
import EditTaskModal from './EditTaskModal.vue';
import SegmentPipe from './SegmentPipe.vue';
import LadderIcon from './LadderIcon.vue';
import { useAppStore } from '../stores/app';
import { api, isTauri } from '../lib/bridge';
import { formatBytes, formatSpeed, formatEta, formatDate } from '../utils/format';
import type { DownloadTask, TaskCategory, ViewFilter } from '../types';

const props = defineProps<{ drawerOpen?: boolean }>();
const store = useAppStore();
// 详情改由右侧栏展示：卡片只发出选中事件
const emit = defineEmits<{ (e: 'select', task: DownloadTask): void }>();
const copiedHash = ref<string | null>(null);
const ctxMenu = ref<{ x: number; y: number; task: DownloadTask } | null>(null);
const deleteConfirm = ref<{ task: DownloadTask; deleteFiles: boolean } | null>(null);
const editingTask = ref<DownloadTask | null>(null);

onMounted(() => document.addEventListener('click', closeCtx));
onBeforeUnmount(() => document.removeEventListener('click', closeCtx));

function onCardClick(e: MouseEvent, task: DownloadTask) {
  // 卡片里的操作按钮自己处理点击，不触发侧栏切换
  if ((e.target as HTMLElement).closest('button')) return;
  emit('select', task);
}
function onCardDblClick(e: MouseEvent, task: DownloadTask) {
  if ((e.target as HTMLElement).closest('button')) return;
  emit('select', task);
}

function openCtx(e: MouseEvent, task: DownloadTask) {
  // 边缘防溢出：菜单尺寸约 160x90
  const x = Math.min(e.clientX, window.innerWidth - 170);
  const y = Math.min(e.clientY, window.innerHeight - 100);
  ctxMenu.value = { x, y, task };
}
function closeCtx() {
  ctxMenu.value = null;
}
function ctxOpenFile(task: DownloadTask) {
  ctxMenu.value = null;
  store.openFile(task.id);
}
function ctxOpenFolder(task: DownloadTask) {
  ctxMenu.value = null;
  store.openFolder(task.id);
}
function ctxEdit(task: DownloadTask) {
  ctxMenu.value = null;
  editingTask.value = task;
}
function askDelete(task: DownloadTask) {
  deleteConfirm.value = { task, deleteFiles: false };
}
async function confirmDelete() {
  if (!deleteConfirm.value) return;
  const { task, deleteFiles } = deleteConfirm.value;
  deleteConfirm.value = null;
  await store.deleteTask(task.id, deleteFiles);
}

const VIEW_FILTERS: { id: ViewFilter; label: string }[] = [
  { id: 'all', label: '全部' },
  { id: 'downloading', label: '下载中' },
  { id: 'completed', label: '已完成' },
  { id: 'paused', label: '暂停/排队' },
];

const CATEGORY_FILTERS: { id: TaskCategory | 'all'; label: string }[] = [
  { id: 'all', label: '全部格式' },
  { id: 'archive', label: '镜像压缩' },
  { id: 'software', label: '应用程序' },
  { id: 'video', label: '影视视频' },
  { id: 'torrent', label: 'BT磁力' },
  { id: 'document', label: '文档' },
];

function fileBadge(category: TaskCategory, filename: string) {
  const ext = filename.split('.').pop()?.toUpperCase() || 'FILE';
  switch (category) {
    case 'video':
      return { ext, color: 'from-purple-500/15 to-indigo-500/15 border-purple-500/30 text-purple-600 dark:text-purple-400', icon: Film };
    case 'archive':
      return { ext, color: 'from-amber-500/15 to-orange-500/15 border-amber-500/30 text-amber-600 dark:text-amber-400', icon: Archive };
    case 'software':
      return { ext, color: 'from-blue-500/15 to-sky-500/15 border-blue-500/30 text-blue-600 dark:text-blue-400', icon: Package };
    case 'torrent':
      return { ext, color: 'from-teal-500/15 to-emerald-500/15 border-teal-500/30 text-teal-600 dark:text-teal-400', icon: Magnet };
    default:
      return { ext, color: 'from-emerald-500/15 to-teal-500/15 border-emerald-500/30 text-emerald-600 dark:text-emerald-400', icon: FileText };
  }
}


function progressText(task: DownloadTask) {
  return task.totalSize > 0
    ? Math.min(100, Math.floor((task.downloadedSize / task.totalSize) * 100)) + '%'
    : formatBytes(task.downloadedSize);
}

function statusIcon(task: DownloadTask) {
  switch (task.status) {
    case 'completed':
      return CheckCircle2;
    case 'downloading':
      return Loader2;
    case 'paused':
      return Pause;
    case 'error':
    case 'cancelled':
      return AlertCircle;
    default:
      return Clock;
  }
}

function statusTone(task: DownloadTask) {
  switch (task.status) {
    case 'completed':
      return 'text-emerald-600 dark:text-emerald-400';
    case 'downloading':
      return 'text-blue-600 dark:text-blue-400';
    case 'error':
    case 'cancelled':
      return 'text-rose-500';
    default:
      return 'text-slate-400 dark:text-slate-500';
  }
}

function statusTitle(task: DownloadTask) {
  switch (task.status) {
    case 'completed':
      return '已完成';
    case 'downloading':
      return '下载中';
    case 'paused':
      return '已暂停';
    case 'error':
      return task.errorMessage || '下载失败';
    case 'cancelled':
      return '已取消';
    default:
      return '等待开始';
  }
}

async function copyUrl(task: DownloadTask) {
  if (!task.url) {
    store.addToast('该任务没有可复制的链接（旧任务记录可能缺少 URL）', 'error');
    return;
  }
  try {
    await navigator.clipboard.writeText(task.url);
    store.addToast('下载链接已复制到剪贴板', 'info');
  } catch {
    store.addToast('复制失败：剪贴板不可用', 'error');
  }
}

async function copyHash(hash: string) {
  await navigator.clipboard.writeText(hash);
  copiedHash.value = hash;
  setTimeout(() => (copiedHash.value = null), 1500);
}
</script>

<template>
  <div class="flex flex-1 flex-col overflow-hidden px-5 pb-5 select-none">
    <!-- 筛选条：状态 × 格式 -->
    <div class="mb-3 flex flex-wrap items-center justify-between gap-3 border-b border-slate-200 pb-2 dark:border-slate-800/80">
      <div class="flex items-center gap-1 rounded-xl border border-slate-200 bg-slate-200/60 p-1 text-xs dark:border-slate-800 dark:bg-slate-900">
        <button
          v-for="item in VIEW_FILTERS"
          :key="item.id"
          class="cursor-pointer rounded-lg px-3 py-1.5 font-medium transition-all"
          :class="
            store.viewFilter === item.id
              ? 'bg-white font-semibold text-slate-900 shadow-xs dark:bg-slate-800 dark:text-slate-100'
              : 'text-slate-600 hover:text-slate-900 dark:text-slate-400 dark:hover:text-slate-200'
          "
          @click="store.viewFilter = item.id"
        >
          {{ item.label }}
        </button>
      </div>

      <div class="flex items-center gap-1.5 overflow-x-auto text-xs">
        <button
          v-for="cat in CATEGORY_FILTERS"
          :key="cat.id"
          class="cursor-pointer rounded-lg px-2.5 py-1 text-xs transition-colors"
          :class="
            store.categoryFilter === cat.id
              ? 'border border-blue-500/30 bg-blue-500/15 font-semibold text-blue-600 dark:text-blue-400'
              : 'text-slate-600 hover:bg-slate-200/60 hover:text-slate-900 dark:text-slate-400 dark:hover:bg-slate-800/60 dark:hover:text-slate-200'
          "
          @click="store.categoryFilter = cat.id"
        >
          {{ cat.label }}
        </button>
      </div>
    </div>

    <!-- 任务卡片流 -->
    <div class="flex-1 space-y-2 overflow-y-auto pr-1">
      <div
        v-if="store.filteredTasks.length === 0"
        class="flex h-64 flex-col items-center justify-center rounded-2xl border border-dashed border-slate-300 bg-white/50 p-8 text-center dark:border-slate-800 dark:bg-transparent"
      >
        <ArchiveIcon class="mb-2 h-10 w-10 text-slate-400 dark:text-slate-600" />
        <div class="text-xs font-semibold text-slate-700 dark:text-slate-300">没有匹配的下载任务</div>
        <p class="mt-1 max-w-xs text-[11px] text-slate-400">点击上方“新建任务”按钮，体验高并发多线程极速拉取。</p>
      </div>

      <div
        v-for="task in store.filteredTasks"
        :key="task.id"
        class="cursor-pointer overflow-hidden rounded-2xl border transition-all"
        @click="onCardClick($event, task)"
        @dblclick="onCardDblClick($event, task)"
        @contextmenu.prevent="openCtx($event, task)"
        :class="
          task.status === 'downloading'
            ? 'border-blue-400/80 bg-white shadow-md ring-1 ring-blue-500/20 dark:border-blue-500/30 dark:bg-slate-900/70 dark:ring-blue-500/10'
            : task.status === 'completed'
              ? 'border-slate-200/90 bg-white shadow-2xs dark:border-slate-800/80 dark:bg-slate-900/80'
              : 'border-slate-200/90 bg-white/90 shadow-2xs dark:border-slate-800/60 dark:bg-slate-900/50'
        "
      >
        <!-- 卡片主面 -->
        <div class="flex flex-col justify-between gap-3 px-3.5 py-2.5 lg:flex-row lg:items-center">
          <!-- 左：徽标与名称 -->
          <div class="flex min-w-0 items-center gap-3 lg:flex-[2_1_0%]">
            <div
              class="flex h-9 w-9 shrink-0 flex-col items-center justify-center rounded-xl border bg-gradient-to-br shadow-xs"
              :class="fileBadge(task.category, task.name).color"
            >
              <component :is="fileBadge(task.category, task.name).icon" class="h-3.5 w-3.5" />
              <span class="mt-0.5 text-[9px] font-extrabold uppercase tracking-tighter font-mono">
                {{ fileBadge(task.category, task.name).ext.slice(0, 4) }}
              </span>
            </div>

            <div class="min-w-0 flex-1">
              <div class="flex min-w-0 items-center gap-2">
                <h3 class="truncate text-xs font-semibold text-slate-900 dark:text-slate-100" :title="task.name">
                  {{ task.name }}
                </h3>
                <span
                  v-if="task.isTorrent"
                  class="flex h-5 w-5 shrink-0 items-center justify-center rounded-md border border-teal-500/30 bg-teal-500/15 text-teal-600 dark:text-teal-400"
                  title="BT 任务（磁力 / 种子）"
                >
                  <Magnet class="h-3 w-3" />
                </span>
                <span
                  v-if="task.useClash"
                  class="flex h-5 w-5 shrink-0 items-center justify-center rounded-md border border-emerald-500/30 bg-emerald-500/15 text-emerald-600 dark:text-emerald-400"
                  :title="`经 Clash 本地代理 127.0.0.1:${store.settings.proxyPort} 下载`"
                >
                  <LadderIcon class="h-3 w-3" />
                </span>
                <span
                  v-if="store.missingFileIds.includes(task.id)"
                  class="flex h-5 w-5 shrink-0 items-center justify-center rounded-md border border-rose-500/30 bg-rose-500/15 text-rose-600 dark:text-rose-400"
                  title="文件缺失：落地文件已不在磁盘上（可能被删除或移动），需要重新下载"
                >
                  <FileWarning class="h-3 w-3" />
                </span>
              </div>
              <div class="mt-0.5 flex items-center gap-2 truncate font-mono text-[11px] text-slate-500 dark:text-slate-400">
                <span class="max-w-xs truncate">{{ task.url || task.savePath }}</span>
                <span>·</span>
                <span>{{ formatBytes(task.totalSize) }}</span>
                <span>·</span>
                <span>{{ task.threads }} 线程</span>
              </div>
            </div>
          </div>

          <!-- 中：侧栏打开时分段流管移入侧栏，这里只保留状态图标 + 百分比 -->
          <div v-if="props.drawerOpen" class="flex shrink-0 items-center gap-1.5 font-mono text-xs tabular-nums">
            <component
              :is="statusIcon(task)"
              class="h-3.5 w-3.5 shrink-0"
              :class="[statusTone(task), task.status === 'downloading' ? 'animate-spin' : '']"
              :title="statusTitle(task)"
            />
            <span class="font-bold text-slate-800 dark:text-slate-200">{{ progressText(task) }}</span>
            <span v-if="task.status === 'downloading' && task.speed > 0" class="text-[11px] font-semibold text-blue-600 dark:text-blue-400">
              {{ formatSpeed(task.speed) }}
            </span>
          </div>

          <!-- 中：分段流管（与左侧按 1:2 分配，宽屏时封顶 w-72） -->
          <div v-else class="w-full space-y-1.5 lg:w-auto lg:min-w-[120px] lg:max-w-72 lg:flex-[1_1_0%]">
            <div class="flex items-center justify-between font-mono text-xs tabular-nums">
              <div class="flex items-center gap-1.5">
                <component
                  :is="statusIcon(task)"
                  class="h-3.5 w-3.5 shrink-0"
                  :class="[statusTone(task), task.status === 'downloading' ? 'animate-spin' : '']"
                  :title="statusTitle(task)"
                />
                <span class="font-bold text-slate-800 dark:text-slate-200">{{ progressText(task) }}</span>
                <span v-if="task.status === 'downloading' && task.speed > 0" class="text-[11px] font-semibold text-blue-600 dark:text-blue-400">
                  {{ formatSpeed(task.speed) }}
                </span>
              </div>
              <span class="text-[10px] text-slate-500 dark:text-slate-400">
                {{
                  task.status === 'downloading'
                    ? task.totalSize > 0
                      ? `剩 ${formatEta(task.totalSize - task.downloadedSize, task.speed)}`
                      : formatBytes(task.downloadedSize)
                    : formatBytes(task.downloadedSize)
                }}
              </span>
            </div>

            <SegmentPipe :task="task" />
          </div>

          <!-- 右：行内操作 -->
          <div class="flex shrink-0 items-center gap-1 self-end lg:self-center">
            <button
              v-if="task.status === 'completed'"
              class="flex cursor-pointer items-center gap-1 rounded-lg border border-emerald-500/20 bg-emerald-500/10 px-2.5 py-1.5 text-xs font-semibold text-emerald-600 transition-colors hover:bg-emerald-500/20 dark:text-emerald-400"
              title="打开文件"
              @click="store.openFile(task.id)"
            >
              <FolderOpen class="h-3.5 w-3.5" /><span>打开</span>
            </button>
            <button
              v-else-if="task.status === 'error'"
              class="flex cursor-pointer items-center gap-1 rounded-lg border border-amber-500/20 bg-amber-500/10 px-2.5 py-1.5 text-xs font-semibold text-amber-600 transition-colors hover:bg-amber-500/20 dark:text-amber-400"
              @click="store.restartTask(task.id)"
            >
              <RotateCw class="h-3.5 w-3.5" /><span>重试</span>
            </button>
            <button
              v-else
              class="flex cursor-pointer items-center gap-1 rounded-lg px-3 py-1.5 text-xs font-semibold transition-all"
              :class="
                task.status === 'downloading'
                  ? 'border border-slate-200 bg-slate-100 text-slate-700 hover:bg-slate-200 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-300 dark:hover:bg-slate-700'
                  : 'bg-blue-600 text-white shadow-xs hover:bg-blue-500'
              "
              :title="task.status === 'downloading' ? '暂停' : '继续'"
              @click="store.toggleTaskStatus(task.id)"
            >
              <Pause v-if="task.status === 'downloading'" class="h-3 w-3 fill-current" />
              <Play v-else class="h-3 w-3 fill-current" />
              <span>{{ task.status === 'downloading' ? '暂停' : '继续' }}</span>
            </button>

            <button
              title="打开文件夹"
              class="cursor-pointer rounded-lg p-1.5 text-slate-400 transition-colors hover:bg-slate-100 hover:text-slate-700 dark:hover:bg-slate-800 dark:hover:text-slate-200"
              @click.stop="store.openFolder(task.id)"
            >
              <FolderOpen class="h-3.5 w-3.5" />
            </button>

            <button
              title="复制原始链接"
              class="cursor-pointer rounded-lg p-1.5 text-slate-400 transition-colors hover:bg-slate-100 hover:text-slate-700 dark:hover:bg-slate-800 dark:hover:text-slate-200"
              @click="copyUrl(task)"
            >
              <Copy class="h-3.5 w-3.5" />
            </button>

            <button
              title="删除任务"
              class="cursor-pointer rounded-lg p-1.5 text-slate-400 transition-colors hover:bg-rose-50 hover:text-rose-600 dark:hover:bg-rose-950/30 dark:hover:text-rose-400"
              @click.stop="askDelete(task)"
            >
              <Trash2 class="h-3.5 w-3.5" />
            </button>

            <button
              title="查看任务详情"
              class="cursor-pointer rounded-lg p-1.5 text-slate-400 transition-colors hover:bg-slate-100 hover:text-slate-700 dark:hover:bg-slate-800 dark:hover:text-slate-200"
              @click.stop="emit('select', task)"
            >
              <ChevronRight class="h-3.5 w-3.5" />
            </button>
          </div>
        </div>

      </div>
    </div>

    <!-- 右键菜单：仅打开文件 / 打开文件夹 -->
    <div
      v-if="ctxMenu"
      class="fixed z-50 w-44 animate-in rounded-lg border border-slate-200 bg-white/95 py-1 text-xs shadow-xl backdrop-blur-xl duration-100 dark:border-slate-700/80 dark:bg-slate-900/95"
      :style="{ left: `${ctxMenu.x}px`, top: `${ctxMenu.y}px` }"
      @click.stop
    >
      <button
        class="flex w-full cursor-pointer items-center gap-2 px-3 py-1.5 text-left text-slate-700 transition-colors hover:bg-blue-600 hover:text-white dark:text-slate-300"
        @click.stop="ctxOpenFile(ctxMenu.task)"
      >
        <FileText class="h-3 w-3" /><span>打开文件</span>
      </button>
      <button
        class="flex w-full cursor-pointer items-center gap-2 px-3 py-1.5 text-left text-slate-700 transition-colors hover:bg-blue-600 hover:text-white dark:text-slate-300"
        @click.stop="ctxOpenFolder(ctxMenu.task)"
      >
        <FolderOpen class="h-3 w-3" /><span>打开文件夹</span>
      </button>
      <button
        v-if="!ctxMenu.task.isTorrent"
        class="flex w-full cursor-pointer items-center gap-2 px-3 py-1.5 text-left text-slate-700 transition-colors hover:bg-blue-600 hover:text-white dark:text-slate-300"
        @click.stop="ctxEdit(ctxMenu.task)"
      >
        <Pencil class="h-3 w-3" /><span>编辑任务</span>
      </button>
      <button
        class="flex w-full cursor-pointer items-center gap-2 px-3 py-1.5 text-left text-slate-700 transition-colors hover:bg-blue-600 hover:text-white dark:text-slate-300"
        @click.stop="store.restartTask(ctxMenu.task.id); closeCtx()"
      >
        <RotateCw class="h-3 w-3" /><span>重新下载</span>
      </button>
      <button
        class="flex w-full cursor-pointer items-center gap-2 px-3 py-1.5 text-left text-slate-700 transition-colors hover:bg-blue-600 hover:text-white dark:text-slate-300"
        @click.stop="copyUrl(ctxMenu.task); closeCtx()"
      >
        <Copy class="h-3 w-3" /><span>复制下载链接</span>
      </button>
      <button
        class="flex w-full cursor-pointer items-center gap-2 px-3 py-1.5 text-left text-slate-700 transition-colors hover:bg-blue-600 hover:text-white dark:text-slate-300"
        @click.stop="store.toggleTaskClash(ctxMenu.task); closeCtx()"
      >
        <LadderIcon class="h-3 w-3" /><span>{{ ctxMenu.task.useClash ? '切换为直连' : '切换为 Clash 代理' }}</span>
      </button>
    </div>

    <!-- 删除确认窗 -->
    <div
      v-if="deleteConfirm"
      class="fixed inset-0 z-50 flex select-none items-center justify-center bg-slate-900/50 p-4 backdrop-blur-xs"
      @mousedown.self="deleteConfirm = null"
    >
      <div
        class="w-full max-w-sm rounded-xl border border-slate-200 bg-white p-5 text-sm shadow-2xl transition-all dark:border-slate-800 dark:bg-slate-900"
      >
        <h3 class="mb-2 font-bold text-slate-900 dark:text-slate-100">删除下载任务</h3>
        <p class="mb-3 text-xs leading-relaxed text-slate-500 dark:text-slate-400">
          确定删除「{{ deleteConfirm.task.name }}」？任务的进度记录将被移除。
        </p>
        <label
          class="mb-4 flex cursor-pointer items-center gap-2 rounded-md border border-slate-200 bg-slate-50 px-3 py-2 text-xs text-slate-700 dark:border-slate-700 dark:bg-slate-800/60 dark:text-slate-300"
          :class="deleteConfirm.task.isTorrent ? 'pointer-events-none opacity-50' : ''"
          :title="deleteConfirm.task.isTorrent ? 'BT 任务文件结构不同，暂不支持源文件删除' : ''"
        >
          <input v-model="deleteConfirm.deleteFiles" type="checkbox" class="h-4 w-4 rounded text-rose-600 focus:ring-0" />
          <span>同时删除已下载的源文件</span>
        </label>
        <div class="flex justify-end gap-2.5">
          <button
            class="cursor-pointer rounded-md px-4 py-2 text-xs font-medium text-slate-600 transition-colors hover:bg-slate-100 dark:text-slate-400 dark:hover:bg-slate-800"
            @click="deleteConfirm = null"
          >
            取消
          </button>
          <button
            class="cursor-pointer rounded-md bg-rose-600 px-4 py-2 text-xs font-semibold text-white transition-colors hover:bg-rose-700"
            @click="confirmDelete"
          >
            删除
          </button>
        </div>
      </div>
    </div>

    <EditTaskModal :task="editingTask" @close="editingTask = null" />
  </div>
</template>
