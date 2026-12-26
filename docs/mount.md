# 云盘网络挂载（零磁盘文件缓存）

Windows 使用 WinFsp 网络驱动器，Linux 使用只读 FUSE 挂载。两者都可以按需随机读取文件，例如浏览图片、翻阅 PDF 和拖动视频进度。

**挂载实现不把云端文件内容写到本地磁盘。** 在个人云和家庭云之间切换 GUI 页面不会更改已有挂载的账号和空间。创建挂载前需保存对应账号的登录态。

## 1. 挂载形式

* Windows 挂载为 `X:\` 一类的盘符，驱动器类型为 `DRIVE_REMOTE`。默认 UNC 形如 `\\TianyiCloud-<清洗后的账号>\Personal` 或 `\\TianyiCloud-<清洗后的账号>\Family`。WinFsp 在本机解析 UNC，程序没有开启局域网共享服务。默认 UNC 可能包含账号，分享日志或截图前请脱敏。
* Linux 挂载到绝对路径或 `~/TianyiCloud` 一类的用户目录。程序会创建缺失的挂载目录，拒绝覆盖非空目录。
* 两个平台都只允许读取。库调用将 `read_only` 或 `zero_disk_cache` 设为 `false` 会收到错误。

## 2. 分层

[挂载架构、资源生命周期与写入扩展设计](architecture/mount.md) 说明模块接口和验证边界。GUI 和 CLI 调用 `mount::prepare` 建立独立会话和 `CloudFs`，再通过 `mount::mount` 取得 `MountHandle`。每次挂载拥有自己的元数据、直链、容量快照和读取并发预算。

## 3. 零磁盘文件缓存契约

1. 挂载读取不生成临时文件、`.part`、块缓存或数据库内容缓存。打开文件只需要元数据。零长度读取和从文件末尾开始的读取都不申请直链。
2. 读取发送 `Range: bytes=offset-end`。服务端返回 `200 OK` 时挂载立即报错，避免为一个小区间下载整个文件。
3. `206` 必须具有唯一有效的 `Content-Range`，起止位置和总大小都要匹配。接收时限制长度，短读和超长都报错。若配置预读，先校验整个响应，再截取调用方请求的部分。遇到区间不匹配或云端对象不存在时，读取失败后清除相应挂载的快照。
4. 默认每个挂载最多并发 4 个 Range 请求，每次最多 8 MiB，预读为 0。`memory_budget` 表示并发读取时响应体缓冲区的预算，默认 32 MiB。系统缓冲、HTTP 库、元数据和已经交付调用方的结果另占内存。
5. `tests/no_disk_cache_audit.rs` 递归扫描 `src` 中的 Rust 文件，覆盖两个平台。对创建挂载目录和记录 Windows 设备目标的既有语句逐条核对。它能检测已知的写入调用模式，无法追踪所有间接调用或进程外写入。

操作系统的分页文件、缩略图和搜索索引，杀毒或备份软件，以及用户自行复制或另存的文件均在契约范围之外。账号配置、挂载注册表、状态快照和恢复记录可能写盘，只保存管理信息。

## 4. Windows 网络驱动器

WinFsp 通过 `WinFsp.Net`、非空 `VolumeParams.Prefix` 与 `FspFileSystemSetMountPoint` 提供网络盘。`GetDriveTypeW` 应返回 `DRIVE_REMOTE(4)`。`src/win/sys.rs` 用结构体布局断言核对 ABI，依次尝试注册表安装路径、默认安装目录和系统搜索路径，动态加载 6 个导出函数。构建不需要 WinFsp SDK。

* 驱动声明 `ReadOnlyVolume`。回调拒绝写权限和关闭时删除，`Create` 只允许只读打开已存在的对象。`UserContext2` 让各次打开拥有独立上下文。
* 目录枚举按上次返回的文件名继续，手工填充带 8 字节对齐的记录，复用本次调用的缓冲区。目录变化使标记消失时从头开始，调用方可能看到重复项。
* 目录名和文件名经清洗、超长截断、重名编号后显示，大小写不敏感。云端原名保持不变。无时区的云端日期按 UTC+8 解释。
* WinFsp 属性缓存期限为 1 秒，应用层目录快照默认 30 秒。远端修改的可见时间受两者和下一次访问影响。刷新失败时可继续显示旧目录。

## 5. 安装要求

### Windows

1. 安装 [WinFsp 2.x 运行时](https://winfsp.dev/rel/)。
2. 若无法挂载，可用 `sc.exe query WinFsp.Launcher` 和 `reg.exe query "HKLM\SYSTEM\CurrentControlSet\Control\NetworkProvider\Order"` 检查服务和 `WinFsp.Np`。
3. 选择空闲盘符。程序保留 A、B、C 盘，不会主动替换已用盘符。

### Linux

* 安装发行版提供的 `fuse3`。确认 `/dev/fuse` 存在、当前用户有权访问，且可使用 `fusermount3`。部分系统还需要加入 `fuse` 组。
* `tianyi-mount` 默认启用 `fuse`，Linux 上使用 `fuser` 的纯 Rust 挂载实现，无需安装 libfuse 开发包。单独构建该 crate 时可用 `--no-default-features` 排除 Linux 适配器，此时调用挂载会报告功能未编译。

## 6. 使用方法

### CLI

```text
tianyi-app -c mount X: --read-only --no-disk-cache
tianyi-app -c mount ~/TianyiCloud --read-only --no-disk-cache
tianyi-app -c mount X: --space family --unc-prefix '\TianyiCloud\Family'
tianyi-app -c mounts
tianyi-app -c --json mounts
tianyi-app -c unmount X:
```

`mount` 前台运行，按 Ctrl+C 正常卸载。`mounts` 和 `unmount` 通过同一个配置目录中的 CLI 注册表和控制文件操作其他 CLI 进程管理的挂载。可用 `--account` 指定已保存账号，`--space` 指定 `personal` 或 `family`。更多参数见 `tianyi-app -c mount --help`。

### GUI

在「云盘挂载」页选择空间与挂载点，查看只读、零缓存、速度和累计流量状态。Windows 未安装 WinFsp 时页面显示安装指引。关闭主窗口时，程序等待进行中的挂载和卸载操作收尾。

Windows 默认命名的挂载在可用时独占 `%LOCALAPPDATA%\tianyi-cloud-rust\mounts\<盘符字母>.target`，记录设备 GUID 和 UNC。正常卸载后清空内容。异常退出后，下次打开 GUI 或创建挂载时尝试清理记录匹配的遗留映射，并刷新资源管理器。`cargo run -p tianyi-mount --example netdrive_purge` 会手动触发相同清理，涉及当前用户历史映射和 Shell 缓存，使用前请确认范围。缺少记录的映射或不符合默认命名规则的自定义 UNC 不在自动断开范围内。

### 库

```rust
use tianyi_core::ConfigStore;
use tianyi_mount::mount::{mount, prepare, suggested_mount_point, MountOptions};

let (store, _degrade) = ConfigStore::open();
let options = MountOptions {
    mount_point: suggested_mount_point(),
    ..Default::default()
};
let (_session, fs) = prepare(store, &options)?;
let handle = mount(fs, options)?;
println!("{}", handle.mount_point());
// 保留 handle 至应用请求退出。
handle.unmount()?;
```

## 7. 限制

* 目录首次访问需取完当层所有分页，每页请求 1000 条。超大目录可能慢且占用较多元数据内存。
* 已打开的文件保留打开时的大小。读取时若检测到大小变化，请刷新目录并重新打开。Range 无法识别全部同大小的内容替换，多个分段之间也没有服务端版本快照保证。
* 直链失效后，若还有重试预算，单次读取最多重新申请一次直链。默认最多尝试 3 次，平台回调的 30 秒超时可能提前终止操作。账号需要重新登录时请先恢复登录态。
* Linux 使用 `FOPEN_DIRECT_IO`，依赖页缓存或 `mmap` 的程序可能受限。当前 FUSE 会话串行处理回调，慢请求会影响同一挂载的其他操作。
* 建议通过应用正常卸载。强制结束进程可能留下失效挂载或占用 UNC 前缀。

## 8. 故障排查

| 现象 | 建议 |
|---|---|
| 未找到 WinFsp 运行时 | 检查 WinFsp 安装路径、DLL 和架构，安装或修复后重新启动应用 |
| NTSTATUS 0x80070050 | 检查是否还有相同 UNC 的活动卷。先正常卸载原卷，或用 `--unc-prefix` 指定唯一前缀 |
| 盘符被占用 | 选择另一个空闲盘符 |
| 服务端不支持 Range | 该下载节点没有按区间返回内容，挂载拒绝整包响应 |
| 文件大小已变化 | 刷新目录并重新打开 |
| 卸载超时 | 关闭占用卷的程序并再次确认挂载状态，超时期间不要立即复用挂载点 |
| Linux 找不到 `/dev/fuse` | 检查内核设备、访问权限和 fuse3 运行时 |
| Linux 异常退出后提示 Transport endpoint is not connected | 确认挂载已失效后执行 `fusermount3 -u <挂载点>` |

可用 `tianyi-app -c --json mounts` 查看 CLI 管理的挂载及统计。Windows 还可用 `"C:\Program Files (x86)\WinFsp\bin\fsptool-x64.exe" lsvol` 检查驱动卷，或用 `cargo run -p tianyi-mount --example win_abi_probe` 检查绑定布局。

## 9. 验收范围

早期 Windows 11 + WinFsp 2.1 记录显示，真实账号曾通过网络盘类型、根目录、读取 3.3 GB 文件的前 4 KiB、写入拒绝及卸载检查。当时另一个进程连续枚举子目录出现过空列表和 `0xC0000374`。这些是历史观测，详细原始记录可在 Git 基准 `c7d5a4a` 的同名文档中查看。

本轮使用真实 WinFsp 驱动和本地模拟云端。测试独占一个空闲盘符，连续三轮重叠打开、关闭一个句柄后通过另一个句柄读取，并由独立 `cmd.exe` 枚举中文子目录，均获得预期内容。写入被拒绝，卸载后映射消失。该场景在本轮 FFI 调整前后都通过，历史崩溃未重现，原因尚未证实。未连接真实云盘，未验证资源管理器长时操作、直接 UNC 访问或 Linux 内核挂载。

## 10. 开发与测试

```text
cargo fmt -p tianyi-mount -- --check
cargo test --locked -p tianyi-mount
cargo clippy --locked -p tianyi-mount --all-targets -- -D warnings
cargo test --locked -p tianyi-mount --lib isolated_winfsp_reads_and_cross_process_enumeration -- --ignored --nocapture
```

最后一条需要 Windows、WinFsp 和空闲盘符。它使用自定义 UNC 与模拟后端，跳过启动时的历史映射清理。完整桌面测试 `tools/test-winfsp-explorer.ps1` 和真实云盘诊断示例 `netdrive_probe` 可能涉及既有映射或已保存账号，只在专用环境运行。更多测试范围和跨平台限制见[架构文档](architecture/mount.md)。
