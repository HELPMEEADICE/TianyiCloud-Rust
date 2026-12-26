# 第二阶段架构与故障边界

本阶段保留一个启动器、两个前端、核心库和挂载库。[依赖图与度量](dependencies-after.md) · [模块契约](module-boundaries.md) · [性能边界](performance.md) · [验证](testing.md)

## 文件操作从哪里开始

CLI 的 `CloudService` 负责选择账号、解析路径、决定路径是否可操作。GUI 的目录对象已经含有 ID，直接创建 `FileSession::pinned`。两者共享按 ID 的读取、容量投影与单条写操作。GUI 继续管理排序、选择、提示与窗口生命周期。挂载发出的读取通过独立 `CloudSession` 进入核心。这个会话不读取当前窗口，也不修改最近账号。

每个登录实例保存一份内存凭据和刷新代际。短时锁保护快照，异步锁串行化该登录的刷新。并发请求共享同一轮成功或失败。独立登录和进程仍可分别向服务端发起刷新。阻塞池中的 `CredentialWriter` 以最后落盘成功的凭据为条件，取最新内存值提交。I/O 失败不推进条件，账号已被删除或凭据已被其他登录替换时永久停止该旧实例的回写。不会跨网络持有文件锁。

```mermaid
sequenceDiagram
  participant UI as 前端
  participant V as 固定账号和空间的 FileSession
  participant C as TianyiClient
  participant W as CredentialWriter
  participant D as ConfigStore
  UI->>V: 路径解析后的 ID 或已有 ID
  V->>C: 读取列表、容量或直链
  opt 本轮会话明确失效
    C->>C: 合并同一登录的刷新
    C->>W: 发布新凭据
    W->>D: 比较上次保存值并条件更新
    C->>C: 幂等读取再试一次
  end
  V-->>UI: 业务结果，提交 UI 前再次核对视图
  loop 按选择顺序
    UI->>V: 核对原视图仍有效
    V->>C: 单次复制、移动或删除
  end
```

`use_account` 和恢复只把本次激活的视图返回给调用者。注销时保留另一实例已选择的不同账号。相同用户名的并发显式登录仍缺少跨进程的登录次序标记。换号不能撤回已经发出的写请求。

## 从登记到恢复

```mermaid
flowchart LR
  input[GUI 批次 / CLI 参数] --> task[Task + TaskScope]
  task --> queue[enqueue_batch / enqueue]
  queue --> pending[Pending]
  pending --> claim[try_start]
  claim -->|修订匹配且取得租约| run[Running]
  claim -->|占用或已改变| reject[拒绝执行并反馈]
  run --> job[JobRequest + TransferControl]
  job --> up[UploadSource 和上传计划]
  job --> down[DownloadLink 和 Prefix]
  job --> report[进度合并 / 结果确认]
  report --> table[TableStore]
  run -->|崩溃后锁已释放| paused[Paused]
  paused -->|重新排队| pending
```

阶段一的任务归属负责识别创建者与空间。第二阶段的修订号识别“我读过的那一行”，执行租约识别“谁能执行这个编号”，控制句柄识别“哪一轮后台工作可以回传”。三者各自解决不同竞态。暂停中的 GUI 作业若仍保有控制句柄和租约，可在原实例恢复。独立进程无法隔空取消它。CLI 前台超时由作用域析构请求暂停，退出时移除中断绑定。

普通下载独占目标，按偏移提交前缀，在可用时校验内容后发布。挂载从远程读入内存，直接返回 OS 请求范围；不会进入下载前缀或发布流程。具体实现见[传输](../transfer.md)和[挂载](../mount.md)。

## 设计边界

- 任务目录大小统计随入队批次在阻塞池内串行，旧登录或关窗时不再返回局部统计。传输开始不必等所有目录统计结束。
- WinFsp 回调表和动态 API 在进程期保持有效。挂载线程摘除挂载点并停止 dispatcher 后注销本次 Host，最后销毁卷。打开上下文交给驱动，最终关闭取回。Linux 内核引用和打开句柄分开跟踪。超时不表示资源已经释放。
- 新模块只为实际持有资源的前缀和租约建立边界。保留 `TaskManager`、`TianyiClient` 等兼容入口。无第二个普通下载写入目标，没有为此增加动态接口。业务路径和平台适配决策见[扩展指南](extension-guide.md)。
