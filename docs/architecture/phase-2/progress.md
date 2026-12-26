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

已提交任务行修订、租约与真实子进程恢复，按内容检查上传和下载前缀，收拢 ID 操作与排队流程，处理 Win32、FUSE、直链代际和统计上限。下一步验证跨前端集成、内核可用性、持久化错误反馈和最终指标。
