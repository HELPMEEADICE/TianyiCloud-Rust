//! 真实进程退出后的锁释放与恢复。双方只读写本次测试创建的空目录。

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use tianyi_core::task::{Task, TaskDirection, TaskManager, TaskStatus};

#[test]
fn leased_task_recovers_after_worker_exit() {
    const CHILD: &str = "TIANYI_TEST_LEASE_DIR";
    const INTERRUPTED: i32 = 73;
    if let Some(name) = std::env::var_os(CHILD) {
        let dir = std::env::current_dir().unwrap();
        assert_eq!(dir.file_name(), Some(name.as_os_str()));
        assert!(name.to_string_lossy().starts_with("tianyi-lease-"));
        let tasks = TaskManager::new(Some(dir.join("tasks.json")));
        let _run = tasks.try_start(1).unwrap();
        tasks.set_progress(1, 42, 100, 1_000);
        assert!(tasks.flush_progress());

        // 明确告知父进程已持有租约。EOF 为父进程完成检查的信号。
        println!("\nLEASED");
        std::io::stdout().flush().unwrap();
        assert_eq!(std::io::stdin().read(&mut [0]).unwrap(), 0);
        // 跳过所有 Rust 析构，验证操作系统释放锁。父进程要求精确的退出码。
        std::process::exit(INTERRUPTED);
    }

    let name = format!("tianyi-lease-{}", uuid::Uuid::new_v4());
    let dir = std::env::temp_dir().join(&name);
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("tasks.json");
    let owner = TaskManager::new(Some(path.clone()));
    let task = Task::pending(
        TaskDirection::Upload,
        "fixture".into(),
        100,
        "fixture".into(),
        "root".into(),
    );
    assert_eq!(owner.enqueue(task).unwrap(), 1);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "leased_task_recovers_after_worker_exit",
            "--nocapture",
        ])
        .env(CHILD, name)
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(output.any(|line| line.unwrap() == "LEASED"));
    let peer = TaskManager::new(Some(path.clone()));
    assert_eq!(peer.get(1).unwrap().status, TaskStatus::Running);
    assert!(owner.try_start(1).is_err());
    assert!(!peer.transition(1, TaskStatus::Canceled));

    drop(child.stdin.take());
    assert_eq!(child.wait().unwrap().code(), Some(INTERRUPTED));
    let recovered = TaskManager::new(Some(path));
    let row = recovered.get(1).unwrap();
    assert_eq!(row.status, TaskStatus::Paused);
    assert_eq!(row.bytes_done, 42);
    assert!(recovered.requeue(1));
    let next = recovered.try_start(1).unwrap();
    assert!(recovered.transition(1, TaskStatus::Completed));
    drop(next);
    std::fs::remove_dir_all(dir).unwrap();
}
