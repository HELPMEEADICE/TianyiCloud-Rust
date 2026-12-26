# 第二阶段进度

- 分支 [refactor/architecture-decoupling](https://github.com/HELPMEEADICE/TianyiCloud-Rust/tree/refactor/architecture-decoupling)。基准 `1c1f54786b4ddd5f4c26a170d209754985d1c96f`，main 与 origin/main 均为 `c7d5a4a`。
- `fb97fd0` 建立[基线运行](ci-baseline.md)。`f788b5e` 增加 Git 快照静态统计。已完成[初审](audit-before.md)，开始提交隔离特征测试，待检验任务、传输、会话、挂载和前端。
- 本地无工具链操作，无用户改动。所有测试使用模拟数据。真实账号、外部驱动和长期负载未纳入默认验收。

## 特征测试、缺陷修复与集成

均为本分支上的 Refactor CI。标记 `[focused]` 的 push 只跑源码检查和两端无 GUI 的核心、CLI、挂载测试与严格 Clippy。未运行的完整矩阵不算通过。

| 运行 | SHA | 本轮证据 |
|---|---|---|
| [#2](https://github.com/HELPMEEADICE/TianyiCloud-Rust/actions/runs/51942062099) | `4f126b566fa140097cd0262e1831346623d1c87f` | 总状态取消。Windows 测试步骤通过。Linux 原四进程登记出现退出码 6，原断言只记录了空 stderr，不能确定是配置还是 I/O。格式报错已按日志处理。增加沙箱 stdout 诊断并让其余测试目标继续执行 |
| [#3](https://github.com/HELPMEEADICE/TianyiCloud-Rust/actions/runs/51942462263) | `706ed22fa2c4238edf5286f0e6215c97227da37e` | 总状态取消。Linux 四进程复跑、新特征与 FUSE 单测通过。Clippy 指出 read 的 C 缓冲指针类型不符，另有两处格式问题。分别在 939caf8、79280d5 修正 |
| [#4](https://github.com/HELPMEEADICE/TianyiCloud-Rust/actions/runs/51942868960) | `c33d1f3cdb1e08b4dddd0ddaf0d9c77d9785c9d0` | 双平台快速测试和严格 Clippy 均成功，格式失败，2742449 应用远端分页和 ABI 探针的差异 |
| [#5](https://github.com/HELPMEEADICE/TianyiCloud-Rust/actions/runs/51943564876) | `bb5b1556fc950ce944a0d066a2cb56a4004dc5d0` | 完整矩阵成功。Windows 549 通过、原有驱动用例 2 忽略，Ubuntu 531 通过、0 忽略。单独 CLI 21 / 20，各端登记 5 轮全通过。Linux 另有 1 次内核模拟卷运行，日志确认 TIANYI_FUSE_KERNEL_OK。两个 Release 和 1.92 成功 |
| [#6](https://github.com/HELPMEEADICE/TianyiCloud-Rust/actions/runs/51944063173) | `c78f17c57c4c0073b86da016d3b7fbb79b79cd95` | Windows 和 Ubuntu 快速验证通过，source 在挂载快照和重排测试的两处断言报格式错误，b271950 修复 |
| [#7](https://github.com/HELPMEEADICE/TianyiCloud-Rust/actions/runs/51944730458) | `8247bfc990e6b76cf9ad0953abe52b0f6051c771` | 快速矩阵成功。锁竞争与打开失败、修订冲突、显式命令错误及注销保护完成回归。未执行 GUI、MSRV 和 Release |
| [#8](https://github.com/HELPMEEADICE/TianyiCloud-Rust/actions/runs/51945159337) | `49899e6ffd45d13d7228c48c3c1d4e1fc0fa08c2` | 两端工作区测试在 event_tests.rs:19 清理目录遇到 DirectoryNotEmpty。严格 Clippy、源码、MSRV 和两端 Release 成功。工作区后续构建、内核、特性隔离和压力步骤未执行。1ada21d 先销毁测试运行时，等待注销事务完成再严格检查目录清理 |
| [#9](https://github.com/HELPMEEADICE/TianyiCloud-Rust/actions/runs/51946207060) | `e3efdf262851f2dc07963423d54b30b739f6806d` | 快速验证成功。Windows 445 通过、既有驱动测试 2 忽略，Ubuntu 428 通过。两端严格 Clippy 和 source 通过。两端逐项确认硬链接、秒传截断、同步替换和排队确认用例，未包含 GUI、MSRV 或 Release |

首次退出 6 的原始原因未定，未扩大等待时间。普通读取无需竞争任务表写锁，锁轮询复用句柄。写入方仍需在锁内重读和检查修订。八进程压力脚本只额外报告错误分类。

交叉复核还发现中途同步后排队归属会随同编号的新任务变化，秒传标志存在宽整数截断风险，Windows 下载前缀缺少硬链接保护。分别由 a7ae7ff、0a4da15、e3efdf2，cfc30c8 和 1ba82e3 处理。69b5ddc 使用独立管理器和真实 GUI 测试窗口复现替换后关窗的顺序。最终工作区矩阵需同时复验沙箱清理与这些保护。

## 交付提交的核对方法

最后一批代码之后的提交仅更新文档。按[阶段清单](commits.md)找到清单提交，再核对该提交在 [Refactor CI](https://github.com/HELPMEEADICE/TianyiCloud-Rust/actions/workflows/refactor-ci.yml?query=branch%3Arefactor%2Farchitecture-decoupling) 的完整运行。交付回复列出最终 SHA、对应的 Actions 链接与逐项结果，避免把生成清单之前的快速检查当作验收。具体要求见[验证索引](testing.md)。
