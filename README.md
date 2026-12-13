# RdpScreenWall

把若干台 Windows 主机的远程桌面嵌进**同一张网格**里：集中连接、集中查看、双击放大。
每格实时显示延迟 / 帧率 / 带宽，选中即直接操作远端。

用**纯 Rust 的 RDP 协议栈**（[IronRDP](https://github.com/IronRDP/ironrdp)）与 [egui](https://github.com/emilk/egui)
自研渲染路径重写——画面、缩放、动态分辨率全部握在自己手里，不再依赖系统自带的 `mstscax.dll` ActiveX。

![CI](https://github.com/kuyue16-code/RdpScreenWall-rs/actions/workflows/ci.yml/badge.svg)
![License MIT](https://img.shields.io/badge/license-MIT-green.svg)
![Platform](https://img.shields.io/badge/platform-Windows%2010%20%2F%2011-0078D4.svg)
![Rust](https://img.shields.io/badge/rust-1.85%2B-orange.svg)
![Tests](https://img.shields.io/badge/unit%20tests-268-brightgreen.svg)

> **状态：开发中。** [RdpScreenWall](https://github.com/kuyue16-code/RdpScreenWall)（C# / WinForms）仍是日常使用的发布版本；
> 本仓库按子项目逐项对齐它的功能，目前**单台主机已完整可用**（连接、画面、键鼠、剪贴板、动态分辨率），
> 多路并发与性能优化在子项目 3。

## 界面

![主界面：每行三台的屏幕墙](docs/screenshots/main.png)

| 添加 / 编辑主机 | 设置 |
| --- | --- |
| ![添加主机](docs/screenshots/add-host.png) | ![设置](docs/screenshots/settings.png) |

截图里是示例主机（地址取文档专用网段 `192.0.2.0/24`），不含真实环境信息；版本角标以仓库当前 tag 为准。

## 亮点

- **纯 Rust，无 ActiveX**：协议栈、解码、渲染、缩放全在进程内，不拉起 `mstsc` 控件，也不受它的显示怪癖牵连。
- **一屏看多台**：每行 1–20 台、16:9 / 4:3、随窗口自适应；一格一个会话线程，互不拖累。
- **每格实时指标**：TCP 往返延迟（RTT）、帧率、上下行带宽，网络惯例 `Mbps` 与文件单位 `MB/s` 一键切换。
- **选中即操作**：鼠标停在画面上就直接控制那一台（移动 / 左键 / 中键 / 侧键）；双击画面是远端里的双击，双击标题才放大。
- **动态分辨率**：窗口多大，远端桌面就调多大，带三重节流避免反复重新激活造成的卡顿。
- **剪贴板与文件**：文本 / 图片双向；本地复制的文件可直接粘贴进远端，或把文件从桌面拖进某一格。
- **画质与带宽**：流畅 / 高清 / 超清 / 原画 / 自动可选，刷新率上限与固定帧率可调，支持线路压缩与只传变化区域。
- **密码不出本机**：Windows DPAPI（CurrentUser）加密落盘，换机或换用户即无法解密。

## 为什么要重写

C# 版把远程桌面托管在 `mstscax` ActiveX 里，显示质量长期受宿主限制：

- 动态分辨率切换后缩放失效，返回小窗口要翻转 `SmartSizing` 才能压缩；
- 切换放大主机时会闪出小窗口；
- 事件订阅失败（`CONNECT_E_CANNOTCONNECT`），拿不到远端真实分辨率。

换成自研渲染路径以后，帧缓冲、缩放策略、纹理上传都握在自己手里，这类问题从根上消掉；
代价是要自己承担协议与会话管理——这正是本项目的主体。

## 现在能做什么

| 能力 | 状态 |
| --- | --- |
| 主机增删改查、搜索、快速填入（两栏表单：分辨率下拉 + 自定义宽高、密码显示开关、保存并连接） | ✅ |
| 批量导入（CSV / TXT / 粘贴、多分隔符、引号字段、表头忽略、重复检测、实时预览） | ✅ |
| 屏幕墙网格（每行 1–20 台、16:9 / 4:3、随窗口自适应） | ✅ |
| 每格实时指标（TCP RTT 延迟 / 帧率 / 上下行带宽）与格内连接按钮 | ✅ 界面已核对，数值待真机 |
| 屏幕墙内直接操作远端（选中即操作：移动 / 左键 / 中键 / 侧键） | ✅ 已实现，操作手感待真机 |
| └ 双击归属：双击画面 = 远端里的双击，双击主机标题才放大 | ✅ |
| 侧栏宽度拖动与隐藏恢复、放大查看状态机 | ✅ |
| 连接：TCP → TLS 1.2/1.3 →（NLA / CredSSP：NTLM） | ✅ 真机验证 |
| 画面渲染、键鼠输入、滚轮、指针坐标换算 | ✅ 真机验证 |
| 剪贴板重定向（MS-RDPECLIP，文本 / 图片） | ✅ 通道已协商 |
| 文件剪贴板转发 v1（本桌 Ctrl+C 文件 → 远端 Ctrl+V；文件拖到某格直接送达） | ✅ 后端独占线程 + 组合键修正后真机可用 |
| 动态分辨率（MS-RDPEDISP） | ✅ 带三重节流 |
| 画质：流畅 / 高清 / 超清 / 原画 / 自动（颜色深度、桌面特效随档位） | ✅ 参数换算有单测，观感待真机 |
| 画面刷新率上限：30 / 60 / 144 / 240 / 360 Hz / 自动，可选固定帧率 | ✅ 节拍有单测，效果待真机 |
| 硬件加速开关（显卡渲染 / 软件渲染） | ✅ 本机两种都启动过 |
| 线路压缩、只上传画面变化的区域 | 🚧 逻辑有单测，省了多少带宽待真机 |
| 配置读写与 C# 版兼容、DPAPI 密码加密 | ✅ |
| 多路并发与性能（10 台） | 🚧 子项目 3 |
| 音频重定向 | ❌ 未启用 RDPSND |
| 图形管线（GFX：ClearCodec、渐进式 RemoteFX 等） | ❌ 上游 IronRDP 0.17 尚未支持；客户端现在通告的是 RemoteFX（非渐进式），实际用哪种编码由服务端决定 |

## 快速开始

### 环境

- Windows 10 / 11（x64 或 x86）
- [rustup](https://rustup.rs/)，Rust ≥ 1.85（edition 2024；日常开发用 1.100）

TLS 用系统 SChannel（`ironrdp-tls` 的 `native-tls` 后端），NLA 用 SSPI，**不需要 NASM**；依赖里的
`libz-sys` 要用 MSVC 的 `cl.exe` 现场编一份 zlib，所以要装 Visual Studio Build Tools。

### 构建与运行

```powershell
cargo build --release
# 产物：target/release/rdp_wall_ui.exe
```

发布版是 GUI 子系统程序，双击启动不会出现控制台窗口。

构建失败在 `libz-sys` 上且没有任何错误细节，通常是 `target/` 的路径里有中文（Windows 用户名是中文）；
改用一个纯英文的 `CARGO_TARGET_DIR` 就能过，详见 [CONTRIBUTING.md](CONTRIBUTING.md#构建排错目标目录路径里有中文)。

### 测试

```powershell
cargo test --release --workspace   # 268 项：core 42 / rdp 125 / ui 101（另有 2 条动真剪贴板的用例默认跳过，见 CHANGELOG 0.9.4）
cargo clippy --workspace --all-targets --release -- -D warnings
cargo fmt --all --check
```

这三条一起由 CI（`windows-latest`）把关。

### 连接探针

排查协议层问题时用命令行探针，不经过界面：

```powershell
cargo run --release -p rdp_wall_rdp --example probe_connect -- `
  --host 192.0.2.10 -u <用户名> -p <密码> --seconds 20 --resize 1244x840 -o frame.bmp
```

它会连一次、收帧、发一次点击、请求一次改分辨率，把最后一帧存成 BMP，并打印完整的 `tracing` 协议日志。

画质与线路压缩也能指定，用来在真机上对比各档的表现：`--quality 流畅|高清|超清|原画|自动`、`--no-compression`。

## 架构

```text
crates/core    领域与数据：模型 / 配置存储 / DPAPI / CSV / 日志         无 UI、无网络
crates/rdp     会话引擎：连接 / 解码 / 帧 / 输入 / 动态分辨率 / 剪贴板   无 UI
crates/ui      egui 界面：侧栏 / 屏幕墙 / 放大视图 / 对话框
```

依赖方向严格单向：`ui → rdp → core`。`core` 与 `rdp` 不引入任何界面代码，所以它们能脱离窗口单独测。

```text
UI 线程（egui，每帧重建界面）
  │  命令通道（mpsc，有界 512）：Pointer / Keyboard / Resize / Disconnect
  ▼
会话线程（每台主机一条 OS 线程，线程内跑 current-thread tokio）
  ├─ 收包 → ActiveStage::process → 解码进 DecodedImage → 记下这一帧变了哪一块
  ├─ 剪贴板：剪贴板线程（隐藏窗口 + 消息循环）→ 无界通道 → 会话循环；会话循环按 100ms 查一次本机剪贴板，变了就通告远端
  └─ 帧通道（watch，携带 Arc<Frame>：整帧缓冲 + 这一帧的变化区域）+ 状态广播（broadcast）
  ▼
UI 线程：每发布一帧被唤醒一次 → 只把变化的那一块搬上纹理 → 重绘
```

几个不显然的取舍，完整清单见 [docs/design.md](docs/design.md) §13：

- **一台主机一条 OS 线程**，而不是共享运行时里的任务——ironrdp-async 的连接序列把 `&dyn PduHint` 带过 await，future 不是 `Send`。
- **帧缓冲是整帧，发布的是变化区域**：会话线程只把协议库报告的变化区域抄进缓冲，并记在帧上；界面只把那一块搬上纹理，跳过了几帧就把这几帧变过的区域合并补上。仍然只通知「最新一帧」：界面跟不上时中间帧被覆盖，会话线程不会因为界面而堆积。
- **帧确认跟着画面走**：画面被刷新率上限压住时，对服务端的帧确认一起压着，到点发布时才发。服务端收不到确认就不会把画面发得比这里处理得快，刷新率上限才真的能省流量。
- **刷新率是上限，不是目标**：远端只在画面变化时才发数据，通常每秒 30–40 帧；上限设得比它高，每一帧照发。
- **硬件加速关掉时换软件渲染**：选显卡适配器的那一步改成选处理器适配器（Windows 自带的 WARP），其余代码不变。
- **剪贴板后端独占一条线程**（每路会话一条）：远端内容在本机剪贴板上是延迟渲染，谁来取都得它的隐藏窗口现场提供，而它提供时要停下来等会话循环去远端取数。两者若挤在同一条线程上，就没有谁能去取，界面一按 Ctrl+V 就冻结 10 秒。
- **鼠标归属按视图分开**：放大视图整块画面都归远端；屏幕墙里只发移动与左 / 中 / 侧键，滚轮留给网格翻页、右键留给格子菜单。否则滚一下就是远端和网格各滚一次，格子菜单也弹不出来。双击同理——双击画面是远端里的双击，放大要双击主机标题。
- **动态分辨率三重节流**（尺寸连续保持 300ms、与上次相差超过 5% 且不少于 32px、没有请求在等回音）：改一次远端分辨率要走 Deactivate All → 重新激活，实测冻结 350ms；不加节流时拖一下窗口边框就是每秒十几次冻结。

## 配置与兼容

- 读写结构与 C# 版一致（`Profiles` / `Settings`，PascalCase 键），旧配置直接可用。
- 0.10.0 新增四个设置键：`PictureQuality`（画质）、`RefreshRate`（画面刷新率）、`FixedFrameRate`、`HardwareAcceleration`；0.9.0 新增 `BandwidthUnit`。旧配置里没有它们时按默认值读取（自动 / 自动 / 关 / 开 / Mbps），无需迁移。
- 目录解析：`%AppData%\RdpScreenWall` → 程序目录 `RdpScreenWallData` → `%LocalAppData%\RdpScreenWall` → 临时目录；不可写时自动迁移并保留原数据。
- 密码用 **Windows DPAPI（CurrentUser）** 加密，不以明文落盘；配置文件复制到另一台机器或另一个 Windows 用户后无法解密，需要重录。
- 每次写入维护 `data.json.bak`，主文件损坏时可回退。

## 已知限制

| 限制 | 原因 |
| --- | --- |
| 刷新率设得再高，画面也不会更快 | 远端只在画面变化时才发数据，连续拖动时约 30–40 帧/秒；图形管线（GFX）上游还不支持。设置里的刷新率只能往下压，不能往上提。客户端一侧不是瓶颈：实测界面收到的帧号与会话发出的只差 1–2 帧、输入到第一帧 5–8ms（数据见 design.md §13.3） |
| 画质、刷新率、线路压缩的实际效果还没有在真机上量过 | 三者都是协议层的改动，而开发机上没有可连的远程主机：参数换算与节拍逻辑有单测，省了多少带宽、画面是否连贯要连上真机才知道（确认步骤见 CHANGELOG 0.10.0） |
| 画质、刷新率、固定帧率改了要重连才生效 | 颜色深度与桌面特效在连接建立时一次谈定，会话中途改不了。刷新率与固定帧率是本程序自己的出帧节拍，本可以中途更换，这里与画质保持同一规则 |
| 硬件加速只管界面渲染 | 画面解码始终在处理器上做（IronRDP 不支持用显卡解码） |
| 硬件加速关掉后没有软件渲染器可用 | 个别机器上可能没有软件渲染器（Windows 自带的 WARP）。此时程序改用显卡启动，并把这个开关写回「开启」 |
| 文件转发 v1 只处理普通文件 | 文件夹需要额外子流协议；远端 → 本地的文件下载也未实现（文本方向已可用） |
| 没有音频重定向 | 未启用 RDPSND |
| `Esc` / `F11` 只作用于本地，不转发远端 | 放大视图必须随时有一个能退出的键 |
| 键盘只在放大视图里发给远端，且要先点一下画面 | 屏幕墙的键盘留给本地快捷键和搜索框；放大视图里标题行会写明「键盘已发往远端」还是「未发往远端」 |
| 屏幕墙里的滚轮与右键不发远端 | 滚轮是网格在翻页、右键是格子菜单；要滚远端页面或用远端右键菜单，双击放大那一格 |
| 小键盘按主键区扫描码发送 | egui 只给逻辑键，分不清物理键位 |
| 中文输入法未验证 | 排在子项目 4 |
| `tracing` 还没落进 `app.log` | 子项目 4；现在排障用探针示例 |

## 里程碑

- [x] **1 骨架与数据层**：workspace、模型 / 存储 / DPAPI / CSV / 日志、界面外壳，兼容旧 `data.json`
- [x] **2 单会话 RDP 引擎**：连接、渲染、键鼠、剪贴板接入一格，真机走通验收
- [ ] **3 多会话与屏幕墙**：会话单例与队列、多路渲染性能、10 台并发
- [ ] **4 完善与发布**：失败详情打磨、连接栏、输入法、`app.log`、单文件打包

每个子项目单独出验收，不合并成一次大改。

## 文档

- [CHANGELOG.md](CHANGELOG.md)——每个版本改了什么，以及当时的验证范围（哪些真机核对过、哪些还没有）。
- [docs/design.md](docs/design.md)——设计、线程模型、动态分辨率流程、功能对齐清单，以及**与设计不一致的实现记录**与真机验证 / 量测数据。
- 界面与操作对照 C# 版：见 [RdpScreenWall](https://github.com/kuyue16-code/RdpScreenWall) 的 README。

## 参与

见 [CONTRIBUTING.md](CONTRIBUTING.md)。安全相关的发现请走 GitHub 的 Private vulnerability reporting，不要开公开 issue。

## 许可

[MIT](LICENSE)
