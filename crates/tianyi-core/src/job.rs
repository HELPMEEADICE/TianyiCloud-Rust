//! 传输作业：GUI 与 CLI 共用的「一次上传 / 一次下载」执行体
//!
//! 抽出来的理由：GUI 的控制器里原本有一段 60 行的分支逻辑——按方向构造
//! DownloadOptions / UploadOptions，再分别处理「单文件上传 / 目录递归上传 / 下载」三种
//! 调用形状与它们各自的暂停/取消返回值。CLI 需要一模一样的行为（同样分片、同样秒传、
//! 同样 .part 断点续传语义），照抄一遍就会出现「命令行传的和图形端传的不一样」这种
//! 最难查的分叉。
//!
//! 这一层只负责「一次作业怎么跑」，不负责排队、不负责落盘任务表、不负责 UI 提示：
//! 那些是 [crate::task] 与各前端的事。

use crate::client::TianyiClient;
use crate::config::AppConfig;
use crate::error::Error;
use crate::ratelimit::RateLimiter;
use crate::task::{
    ControlState, Task, TaskDirection, TaskManager, TaskScope, TaskStatus, TransferControl,
};
use crate::transfer::{
    self, DownloadOptions, DownloadOutcome, ProgressCallback, UploadOptions, UploadOutcome,
};
use std::path::PathBuf;
use std::sync::Arc;

/// 一次作业的输入
#[derive(Debug, Clone)]
pub struct JobRequest {
    /// 上传还是下载
    pub direction: TaskDirection,
    /// 下载时为文件 id；上传时为父目录 id
    pub remote_id: String,
    /// 文件名（用于错误提示与下载命名）
    pub remote_name: String,
    /// 文件大小（0 表示未知）
    pub remote_size: u64,
    /// 本地路径：下载时为落盘目标文件，上传时为源文件/源目录
    pub local_path: PathBuf,
    /// 从已登记任务继承的账号、云空间和远端版本。
    pub scope: TaskScope,
}

impl JobRequest {
    /// 下载一个云端文件
    pub fn download(file_id: &str, file_name: &str, file_size: u64, dest: PathBuf) -> Self {
        JobRequest {
            direction: TaskDirection::Download,
            remote_id: file_id.to_string(),
            remote_name: file_name.to_string(),
            remote_size: file_size,
            local_path: dest,
            scope: TaskScope::default(),
        }
    }

    /// 上传一个本地路径到云端目录（目录会自动递归）
    pub fn upload(parent_folder_id: &str, local_path: PathBuf) -> Self {
        let name = local_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string());
        let size = std::fs::metadata(&local_path)
            .map(|m| if m.is_dir() { 0 } else { m.len() })
            .unwrap_or(0);
        JobRequest {
            direction: TaskDirection::Upload,
            remote_id: parent_folder_id.to_string(),
            remote_name: name,
            remote_size: size,
            local_path,
            scope: TaskScope::default(),
        }
    }
}

/// GUI 运行和 CLI 恢复均以已登记的任务为准，避免重读本地文件或错误切换云端 ID。
impl From<&Task> for JobRequest {
    fn from(task: &Task) -> Self {
        Self {
            direction: task.direction,
            remote_id: task.remote_folder_id.clone(),
            remote_name: task.file_name.clone(),
            remote_size: task.file_size,
            local_path: task.local_path.clone(),
            scope: task.scope.clone(),
        }
    }
}

/// 一次作业的运行参数（两端都由配置算出来，保证同一份配置得到同一套行为）
#[derive(Debug, Clone)]
pub struct JobOptions {
    pub download: DownloadOptions,
    pub upload: UploadOptions,
}

/// 由配置推导运行参数
///
/// rate 由调用方按「整个进程共享一个限速桶」的规则取好传进来（见
/// [crate::ratelimit::bucket_for]）：每个任务各造一个桶等于把用户设的额度复制 N 份。
pub fn options_for(cfg: &AppConfig, rate: Option<Arc<RateLimiter>>) -> JobOptions {
    JobOptions {
        download: DownloadOptions {
            thread_count: cfg.download_thread.max(1),
            resume: true,
            chunk_size: transfer::DEFAULT_CHUNK_SIZE,
            rate: rate.clone(),
        },
        upload: UploadOptions {
            overwrite: true,
            rapid_upload: cfg.rapid_upload,
            thread_count: cfg.upload_thread.max(1),
            part_size: 0,
            generate_torrent: cfg.generate_torrent,
            rate,
        },
    }
}

/// 作业结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome {
    /// 全部完成
    Completed,
    /// 用户暂停：下载的 .part 是合法前缀，上传会话已释放但可重来
    Paused,
    /// 用户取消
    Canceled,
    /// 失败（含网络、业务错误，文案直接可展示）
    Failed(String),
}

impl JobOutcome {
    pub fn status(&self) -> TaskStatus {
        match self {
            Self::Completed => TaskStatus::Completed,
            Self::Paused => TaskStatus::Paused,
            Self::Canceled => TaskStatus::Canceled,
            Self::Failed(_) => TaskStatus::Failed,
        }
    }

    /// 是否为「可恢复的中断」（暂停/取消），不是真正的失败
    pub fn is_interrupted(&self) -> bool {
        matches!(self, JobOutcome::Paused | JobOutcome::Canceled)
    }
}

/// 通过状态机在一次写盘中记录执行结果。返回 false 表示任务不存在或状态已改变，
/// 迟到的结果不得覆盖取消、删除或暂停后的任务。运行实例归属由调用方在调用前确认。
pub fn record_outcome(tasks: &TaskManager, id: u64, outcome: &JobOutcome) -> bool {
    tasks.transition_with(id, outcome.status(), |task| match outcome {
        JobOutcome::Completed => {
            task.progress = 100.0;
            task.bytes_done = task.file_size;
            task.error = None;
        }
        JobOutcome::Failed(message) => task.error = Some(message.clone()),
        JobOutcome::Paused | JobOutcome::Canceled => {}
    })
}

/// 执行一次作业
///
/// 入口处若控制句柄已是暂停/取消态，会立即返回对应结果（不打开文件、不联网）。
pub async fn run(
    client: &TianyiClient,
    req: &JobRequest,
    opts: &JobOptions,
    progress: ProgressCallback,
    control: &TransferControl,
) -> JobOutcome {
    match control.entry_state() {
        ControlState::Paused => return JobOutcome::Paused,
        ControlState::Canceled => return JobOutcome::Canceled,
        ControlState::Running => {}
    }
    let client = &client.clone_for_transfer();
    if let Err(e) = req.scope.check(client) {
        return from_error(&e);
    }
    let result = match req.direction {
        TaskDirection::Download => {
            let Ok(size) = i64::try_from(req.remote_size) else {
                return JobOutcome::Failed("下载文件大小超出范围".into());
            };
            let file = req.scope.download_file(&req.remote_id, size);
            transfer::download(
                client,
                &file,
                &req.local_path,
                &opts.download,
                progress,
                control,
            )
            .await
            .map(|outcome| match outcome {
                DownloadOutcome::Completed => JobOutcome::Completed,
                DownloadOutcome::Paused => JobOutcome::Paused,
                DownloadOutcome::Canceled => JobOutcome::Canceled,
            })
        }
        TaskDirection::Upload => match tokio::fs::metadata(&req.local_path).await {
            Ok(meta) if meta.is_dir() => transfer::upload_folder_recursive(
                client,
                &req.remote_id,
                &req.local_path,
                &opts.upload,
                progress,
                control,
            )
            .await
            .map(|_| JobOutcome::Completed),
            Ok(_) => transfer::upload(
                client,
                &req.remote_id,
                &req.local_path,
                &opts.upload,
                progress,
                control,
            )
            .await
            .map(|outcome| match outcome {
                UploadOutcome::Completed(_) => JobOutcome::Completed,
                UploadOutcome::Paused => JobOutcome::Paused,
                UploadOutcome::Canceled => JobOutcome::Canceled,
            }),
            Err(e) => Err(e.into()),
        },
    };
    result.unwrap_or_else(|e| from_error(&e))
}

fn from_error(e: &Error) -> JobOutcome {
    match e {
        Error::Paused => JobOutcome::Paused,
        Error::Canceled => JobOutcome::Canceled,
        other => JobOutcome::Failed(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;

    #[test]
    fn job_from_task_preserves_both_kinds_of_remote_id() {
        for direction in [TaskDirection::Download, TaskDirection::Upload] {
            let task = Task::pending(
                direction,
                "sample".into(),
                42,
                "local".into(),
                "cloud".into(),
            );
            let req = JobRequest::from(&task);
            assert_eq!(req.direction, task.direction);
            assert_eq!(req.remote_id, task.remote_folder_id);
            assert_eq!(req.remote_name, task.file_name);
            assert_eq!(req.remote_size, task.file_size);
            assert_eq!(req.local_path, task.local_path);
        }
    }

    #[tokio::test]
    async fn interrupted_folder_job_exits_without_creating_a_directory() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let mut client = TianyiClient::new(AppConfig::default(), Default::default());
        client.api_base = "http://127.0.0.1:1".into();
        let req = JobRequest::upload("0", dir.clone());
        let opts = options_for(&AppConfig::default(), None);
        let control = TransferControl::new();
        assert!(control.pause());
        let paused = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            run(
                &client,
                &req,
                &opts,
                Arc::new(|_| panic!("unexpected progress")),
                &control,
            ),
        )
        .await
        .unwrap();
        assert_eq!(paused, JobOutcome::Paused);
        assert!(control.cancel());
        assert_eq!(
            run(
                &client,
                &req,
                &opts,
                Arc::new(|_| panic!("unexpected progress")),
                &control
            )
            .await,
            JobOutcome::Canceled
        );
        std::fs::remove_dir(dir).unwrap();
    }

    #[tokio::test]
    async fn wrong_account_cannot_open_or_upload_a_bound_task() {
        let client = TianyiClient::new(AppConfig::default(), Default::default());
        client.set_account(|a| a.username = "original".into());
        let mut task = Task::pending(
            TaskDirection::Upload,
            "sample".into(),
            42,
            "missing-file".into(),
            "root".into(),
        );
        task.bind(&client).unwrap();
        client.set_account(|a| a.username = "other".into());
        let outcome = run(
            &client,
            &JobRequest::from(&task),
            &options_for(&AppConfig::default(), None),
            Arc::new(|_| panic!("unexpected progress")),
            &TransferControl::new(),
        )
        .await;
        assert_eq!(outcome, from_error(&task.check_scope(&client).unwrap_err()));
    }

    #[test]
    fn job_results_are_atomic_and_cannot_overwrite_terminal_tasks() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let path = dir.join("tasks.json");
        let tasks = TaskManager::new(Some(path.clone()));
        for outcome in [
            JobOutcome::Paused,
            JobOutcome::Canceled,
            JobOutcome::Completed,
            JobOutcome::Failed("reason".into()),
        ] {
            let task = Task::pending(
                TaskDirection::Download,
                "file".into(),
                123,
                "out".into(),
                "id".into(),
            );
            let id = tasks.enqueue(task).unwrap();
            assert!(tasks.transition(id, TaskStatus::Running));
            tasks.set_progress(id, 42, 123, 1_000);
            let before = tasks.persist_writes();
            assert!(record_outcome(&tasks, id, &outcome));
            assert_eq!(tasks.persist_writes(), before + 1);
            assert!(!record_outcome(
                &tasks,
                id,
                &JobOutcome::Failed("stale".into())
            ));
            assert_eq!(tasks.persist_writes(), before + 1);
            let task = TaskManager::new(Some(path.clone())).get(id).unwrap();
            assert_eq!(task.status, outcome.status());
            assert_eq!(task.speed, 0);
            if outcome == JobOutcome::Completed {
                assert_eq!(task.progress, 100.0);
                assert_eq!(task.bytes_done, 123);
            } else {
                assert_eq!(task.bytes_done, 42);
            }
            if let JobOutcome::Failed(msg) = outcome {
                assert_eq!(task.error, Some(msg));
            } else {
                assert_eq!(task.error, None);
            }
            tasks.remove(id);
            assert!(!record_outcome(&tasks, id, &JobOutcome::Completed));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn options_follow_config_and_keep_rate_optional() {
        let mut cfg = AppConfig::default_config();
        cfg.download_thread = 0; // 0 会被钳到 1，不能出现 0 路并发
        cfg.upload_thread = 8;
        cfg.rapid_upload = false;
        cfg.generate_torrent = true;
        let opts = options_for(&cfg, None);
        assert_eq!(opts.download.thread_count, 1);
        assert!(opts.download.resume, "下载永远允许断点续传");
        assert_eq!(opts.upload.thread_count, 8);
        assert!(!opts.upload.rapid_upload);
        assert!(opts.upload.generate_torrent);
        assert!(opts.download.rate.is_none());
        assert!(opts.upload.rate.is_none());
    }

    #[test]
    fn rate_bucket_is_shared_by_both_directions() {
        let cfg = AppConfig::default_config();
        let bucket = crate::ratelimit::bucket_for(1024 * 1024).expect("有限速时应造桶");
        let opts = options_for(&cfg, Some(bucket));
        let up = opts.upload.rate.clone().expect("上传应带桶");
        let down = opts.download.rate.clone().expect("下载应带桶");
        assert!(Arc::ptr_eq(&up, &down), "上传下载必须共用同一个桶");
    }

    #[test]
    fn interrupted_errors_map_to_paused_or_canceled() {
        assert_eq!(from_error(&Error::Paused), JobOutcome::Paused);
        assert_eq!(from_error(&Error::Canceled), JobOutcome::Canceled);
        assert!(matches!(
            from_error(&Error::Api("x".into())),
            JobOutcome::Failed(_)
        ));
        assert!(JobOutcome::Paused.is_interrupted());
        assert!(!JobOutcome::Completed.is_interrupted());
    }
}
