<script setup lang="ts">
// 新建下载任务：常规链接 / 磁力 BT / 批量导入 三标签
import { ref, watch } from 'vue';
import { Clipboard, Download, FileUp, Folder, Link2, ListPlus, Magnet, X } from 'lucide-vue-next';
import { useAppStore } from '../stores/app';
import { api, isTauri } from '../lib/bridge';

const props = defineProps<{
  isOpen: boolean;
  prefill?: { id: string; url: string; fileName: string } | null;
}>();
const emit = defineEmits<{ (e: 'close'): void }>();

const store = useAppStore();
const tab = ref<'url' | 'magnet' | 'batch'>('url');
const url = ref('');
const fileName = ref('');
const savePath = ref(store.settings.defaultSavePath);
const threads = ref(store.settings.defaultThreads);
const autoStart = ref(true);
const useClash = ref(false);
const batchUrls = ref('');
const errorMsg = ref('');
// 镜像源（可选，每行一个）：与主链接聚合多源下载同一文件
const mirrors = ref('');
// 预估大小探测状态（输入链接 600ms 防抖后经 HEAD 探测）
const probeState = ref<'idle' | 'probing' | 'done' | 'fail'>('idle');
const probeTotal = ref<number | null>(null);
// fileName 当前值是否属于「自动推导」：自动值可被新链接覆盖，用户手动编辑过则保护
const fileNameAuto = ref(true);
// 浏览器接管请求：用户确认或放弃时都要回传桌面端，扩展据此取消或恢复浏览器那份下载
const takeoverId = ref<string | null>(null);
// 接管送来的原始链接：只有真下了它才算接管（用户可能改成别的链接或切到 BT 标签）
const takeoverUrl = ref('');
let takeoverResolved = false;

/** 记下当前弹窗对应的接管请求 */
function adoptTakeover(p: { id: string; url: string; fileName: string } | null | undefined) {
  takeoverId.value = p?.id ?? null;
  takeoverUrl.value = p?.url ?? '';
  takeoverResolved = false;
}

/** 把用户对浏览器接管的决定告诉桌面端（同一个请求只回传一次） */
async function resolveTakeover(decision: 'takeover' | 'browser' | 'cancel') {
  const id = takeoverId.value;
  if (!id || takeoverResolved) return;
  takeoverResolved = true;
  takeoverId.value = null;
  try {
    await api.resolveTakeover(id, decision);
  } catch {
    // 桌面端已退出：扩展轮询超时会自行把下载还给浏览器
  }
}

/** 「使用浏览器下载」：放弃接管，让浏览器继续下它自己那份 */
function handBackToBrowser() {
  void resolveTakeover('browser');
  emit('close');
}

let probeSeq = 0;
let probeDebounce: ReturnType<typeof setTimeout> | null = null;

/** 链接末段的文件名（去查询串/锚点并解码）；无末段时为空串 */
function urlBaseName(u: string): string {
  const clean = u.split('?')[0].split('#')[0];
  const last = clean.split('/').pop() ?? '';
  try {
    return decodeURIComponent(last);
  } catch {
    return last;
  }
}

/** 预填名是否只是从 URL 猜出来的（未编码或已解码的 URL 末段都算自动，可被探测结果覆盖） */
function isAutoName(name: string, url: string): boolean {
  const clean = url.split('?')[0].split('#')[0];
  const raw = clean.split('/').pop() ?? '';
  return name === urlBaseName(url) || name === raw;
}

watch(
  () => props.isOpen,
  (open) => {
    if (!open) {
      // 关掉弹窗（取消 / X / Esc）= 两边都不下：连同浏览器那份一起取消，否则它会一直卡在暂停态
      void resolveTakeover('cancel');
      return;
    }
    // 每次打开重置表单（上次的链接/文件名不能残留，否则自动取名逻辑被旧值挡住）
    tab.value = 'url';
    url.value = '';
    fileName.value = '';
    fileNameAuto.value = true;
    mirrors.value = '';
    batchUrls.value = '';
    savePath.value = store.settings.defaultSavePath;
    threads.value = store.settings.defaultThreads;
    errorMsg.value = '';
    probeState.value = 'idle';
    probeTotal.value = null;
    adoptTakeover(props.prefill);
    // 浏览器接管送来：预填链接与文件名，由用户确认后再下载。
    // 预填名若与链接末段相同，说明只是从 URL 猜的（GitHub release-assets 这类链接
    // 末段是 GUID，真名在 Content-Disposition 里），保持"自动"让探测结果纠正它。
    if (props.prefill) {
      url.value = props.prefill.url;
      fileName.value = props.prefill.fileName;
      fileNameAuto.value = isAutoName(props.prefill.fileName, props.prefill.url);
    }
  },
);

// 弹窗开着时又来一条接管（连点两个下载）：上一条还没决定就被顶掉，必须把浏览器那份还回去
watch(
  () => props.prefill,
  (next) => {
    if (!props.isOpen) return;
    // 与打开时同一条（或随打开一起变化）已由上面的监听处理
    if ((next?.id ?? null) === takeoverId.value) return;
    // 上一条还没决定就被顶掉：交还浏览器，不丢文件
    void resolveTakeover('browser');
    adoptTakeover(next);
    if (next) {
      url.value = next.url;
      fileName.value = next.fileName;
      fileNameAuto.value = isAutoName(next.fileName, next.url);
    }
  },
);

// 预估大小 + 服务端建议文件名探测：仅常规链接 tab、http(s) 地址
// 勾选 Clash 也重新探测：需要代理的站点（如 GitHub）直连拿不到真文件名
watch([url, tab, useClash], ([val, t]) => {
  if (probeDebounce) clearTimeout(probeDebounce);
  probeState.value = 'idle';
  probeTotal.value = null;
  if (!isTauri || t !== 'url' || !/^https?:\/\//i.test(val.trim())) return;
  const seq = ++probeSeq;
  probeDebounce = setTimeout(async () => {
    probeState.value = 'probing';
    try {
      const meta = await api.probeUrl(val.trim(), useClash.value);
      if (seq !== probeSeq) return; // 期间用户又改了链接：丢弃过期结果
      if (meta) {
        probeTotal.value = meta.total;
        probeState.value = 'done';
        // 服务端给出的真实文件名优先于 URL 推导（仅自动推导时回填）
        if (fileNameAuto.value && meta.filename) {
          fileName.value = meta.filename;
        }
      } else {
        probeState.value = 'fail';
      }
    } catch {
      if (seq === probeSeq) probeState.value = 'fail';
    }
  }, 600);
});

function handleUrlChange(val: string) {
  url.value = val;
  errorMsg.value = '';
  if (fileNameAuto.value) {
    const cleanUrl = val.split('?')[0].split('#')[0];
    const last = cleanUrl.split('/').pop() ?? '';
    if (last && last.includes('.')) {
      fileName.value = urlBaseName(val);
      fileNameAuto.value = true;
    }
  }
}

function formatSize(bytes: number | null): string {
  if (bytes === null || bytes <= 0) return '';
  const units = ['B', 'KB', 'MB', 'GB'];
  let v = bytes;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v.toFixed(v >= 100 || i === 0 ? 0 : 1)} ${units[i]}`;
}

async function pasteClipboard() {
  try {
    const text = await navigator.clipboard.readText();
    if (text) handleUrlChange(text.trim());
  } catch {
    store.addToast('剪贴板读取失败，请手动粘贴', 'error');
  }
}

async function browseFolder() {
  if (!isTauri) {
    savePath.value = 'C:\\Users\\Administrator\\Downloads';
    return;
  }
  try {
    const { open } = await import('@tauri-apps/plugin-dialog');
    const picked = await open({ directory: true, multiple: false, title: '选择下载目录' });
    if (typeof picked === 'string' && picked) savePath.value = picked;
  } catch (e) {
    store.addToast(`目录选择失败: ${String(e)}`, 'error');
  }
}

/** 选择本地 .torrent 文件：直接作为 BT 任务的 source（后端 from_cli_argument 支持文件路径） */
async function pickTorrentFile() {
  if (!isTauri) {
    store.addToast('浏览器演示模式不支持选择文件', 'info');
    return;
  }
  try {
    const { open } = await import('@tauri-apps/plugin-dialog');
    const picked = await open({
      multiple: false,
      title: '选择 Torrent 种子文件',
      filters: [{ name: 'Torrent 种子', extensions: ['torrent'] }],
    });
    if (typeof picked !== 'string' || !picked) return;
    // 系统对话框永远会列出「容器型」条目（Windows 把 .zip 当压缩文件夹），过滤器拦不住它，
    // 所以选中后自己再校验一次，避免建出一个必然解析失败的 BT 任务
    if (!/\.torrent$/i.test(picked)) {
      errorMsg.value = '请选择 .torrent 种子文件';
      store.addToast('选中的不是种子文件，已忽略', 'error');
      return;
    }
    url.value = picked;
    const base = picked.replace(/\\/g, '/').split('/').pop() || 'BT_Torrent_Task';
    fileName.value = base;
    fileNameAuto.value = false;
    errorMsg.value = '';
    // 种子文件名常带站点标记（如 [rutracker-69].torrent），真实名字在元数据里
    try {
      const real = await api.probeTorrentName(picked);
      if (real) fileName.value = real;
    } catch {
      // 解析失败就沿用文件名，仍可手动改
    }
  } catch (e) {
    store.addToast(`选择种子文件失败: ${String(e)}`, 'error');
  }
}

async function submit() {
  try {
    if (tab.value === 'batch') {
      const lines = batchUrls.value.split('\n').map((l) => l.trim()).filter((l) => l.length > 0);
      if (lines.length === 0) {
        errorMsg.value = '请至少输入一条有效的下载链接';
        return;
      }
      if (!savePath.value.trim()) {
        errorMsg.value = '请填写存储目录';
        return;
      }
      for (const line of lines) {
        const name = line.split('?')[0].split('/').pop() || 'downloaded_file';
        await store.addTask({
          name,
          url: line,
          threads: threads.value,
          savePath: savePath.value,
          autoStart: autoStart.value,
          useClash: useClash.value,
        });
      }
      store.addToast(`已批量创建 ${lines.length} 个任务`, 'success');
      // 批量里真有接管那条链接才算接管，否则把浏览器那份下载还回去
      await resolveTakeover(lines.includes(takeoverUrl.value) ? 'takeover' : 'browser');
      emit('close');
      return;
    }

    if (!url.value.trim()) {
      errorMsg.value = '请输入有效的下载地址或磁力链接';
      return;
    }
    if (!savePath.value.trim()) {
      errorMsg.value = '请填写存储目录';
      return;
    }

    const name =
      fileName.value.trim() ||
      (tab.value === 'magnet' ? 'BT_Magnet_Task' : url.value.split('?')[0].split('/').pop() || 'downloaded_package');
    const isTorrent = tab.value === 'magnet' || url.value.startsWith('magnet:') || name.endsWith('.torrent');

    // 镜像源：每行一个，过滤空行/与主链接重复
    const mirrorList = mirrors.value
      .split('\n')
      .map((l) => l.trim())
      .filter((l) => l.length > 0 && l !== url.value.trim());
    const uniqueMirrors = [...new Set(mirrorList)];

    await store.addTask({
      name,
      url: url.value.trim(),
      mirrors: uniqueMirrors.length > 0 ? uniqueMirrors : undefined,
      threads: threads.value,
      savePath: savePath.value,
      isTorrent,
      autoStart: autoStart.value,
      useClash: useClash.value,
    });
    store.addToast(
      isTorrent
        ? `已成功创建 BT 任务: ${name}`
        : `已成功创建任务: ${name}${useClash.value ? '（经 Clash 代理）' : ''}${uniqueMirrors.length > 0 ? `（${uniqueMirrors.length + 1} 个镜像源）` : ''}`,
      'success',
    );
    // 只有真下了接管那条链接才让扩展清掉浏览器副本（用户可能改了链接或切到了 BT 标签）
    await resolveTakeover(url.value.trim() === takeoverUrl.value ? 'takeover' : 'browser');
    emit('close');
  } catch (e) {
    errorMsg.value = `创建失败: ${String(e)}`;
    store.addToast(`创建任务失败: ${String(e)}`, 'error');
  }
}
</script>

<template>
  <div
    v-if="isOpen"
    class="fixed inset-0 z-50 flex select-none items-center justify-center bg-slate-900/50 p-4 backdrop-blur-xs"
    @mousedown.self="emit('close')"
  >
    <div
      class="flex max-h-[90vh] w-full max-w-lg flex-col overflow-hidden rounded-xl border border-slate-200 bg-white shadow-2xl transition-all dark:border-slate-800 dark:bg-slate-900"
    >
      <div class="flex items-center justify-between border-b border-slate-200 px-5 py-4 dark:border-slate-800">
        <h2 class="flex items-center gap-2 text-sm font-bold text-slate-900 dark:text-slate-100">
          <Download class="h-4 w-4 text-blue-600" />
          <span>新建下载任务</span>
        </h2>
        <button
          class="cursor-pointer rounded-md p-1 text-slate-400 transition-colors hover:text-slate-700 dark:hover:text-slate-200"
          @click="emit('close')"
        >
          <X class="h-4 w-4" />
        </button>
      </div>

      <div class="flex gap-2 border-b border-slate-200 px-5 pt-2 text-xs dark:border-slate-800">
        <button
          v-for="t in [
            { id: 'url', label: '常规链接', icon: Link2 },
            { id: 'magnet', label: '磁力链 / BT', icon: Magnet },
            { id: 'batch', label: '批量导入', icon: ListPlus },
          ]"
          :key="t.id"
          type="button"
          class="flex items-center gap-1.5 border-b-2 px-2 pb-2.5 font-medium transition-colors"
          :class="
            tab === t.id
              ? 'border-blue-600 font-semibold text-blue-600 dark:border-blue-600 dark:text-blue-400'
              : 'border-transparent text-slate-500 hover:text-slate-900 dark:hover:text-slate-300'
          "
          @click="tab = t.id as 'url' | 'magnet' | 'batch'"
        >
          <component :is="t.icon" class="h-3.5 w-3.5" />
          <span>{{ t.label }}</span>
        </button>
      </div>

      <form class="space-y-4 overflow-y-auto p-5 text-xs" @submit.prevent="submit">
        <div v-if="tab === 'batch'" class="space-y-1.5">
          <label class="text-[11px] font-semibold text-slate-600 dark:text-slate-400">批量 URL 链接列表 (每行一条)</label>
          <textarea
            v-model="batchUrls"
            rows="4"
            placeholder="https://example.com/file1.zip&#10;https://example.com/file2.zip"
            class="w-full rounded-md border border-slate-200 bg-slate-50 p-2.5 font-mono text-xs text-slate-900 outline-none placeholder:text-slate-400 focus:border-blue-500 dark:border-slate-700 dark:bg-slate-800/60 dark:text-slate-100"
          />
        </div>
        <template v-else>
          <div class="space-y-1.5">
            <div class="flex items-center justify-between">
              <label class="text-[11px] font-semibold text-slate-600 dark:text-slate-400">
                {{ tab === 'magnet' ? '磁力链接 (magnet:?xt=...) 或 Torrent' : '下载链接 (HTTP / HTTPS)' }}
              </label>
              <div class="flex items-center gap-3">
                <button
                  v-if="tab === 'magnet'"
                  type="button"
                  class="flex cursor-pointer items-center gap-1 text-[11px] text-blue-600 hover:underline dark:text-blue-400"
                  @click="pickTorrentFile"
                >
                  <FileUp class="h-3 w-3" /><span>选择 .torrent 文件</span>
                </button>
                <button
                  type="button"
                  class="flex cursor-pointer items-center gap-1 text-[11px] text-blue-600 hover:underline dark:text-blue-400"
                  @click="pasteClipboard"
                >
                  <Clipboard class="h-3 w-3" /><span>粘贴剪贴板</span>
                </button>
              </div>
            </div>
            <input
              type="text"
              :value="url"
              :placeholder="tab === 'magnet' ? 'magnet:?xt=urn:btih:...' : 'https://example.com/release/app-installer-x64.exe'"
              class="h-9 w-full rounded-md border border-slate-200 bg-slate-50 px-3 font-mono text-xs text-slate-900 outline-none placeholder:text-slate-400 focus:border-blue-500 dark:border-slate-700 dark:bg-slate-800/60 dark:text-slate-100"
              @input="handleUrlChange(($event.target as HTMLInputElement).value)"
            />
          </div>

          <div class="space-y-1.5">
            <label class="text-[11px] font-semibold text-slate-600 dark:text-slate-400">文件重命名 (可选)</label>
            <input
              v-model="fileName"
              type="text"
              @input="fileNameAuto = false"
              placeholder="留空自动使用服务器远程文件名"
              class="h-9 w-full rounded-md border border-slate-200 bg-slate-50 px-3 text-xs text-slate-900 outline-none placeholder:text-slate-400 focus:border-blue-500 dark:border-slate-700 dark:bg-slate-800/60 dark:text-slate-100"
            />
          </div>

          <!-- 预估大小 + 镜像源（仅常规链接） -->
          <template v-if="tab === 'url'">
            <p
              v-if="probeState === 'probing'"
              class="text-[11px] text-slate-400"
            >正在探测资源大小…</p>
            <p
              v-else-if="probeState === 'done' && probeTotal"
              class="text-[11px] text-slate-500 dark:text-slate-400"
            >预估大小：<span class="font-mono font-semibold text-blue-600 dark:text-blue-400">{{ formatSize(probeTotal) }}</span></p>

            <div class="space-y-1.5">
              <label class="text-[11px] font-semibold text-slate-600 dark:text-slate-400">镜像源 (可选，每行一个)</label>
              <textarea
                v-model="mirrors"
                rows="2"
                placeholder="同一文件的备用地址，多个源并行加速下载"
                class="w-full rounded-md border border-slate-200 bg-slate-50 p-2.5 font-mono text-xs text-slate-900 outline-none placeholder:text-slate-400 focus:border-blue-500 dark:border-slate-700 dark:bg-slate-800/60 dark:text-slate-100"
              />
            </div>
          </template>
        </template>

        <div class="space-y-1.5">
          <label class="text-[11px] font-semibold text-slate-600 dark:text-slate-400">存储目标目录</label>
          <div class="flex items-center gap-2">
            <input
              v-model="savePath"
              type="text"
              class="h-9 flex-1 rounded-md border border-slate-200 bg-slate-50 px-3 font-mono text-xs text-slate-900 outline-none focus:border-blue-500 dark:border-slate-700 dark:bg-slate-800/60 dark:text-slate-100"
            />
            <button
              type="button"
              title="选择下载文件夹"
              class="flex h-9 items-center gap-1.5 rounded-md border border-slate-200 bg-slate-100 px-3 text-slate-700 transition-colors hover:bg-slate-200 dark:border-slate-700 dark:bg-slate-800 dark:text-slate-300 dark:hover:bg-slate-700"
              @click="browseFolder"
            >
              <Folder class="h-3.5 w-3.5" /><span>浏览</span>
            </button>
          </div>
        </div>

        <div class="grid grid-cols-2 gap-4 pt-1">
          <div class="space-y-1.5">
            <div class="flex items-center justify-between">
              <label class="text-[11px] font-semibold text-slate-600 dark:text-slate-400">并发分块连接数</label>
              <span class="font-mono font-semibold text-blue-600 dark:text-blue-400">{{ threads }} 线程</span>
            </div>
            <input v-model.number="threads" type="range" min="1" max="32" step="1" class="w-full cursor-pointer accent-blue-600" />
          </div>
          <div class="flex items-center gap-2 pt-4">
            <input
              id="autoStartCheck"
              v-model="autoStart"
              type="checkbox"
              class="h-4 w-4 cursor-pointer rounded border-slate-300 text-blue-600 focus:ring-0 dark:border-slate-700"
            />
            <label for="autoStartCheck" class="cursor-pointer text-xs text-slate-700 dark:text-slate-300">创建后立即开始下载</label>
          </div>
        </div>

        <!-- Clash 通道（v2 能力回归：仅 HTTP 任务；BT 走 DHT/Peer 无代理语义） -->
        <label
          v-if="tab !== 'magnet'"
          class="flex cursor-pointer items-center gap-2 rounded-md border border-slate-200 bg-slate-50 px-3 py-2 dark:border-slate-700 dark:bg-slate-800/60"
        >
          <input
            v-model="useClash"
            type="checkbox"
            class="h-4 w-4 cursor-pointer rounded border-slate-300 text-blue-600 focus:ring-0 dark:border-slate-700"
          />
          <span class="text-xs text-slate-700 dark:text-slate-300">
            通过 Clash 本地代理下载
            <span class="text-slate-400">(127.0.0.1:{{ store.settings.proxyPort }})</span>
          </span>
        </label>

        <div
          v-if="errorMsg"
          class="rounded border border-rose-200 bg-rose-50 p-2 text-xs text-rose-600 dark:border-rose-900 dark:bg-rose-950/40 dark:text-rose-400"
        >
          {{ errorMsg }}
        </div>

        <div class="flex items-center justify-end gap-2.5 border-t border-slate-200 pt-3 dark:border-slate-800">
          <button
            v-if="takeoverId"
            type="button"
            class="mr-auto cursor-pointer rounded-md border border-slate-200 px-4 py-2 text-xs font-medium text-slate-600 transition-colors hover:bg-slate-100 dark:border-slate-700 dark:text-slate-300 dark:hover:bg-slate-800"
            @click="handBackToBrowser"
          >
            使用浏览器下载
          </button>
          <button
            type="button"
            class="cursor-pointer rounded-md px-4 py-2 text-xs font-medium text-slate-600 transition-colors hover:bg-slate-100 dark:text-slate-400 dark:hover:bg-slate-800"
            @click="emit('close')"
          >
            取消
          </button>
          <button
            type="submit"
            class="cursor-pointer rounded-md bg-blue-600 px-5 py-2 text-xs font-semibold text-white shadow-xs transition-colors hover:bg-blue-700"
          >
            立即下载
          </button>
        </div>
      </form>
    </div>
  </div>
</template>
