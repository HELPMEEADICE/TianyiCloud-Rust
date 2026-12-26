//! 通过真实 Slint 事件入口检查控制器。在临时配置目录运行，不连接云盘。
use super::*;
use crate::ui_tests::boot;
use slint::Model;

fn with_window(test: impl FnOnce(&MainWindow, &Arc<Controller>)) {
    let root = std::env::temp_dir().join(format!("tianyi-gui-events-{}", uuid::Uuid::new_v4()));
    let ui = boot((1180., 760.));
    let runtime = crate::backend::runtime().unwrap();
    let c = Controller::with_store(
        ui.as_weak(),
        runtime.handle().clone(),
        ConfigStore::open_at(root.clone()).unwrap(),
    );
    test(&ui, &c);
    ui.hide().unwrap();
    drop(ui);
    drop(c);
    // 注销后的配置事务在阻塞池中完成，释放沙箱前必须等它结束。
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn file_events_preserve_selection_until_logout_and_cancel_pending_delete() {
    with_window(|ui, c| {
        ui.set_logged_in(true);
        c.install_rows(
            vec![FileObject {
                id: "doc".into(),
                name: "report.pdf".into(),
                ..Default::default()
            }],
            false,
        );
        ui.invoke_select_item("doc".into(), false, false);
        ui.invoke_rename_selected();
        assert_eq!(ui.get_renaming_id(), "doc");
        ui.invoke_rename_cancelled("doc".into());
        assert!(ui.get_renaming_id().is_empty());
        ui.invoke_delete_selected();
        assert!(ui.get_dialog_open());
        assert!(ui.get_dialog_danger());
        assert!(lock_or_recover(&c.pending_confirm).is_some());
        ui.invoke_dialog_cancel();
        assert!(!ui.get_dialog_open());
        assert!(lock_or_recover(&c.pending_confirm).is_none());
        assert_eq!(ui.get_selected_count(), 1);
        assert!(ui.get_file_list().row_data(0).unwrap().selected);
        ui.invoke_delete_selected();
        assert!(ui.get_dialog_open());
        ui.invoke_logout();
        assert!(!ui.get_dialog_open());
        assert!(lock_or_recover(&c.pending_confirm).is_none());
        assert!(!ui.get_logged_in());
        assert_eq!(ui.get_selected_count(), 0);
        assert_eq!(ui.get_file_list().row_count(), 0);
    });
}

#[test]
fn login_validation_does_not_start_a_request_or_discard_saved_settings() {
    with_window(|ui, c| {
        c.store
            .update_config(|cfg| cfg.last_account = "offline".into())
            .unwrap();
        ui.invoke_login_request(" ".into(), "".into(), "".into(), false);
        assert!(!ui.get_login_loading());
        assert!(!ui.get_login_error().is_empty());
        ui.invoke_quick_login("unknown".into());
        assert!(!ui.get_logged_in());
        assert!(!ui.get_login_error().is_empty());
        ui.invoke_thread_count_changed(-10, 90);
        ui.invoke_speed_limit_changed(1);
        let cfg = c.store.load_config().unwrap();
        assert_eq!(cfg.last_account, "offline");
        assert_eq!(cfg.download_thread, 1);
        assert_eq!(cfg.upload_thread, 8);
        assert_eq!(cfg.speed_limit, 1024 * 1024);
        assert_eq!(ui.get_download_thread_count(), 1);
        assert_eq!(ui.get_upload_thread_count(), 8);
        assert_eq!(ui.get_speed_limit_index(), 1);
    });
}

#[test]
fn keepalive_does_not_retain_the_controller_and_close_is_idempotent() {
    with_window(|_, c| {
        use tianyi_core::task::{Task, TaskDirection, TaskStatus};

        let outside = c
            .tasks
            .enqueue(Task::pending(
                TaskDirection::Upload,
                "external".into(),
                42,
                "external".into(),
                "root".into(),
            ))
            .unwrap();
        let before = Arc::strong_count(c);
        c.spawn_background();
        assert_eq!(Arc::strong_count(c), before);
        c.begin_close();
        let writes = c.tasks.persist_writes();
        c.begin_close();
        assert!(c.transfer_permits.is_closed());
        assert_eq!(c.tasks.get(outside).unwrap().status, TaskStatus::Pending);
        assert_eq!(c.tasks.persist_writes(), writes);
    });
}

#[test]
fn closing_a_stale_queue_does_not_pause_an_external_replacement() {
    use tianyi_core::task::{Task, TaskDirection, TaskStatus};

    with_window(|_, c| {
        let make = |name: &str| {
            Task::pending(
                TaskDirection::Upload,
                name.into(),
                42,
                name.into(),
                "root".into(),
            )
        };
        let id = c.tasks.enqueue(make("before")).unwrap();
        lock_or_recover(&c.controls).insert(id, TransferControl::new());
        let peer = TaskManager::new(c.store.tasks_path());
        peer.try_transition(id, TaskStatus::Paused).unwrap();
        peer.try_remove(id).unwrap();
        let fresh = TaskManager::new(c.store.tasks_path());
        assert_eq!(fresh.enqueue(make("after")).unwrap(), id);
        assert!(c.tasks.flush_progress());
        assert_eq!(c.tasks.get(id).unwrap().file_name, "after");

        c.begin_close();
        let disk = TaskManager::new(c.store.tasks_path());
        let replacement = disk.get(id).unwrap();
        assert_eq!(replacement.file_name, "after");
        assert_eq!(replacement.status, TaskStatus::Pending);
    });
}

#[test]
fn captured_views_survive_space_changes_and_reject_late_callbacks_after_logout() {
    use tianyi_core::{AccountConfig, Space};
    with_window(|ui, c| {
        let client = TianyiClient::new(AppConfig::default_config(), AccountConfig::default());
        let personal = c.install_space(&client, Space::Personal);
        let family = c.install_space(&personal, Space::Family);
        assert!(!personal.is_family());
        assert!(family.is_family());
        assert!(!c.current_client(&personal));
        assert!(c.current_client(&family));
        let next = c.install_space(&family, Space::Personal);
        assert!(!c.current_client(&personal));
        assert!(!c.current_client(&family));
        assert!(c.current_client(&next));
        c.finish_file_change(Arc::clone(&next), |_, ui| {
            ui.set_status_text("new view".into())
        });
        c.finish_file_change(personal, |_, ui| ui.set_status_text("old view".into()));
        assert_eq!(ui.get_status_text(), "new view");
        ui.invoke_logout();
        assert!(!c.current_client(&next));
    });
}

#[test]
fn restart_rejects_other_accounts_and_spaces_before_changing_the_queue() {
    use tianyi_core::task::{Task, TaskDirection, TaskStatus};
    use tianyi_core::{AccountConfig, Space};

    with_window(|_, c| {
        let account = |name: &str| {
            TianyiClient::new(
                AppConfig::default_config(),
                AccountConfig {
                    username: name.into(),
                    ..Default::default()
                },
            )
        };
        let original = account("offline");
        let mut task = Task::pending(
            TaskDirection::Upload,
            "sample.txt".into(),
            100,
            PathBuf::from("sample.txt"),
            "remote".into(),
        );
        task.bind(&original).unwrap();
        let paused = c.tasks.enqueue(task.clone()).unwrap();
        let failed = c.tasks.enqueue(task).unwrap();
        assert!(c.tasks.transition(paused, TaskStatus::Paused));
        assert!(c.tasks.transition(failed, TaskStatus::Running));
        assert!(c.tasks.transition(failed, TaskStatus::Failed));
        let writes = c.tasks.persist_writes();
        for (client, space) in [
            (&account("other"), Space::Personal),
            (&original, Space::Family),
        ] {
            c.install_space(client, space);
            c.resume_task(paused);
            c.retry_task(failed);
            assert_eq!(c.tasks.get(paused).unwrap().status, TaskStatus::Paused);
            assert_eq!(c.tasks.get(failed).unwrap().status, TaskStatus::Failed);
            assert_eq!(c.tasks.persist_writes(), writes);
            assert!(lock_or_recover(&c.controls).is_empty());
        }
        let permits = c
            .transfer_permits
            .try_acquire_many(MAX_CONCURRENT_TRANSFERS as u32)
            .unwrap();
        c.install_space(&original, Space::Personal);
        c.resume_task(paused);
        c.retry_task(failed);
        assert_eq!(c.tasks.get(paused).unwrap().status, TaskStatus::Pending);
        assert_eq!(c.tasks.get(failed).unwrap().status, TaskStatus::Pending);
        assert_eq!(lock_or_recover(&c.controls).len(), 2);
        c.pause_task(paused);
        assert_eq!(c.tasks.get(paused).unwrap().status, TaskStatus::Paused);
        c.resume_task(paused);
        assert_eq!(c.tasks.get(paused).unwrap().status, TaskStatus::Pending);
        assert!(!c.tasks.is_running_here(paused));
        c.begin_close();
        drop(permits);
    });
}

#[test]
fn stale_worker_cannot_clear_a_retry_and_logout_pauses_the_active_task() {
    use tianyi_core::task::{Task, TaskDirection, TaskStatus};
    with_window(|_, c| {
        let id = c
            .tasks
            .enqueue(Task::pending(
                TaskDirection::Upload,
                "sample.txt".into(),
                100,
                PathBuf::from("sample.txt"),
                "remote".into(),
            ))
            .unwrap();
        assert!(c.tasks.transition(id, TaskStatus::Running));
        let first = TransferControl::new();
        let retry = TransferControl::new();
        lock_or_recover(&c.controls).insert(id, retry.clone());
        lock_or_recover(&c.rate_samples).insert(id, (72, 400));
        c.progress_callback(id, 100, first.clone())(99);
        assert_eq!(c.tasks.get(id).unwrap().bytes_done, 0);
        assert!(!c.release_transfer(id, &first));
        assert!(lock_or_recover(&c.controls)
            .get(&id)
            .unwrap()
            .same_transfer(&retry));
        assert_eq!(lock_or_recover(&c.rate_samples).get(&id), Some(&(72, 400)));
        c.logout();
        assert!(lock_or_recover(&c.controls).is_empty());
        assert!(lock_or_recover(&c.rate_samples).is_empty());
        assert_eq!(c.tasks.get(id).unwrap().status, TaskStatus::Paused);
        assert!(!c.release_transfer(id, &retry));
        assert_eq!(retry.state(), tianyi_core::task::ControlState::Paused);
    });
}
