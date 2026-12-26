# 重构交付记录

> 本文保留第一阶段记录。当前状态见[第二阶段说明](phase-2/refactoring-summary.md)。

独立分支 `refactor/architecture-decoupling`，起点为干净的 `main`，基准 `c7d5a4aea27a42bbe925c0484072694d0c096b15`。最后一笔代码变更为 `1a336be`。本文档随收尾提交归档。未合并主线。

[审计](audit-before.md) · [计划](refactoring-plan.md) · [原依赖图](dependencies-before.md) · [当前依赖图](dependencies-after.md) · [架构与决策](architecture.md) · [公开接口](module-boundaries.md) · [扩展指南](extension-guide.md) · [验证与限制](testing.md)

## 验收

| 范围 | 成果和边界 |
|---|---|
| GUI、CLI、协议 | Slint 回调按功能分组，异步结果校验视图与执行实例。共用认证、路径解析、任务与错误映射。已有文件 ID 的 GUI 操作仍可直达类型化客户端。新增页面不需要改请求参数。 |
| 会话与存储 | 按登录实例合并刷新，独立挂载与空间视图，条件回写凭据。读取可按策略重试，写入不盲目重放。配置后端可替换，历史、任务和挂载元数据仍依赖本地路径。 |
| 传输 | `UploadSource` 接入文件和借用内存，保留路径入口和完整摘要。隔离分片、授权与下载前缀，校验区间和目标锁。任务控制不再反向引用协议。前台第二次中断可在暂停确认前取消。 |
| 多进程 | 在锁内登记编号并按修改行合并。五轮八进程匿名登记，基线正确持久化 10/40，阶段版 40/40。同任务仍可能后写覆盖。刷新合并不跨进程。 |
| 挂载 | 只读、内存 Range、过期快照保护和独立模拟后端。平台复用 CloudFs 和退出流程。未来写入须明确版本冲突、内存上限、关闭失败和稳定快照，再接上传来源。未开启写入或内容落盘。 |
| 平台与可选功能 | 保留五个 crate，纯 CLI 无图形依赖，FUSE 按 Linux 目标启用。移除九条未用直接依赖。为保留 MSRV 1.92，仅调整 rustyline 到 18.0.1。 |
| 兼容性 | 旧任务缺失可选 scope 仍可读，手动恢复需确认账号。外部 Rust 字面量构造 Task 或 JobRequest 需补 `scope: Default::default()`。CLI 协议阶段对照 17/17 一致。 |

## 同口径指标

按 [统计方法](audit-before.md) 用 `tools/architecture-metrics.py` 复测。指标含测试与注释的口径见审计。未以编译时间推断吞吐。

| 指标 | 基准 | 交付代码 |
|---|---:|---:|
| crate / 内部依赖边 | 5 / 7 | 5 / 7 |
| Rust 文件 / 模块声明 | 69 / 60 | 92 / 79 |
| 生产 / 测试行 | 24612 / 13225 | 25068 / 16138 |
| 生产函数 / 重复十行窗口 | 1057 / 72 | 1190 / 18 |
| 最大文件 ui_tests.rs | 3757 | 3757 |
| 最大含生产代码文件 controller/files.rs | 2267 | 1980 |
| 最长生产函数 | bind_ui 624 行 | CLI download 138 行 |

Windows 完整工作区最近通过的阶段为 `399d7ef`，396 项增至 496 项，0 失败，2 项默认忽略。独立 WinFsp 和零缓存审计通过。最终 core、CLI 251 项通过。末轮完整复查按要求停止，出现过进度持久化计时测试失败，Linux 交叉 Clippy 受 fuser 宿主判断阻塞。未验证真实云端、原生 Linux 挂载或打包发布。详见[验证记录](testing.md)。

## 回退与提交

主线保留原提交。在工作区干净且主线仍指向基准时可 `git switch main`。独立查看基线可执行 `git worktree add --detach ../TianyiCloud-before c7d5a4aea27a42bbe925c0484072694d0c096b15`。代码回退不会还原用户数据。避免同时用新旧版本写同一配置目录。

以下为按时间排列的全部前序提交。第 79 笔为本文档与验证状态收尾，完整哈希由 `git log -1 --format=%H --fixed-strings --grep="docs(architecture): 归档重构成果与停止验证时的状态" refactor/architecture-decoupling` 查询。

```text
0e472a7 docs(architecture): 记录五个成员的依赖、风险、验证基线和分阶段计划
6e854c7 fix(mount): 默认启用 Linux FUSE 并统一后端可用性判断
5206a46 test(core): 固定账号恢复、空间快照与文件请求特征
d0c8a09 test(transfer): 固定上传入口、秒传与锁竞争下任务恢复行为
c5a7aeb test(gui): 通过 Slint 回调固定选择、确认取消、注销与设置回写
cbb7451 fix(store): 将配置和账号事务收归磁盘后端并拒绝无锁写入
e0a1ee3 fix(task): 原子分配批量任务编号并保护写盘期间的并发修改
5d9bcd0 refactor(transfer): 分离上传协议、目录遍历、下载与回环测试
8675676 chore(deps): 移除九条未使用的直接依赖并保持锁定版本
145f608 test(mount): 固定会话隔离与跨进程只读行为并扩大零缓存审计
0af1d1f fix(core): 隐去认证响应、签名地址与敏感调试字段
410675e refactor(auth): 共用登录编排并移除多余的客户端初始化
a6c779f fix(transfer): 校验下载区间并复用连接与分片规划
f1d04f3 refactor(gui): 按职责绑定 Slint 事件并合并 UI 线程发布路径
41b5405 refactor(client): 分开签名传输、会话交换、文件端点与协议测试
b5b932e fix(mount): 完整核对 Range 区间和响应长度并保护直链
8f8036b fix(transfer): 匹配分片授权并避免空文件越界和重复秒传提交
a3254ac fix(gui): 让窗口持有运行时并收回保活与系统拖拽资源
a6d3398 refactor(transfer): 复用可重读上传来源并按精确分片增量计算摘要
c89497c fix(session): 按登录实例合并并发刷新并校验账号凭据后回写
1dc1c43 refactor(mount): 合并并发元数据加载并防止失效后回填
a36c575 fix(gui): 显式绑定当前挂载账号与已选配置目录
388ea90 fix(download): 按完整文件名隔离续传前缀并验证旧临时文件
a841c11 refactor(service): 统一账号选择和只读刷新并隔离切换前的会话
be6d6e5 fix(mount): 遵守文件名 UTF-16 上限并稳定处理重复显示名
af33964 perf(transfer): 统一上传与 CAS 的分片摘要汇总并取消中间拼接
a854587 refactor(gui): 复用共享认证并主动取消过期登录、目录和搜索请求
d84acbb refactor(mount): 独立打开作用域会话并在适配器复用核心刷新策略
ce89425 fix(client): 合并签名响应处理并禁止创建和改名请求重放
bc046e8 fix(gui): 固定排队和在途操作的空间并拒绝过期回调
1298828 fix(mount): 固定 WinFsp 回调表并安全编码目录记录
46cef27 fix(download): 绑定账号和远端版本并独占本地下载目标
ecf2588 refactor(job): 统一任务到作业的转换、入口中断与失败映射
0958d2a refactor(gui): 后台批量登记传输并一次分配任务编号
5d36547 fix(transfer): 统一目录统计和收集并阻止链接环与特殊文件阻塞
d6ee33f fix(mount): 共用只读校验和有界卸载并向等待者报告真实退出结果
4ea8703 refactor(gui): 独立预览下载与临时文件生命周期
f37a099 refactor(gui): 从持久化任务统一构建传输作业
743aa78 refactor(mount): 抽出不依赖驱动的 FUSE inode 表并移除会话内多余锁
280391e fix(task): 持久化可选账号空间摘要和下载版本并校验恢复归属
4362bb1 refactor(cli): 在后台统计目录并通过任务存储分配编号
5e2eee3 fix(store): 独占创建同目录临时文件并限制 Unix 新文件权限
70296bd fix(cli): 阻止登录凭据进入交互历史并原子保存历史
5cb6105 fix(cli): 保留订阅前的中断并避免重复监听与计数溢出
40976fb fix(gui): 绑定上传下载任务归属及版本并校验恢复与重试
7c487a2 fix(mount): 按打开时的大小读取并核对 FUSE 句柄所有者
dc67aab refactor(cli): 隔离挂载进程注册表与控制文件协议
ce25140 refactor(job): 通过状态机一次写入作业结果和进度
af3da90 fix(tools): 适配窗口运行时和分离后的下载探针并保留旧版本入口
03b1d4c fix(cli): 互斥更新挂载记录并原子替换状态快照
05afae2 test(client): 固定列表与搜索的查询参数及两类 ID 映射
d2a0583 test(mount): 覆盖测试模块之后和含 URL 的生产代码落盘审计
3baec1b refactor(client): 复用分页查询与领域映射并直接转移文件字段
428ddc9 fix(transfer): 区分前台暂停和存活实例挂起并保留退出时的下载进度
71cd78d fix(cli): 校验任务归属并在前台中断或超时后保留可恢复状态
6ea110d fix(transfer): 为直接上传和目录上传冻结目标空间
4036861 fix(gui): 退出与注销保留下载前缀并按执行实例统一收尾
6c606b5 docs(mount): 记录读路径与写扩展边界并校正双平台验收说明
af6e243 fix(service): 固定多步文件操作的会话并复用遍历中的目录编号
d6544a5 docs(transfer): 记录上传来源、下载断点与任务表兼容边界
8a84dc7 refactor(gui): 合并批量文件写入与界面回调的会话校验
29d0e1b fix(session): 条件回写凭据并跳过失效会话的磁盘更新
53d30bf docs(gui): 记录登录、视图、传输与预览生命周期
909c817 fix(api): 隐去异常响应字段并识别缺少会话字段的扫码错误
0c3ebf2 fix(cli): 命令超时或取消时同步卸载并按挂载实例清理记录
cf13208 fix(mount): 首次访问家庭云时解析缺失的家庭编号并复用结果
dc920be test(cli): 隔离平台配置目录并验证四进程同时登记任务
5d2e632 fix(tools): 统计独立测试模块并对两版代码使用相同口径
92d34ea test(cli): 增加匿名并发排队完整性与耗时复测工具
7209da0 docs(architecture): 说明应用分层、兼容性、扩展路径与五项设计决策
577805d docs: 校正模块导航、家庭云挂载、命令历史与断点说明
23bdbba fix(deps): 使用兼容 Rust 1.92 的 rustyline 18.0.1
8964313 fix(cli): 按 UTF-8 字符边界补全全角空格后的命令
399d7ef test(mount): 在独立进程的空目录中严格验证读路径零落盘
c54525d docs(architecture): 记录最低工具链修复和双平台回归证据
cb4b6e4 refactor(task): 隔离传输控制与进度回调并消除任务对传输协议的反向依赖
1a336be fix(cli): 允许第二次中断在确认暂停前取消前台传输
166f6b0 docs(transfer): 说明控制信号的归属及跨进程暂停与取消边界
本次归档 docs(architecture): 归档重构成果与停止验证时的状态
```
