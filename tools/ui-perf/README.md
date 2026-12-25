# Windows GUI 离线性能对照

工作区根目录运行。依赖项目 Rust 工具链、Python 3.10 以上及 `psutil`。本机对照使用 Windows x64 GNU。每个版本在独立目录存放探针与 CSV，重复使用输出目录时同名轮次会覆盖，请为每次正式对照选用新目录。

```powershell
git worktree add --detach target/baseline-8c303cc 8c303cc
python tools/ui-perf/measure.py --source target/baseline-8c303cc --output target/perf/base
python tools/ui-perf/measure.py --output target/perf/new
python tools/ui-perf/measure.py --skip-build --output target/perf/base --cases native
python tools/ui-perf/measure.py --skip-build --output target/perf/new --cases native
python tools/ui-perf/summarize.py target/perf/base target/perf/new
```

`--build-only` 只生成探针。修改源码后需重新编译。默认三轮，每轮每项单独启动进程。原版和新版的探针必须使用同一版脚本。

对于耗时较短的场景，可在两版构建后用以下命令做五轮配对复测。每项运行两次，每轮交换两版先后顺序。数据写在各自的探针旁，会覆盖所选场景对应的旧轮次。

```powershell
python tools/ui-perf/measure.py --skip-build --compare-with target/perf/base --output target/perf/new --cases list1000 list10000 preview32 preview256 download1 download3 --rounds 5
```

## 场景

- `native` 打开一个非激活、置底的 Winit 真实窗口，按实际系统缩放显示 1180 × 760 逻辑像素的工作区。使用 Slint 默认渲染器。记录窗口尺寸、缩放与可用的首帧耗时。窗口运行时不需要输入，请勿手动关闭。该项需显式指定。
- `idle` 在 1180 × 760 的 Slint 软件渲染器中走同一套空闲流程。模拟登录并载入 1,000 项，静置 60 秒，依次进入传输、直链、设置、挂载、个人云，每页停留 280 ms，共三轮，再静置 60 秒，最后退出登录 2 秒。可用 `--idle` 进行短时调试。
- `list1000` 和 `list10000` 分别装入相应行数，选行并绘制 100 次，扩选、排序，切换到 200 行后恢复大目录，观察 2 秒，然后退出登录。切换数据集模拟展示搜索结果的工作量，未请求云端搜索接口。
- `preview32` 和 `preview256` 用本机回环 HTTP 服务测试 32 和 256 MiB 首次预览下载。每次使用独立目录，检查落盘长度，省略启动外部程序。
- `download1` 和 `download3` 使用相同的本机 Range 服务，每个任务传输 128 MiB，采用核心下载器的默认分片及并发配置。同步更新任务进度、选行及绘制。吞吐按全部文件的总量和总墙钟时间计算，包含启动与完成检测。结果受磁盘、系统缓存与调度影响，不能外推公网带宽。

## 计量与隔离

`measure.py` 将工作区的清单与 crates 复制到临时目录，仅在临时副本中增加测试入口、调整私有函数可见性并改用隔离配置。不会在生产应用中加入开关或测试账号。探针走实际 Slint 组件、控制器和传输实现。用 Release 配置统一关闭 LTO、设 16 个代码生成单元以缩短复测编译时间，交付版按仓库原有 Release 配置构建。

Python 父进程托管文件服务，采样只计子进程。每次采样后等待 5 ms，实际间隔见 CSV 中的秒数。private、working_set 数值单位为字节。事件行标记阶段边界，time 耗时单位为微秒。短于采样间隔的尖峰可能漏记。

汇总使用每轮空闲阶段最后 10 秒的中位数。大目录和退出登录取对应阶段最后 1 秒。峰值取场景开始至注销之前或场景结束时的最大值，增量减去开始前 200 ms 的中位数。每轮选行耗时按最近秩计算 P95，首轮切页与后两轮切页分别取中位数。最后按场景汇总各轮中位数及范围。软件渲染器的选行与切页耗时截至返回绘制调用，原生窗口切页耗时截至渲染器发出首帧完成通知，均不含完整过渡动画。
