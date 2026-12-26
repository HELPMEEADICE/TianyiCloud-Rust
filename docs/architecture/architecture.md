# TianyiCloud-Rust 架构

当前实现见[第二阶段架构](phase-2/architecture.md)、[依赖变化](phase-2/dependencies-after.md)与[托管验证](phase-2/testing.md)。下列审计与实施计划记录第一阶段。

[审计基线](audit-before.md) · [实施计划](refactoring-plan.md) · [依赖图](dependencies-after.md) · [边界](module-boundaries.md) · [扩展](extension-guide.md) · [测试](testing.md) · [交付记录](refactoring-summary.md)

应用对外仍是一个启动器和两个可选前端。五个 crate 已能隔离纯命令行构建和平台依赖。此次主要改变一次操作如何取得依赖、凭据和资源，以及异步结果由谁接收。

## 四条主要路径

1. **账号与文件操作**。`api` 完成登录协议。`CloudService` 管理所选身份和空间，支持按保存账号独立打开。`service/files` 将路径逐段解析成 ID；整个过程中持有同一 `Arc<TianyiClient>`。写之前检查该视图仍有效，只向原客户端发送单次请求。`client/files` 构造端点参数，再把响应转成 `FileObject`。目录列表和搜索各自保持原分页大小、排序参数及父 ID 约定。
2. **传输**。前端用 `Task` 登记意图并分配 ID，`JobRequest` 表达本次执行的输入，`TransferControl` 管理检查点。上传协议与可随机访问来源分离，下载通过独占目标、合法前缀及按偏移追加维持恢复条件。作业管理和传输本身均可离线测试。详见[传输与任务表](transfer.md)。
3. **挂载**。`prepare` 独立选择已保存账号和空间。`CloudSession` 实现 `CloudBackend`，`CloudFs` 拥有读取策略、快照和直链。驱动只做适配。读取只在内存中进行，注册表和统计快照只保存挂载元数据。具体预算、FFI 前提和退出见[挂载边界](mount.md)。
4. **表现层**。CLI 负责输入、路径上下文、交互、JSON、退出码及命令生命周期。GUI 保存 Slint 状态、请求代际、选项和调度句柄。两者共享认证、文件模型、任务执行和配置事务。GUI 按当前列表项 ID 工作，仍直接调用部分类型化客户端端点，避免为已有 ID 重新解析路径。见 [GUI 生命周期](gui.md)。

## 登录实例和请求时序

```mermaid
sequenceDiagram
  participant A as 文件读取
  participant V as 客户端空间视图
  participant S as 登录实例 Session
  participant R as 云端
  participant D as ConfigStore
  A->>V: 发起幂等读取
  V->>S: 取本轮版本与凭据快照
  V->>R: 发送已签名请求
  alt 服务端判定会话失效
    V->>S: 按原版本申请刷新
    alt 该轮尚未刷新
      S->>R: 交换会话，必要时轮换 OAuth 并再次取会话
      S->>D: 按用户名和之前凭据条件更新
    else 已有其他请求完成
      S-->>V: 共享本轮结果
    end
    opt 刷新成功
      V->>R: 用新会话重读一次
    end
  end
  V-->>A: 返回数据或分类错误
```

同一登录的派生视图共用 HTTP 连接池和刷新锁，账号与空间设置独立。另一次登录、另一个进程或挂载有自己的实例，不能保证它们之间只发生一次交换。磁盘上的条件更新避免旧响应覆盖新登录。短临界区使用同步锁，跨网络等待仅限需要串行化的异步操作。若切换发生在写请求已经发出之后，客户端不能推断服务器是否完成，也不能靠重放来判断。

## 本地状态与故障恢复

| 状态 | 所有者 | 写入与故障语义 |
|---|---|---|
| 配置和账号 | `ConfigStore` 的磁盘或内存后端 | 持锁重读，更新后在同目录独占创建临时文件、同步文件再替换。锁失败中止，解析异常先留档。内存后端只在克隆的存储句柄间共享。 |
| 传输历史 | `TaskManager` 与 `task/persistence` | 锁内校验各行修订，拒绝过期修改与删除。I/O 失败保留进度，显式命令失败向调用方报告。新执行持有 `TaskLease`，旧客户端不遵循租约。 |
| 前台任务 | CLI `RunningJob`，GUI 当前任务的控制句柄 | CLI 超时析构时暂停，界面注销与关窗主动唤醒检查点。取消与暂停在下载断点上含义不同。 |
| 挂载进程 | `RegisteredMount` 和 `MountHandle` | 停止、等待、按注册实例清理。超时返回错误，不能把尚未退出的驱动当作已卸载。 |
| GUI 临时预览 | `PreviewFile` 与有界缓存 | 与挂载读路径隔离，修改过的本地文件留给用户。 |
| 诊断 | core 错误类型和各前端输出层 | 状态码、错误类别和解析位置可输出。凭据、签名 URL、原始响应不得写入普通日志。用户请求获取直链的命令仍按协议输出结果。 |

同目录替换保证正常文件系统下读者看到完整文件。没有实现多文件事务、断电后目录项持久性保证或跨进程作业执行租约。账号仍使用原存储格式，部署方需保护配置目录。

## 决策

- [在现有 crate 内分层](decisions/001-boundaries.md)
- [登录实例、空间视图与写重试](decisions/002-session.md)
- [随机访问来源、断点和任务兼容性](decisions/003-transfer.md)
- [挂载与平台退出](decisions/004-mount.md)
- [配置事务与界面结果归属](decisions/005-ownership.md)
- [Rust 1.92 与终端依赖兼容性](decisions/006-msrv.md)
