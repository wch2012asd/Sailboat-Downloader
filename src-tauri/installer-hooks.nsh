!macro NSIS_HOOK_POSTUNINSTALL
  ; 桌面端启动时自注册 sailboat:// 协议（拉起未运行的软件），卸载后清掉这个残留项
  DeleteRegKey HKCU "Software\Classes\sailboat"
  ; 开机自启由 autostart 插件写入，值名 = productName（Sailboat Downloader）。
  ; 插件默认 Dynamic 模式：先写 HKLM，权限不足才退回 HKCU，两处都要清；
  ; StartupApproved 是任务管理器里的启用状态，Run 值删掉后它会变成孤立项
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Sailboat Downloader"
  DeleteRegValue HKLM "Software\Microsoft\Windows\CurrentVersion\Run" "Sailboat Downloader"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run" "Sailboat Downloader"
  DeleteRegValue HKLM "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run" "Sailboat Downloader"
!macroend
