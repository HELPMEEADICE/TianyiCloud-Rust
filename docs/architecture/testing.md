# 验证记录与复测

> 本文保留第一阶段记录。当前状态见[第二阶段说明](phase-2/testing.md)。

测试日期为本机 2026-12-26。基线 `c7d5a4a`。下表的完整工作区结果对应 `399d7ef`。此后 `cb4b6e4` 分离传输控制，`1a336be` 修正了前台连续中断。按用户要求停止了编译，末次工作区测试、严格 Clippy 和完整 Release 复查未完成。末次验证单列如下。

- `1a336be` 的 Windows core 和 CLI 合计 251 项通过，两个包的严格 Clippy、工作区格式、Rust 1.92 全目标检查、纯 CLI Release、纯 CLI 应用测试及其严格 Clippy 通过。
- 中间的一次 Windows 工作区回归中，`progress_persist_is_debounced` 在 20 ms 时间窗口测试看到 14 次写入，断言最多 2 次。在上述模块复测中通过。并行构建下仍有时序风险，未改动断言。
- 末次 Linux 交叉检查和纯 CLI 链接通过。Linux 专项 Clippy 重跑时调用了注册表原始 fuser 构建脚本，因宿主为 Windows 退出 101。下文注明通过的 Linux Clippy 是先前使用临时覆盖的阶段结果。

原始构建日志与截图仅保留在本机忽略的 `target/audit` 下，仓库不包含构建产物。

## Windows x86_64 GNU

本机 MSYS2 UCRT64，Rust/Cargo 1.100.0。所有编译使用 `--locked`。时间单位为秒，取 PowerShell Stopwatch 包围命令的总墙钟时间，含 Cargo 目录锁等待。基线和最终构建有不同缓存、磁盘负载和并行任务，不能据此推断编译或运行速度变好。

| 验证项 | 基线 | 阶段结果 |
|---|---|---|
| `cargo fmt --all -- --check` | 1.24 | 通过，最后复查 0.50 |
| `cargo test --workspace --locked` | 260.58 | 通过，79.63 |
| `cargo check --workspace --locked` | 未单独计时 | 通过，0.53 |
| `cargo check --workspace --all-targets --locked` | 83.67 | 通过，49.88 |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | 默认走 MSVC 失败，GNU 等价检查 87.55 | 直接命令通过，40.11，零警告 |
| `cargo build --workspace --locked` | 1.26 | 通过，0.66 |
| `cargo build --workspace --release --locked --target-dir target/optimized -j 12` | 379.89 | 通过，146.42 |
| `pwsh -NoProfile -File tools/check-versions.ps1` | 未单独计时 | 通过，0.44 |

基线 Clippy 入口因 MSVC 缺 `link.exe` 退出 101。在基线 `git archive` 快照上按 CONTRIBUTING 用匹配的 GNU `clippy-driver`、`CLIPPY_ARGS=-Dwarnings` 和 `cargo check --workspace --all-targets` 通过。最终在命令进程设置 `RUSTUP_TOOLCHAIN=1.100.0-x86_64-pc-windows-gnu` 直接运行 Clippy。初始另有一条 Cargo 清单警告，已移除未用声明。并行开发期间遇到 Windows 占用同名测试 exe，待使用者退出后原样复测成功。

## 测试数量

按测试日志中每个 `test result` 的 passed、failed、ignored 加总，包括集成和文档测试。单独执行的驱动测试不重复计数。

| 包 | 基线通过 | 阶段通过 | 验证重点 |
|---|---:|---:|---|
| app | 19 | 20 | 模式、参数、子进程 JSON / NDJSON、真实命令排队 |
| cli | 80 | 87 | 历史过滤、中断、状态机、注册表、UTF-8 补全和超时收尾 |
| core | 108 | 160 | 登录、刷新、空间、路径、协议、传输、持久化 |
| gui | 114 | 124 | Slint 回调、任务、登录、过期结果、预览、多语言 |
| mount | 75 | 105 | 读策略、模拟后端、平台边界、零缓存、文档测试 |
| 总计 | 396 | 496 | 两次均 0 失败，默认忽略从 1 项变为 2 项 |

原有 `winfsp_overlapping_opens_survive_close` 涉及用户映射清理，未执行。新增 `isolated_winfsp_reads_and_cross_process_enumeration` 默认也需驱动，单独执行通过。它使用实际 WinFsp 和隔离的本地模拟云端。验证了网络盘、交错打开与关闭、另一进程枚举子目录、写入拒绝和释放。历史崩溃未复现，不能据此认定根因。`no_disk_cache_audit` 专项 3/3 通过，静态审计与读行为测试相互补充，未做系统级磁盘跟踪。

```powershell
cargo test --locked -p tianyi-mount --test no_disk_cache_audit
cargo test --locked -p tianyi-mount --lib isolated_winfsp_reads_and_cross_process_enumeration -- --ignored --nocapture
cargo test --locked -p tianyi-core --lib
cargo test --locked -p tianyi-gui --lib
cargo test --locked -p tianyi-app --no-default-features --features cli
```

## 特性和界面

- Windows 纯 CLI 的 Debug、Release、严格 Clippy、应用单元与 CLI 端到端均通过。最后一次独立运行 13 项 CLI 子进程测试全通过。`cargo tree --locked -p tianyi-app --no-default-features --features cli` 无 `slint|winit|arboard|rfd` 命中。
- `cargo build --locked -p tianyi-app --no-default-features --features gui` 通过。`cargo check --locked -p tianyi-gui --features icon-sheet --all-targets` 通过。`cargo check --locked -p tianyi-mount --no-default-features --all-targets` 通过。启动器在没有任一前端时明确 `compile_error!`，未将此无效组合当作检查项。
- 在同一机器上分别用两版 `ui_preview` 生成 35 张截图。`tools/visual-diff.ps1 -Noise 0` 严格比对退出 1，34 张逐像素相同。`06-cloud-loading` 有 45 个不同像素，包围盒为 (703,381) 至 (715,393)。同一最终二进制重渲也只有此图变化，96 像素，位置对应动画。按脚本原有默认阈值 60 比较基线与阶段版，34 identical、1 noise、0 changed。未修改阈值或基准图。Slint 布局和语言目录无差异。
- `tools/ui-perf/measure.py` 的注入逻辑在基线和最终结构上检查过。Debug 运行一轮 32 MiB 预览及 128 MiB 本地回环下载，结果通过大小和完成断言。未用这次探针声称吞吐提高。

## 脚本兼容与多进程压力测试

使用两版 Windows 完整 Release，显式指定独立临时 `--config-dir`，仅归一化根目录路径。17 组命令的 stdout、stderr、退出码全部一致。覆盖帮助和版本，status、account list、tasks、quota、ls、info、task info，互斥输出选项、非交互 rm 和未知命令，mount / download / upload / task 帮助，另有一组 NDJSON 输入。rm 在未登录沙箱返回 3，没有发送云端写入。

原有端到端测试曾在第二次 `status` 时不指定配置目录。Windows 的系统目录可能绕过测试环境变量。基线执行过原测试。发现后改为 Windows 和 macOS 使用显式第二个沙箱，Linux 单独验证 XDG 目录，增加精确路径断言。核查 Windows 原账号、配置、任务文件的修改时间均早于本次工作。未用用户账号进行业务验证。

复测脚本用独立临时目录与非交互子进程，每轮屏障同时释放 8 个不同文件的登记操作。执行 `upload --no-wait --to /`，读取 `tasks.json`，再经独立 `tasks` 查询，核对 ID、方向、文件名、路径、字节数与状态。通过与否取决于当前版。脚本只用 Python 标准库。

```powershell
python tools/check-queue.py --base target/audit/base-release.exe --current target/optimized/release/tianyi-app.exe --rounds 5 --workers 8
```

| Windows Release | 成功退出 | 每轮互异 ID | 逐项一致 | 整轮通过 | 批次中位数 |
|---|---:|---|---:|---:|---:|
| 基线 | 40/40 | 2、2、2、2、2 | 10/40 | 0/5 | 225.89 ms |
| 阶段版 | 40/40 | 8、8、8、8、8 | 40/40 | 5/5 | 225.94 ms |

这是调整终端依赖后使用阶段 Release 的复测。较早一轮用同一基线得到 11/40，重构版仍为 40/40。实验检验任务登记正确性。中位数包含进程启动及写盘，不含随后的独立查询。旧版丢失记录，写入量不同。并发调度、后台构建和磁盘缓存均会影响结果。不能从中得出速度提升结论。新工作区如无基线程序，可省略 `--base`，或在单独目录从基准提交构建。

两版 Windows 完整 Release 可执行文件分别为 32,431,104 和 32,502,272 字节。该阶段独立构建的 Windows 纯 CLI 为 7,405,056 字节。文件大小包含链接结果，不代表工作集或安装包大小。

## 最低工具链与失败追踪

- 在项目忽略目录内设置独立 RUSTUP_HOME，安装 Rust 1.92.0 GNU，不改变系统默认。首次编译 ring 时 GCC 子进程失败，经临时编译器包装器优先使用 MSYS2 UCRT64 的 bin 后解决，不修改 ring 源码。
- 随后在基线和重构版均复现 rustyline 19.0.0 的九个 E0658。改用 18.0.1 后，Rust 1.92.0 下 `cargo check --locked --workspace --all-targets` 通过，最后一次复核耗时 85.25 秒。见 [ADR 006](decisions/006-msrv.md)。原生终端的键盘、粘贴和绘制细节未逐个验证。
- 一轮高并发回归中，原读取测试直接枚举整个系统临时目录，读前后目录项相差一个，触发失败。没有把差异文件名写入仓库。改用单独进程同时隔离工作目录和临时目录。读前先要求目录为空，读后继续逐项对比，读取目录失败会使测试失败，子进程退出后还须能非递归删除空目录。静态审计和原读取断言均保留。
- 多次 Windows 默认构建使用了不同缓存。终端依赖调整前全量 Release 为 425.31 秒，最终复测复用了 GUI 等依赖。时长仅用于复现构建环境。

## Linux 和工具链

本机为 Windows，未在 Linux 内核运行程序。Linux x86_64 GNU 交叉检查使用 Rust 1.100.0 目标、Zig 0.14.1 C 工具和 Debian 开发包的 pkg-config 元数据。最初缺 fontconfig 交叉元数据，单独使用动态加载配置与 fontique 的导入不兼容，最后补齐目标端元数据。该检查不等价于 GUI 的 Linux 链接或图形启动。

默认 FUSE 依赖 `fuser 0.15.1` 的构建脚本按宿主系统判断。原脚本在本机交叉编译中止。仅在忽略目录复制锁定版本并在 build.rs 中将该系统判断改成检查 `CARGO_CFG_TARGET_OS`，经 `cargo --config` 的 paths 指向临时副本。未改库实现、Cargo 配置或依赖版本。该副本产生 3 条依赖自身的 dead_code 警告。关闭默认 feature 的挂载检查使用未经覆盖的原始依赖。

| 目标 | 结果 |
|---|---|
| Linux 工作区默认 feature，`check --workspace --all-targets` | 通过，使用上述本地构建脚本与字体库元数据 |
| Linux 纯 CLI Debug 和 Release | 已链接，使用上述临时 fuser。依赖树无图形库，Release 另有 Zig 链接器忽略旧优化参数的警告 |
| Linux core / mount / cli 的 `test --no-run` | 已编译并链接，未执行 |
| Linux mount 无默认 feature | 原依赖下 `--all-targets` 检查通过 |
| Linux mount、cli、core 专项 Clippy | 通过，启用 FUSE 时使用上述临时副本 |

在原生 Linux 上复核应直接使用仓库依赖。可按 CI 安装图形开发库后运行以下命令，再使用专用测试卷验证内核回调。

```bash
cargo check --locked --workspace --all-targets
cargo test --locked --workspace
cargo build --locked --release -p tianyi-app --no-default-features --features cli
cargo clippy --workspace --locked --all-targets -- -D warnings
```

## 未验收环境

没有使用真实账号完成密码、验证码、二维码登录及云端读写，没有验证服务端真实限流、远端原地替换、长时间运行、外部 OLE 拖放、Windows 历史映射恢复、原生 Linux FUSE、macOS、ARM64、MSVC、安装包、签名、远程 Actions 或平台发布。真实云吞吐、峰值内存、精确覆盖率与崩溃后文件系统持久性未测量。
