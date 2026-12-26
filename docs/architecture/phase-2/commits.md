# 第二阶段提交清单

按提交先后排列。基准 [1c1f5478](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/1c1f54786b4ddd5f4c26a170d209754985d1c96f) 不计入。点击哈希可查看完整提交与差异。清单提交本身以标题定位。

可用 `git log --reverse --format="%H %s" 1c1f54786b4ddd5f4c26a170d209754985d1c96f..<交付SHA>` 核验全部记录，交付 SHA 见本次回复。[分支历史](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commits/refactor/architecture-decoupling/) · [CI 证据](progress.md) · [回退与验收](refactoring-summary.md)

| 序号 | Git | 变更 |
|---:|---|---|
| 1 | [`fb97fd07`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/fb97fd0752d9b4c1999132f13fb96ab00e468f8a) | ci: 在独立重构分支上验证双平台工作区、Release、特性与 MSRV |
| 2 | [`f788b5e6`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/f788b5e68c0cede0cccdea4c0d97620d913abd02) | chore(audit): 按 Git 快照统计成员依赖与跨层调用文本指标 |
| 3 | [`5f43e313`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/5f43e313df50030bf6f947a2a7c2a587ea90ee92) | docs(architecture): 记录第二阶段审计、依赖指标与远程基线 |
| 4 | [`2ec39d01`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/2ec39d01798e645aa8ebab1ab7682b59530706b4) | test(task): 固定双写者无关行和 I/O 失败后的刷新契约 |
| 5 | [`40c40094`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/40c40094c11b9b5269c3136cb5d435ac6680f571) | test(transfer): 固定短读拒绝提交与完整前缀离线发布 |
| 6 | [`48c745a5`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/48c745a5d15cc3c1b07f9d1a1550aa3c0d563329) | test(mount): 覆盖缓存代际、平台句柄和隔离 FUSE 卷 |
| 7 | [`df4ce914`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/df4ce914e656a2d1d1712ce2f5e91d12638b4312) | ci: 增加中间提交的快速验证和可用时的内核模拟卷检查 |
| 8 | [`b7a3685a`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/b7a3685a95bf5931a404cec02ca2afe24639c8f0) | test(client): 验证满页同名文件与并发刷新失败后的新轮次 |
| 9 | [`4f126b56`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/4f126b566fa140097cd0262e1831346623d1c87f) | test(cli): 在隔离目录用独立进程覆盖 UTF-8 任务生命周期 [focused] |
| 10 | [`a7e2c097`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/a7e2c097b631147aa12e1bb13d93171c5813ee0e) | fix(windows): 向环境变量展开 API 传入真实容量并校验返回长度 |
| 11 | [`2df36bf0`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/2df36bf0a0bbe484bc315e97a7a6ab0a8fe96a54) | style(client): 按托管 rustfmt 修正刷新次数断言 |
| 12 | [`093af1a1`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/093af1a1ed2ffa7fe6ca1f315cd64ae0b9caeaf1) | fix(cli): 让内核校验密码输入描述符并保留调用者所有权 |
| 13 | [`934a2b53`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/934a2b53e68566155a7f2399ec247e5c847529cf) | ci: 隔离测试目标失败并输出匿名并发排队诊断 |
| 14 | [`6b3d69da`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/6b3d69dac55acbd2b5d4ccbe3e69137116dfc630) | fix(gui): 校验 OLE 格式指针并按 UTF-16 写入拖放列表 |
| 15 | [`706ed22f`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/706ed22fa2c4238edf5286f0e6215c97227da37e) | fix(store): 防止同秒连续损坏覆盖最后一份留档 [focused] |
| 16 | [`682170e0`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/682170e0251dd55addbac068071507da419a6512) | fix(transfer): 按并发数和正文预算限制在途分片与摘要数量 |
| 17 | [`1b672a62`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/1b672a62596962afaf9900ba3b280f0de512eae0) | fix(task): 以单调时钟测试进度防抖并限制后台写入排队 |
| 18 | [`4f973b6f`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/4f973b6feb1f6e620156334802cc0ce5e601cda4) | fix(mount): 按被拒直链的代际失效并保留在途刷新 |
| 19 | [`a62dc7e5`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/a62dc7e5a9cfcc27f37dbf250894a86144aedf7d) | perf(mount): 合并毫秒内的读取统计并限制滑动窗口容量 |
| 20 | [`a762b536`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/a762b536c1e0263e0a28165bba98ccc78c2a5867) | fix(mount): 固定 Windows 卷通知参数寿命并显式约束 FFI 访问 |
| 21 | [`79280d51`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/79280d51fe3e381e525776d8f914532df27e687c) | style(windows): 应用托管格式检查对字符串处理的建议 |
| 22 | [`c3257feb`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/c3257feba2446efe1b68cbc7021e15ca7df34176) | fix(session): 以最后成功保存的凭据为条件重试写入并隔离迟到线程 |
| 23 | [`774bb505`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/774bb505e620d7fd4bcbcd67bf397c138dc85e89) | fix(mount): 启动驱动前核对准备好的账号与空间 |
| 24 | [`adbce646`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/adbce6460e024f6518b6b095f1d85b9a0d68855b) | fix(upload): 按初始化摘要核对实际分片并在提交前检查长度 |
| 25 | [`feed2a1a`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/feed2a1a20067dc7b5f3c5e5e143cc027dedf75d) | fix(task): 锁内核对磁盘行修订并拒绝过期更新与删除 |
| 26 | [`e62dbae6`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/e62dbae6c3c0f0897c884b72c8ff5a41d6c6a01a) | fix(mount): 在缩窄前换算 FILETIME 并验证元数据时间边界 |
| 27 | [`939caf80`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/939caf801d0fb32d73ea9d1f9191845541930e81) | fix(cli): 对齐 Unix read 的 C 指针签名 |
| 28 | [`b6334834`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/b6334834ca4c7936d988e19e66ce1117404d1293) | perf(mount): 复用父 inode 和回收索引避免复制祖先路径与全表扫描 |
| 29 | [`766c4af8`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/766c4af83d46a8ee780290eeb53be38e3a989298) | fix(upload): 拒绝映射到同一分片的多条授权 |
| 30 | [`c33d1f3c`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/c33d1f3cdb1e08b4dddd0ddaf0d9c77d9785c9d0) | fix(client): 拒绝无进展的满页并保留同名对象的顺序 [focused] |
| 31 | [`e6e6b13f`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/e6e6b13f538f5ba02b1d4082ab0c7a0c3e9727f7) | fix(download): 发布前拒绝矛盾的 Range 长度、偏移与编码 |
| 32 | [`2742449d`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/2742449daa3b20d5885ea0f8a75cc437689349c6) | style: 按托管 rustfmt 调整分页与 WinFsp 探针 |
| 33 | [`f27abc59`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/f27abc590ad044e0f381e36c241cb6e7e9be69f5) | feat(task): 以独占执行租约协调认领、重排和中断恢复 |
| 34 | [`14828857`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/14828857ac45cc2cc81b0aff65239ed66e0f7562) | fix(download): 增量校验已有前缀和新写入内容后再发布 |
| 35 | [`72214e0f`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/72214e0f10161e84947962bc8a8876944bd5cb6c) | test(task): 用管道协调跨进程抢占与无析构退出后的恢复 |
| 36 | [`01c65a07`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/01c65a07871658c7d07c7258adec79d7b782c250) | refactor(service): 共享 ID 文件视图和容量投影并阻断换号后的后续写入 |
| 37 | [`23c35d8a`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/23c35d8a67d254fb634d2f83c10c81f024704da0) | refactor(cli): 合并上传下载登记和结果映射并移出阻塞路径检查 |
| 38 | [`30825c40`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/30825c40b55b67c4671c26d1435b9bc0ecf83c91) | fix(cli): 前台作业持有任务租约并允许直接启动离线登记的任务 |
| 39 | [`6a4e29bd`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/6a4e29bdc8711e3e70faab54c1d436cef13cccda) | fix(gui): 在开始传输时认领租约并按运行实例接收进度 |
| 40 | [`913a2f8b`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/913a2f8ba8c01c562d92be003c8d0a5587f6039d) | fix(download): 在断点迁移和下载之间共享一次直链失效重取 |
| 41 | [`bb5b1556`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/bb5b1556fc950ce944a0d066a2cb56a4004dc5d0) | docs(architecture): 记录跨平台特征测试、错误与阶段修复 |
| 42 | [`97919187`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/97919187fd7e03592ec8da7d07af1e5cef462f64) | fix(task): 确认命令写入结果并保留认领期间的暂停和大小变更 |
| 43 | [`45714096`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/45714096a1eafc907caa168b6735371331c3c822) | fix(task): 区分重新排队的冲突与存储故障并防止绕过认领 |
| 44 | [`da05052d`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/da05052de4b2fa44b0d8f9d20ad340dacfeb1633) | fix(download): 拒绝负长度文件并保护已有下载目标 |
| 45 | [`1a2ca07b`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/1a2ca07b2b911248f664494eb0c89eb5ee773509) | fix(cli): 暂停取消和删除仅在任务表确认后返回成功 |
| 46 | [`533b825c`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/533b825c555ef754a5094a0cdbc7383cd64a72b0) | fix(cli): 挂载快照连续写入失败时仅报告一次错误类别 |
| 47 | [`0c7daabd`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/0c7daabd4917293499effff1f7d4b9563ebf780a) | fix(download): 只为获取直链的只读请求复用会话刷新策略 |
| 48 | [`5a1d1562`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/5a1d1562050fd1831ef37fa3aefd76bb54c3e1bb) | fix(cli): 单文件下载按实际排队与终态显示结果 |
| 49 | [`c78f17c5`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/c78f17c57c4c0073b86da016d3b7fbb79b79cd95) | fix(client): 在目录和搜索结果进入挂载与排队前拒绝负长度 [focused] |
| 50 | [`46e57375`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/46e573756ccfe1a2c4336f347bd361cfc59f8edf) | fix(service): 登录和恢复只返回本次激活的会话快照 |
| 51 | [`750a108d`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/750a108d54c4e00b9f5f7148f1f70bf0e0b7d3dd) | fix(gui): 处理迟到挂载的卸载错误并再次核对界面代际 |
| 52 | [`b271950e`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/b271950e197fe0249f592094030f1a2510f2a419) | style: 按托管 rustfmt 排版两处失败路径断言 |
| 53 | [`5b552cf7`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/5b552cf73ba389210da960a5ed06c6f3175a2fd6) | fix(session): 注销时条件清除最近账号并在后台保存 GUI 配置 |
| 54 | [`1d77cfc3`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/1d77cfc37dcf820fc65b34209ec7e50198b100bb) | docs(task): 同步前台任务租约和多实例恢复约定 |
| 55 | [`7976a952`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/7976a95256fcdd5dc1660de6d3948f37b5ce5e50) | fix(gui): 在关闭调度器前固定本窗口的作业并保留外部排队任务 |
| 56 | [`8e449ca1`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/8e449ca1ede5a3c07f2b41bd4e4850028196cc85) | test(gui): 用受控阻塞线程验证关窗同步刷新保留最后进度 |
| 57 | [`09843da3`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/09843da32b59a103369d75c84e84b00022831f27) | fix(cli): 仅接受属于当前注册实例的挂载快照 |
| 58 | [`06fec0c7`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/06fec0c7a75426ff7dc1fa732d1bf41c7d139c5e) | docs(transfer): 明确分片预算、来源稳定性、断点校验和直链更新 |
| 59 | [`87228404`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/8722840434dd761e9262a02fce90886cd632de28) | test(cli): 匿名并发登记报告区分配置与本地存储错误 |
| 60 | [`513d7187`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/513d71873ebc74c37c8efacc0bb4abcec70972a2) | docs(architecture): 对齐共享文件会话、窗口归属与原生 FUSE 验证边界 |
| 61 | [`29745cf1`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/29745cf1f045d381caa485a28402c6688c481be0) | docs(architecture): 记录完整基线、双写者仲裁和文件视图决策 |
| 62 | [`8247bfc9`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/8247bfc990e6b76cf9ad0953abe52b0f6051c771) | fix(store): 区分锁竞争与文件错误并保留待写变更 [focused] |
| 63 | [`c39fd05c`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/c39fd05c4bd95f749e09027da9696adaa2e31396) | test(gui): 以隔离窗口核对外部等待任务不因关窗暂停 |
| 64 | [`be097e43`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/be097e433e423b17f9e0a5b438cec874b28972c2) | perf(gui): 复用认领工作线程读取传输配置并报告回退原因 |
| 65 | [`49899e6f`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/49899e6ffd45d13d7228c48c3c1d4e1fc0fa08c2) | perf(gui): 批内顺序预估上传目录大小并在注销及关窗后停止扫描 |
| 66 | [`66f1aea9`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/66f1aea91a37fba78ed415dffbd4264555535e4c) | docs(ci): 归档双平台运行、原生 FUSE 内核证据及失败复查 |
| 67 | [`03a1650f`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/03a1650fcd0f2a718f9daaf714b7ecd847e5a03b) | docs(architecture): 对照重构后的依赖、静态指标与故障处理路径 |
| 68 | [`dc705751`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/dc705751497aa918ae0ee35073b1926412c01700) | docs(architecture): 明确资源所有者、传输一致性、使用上限和接口兼容 |
| 69 | [`5cd5aaa1`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/5cd5aaa1409ef4122bacc03219ec4dbc38ef5643) | docs(mount): 明确挂载代际、未来写回的一致性与失败恢复约束 |
| 70 | [`6f87d9b3`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/6f87d9b3eea92d83cc473e8d0ae49903318a611e) | docs(architecture): 校正平台回调寿命、读缓存失效与旧断点迁移成本 |
| 71 | [`cfc30c80`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/cfc30c80a223d19676f4b5b6c584129598b9a162) | fix(upload): 受检解析秒传标志并拒绝整数截断与小数 |
| 72 | [`1ada21dd`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/1ada21dd4c593ed251ae41a3a0d670bb4114d700) | test(gui): 等待注销事务退出后再断言沙箱清理成功 |
| 73 | [`69b5ddc8`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/69b5ddc857aeca9ce4dfaa4ac515dd2f5fd63479) | test(gui): 覆盖队列同步后关窗误暂停同编号外部新任务 |
| 74 | [`fa746ae1`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/fa746ae1675ab7a1226ae9650a4371a2ef6c7d37) | docs(testing): 定义完整矩阵的验收口径与回归证据索引 |
| 75 | [`1ba82e37`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/1ba82e37190b8045401e77b3bd3cc29b21ab04ca) | fix(download): 在同一文件句柄上检查新旧断点的链接数量 |
| 76 | [`a7ae7ff7`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/a7ae7ff715e0284f926a0221f843e07c73ee0142) | fix(task): 外部行替换时撤销旧队列的认领暂停与目录回填资格 |
| 77 | [`0a4da15e`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/0a4da15e92fe33bcbf4b5a721cc48fedf3c465f1) | fix(gui): 让排队和关窗只操作本次登记且未被替换的任务 |
| 78 | [`e3efdf26`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/e3efdf262851f2dc07963423d54b30b739f6806d) | fix(cli): 只读核实等待任务的磁盘修订后再确认离线重排 [focused] |
| 79 | [`95461ce2`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/95461ce2114056482f18ad5621a49744fb1045ba) | docs(architecture): 补记本地排队归属、秒传标记与双平台句柄检查 |
| 80 | [`eb6360c8`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/eb6360c8048c7f7292beb3ed08ce1de0f80c35e4) | docs(audit): 复算队列归属和跨平台硬链接保护后的源码指标 |
| 81 | [`40e97bc0`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/40e97bc02b67396290903039381263c03ff70b60) | docs(architecture): 逐项核对验收边界、保留风险和安全回退 |
| 82 | [`1dc5c063`](https://github.com/HELPMEEADICE/TianyiCloud-Rust/commit/1dc5c063050aea761af9114a763697e3bebb42a4) | docs(ci): 归档双平台注销清理失败、复核发现与修复位置 |
| 83 | 本清单 | docs(architecture): 登记阶段提交清单与交付验证入口 |
