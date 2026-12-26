# 天翼云盘客户端 (TianyiCloud-Rust)

使用 **Rust + Slint** 开发的天翼云盘第三方桌面客户端，界面按 Windows 11 / Fluent Design 2 的视觉与交互规范重做。
API 实现移植自 [OpenList](https://github.com/OpenListTeam/OpenList) 的 `189pc` 驱动。

除了桌面界面，同一个可执行文件还提供一套 **Headless 命令行**（`tianyi-app -c ...`）：可在没有
DISPLAY / Wayland / 桌面会话的 Linux 服务器、SSH 终端与 Docker 容器里运行，并为脚本和 AI Agent
提供稳定的 JSON 协议。用法、协议与退出码见 [docs/CLI.md](docs/CLI.md)。

## 功能特性

### 登录
- **密码登录**：RSA 加密用户名/密码，验证码内联展示
- **二维码登录**：内嵌真实二维码，完整状态机（获取中 / 等待扫码 / 已扫码待确认 / 已过期 / 失败）
- **登录态持久化**：token 自动保存，会话自动刷新（`getSessionForPC.action` + `refreshToken.do`），启动时自动恢复
- **已保存账号快捷登录**：登录页直接点击账号即可继续登录
- 切换登录方式、刷新二维码、退出登录都会作废在途的异步登录结果（generation 校验），不会出现“旧二维码结果覆盖新会话”

### 文件管理
- 文件列表随可用宽度显示名称、大小、修改时间和类型。目录和视图共享同一份记录，按需生成可见行，切换选择只更新发生变化的行
- 真正的面包屑导航（点击任意层级跳转，与目录 ID 状态严格同步）
- 新建文件夹、重命名（F2 原地编辑）、批量删除（含确认框）、复制、拖动移动、移动到上级
- 提取下载直链后保留文件列表，提示中可进入“下载直链”页查看和再次复制，返回时保留原来的云空间、搜索和路径
- 个人云 / 家庭云空间切换（家庭云端点 `family/file` + familyId，失败自动回退并提示）
- 容量显示、搜索（输入去抖 + 乱序结果丢弃 + 一键退出搜索）

### 传输
- 添加下载、上传或拖入文件后继续浏览当前目录。底部汇总传输中、等待和暂停的任务，只累计正在传输的速度。点击摘要查看详情，Esc 收起并恢复焦点。完整任务页和浮层均按需加载，各显示最新的 200 条匹配记录，统计覆盖全部任务
- **上传**：分片并发上传（线程数可配），支持**秒传**（同 MD5 免流量）、断点续传
- **下载**：按 4 MiB 定长分片 + 有界并发下载；`.part` 始终是目标文件的**合法前缀**（分片按偏移升序整片追加），断点续传不会产生空洞
- **暂停 / 继续 / 取消**：协作式检查点实现，暂停时任务在检查点挂起（保留 HTTP 会话与 multipart 会话），继续时原地恢复，不是“假暂停”，也不等同于取消
- **任务状态机** 支持 Pending / Running / Paused / Canceled / Completed / Failed。启动时仅将失去执行租约的 `Running` 任务恢复为 `Paused`，其他实例仍在传输的任务保持原状态
- **任务历史** 保留 `tasks.json` 数组格式，传输页可以读取旧任务。新版本按任务修订号检查并发修改
- **全局速度限制**：设置页「传输 → 速度限制」五档（不限速 / 1 / 5 / 10 / 20 MB/s），写入 `config.json` 的 `speed_limit`（**字节/秒**，0 = 不限）。上传与下载共用**一个**令牌桶（不是每个任务一个，否则设 1 MB/s、两路并发实际能跑 2 MB/s）。只对**新启动**的任务生效，在跑的任务沿用启动时那个桶；手改成非预设值（例如 3 MB/s）时五段一个都不亮、行内小字写出真实速率，不会显示与实际不符的选中项
- **拖拽上传**：从资源管理器把文件/文件夹拖入窗口，自动上传到当前目录；文件夹递归建目录；批次去重不会重复入队
- **网盘内拖拽移动**：按住拖拽文件到目标文件夹行松开
- **拖出下载**（Windows）：Shift/Alt + 拖动文件行，先把云端文件取到临时目录再交给系统拖放

### 预览
- 音视频由系统播放器流式播放。文档、图片等文件分块写入独立临时目录，成功完成后交给默认程序打开
- 在同一会话和云空间内按文件版本复用未修改的临时文件。最多保留 8 份，磁盘缓存预算为 512 MiB，单个超大文件可单独保留。外部程序改动过的副本会保留在临时目录

### 界面
- WinUI 3 / Fluent Design 2 视觉：中性色分层表面、单一强调色、4px 圆角体系、4px 间距栅格
- 浅色 / 深色 / 跟随系统三态主题，跟随系统时轮询系统偏好并实时切换
- 侧栏分组展示个人云和家庭云，以及传输、直链与挂载。窗口窄于 1148px 时收为图标栏，保留提示与辅助名称
- 文件工作区最大宽度为 1360px。默认窗口可看到修改时间，窄窗仍能通过下拉菜单排序。长路径优先显示当前目录，祖先目录从菜单访问
- 主文件列表在切换工具页时保留，其余页面按需创建。传输明细隐藏后释放行模型，后台任务继续运行
- 账号、文件右键、排序、路径和传输浮层支持键盘操作和失焦收起。错误提示可直接进入失败任务列表
- 零自绘图标：全部图标来自微软官方 Fluent UI System Icons（MIT）的原始 SVG，
  编译期嵌入、以 alpha 蒙版随主题着色，任意 DPI 清晰；默认 Regular、选中态 Filled。
  详见 [docs/ICON_SYSTEM_MIGRATION.md](docs/ICON_SYSTEM_MIGRATION.md) 与
  `crates/tianyi-gui/ui/assets/icons/SOURCES.md`
- 动效统一走 `Theme.motion-*` 令牌（90 / 180 / 240ms）：浮层入场、页面切换淡入、传输详情展开、
  状态切换淡入与控件状态过渡；「减少动画」开关会把全部动效时长归零。
  配方与取舍见 [docs/MOTION_REPORT.md](docs/MOTION_REPORT.md)
- 支持“减少动画”，关闭全部过渡动画
- 快捷键：F2 重命名、Delete 删除、F5 刷新、Ctrl+A 全选、Ctrl+F 搜索、Alt+← 返回上级（均服从焦点，输入框内不触发）
- **四语自适应**：简体中文 / 繁體中文 / English / 日本語；首次启动按系统语言自动选择（其它语言回退英文），设置页「外观 → 语言」可即时切换、无需重启，选择写入 `config.json`。两套词表的分工、切语链路与新增文案/语种的步骤见 [docs/I18N.md](docs/I18N.md)

### 云盘网络挂载（零磁盘文件缓存）

把天翼云盘挂成操作系统的原生文件系统，**读取云端文件内容时一个字节都不写本地磁盘**：

* **Windows**：真正的网络驱动器。`X:\` 与 `\TianyiCloud-<账号>\Personal` 指向同一个
  WinFsp 网络文件系统，`GetDriveTypeW` 返回 `DRIVE_REMOTE`，资源管理器把它归为网络驱动器，
  卷标显示为「天翼云盘 (X:)」。需要先安装 [WinFsp 2.x](https://winfsp.dev/rel/)（只要运行时）。
* **Linux**：只读 FUSE 挂载（fuser），例如 `~/TianyiCloud`。
* 所有读取都是按需 HTTP Range，支持视频拖动、PDF 翻页、大压缩包索引；服务端忽略 Range
  时直接判错，**绝不退化成整包下载**。

```bash
tianyi-app -c mount X: --read-only --no-disk-cache   # 前台挂载，Ctrl+C 或 unmount 卸载
tianyi-app -c mounts --json                          # 当前挂载与读写统计
tianyi-app -c unmount X:
```

GUI 里有独立的「云盘挂载」页（空间选择 / 盘符选择 / 只读与零缓存状态 / 实时速度与流量 /
在资源管理器中打开 / WinFsp 缺失引导）。

细节、零磁盘缓存契约的边界、故障排查与真机验收记录见 [docs/mount.md](docs/mount.md)。

### 命令行 / Headless

- **同一个可执行文件，两种模式**：不带参数打开图形界面；`-c` 进入命令行，并且在**任何图形后端
  初始化之前**就完成模式判定（纯 CLI 构建里那些代码根本不存在）
- **纯 CLI 构建**：`--no-default-features --features cli` 的依赖树里没有 slint / winit / rfd /
  arboard，可在最小化 Linux 镜像与无桌面环境里运行
- **完整命令集**：账号（密码 / 二维码登录、多账号、切换）、文件（ls / info / search / mkdir /
  rename / mv / cp / rm / link / quota / 空间切换）、传输（upload / download / tasks /
  task pause|resume|cancel|remove）
- **交互式 Shell**：`tianyi-app -c` 在终端里进入 REPL，带云端工作目录（`cd` / `pwd`）、
  命令历史与命令名补全
- **机器可读输出**：`--json` 输出固定信封 `{success,data,error}`，stdout 只有结果、日志与进度
  一律走 stderr；`--jsonl` 提供「一行请求一行响应」的常驻会话
- **稳定错误码与退出码**：参数 2 / 认证 3 / 网络 4 / 远端 5 / 本地 IO 6 / 中断 7 / 不存在 8 /
  忙碌 9，错误码字符串同样是契约
- **与 GUI 共享配置和任务** 两个前端共用 `config.json`、`accounts.json` 和 `tasks.json`。跨进程文件锁保护读改写，同一任务同时只能由一个遵守租约的实例执行
- **前台传输** 上传、下载指定 `--no-wait` 时只登记任务。用 `task resume <id>` 直接启动等待中或已暂停的任务。再次指定 `--no-wait` 只会让它处于等待状态

## 技术栈

| 组件 | 说明 |
|---|---|
| `slint` | GUI 框架（声明式 UI，纯 Rust 渲染，无 WebView） |
| `tokio` + `reqwest` | 异步 HTTP 与运行时 |
| `rsa` / `aes` / `hmac` / `md-5` / `sha1` | 天翼云盘签名与加密（AES-ECB、HMAC-SHA1、RSA PKCS1v15） |
| `image` / `qrcode` | 图片解码与二维码渲染 |
| `rfd` | 文件选择 / 确认对话框（仅 GUI） |
| `clap` / `rustyline` / `rpassword` | CLI 参数解析、交互式行编辑与隐藏密码输入（仅 CLI） |

## 项目结构

[架构与数据流](docs/architecture/architecture.md) · [模块边界](docs/architecture/module-boundaries.md) · [验证方法](docs/architecture/testing.md) · [扩展指南](docs/architecture/extension-guide.md) · [第一阶段重构](docs/architecture/refactoring-summary.md) · [第二阶段重构](docs/architecture/phase-2/refactoring-summary.md)

```
crates/
├── tianyi-core/               # 纯 Rust 核心库（无 UI、无图形依赖，GUI/CLI 共用）
│   └── src/
│       ├── api.rs             # 密码、验证码和二维码登录
│       ├── client.rs、client/  # 请求签名、会话刷新与文件端点
│       ├── service.rs、service/ # 账号选择、会话生命周期、路径解析和文件操作
│       ├── cloudpath.rs       # 云端路径解析（. / .. / 中文 / 空格）与本地文件名消毒
│       ├── job.rs             # 一次上传/下载作业的执行体（GUI 与 CLI 共用）
│       ├── store.rs           # 配置存储：主目录→临时目录→内存态降级链、读-改-写
│       ├── flock.rs           # 跨进程排他文件锁（std 原生，零依赖）
│       ├── crypto.rs          # 签名/AES/RSA/MD5/分片大小计算
│       ├── transfer.rs、transfer/ # 上传来源、协议、目录、分片下载与断点
│       ├── task.rs、task/      # 任务状态机、协作式控制、任务归属与持久化
│       ├── torrent.rs         # CAS torrent 生成与解析（bencode）
│       ├── theme.rs           # 系统深色偏好探测（Windows/macOS/Linux）
│       ├── models.rs          # API 数据结构
│       ├── config.rs          # 账号/配置持久化（%APPDATA%/tianyi-cloud-rust）
│       └── file.rs            # 文件类型识别、容量/时间/进度格式化
├── tianyi-mount/              # 只读虚拟文件系统，默认启用 Linux FUSE
│   └── src/                   # CloudFs / 元数据 / Range 读取 / WinFsp / FUSE
├── tianyi-gui/                # Slint 桌面 UI（带 slint / winit / rfd / arboard）
│   ├── examples/              # ui_preview（界面截图）、icon_sheet（图标总览）
│   ├── ui/                    # 组件树、设计令牌、Fluent 图标、页面
│   ├── lang/                  # 编译期打包的 .po（tianyi-gui.po）
│   └── src/                   # controller / backend / preview / dragout / ui_tests / lib.rs（run）
├── tianyi-cli/                # Headless 命令行（clap + rustyline，无图形依赖）
│   └── src/
│       ├── args.rs            # 类型化参数（clap derive）
│       ├── context.rs         # 配置、会话、输出模式、交互策略
│       ├── output.rs          # stdout/stderr 分工、JSON 信封
│       ├── error.rs           # 稳定错误码与退出码
│       ├── cmd/               # 账号、文件、任务、挂载等命令
│       ├── repl.rs            # 交互式 Shell 与 NDJSON 会话
│       ├── notify.rs          # 验证码落盘、终端二维码
│       └── interrupt.rs       # Ctrl+C：先暂停再取消
└── tianyi-app/                # 启动器：先决定模式，再转交 GUI / CLI
    ├── src/main.rs            # 模式判定（不加载任何图形后端）
    └── tests/cli_e2e.rs       # 端到端测试：真实二进制 + 临时配置目录
```

## 构建与运行

```bash
# 默认构建（GUI + CLI，同一个可执行文件）
cargo build --release
./target/release/tianyi-app.exe        # 打开图形界面
./target/release/tianyi-app.exe -c status   # 命令行模式

# 纯 CLI / Headless 构建（依赖树里没有 slint / winit / rfd / arboard）
cargo build --release -p tianyi-app --no-default-features --features cli

# 纯 GUI 构建（不带命令行）
cargo build --release -p tianyi-app --no-default-features --features gui
```

Windows 上含 GUI 的 Release 使用窗口子系统。双击启动时不会创建控制台，传入 CLI 参数时会尝试连接父控制台，并保留重定向。交互式终端可能提前返回提示符。需要等待命令结束时，可在 cmd 中使用 `start /wait "" tianyi-app.exe -c status`，或使用纯 CLI 构建。

开发模式：`cargo run -p tianyi-app`（GUI）、`cargo run -p tianyi-app -- -c status`（CLI）。

仓库根目录的 `rust-toolchain.toml` 固定了 `channel = "stable"`，并声明 `rustfmt` / `clippy` 两个组件
（MSRV 在 `Cargo.toml` 的 `rust-version` 里单独声明，CI 的 `msrv` 作业按它校验）；
`cargo` 在该目录下会自动使用这份工具链清单，无需手动 `rustup default`。

命令行用法、JSON 协议、退出码、SSH / Docker / ARM64 示例与 Agent 调用示例统一在
[docs/CLI.md](docs/CLI.md)。

## 测试与门禁

- **工作区测试** 运行 `cargo test --workspace --locked`。界面测试使用 Slint 无窗口测试后端，覆盖布局断点、键盘焦点、菜单、工具页与文件列表切换、任务摘要、传输浮层和多语言
- **视觉基线** [新版截图](screenshots/after/) 共 35 个场景。用 `pwsh tools/ui-preview.ps1` 重新采集，用 `pwsh tools/visual-diff.ps1 -Before <dir> -After <dir>` 对比。存在显著变化或缺图时退出码为 1
- **性能复测** 见[测量工具说明](tools/ui-perf/README.md)和[本轮验收报告](docs/WINUI_MEMORY_REPORT.md)。原生窗口与软件渲染的数据分开记录
- **代码门禁**：`cargo fmt --all -- --check` 与 `cargo clippy --workspace --all-targets --locked -- -D warnings`
  在 CI 中都是硬门禁（`ci` 汇总作业会因此失败）；`cargo check --workspace --all-targets` 覆盖三平台。
- **本机（MSYS2 ucrt64）跑 clippy**：本机没有 rustup/`link.exe`，`cargo clippy` 会转发到 msvc 工具链而失败，
  用等价替代 `pwsh tools/clippy.ps1`（本质是 `RUSTC_WORKSPACE_WRAPPER=clippy-driver` + `cargo check`），
  详见 [CONTRIBUTING.md](CONTRIBUTING.md)。
- **Headless 门禁**：`cli-headless` 作业在**不安装任何 GUI 系统库**的 runner 上编译
  `-p tianyi-app --no-default-features --features cli`（x86_64 与 aarch64），并用 `cargo tree` 断言
  依赖树里没有 slint / winit / rfd / arboard，最后在无 DISPLAY 环境下跑一次 `-c --json status` 校验协议；
  `cli-e2e` 作业在同样没有 GUI 库的环境里跑 `cargo test -p tianyi-app --no-default-features --features cli`。
- **只出报告、不拦门禁**的两个 CI 作业：`audit`（`cargo-deny` 依赖漏洞/许可证）与 `coverage`
  （`cargo-llvm-cov` 行覆盖率摘要）。它们是 `continue-on-error` 且不在 `ci` 汇总作业的 `needs` 里。

## CI / 发布流水线

| 工作流 | 触发 | 内容 |
|---|---|---|
| `ci.yml` | push 到 `main`、PR、手动 | `cargo fmt --check`、`cargo clippy -D warnings`、三平台 `cargo check`、`cargo test`，以及纯 CLI 构建 / 依赖树断言 / CLI 端到端测试 |
| `build.yml` | 发布 Release、手动触发 | 三平台 × 双架构打包（Windows zip/msi、macOS dmg、Linux AppImage），并额外产出 **Linux x86_64 / arm64 的 CLI-only 产物**（`tianyi-cli-<version>-<arch>.tar.gz`） |

| 平台 | 目标三元组 | 产物 |
|---|---|---|
| Windows x86-64 / arm64 | `x86_64-pc-windows-msvc` / `aarch64-pc-windows-msvc` | `.zip`（便携版）、`.msi`（安装包） |
| macOS x86-64 / arm64 | `x86_64-apple-darwin` / `aarch64-apple-darwin` | `.dmg` |
| Linux x86-64 / arm64 | `x86_64-unknown-linux-gnu` / `aarch64-unknown-linux-gnu` | `.AppImage` |

- 手动触发（Actions → Build → Run workflow）时，每个产物都是独立 artifact，可单独下载；也可填写 `version` 覆盖版本号。
- 发布 Release 时，产物会自动附加到该 Release 的 assets。
- 构建期由 `packaging/ci/apply-ci-profile.py` 把体积优先的 release profile（`opt-level="z"` + `lto="fat"` + `codegen-units=1` + `panic="abort"` + `strip="debuginfo"`）写进工作区 `Cargo.toml`；仓库里提交的 `Cargo.toml` 保持原样，本地构建仍是 `opt-level = 2`。
- arm64 构建使用 GitHub 官方 arm64 hosted runner（`windows-11-arm` / `ubuntu-22.04-arm`），这两个 label 只对公开仓库开放。

## 配置与数据存储

应用数据保存在系统配置目录下的 `tianyi-cloud-rust/`：
- `config.json` — 全局配置（下载目录、并发数、主题、减少动画、界面语言、速度限制 `speed_limit`（字节/秒，0 = 不限））
- `accounts.json` — 多账号及 token（自动刷新；**token 明文落盘**，见「已知限制」）
- `tasks.json` — 传输任务与进度（断点续传恢复；与旧版本格式兼容；写入去抖，关窗时强制 flush）

配置文件损坏不会静默丢数据：`config.json` / `accounts.json` / `tasks.json` 解析失败时改名留档为
`<原名>.corrupt-<时间戳>`（同秒多次则 `-1`…`-9`，再撞则覆盖 `-9`），再从默认值起步。

## API 签名说明

天翼云盘 API 需要以下签名机制（移植自 OpenList）：
1. 每个请求携带 `clientSuffix` 查询参数（`clientType/version/channelId/rand`）
2. 参数经 **AES-ECB**（key = sessionSecret 前 16 字节，PKCS7 填充）加密为 `params`
3. 请求头携带 `Date`（GMT）、`SessionKey`、`X-Request-ID`（UUID）、`Signature`
4. `Signature = UPPER(hex(HMAC_SHA1(sessionSecret, "SessionKey=..&Operate=..&RequestURI=..&Date=..&params=..")))`

## 已知限制

- **分享链接**：客户端只实现了“解析文件下载直链”，没有实现分享链接的创建/管理接口，因此导航项与页面命名为“下载直链”，不展示与能力不符的功能。
- **多选**：支持单选、Ctrl+单击逐项多选、Shift+单击范围选择与 Ctrl+A 全选（选中集合以控制器为唯一事实来源）。
- **键盘可达性**：按钮、图标按钮、导航项、菜单项、复选框、开关、分段控件均可 Tab 聚焦，Space/Enter 触发，且只在键盘操作时显示焦点环；文件列表支持 ↑↓ / Home / End / PageUp / PageDown 移动选择、Shift 扩选（选中行自动滚入视口），以及 F2/Delete/F5/Alt+←/Ctrl+A/Ctrl+F/Esc；对话框打开时背景控件退出 Tab 序列、Tab 在对话框内循环；右键菜单可 ↑↓ 高亮 + Enter 触发；搜索态可按 Esc 退出。账号菜单可用 Esc 关闭、↑↓ 移动高亮 + Enter 触发，窗口失焦时四个浮层一起收掉。**仍未覆盖**：账号菜单没有 Tab 循环、右键菜单按 Tab 仍可能先跳到文件列表（键盘路径实际是方向键 + Enter）、传输行与直链行内部按钮的 Tab 顺序未验证，且**未做真实读屏软件（NVDA / 讲述人）实测**——a11y 断言读的是 accesskit 暴露的同一层，不等价于实测（见 `docs/ROUND4_REPORT.md` §6）。
- **Tooltip 残留**：归属键已唯一化，并加了「切页」与「四个 `ListView` 的 `viewport-y` 变化」两个清零点；但指针静止、行被销毁且不滚动时仍可能残留（没有信号可监，已权衡不做「指针位置 × 归属矩形」的复杂方案）。
- **设置页超高窗口下方留白**：卡片高度只由内容决定（不再被视口拉伸），代价是 1920×1080 下卡片组下方留一块背景——`pages/settings.slint` 注释里的实测口径是内容盒 1008px、四张卡片合计 873px，余量约 135px。Win11 设置页同样是「列表靠上、不拉伸」，这是修「卡片被纵向拉伸」的必然代价，不是漏排。
- **速度限制只对新任务生效**：在跑的传输持有启动时那个令牌桶，换档不会让在途任务突然变快或变慢；拖出下载（`dnd.rs`）走 `DownloadOptions::default()`，不受速度限制约束。
- **`accounts.json` 里的 token 明文落盘**：未接系统密钥链（Windows DPAPI / macOS Keychain 需要平台分支）。
- **跨进程任务冲突** 同一配置目录下的新版客户端分配任务编号、合并变更时持有 `tasks.json.lock`，传输期间只保留该任务的执行锁。另一实例已修改或删除的记录不会被旧快照覆盖。遇到冲突，请重新查看任务，并在执行它的前端暂停或取消。
- **回退到旧版本** 先停止所有传输并退出两个前端，备份配置目录。旧程序可以读取任务数组，但不会遵守执行锁，重写任务表时还可能丢失归属或修订号。避免新旧版本同时使用同一配置目录。
- **取消加载**会终止当前目录或搜索任务。已投递到界面的回调还会检查账号、空间与请求代际。取消界面请求无法撤销已经发送的云端写操作。
- **配置降级未实跑**：配置目录不可写时退到 `%TEMP%\tianyi-cloud-fallback`，日志随之同源；但 Windows 上 `dirs::config_dir()` 走 `SHGetKnownFolderPath`、不读 `APPDATA` 环境变量，无法强制触发该分支，目前只有单测 + 代码链覆盖。
- **Mica / Acrylic**：未引入 Windows App SDK，窗口背景为纯色（Mica 需平台 API 且跨平台不可用），保留系统原生标题栏以保证拖动/贴边/双击最大化/DPI 缩放在所有场景可靠。
- **拖出下载**仅 Windows 实现；Linux/macOS 上会在状态栏提示不支持。
- 下载断点位于目标目录的 `.tianyi-<摘要>.part`。保留旧前缀的兼容读取，校验不匹配时不覆盖旧文件。恢复已绑定任务需使用原账号和云空间。旧任务无法自动识别原账号，请在手动恢复前确认。详见[传输兼容说明](docs/architecture/transfer.md)。

## 免责声明

本客户端仅用于个人学习与自用，天翼云盘接口可能随时变更，请合理使用。

## 许可证

GPLv3

第三方资源：
- 应用内全部 UI 图标来自 [Microsoft Fluent UI System Icons](https://github.com/microsoft/fluentui-system-icons)，
  许可证 MIT，原文见 `crates/tianyi-gui/ui/assets/icons/LICENSE`；
  逐图标来源与上游提交号见同目录 `SOURCES.md`。