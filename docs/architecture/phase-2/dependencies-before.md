# 基准依赖与边界

```mermaid
flowchart TD
  app -->|gui| gui
  app -->|cli| cli
  gui --> mount
  cli --> mount
  mount --> core
  gui --> core
  cli --> core
  gui -->|对象 ID、顺序批处理| TianyiClient
  cli --> CloudService --> FileSession --> TianyiClient
  mount --> CloudFs --> CloudBackend
  CloudSession -. 实现 .-> CloudBackend
  CloudSession --> CloudService
  TianyiClient --> Session --> ConfigStore --> AppStore
  gui --> job
  cli --> job
  job --> TaskManager --> TableStore
  job --> transfer --> control
  transfer --> TianyiClient
```

箭头从调用方到被依赖方。对 `python -B tools/boundary-metrics.py 1c1f547` 的 Git 只读快照核对清单和锁文件，共 740 个锁定包（含本项目）。五个成员间 7 条边，无环。直接依赖按每成员包名去重，含开发、构建、目标与可选项。合计 74 条，67 条指向第三方。不同 Windows ABI 及测试、构建专用依赖保留，未发现可安全整批移除的库。

| 成员 | 内部入 / 出 | 直接 | Mutex / RwLock / Arc | unsafe |
|---|---|---:|---|---:|
| app | 0 / 2 | 4 | 0 / 0 / 0 | 1 |
| cli | 1 / 2 | 14 | 6 / 0 / 25 | 2 |
| gui | 1 / 2 | 21 | 48 / 0 / 332 | 9 |
| mount | 2 / 1 | 13 | 27 / 0 / 87 | 91 |
| core | 3 / 0 | 22 | 31 / 0 / 58 | 3 |

脚本还输出所有显式 `crate::模块::` 引用的一级模块去重入度和出度。core 的 service 为 0/7、job 0/6、task 2/4、transfer 1/9，GUI controller 0/7，mount fs 4/8。未解析 super、重导出、宏和外部调用。文本计数只看 src，排除独立测试和整行注释，仍含内联测试和条件编译。前端以 client 为接收者的九类文件端点调用 GUI 11 处、CLI 0 处。unsafe 包括函数声明，Mutex 等包括导入及构造，并非实际对象数。各包均未匹配 unbounded_channel。

Mount 对 core 的依赖集中在会话、传输的纯解析与类型。Windows 动态加载 WinFsp，Linux 默认 fuse 仅在目标平台引入 fuser。GUI 独有 Slint 和拖放，CLI 无 GUI 依赖边。是否引入传递图形依赖由两端 CLI-only 树检查。
