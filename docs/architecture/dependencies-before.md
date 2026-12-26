# 依赖与数据流基线

基于 `c7d5a4a`，用 `cargo metadata --locked --no-deps --format-version 1` 和 `cargo tree --locked` 核对 Cargo 边，用源码核对调用。箭头从使用方指向提供方。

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
  mount -. Linux 还需手动启用 fuse .-> fuser
  core --> reqwest
  gui --> reqwest
  mount --> reqwest
  cli --> reqwest
```

| 工作区成员 | 入度 | 出度 | 主要入口 |
|---|---:|---:|---|
| app | 0 | 2 | main / 模式判定，Windows 控制台 |
| gui | 1 | 2 | lib::run，controller::bind_ui |
| cli | 1 | 2 | Context::bootstrap，Runner |
| mount | 2 | 1 | prepare / mount，CloudFs |
| core | 3 | 0 | CloudService，TianyiClient，job，ConfigStore |

入度和出度只计五个成员间的直接依赖，默认 feature 共 7 条边。未发现 crate 环。app 的两个 optional 依赖是有效隔离，CLI 不应引入 Slint。mount 的 fuser 虽有目标限制，默认 feature 空集合使 Linux 普通构建缺少实际后端。Windows 的 WinFsp 由运行时加载，SDK 不是构建依赖。

```mermaid
flowchart LR
  GUI[controller] --> login[api 登录协议]
  GUI --> C[TianyiClient]
  CLI[CLI] --> S[CloudService]
  S --> login
  S --> C
  CLI --> job
  GUI --> job
  job --> transfer --> C
  M[CloudFs] --> B[CloudBackend] --> MS[CloudSession] --> C
  S --> store[ConfigStore]
  GUI --> store
  MS --> store
  store --> disk[AppStore / JSON]
  job --> T[TaskManager] --> tasks[tasks.json]
  GUI --> runtime[Backend / Runtime]
  runtime -->|强引用常驻任务| GUI
```

逻辑耦合来自跨层可变状态。账号表、当前空间、会话密钥和保存偏好同时存在于磁盘、客户端、服务和控制器。多处用独立的 reqwest 客户端启动登录。CLI 的挂载注册表、任务表以及配置表有三种锁和替换约定。CLI 的进程间控制文件和 GUI 的文件预览是本地功能，不能引入挂载读取路径。

`cargo tree -d --locked` 在 Windows 显示 getrandom 0.2/0.4、hashbrown 0.14/0.16/0.17、windows 0.58/0.62 等传递依赖。不同调用方和 ABI 约束不适合在重构中统一升级。cli 对 reqwest、anyhow、thiserror、dirs，gui 对 serde、thiserror，mount 对 serde_json、bytes，core 对 tokio-util 未见直接调用，需用独立目标编译复核。md-5 的 Rust 名为 md5，保留。
