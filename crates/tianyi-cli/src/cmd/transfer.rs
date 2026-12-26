//! 传输命令：upload / download / tasks / task
//!
//! 关于「后台任务」的诚实说明（也是本模块最重要的设计决定）：
//! 本项目**没有**常驻 worker 进程，也没有跨进程的传输守护进程。因此：
//! * --wait（默认）就是**前台**传输：进程活着 = 传输在跑，进程退出 = 传输停下；
//! * --no-wait 只把任务写进 tasks.json（状态 Pending），**不会**有任何进程去传它，
//!   必须再执行 task resume <id> 才会真的开始；
//! * 绝不在退出前声称「任务仍在后台运行」。
//!
//! 断点续传是真的：下载用 .part 前缀续传，上传靠本地文件重来；Ctrl+C 第一次暂停
//! （保住断点）第二次取消。

use crate::args::{DownloadArgs, TaskCmd, TasksArgs, UploadArgs};
use crate::cmd::Runner;
use crate::error::{CliError, CliResult, ErrorCode};
use crate::output::Output;
use crate::table;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tianyi_core::cloudpath::local_child;
use tianyi_core::file;
use tianyi_core::job::{self, JobOutcome, JobRequest};
use tianyi_core::task::{Task, TaskDirection, TaskLease, TaskStatus, TransferControl};
use tianyi_core::transfer::ProgressCallback;

/// 进度刷新间隔
const PROGRESS_TICK: Duration = Duration::from_millis(200);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 一次成功登记的回执。仅登记时没有执行结果，前台执行保留真实终态。
struct Submission {
    task_id: u64,
    size: u64,
    outcome: Option<JobOutcome>,
}

impl Submission {
    fn fields(&self) -> Value {
        json!({
            "task_id": self.task_id,
            "size": self.size,
            "status": self.outcome.as_ref().map_or("pending", outcome_status),
            "queued_only": self.outcome.is_none(),
        })
    }

    /// 上传和递归下载的失败详情都要包含已经处理的项目及失败项本身。
    fn append(self, items: &mut Vec<Value>, name: String, local: Option<&Path>) -> CliResult<()> {
        let mut row = self.fields();
        row["name"] = Value::String(name);
        if let Some(path) = local {
            row["local_path"] = Value::String(path.display().to_string());
        }
        items.push(row);
        if let Some(JobOutcome::Failed(msg)) = self.outcome {
            let mut details = json!({ "task_id": self.task_id });
            details["items"] = Value::Array(std::mem::take(items));
            return Err(CliError::new(ErrorCode::RemoteApi, msg).with_details(details));
        }
        Ok(())
    }

    /// 单文件下载使用扁平信封，失败也只报告任务号与目标路径。
    fn single_download(self, remote: &str, local: &Path) -> CliResult<Output> {
        let local = local.display().to_string();
        let label = match self.outcome {
            None => "下载已排队",
            Some(JobOutcome::Completed) => "下载完成",
            Some(JobOutcome::Paused) => "下载已暂停",
            Some(JobOutcome::Canceled) => "下载已取消",
            Some(JobOutcome::Failed(msg)) => {
                let details = json!({ "task_id": self.task_id, "local_path": local });
                return Err(CliError::new(ErrorCode::RemoteApi, msg).with_details(details));
            }
        };
        let size = file::format_size(self.size);
        let human = format!("{label}：{remote} → {local}（{size}）\n");
        let mut data = self.fields();
        data["direction"] = json!("download");
        data["remote"] = json!(remote);
        data["local_path"] = Value::String(local);
        Ok(Output::new(data, human))
    }
}

/// 下载先准备目标目录。--no-wait 和前台模式共用登记路径，只有后者启动执行实例。
async fn submit(r: &mut Runner, task: Task, no_wait: bool) -> CliResult<Submission> {
    if task.direction == TaskDirection::Download {
        let parent = task.local_path.parent();
        if let Some(parent) = parent.filter(|p| !p.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent).await?;
        }
    }
    let size = task.file_size;
    let task_id = add_task(r, task).await?;
    let outcome = if no_wait {
        None
    } else {
        Some(run_job(r, task_id).await?)
    };
    Ok(Submission {
        task_id,
        size,
        outcome,
    })
}

async fn transfer_config(r: &Runner) -> CliResult<tianyi_core::config::AppConfig> {
    let store = r.ctx.service.store().clone();
    let cfg = tokio::task::spawn_blocking(move || store.load_config())
        .await
        .map_err(|_| CliError::new(ErrorCode::Internal, "读取传输配置的工作线程异常退出"))??;
    Ok(cfg)
}

/// 上传
pub async fn upload(r: &mut Runner, args: UploadArgs) -> CliResult<Output> {
    let recursive = args.recursive;
    let no_wait = args.no_wait;
    // 尾部位置参数是否为云端目录需要检查本地路径是否存在。
    let (sources, dst) = tokio::task::spawn_blocking(move || args.split())
        .await
        .map_err(|_| CliError::new(ErrorCode::Internal, "解析上传路径的工作线程异常退出"))?;
    if sources.is_empty() {
        return Err(CliError::usage("至少需要一个本地文件或目录"));
    }
    let remote_dir = match dst {
        Some(d) => r.ctx.resolve_path(&d)?,
        None => r.ctx.cwd.clone(),
    };
    // 先解析目标目录：不存在就整体失败，不产生任何半途任务
    let folder_id = r.ctx.service.resolve_dir(&remote_dir).await?;
    let mut items = Vec::with_capacity(sources.len());
    for src in sources {
        let size = upload_size(&src, recursive).await?;
        let name = src
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let task = Task::pending(
            TaskDirection::Upload,
            name.clone(),
            size,
            src,
            folder_id.clone(),
        );
        submit(r, task, no_wait)
            .await?
            .append(&mut items, name, None)?;
    }
    let remote = remote_dir.display();
    let human = render_transfer_human("上传", &items, &remote);
    let mut data = json!({ "direction": "upload", "remote_dir": remote });
    data["items"] = Value::Array(items);
    Ok(Output::new(data, human))
}

async fn upload_size(src: &Path, recursive: bool) -> CliResult<u64> {
    let meta = tokio::fs::metadata(src).await.map_err(|e| {
        CliError::new(
            ErrorCode::NotFound,
            format!("本地路径不存在或不可读：{}（{e}）", src.display()),
        )
    })?;
    if !meta.is_dir() {
        return Ok(meta.len());
    }
    if !recursive {
        return Err(CliError::usage(format!(
            "{} 是目录，上传目录需要显式 --recursive",
            src.display()
        )));
    }
    let path = src.to_owned();
    tokio::task::spawn_blocking(move || tianyi_core::cloudpath::dir_size(&path))
        .await
        .map_err(|_| CliError::new(ErrorCode::Internal, "统计上传目录的工作线程异常退出"))
}

/// 下载
pub async fn download(r: &mut Runner, args: DownloadArgs) -> CliResult<Output> {
    let remote = r.ctx.resolve_path(&args.remote)?;
    let obj = r.ctx.service.resolve_object(&remote).await?;
    let remote = remote.display();
    let target = args.to.or(args.local);
    let default_dir = transfer_config(r).await?.download_dir;

    if !obj.is_dir {
        let local = match target {
            Some(p) => {
                let hint = p.to_string_lossy().ends_with(['/', '\\']);
                if hint || tokio::fs::metadata(&p).await.is_ok_and(|m| m.is_dir()) {
                    local_child(&p, &obj.name)
                } else {
                    p
                }
            }
            None => local_child(&default_dir, &obj.name),
        };
        let task = Task::pending_download(&obj, local.clone());
        return submit(r, task, args.no_wait)
            .await?
            .single_download(&remote, &local);
    }
    if !args.recursive {
        return Err(CliError::usage(format!(
            "{remote} 是目录，下载目录需要显式 --recursive"
        )));
    }
    let root = target.unwrap_or_else(|| local_child(&default_dir, &obj.name));
    let files = r.ctx.service.walk_files(&obj.id).await?;
    let mut items = Vec::with_capacity(files.len());
    for (rel, file_obj) in files {
        let local = join_rel(&root, &rel);
        let mut task = Task::pending_download(&file_obj, local.clone());
        task.file_name.clone_from(&rel);
        submit(r, task, args.no_wait)
            .await?
            .append(&mut items, rel, Some(&local))?;
    }
    let root = root.display().to_string();
    let human = if items.is_empty() {
        format!("目录为空，没有下载任何文件：{remote}\n")
    } else {
        render_transfer_human("下载", &items, &root)
    };
    let mut data = json!({ "direction": "download", "remote": remote, "local_root": root });
    data["items"] = Value::Array(items);
    Ok(Output::new(data, human))
}

#[test]
fn batch_output_preserves_queued_rows_and_partial_failure() {
    let mut items = Vec::new();
    let queued = Submission {
        task_id: 7,
        size: 3,
        outcome: None,
    };
    queued.append(&mut items, "项目 A".into(), None).unwrap();
    assert_eq!(
        items[0],
        json!({
            "name": "项目 A", "task_id": 7, "size": 3, "status": "pending", "queued_only": true,
        })
    );
    assert_eq!(
        render_transfer_human("上传", &items, "/"),
        "上传结束：成功 0 项，共 1 项（目标 /）\n注意：1 项只是登记为等待中，没有任何进程在传；用 task resume <id> 启动\n"
    );
    let failure = Submission {
        task_id: 8,
        size: 4,
        outcome: Some(JobOutcome::Failed("failed".into())),
    };
    let first = items[0].clone();
    let err = failure
        .append(&mut items, "文档/a".into(), Some(Path::new("out")))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RemoteApi);
    assert_eq!(
        err.details.unwrap(),
        json!({
            "task_id": 8,
            "items": [first, {
                "task_id": 8, "name": "文档/a", "size": 4, "local_path": "out",
                "status": "failed", "queued_only": false,
            }],
        })
    );
}

#[test]
fn single_download_keeps_its_flat_success_and_error_fields() {
    let submission = |outcome| Submission {
        task_id: 4,
        size: 16,
        outcome,
    };
    let render = |outcome| submission(outcome).single_download("/a", Path::new("out"));
    let out = render(Some(JobOutcome::Completed)).unwrap();
    assert_eq!(out.human, "下载完成：/a → out（16 B）\n");
    assert_eq!(
        out.data,
        json!({
            "direction": "download", "remote": "/a", "local_path": "out",
            "size": 16, "task_id": 4, "status": "completed", "queued_only": false,
        })
    );
    let queued = render(None).unwrap();
    assert_eq!(queued.data["status"], "pending");
    assert_eq!(queued.data["queued_only"], true);
    assert!(queued.human.starts_with("下载已排队"));
    for (outcome, label) in [
        (JobOutcome::Paused, "下载已暂停"),
        (JobOutcome::Canceled, "下载已取消"),
    ] {
        assert!(render(Some(outcome)).unwrap().human.starts_with(label));
    }
    let err = render(Some(JobOutcome::Failed("failed".into()))).unwrap_err();
    assert_eq!(err.code, ErrorCode::RemoteApi);
    let details = json!({ "task_id": 4, "local_path": "out" });
    assert_eq!(err.details.unwrap(), details);
}

fn render_transfer_human(verb: &str, items: &[Value], target: &str) -> String {
    let ok = items.iter().filter(|v| v["status"] == "completed").count();
    let queued = items
        .iter()
        .filter(|v| v["queued_only"].as_bool() == Some(true))
        .count();
    let mut out = format!(
        "{verb}结束：成功 {ok} 项，共 {} 项（目标 {}）\n",
        items.len(),
        target
    );
    if queued > 0 {
        out.push_str(&format!(
            "注意：{queued} 项只是登记为等待中，没有任何进程在传；用 task resume <id> 启动\n"
        ));
    }
    out
}

/// 把相对路径拼到本地根目录（逐段消毒，杜绝路径穿越）
fn join_rel(root: &Path, rel: &str) -> PathBuf {
    let mut out = root.to_path_buf();
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        out = local_child(&out, seg);
    }
    out
}

/// 登记一条任务
async fn add_task(r: &Runner, mut task: Task) -> CliResult<u64> {
    if let Some(client) = r.ctx.service.client() {
        task.bind(&client)?;
    }
    let tasks = Arc::clone(&r.tasks);
    let id = tokio::task::spawn_blocking(move || tasks.enqueue(task))
        .await
        .map_err(|_| CliError::new(ErrorCode::Internal, "登记任务的工作线程异常退出"))??;
    Ok(id)
}

fn outcome_status(outcome: &JobOutcome) -> &'static str {
    outcome.status().as_key()
}

/// 超时会直接丢弃命令 future。作用域结束时摘掉中断句柄，未收尾的任务保留断点。
struct RunningJob<'a> {
    runner: &'a Runner,
    id: u64,
    _lease: TaskLease,
    control: TransferControl,
    finished: bool,
}

impl<'a> RunningJob<'a> {
    fn start(runner: &'a Runner, id: u64) -> CliResult<Self> {
        let lease = runner.tasks.try_start(id).map_err(task_change_error)?;
        let control = TransferControl::for_foreground();
        runner.hub.attach(&control);
        Ok(Self {
            runner,
            id,
            _lease: lease,
            control,
            finished: false,
        })
    }

    fn finish(&mut self, outcome: &JobOutcome) {
        job::record_outcome(&self.runner.tasks, self.id, outcome);
        self.finished = true;
    }
}

impl Drop for RunningJob<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.control.suspend();
            self.finish(&JobOutcome::Paused);
        }
        self.runner.hub.detach();
        self.runner.ctx.printer.progress_done();
    }
}

/// 真正跑一次传输，并把结果写回任务表
async fn run_job(r: &mut Runner, task_id: u64) -> CliResult<JobOutcome> {
    let client = r.ctx.service.require_client()?;
    let cfg = transfer_config(r).await?;
    let rate = tianyi_core::ratelimit::bucket_for(cfg.speed_limit);
    let opts = job::options_for(&cfg, rate);

    let mut active = RunningJob::start(r, task_id)?;
    let task = get_task(r, task_id)?;
    let total = task.file_size;
    let req = JobRequest::from(&task);
    let done = Arc::new(AtomicU64::new(0));
    let progress: ProgressCallback = {
        let tasks = Arc::clone(&r.tasks);
        let done = Arc::clone(&done);
        Arc::new(move |n: u64| {
            done.store(n, Ordering::Relaxed);
            tasks.set_progress(task_id, n, total, now_ms());
        })
    };

    let printer = &r.ctx.printer;
    let is_upload = req.direction == TaskDirection::Upload;
    let label = format!(
        "{} {}",
        if is_upload { "上传" } else { "下载" },
        req.remote_name
    );
    // 与传输共用一个 future。取消和超时都会同步释放计时器。
    let outcome = {
        let run = job::run(&client, &req, &opts, progress, &active.control);
        tokio::pin!(run);
        let mut last = 0;
        loop {
            tokio::select! {
                outcome=&mut run => break outcome,
                _=tokio::time::sleep(PROGRESS_TICK)=>{
                    let now=done.load(Ordering::Relaxed);
                    let speed=now.saturating_sub(last).saturating_mul(5);
                    last=now;
                    let pct=(u128::from(now.min(total))*100).checked_div(u128::from(total)).unwrap_or(0);
                    printer.progress(&format!(
                        "{label}  {pct}%  {}/{}  {}/s",
                        file::format_size(now),file::format_size(total),file::format_speed(speed)
                    ));
                }
            }
        }
    };
    let interrupts = r.hub.hits();
    active.finish(&outcome);
    drop(active);
    if interrupts > 0 && matches!(outcome, JobOutcome::Paused) {
        printer.diag(&format!(
            "任务 {task_id} 已暂停：断点已保留，用 task resume {task_id} 继续"
        ));
    }

    Ok(outcome)
}

/// tasks
pub fn tasks(r: &mut Runner, args: TasksArgs) -> CliResult<Output> {
    let filter = args.filter.to_ascii_lowercase();
    if !matches!(
        filter.as_str(),
        "all" | "active" | "running" | "done" | "completed" | "failed" | "error"
    ) {
        return Err(CliError::usage(format!(
            "--filter 只接受 all|active|done|failed，收到 {}",
            args.filter
        )));
    }
    let mut all = r.tasks.list();
    all.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
    let filtered = table::filter_tasks(&all, &filter);
    let limit = args.limit.unwrap_or(200).max(1);
    let shown: Vec<tianyi_core::task::Task> =
        filtered.iter().take(limit).map(|t| (*t).clone()).collect();
    let items: Vec<Value> = shown.iter().map(table::task_value).collect();
    let active = all
        .iter()
        .filter(|t| {
            matches!(
                t.status,
                TaskStatus::Pending | TaskStatus::Running | TaskStatus::Paused
            )
        })
        .count();
    let data = json!({
        "items": items,
        "counts": {
            "all": all.len(),
            "active": active,
            "finished": all.len() - active,
            "matched": filtered.len(),
            "returned": items.len(),
        },
        "tasks_file": r.tasks_path().display().to_string(),
    });
    let human = table::render_tasks(&shown);
    Ok(Output::new(data, human))
}

/// task 子命令
pub async fn task(r: &mut Runner, cmd: TaskCmd) -> CliResult<Output> {
    match cmd {
        TaskCmd::Info { id } => task_info(r, id),
        TaskCmd::Pause { id } => task_pause(r, id),
        TaskCmd::Resume { id, no_wait } => task_resume(r, id, no_wait).await,
        TaskCmd::Cancel { id } => task_cancel(r, id),
        TaskCmd::Remove { id } => task_remove(r, id),
    }
}

fn get_task(r: &Runner, id: u64) -> CliResult<tianyi_core::task::Task> {
    r.tasks
        .get(id)
        .ok_or_else(|| CliError::new(ErrorCode::NotFound, format!("任务 {id} 不存在")))
}

fn task_change_error(error: tianyi_core::Error) -> CliError {
    match error {
        tianyi_core::Error::InvalidRequest(message) => CliError::new(ErrorCode::Conflict, message),
        other => other.into(),
    }
}

fn task_info(r: &mut Runner, id: u64) -> CliResult<Output> {
    let t = get_task(r, id)?;
    let data = table::task_value(&t);
    let human = table::render_tasks(std::slice::from_ref(&t));
    Ok(Output::new(data, human))
}

fn task_pause(r: &mut Runner, id: u64) -> CliResult<Output> {
    let t = get_task(r, id)?;
    if !t.status.can_pause() {
        return Err(CliError::new(
            ErrorCode::Conflict,
            format!("任务 {} 当前状态是 {}，无法暂停", id, t.status.as_key()),
        ));
    }
    r.tasks
        .try_transition(id, TaskStatus::Paused)
        .map_err(task_change_error)?;
    let after = get_task(r, id)?;
    Ok(Output::new(
        table::task_value(&after),
        format!("任务 {id} 已标记为暂停（若任务在另一个进程里传输，只有该进程能真正停下来）\n"),
    ))
}

async fn task_resume(r: &mut Runner, id: u64, no_wait: bool) -> CliResult<Output> {
    let t = get_task(r, id)?;
    if t.status == TaskStatus::Running {
        return Err(CliError::new(
            ErrorCode::Conflict,
            format!("任务 {id} 正在另一个进程里传输，请先在那里暂停"),
        ));
    }
    // --no-wait 登记的 Pending 尚未运行，不需要先人为暂停。
    if t.status != TaskStatus::Pending && !t.status.can_resume() {
        return Err(CliError::new(
            ErrorCode::Conflict,
            format!("任务 {} 当前状态是 {}，无法继续", id, t.status.as_key()),
        ));
    }
    // 无归属的旧任务可继续离线登记，已绑定的任务必须先验证账号和空间。
    if let Some(client) = r.ctx.service.client() {
        t.check_scope(&client)?;
    } else if !no_wait || t.scope.is_bound() {
        return Err(CliError::new(
            ErrorCode::AuthRequired,
            "尚未登录，请先执行 login",
        ));
    }
    if t.status == TaskStatus::Paused {
        r.tasks.try_requeue(id).map_err(task_change_error)?;
    } else if no_wait {
        // REPL 可跨多个命令保留本地表，不能用旧快照确认另一进程已删除的行。
        r.tasks.confirm_pending(id).map_err(task_change_error)?;
    }
    if no_wait {
        let after = get_task(r, id)?;
        return Ok(Output::new(
            table::task_value(&after),
            format!("任务 {id} 已重新排队（Pending）；不带 --no-wait 的 task resume {id} 才会真的传输\n"),
        ));
    }
    let outcome = run_job(r, id).await?;
    let after = get_task(r, id)?;
    if let JobOutcome::Failed(msg) = outcome {
        return Err(CliError::new(ErrorCode::RemoteApi, msg).with_details(json!({ "task_id": id })));
    }
    Ok(Output::new(
        table::task_value(&after),
        format!("任务 {id} 结束：{}\n", outcome_status(&outcome)),
    ))
}

fn task_cancel(r: &mut Runner, id: u64) -> CliResult<Output> {
    let t = get_task(r, id)?;
    if !t.status.can_cancel() {
        return Err(CliError::new(
            ErrorCode::Conflict,
            format!(
                "任务 {} 当前状态是 {}，无法取消（终态任务可以用 task remove 清理）",
                id,
                t.status.as_key()
            ),
        ));
    }
    r.tasks
        .try_transition(id, TaskStatus::Canceled)
        .map_err(task_change_error)?;
    let after = get_task(r, id)?;
    Ok(Output::new(
        table::task_value(&after),
        format!("任务 {id} 已取消\n"),
    ))
}

fn task_remove(r: &mut Runner, id: u64) -> CliResult<Output> {
    let t = get_task(r, id)?;
    if matches!(t.status, TaskStatus::Pending | TaskStatus::Running) {
        return Err(CliError::new(
            ErrorCode::Conflict,
            format!("任务 {id} 还在进行中，请先 pause 或 cancel 再移除"),
        ));
    }
    r.tasks.try_remove(id).map_err(task_change_error)?;
    Ok(Output::new(
        json!({ "removed": id }),
        format!("任务 {id} 已从任务表移除\n"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_rel_sanitizes_every_segment() {
        let root = Path::new("/tmp/dest");
        let p = join_rel(root, "a/../../etc/passwd");
        assert!(p.starts_with(root), "不能逃出目标目录：{}", p.display());
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        assert!(!name.contains('/') && !name.contains('\\'));
    }

    #[test]
    fn join_rel_keeps_chinese_and_spaces() {
        let p = join_rel(Path::new("/tmp/d"), "文档/我的 报告.pdf");
        assert_eq!(p, PathBuf::from("/tmp/d/文档/我的 报告.pdf"));
    }

    #[test]
    fn outcome_status_strings_are_stable() {
        assert_eq!(outcome_status(&JobOutcome::Completed), "completed");
        assert_eq!(outcome_status(&JobOutcome::Paused), "paused");
        assert_eq!(outcome_status(&JobOutcome::Canceled), "canceled");
        assert_eq!(outcome_status(&JobOutcome::Failed("x".into())), "failed");
    }

    #[tokio::test]
    async fn timeout_drop_preserves_resume_state_and_detaches_control() {
        let r = Runner::new(
            crate::context::Context::for_test(false, true),
            crate::interrupt::InterruptHub::new(),
        );
        let task = Task::pending(
            TaskDirection::Upload,
            "test".into(),
            100,
            "test".into(),
            "root".into(),
        );
        let id = add_task(&r, task).await.unwrap();
        let control = {
            let active = RunningJob::start(&r, id).unwrap();
            assert!(r.tasks.is_running_here(id));
            r.tasks.set_progress(id, 23, 100, 1000);
            active.control.clone()
        };
        let row = r.tasks.get(id).unwrap();
        assert!(!r.tasks.is_running_here(id));
        assert_eq!(row.status, TaskStatus::Paused);
        assert_eq!(row.bytes_done, 23);
        assert_eq!(row.speed, 0);
        assert_eq!(r.hub.hits(), 0);
        r.hub.on_interrupt();
        r.hub.on_interrupt();
        assert!(!control.is_canceled());
    }
}
