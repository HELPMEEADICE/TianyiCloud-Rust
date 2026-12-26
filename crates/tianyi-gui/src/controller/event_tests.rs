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
        ui.invoke_logout();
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
        let before = Arc::strong_count(c);
        c.spawn_background();
        assert_eq!(Arc::strong_count(c), before);
        c.begin_close();
        let writes = c.tasks.persist_writes();
        c.begin_close();
        assert!(c.transfer_permits.is_closed());
        assert_eq!(c.tasks.persist_writes(), writes);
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
        ui.invoke_logout();
        assert!(!c.current_client(&next));
    });
}
