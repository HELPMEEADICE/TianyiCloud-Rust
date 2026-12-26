# 模块边界与调用契约

路径以各成员的 `src/` 为根。每个入口的使用条件也是相应测试的检查点。完整数据流见[依赖图](dependencies-after.md)。

| 模块 | 负责 | 约束和验证 |
|---|---|---|
| app / main | 二进制入口、模式、Windows 控制台 | 选择 CLI 时不初始化图形。`cli_e2e` 驱动真实子进程。 |
| cli / args、context、cmd | 参数、会话选择、路径和交互规则 | 参数错误、未登录、非交互确认由 CLI 分类。`output`、`error`、`table` 保持外部协议。 |
| cli / interrupt、cmd/transfer | Ctrl+C 次数、前台进度、任务准入及超时收尾 | `watch` 保存订阅前信号，作业与进度定时器同生共死。`--no-wait` 只登记。 |
| cli / cmd/mount、mount/registry | 进程等待、控制文件、注册表、快照和存活检查 | 文件锁和原子替换只管元数据。按实例移除记录，异步命令被丢弃也须回收驱动。 |
| gui / controller/bindings、backend | 注册 Slint 回调、投递与取消 | 按登录、文件、任务、链接、设置、拖动、挂载和关闭分组。后台只拿运行时句柄，更新前校验弱引用和代际。 |
| gui / controller/session、files、transfers、mount | 视图状态、批量操作、排队、刷新与挂载交互 | UI 负责选择和提示。后台携带冻结视图，实际端点及写请求次数由 core 决定。 |
| gui / preview、dragout | 预览文件所有权、平台拖出 | 用户修改的预览要保留。预览与普通下载可以写本地文件，挂载不能复用这两条落盘路径。 |
| core / api | 登录 HTTP、密码和扫码流程、验证码、登录通知 | 不持有窗口，不把 Cookie、跳转 URL 或原始响应写到日志。 |
| core / client、client/session | HTTP 连接池、登录凭据版本、刷新、派生视图 | 同一登录共享刷新结果。外部读取当前凭据用 `token()`，`account().token` 只是初始化快照。 |
| core / client/requests、client/files | 请求签名、响应分类、端点和协议模型映射 | 只读和单次写入口分开。批量操作发起与查询完成状态是两个步骤。 |
| core / service、service/files、cloudpath | 账号选择、恢复、切换、路径到对象 ID、目录遍历 | `FileSession::pinned` 为持有视图的前端提供 ID 操作。服务路径会话另带当前身份检查，网络请求前释放状态锁。 |
| core / models、error | API 响应、展示无关的文件与账号数据、结构化错误 | 列表和搜索共用 `FileObject`，外部响应类型为兼容保留。应用自行决定可展示信息、翻译和退出码。 |
| core / config、store、flock、fsutil | JSON 读写、坏文件留档、进程互斥、存储选择 | 优先使用事务式更新，整表保存只适合调用者确实拥有整份状态的情况。任务和挂载的业务合并策略由各自模块处理。 |
| core / task、task/control、task/scope、task/persistence | 任务状态、执行实例控制、归属标记、脏记录合并 | `enqueue_batch` 成功后才调度。任务 ID 不能证明执行实例相同。 |
| core / job、transfer、ratelimit | 一次传输的参数、进度、结果、来源、分片、协议、速率和断点 | 作业使用已绑定的账号和空间，不负责窗口或命令输出。完整文件摘要和分片摘要不能省略。 |
| core / crypto、torrent | 既有协议签名、摘要及 CAS 格式 | 保留算法和文件格式，合并重复的分片摘要汇总。 |
| mount / session、fs、reader、meta、cache | 后端端口、文件语义、Range 读取、目录和直链快照 | 测试后端无需操作系统驱动。元数据有容量与有效期，内容不写盘。 |
| mount / mount、mount/worker、win、fuse_linux、inode | 平台选择、启动退出、回调、打开记录 | Windows 运行时加载，Linux 按目标编译。FFI 下的指针条件见源码和[挂载说明](mount.md)。 |

## 使用者需要知道的接口变化

第二阶段新增 `FileChange`、`FileSession`、`TaskLease` 和需要确认落盘结果的命令入口。详见[接口与资源边界](phase-2/module-boundaries.md)。

- `TianyiClient::with_store` 绑定凭据回写目标，`for_space` 派生视图，`read_with_refresh` 接受可安全再次调用的读闭包。`CloudService::open_scoped` 不改最近账号。`walk_files` 从已解析的目录 ID 开始，按广度优先顺序返回相对路径和元数据。
- `transfer::UploadSource` 和 `MemoryUpload` 支持新来源，`upload_source` 接受泛型来源，旧的路径函数仍在。`parse_content_range` 提供共同解析，普通下载与挂载采用不同的兼容策略。
- `Task::pending`、`pending_download`、`bind`、`check_scope`，`TaskManager::enqueue`、`enqueue_batch`，`JobRequest::from(&task)` 和 `job::record_outcome` 是两个前端的共用路径。`TransferControl::for_foreground` 将暂停变为返回，`suspend` 用于退出，`same_transfer` 防止旧实例错误收尾。
- 持久化新增可选 `scope`。旧 JSON 文件缺失此字段时按未绑定处理。**Rust 源码兼容性**有一处显式成本，使用公开结构体字面量构造 `Task` 或 `JobRequest` 的外部代码要补 `scope: Default::default()` 或使用构造方法。CLI 的任务输出仍由 `table` 生成。摘要只帮助防止误用，不能作为访问控制或身份认证。
- `store::write_atomic` 提供同目录原子替换。由上层决定并发互斥和业务合并，原子替换本身无法解决多个写者同时读取旧值的问题。

## 保留的边界

`TianyiClient` 仍是已有 Rust 入口。未删除可变账号等低层兼容接口，新业务优先派生视图，不在执行中的客户端上改变身份。GUI 的列表、拖放和重试编排含界面语义，保留在 GUI。目录操作的重复逻辑移到核心后，继续为每个 API 套一层相同签名的服务会使错误来源更难查找。应用没有额外的全局服务容器。
