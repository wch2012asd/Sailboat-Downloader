// 监听浏览器所有下载 → 转交本机 VortexDL。
// MV3 要求：事件监听必须在 Service Worker 顶层同步注册（不能放在异步回调里，
// 否则 SW 休眠唤醒时会漏掉事件）。
const DEFAULTS = { port: 24556, token: '' };
// 桌面端未运行时连不上本地接口：改用自定义协议拉起，再轮询等它把监听端口起来
const WAKE_URL = 'vortexdl://wake';
const WAKE_INTERVAL_MS = 500;
const WAKE_TIMEOUT_MS = 15000;
// 桌面端弹窗等用户确认：期间浏览器那份保持暂停，轮询到决定再取消或恢复
const DECISION_POLL_MS = 1000;
const DECISION_TIMEOUT_MS = 300000;
// 连续这么多次连不上，就认定桌面端不在了，把下载还给浏览器
const OFFLINE_LIMIT = 3;

chrome.downloads.onCreated.addListener((item) => {
  const u = item.finalUrl || item.url || '';
  // data: 是超链接内联数据，无边界的文件语义，保持浏览器下载
  if (u.startsWith('data:')) return;
  intercept(item, u);
});

// 先暂停再转发：小文件可能在转发完成前下完，导致取消竞态失败、两边各存一份。
// 转发任何一步失败都只走 finish(false)：接管是增值功能，绝不能把浏览器默认下载卡在暂停态。
async function intercept(item, url) {
  try {
    await chrome.downloads.pause(item.id).catch(() => {});
    const { port, token } = await chrome.storage.local.get(DEFAULTS);
    const request = url.startsWith('blob:')
      ? await blobUploadRequest(item, port, token)
      : downloadRequest(url, item.filename, port, token);
    if (!request) {
      await finish(item, false);
      return;
    }
    let { state, data } = await post(request);
    if (state === 'offline') {
      const wakeTab = await wakeApp();
      ({ state, data } = await waitForDesktop(() => post(request)));
      if (wakeTab !== null) chrome.tabs.remove(wakeTab).catch(() => {});
    }
    // 桌面端只是弹窗等确认（pending）：浏览器那份不能提前清掉，等用户决定
    if (state === 'ok' && data && data.pending) {
      await awaitDecision(data.id, item, port, token);
      return;
    }
    await finish(item, state === 'ok');
  } catch {
    await finish(item, false);
  }
}

async function finish(item, forwarded) {
  if (!forwarded) {
    await chrome.downloads.resume(item.id).catch(() => {});
    flash(false);
    return;
  }
  // 转交成功：清掉浏览器侧副本与下载列表记录。
  // blob 下载在内存中瞬间完成，cancel 往往来不及，必须再删文件
  await chrome.downloads.cancel(item.id).catch(() => {});
  await chrome.downloads.removeFile(item.id).catch(() => {});
  await chrome.downloads.erase({ id: item.id }).catch(() => {});
  flash(true);
}

// 普通网络下载：只转发 URL，由桌面端多线程下载
function downloadRequest(url, filename, port, token) {
  return {
    endpoint: `http://127.0.0.1:${port}/api/download`,
    init: {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Token': token },
      body: JSON.stringify({ url, filename }),
    },
  };
}

// 页面内存下载：内容脚本读取 blob 字节回传，再整体上传给桌面端落盘
// （字节只读一次，重试只重发请求）
async function blobUploadRequest(item, port, token) {
  if (item.tabId === undefined || item.tabId < 0) return null;
  const grabbed = await grabBlobFromTab(item);
  const name = grabbed.name || baseName(item.filename) || 'download.bin';
  return {
    endpoint: `http://127.0.0.1:${port}/api/upload?name=${encodeURIComponent(name)}`,
    init: {
      method: 'POST',
      headers: { 'X-Token': token },
      body: new Blob(grabbed.parts.map(base64ToBytes)),
    },
  };
}

// 返回 { state: 'ok' | 'rejected' | 'offline', data }：
// ok = 已交给桌面端；rejected = 桌面端在运行但拒收（token/开关）；offline = 连不上
async function post(request) {
  let r;
  try {
    r = await fetch(request.endpoint, request.init);
  } catch {
    return { state: 'offline' };
  }
  const data = await r.json().catch(() => ({}));
  return { state: r.ok && data.ok ? 'ok' : 'rejected', data };
}

// 'takeover' | 'browser' | 'pending' | 'offline'（连不上）
async function askState(id, port, token) {
  let r;
  try {
    r = await fetch(`http://127.0.0.1:${port}/api/takeover/status?id=${encodeURIComponent(id)}`, {
      headers: { 'X-Token': token },
    });
  } catch {
    return 'offline';
  }
  // 被拒收（token/开关）：无从确认用户决定，交还浏览器
  if (!r.ok) return 'browser';
  const data = await r.json().catch(() => ({}));
  return typeof data.state === 'string' ? data.state : 'pending';
}

// 用户在桌面端弹窗里做了决定才动浏览器那份：
// takeover → 清掉浏览器副本；browser → 恢复浏览器下载；
// 一直没决定或桌面端不在了 → 恢复浏览器下载，绝不让文件卡在暂停态。
async function awaitDecision(id, item, port, token) {
  if (typeof id !== 'string' || !id) {
    // 桌面端没给 id（版本不匹配）：无从确认用户决定，只能把下载还给浏览器
    await finish(item, false);
    return;
  }
  const deadline = Date.now() + DECISION_TIMEOUT_MS;
  let offline = 0;
  while (Date.now() < deadline) {
    await sleep(DECISION_POLL_MS);
    const state = await askState(id, port, token);
    if (state === 'takeover' || state === 'browser') {
      await finish(item, state === 'takeover');
      return;
    }
    offline = state === 'offline' ? offline + 1 : 0;
    if (offline >= OFFLINE_LIMIT) break;
  }
  await finish(item, false);
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

// 用后台标签页打开自定义协议拉起桌面端；返回标签页 id 供调用方关闭。
// 标签页不能立刻关：系统「是否打开 VortexDL」确认框还挂在这次导航上，
// 关早了会把确认框一起关掉，软件就起不来。
async function wakeApp() {
  try {
    const tab = await chrome.tabs.create({ url: WAKE_URL, active: false });
    return tab.id ?? null;
  } catch {
    return null;
  }
}

// 拉起后轮询：桌面端起来就立刻返回它的应答，一直起不来（用户拒绝/未安装）则返回 offline
async function waitForDesktop(send) {
  const deadline = Date.now() + WAKE_TIMEOUT_MS;
  let last = { state: 'offline' };
  while (Date.now() < deadline) {
    await sleep(WAKE_INTERVAL_MS);
    last = await send();
    if (last.state !== 'offline') return last;
  }
  return last;
}

// ── 内容脚本握手：请求读取 blob，分块回传后组装 ──

const pendingBlobs = new Map();

function grabBlobFromTab(item) {
  return new Promise((resolve, reject) => {
    const token = crypto.randomUUID();
    const timer = setTimeout(() => {
      pendingBlobs.delete(token);
      reject(new Error('读取 blob 超时'));
    }, 120000);
    pendingBlobs.set(token, { parts: [], timer, resolve, reject });
    chrome.tabs
      .sendMessage(item.tabId, { type: 'vortexdl-grab-blob', token, url: item.url })
      .catch((e) => {
        clearTimeout(timer);
        pendingBlobs.delete(token);
        reject(e);
      });
  });
}

chrome.runtime.onMessage.addListener((msg) => {
  if (!msg || typeof msg.token !== 'string') return;
  const st = pendingBlobs.get(msg.token);
  if (!st) return;
  if (msg.type === 'vortexdl-blob-part') {
    st.parts[msg.index] = msg.data;
  } else if (msg.type === 'vortexdl-blob-done') {
    clearTimeout(st.timer);
    pendingBlobs.delete(msg.token);
    st.resolve({ parts: st.parts, name: msg.name || '' });
  } else if (msg.type === 'vortexdl-blob-error') {
    clearTimeout(st.timer);
    pendingBlobs.delete(msg.token);
    st.reject(new Error(msg.error || '读取 blob 失败'));
  }
});

function base64ToBytes(b64) {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

function baseName(p) {
  if (!p) return '';
  const s = p.replace(/\\/g, '/');
  return s.slice(s.lastIndexOf('/') + 1);
}

// 角标只是给用户看的反馈，任何失败都不能中断接管流程
function flash(ok) {
  try {
    chrome.action.setBadgeText({ text: ok ? '✓' : '!' }).catch(() => {});
    chrome.action
      .setBadgeBackgroundColor({ color: ok ? '#16a34a' : '#dc2626' })
      .catch(() => {});
  } catch {}
}