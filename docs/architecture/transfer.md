# 传输、作业与任务表

本页说明 [tianyi-core](../../crates/tianyi-core/src/) 的公开入口、兼容约定和失败边界。普通下载明确向用户选择的本地路径写文件。[挂载读取](mount.md) 只共用 Range 解析器，不进入普通下载的落盘链路。

## 依赖与职责

```mermaid
flowchart TD
    GUI["GUI controller/transfers"] --> Job["job::run / record_outcome"]
    CLI["CLI cmd/transfer"] --> Job
    GUI --> Task["task::TaskManager"]
    CLI --> Task
    Task --> Store["task/persistence · TableStore"]
    Store --> Lease["task/persistence/lease · TaskLease"]
    GUI -->|执行期间持有| Lease
    CLI -->|执行期间持有| Lease
    Job --> Task
    Job --> Scope["task/scope · TaskScope"]
    Job --> Upload["transfer/upload · UploadPlan"]
    Job --> Folder["transfer/folder · 目录遍历"]
    Folder --> Upload
    Upload --> Source["transfer/source · UploadSource"]
    Upload --> Protocol["transfer/protocol · 初始化、授权、PUT、提交"]
    Job --> Download["transfer/download · DownloadRound"]
    Download --> Dest["download/destination · 文件名与目标锁"]
    Download --> Prefix["download/prefix · 续传、按序写入与校验发布"]
    Download --> Link["DownloadLink · 直链与重取次数"]
    Dest --> Scope
    Link --> Client["TianyiClient"]
    Download -->|Range GET| Client
    Protocol --> Client
    Folder --> Client
    Download --> Control["task/control · TransferControl 和 ProgressCallback"]
    Upload --> Control
    Reader["mount::reader"] --> Parser["transfer::parse_content_range"]
    Download --> Parser
```

[transfer.rs](../../crates/tianyi-core/src/transfer.rs) 保留原路径入口、选项、结果和低层协议函数。原 `upload` 同时承担路径读取、摘要、协议、并发调度和可选 CAS 文件生成。现在协议层只处理远端请求和响应，调度器持有本次上传计划，来源控制独立读游标。目录上传在整棵树上复用一个冻结的空间视图。`job::run`、公开上传与下载入口均固定本次使用的空间，共享登录会话和连接池。直接调用低层分步协议时，由调用方保持同一空间。

[任务表](../../crates/tianyi-core/src/task.rs) 保存排队与运行状态，[作业](../../crates/tianyi-core/src/job.rs) 负责一次执行和结果映射。前端控制何时启动和如何显示。核心不依赖 Slint、CLI 参数或平台文件系统适配器。

## 任务归属与生命周期

1. 上传使用 `Task::pending`，下载使用 `Task::pending_download` 保存远端 ID、长度及可用版本。`remote_folder_id` 延续原有含义，上传表示父目录，下载表示文件。调用 `Task::bind` 绑定当前账号与云空间，随后用 `TaskManager::enqueue` 或 `enqueue_batch` 登记未编号的 Pending 任务。
2. `Task::check_scope` 校验恢复时的归属。`JobRequest::from(&task)` 复制登记时的输入，`job::run` 对实际执行的冻结视图再次校验。切换账号、个人云与家庭云或家庭 ID 时，已绑定任务会要求切回原空间。单纯的令牌轮换不影响归属。
3. GUI 在取得并发许可后认领任务，CLI 在进入前台作业时认领。`TaskManager::try_start` 只接受 Pending，在确认修订号、取得独占租约并提交 Running 后才返回 [TaskLease](../../crates/tianyi-core/src/task/persistence/lease.rs)。两个前端随后读取已认领的行构造作业。CLI 的 `--no-wait` 跳过认领，后续可直接用 `task resume <id>` 启动。
4. `job::options_for` 从配置和调用方提供的共享限速桶构造上传、下载参数。进度回调给出累计字节，目录上传按各文件起始偏移累加，避免将重复的完成回调计入两次。
5. `JobOutcome::status` 统一结果映射。`job::record_outcome` 在同一内存临界区处理状态、速度、错误和完成进度，再尝试一次写盘。删除后或状态机拒绝转换时返回 false。调用方持有租约直到作业收尾。GUI 另用 `same_transfer` 拦截同一 ID 的旧实例回调。

| 操作 | 检查点行为 | 恢复方式 |
|---|---|---|
| 已排队但尚未认领的 GUI 任务暂停 | 等待期间不占用传输并发许可 | 重新排队，保留原空间视图 |
| 活跃 GUI 任务调用 `pause` | 默认控制器通过 watch 等待，保留当前 future 和执行租约 | `is_running_here` 确认后唤醒同一控制器 |
| CLI `for_foreground` 调用 `pause` | 返回 `Error::Paused`，普通下载保留前缀 | 再次运行任务并创建控制器 |
| 退出或登出调用 `suspend` | 唤醒已挂起检查点，结束本次实例，保留下载前缀 | 使用新实例 |
| 用户调用 `cancel` | 返回 `Error::Canceled`，普通下载尝试删除本次临时文件 | 已取消实例不可恢复 |

控制信号和进度回调在 [task/control](../../crates/tianyi-core/src/task/control.rs) 中定义。公开的 `task::TransferControl` 和 `transfer::ProgressCallback` 导入路径不变。CLI 第一次 Ctrl+C 请求暂停。如果在入口或首个检查点确认前收到第二次 Ctrl+C，则取消优先。确认后其他分片遵守同一结果，迟到的按键不能把已保留的断点改为取消。

只有正在下载的实例接收到取消并执行清理时才会尝试删除当前前缀。`task cancel` 和 GUI 中没有活跃控制器的取消只修改可操作的任务记录。另一个实例仍持有执行租约时，必须在该实例中暂停或取消。

暂停与取消是协作式的。进入单文件传输前已暂停或取消会直接返回对应结果。进行中的网络请求、限速等待和文件操作可能延迟响应。暂停无法撤销已经提交的远端写入。活跃上传在同一 future 恢复时保留会话，进程退出后需重新计算摘要并初始化。未假设服务端允许跨会话复用分片。

## 分片与资源上限

上传的 `buffer_unordered` 与下载的 `buffered` 共用 [parallel_chunks](../../crates/tianyi-core/src/transfer.rs)。单个传输把请求的并发数限制在 1 到 8，再按 256 MiB 除以每片字节数向下取整来缩小窗口，至少保留一片。配置值本身不改写。

| 路径 | 规划和内存边界 |
|---|---|
| 上传 | 默认 3 路，按 `crypto::part_size` 自动选片，常规起始大小 10 MiB。分片数最多 1999。显式设置时，单片实际长度不得超过自动片长与 256 MiB 中的较大值。超限在打开来源计算摘要前报错。自动片长超过预算的超大文件按单片依次发送。 |
| 下载 | 默认 4 路，每片 4 MiB。零片长沿用默认值，执行时最大 256 MiB。公开 `plan_chunks` 仍按调用者的参数返回完整列表，下载引擎直接使用惰性迭代器。 |

例如 50 MiB 的分片即使指定 8 路也最多同时处理 5 片。以上预算只计算单次传输中应用持有的分片正文。多个任务、HTTP 与文件系统缓冲、摘要表和用户自备的内存来源都会额外占用内存。未测量进程峰值。

## 上传与目录

- [UploadSource](../../crates/tianyi-core/src/transfer/source.rs) 需要稳定名称、长度、内容和可从指定偏移并发独立读取的异步 reader。`Path` 保持原文件路径调用方式。`MemoryUpload` 借用字节切片，按偏移切片时不复制整份数据。临时文件可直接用路径，虚拟文件可实现相同契约并调用 `upload_source`。不可重读的字节流不符合当前协议。
- 先完整读取一次并增量计算全文件及每片大写 MD5，工作缓冲最大 1 MiB。短读不会改变边界，声明长度与实际读取不符会报错。空文件保留一个空片。`crypto::slice_md5` 复用上传和 CAS 的既有聚合规则。只有本地来源启用 CAS 时才计算可选分片 SHA-1，普通上传提交成功后尝试生成旁路文件。旁路写入失败会记录警告。
- [UploadPlan](../../crates/tianyi-core/src/transfer/upload.rs) 只初始化一次。服务端指示 `fileDataExists == 1` 时跳过 PUT，未命中时复用此次 `uploadFileId`。单片授权必须匹配请求的片号。[授权解析](../../crates/tianyi-core/src/transfer/protocol.rs) 拒绝解析成相同数字的多个有效条目，如 `partNumber_1` 和 `partNumber_01`。初始化、授权与提交不因异常响应自动重放。
- 普通上传在读入 PUT 缓冲时增量计算并核对分片 MD5，末片还要确认 EOF。读到预期长度前遇到 EOF、同长度改写导致摘要不符或末片后还有数据，都会阻止该片发送和最终提交。限速时按至多 64 KiB 的读入段计费。每片只对可重试错误尝试至多三次，复用同一授权并克隆已校验的 `Bytes` 句柄。分片失败日志不输出签名地址或远端正文。
- 两条路径提交前均重新检查来源长度。秒传不再读取正文，已经上传的片也不会全部读回。秒传命中后发生的同长度改写和读完某片后对该片的外部修改仍需由来源方防止。MD5 用于协议一致性检查，不能替代稳定快照。
- 目录使用显式遍历栈，逐层创建云端目录。`cloudpath::dir_size` 与 `collect_local_files` 共用本地枚举，统计属于尽力估算。普通文件链接仍可上传。遍历遇到嵌套目录链接或特殊文件时实际上传会报错，避免沿环递归或等待管道。已成功创建的目录和文件不会因后续失败自动回滚。

## 下载与断点

[公开下载入口](../../crates/tianyi-core/src/transfer/download.rs) 在创建目录或文件前拒绝负的文件大小。空文件和已完整的新版断点无需申请直链。`DownloadRound` 负责每轮并发读取、按序交付。[Prefix](../../crates/tianyi-core/src/transfer/download/prefix.rs) 管理本地文件、已写入的偏移和可选摘要，跨轮次保持同一份状态。每片写入并 flush 后才报告偏移。flush 将字节交给操作系统，不承诺断电持久性。只有校验通过且关闭文件、改名成功后才报告 Completed。

### 直链与响应检查

- 查询直链是签名 GET。识别会话失效后，由登录实例的 `read_with_refresh` 合并刷新并允许重查一次。普通业务拒绝不触发会话刷新。
- 每次 Range GET 对同一地址的瞬时失败最多尝试三次。`DownloadLink` 在旧前缀验证与后续下载之间共享一次额外重取机会，仅用于 Range 返回 401 或 403。重取到相同或空地址直接报错。切换直链后从已确认偏移继续，再次拒绝时保留前缀。404 不触发重取。活跃实例在分片边界挂起达到 30 秒且还有数据时会放弃旧直链，再启动一轮。
- 请求要求原始字节，拒绝非 `identity` 编码。能获得响应长度时，`206` 须等于所请求的片长，`200` 须等于完整文件长度。响应若带 `Content-Range`，字段必须唯一，起止必须与分片或整包一致，已知总长须匹配。旧端点缺失该字段或总长未知时，无法凭头部核实全部位置。
- `206` 实收字节数必须恰好等于片长。`200` 整包回退逐块跳过前缀，窗口收满即停止，可能消耗额外带宽。跳过的字节也参与限速。挂载另行要求 `206` 和完整匹配的范围与总长。

### 断点、校验与发布

- 新前缀位于目标目录下的 `.tianyi-<摘要>.part`。文件名摘要含完整本地文件名、账号与空间归属、远端 ID、版本及大小。版本优先使用 MD5，其次使用修改时间。
- 登记的 MD5 是 32 位十六进制值时，以最多 1 MiB 的缓冲读取已有前缀一次，后续直接用待写入字节增量更新摘要。完整断点、空文件和新下载走同一个长度与摘要校验流程。摘要不符时不替换原目标，删除无效断点，删除失败则返回 I/O 错误。缺失有效摘要时沿用按长度续传，无法识别同 ID、同大小的外部改写。
- 基准版本的 `with_extension("download.part")` 让同目录的 `a.jpg` 和 `a.txt` 共用旧路径。只有启用续传且没有新前缀时才检查旧普通文件。非空且未超长的候选文件须成功加锁，以最多 4 MiB 的远端窗口和 64 KiB 的本地缓冲逐字节验证。匹配后重新检查元数据并原地改名。验证会额外读取相同长度的远端数据，不再全量复制本地文件。未匹配、无法加锁或验证中断时保留原文件。
- [DestinationLock](../../crates/tianyi-core/src/transfer/download/destination.rs) 以目标文件名独立加锁，避免不同账号或远端对象同时发布到同一目标。Windows 使用独占新建和关闭删除。Unix 使用文件锁并复核设备号与 inode，只清理自建且仍匹配的空锁文件。崩溃遗留的 Unix 空锁可只读复用。Windows 和 Unix 都会在打开的文件句柄上核对链接数，跳过具有其他硬链接的旧前缀，拒绝截断或发布链接数异常的新前缀。锁只协调遵守此约定的写入者，不防止外部程序改写路径或后来另一次下载覆盖同一目标。

## 任务表兼容和已知限制

`tasks.json` 继续使用任务数组。可选 `scope` 缺失时反序列化为默认值，空值不写出。归属标签使用用户名或登录名与空间信息的稳定摘要，不新增账号明文或凭据。摘要用于匹配，不提供访问控制或匿名保证。旧任务和无登录身份登记的离线任务没有原始账号证据，仍可按既有流程手动恢复。旧版本程序重写任务表时可能丢失新增字段。外部 Rust 调用者若使用 `Task` 或 `JobRequest` 结构体字面量，需补充 `scope: Default::default()` 或改用构造函数。

[TableStore](../../crates/tianyi-core/src/task/persistence.rs) 串行化同一管理器的写入，取得 `tasks.json.lock` 后重读磁盘表，按行合并、为新增任务分配 ID 并原子替换文件。内存锁只覆盖行与修改标记的快照和合并。`enqueue_batch` 同步登记一批任务，失败不会在内存中留下新增行。`next_id` 和 `add` 供旧代码兼容，不能协调多进程编号。

磁盘行新增可选的随机 `revision`。它只供存储层比较，`Task`、`JobRequest` 和 CLI 输出不增加字段。合并时区分旧版无修订号的行和已删除的行，拒绝用过期行覆盖其他实例的修改或删除。即使编号和业务字段完全相同，重新登记也会分配新的修订号。写入期间发生的本地进度和目录大小更新仍待后续提交，旧修订的迟到更新不能继承其他实例的新修订号。

| 入口 | 提交与失败语义 |
|---|---|
| `try_start`、`try_requeue`、`try_transition`、`try_remove` | 使用提交候选，持久化模式下写入成功后再确认。命令失败不会留下待执行的命令。冲突返回 `InvalidRequest`，任务表 I/O 错误向上传递。纯内存模式只在本管理器内协调。 |
| `try_requeue` 与 `requeue` | 已暂停的任务保留进度，重试终态任务时清除进度、错误和速度采样。前者返回具体错误，后者记录错误并返回布尔值。CLI 的 `task resume` 只接收等待中或已暂停的任务。 |
| `transition`、`update` 与作业收尾 | 先改内存再尝试写盘。I/O 失败时保留未提交标记，状态转换成功不保证已经落盘。新执行实例必须经 `try_start` 认领。 |
| `set_progress` 与 `flush_progress` | 进度写入尝试按单调时间间隔一秒，单个管理器至多有一个进度写入在排队或执行。退出时显式同步刷新，不受该时间窗口限制。 |

整表锁只保护存储事务。传输期间持有单独的 `tasks.json.run-<id>.lock`。进程退出后系统释放锁，启动时将已失去租约的 Running 恢复为 Paused。空锁文件可复用。这个约定只协调共用同一配置目录、支持文件锁且遵守租约的客户端，不会阻止另一个编号的作业访问同一远端文件。旧版本会忽略新增字段和执行锁，回退前应停止传输、退出所有实例并备份配置目录。

## 回归与扩展

```sh
cargo test --locked -p tianyi-core --lib transfer::
cargo test --locked -p tianyi-core --lib task::
cargo test --locked -p tianyi-core --lib job::
cargo test --locked -p tianyi-core --test persistence
```

[回环 HTTP 测试](../../crates/tianyi-core/src/transfer/tests/mod.rs) 记录请求次数、目标分片、长度和实际 PUT 正文摘要，覆盖秒传命中与未命中、异常提交、重复授权、空文件、切换空间、错位 Range、暂停续传、旧前缀迁移和取消。[内容一致性测试](../../crates/tianyi-core/src/transfer/tests/integrity.rs) 用单路上传回调在两片间改写来源，验证异常片不发送、提交次数为零。下载用例核对负长度、响应冲突、直链轮换次数、恢复偏移及原目标保护。下载模块另以模拟会话检查签名 GET 刷新次数，前缀模块分别注入旧前缀和新增字节损坏。

[持久化测试](../../crates/tianyi-core/tests/persistence.rs) 覆盖同一行的修订冲突、编号重用、写入失败和重试。[跨进程租约测试](../../crates/tianyi-core/tests/task_lease.rs) 使用管道同步，验证子进程持锁期间无法抢占、跳过析构退出后可恢复并再次认领。第二阶段的编译与测试均由 GitHub 托管运行器执行。实际云端吞吐、峰值内存、服务端对空片和长时间挂起授权的处理仍需独立验证。平台测试范围见[验证记录](testing.md)。

可写挂载若需要上传，应先为关闭、冲突、失败和重试定义一致性语义，再提供一次稳定且可重读的来源。只读挂载保持零磁盘内容缓存。普通下载的临时文件不应用作挂载写回缓冲。当前没有第二种下载写入目标，按序写盘和前缀发布仍由下载模块直接负责。
