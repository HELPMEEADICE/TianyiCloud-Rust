# 远程验证起点

独立分支 `refactor/architecture-decoupling` 的基准提交没有 Actions 记录。原 CI 只接收 main push、面向 main 的 PR 和手动运行。原 Build 接收发布和手动事件，具有写权限，不用于验证。未修改它们。

首次仅增加只读工作流，源码与基准相同。[Refactor CI #1](https://github.com/HELPMEEADICE/TianyiCloud-Rust/actions/runs/51941541299) 对应 `fb97fd0752d9b4c1999132f13fb96ab00e468f8a`。完整矩阵成功。source 通过格式、AST 统计与打包模板版本校验。Windows 工作区 500 项通过，忽略原有 2 项真实驱动测试。Ubuntu 工作区 482 项通过，0 忽略。两端均通过严格 Clippy、Debug、Release、独立前端、无默认挂载、队列 5 轮各 8 进程。Ubuntu 通过 Rust 1.92.0。首次运行没有内核挂载步骤。后续运行见[进度](progress.md)。

矩阵分开运行 Windows MSVC 与 Ubuntu 原生工作区、两端普通 Release 和 Ubuntu 1.92.0 全目标检查。使用原依赖与锁定清单，不覆盖 fuser。默认特性覆盖 GUI 和 CLI，另查独立前端、CLI 依赖树、无默认挂载、子进程与匿名并发登记。构建产物不上传，缓存按系统、工具链和套件区分。
