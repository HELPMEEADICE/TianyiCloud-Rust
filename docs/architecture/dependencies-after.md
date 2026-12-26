# 依赖图与核对方法

> 本文保留第一阶段记录。当前状态见[第二阶段说明](phase-2/dependencies-after.md)。

和[基线图](dependencies-before.md)采用相同方向，箭头由调用方指向依赖。核对 `cargo metadata --locked --no-deps --format-version 1`、`cargo tree --locked`、目标 feature 与实际导入。下图只列关键第三方依赖，不展开全部传递依赖。

```mermaid
flowchart TD
  app[tianyi-app] -->|gui| gui[tianyi-gui]
  app -->|cli| cli[tianyi-cli]
  gui --> core[tianyi-core]
  cli --> core
  gui --> mount[tianyi-mount]
  cli --> mount
  mount --> core
  gui --> slint[Slint / winit]
  cli --> clap[clap / rustyline]
  mount -->|Windows| win[windows-sys / winreg]
  mount -->|Linux 默认 fuse| fuser
  core --> reqwest
  gui -->|预览等| reqwest
  mount -->|Range| reqwest
```

| 成员 | 入度 | 出度 | 变化 |
|---|---:|---:|---|
| app | 0 | 2 | 继续由 gui / cli 控制编译 |
| gui | 1 | 2 | 移除 serde、thiserror 的直接声明 |
| cli | 1 | 2 | 移除 reqwest、anyhow、thiserror、dirs 的直接声明 |
| mount | 2 | 1 | 移除 serde_json、bytes 的直接声明，Linux 目标默认启用 fuser |
| core | 3 | 0 | 移除 tokio-util 的直接声明 |

入度与出度只统计工作区内 7 条边。删除 9 条未使用的直接依赖边不等价于删除 9 个编译产物，传递依赖仍可能引入这些库。依赖清理仅删除成员的依赖记录。随后在实际 Rust 1.92 门禁中发现基线依赖不兼容，单独将 rustyline 从 19.0.0 调整为 18.0.1，增加对已有 cfg-if 的引用。其他已解析版本、Edition 和 MSRV 不变。见 [ADR 006](decisions/006-msrv.md)。

```mermaid
flowchart LR
  GUI[GUI 事件绑定] --> G[控制器与请求代际]
  G --> Auth[api 登录]
  G --> C[客户端空间视图]
  CLI[CLI Runner] --> S[CloudService]
  S --> Auth
  S --> F[service/files 路径操作]
  F --> C
  G --> J[job]
  CLI --> J
  J --> T[TaskManager]
  J --> X[transfer 调度]
  X --> TC[task/control 检查点与进度回调]
  X --> TS[task/scope 归属标记]
  X --> U[UploadSource]
  X --> P[传输协议]
  P --> C
  C --> E[文件端点]
  E --> H[签名与响应处理]
  C --> R[Session 刷新]
  R --> D[ConfigStore]
  G --> D
  S --> D
  D --> A[AppStore]
  T --> K[task/persistence]
  K --> W[锁与原子写]
  A --> W
  CLI --> Reg[挂载注册表] --> W
  Win[WinFsp] --> FS[CloudFs]
  Linux[FUSE] --> FS
  FS --> Meta[目录和直链快照]
  FS --> Reader[RangeReader]
  FS --> B[CloudBackend]
  M[CloudSession] -. 实现 .-> B
  M --> S
```

这是职责图。为兼容现有 Rust 调用方，多个子模块仍以同一类型的不同 `impl` 暴露方法。`transfer` 使用 `task/control` 的控制器和进度回调，原路径 `transfer::ProgressCallback` 通过重导出兼容。任务模块不再引用传输实现。`job` 汇合作业状态与传输结果。`CloudService` 不持有 GUI、平台句柄或运行时。GUI 的保活任务通过弱引用取得控制器，运行时由外层拥有。没有使用进程级登录单例。

当前 Windows 下默认应用的 `cargo tree` 仍含 Slint。使用 `cargo tree --locked -p tianyi-app --no-default-features --features cli` 检查时，`slint|winit|arboard|rfd` 均未命中。FUSE 依赖只出现在 Linux 的相应配置。跨平台编译限制见[测试记录](testing.md)。
