# 参与开发

## 环境

Windows 10 / 11 + [rustup](https://rustup.rs/)（Rust ≥ 1.85）。TLS 与 NLA 走系统 SChannel / SSPI，
不需要 NASM；但依赖里的 `libz-sys` 会用 MSVC 的 `cl.exe` 现场编一份 zlib，所以要装 Visual Studio
Build Tools（或别的可用 MSVC 工具链）。

### 构建排错：目标目录路径里有中文

`target/` 的完整路径含非 ASCII 字符（Windows 用户名是中文时会这样）会让 `libz-sys` 的构建脚本失败，
而且**一行错误都不给**：

```text
error: failed to run custom build command for `libz-sys v1.1.33`
  error occurred in cc-rs: command did not execute successfully (status code exit code: 2): "...\cl.exe" ...
```

`cl.exe` 单独手跑是同一份文件成功的，所以不是工具链坏了，是把编译产物写到那条路径上时它静默退出。
把构建目录挪到纯英文路径即可：

```powershell
$env:CARGO_TARGET_DIR = 'C:\build\rdp-wall'   # 只对当前会话生效
```

要长期生效就写进**用户级** `%USERPROFILE%\.cargo\config.toml`：

```toml
[build]
target-dir = "C:/build/rdp-wall"
```

这条设置是随机器变的，所以仓库里不放 `.cargo/config.toml`：硬编码路径会让别人的构建和 CI 缓存
跟着一起歪。CI 用的是 GitHub Runner 的英文路径，不受影响。

## 常用命令

```powershell
cargo build --release                    # 界面程序在 target/release/rdp_wall_ui.exe
cargo test --release --workspace         # 单元测试
cargo clippy --workspace --all-targets --release -- -D warnings
cargo fmt --all --check
```

CI 跑的就是这四条，本地先过再提。

## 结构约束

- 依赖方向只能是 `ui → rdp → core`。`core` 与 `rdp` 里**不要**出现 egui / eframe 的类型，它们要能脱离窗口测试。
- `core::model` 的字段与 `data.json` 的 PascalCase 键一一对应，改字段就是改配置格式，会破坏与
  [C# 版](https://github.com/kuyue16-code/RdpScreenWall)的兼容，必须同步更新迁移与测试。
- 会话引擎每台主机一条 OS 线程（future 不是 `Send`），不要顺手改成共享运行时里的任务。

## 测试

- 新增或修改行为先写失败测试，看着它红，再写实现让它绿。
- 纯逻辑（解析、布局计算、状态机、错误分类）用单测覆盖；协议与真机行为靠探针示例
  `cargo run --release -p rdp_wall_rdp --example probe_connect -- --help` 验证，并把结论记进
  [docs/design.md](docs/design.md) 的实现记录。
- 涉及真实主机的验证**不要把地址、账号、密码提交进仓库**，文档里用文档网段地址（如 `192.0.2.10`）。

## 界面文案

面向使用者的文字统一用中文，包括状态栏、错误详情、对话框按钮与提示。技术错误码可以保留原文，
但要配一句能看懂的说明和排查建议。

## 提交信息

用中文写「为什么」，格式 `<type>(<scope>)：<做了什么>`，例如：

```text
fix(ui)：动态分辨率加节流，拖窗口不再把画面冻成一片
```

`type` 常用 `feat` / `fix` / `docs` / `test` / `chore`；`scope` 用 crate 名（`core` / `rdp` / `ui`）。

## Pull Request

- 一个 PR 做一件事，描述里写清楚动机与验证方式。
- 改到使用者看得见的行为，就同步更新 [CHANGELOG.md](CHANGELOG.md)，并把 `[workspace.package]` 里的
  版本号一起升；验证只做到界面层或只做了单测的，在记录里写清楚，不要含糊成「已验证」。
- CI 必须全绿；改到界面请附截图。
- 不要提交 `target/`、`data.json`、抓帧结果（`.gitignore` 已覆盖，但请注意别 `git add -f`）。
