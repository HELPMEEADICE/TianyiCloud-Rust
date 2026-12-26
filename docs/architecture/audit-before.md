# 重构前审计

## 基准与方法

从 `main` 的 `c7d5a4aea27a42bbe925c0484072694d0c096b15` 建立本地分支 `refactor/architecture-decoupling`。开始时 git status 干净，无暂存、未暂存或未跟踪文件。检查最近十次提交，重点保护 Windows 控制台、挂载卸载与交错关闭，以及既有界面基线。仓库无 AGENTS.md。核对 README、CONTRIBUTING、工作区与成员清单、工具链、CI 与发布流程、CLI、挂载及历史 UI 和优化报告，以下判断以代码为准。

[依赖图](dependencies-before.md) 与 [实施计划](refactoring-plan.md) 配套阅读。基于项目目录的 `python tools/architecture-metrics.py` 统计五个成员 src 和 tests 下 Rust 文件，含空行和注释，不含 build.rs、examples、Slint、生成物。测试行包括 tests 目录、tests.rs、以 _tests.rs 结尾的文件 和语法树中直接标记 cfg(test)/test/tokio::test 的项，其他行归生产。模块为生产 mod 声明，函数按 function_item（含方法与内嵌函数），分支代理值为函数内 if、match 臂、for、while、loop 数量，未计算精确圈复杂度。重复窗口为每文件生产行去首尾空白并排除空行及 // 注释后连续 10 行完全相同的多余出现次数，窗口可重叠。Python 3.14，tree-sitter 0.27.0，tree-sitter-rust 0.24.2，仅分析时使用。

| 指标 | 基准值 |
|---|---:|
| crate / 工作区边 | 5 / 7 |
| Rust 文件 / 模块声明 | 69 / 60 |
| 生产 / 测试物理行 | 24612 / 13225 |
| 生产函数 / 重复窗口 | 1057 / 72 |
| 最大文件 | gui/ui_tests.rs 3757 行 |
| 最大含业务代码的文件 | gui/controller/files.rs 2267 行 |
| 最长函数 | controller::bind_ui 624 行，4 个分支 |
| 长且多分支的函数 | transfer::upload 227 行，30 个分支 |

## 风险分级与依据

### P0 正确性与数据保护

- core/api.rs 的 get_session 在 info 输出跳转 URL 和响应片段，client.rs 的签名 GET 输出 SessionKey 和目录响应。reqwest 错误、上传诊断和挂载链接可能带签名参数。CLI repl 在校验前保存整行，验证码也会落盘。
- store.rs 的 update_config、update_accounts 接收 Option<FileLock> 却不检查 None，超时后仍写。config.rs 的坏文件归档忽略 rename 失败，可能覆盖原文件。CloudService::persist_token 从当前状态取用户名、从旧客户端取凭据，切号时可能错写。
- client.rs 的 create_folder、rename 经通用 GET 瞬态重试，服务端已执行而返回 5xx 时有重复写风险。refresh_session 在 access 过期分支只换 OAuth token，未再次获取用于签名的会话。RespErr 的必填字符串使只有 errorCode 的响应可能绕过错误解析。
- GUI 的 switch_space 改共享客户端，排队传输稍后再取当前客户端。挂载传入空账号，快速登录账号可能与磁盘偏好不同。常驻保活任务强持有 Controller 和 Runtime。
- transfer.rs 中秒传失败回到初始化、分片授权取第一项、短读跨分片哈希、下载 206 仅核长度以及同名不同扩展的临时路径碰撞需分别验证。task.rs 的写盘快照覆盖后来更新，next_id 仅进程内递增。
- mount 默认构建未开启 Linux FUSE。reader.rs 不核对 Range 结束位置，直链错误可能泄露 URL。WinFsp 回调、结构体填充、退出等待与持有者生命周期需复核。

### P1 维护与扩展

- 客户端在同一文件处理请求头、响应、会话、文件和批量任务。错误解析在三种签名请求之间重复。列表与搜索各自展开 FileObject，重复克隆账号和响应字段。认证同时由服务与 GUI 编排，挂载复制刷新策略。
- 传输以 Path 启动哈希与每片读取。上传、目录递归、下载和测试挤在 transfer.rs，改来源需改协议。前端各自构造 Task。
- GUI 事件注册集中在大函数，容量检查早于真正 UI 提交。CLI 挂载混合控制文件、状态表、PID 检测与输出。挂载目录查询在插入后再次访问缓存，短 TTL 下结果可能丢失。

### P2 局部质量

冗余直接依赖、公开的可变账号访问、重复的登录占位客户端、未分类的错误正文、跨模块锁语义不一致。大测试文件本身不等于生产复杂度。已有文件锁、原子写、路径解析、重试分类、任务状态机、UI 代际和模拟后端可复用，无需整体推倒。

### P3 需单独决策

系统密钥链迁移、跨进程同任务执行租约、真实云端协议确认、可写挂载的冲突解决均涉及独立产品或协议决策。保留只读挂载、零磁盘内容缓存、CLI 信封、配置格式、任务兼容与既有安全机制。未测真实云盘吞吐、峰值 RSS、真实设备延迟或精确覆盖率。

## 构建基线

Windows x64，MSYS2 UCRT64，rustc/cargo 1.100.0，GNU 目标。顺序执行，墙钟时间包含 Cargo 下载、编译、链接及缓存影响，不能当作运行时性能。

| 命令（Cargo 编译均用 --locked） | 结果 | 秒 |
|---|---|---:|
| cargo fmt --all -- --check | 通过 | 1.24 |
| cargo test --workspace | 396 通过，0 失败，1 原有 WinFsp 忽略，含文档测试 | 260.58 |
| cargo check --workspace --all-targets | 通过 | 83.67 |
| cargo clippy --workspace --all-targets -- -D warnings | 入口转到 MSVC，缺 link.exe，退出 101 | 7.46 |
| cargo build --workspace | 通过，已复用测试生成物 | 1.26 |

Cargo 另报 cli 未使用 anyhow 的清单警告一条。按 CONTRIBUTING 的 GNU clippy-driver 和 Release 基线已在 git archive 导出的同一源码快照启动，完成情况统一收录于 [验证记录](testing.md)。
