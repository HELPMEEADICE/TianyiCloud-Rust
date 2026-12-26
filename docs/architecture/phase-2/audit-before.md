# 第二阶段源码审计

基准 `1c1f54786b4ddd5f4c26a170d209754985d1c96f`，与远端同名分支一致，工作区和索引干净。上阶段从 `c7d5a4a` 起 79 个提交，未发现 AGENTS.md 或生效的 Git hook。核对五份成员清单、锁文件、工具链、CI、发布模板、历史架构决策、CLI 和挂载约定。以下按失效后果排序。

| 优先级 | 证据（相对于各 crate 的 src） | 风险及验证 |
|---|---|---|
| P0 | core task/persistence.rs 的 merge 按 touched 直接替换，启动时把 Running 按中断处理 | A 删除后 B 可凭旧进度恢复同一行，旧删除也能误删复用的编号。用两份管理器交错写入，覆盖中断、重启、同编号复用、租约争用和写入失败 |
| P0 | core transfer/upload.rs 在初始化后重读分片，download.rs 按长度结束 | 来源同长改写、损坏的完整断点可绕过长度检查。用回环请求数、实际 PUT 内容和目标文件验收 |
| P0 | gui controller/files.rs 中 change_files 在整批结束后才核对客户端 | 注销后仍可能继续提交后一项。每一项开始前核对原视图，保持顺序、部分失败和不重放 |
| P1 | core client/files.rs 的 listing 在满页且 count 非零时无条件续查 | 后端重复页导致无限请求与积累。用恰好一页、后续短页和重复满页验证 |
| P1 | core client/session.rs 先替换内存再按前一个内存令牌回写 | 短暂磁盘失败后下一轮期望值已偏离磁盘，后续正常轮换仍可能全部跳过。保持条件写，验证临时锁失败和外部重登录 |
| P1 | core task.rs 按墙钟间隔派发阻塞写，集成测试依赖机器负载 | 限制排队并使用可控时钟。实际写入次数和最后强制刷新均需检查 |
| P1 | mount fs.rs 只在首次拒绝后淘汰直链，inode.rs 在超预算时反复扫描，stats.rs 按请求分配 | 用连续拒绝、过期失效、句柄引用及高频统计验证。保留内核活跃引用及严格 Range |
| P1 | gui controller/files.rs 与 core service/files.rs 分别执行对象写操作、容量投影与读取重试，cli cmd/transfer.rs 重复构造排队输出 | 共享 ID 级动作及纯投影，保留路径、展示和 CLI 错误语义。真实子进程核对状态与 UTF-8 |
| P2 | gui controller/mount.rs 的迟到卸载及 cli cmd/mount.rs 的快照写失败处理 | 操作失败不可报告成功，日志不含凭据。检查平台回调安全前提、取消和错误映射 |
| P3 | 独立登录间刷新、真实云吞吐、可写挂载 | 服务端竞争规则未证实，避免跨网络文件锁。缺少稳定快照和冲突协议时不支持写回 |

## 方法与范围

- 与第一阶段相同，托管运行器上用 `tools/architecture-metrics.py` 遍历成员 src、tests，含注释空行，以 AST 识别测试区及函数。92 个 Rust 文件、79 个生产模块声明、25,068 生产行、16,138 测试行、1,190 个生产函数。重复十行窗口超出首个的次数 18。最大含生产代码文件 gui/controller/files.rs 1,980 行（含内联测试），最长生产函数 CLI download 138 行，分支代理 18。download_impl 为 120 行、27 分支。分支按 if、match arm、while、for、loop 计，不当作圈复杂度。
- [依赖与文本指标](dependencies-before.md)含口径、共享状态和 unsafe 分布。逐项检查关键锁、回调、凭据与写入路径，未测类型级完整调用图、真实锁实例数、动态覆盖、吞吐或峰值。阅读原有测试与[运行记录](ci-baseline.md)时区分时间点，不能把上一阶段局部测试算作本次验证。
