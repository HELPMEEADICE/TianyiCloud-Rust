# 挂载架构与扩展边界

用户操作、安装和故障排查见[挂载手册](../mount.md)。本页描述 `crates/tianyi-mount/src` 中的实现，以及允许独立替换和测试的边界。

## 调用关系

```mermaid
flowchart TD
    GUI["GUI controller/mount"] --> API["mount::prepare / mount::mount"]
    CLI["CLI cmd/mount"] --> API
    CLI --> Reg["CLI cmd/mount/registry"]
    API --> Session["session::CloudSession"]
    Session --> Service["core::CloudService::open_scoped"]
    API --> FS["fs::CloudFs"]
    API --> Handle["mount::MountHandle"]
    Handle --> Worker["mount::worker::PlatformMount"]
    Handle --> FS
    API --> Win["win / win::sys / win::netuse"]
    API --> Fuse["fuse_linux"]
    Fuse --> Inode["inode::InodeTable / FileHandles"]
    Win --> FS
    Fuse --> FS
    FS --> Port["fs::CloudBackend"]
    Session -. 实现 .-> Port
    Mock["测试 MockBackend"] -. 实现 .-> Port
    FS --> Meta["meta::DirCache / DirListing"]
    Meta --> Paths["paths"]
    Meta --> Cache["cache::Snapshots"]
    FS --> Cache
    FS --> Reader["reader::RangeReader"]
    Reader --> Parser["core::transfer::parse_content_range"]
    Reader --> Stats["stats::ReadStats"]
```

图中实线表示直接调用或持有，虚线表示 trait 实现。两个适配器在不同编译目标生效。Windows 通过运行时加载 WinFsp，Linux 默认启用 `fuse`，其他平台提供明确的不可用提示。`CloudFs` 不依赖 Win32 句柄、FUSE 请求、CLI 注册表或 Slint。

### 会话与后端

`prepare` 根据指定账号及空间打开独立的 `CloudService`，保存本次账号、空间和已知家庭 ID。账号缺少家庭 ID 时，目录和直链读取先通过 OnceCell 协调解析，失败可在后续读取中再试。该结果只保留在本次挂载内。显式指定但不存在的账号会失败。未指定时使用 core 的已保存账号选择规则。挂载不写空间偏好，认证刷新及条件回写由 core 负责。换账号、换空间要新建挂载。

`CloudBackend` 仅要求 `list`、`download_url` 和 `capacity`。`CloudSession` 保留原公开方法，生产调用只对可重放的读取使用 `call`。列表保留云端原始顺序直到 `meta::build_listing`，在此统一按目录优先、名字小写、对象 ID 排序，再分配清洗后的唯一名称。`Entry` 作为操作系统一侧的元数据，隔离云端字段和时间格式。测试可直接以 `Arc<dyn CloudBackend>` 构造 `CloudFs`。

### 快照与读取

| 数据 | 每个挂载的默认容量与时效 | 未命中或过期时 |
|---|---|---|
| 目录 | 64 个目录，30 秒 | 获取该层所有分页，刷新出错时允许回退到尚存的旧快照 |
| 下载地址 | 4096 个对象，300 秒 | 申请直链，失效时复用其他读者已刷新的版本，或在重试预算内刷新一次 |
| 容量 | 1 项，60 秒 | 失败时允许挂载继续使用 |
| 云端文件内容 | 不跨读取请求缓存 | 仅保留当前 HTTP 响应和交给操作系统的结果 |

`Snapshots<T>` 用短锁查找槽位，同键请求在表锁外借助 `tokio::sync::OnceCell` 共享成功结果。失败或取消后允许重新初始化。失效和淘汰移除槽位，旧请求只能把结果交给原调用者，不能覆盖新槽位。容量按键数计算，一个超大目录的内存仍随条目数增长。

`CloudFs::read` 统一处理目录拒绝、零长度和 EOF，负责直链与失效。`RangeReader` 限制并发、超时、重试和响应体大小，复用 core 的解析器。挂载要求唯一的 `Content-Range`、起止位置和总大小完全匹配、实际长度正确。拒绝 `200`，即使请求覆盖整个文件也要求 `206`。预读默认关闭，开启后完整校验再截断。成功统计包含实际收到的预读字节。地址调试输出和请求错误移除签名 URL。

## 平台、句柄与退出

两个适配器都从驱动自己的同步线程进入挂载共用的 Tokio 运行时，云端回调超时 30 秒。业务代码不应在已有 Tokio 工作线程上嵌套调用 `runtime::block_on`。启动、停止和等待均为同步接口，GUI 需在界面线程之外执行。

* **Windows** 使用静态回调表。工作线程独占文件系统指针，注册的宿主按指针定位，回调只在操作期间持有宿主引用。`Open` 和 `Create` 共用只读路径，`UserContext2` 让每次打开单独移交一个 `Box<OpenContext>`。驱动需保证输出指针有效、回调结束后才最终 `Close` 一次。目录按对象 ID 读取，逐条构造初始化完整的字节记录后复制到驱动缓冲区。`protect` 与 `protect_void` 捕获可展开的异常，CI 的 `panic = "abort"` 构建发生 panic 会终止进程，无法通过捕获恢复。
* **Linux** 的 `fuser` 串行回调独占 inode 表和句柄表。`lookup` 增加查找引用，`forget` 减少引用，根 inode 固定为 1。超过 65,536 项时只淘汰无引用记录。`open` 返回 `FOPEN_DIRECT_IO` 并保存打开时的 `Entry`，读取和释放必须同时匹配句柄和 inode。后续 `lookup` 或 `forget` 不会改写已打开文件的读边界。目录通过父对象 ID 获取，`readdir` 按偏移续读。远端目录变化时不保证跨页快照一致性。
* **退出** 由 `MountHandle` 发起。`PlatformMount` 只发送一次停止信号，所有等待者共享同一次线程回收结果。WinFsp 先摘除挂载点，再停止 dispatcher、注销宿主并销毁文件系统。FUSE 通过 `SessionUnmounter` 请求卸载。`unmount` 等待线程退出最多 10 秒，超时不会把正在运行的线程标记为已退出，再次等待仍可获取真实结果。此上限只约束等待线程退出，不包含同步驱动调用本身。`status().mounted` 在已请求停止或线程退出时为假，不能据此断言操作系统映射已经消失。

## 将来增加写入时

现有实现始终只读。后续需要先验证服务端覆盖、冲突检测和重复提交语义，再决定提供哪些操作。

1. 保持 `CloudBackend` 的只读契约。新增独立写能力时将其绑定到同一账号和空间，默认挂载继续在驱动和应用两层拒绝写操作。
2. 将写句柄状态与读快照分开。明确同一文件多个句柄的可见性、`flush`、最终关闭及卸载时的失败反馈。错误必须能返回给调用方，不能只在 `Drop` 中提交。
3. 对已冻结、可重复读取的内容实现 `tianyi_core::transfer::UploadSource`，通过 `upload_source` 保留全量摘要、分片和秒传流程。并发分片需要独立读游标。不能假定云端有增量写入、随机覆盖或复用旧分片能力。
4. 在零磁盘契约下给脏数据设置明确的内存配额和背压，超过预算时明确拒绝操作。任何磁盘暂存方案都需要独立的产品决定和契约，不能悄悄成为默认路径。
5. 仅在提交确认后失效父目录、旧直链及容量快照。提交状态不明时先核对结果，避免无条件重放创建、覆盖或删除。用模拟后端覆盖取消、断网、重复关闭、竞争修改及卸载中的提交。

## 本轮验证和限制

* Windows 默认 `cargo test --locked -p tianyi-mount` 覆盖内存后端、本地 HTTP、目录和直链并发刷新、缓存失效、Range 异常响应、句柄快照、并发卸载及超时。`tests/scoped_session.rs` 使用隔离账号夹具。`tests/no_disk_cache_audit.rs` 扫描两个平台的生产源码，逐项核对允许的挂载目录和设备记录操作。
* Windows 额外执行 `cargo test --locked -p tianyi-mount --lib isolated_winfsp_reads_and_cross_process_enumeration -- --ignored --nocapture`。真实驱动与本地模拟后端验证网络盘类型、重叠打开、独立进程枚举子目录、写入拒绝以及盘符释放。此用例跳过历史映射清理。未运行可能清理当前用户记录的另一项忽略测试和桌面恢复脚本，未使用真实账号或云端文件。
* Windows 主机交叉检查 `x86_64-unknown-linux-gnu`。关闭默认 feature 时直接运行 `cargo check --locked -p tianyi-mount --no-default-features --all-targets --target x86_64-unknown-linux-gnu`。开启默认 FUSE 时，锁定的 `fuser 0.15.1` 构建脚本会检查宿主系统并在 Windows 上中止。仅在本地 `target` 下复制该版本并把构建脚本的系统检查改用 `CARGO_CFG_TARGET_OS`，通过 Cargo `paths` 覆盖执行 Clippy 和 `cargo test --no-run`。未变更库源码、仓库依赖或用户配置。交叉验证覆盖编译和链接，未运行 Linux 二进制或访问 `/dev/fuse`。在原生 Linux 上仍需使用仓库原始依赖运行测试并验证真实挂载。
