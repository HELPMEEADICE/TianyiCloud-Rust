# Headless CLI 使用说明

天翼云盘客户端除了 Slint 桌面界面，还提供一套**完全不依赖图形环境**的命令行接口，面向：

* Linux 服务器 / SSH 终端（无 DISPLAY、无 Wayland、无桌面会话）；
* Docker 容器与最小化镜像；
* 自动化脚本（shell / Python / 任意语言）；
* AI Agent（Codex、Claude Code、OpenCode 等）：用稳定的 JSON 协议驱动，不依赖交互。

设计上有两条硬约束，贯穿全文：

1. **GUI 与 CLI 共用同一套业务实现**——会话、路径解析、文件操作、上传下载全部在
   `tianyi-core` 里，两边只是不同的「壳」。因此同一个账号、同一份配置、同一个
   `tasks.json` 在两个前端之间完全互通。
2. **不伪造能力**——没有常驻守护进程，就没有「后台传输」。CLI 的传输是前台传输，
   进程活着才在传；这一点在 [传输与任务](#传输与任务) 里逐条说明。

---

## 1. 构建

项目拆成四个 crate：

| crate | 作用 | 依赖图形库 |
| --- | --- | --- |
| `tianyi-core` | 协议、会话、路径、传输、任务表（共享） | 否 |
| `tianyi-cli` | 命令行实现（clap / rustyline / rpassword） | 否 |
| `tianyi-gui` | Slint 桌面界面 + 控制器 | 是 |
| `tianyi-app` | 启动器：先决定模式，再转交 | 否 |

```bash
# 默认构建：GUI + CLI（桌面用户拿到的是同一个可执行文件）
cargo build --release -p tianyi-app

# 纯 CLI / Headless 构建：依赖树里没有 slint、winit、rfd、arboard
cargo build --release -p tianyi-app --no-default-features --features cli

# 纯 GUI 构建（不需要 CLI）
cargo build --release -p tianyi-app --no-default-features --features gui
```

想自己确认「纯 CLI 构建真的没有图形依赖」：

```bash
cargo tree -p tianyi-app --no-default-features --features cli | grep -E 'slint|winit|arboard|rfd' || echo "没有图形依赖"
```

ARM64 Linux（在 x86 主机上交叉编译，或直接在 arm64 机器上构建）：

```bash
rustup target add aarch64-unknown-linux-gnu
cargo build --release -p tianyi-app --no-default-features --features cli \
    --target aarch64-unknown-linux-gnu
```

纯 CLI 产物只依赖系统 libc 与 OpenSSL 无关的 rustls，可直接放进 `scratch` / `alpine`
这类最小镜像（glibc 版放进 `debian:stable-slim` 即可）。

---

## 2. 运行模式

启动器只做一件事：**在加载任何图形后端之前**决定这次是 GUI 还是 CLI。

| 调用方式 | 行为 |
| --- | --- |
| `tianyi-app` | 打开图形界面（与历史版本完全一致） |
| `tianyi-app -c` + stdin 是终端 | 进入交互式 Shell（REPL） |
| `tianyi-app -c` + stdin 不是终端 | 直接报用法错误并退出（**不会**挂住等输入） |
| `tianyi-app -c <子命令>` | 执行一次，输出结果，退出 |
| `tianyi-app -c --json <子命令>` | 同上，但 stdout 只有一条 JSON |
| `tianyi-app -c --jsonl` | NDJSON 会话：一行请求一行响应 |
| `tianyi-app <子命令>` | 省略 `-c` 也按 CLI 处理（已知子命令名） |
| `tianyi-app --help` / `--version` | 命令行帮助 / 版本 |

判定依据是**明确的 CLI 信号**：`-c` / `--cli`、CLI 专有全局参数、或已知子命令名。
其它未知参数一律维持 GUI（macOS 从 Finder 启动残留的 `-psn_...` 不会被误当成 CLI）。

纯 CLI 构建（`--no-default-features --features cli`）不带 `-c` 启动时：

```text
本构建没有编译图形界面（缺少 gui feature）。
这个可执行文件只提供命令行，请加 -c 使用，例如：
  tianyi-app -c status
```
退出码 2（参数错误）。它**不会**崩溃，也不会假装成功。

---

## 3. 全局参数

| 参数 | 说明 |
| --- | --- |
| `-c, --cli` | 进入命令行模式（其余参数都在这个模式下解释） |
| `--json` | 输出 JSON 信封（stdout 只有结果） |
| `--jsonl, --ndjson` | NDJSON 事件流模式；与 `--json` 互斥 |
| `--non-interactive` | 禁止一切人工输入；需要确认的操作必须显式 `--yes` |
| `-y, --yes` | 对破坏性操作直接确认 |
| `--timeout <SECS>` | 单条命令的总超时（秒） |
| `--config-dir <DIR>` | 使用指定配置目录（默认与 GUI 同一个） |
| `--account <USER>` | 本次调用使用哪个已保存账号 |
| `--space <personal\|family>` | 本次调用使用哪个云空间 |
| `-q, --quiet` | 不打印进度与诊断（stderr 静默） |

---

## 4. 命令参考

### 4.1 账号

```bash
tianyi-app -c login                        # 交互式密码登录（密码不回显）
tianyi-app -c login password --username USER --password-stdin
tianyi-app -c login qr                     # 终端里画二维码，用天翼云盘 App 扫码
tianyi-app -c login qr --qr-file q.svg     # 同时把二维码写成矢量图
tianyi-app -c logout                       # 只是退出当前会话，已保存账号仍可切回
tianyi-app -c account list
tianyi-app -c account use 13800138000
tianyi-app -c account current
tianyi-app -c status
```

密码来源（四选一，**都不经过 argv**）：

| 参数 | 说明 |
| --- | --- |
| （不给） | stdin 是终端时隐藏回显输入；非终端环境直接报错 |
| `--password-stdin` | 从 stdin 读第一行 |
| `--password-file <PATH>` | 从文件读（去掉行尾换行，其余原样） |
| `--password-fd <N>` | 从已打开的文件描述符读（仅 Unix） |

验证码：第一次登录若命中风控，会返回 `CAPTCHA_REQUIRED`，同时把图片**原样落盘**：

```bash
tianyi-app -c --json login password --username USER --password-stdin
# stdout:
# {"success":false,"data":null,"error":{"code":"CAPTCHA_REQUIRED", "message":"...",
#  "retryable":true,"details":{"captcha_path":"/home/u/.config/tianyi-cloud-rust/captcha-1234.png",
#  "hint":"查看图片后，用 --captcha <code> 重新执行 login"}}}

# 看图，然后把验证码一起传回去
tianyi-app -c login password --username USER --password-stdin \
    --captcha ABCD --captcha-out /tmp/captcha.png
```

二维码：终端里用半块字符绘制（等宽字体即可扫），stdout 只留结果。
`--qr-file` 按扩展名决定格式（`.svg` 矢量图 / 其它为文本画法）。

登录态持久化在 `accounts.json`（与 GUI 同一份）。进程退出后再执行命令**不需要重新登录**；
会话 key 失效时会自动用 refresh token 续期，并把新 token 回写账号表。

### 4.2 文件

```bash
tianyi-app -c ls /                       # 列根目录
tianyi-app -c ls /Documents --long       # 带大小与修改时间
tianyi-app -c ls /Documents --all        # 不分页，列全部
tianyi-app -c ls /Documents --page 2 --limit 50
tianyi-app -c info /Documents/file.zip
tianyi-app -c search "报告"

tianyi-app -c mkdir /Documents/NewFolder
tianyi-app -c rename /old.txt new.txt
tianyi-app -c mv /file.txt /Documents/
tianyi-app -c cp /file.txt /Backup/
tianyi-app -c rm /file.txt --yes
tianyi-app -c rm /Folder --recursive --yes

tianyi-app -c link /Documents/file.zip     # 下载直链
tianyi-app -c quota                        # 容量
tianyi-app -c space                        # 显示当前空间
tianyi-app -c space family                 # 切到家庭云
```

路径规则：

* 以 `/` 开头是绝对路径，否则相对**当前工作目录**（一次性命令的当前目录是根目录，
  REPL 里是 `cd` 之后的位置）；
* `.` 忽略、`..` 折叠到上一级，**越过根目录直接报错**（而不是静默停在根目录——
  否则 `rm ../../x` 会变成 `rm /x`）；
* 文件名里的空格、中文、emoji、全角标点都原样保留，含空格的路径加引号即可。

安全约定：

* `rm` 先把**所有**路径解析成对象，任何一个解析失败就整体放弃，一个字节都不删；
* 删除目录必须显式 `--recursive`；
* 非交互环境（或 `--non-interactive`）必须显式 `--yes`，否则报 `USAGE` 并以 2 退出；
* 回答 `n` 视为取消，退出码 7（`CANCELED`）。

家庭云：`space family` 之后，服务端不支持的接口会明确报 `UNSUPPORTED` 并提示切回个人云，
**不会**静默改到别的空间上执行。

### 4.3 上传 / 下载

```bash
tianyi-app -c upload ./test.zip /                  # 目标目录在第 2 个位置参数
tianyi-app -c upload ./folder /Backup --recursive
tianyi-app -c upload ./a.zip --to /Backup          # 显式写目标目录

tianyi-app -c download /test.zip ./                # 落到 ./test.zip
tianyi-app -c download /test.zip --to ./backup/    # 落到 ./backup/test.zip
tianyi-app -c download /Documents ./backup --recursive
```

`upload` 的位置参数规则（可预测、无歧义）：给了 `--to` 就全部按源处理；否则**至少两个位置
参数且最后一个以 `/` 开头、本地磁盘上又不存在同路径**时，最后一个当目标目录；其余情况全部
按源处理，目标目录用当前目录。

`download` 的本地目标可以是目录（自动拼上云端文件名，文件名字符会被消毒）；不给则用配置里的
下载目录。目录下载必须显式 `--recursive`。

### 4.4 任务

```bash
tianyi-app -c tasks                       # 全部任务
tianyi-app -c tasks --filter active
tianyi-app -c task info 12
tianyi-app -c task pause 12
tianyi-app -c task resume 12              # 在前台启动等待中或已暂停的任务
tianyi-app -c task resume 12 --no-wait    # 只排队，已有等待中任务保持原状态
tianyi-app -c task cancel 12
tianyi-app -c task remove 12
```

### 4.5 挂载（只读网络驱动器）

把云盘挂成操作系统的原生文件系统——**只读**，且**绝不把文件内容写到本地磁盘**
（没有 .part、没有临时目录、没有内容缓存；读取是严格按需的 Range 请求）。

```bash
# Windows：挂成 Z: 盘（省略挂载点时自动挑一个空闲盘符）
tianyi-app -c mount Z: --read-only --no-disk-cache

# Linux：挂成目录
tianyi-app -c mount ~/TianyiCloud --read-only --no-disk-cache

# 家庭云 + 指定账号 + 自定义 UNC 前缀（\\Server\Share）
tianyi-app -c mount --space family --account 13800138000 --unc-prefix '\TianyiCloud\Family'

# 前台阻塞中：另开一个终端看状态 / 卸载
tianyi-app -c mounts
tianyi-app -c --json mounts
tianyi-app -c unmount Z:
```

`mount` 是**前台阻塞**的：进程活着 = 挂载在；进程退出 = 挂载没了。`--read-only` 与
`--no-disk-cache` 是「显式声明」而不是开关（当前实现恒为只读、恒不落盘），留着它们是为了
让脚本能自证意图。

挂载成功后 stderr 打印挂载点、UNC 路径、只读状态、零磁盘缓存状态、空间、账号，Windows 上
还打印 `GetDriveTypeW` 的实测值：

```
已挂载：Z:
  UNC 路径   ：\\TianyiCloud-13800138000\Personal
  只读       ：是
  零磁盘缓存 ：是
  空间       ：personal
  账号       ：13800138000
  后端       ：winfsp
  驱动器类型 ：4（DRIVE_REMOTE）
  进程       ：12345（前台运行）
卸载：tianyi-app -c unmount Z:（或 Ctrl+C）
```

实测值不是 `DRIVE_REMOTE(4)` 时会直接给出警告——它没被识别成网络驱动器这件事必须
让用户当场知道，而不是等他去资源管理器里发现少一块盘。

* 同一个 UNC 前缀（默认按账号生成）在同一台机器上只能被一个卷占用。**上次崩溃遗留的卷**
  会让新的挂载失败在 `NTSTATUS 0x80070050`（ERROR_FILE_EXISTS）上——这时换一个盘符，或用
  `--unc-prefix` 指定一个唯一前缀。CLI 会把这个 NTSTATUS 翻成一句可操作的提示。

**跨进程卸载**：`mount` 是前台阻塞的，所以 `unmount` 不是「发个信号」，而是通过配置目录
里的几个文件与挂载进程通信，并且**等目标进程真的退出**才算成功：

| 文件 | 作用 |
| --- | --- |
| `<配置目录>/mounts.json` | 注册表：每条 `{mount_point, unc, space, account, pid, started_at_unix}` |
| `<配置目录>/mounts/<key>.stop` | 控制文件：出现即表示「请卸载」，挂载进程每 300ms 看一次 |
| `<配置目录>/mounts/<key>.status.json` | 状态快照：挂载进程约每 2 秒写一次读写统计 |

* `unmount` 写控制文件后轮询目标 PID，超过等待上限（默认 15 秒，`--wait` 可调）就报
  **卸载失败**，绝不「写完文件就说成功」；
* 目标 PID 已经不在了 → 清理注册表项并报**「没有在挂载」**（独立退出码 12，与卸载失败分开）；
* `mount --parent-pid <PID>`：父进程消失时自动卸载并退出（给「调用者没了就该收摊」的场景用）。

`mounts --json` 的输出是稳定的：每个元素就是一份挂载状态，再加 `pid` 与 `alive`：

```json
{
  "success": true,
  "data": {
    "mounts": [
      {
        "mounted": true, "mount_point": "Z:",
        "unc_path": "\\\\TianyiCloud-xxx\\Personal", "label": "天翼云盘",
        "space": "personal", "username": "xxx",
        "read_only": true, "zero_disk_cache": true, "backend": "winfsp",
        "started_at_unix": 1700000000,
        "bytes_total": 1048576, "requests": 32, "errors": 0,
        "bytes_per_sec": 524288.0, "cached_dirs": 4, "memory_budget": 16777216,
        "last_error": null,
        "pid": 12345, "alive": true
      }
    ],
    "count": 1,
    "stale_removed": [],
    "registry_file": "C:\\Users\\me\\AppData\\Roaming\\tianyi-cloud-rust\\mounts.json",
    "backend_available": true,
    "backend_error": null
  },
  "error": null
}
```

统计是**挂载进程内存里**的计数器，跨进程只能靠快照，所以读到的是「最多 2 秒前」的真实数字。
进程消失后记录被标记为 `alive:false` 并在下一次 `mounts` 时清掉：宁可显式清理，也不长期
显示一个已经死掉的挂载。

---

## 5. JSON 输出协议

`--json` 模式下 stdout **只有一条** JSON，日志、进度、诊断全部走 stderr。

成功：

```json
{
  "success": true,
  "data": { "authenticated": true },
  "error": null
}
```

失败：

```json
{
  "success": false,
  "data": null,
  "error": {
    "code": "AUTH_EXPIRED",
    "message": "Authentication expired",
    "retryable": true
  }
}
```

顶层永远是这三个键：`success` / `data` / `error`。带额外上下文时在 `error` 里多一个
`details` 对象（例如验证码路径、已删除项清单），没有就不出现。

### 5.1 错误码

| code | 含义 | 退出码 | 可重试 |
| --- | --- | --- | --- |
| `USAGE` | 参数错误 / 未知命令 / 缺值 / 非交互缺 `--yes` | 2 | 否 |
| `CONFIG` | 配置不可用或无法解析 | 6 | 否 |
| `AUTH_REQUIRED` | 尚未登录 | 3 | 否 |
| `AUTH_EXPIRED` | 登录态失效（刷新后可能恢复） | 3 | 是 |
| `LOGIN_FAILED` | 账号密码错误 / 二维码过期 | 3 | 否 |
| `CAPTCHA_REQUIRED` | 需要验证码 | 3 | 是 |
| `NETWORK` | 连接失败 / 超时 / 5xx / 429 | 4 | 是 |
| `REMOTE_API` | 天翼云返回业务错误 | 5 | 否 |
| `NOT_FOUND` | 路径 / 账号 / 任务不存在 | 8 | 否 |
| `CONFLICT` | 状态冲突（任务状态不允许该操作） | 5 | 是 |
| `PERMISSION_DENIED` | 401 / 403 | 5 | 否 |
| `LOCAL_IO` | 本地读写失败 | 6 | 否 |
| `BUSY` | 预留给「传输状态被另一进程占用」 | 9 | 是 |
| `CANCELED` | 被 Ctrl+C 中断 / 用户取消 | 7 | 否 |
| `TIMEOUT` | 超过 `--timeout` | 4 | 是 |
| `UNSUPPORTED` | 当前空间或本构建不支持 | 2 | 否 |
| `MOUNT_UNAVAILABLE` | 挂载环境不可用（Windows 缺 WinFsp / Linux 缺 /dev/fuse） | 10 | 否 |
| `MOUNT_FAILED` | 挂载或卸载执行失败（盘符被占、建卷失败、卸载超时） | 11 | 否 |
| `NOT_MOUNTED` | 目标本来就没有挂载（卸载时的「无事可做」） | 12 | 否 |
| `INTERNAL` | 其它（含内部 bug） | 1 | 否 |

同一任务已由其他实例执行或修订号发生冲突时，任务命令返回 `CONFLICT`（退出码 5）。任务表写锁超时或文件读写失败时返回 `LOCAL_IO`（退出码 6）。`BUSY` 仍为保留错误码。

### 5.2 数据字段约定

* 大小：一律**整数字节**（`size`、`total`、`used`、`free`）；
* 时间：`modified` / `created` 是 ISO-8601（`2024-05-06T07:08:09`，秒级、不带时区——
  天翼云返回的就是服务器本地时间，这里不臆造偏移量），原始字符串另存 `*_raw`；
  任务时间戳 `created_at` 是带 `Z` 的 UTC（本地生成，可以确定时区）；
* 百分比：一律**千分比整数**（`progress_permille`、`used_permille`），不出现浮点数，
  因此永远不会有 `NaN` / `Infinity`；
* 目录项的 `type` 是 `dir` 或 `file`；目录的 `md5` 是 `null`，不是空串；
* 不输出任何 token / session key / 密码。

### 5.3 分页

列表类命令默认每页 200 条，`--page N` / `--limit N` 控制，`--all` 取全部：

```json
{
  "path": "/Documents",
  "folder_id": "-11",
  "space": "personal",
  "items": [ { "id": "123", "name": "a.zip", "type": "file", "size": 2048,
               "modified": "2024-05-06T07:08:09", "modified_raw": "2024-05-06 07:08:09",
               "created": "2024-05-01T00:00:00", "created_raw": "2024-05-01 00:00:00",
               "md5": "9f2c...", "parent_id": "-11" } ],
  "pagination": { "page": 1, "limit": 200, "total": 1, "returned": 1, "has_more": false }
}
```

---

## 6. NDJSON 会话协议（长连接 / Agent）

`tianyi-app -c --jsonl` 从 stdin 逐行读请求，逐条写响应到 stdout。

请求（三选一）：

```json
{"id": 1, "command": "ls / --long"}
{"id": 2, "argv": ["status"]}
{"id": 3, "cmd": ["account", "list"]}
```

也接受纯文本行（等价于 REPL 里敲的一行，`id` 记 0）。

响应：**一条请求恰好一条响应**，`id` 原样回填：

```json
{"success":true,"data":{...},"error":null,"id":1}
{"success":false,"data":null,"error":{"code":"NOT_FOUND","message":"...","retryable":false},"id":2}
```

消息边界与注意事项：

* 一条响应严格一行（内部不含换行），可以用任何行分隔的读取器解析；
* `event` 类型的中间消息目前**不产生**：传输进度不会污染协议（进度只在人类模式下写 stderr）；
  因此「一行请求 ↔ 一行响应」始终成立；
* 会话内 `cd` / `pwd` 会改变后续请求的当前目录（与 REPL 一致）；
* 收到 `exit` / `quit` 或 stdin EOF 时结束，退出码 0。

---

## 7. 交互式 Shell

`tianyi-app -c` 且 stdin 是终端时进入 REPL：

```text
TianyiCloud-Rust CLI 0.1.0
输入 help 查看命令，exit 退出。
tianyi> status
tianyi> ls /
tianyi:/Documents> cd /Documents
tianyi:/Documents> ls
tianyi:/Documents> download example.zip ./
tianyi:/Documents> exit
```

* 提示符显示当前云端目录；`cd ` 会真的去列一次目录，不存在就当场报错，不会把工作目录
  改到一个坏路径上；
* 命令与一次性模式**完全同构**（同一套 clap 解析），`--json` 也可以照用；
* 支持历史（`~/.config/tianyi-cloud-rust/cli-history.txt`，最多 2000 行）与命令名补全。登录命令和凭据参数会从保存、加载和显示的历史中过滤。
* `Ctrl+C` 中断当前操作（第一次请求暂停传输，暂停生效前再按一次可取消），`Ctrl+D` 正常退出；
* `help` / `history` / `clear` / `pwd` / `cd` / `exit` / `quit` 是会话内命令。

---

## 8. 传输与任务

### 8.1 前台执行与登记任务

CLI 没有常驻传输进程。任务登记成功后，可用 `tasks` 查询编号和状态。

| 命令 | 行为 |
| --- | --- |
| `upload` / `download` | 默认登记并在当前进程中传输，进程退出即停止 |
| `upload` / `download` 加 `--no-wait` | 完成路径解析、必要的目录准备和任务登记，返回 `pending`，不传输文件内容 |
| `task resume <id>` | 直接启动 `pending`，或将 `paused` 重新排队后启动。需要登录 |
| `task resume <id> --no-wait` | 将 `paused` 改回 `pending`。已在等待的任务保持原状态，不启动传输 |

已绑定的任务即使只重新排队也要使用原账号和空间。旧任务和离线登记的未绑定任务可在未登录时重新排队，实际启动前请确认当前账号、空间以及本地路径。

### 8.2 断点续传与中断

* 下载前缀保存在目标目录中的 `.tianyi-<摘要>.part`，恢复时区分完整文件名、账号、空间、远端 ID 和可用的版本。遇到旧版前缀时，客户端会先核对远端内容。挂载的读路径不使用这些文件。
* CLI 重新启动上传时会从本地文件重新计算摘要并初始化，无法保证跨进程复用已上传的分片。
* 第一次按 `Ctrl+C` 请求**暂停**并保留断点。传输确认暂停前再按一次可取消。确认后不会再把暂停改为取消。
* `--timeout` 超时返回退出码 4。前台作业退出时尝试记录暂停并释放执行锁。若写盘失败，下次打开任务表时会检查是否仍有实例持锁。

### 8.3 任务表与跨进程一致性

同一配置目录下的 GUI 和 CLI 共用 `tasks.json`。任务数组仍可读入旧记录。可选的 `scope` 保存归属摘要和可用的下载版本，`revision` 标识磁盘行的修订。CLI 对外的任务 JSON 不包含修订号。

* 登记、修改和删除时先取得 `tasks.json.lock`，在锁内重读最新任务表，按行核对修订号并原子替换文件。其他进程已修改或删除的行以磁盘为准。遇到冲突后请重新查询任务，核对编号、名称和状态再操作。
* 开始传输前取得 `tasks.json.run-<id>.lock` 的独占锁并写入 `Running`。新版客户端持有该锁期间，其他实例不能认领或改写同一任务，但仍能操作其他任务。GUI 暂停一个仍存活的作业时会保留执行锁。
* 进程意外退出后，操作系统释放执行锁。下次打开任务表时，失去执行锁的 `Running` 任务恢复为 `Paused`。目录里仍有空锁文件不代表任务正在执行，无需手动删除。
* CLI 显式暂停、取消、移除或重排时，若存储失败会报告错误，不会延后执行该命令。传输过程中的进度写盘失败会保留待写变更，进程退出前仍未写入的进度可能丢失。

以上互斥要求两个前端都遵守租约和修订号约定，并使用支持文件锁的存储。旧版本不会检查执行锁，重写数组时可能丢失新增字段。回退版本前，请停止传输、退出所有实例并备份配置目录。

---

## 9. 与 GUI 共存

* 配置目录、`config.json`、`accounts.json`、`tasks.json` 完全共用；
* 配置写入改成**读-改-写**（持锁重读后再改单个字段），所以 GUI 改主题、CLI 改
  `last_account` 不会互相覆盖；
* 账号表同理：命令行刷新 token 后回写，GUI 那边的会话仍然能用；
* 控制正在传输的任务，请使用持有执行锁的前端。其他前端只能查看其已写入的状态（见 8.3）。

---

## 10. 典型场景

### 10.1 SSH / 无桌面的 Linux 服务器

```bash
# 一次性装好
cargo build --release -p tianyi-app --no-default-features --features cli
install -m755 target/release/tianyi-app /usr/local/bin/

# 登录（二维码在终端里画出来，手机扫）
tianyi-app -c login qr

# 日常
tianyi-app -c ls /Backup --long
tianyi-app -c upload ./nightly.tar.gz /Backup --yes
tianyi-app -c quota
```

### 10.2 Docker

```dockerfile
FROM rust:1-slim AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p tianyi-app --no-default-features --features cli

FROM debian:stable-slim
COPY --from=build /src/target/release/tianyi-app /usr/local/bin/tianyi-app
# 配置目录挂在卷上，登录态才能持久化
ENV XDG_CONFIG_HOME=/data
VOLUME ["/data"]
ENTRYPOINT ["tianyi-app"]
CMD ["-c", "status"]
```

```bash
docker run --rm -it -v "$PWD/data:/data" \
    -e XDG_CONFIG_HOME=/data tianyi-cli -c login qr
docker run --rm -v "$PWD/data:/data" -e XDG_CONFIG_HOME=/data \
    -v "$PWD/upload:/upload" tianyi-cli -c upload /upload/a.zip /Backup --yes
```

### 10.3 AI Agent / 脚本调用

```bash
# 1) 探测登录状态
state=$(tianyi-app -c --json --non-interactive status)
echo "$state" | jq -r '.data.authenticated'

# 2) 列目录并取第一个文件 id
tianyi-app -c --json --non-interactive ls /Documents --limit 10 \
  | jq -r '.data.items[] | select(.type=="file") | .id'

# 3) 下载
tianyi-app -c --json --non-interactive download /Documents/a.zip ./out/ --to ./out/
```

Python：

```python
import json, subprocess

def run(*args):
    p = subprocess.run(["tianyi-app", "-c", "--json", "--non-interactive", *args],
                       capture_output=True, text=True, timeout=600)
    payload = json.loads(p.stdout)          # stdout 永远是合法 JSON
    if not payload["success"]:
        err = payload["error"]
        raise RuntimeError(f"{err['code']}: {err['message']} (retryable={err['retryable']})")
    return payload["data"]

print(run("status"))
for item in run("ls", "/", "--all")["items"]:
    print(item["type"], item["size"], item["name"])
```

常驻会话（一次进程，多次请求）：

```python
import json, subprocess
p = subprocess.Popen(["tianyi-app", "-c", "--jsonl"],
                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
def call(i, command):
    p.stdin.write(json.dumps({"id": i, "command": command}) + "\n"); p.stdin.flush()
    while True:
        line = json.loads(p.stdout.readline())
        if line.get("id") == i:
            return line
print(call(1, "status"))
print(call(2, "ls /"))
p.stdin.write('{"id":3,"command":"exit"}\n'); p.stdin.flush()
```

---

## 11. 已知限制

1. **没有后台守护进程**：`--no-wait` 只是登记任务，不会自己跑（见 8.1）。
2. `task pause` 或 `task cancel` 不能中断另一进程，也不会直接删除已有断点。请在实际传输的 GUI 或 CLI 中操作。
3. 任务执行锁按配置目录和任务编号区分。重复登记同一路径会产生不同的任务编号，仍须避免重复提交同一文件（见 8.3）。
4. **家庭云**只开放个人云支持的那部分接口，其余操作明确报 `UNSUPPORTED`。
5. **JSON 模式下 NDJSON 不产出进度事件**：只保证「一行请求一行响应」。
6. GUI 的实时进度推送依赖进程内的定时器；CLI 不依赖它，进度直接写 stderr。
7. **挂载点形态受平台限制**：Windows 只能挂盘符（WinFsp 不支持挂到目录，A:/B:/C: 是保留
   盘符），Linux 只能挂绝对路径目录；挂载是**只读**的，写操作一律被拒绝。
8. **挂载的读写统计跨进程是快照**：`mounts` 读到的是最多 2 秒前的数字（见 4.5）；
   挂载进程被强杀时注册表会留下一条记录，下一次 `mounts` / `unmount` 会按 PID 判死并自动回收。

---

## 12. 测试与 CI

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

# 纯 CLI 构建必须能过（无图形依赖）
cargo check -p tianyi-app --no-default-features --features cli --locked
cargo build -p tianyi-app --no-default-features --features cli --locked
```

命令行的端到端测试在 `crates/tianyi-app/tests/cli_e2e.rs`：直接驱动真实二进制，每个用例
都在自己的临时 `XDG_CONFIG_HOME` 里跑，并清掉 `DISPLAY` / `WAYLAND_DISPLAY`，
覆盖退出码、stdout 纯净度、无 TTY 不挂住、JSON 协议形状、凭据不泄露。

CI（`.github/workflows/ci.yml`）里额外有：

* `cli-headless` 作业：`--no-default-features --features cli` 的 x86_64 与 aarch64 编译；
* `cli-e2e` 作业：在**不装任何 GUI 系统库**的 runner 上跑 CLI 集成测试；
* Release 流程额外产出 CLI-only 产物（见 `.github/workflows/build.yml`）。
