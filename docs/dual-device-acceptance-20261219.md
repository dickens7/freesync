# Windows 与 macOS 双机验收结果

验收日期为 2026-12-19 本地时间。完整运行证据保存在 `dist/acceptance-20261219-final/dual-device-runtime.txt`。

## 拓扑

- macOS 地址为 `192.168.100.101`
- Windows 地址为 `172.20.85.41`
- 本轮通过手工 IP 连接，绕过跨网段 mDNS
- Windows 配对端口为 `24900`
- Windows 会话端口为 `24901`

## 已通过

- macOS `AddManualDevice` 成功连接 Windows 并完成身份校验
- 配对比较码为 `269907`，Windows 端已确认
- macOS 设备列表显示 Windows `trusted=true`
- 两端 `ListSessions` 显示同一会话 `1ec2d531-129b-44ce-970b-2e660e378832`，状态为 `connected`
- macOS 文本剪贴板 Offer 已抵达 Windows 端并生成预览
- Windows `PasteClipboardOffer` 返回 `ClipboardPasteStarted`

随后使用同一份身份和信任库重启 Windows daemon，端口切换为 `25000/25001`。Windows 日志再次记录 `authenticated session established`，macOS UI 同时显示已信任设备和 `FreeSync-Windows` 认证会话。

## 交互式桌面复核项

远程控制工具在 Windows 非交互会话中读取系统剪贴板时返回 Win32 access denied。这个执行环境不能代表用户的前台 Windows 桌面，因此以下项目需要在当前 Windows 远程桌面窗口中复核：

- Windows 原生剪贴板最终写入和读取
- Windows 前台应用中的 Ctrl+V 粘贴
- Windows 键盘和鼠标注入
- 双向图片和文件剪贴板的最终原生应用交付

这属于验收环境限制，不改变已验证的配对、信任、TLS 会话和业务帧路由结果。
