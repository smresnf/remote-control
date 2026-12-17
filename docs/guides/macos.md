# macOS 版（测试中）

macOS 版和 Windows 版是**同一个 crate、同一套协议**：Windows 专用代码用 `#[cfg(windows)]` 隔开，Mac 的实现放在 `apps/remote-control/src/mac/`，以同名模块、同样的接口替换（`#[cfg_attr(target_os = "macos", path = "mac/…")]`）。所以 Mac 与 Windows、Android、iOS 互通，不需要对端做任何改动。

## 能做什么

**Mac 作主控**（控制 Windows 或另一台 Mac）

- 大厅（设备列表、连接码、二维码、设置）、菜单栏图标；关窗只是隐藏，菜单栏里可再打开或退出
- 会话窗口：VideoToolbox 硬解 H.264 / HEVC（含 HEVC 4:4:4）、对方声音、剪贴板同步、全屏
- 会话窗口顶部的工具栏和系统菜单栏是同一套菜单（全屏时把指针移到屏幕顶部即可找回）：
  - 「显示器」：切换屏幕、把别的屏上的窗口拉到当前屏；对方是 Windows 时还有显示器缩放、新建 / 关闭虚拟屏，没装虚拟屏驱动时可「远程安装」
  - 「画面」：分辨率、帧率、码率，连接支持时有文字清晰（4:4:4）和只走中转
  - 「声音」：传回本机、音质、声道、本机音量和对方扬声器音量
  - 「会话」：全屏、游戏鼠标、发送 Ctrl+Alt+Del、⌘ 当作 Ctrl（对方是 Mac 时换成「发送快捷键」，见下文）、打开远程终端、隐私屏、连接时自动开启隐私屏、断开后锁屏、连接信息、快捷键指南、断开
  - 只读会话不能改对方的东西（缩放、虚拟屏、拉窗口、隐私屏、对方音量）；对方是 Windows 且没装虚拟屏驱动时，隐私屏下面有「远程安装虚拟屏驱动」
- 终端与 CLI：`remote-control shell / exec / cp / windows / shot …` 与 Windows 用法相同

**Mac 作被控**（被 Windows、Android、iOS 或另一台 Mac 控制）

- ScreenCaptureKit 采集屏幕 + VideoToolbox 硬件编码（H.264 / HEVC 4:2:0；主控端开「文字清晰」时为 HEVC 4:4:4）
- 系统声音采集（macOS 13+），主控端可调 Mac 的音量
- 键盘、鼠标、滚轮、手写笔（按鼠标处理）、手机输入法文字（CGEvent）
- 光标形状同步、多显示器切换、窗口列表（手机的任务切换器、导播台）与窗口置前；窗口缩略图（ScreenCaptureKit 截图，macOS 14+）、最小化的窗口排在后面，「甩至屏幕」把窗口移到目标显示器的可用区域内并置前（必要时先取消最小化、缩小到放得下）
- 剪贴板：文字、图片、文件（双向；对端复制的文件在访达里直接粘贴，粘贴时才下载，保留修改时间）
- 有人连接时 Mac 与显示器保持唤醒；接通电源时阻止系统睡眠（可选，显示器照常熄屏、锁屏）
- 隐私屏：Mac 的所有显示器盖上黑色遮罩、屏蔽本地键鼠，主控端看到的仍是真实画面；断开后可自动锁屏
- 远程终端（登录 shell，一般是 zsh）、`exec`、`cp`，以及 Agent 的 `windows`
- 被控弹窗确认（`osascript` 系统对话框）与「允许列表」，规则同 Windows；信任设备的弹窗多一个「始终允许」，点了等于在大厅里设为「我的设备」，以后免确认（人不在 Mac 前也能连）
- Ctrl+Alt+Del（各主控端的按钮、Windows 主控的 Ctrl+Alt+End）在 Mac 上是「强制退出应用」（⌥⌘Esc）

### 游戏鼠标

用 Mac 玩远端的第一人称或 3D 游戏时，按 **Ctrl+Option+Shift+G**，或选择「会话」→「游戏鼠标」。把指针移到远程画面内，标题栏会显示当前状态。只读会话没有此选项。

- **待命**　在 Windows 桌面提前打开开关时，指针仍可移动、点击。切进全屏游戏后才隐藏指针并接管移动。回到桌面时恢复普通指针。
- **相对移动**　Windows 被控端报告游戏隐藏并锁定指针时，Mac 会自动发送鼠标或触控板的相对位移，收到解锁提示时退出。没有锁定提示的窗口化游戏可以选择「会话」→「强制相对移动」立即锁定。
- **屏幕中心**　有些全屏游戏自己把指针移回中心。手动开启游戏鼠标后，如果 Windows 没有报告锁定，Mac 会定期请求窗口列表，用最前面窗口的边界判断是否全屏，并根据远端显示器的实际分辨率发送相对于屏幕中心的偏移。全屏视频等其他全屏窗口也可能触发此模式。操作游戏菜单时若仍处于锁定状态，可以用切换快捷键关闭。
- **退出游戏鼠标**　再按一次切换快捷键，或长按 **Esc** 一秒。Esc 也会发给游戏。手动退出后，同一次远端锁定不会立即重新捕获鼠标。
- **临时使用本机键鼠**　按 **Ctrl+Option+Shift+Z** 释放键鼠，保留游戏鼠标开关。点击远程画面恢复，第一次点击只用来恢复控制。切走会话、最小化或断线也会解除本地鼠标锁定。
- **修改按键**　在大厅的快捷键设置中更改或禁用切换键。长按 Esc 仍然可用。

在 Windows 被控端运行 [游戏鼠标测试工具](../../tools/game_mouse_test.py) 也能检查效果。按 F1 后点击画布测试自动锁定，按 Esc 暂停。按 F2 测试手动切换，连续移动时观察 Yaw 和 Pitch 是否持续变化。

### 快捷键映射

**PC（Windows、Android、iOS 的键盘）控制 Mac**：修饰键按作用对应，PC 上按 Ctrl+C，Mac 上就是 ⌘C。

| PC | Mac |
| --- | --- |
| Ctrl | ⌘ Command |
| Win | ⌃ Control |
| Alt | ⌥ Option |

**Mac 控制 Windows**：默认按键位对应，与其他远控软件、Windows 键盘上的位置一致，Mac 自己的 ⌃ 也有用处：

| Mac | Windows（默认） | Windows（「⌘ 当作 Ctrl」） |
| --- | --- | --- |
| ⌘ Command | Win | Ctrl |
| ⌃ Control | Ctrl | Win |
| ⌥ Option | Alt | Alt |

「⌘ 当作 Ctrl」在会话窗口的「会话」菜单里，保存在本机设置（`cmd_as_ctrl`），适合习惯用 ⌘C / ⌘V 的人。**Mac 控制 Mac** 时修饰键原样传递，不受这个选项影响。

同时带 ⌃ 和 ⌘ 的组合留在 Mac 本地，用于会话菜单：⌃⌘F 全屏、⌃⌘⌫ 发送 Ctrl+Alt+Del、⌃⌘W 断开。

## 主控端识别 Mac 被控

被控端在 `Info` 的 flags 里带 `INFO_HOST_MAC = 32`（`crates/rc-proto`），各主控端据此换一套 Mac 专用界面；对方是 Windows 时界面**完全不变**。旧版被控不带这一位，一律按 Windows 处理。

| 主控端 | Mac 被控时 |
| --- | --- |
| Windows | 「显示器」菜单只列 Mac 的显示器和其他屏的窗口（无虚拟屏、缩放、弹出窗口）；「···」菜单：隐私屏、游戏鼠标、Mac 快捷键（点按发送）、强制退出应用、终端（zsh）、使用指南（按键对应）；代码在 `toolbar/mac_host.rs`，Windows 菜单未改 |
| macOS | 「会话」菜单隐藏「发送 Ctrl+Alt+Del」「⌘ 当作 Ctrl」，多一个「发送快捷键」子菜单（⌘Tab、聚焦搜索、调度中心、切换桌面、输入法、截屏、强制退出这些本机会自己截走的组合） |
| Android / iOS | Mac 键盘与快捷键栏、Mac 快捷键目录，去掉虚拟屏 / 缩放 / 手柄等 Mac 不支持的项 |

快捷键目录在 `apps/remote-control/src/mac_keys.rs`：按的是 PC 扫描码（Ctrl / Win / Alt），由被控端换成 ⌘ / ⌃ / ⌥，所以菜单发送与直接在键盘上按效果一样。

## 系统要求

- macOS 13 Ventura 及以上（系统声音采集需要 13+），Apple Silicon 或 Intel
- 开发测试环境：macOS 27.0.1，Apple M4 Max

## 构建与打包

调试构建（日常开发默认）：

```bash
cargo build -p remote-control
apps/remote-control/macos/make-app.sh          # 生成 target/macos/Remote Control.app
open "target/macos/Remote Control.app"          # 启动大厅
```

发布构建（仅发版时）：

```bash
cargo build --release -p remote-control
RC_BUILD_VERSION=1.3.0 RC_SIGN_IDENTITY="Developer ID Application: …" \
  apps/remote-control/macos/make-app.sh target/release/remote-control
```

`make-app.sh` 会写入 `Info.plist`（`com.rc.remote-control`）、用 `assets/icon.ico` 生成图标，再做代码签名。不设 `RC_SIGN_IDENTITY` 时，若本机运行过 `macos/dev-cert.sh` 就用它生成的固定开发证书，否则用 ad hoc 签名（`-`）。

**作主控**时可以直接运行裸二进制（`target/debug/remote-control view …`）。**作被控**时必须通过 `.app` 运行，因为 macOS 把权限授给 app 包，见下节。

## 权限（被控必需）

首次以被控身份启动（大厅或 `host`）时，会请求以下权限，日志第一行会写明缺哪些：

| 权限 | 位置 | 用途 |
| --- | --- | --- |
| 录屏与系统录音 | 系统设置 › 隐私与安全性 › 录屏与系统录音 | 采集画面和系统声音、读取窗口标题 |
| 辅助功能 | 系统设置 › 隐私与安全性 › 辅助功能 | 注入键鼠、置前 / 移动窗口 |
| 本地网络 | 首次局域网发现时系统弹窗 | 局域网发现与直连 |

授予屏幕录制后需**退出并重新打开**应用。未授权时主控端能连上，但看不到画面，并会提示「对方 Mac 未授予屏幕录制权限…」（协议里新增的 `HINT_MAC_PERMISSION = 5`，Windows、Android、iOS 主控端都会显示）。

大厅缺权限时会在顶部显示横幅：「去开启」打开系统设置对应页并触发系统弹窗；「开了仍无效」先清掉旧授权记录（`tccutil reset`）再重新请求。macOS 27 的系统设置里「辅助功能」显示为**「设备控制」**。

注意事项：

- **权限绑定在代码签名上**。ad hoc 签名每次构建都会变，macOS 会把它当成新应用：开关看着是开的，其实是给旧版本的。开发时在每台 Mac 上运行一次 `apps/remote-control/macos/dev-cert.sh`，生成名为「Remote Control Dev」的自签名证书（放在单独的钥匙串里），之后 `make-app.sh` 都用它签名，重新构建后权限仍然有效。这个证书只适合开发机：本用户的任何程序都能用它签名，从而继承你给的权限。
- **正式发布要用 Developer ID 签名并公证**。这样用户只需在首次使用时授权一次，以后更新也不用重新授权（签名主体不变）。录屏和辅助功能这两项 macOS 不允许程序替用户打开，最多引导到对应页面，这是系统的限制，所有远控软件都一样。
- macOS 15 起，系统会**定期再次询问**是否继续允许录屏（「…正在绕过系统私有窗口选择器」）。只有 Apple 审批的 `com.apple.developer.persistent-content-capture` 权利（需付费开发者账号申请）或 MDM 才能去掉。
- **通过 SSH 启动的进程拿不到屏幕录制权限**（权限会记在 sshd 头上）。远程调试时要用 `open` 启动，让 app 包成为负责进程：

  ```bash
  open -n "target/macos/Remote Control.app" --stdout /tmp/rc.out --stderr /tmp/rc.err \
    --args host --allow <主控端设备 ID>
  ```

## 后台运行（Mac 上的「服务」）

Mac 上没有 Windows 那样的系统服务，大厅本身就是被控端。设置里的「后台运行」一节：

- **登录后自动上线**（默认开）：写入当前用户的 LaunchAgent `~/Library/LaunchAgents/com.remote-control.lobby.plist`，登录后在菜单栏里隐藏启动大厅；意外崩溃会被 launchd 在 10 秒内重新拉起，从菜单栏「退出」则不会。程序移动位置后，大厅会自动更新其中的路径。首次写入时 macOS 会通知「已添加后台项目」。
- **允许锁屏控制**：Mac 锁屏后，「我的设备」仍可免确认连入。
- **接通电源时阻止睡眠**（默认开）：大厅运行期间持有 `PreventUserIdleSystemSleep` 电源断言（`pmset -g assertions` 可见），用电池时不生效。显示器照常熄屏，屏幕照常锁定，只是系统不睡眠、网络保持在线；有人连入时会点亮显示器。
- **断开后锁屏**（主控端「会话」菜单里）：被控 Mac 在会话结束后锁屏，与 UU 远程等的「退出远控后自动锁屏」相同。

合盖接外接显示器（含 BetterDisplay 虚拟屏）时可以正常被控：采集的是正在显示的屏幕，与内建屏是否打开无关。

做不到的部分，以及原因：

- **开机后、首次登录前不能被控**。开了 FileVault（Apple 芯片默认开启）时，开机先要输入密码解锁磁盘，此时 macOS 还没启动，任何软件都无法运行。
- **登录窗口（注销后）不能被控**。即使改为 root 级 LaunchDaemon，macOS 26.6.2 起登录窗口也会丢弃注入的键鼠，只能看不能操作，所以暂不做。
- 锁屏后的画面与远程输入密码解锁尚未实测。

## 数据位置

设备密钥、设备列表、设置和日志都在 `~/Library/Application Support/remote-control`。本机进程间通信（大厅 ↔ CLI ↔ 节点）用用户临时目录里的 Unix 套接字，只有本用户能访问。

## 暂不支持

- 首次登录前、登录窗口不能被控（见「后台运行」）。
- 虚拟屏、虚拟 Xbox 手柄（被控端）不支持；Mac 主控暂不转发手柄（手柄主要是手机端的功能）。
- HEVC 4:4:4 编码只用 Apple 芯片的硬件编码器（非低延迟模式），首个关键帧会检查码流确实是 4:4:4，不是就自动退回 4:2:0；Intel Mac 为 4:2:0。
- Agent 的 `shot` 与 `ui`（Windows UI Automation）在 Mac 被控端暂未支持。
- 自动更新：Mac 版检查的是发布附件 `latest-macos.json`（与 Windows 的 `latest.json` 分开），发版流程还没有产出它，所以目前只能手动更新。

## 测试情况

| 方向 | 结果 |
| --- | --- |
| Mac 主控 → Windows 被控（v1.2.6） | ✅ 局域网直连、VideoToolbox 硬解画面、鼠标点击、键盘 |
| Windows 主控（v1.2.6）→ Mac 被控 | ✅ 局域网直连 58 fps、显示器列表、音量同步 |
| Windows → Mac 粘贴文件 | ✅ 文件夹与文件、修改时间保留 |
| Mac ↔ Mac | ✅ 画面、HEVC 4:4:4（SPS chroma_format_idc = 3） |
| 隐私屏 | ✅ 遮罩上屏且不进采集画面、注入的键鼠可通过、关闭干净；本地键鼠屏蔽待真机手动确认 |
| 后台运行 | ✅ launchd 启动的大厅可采集，kill -9 后 10 秒内重启，电源断言生效 |
| 断开后锁屏 | 待测试（不在开发机上锁屏） |
| Android → Mac 被控 | ✅ 画面、鼠标拖动 / 单击 / 双击（真机）；MuMu 模拟器经连接码连入、弹窗确认后推流；导播台缩略图与甩屏待测（本机只有一块屏） |
| iOS → Mac 被控 | 待测试 |

单元测试：`cargo test -p rc-ident -p rc-proto -p rc-stream -p remote-control` 在 macOS 上全部通过（Windows 专用测试已用 `#[cfg(windows)]` 隔开）。
