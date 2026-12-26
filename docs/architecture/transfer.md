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
    Job --> Task
    Job --> Scope["task/scope · TaskScope"]
    Job --> Upload["transfer/upload · UploadPlan"]
    Job --> Folder["transfer/folder · 目录遍历"]
    Folder --> Upload
    Upload --> Source["transfer/source · UploadSource"]
    Upload --> Protocol["transfer/protocol · 初始化、授权、PUT、提交"]
    Job --> Download["transfer/download · DownloadRound"]
    Download --> Dest["download/destination · 文件名与目标锁"]
    Dest --> Scope
    Download --> Client["TianyiClient"]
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
3. `job::options_for` 从配置和调用方提供的共享限速桶构造上传、下载参数。前端先通过状态机进入 Running，再运行作业。进度回调给出累计字节，目录上传按各文件起始偏移累加，避免将重复的完成回调计入两次。
4. `JobOutcome::status` 统一结果映射。`job::record_outcome` 在同一内存临界区处理状态、速度、错误和完成进度，再尝试一次写盘。删除后或状态机拒绝转换时返回 false。调用方仍需确认运行实例，GUI 可通过 `same_transfer` 识别同一 ID 重试之前的迟到回调。

| 操作 | 检查点行为 | 恢复方式 |
|---|---|---|
| 活跃 GUI 任务调用 `pause` | 默认控制器通过 watch 等待，保留当前 future | 同一控制器调用 `resume` |
| CLI `for_foreground` 调用 `pause` | 返回 `Error::Paused`，普通下载保留前缀 | 再次运行任务并创建控制器 |
| 退出或登出调用 `suspend` | 唤醒已挂起检查点，结束本次实例，保留下载前缀 | 使用新实例 |
| 用户调用 `cancel` | 返回 `Error::Canceled`，普通下载尝试删除本次临时文件 | 已取消实例不可恢复 |

控制信号和进度回调在 [task/control](../../crates/tianyi-core/src/task/control.rs) 中定义。公开的 `task::TransferControl` 和 `transfer::ProgressCallback` 导入路径不变。CLI 第一次 Ctrl+C 请求暂停。如果在入口或首个检查点确认前收到第二次 Ctrl+C，则取消优先。确认后其他分片遵守同一结果，迟到的按键不能把已保留的断点改为取消。

只有正在下载的实例接收到取消并执行清理时才会尝试删除当前前缀。`task cancel` 和 GUI 中没有活跃控制器的取消只修改任务记录，不能终止另一进程的传输或删除其断点。

暂停与取消是协作式的。进入单文件传输前已暂停或取消会直接返回对应结果。进行中的网络请求、限速等待和文件操作可能延迟响应。暂停无法撤销已经提交的远端写入。活跃上传在同一 future 恢复时保留会话，进程退出后需重新计算摘要并初始化。未假设服务端允许跨会话复用分片。

## 上传与目录

- [UploadSource](../../crates/tianyi-core/src/transfer/source.rs) 需要稳定名称、长度、内容和可从指定偏移并发独立读取的异步 reader。`Path` 保持原文件路径调用方式。`MemoryUpload` 借用字节切片，按偏移切片时不复制整份数据。临时文件可直接用路径，虚拟文件可实现相同契约并调用 `upload_source`。不可重读的字节流不符合当前协议。
- 先完整读取一次并增量计算全文件及每片大写 MD5，工作缓冲最大 1 MiB。短读不会改变边界，声明长度与实际读取不符会报错。空文件保留一个空片。`crypto::slice_md5` 复用上传和 CAS 的既有聚合规则。只有本地来源启用 CAS 时才计算可选分片 SHA-1，普通上传提交成功后尝试生成旁路文件。旁路写入失败会记录警告。
- 初始化一次。服务端指示 `fileDataExists == 1` 时直接提交，未命中时复用此次 `uploadFileId`。单片授权必须匹配所请求的片号，不能使用返回列表的第一项代替。初始化、授权与提交不因异常响应自动重放。Range GET 和同一授权、同一内容的分片 PUT 只对可重试错误尝试至多三次。失败输出省略签名地址与远端正文。
- `buffer_unordered` 限制每次上传的在途片数。实际 PUT 按片分配，重试克隆 `Bytes` 句柄。启用限速后按至多 64 KiB 的读入段计费。分片正文内存随并发度和分片大小变化，摘要表随片数增长。来源必须在摘要和上传之间保持稳定，同长度的外部改写未被本地长度检查覆盖。
- 目录使用显式遍历栈，逐层创建云端目录。`cloudpath::dir_size` 与 `collect_local_files` 共用本地枚举，统计属于尽力估算。普通文件链接仍可上传。遍历遇到嵌套目录链接或特殊文件时实际上传会报错，避免沿环递归或等待管道。已成功创建的目录和文件不会因后续失败自动回滚。

## 下载与断点

[DownloadRound](../../crates/tianyi-core/src/transfer/download.rs) 惰性规划范围，默认每片 4 MiB。`buffered` 并发获取、按序交付。每片写入并 flush 后才报告偏移，完成后关闭文件再改名。flush 将字节交给操作系统，不承诺断电持久性。活跃实例在分片边界挂起达到 30 秒且还有数据时重新取直链。

- 普通下载的 `206` 响应必须恰好覆盖请求字节数。有 `Content-Range` 时要求字段唯一、起止吻合、已知总长一致。兼容旧端点缺失该字段或总长未知的响应，此时无法凭头部核实全部位置。`200` 整包回退逐块跳过前缀，窗口收满即停止，可能消耗额外带宽。挂载另行要求 `206` 和完整匹配的范围与总长。
- 新前缀位于目标目录下的 `.tianyi-<摘要>.part`。摘要含完整本地文件名、账号与空间归属、远端 ID、版本及大小。优先使用 MD5，其次使用修改时间。缺失版本，或恢复时远端内容已变化且登记信息未更新时，不能仅由文件名识别同 ID、同大小的外部改写。已有新格式前缀按长度恢复，不会每次重新下载并比较全部字节。
- 基准版本的 `with_extension("download.part")` 让同目录的 `a.jpg` 和 `a.txt` 共用旧路径。只有启用续传且没有新前缀时才检查旧普通文件。非空且未超长的候选文件须成功加锁，以最多 4 MiB 的远端窗口和 64 KiB 的本地缓冲逐字节验证。匹配后重新检查元数据并原地改名。验证会额外读取相同长度的远端数据，不再全量复制本地文件。未匹配、无法加锁或验证中断时保留原文件。
- [DestinationLock](../../crates/tianyi-core/src/transfer/download/destination.rs) 以目标文件名独立加锁，避免不同账号或远端对象同时发布到同一目标。Windows 使用独占新建和关闭删除。Unix 使用文件锁并复核设备号与 inode，只清理自建且仍匹配的空锁文件。崩溃遗留的 Unix 空锁可只读复用。锁只协调遵守此约定的写入者，不防止外部程序改写路径或后来另一次下载覆盖同一目标。

## 任务表兼容和已知限制

`tasks.json` 继续使用任务数组。可选 `scope` 缺失时反序列化为默认值，空值不写出。归属标签使用用户名或登录名与空间信息的稳定摘要，不新增账号明文或凭据。摘要用于匹配，不提供访问控制或匿名保证。旧任务和无登录身份登记的离线任务没有原始账号证据，仍可按既有流程手动恢复。旧版本程序重写任务表时可能丢失新增字段。外部 Rust 调用者若使用 `Task` 或 `JobRequest` 结构体字面量，需补充 `scope: Default::default()` 或改用构造函数。

[TableStore](../../crates/tianyi-core/src/task/persistence.rs) 先串行化本进程的写入，再取得文件锁并读取最新磁盘表，在锁内为新增任务分配 ID 和原子替换文件。内存锁只覆盖行与修改标记的快照和合并。写盘期间的新修改不会被旧快照确认掉。写失败会归还未提交的标记，入队失败不会将新任务留在内存中。`next_id` 和 `add` 供旧代码兼容，仅靠它们无法协调多进程编号。

`enqueue_batch` 是同步调用，多条任务一次落盘。状态变化会尝试立即写入，转换成功只代表内存状态已接受。进度写盘按一秒间隔限制尝试，退出可用 `flush_progress` 收尾。启动时仍将遗留 Running 降级为 Paused。文件锁保护整表合并，无法判断另一个进程中某任务是否仍在执行。并发修改同一行仍有后写覆盖风险。跨进程执行租约、状态版本和崩溃恢复需要一起设计。

## 回归与扩展

```sh
cargo test --locked -p tianyi-core --lib transfer::
cargo test --locked -p tianyi-core --lib task::
cargo test --locked -p tianyi-core --lib job::
cargo test --locked -p tianyi-core --test persistence
```

本地 HTTP 测试记录请求次数、目标分片和长度，覆盖秒传命中与未命中、异常提交、空文件、切换空间、错位 Range、暂停续传、旧前缀迁移和取消。任务测试覆盖并发编号、写入失败、状态机、持久化兼容及归属隔离。实际云端吞吐、峰值内存、服务端对空片和长时间挂起授权的处理仍需独立验证。平台测试范围见[验证记录](testing.md)。

可写挂载若需要上传，应先为关闭、冲突、失败和重试定义一致性语义，再提供一次稳定且可重读的来源。只读挂载保持零磁盘内容缓存。普通下载的临时文件不应用作挂载写回缓冲。当前没有第二种下载写入目标，按序写盘和前缀发布仍由下载模块直接负责。
