# FreeSync 本轮质量验收

## 目标与结论

本轮补齐初次使用、连接恢复、主屏四向控制、统一剪贴板和传输控制，并对实际 macOS 安装包执行原生后台和界面验收。Windows 已通过 GitHub 同步源码，完成本轮构建、自动检查、打包和隔离后台崩溃恢复检查。本记录区分实现、自动检查和真实交互结果，验证包不代表正式发布。

macOS 工作区 152 项测试通过，0 失败、0 忽略，本机验收已通过下文列出的项目。Windows 工作区 150 项测试通过，0 失败，1 项需要交互桌面的光标测试忽略，严格 Clippy、格式检查、桌面只读查询、release 构建与打包均通过。Windows 隔离后台六项检查连续两次通过，覆盖强制终止后恢复，正常退出与正常 endpoint 清理尚未验证。真实双机交互、锁屏、休眠和持续运行仍未验收，因此当前不能判定整个产品已经完成。

## 实现与交互

### 界面

- 概览、设备、屏幕布局、共享剪贴板、设置与诊断五页已接入实际后台状态。
- 已发现、已信任和已连接分别呈现，配对请求提供双方比较码，撤销信任需要确认。
- 文本、图片、文件共用复制、预览、粘贴按需获取的流程。高级单文件发送必须明确选择接收会话。
- 提供全局暂停与恢复、操作成功与失败提示、传输进度与取消、离线恢复入口及原生文件选择器。
- 界面显示全部活跃任务和最多 15 条最近结束记录，后台任务跟踪总量有界，预览限制长度并保持 Unicode 边界。
- 窗口按可用显示区域居中，内容支持纵向滚动，较长名称与操作区可以换行。Mac 窗口菜单提供关闭、最小化、缩放、全屏和退出。

### 后台与输入

- UI 仅启动同目录 daemon，以认证 IPC 和运行时信息判断可用性。统一启动时间预算为 12 秒。
- 后台通过持有文件锁保证单实例，正常退出仅清理自己发布的 endpoint。旧版本后台和启动失败有明确诊断。
- 可信设备自动重连，记住的 IP 不会授予信任，双端同时连接时收敛到同一会话。
- 暂停状态持久化，暂停会断开会话并阻止注册和重连。保存失败时保留现有共享状态。
- 布局支持上下左右四向主屏，验证尺寸、设备标识和重叠后原子保存。损坏布局文件保留，运行时安全启动。
- 新端之间进行逻辑坐标到主屏原生坐标的映射，支持非零原点和低速小数累计。
- 已接入水平、垂直滚轮和触控板事件，通过能力协商避免向旧端发送新增消息。
- Windows 输入线程设置 Per-Monitor V2 DPI awareness。紧急收回会结束原生捕获并清理转发的修饰键和鼠标按钮。

### 传输

- 后台真实队列准入后才回执，队列满、队列关闭、读文件超时和源文件变化均有可见失败状态。
- 使用实际 socket 写出或接收落盘更新进度，活跃任务可以取消，多文件剪贴板整组取消。
- 取消覆盖 Begin 前、传输中和准备交付阶段。晚到帧安全忽略，未交付文件回滚，同会话可以继续下一次粘贴。
- 发布使用同目录硬链接，目标文件不被覆盖。不支持硬链接时返回明确错误并保留原文件。

## 自动检查

macOS 工作区共有 152 项测试通过，0 失败、0 忽略。Windows 工作区共有 150 项测试通过，0 失败、1 忽略。两端各有 10 个空 doctest 目标。Windows 唯一忽略项为 `cursor_helper_returns_position_on_interactive_desktop_without_injecting_input`，需要可访问的交互式输入桌面，仍须单独执行并通过。

| 包 | macOS 通过数 | Windows 通过数 |
| --- | --- | --- |
| freesync-config | 2 | 2 |
| freesync-core | 3 | 3 |
| freesync-diagnostics | 1 | 1 |
| freesync-discovery | 4 | 4 |
| freesync-identity | 5 | 5 |
| freesync-ipc | 11 | 9 |
| freesync-pairing | 6 | 6 |
| freesync-platform | 15 | 15，另 1 忽略 |
| freesync-protocol | 13 | 13 |
| freesync-session | 10 | 10 |
| freesync-ui | 15 | 15 |
| freesyncd | 67 | 67 |
| 合计 | 152 | 150，另 1 忽略 |

以下检查均通过。

- macOS 与 Windows 工作区严格 Clippy，包含所有 targets，使用 `-D warnings`。
- macOS 与 Windows 工作区格式检查和 Git diff 空白检查。
- macOS 独立 daemon 的 67 项测试，确认不依赖 UI 合并的依赖特性。
- macOS 与 Windows release 工作区构建和安装包生成。
- 最初 macOS IPC 完整测试使用 64 个测试线程连续执行 10 轮，每轮 10 项通过。持续集成修复后再次执行 10 轮，每轮 11 项通过。
- Windows 原生桌面只读查询，以及四组生产 C# helper 组合的 `Add-Type` 编译和安全只读探测。

测试涵盖真实回环 TLS、取消后继续传输、无覆盖发布、布局保存失败、四向坐标映射、低速移动、滚轮兼容、会话竞争和暂停共享。它们不能替代真实目标应用粘贴、不同 DPI、系统桌面变化及物理键鼠验收。

## 持续集成复查

用户反馈 GitHub 失败邮件后，检查了提交 `33de1e4` 的实际 Actions 日志。Windows 检查成功，Ubuntu 在工作区编译时缺少 `fontconfig.pc`，macOS 在 `handshake_and_runtime_share_one_absolute_deadline` 测试失败。本机与 AMD 检查通过的结果不能替代云端 CI 结果。

提交 `dddef23` 补齐 Linux GUI 的字体与 X11 开发依赖，安装后通过 pkg-config 明确检查。CI 使用与工作区相同的 Rust 1.100.1 和锁文件，继续保留三个平台的格式、工作区编译、严格 Clippy 与全部常规测试。同一分支有较新任务时取消尚在运行的旧任务。

IPC 阶段测试改为真实完成 Hello 和 RuntimeInfo 后分别断言同一个绝对截止时间，成功 probe 仍须返回可用 client 并清除启动期限。新增确定性回归模拟握手后预算耗尽，要求清除期限和发起 RuntimeInfo 均被拒绝，并通过服务端 EOF 确认没有发出逾期请求。该回归在生产补强前真实失败，补强后通过。接受启动结果前增加一次期限复验，保持原有 12 秒总预算。

修复后本机 152 项与 AMD 150 项通过，Windows 交互式光标测试仍明确忽略。云端每次提交的状态以 [GitHub Actions](https://github.com/dickens7/freesync/actions/workflows/check.yml) 对应提交的结果为准，真实双机交互仍按下文单独验收。

## 本轮复查发现并修复的问题

1. 旧 UI 的重复辅助功能节点会触发 panic。改用稳定且唯一的标识后，实际辅助功能查询及页面切换通过。类型标签拉伸和诊断字段间距也已通过最终构建截图复核。
2. 出站剪贴板取消若早于 Begin，接收端的 pending 请求无法解除。现在将 offer ID 和 transfer ID 的两条取消帧原子准入，再改变本地状态。新增真实 TLS 回归在修复前稳定失败，修复后通过，覆盖 Begin 前后取消、暂存清理和再次粘贴。
3. Mac UI 的 GCD 后台线程屏蔽 TERM 和 INT，启动的 daemon 继承该 mask，导致正常退出信号失效。现在只在子进程 exec 前解除这两个信号的屏蔽，保留其他 mask。该最小 Unix 模块包含 SAFETY 说明及确定性回归，Windows 路径保持独立。
4. 进程启动测试的 fork 会暂时继承 lease 文件描述符，使并行的锁测试偶发失败。仅在测试代码中让三项父测试共用 Mutex，持有至子进程回收。生产锁逻辑和立即重新加锁断言均保留，64 线程的 10 轮回归全部通过。
5. 新增的 Windows 检查脚本在 PowerShell 5.1 会将异步连接的 `VoidTaskResult` 带入函数返回值。实际复现后显式消费该结果，并为原生 helper 退出后的日志收集设置总时间预算。修复后在 AMD 连续两次完成六项检查，失败的首轮证据保留。生产代码未受该脚本问题影响。

## macOS 原生与 GUI 验收

使用隔离配置、运行时目录和日志目录，不配对真实 peer，不注入跨设备输入，不改写用户剪贴板。

### 已验证

- 安装包 UI 自动启动相邻的原生 daemon，五页导航可以读取本机名称、实际端口、设备身份、日志目录及监听状态。
- 暂停与恢复有真实后台回执，界面状态与运行时信息一致。
- 正常离线只显示离线恢复卡片，暂停按钮禁用，未再重复显示连接失败红框。
- 点击“启动后台服务”恢复在线，成功反馈可见。
- 最终包 UI 自动启动的后台收到 SIGTERM 后约 26 毫秒退出，收到 SIGINT 后约 24 毫秒退出，两次均移除 endpoint 并关闭 IPC。界面识别离线并可以再次恢复。
- UI 仍运行时记录恢复后的 daemon，再通过 Command + Q 退出。UI 返回 0，随后仍可向该后台发起认证 IPC 的 GetStatus 请求。
- 全屏快捷键进出、较小窗口及纵向滚动已实际操作。诊断底部可见，Mac 紧急收回文案为 Control + Option + Esc。
- 原生后台生命周期检查六项通过，覆盖认证 IPC、实际端口、单实例、无效布局保护、暂停持久化、退出清理和重启后恢复身份与布局。

界面设计的最小内容尺寸为 980 × 680，并随较小显示器降低限制。本轮没有取得精确到该最小尺寸的最终截图，不能将该尺寸下所有页面的排版标记为已验收。配对、已连接设备和真实跨机传输的完整画面仍需要新版双机验收。

### 服务生命周期选择

关闭最后一个窗口或退出会结束 UI，后台继续共享。需要停止共享时，应先点击“暂停共享”并等待确认。重新打开 UI 会连接现有后台。Command + Q 后后台继续服务已实测，关闭最后一个窗口使用相同的退出策略，尚未单独重复该按钮操作。

## 安装包

- macOS Apple Silicon 应用包内包含 UI 和相邻 daemon，启动脚本只启动 UI。
- README 本地链接均存在，LICENSE 与工作区内容相同，文档保留相对目录结构。
- `Info.plist` 校验、App 深度严格签名验证和包外可执行文件签名验证通过。
- ZIP 的 CRC 和归档内容与 staging 逐文件比对通过，TAR.GZ 的产品内容同样一致。生成 TAR 时关闭 AppleDouble 元数据复制，避免多余的 `._` 文件。
- 签名为本地 ad-hoc，未完成 Developer ID 签名或公证。此包用于本轮验证，不代表正式发布。
- Windows 验证包的 13 个产品文件已在 ZIP 与 staging 之间逐文件校验 SHA256，README 的 5 个本地链接、LICENSE 和随包 docs 均已核对。该项确认归档内容与完整性，尚未覆盖 Windows GUI 或双机使用。

## 本地证据

以下文件位于开发工作区的 dist，未随产品包分发。

| 证据 | 路径 |
| --- | --- |
| macOS 工作区 152 项测试 | `dist/final-workspace-tests.log` |
| macOS 严格 Clippy | `dist/final-clippy.log` |
| GitHub macOS 首次 CI 失败日志 | `dist/github-ci/macos-33de1e4.log` |
| GitHub Ubuntu 首次 CI 失败日志 | `dist/github-ci/ubuntu-33de1e4.log` |
| 启动预算新增回归修复前失败 | `dist/github-ci/deadline-regression-before.log` |
| macOS 独立 daemon 测试 | `dist/final-daemon-tests.log` |
| macOS 最初 IPC 并行 10 轮 | `dist/ipc-parallel-regression/summary.json` |
| macOS 修复后 IPC 11 项并行 10 轮 | `dist/github-ci/ipc-fixed-repeat-summary.json` |
| macOS 最终 GUI 自动启动、退出与恢复 | `dist/gui-final-20261224-v2/summary.json` |
| macOS 最终原生后台生命周期 | `dist/lifecycle-release-20261224-final-v2/summary.json` |
| Windows 工作区 150 项通过、1 项交互测试忽略 | `dist/windows-20261224/tests.log` |
| Windows 首轮光标查询拒绝的原始失败记录 | `dist/windows-20261224/tests-initial-cursor-denied.log` |
| Windows 最初桌面只读查询 | `dist/windows-20261224/desktop-queries.log` |
| Windows 后续桌面只读查询 | `dist/windows-20261224/desktop-queries-final.log` |
| Windows 严格 Clippy | `dist/windows-20261224/clippy.log` |
| Windows release 与打包 | `dist/windows-20261224/package.log` |
| Windows 四组生产 C# helper 编译与只读探测 | `dist/windows-20261224/native-helpers.log` |
| Windows ZIP 产品文件、文档与完整性校验 | `dist/windows-20261224/package-verification.json` |
| Windows 隔离后台与强制终止恢复 | `dist/windows-20261224/lifecycle-summary.json` |
| Windows 生命周期重复运行与相对路径检查 | `dist/windows-20261224/lifecycle-repeat-summary.json` |
| Windows 检查脚本首轮失败 | `dist/windows-20261224/lifecycle-initial-failure.json` |

## 验收状态与必须继续的项目

| 项目 | 当前状态 | 通过条件 |
| --- | --- | --- |
| Windows 新版构建、helper 编译与验证包 | 已完成自动检查，1 项交互测试忽略 | 工作区 150 项通过，四组 helper 编译、严格 Clippy、release、打包和完整性校验通过 |
| Windows 原生后台与崩溃恢复 | 六项连续两次通过，正常退出待验 | 单实例、认证 IPC、布局与暂停持久化、强制终止恢复已验证，正常退出与正常 endpoint 清理另行记录 |
| Windows 光标与输入桌面 | 待交互桌面验收 | 单独运行被忽略的 cursor helper 测试，确认可用输入桌面与真实光标查询 |
| 双向四向切换和混合 DPI | 待 Windows 联调 | 四边进出、慢速移动、边角、不同分辨率均正确 |
| 双向滚轮与紧急收回 | 待 Windows 联调 | 自然滚动、水平滚动、触控板和组合键释放均正确 |
| 新版统一剪贴板与取消 | 待 Windows 联调 | 文本、图片、多文件、取消、再次粘贴、断线不覆盖本机新内容 |
| 完整 UI 状态与精确最小窗口 | 部分已验 | 配对、连接、传输和错误画面可操作，无遮挡 |
| RDP、锁屏、休眠和持续运行 | 待真实环境验收 | 记录桌面类型、恢复路径、运行时长和实际结果 |

## 明确保留的产品边界

- 布局以每台设备主屏为单位，尚无逐显示器布局。
- 同一版本的新端之间支持坐标缩放，旧 v5 设备保留旧坐标行为。
- Windows 像素滚动当前每 40 逻辑像素换算为一格，属于需要实机确认的体验参数。
- 发送端“已发送”只确认本机 socket 写出完成，尚无远端应用消费回执。
- 文件发布依赖同目录硬链接，历史记录未跨后台重启持久化。原生图片 API 仍可能分配整张图片大小的缓冲区。
- 正式签名、公证、系统登录自启和自动更新尚未完成。

## Windows 联调安排

### 已完成的构建与只读检查

源码通过项目现有 GitHub 仓库同步。AMD 使用 Rust 1.100.1，最初工作区回归与生产构建基于提交 `e3d7c97`，持续集成修复后已再次拉取 `dddef23`，工作区 150 项、严格 Clippy、release 构建与安装包校验均重新通过。源码与产物均位于 `D:\Program Files\freesync\product-20261224\src` 独立目录，未修改原安装和用户配置。构建产物、身份密钥、信任库及日志未提交。

工作区测试、严格 Clippy、格式检查、diff 空白检查、桌面只读查询、release 构建与打包已完成。四组实际生产 C# 组合分别覆盖 input、clipboard、paste 与 handoff，均已通过 `Add-Type` 编译。安全探测返回 `screen=0,0,1008,623`、`context=0`、`paste-target=0` 和 `can-handoff=1`，另读取了剪贴板序号。探测没有注入输入或改写剪贴板，其中 `can-handoff` 只读取修饰键状态，不能据此确认交互桌面可用。最初桌面查询记录 `local console: false` 和 `foreground window: false`，后续只读查询为 `local console: false` 和 `foreground window: true`。这些结果不能替代目标应用的真实操作。

首轮测试中的主屏 helper 同时查询了光标，`GetCursorPos` 返回错误 5，原始失败日志保留。随后将可安全自动执行的主屏 geometry 测试与需要交互桌面的 cursor 测试分开，生产代码未改变。最终 geometry 检查通过，cursor 测试明确忽略并留待交互桌面执行。错误 5 只确认当次光标查询被拒绝，不能单独用于断言设备已经锁屏。

Windows ZIP 的 13 个产品文件已逐文件核对 SHA256，并确认 README 的 5 个本地链接、LICENSE 和随包文档。归档 SHA256 与核验时的源码提交记录在 `dist/windows-20261224/package-verification.json`。

### 已完成的隔离后台检查

使用 `scripts/check-daemon-lifecycle-windows.ps1`，检查脚本版本为 `b5a4028`。Windows PowerShell 实际语法解析通过，在两个全新的隔离目录连续执行，每次六项通过，日志收集完整，清理失败为零。第二次同时验证了从 PowerShell 当前路径解析相对证据目录。

1. 认证 IPC 报告实际监听端口、隔离日志目录、暂停共享和空会话。
2. 重复启动被拒绝，既有 endpoint 不变，首个后台继续响应。
3. 有效主屏布局保存，无效更新同时保留内存状态和磁盘文件。
4. 暂停状态持久化，手工连接明确返回暂停错误。
5. 强制结束本次创建的后台后 IPC 关闭，并留下待恢复的陈旧 endpoint。
6. 重启恢复同一身份、布局和暂停状态，替换陈旧 endpoint token。

全程保持 `sharing_paused=true`，不请求剪贴板内容、不配对、不注入输入，仅终止脚本创建并持有的进程。此项验证 `Process.Kill` 后的崩溃恢复，不能作为 Windows 正常退出或正常 endpoint 清理通过的依据。

### 仍需真实环境验收

helper 编译、只读探测、打包和隔离后台检查均未覆盖 Windows GUI、真实键鼠或双机验收。仍须验证被忽略的 cursor 测试、双向四向切换、混合 DPI、滚轮、紧急收回、目标应用粘贴、取消后再次粘贴，以及正常退出、锁屏、休眠与持续运行。

需要活动桌面的真实键鼠手感与目标应用粘贴由用户配合。Windows 处于 RDP 时会主动避让本机边缘接管与粘贴拦截，控制台与 RDP 验收分别记录。
