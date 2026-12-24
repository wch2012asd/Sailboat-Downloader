# 帆船 Sailboat Downloader

面向 Windows 10 / 11 的多协议桌面下载器，基于 Tauri 2 + Vue 3 + Rust。当前正式版 **v3.0.0**。

## 功能

- **任意 HTTP(S) 直链**：GitHub Release 资产、Raw 文件、blob 页、仓库压缩包自动识别；外部直链自动提取文件名
- **加速通道**：Clash 本地代理、GHProxy、KKGitHub、Moeyy 镜像与官方直连五通道，支持自动测速与切换；需确认许可的站点自动确认
- **多线程与断点续传**：多源镜像聚合、分块并行下载、30 秒失速重试；分段残留 `.part` + `.vdl.json`（兼容读取 v2 `.ghdl.json`）
- **BT / 磁力**：librqbit 引擎，支持 DHT、UPnP、`.torrent` 与上传限速
- **限速与任务控制**：全局 / 单任务下载限速、分块线程数、同时下载任务数上限；暂停、恢复、取消、重启、删除
- **浏览器下载接管**：MV3 扩展（[`browser-extension/`](browser-extension/)）接管普通直链与 ChatGPT 页面 blob 下载；接管前弹窗确认，可交还浏览器；需要登录态的链接自动放行；桌面端未运行时通过 Native Messaging 或 `sailboat://` 拉起
- **桌面体验**：按文件类型分目录保存、完成提示音、完成后自动打开目录、深浅色主题、托盘常驻、悬浮小控件、任务详情抽屉（分段 / Peer / 镜像源）、运行日志查看与导出、全局搜索（Ctrl+F）、开机自启、单实例
- **配置迁移**：支持导入 v2 的 `config.json` 历史记录与设置

## 安装

从 GitHub Releases 下载安装包：

- NSIS 安装程序：`Sailboat Downloader_<version>_x64-setup.exe`
- MSI 安装包：`Sailboat Downloader_<version>_x64_en-US.msi`

默认安装到系统 `Program Files` 目录（per-machine，需要管理员权限），安装后创建桌面与开始菜单快捷方式，并注册 `sailboat://` 协议。

## 构建与运行

需要 Node.js、Rust 工具链（rustup 1.85+）及 Windows C++ 构建工具：

```bat
npm install
npm run tauri dev
npm run tauri build
```

构建产物：

- MSI：`src-tauri/target/release/bundle/msi/Sailboat Downloader_<version>_x64_en-US.msi`
- NSIS：`src-tauri/target/release/bundle/nsis/Sailboat Downloader_<version>_x64-setup.exe`
- 免安装 exe：`src-tauri/target/release/sailboat-downloader.exe`

**桌面端只能使用 Tauri CLI 构建，严禁 `cargo build` / `cargo build --release`。** 直接 cargo 构建不会启用 `tauri/custom-protocol`，前端资源不会嵌入 exe，运行后界面会去连 `http://localhost:1420` 并显示「localhost 拒绝连接」。`src-tauri/build.rs` 已加入编译期守卫，用错命令会直接编译失败。

- 只要 exe 不出安装包：`npm run tauri build -- --no-bundle`
- 命令行冒烟下载：`sailboat-downloader.exe --headless <url> [输出路径]`

## 浏览器下载接管

桌面端「设置 → BitTorrent / P2P」中有「安装浏览器插件」：会把内嵌扩展释放到 `%APPDATA%\app.sailboat.downloader.desktop\browser-extension`，预登记 Native Messaging 宿主，并打开 Chrome / Edge 扩展管理页。开启「开发者模式」→「加载已解压的扩展程序」选择该目录，再打开扩展「选项」粘贴接管 Token 即可（Token 在安装时已复制到剪贴板）。也可以直接加载仓库中的 [`browser-extension/`](browser-extension/) 目录。

Edge 需要在扩展详情页的「站点访问权限」中允许 `http://127.0.0.1/*`（建议允许所有站点，用于判断链接是否需要登录态）。完整说明见 [`browser-extension/README.md`](browser-extension/README.md)。

## 数据目录

- 任务与设置：`%APPDATA%\app.sailboat.downloader.desktop\sailboat.db`（SQLite）
- 日志：`%APPDATA%\app.sailboat.downloader.desktop\logs\YYYY-MM-DD\`（`engine.log`、`torrent-engine.log`、`takeover.log`、`panic.log`）
- 浏览器接管扩展：`%APPDATA%\app.sailboat.downloader.desktop\browser-extension\`
- Native Messaging 宿主清单：`%APPDATA%\app.sailboat.downloader.desktop\com.sailboat.downloader.host.json`
- WebView2 缓存：`%LOCALAPPDATA%\app.sailboat.downloader.desktop\EBWebView\`

## 项目结构

```text
src/                Vue 3 前端（Pinia store、组件、IPC 桥接）
src-tauri/          Tauri 2 + Rust 内核（下载引擎、BT、任务管理、存储、接管）
browser-extension/  浏览器下载接管扩展（Manifest V3）
docs/               本地文档与旧版资料归档（不入库）
release/            已入库的发布安装包（当前为 3.0.0）
```

## 许可证

[MIT](LICENSE)
