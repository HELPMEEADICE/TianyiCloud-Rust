# 第二阶段验证与证据

所有编译、测试、版本工具和性能类脚本仅在 GitHub 托管运行器执行。本机只读写源码、处理文本、执行 Git 操作和读取 GitHub 结果。未调用 Rust 工具链、项目二进制、项目测试、UI 预览、挂载或本机容器。未删除已有缓存和产物。

## 找到这次提交的结果

[Refactor CI 运行列表](https://github.com/HELPMEEADICE/TianyiCloud-Rust/actions/workflows/refactor-ci.yml?query=branch%3Arefactor%2Farchitecture-decoupling) · [逐次运行及完整 SHA](progress.md) · [基准运行](ci-baseline.md) · [工作流](../../../.github/workflows/refactor-ci.yml)

检查分支与 `git rev-parse HEAD`，使用 `gh run list --branch refactor/architecture-decoupling --commit <完整SHA>` 和 `gh run view <编号> --json headBranch,headSha,conclusion,jobs` 交叉确认。最终提交自己的 SHA 与运行编号只能在提交并推送后确定，交付回复和 GitHub 的该提交 Checks 为最终记录。源码和工作流最后一次变动之后的完整构建独立记录，不能继承其他 SHA 的通过状态。

| 作业 | 成功条件 |
|---|---|
| source | stable rustfmt，Tree-sitter 解析全部成员源码和测试，check-versions.ps1 核对工作区及打包模板 |
| windows-latest、ubuntu-latest / workspace | 锁定全目标检查，工作区测试，严格 Clippy，Debug 构建，无默认挂载，GUI 独立构建，CLI 依赖树负向检查、构建与独立进程，5 轮 × 8 进程离线登记 |
| ubuntu-latest 工作区内核专项 | 有可用的 /dev/fuse 与 fusermount3 时运行指定测试，必须在日志中找到独立一行 TIANYI_FUSE_KERNEL_OK。无设备时只报告未验证 |
| 两端 / release | stable 完整工作区的锁定 Release 构建，无打包、发布、签名、上传或部署 |
| Ubuntu / msrv | 1.92.0 全工作区、全目标、锁定检查。Linux 使用原生目标和原始 fuser 依赖 |
| focused | 标题标记快速验证时仅执行源码检查和两端无 GUI 的测试及严格 Clippy。常规推送不启用此作业。两条并发组分别取消过时运行 |

统计只在工作区测试步骤累加各测试二进制及文档测试的 passed / failed / ignored。CLI 独立运行、内核再运行和脚本单列，避免重复。工作流步骤按平台和套件选择。完整验收要求 source、两个 workspace、两个 release 和 MSRV 全部成功。套件外的条件跳过不计入通过数。

## 行为回归索引

| 领域 | 核心测试入口与断言 |
|---|---|
| 会话 | core client/tests.rs、service.rs。并发刷新合并、同轮失败与新轮重试、写入失败后按最后已保存凭据重试、外部重登录、空间与注销隔离、换号后不继续写 |
| 文件 | core service/files.rs、client/tests.rs。路径、同名对象、分页终止、部分失败的发送顺序、单次写与容量选择 |
| 上传下载 | core transfer/tests、download/prefix.rs。可重读来源、分片摘要及授权、空文件、已存在标志、实际 PUT、初始化与提交次数、Range、前缀、直链、取消与恢复 |
| 任务和配置 | core task.rs、tests/persistence.rs、tests/task_lease.rs、flock.rs、store.rs、config.rs。用许可、确定的 Instant 和子进程管道覆盖争用、进度合并、异常退出、数据损坏与重试 |
| CLI | app tests/cli_e2e.rs 用临时配置和隔离环境启动真实进程，验证 JSON、NDJSON、UTF-8、多进程及任务生命周期。cli interrupt.rs 和 cmd/transfer.rs 验证两次中断边界与超时析构。check-queue.py 核对每个输入、返回编号、磁盘行和 tasks 查询 |
| GUI | 真实 Slint 测试窗口和临时配置，含事件失效、排队、重试、关窗、迟到的挂载与注销。先结束阻塞池事务再清理沙箱。不使用桌面截图或用户配置 |
| 挂载 | mount tests/no_disk_cache_audit.rs、scoped_session.rs、fs、reader、inode、win。覆盖内存后端、严格 206、无磁盘内容缓存、平台错误、独立句柄、统计、失效和卸载。内核模拟卷以读目录、两次打开、偏移读、EOF、写入拒绝、卸载确认作为成功条件 |

## 未覆盖项

Windows 原有的两个真实 WinFsp 用例 `isolated_winfsp_reads_and_cross_process_enumeration` 和 `winfsp_overlapping_opens_survive_close` 保持忽略。未新增忽略。未执行真实账号、真实云盘、长时间限流、峰值 RSS、外部 OLE 拖放、历史盘符修复、安装包、签名、发布、macOS 或 ARM64 验证。未修改 Slint 布局，无截图对比结论。
