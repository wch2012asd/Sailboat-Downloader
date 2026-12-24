<script setup lang="ts">
// 外壳：标题栏 → 流速中枢仪表台 → 任务流列表 → 状态栏 → 弹窗族 → Toast
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import { useAppStore } from './stores/app';
import { api, isTauri } from './lib/bridge';
import TitleBar from './components/TitleBar.vue';
import FlowSpeedDial from './components/FlowSpeedDial.vue';
import TaskStreamDeck from './components/TaskStreamDeck.vue';
import TaskDetailDrawer from './components/TaskDetailDrawer.vue';
import StatusBar from './components/StatusBar.vue';
import NewTaskModal from './components/NewTaskModal.vue';
import SettingsModal from './components/SettingsModal.vue';
import LogsModal from './components/LogsModal.vue';
import AboutModal from './components/AboutModal.vue';
import ToastContainer from './components/ToastContainer.vue';

const store = useAppStore();
const isNewTaskOpen = ref(false);
// 右侧任务详情：由列表发出选中事件，抽屉常驻在布局里
const selectedTaskId = ref<string | null>(null);
const selectedTask = computed(() =>
  selectedTaskId.value ? (store.tasks.find((t) => t.id === selectedTaskId.value) ?? null) : null,
);
// 切换筛选标签后，侧栏选中的任务可能已不在当前列表里 → 直接收起
watch([() => store.viewFilter, () => store.categoryFilter], () => {
  selectedTaskId.value = null;
});
const isSettingsOpen = ref(false);
const isLogsOpen = ref(false);
const isAboutOpen = ref(false);
// 浏览器接管送来的链接：打开「新建任务」并预填，等用户确认后才下载
// id 用于把用户「接管 / 交还浏览器」的决定回传给桌面端
const newTaskPrefill = ref<{ id: string; url: string; fileName: string } | null>(null);
let unlistenTakeover: (() => void) | null = null;

function openNewTask() {
  // 弹窗已开着时（多半是接管送来的链接）不清预填，否则用户还没决定的那条接管会被顶掉
  if (!isNewTaskOpen.value) newTaskPrefill.value = null;
  isNewTaskOpen.value = true;
}

function onKeydown(e: KeyboardEvent) {
  const mod = e.ctrlKey || e.metaKey;
  if (!mod) {
    if (e.key === 'Escape') {
      isNewTaskOpen.value = false;
      isSettingsOpen.value = false;
      isLogsOpen.value = false;
      isAboutOpen.value = false;
    }
    return;
  }
  const k = e.key.toLowerCase();
  if (k === 'n') {
    e.preventDefault();
    openNewTask();
  } else if (e.key === ',') {
    e.preventDefault();
    isSettingsOpen.value = true;
  } else if (k === 'r') {
    e.preventDefault();
    store.resumeAll();
  } else if (k === 'p') {
    e.preventDefault();
    store.pauseAll();
  } else if (k === 'l') {
    e.preventDefault();
    isLogsOpen.value = true;
  }
}

onMounted(async () => {
  window.addEventListener('keydown', onKeydown);
  // 桌面应用：全局屏蔽 WebView 默认右键菜单（任务卡自带自定义右键菜单）
  window.addEventListener('contextmenu', (e) => e.preventDefault());
  // 首次交互预热音频上下文（自动播放策略要求播放提示音前存在用户手势）
  window.addEventListener('pointerdown', () => store.prewarmAudio(), { once: true });
  store.init();
  // 任务被删除/清理后，抽屉里指向的对象会消失 → 自动收起
  watch(selectedTask, (t) => {
    if (!t) selectedTaskId.value = null;
  });
  if (isTauri) {
    const { listen } = await import('@tauri-apps/api/event');
    // 悬浮控件的「新建任务」：窗口已被唤起，这里只需弹出对话框
    void listen('ui:new-task', () => openNewTask());
    unlistenTakeover = await listen<{ id: string; url: string; fileName: string }>(
      'takeover:new-task',
      (e) => {
        newTaskPrefill.value = e.payload;
        isNewTaskOpen.value = true;
      },
    );
    // 冷启动被扩展拉起的场景：监听注册之前到达的接管请求暂存在后端，这里取回。
    // 只弹最新一条，其余交还浏览器（和弹窗已被占用时新请求的处置一致）
    try {
      const early = await api.takeoverUiReady();
      for (const item of early.slice(0, -1)) {
        await api.resolveTakeover(item.id, 'browser');
      }
      const latest = early[early.length - 1];
      if (latest) {
        newTaskPrefill.value = latest;
        isNewTaskOpen.value = true;
      }
    } catch {}
  }
});
onBeforeUnmount(() => {
  window.removeEventListener('keydown', onKeydown);
  unlistenTakeover?.();
});
</script>

<template>
  <div
    class="flex h-screen w-screen select-none flex-col overflow-hidden bg-[#f3f4f6] font-sans text-slate-900 antialiased transition-colors dark:bg-slate-950 dark:text-slate-100"
  >
    <TitleBar
      v-model:search-query="store.searchQuery"
      :match-count="store.filteredTasks.length"
      @new-task="openNewTask"
      @open-settings="isSettingsOpen = true"
      @open-logs="isLogsOpen = true"
      @open-about="isAboutOpen = true"
      @resume-all="store.resumeAll()"
      @pause-all="store.pauseAll()"
      @clear-completed="store.clearCompleted()"
    />

    <FlowSpeedDial :on-new-task="openNewTask" />

    <div class="flex min-h-0 flex-1">
      <div class="flex min-h-0 min-w-0 flex-1 flex-col">
        <TaskStreamDeck :drawer-open="!!selectedTask" @select="(t) => (selectedTaskId = t.id)" />
      </div>
      <TaskDetailDrawer :task="selectedTask" @close="selectedTaskId = null" />
    </div>

    <StatusBar
      :total-tasks="store.tasks.length"
      :active-count="store.aggregateStats.activeCount"
      :total-speed="store.aggregateStats.totalSpeed"
      :total-upload-speed="store.aggregateStats.totalUploadSpeed"
      :dht-nodes="store.dhtNodes ?? undefined"
    />

    <NewTaskModal
      :is-open="isNewTaskOpen"
      :prefill="newTaskPrefill"
      @close="
        isNewTaskOpen = false;
        newTaskPrefill = null;
      "
    />
    <SettingsModal :is-open="isSettingsOpen" @close="isSettingsOpen = false" />
    <LogsModal :is-open="isLogsOpen" @close="isLogsOpen = false" @clear-logs="store.logs = []" />
    <AboutModal :is-open="isAboutOpen" @close="isAboutOpen = false" />

    <ToastContainer :toasts="store.toasts" @dismiss="store.dismissToast" />
  </div>
</template>
