# 第二阶段依赖与静态复算

```mermaid
flowchart TD
  app -->|gui| gui
  app -->|cli| cli
  gui --> mount
  cli --> mount
  mount --> core
  cli --> core
  gui --> core
  gui -->|已有 ID| FileSession
  cli --> CloudService --> FileSession
  FileSession --> TianyiClient
  gui -->|创建、重命名| TianyiClient
  TianyiClient --> Session --> CredentialWriter --> ConfigStore --> AppStore
  gui --> TaskManager
  cli --> TaskManager
  TaskManager --> TableStore --> TaskLease
  gui --> job
  cli --> job
  job --> TaskManager
  job --> transfer --> control
  transfer --> TianyiClient
  transfer --> Prefix
  transfer --> UploadSource
  mount --> CloudFs --> CloudBackend
  CloudSession -. 实现 .-> CloudBackend
  CloudSession --> CloudService
```

箭头表示依赖或调用。虚线表示实现，图不表示所有权强引用。租约持有存储，存储只记占用编号及认领状态。挂载对核心库的调用集中在账号选择、会话、模型和 Range 解析，平台代码未依赖任一前端。

## 同口径比较

[基准](dependencies-before.md) 为 `1c1f547`。[托管源码检查](https://github.com/HELPMEEADICE/TianyiCloud-Rust/actions/runs/51945159337/job/160604345567) 对应 `49899e6ffd45d13d7228c48c3c1d4e1fc0fa08c2`。AST 来自工作流 source 的 `tools/architecture-metrics.py`，不统计 build.rs 和 Slint，行数含注释与空行。重复窗口排除测试、空行及整行注释。最大文件比较限定含生产代码的文件，按物理总行数排序。最大纯测试文件仍是 GUI 的 ui_tests.rs，3,757 行。

| 指标 | 之前 | 之后 |
|---|---:|---:|
| crate / 内部边 / 锁定包 | 5 / 7 / 740 | 5 / 7 / 740 |
| 直接依赖 / 第三方边 | 74 / 67 | 74 / 67 |
| Rust 文件 / 生产模块声明 | 92 / 79 | 96 / 81 |
| 生产行 / 测试行 | 25,068 / 16,138 | 25,921 / 17,889 |
| 生产函数 | 1,190 | 1,254 |
| 最大含生产代码文件，GUI controller/files.rs | 1,980 | 1,920 |
| 最长生产函数及分支代理 | CLI download，138 行、18 | CLI mount，125 行、11 |
| 同函数 download_impl 行数 / 分支代理 | 120 / 27 | 97 / 25 |
| 重复十行窗口超出首次的次数 | 18 | 14 |
| 前端直接文件端点匹配，GUI / CLI | 11 / 0 | 2 / 0 |

分支代理统计 if、match 分支、while、for、loop。最长函数的对象发生变化，不能按差额推断复杂度普遍下降。增加的生产代码主要用于并发保护、校验和错误传播，未按总行数设置重构目标。

从工作区根以 Python 3.11+ 运行纯静态 `python -B tools/boundary-metrics.py 1c1f547` 和 `python -B tools/boundary-metrics.py 49899e6`。指标按 Git 快照统计，脚本无需检出分支。含可选、构建、开发和目标依赖。同名依赖按成员去重。以下为修改后值。

| 成员 | 内部入 / 出 | 直接 | Mutex / RwLock / Arc | unsafe |
|---|---|---:|---|---:|
| app | 0 / 2 | 4 | 0 / 0 / 0 | 1 |
| cli | 1 / 2 | 14 | 6 / 0 / 25 | 2 |
| gui | 1 / 2 | 21 | 48 / 0 / 328 | 8 |
| mount | 2 / 1 | 13 | 27 / 0 / 90 | 95 |
| core | 3 / 0 | 22 | 36 / 0 / 73 | 2 |

显式一级模块引用示例为 core service 0/7、job 0/6、task 2/4、transfer 1/9、GUI controller 0/7、mount fs 4/8，均与基准相同。未发现 crate 依赖环。源码引用不解析宏、super 或重导出，不能证明类型级全面无环。任务调度与传输的共同依赖是控制信号和归属，协议无需认识表格式。未匹配 unbounded_channel 不代表运行时没有排队。

unsafe 文本包括声明与测试。主要增量在 Windows 的显式安全边界与布局探针。针对宿主、文件句柄、缓冲区、符号加载、UI 拖放和标准输入分别核对前提，计数不能证明 FFI 安全。真实设备和峰值资源未测。
