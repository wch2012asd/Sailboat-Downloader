<script setup lang="ts">
// 分段流管：每段一条，按已下字节着色；总大小未知时显示不定态条
import { formatBytes } from '../utils/format';
import type { DownloadTask } from '../types';

defineProps<{ task: DownloadTask }>();
</script>

<template>
  <div
    v-if="task.totalSize <= 0 || task.segments.length === 0"
    class="relative h-3 w-full overflow-hidden rounded-lg border border-slate-200 bg-slate-100 dark:border-slate-700/40 dark:bg-slate-800"
    title="总大小未知（服务器未报告），显示已下载字节"
  >
    <div
      class="h-full rounded-xs bg-sky-500/70 transition-all duration-300"
      :class="task.status === 'downloading' ? 'animate-pulse' : ''"
      :style="{ width: task.status === 'downloading' ? '40%' : '100%' }"
    />
  </div>
  <div
    v-else
    class="flex h-3 w-full gap-[2px] overflow-hidden rounded-lg border border-slate-200 bg-slate-100 p-[2px] dark:border-slate-700/40 dark:bg-slate-800"
  >
    <div
      v-for="seg in task.segments"
      :key="seg.id"
      class="relative h-full flex-1 overflow-hidden rounded-xs bg-slate-200/70 dark:bg-slate-700/40"
      :title="`线程 #${seg.id}: ${Math.min(100, Math.floor((seg.downloadedBytes / ((seg.endByte - seg.startByte) || 1)) * 100))}% (${formatBytes(seg.downloadedBytes)})`"
    >
      <div
        class="h-full transition-all duration-300"
        :class="
          seg.downloadedBytes >= seg.endByte - seg.startByte
            ? 'bg-blue-600 dark:bg-blue-500'
            : seg.status === 'active'
              ? 'animate-pulse bg-sky-500 dark:bg-sky-400'
              : 'bg-transparent'
        "
        :style="{ width: `${Math.min(1, seg.downloadedBytes / ((seg.endByte - seg.startByte) || 1)) * 100}%` }"
      />
    </div>
  </div>
</template>
