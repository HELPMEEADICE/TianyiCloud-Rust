//! Slint 回调只在构造窗口时绑定一次。窗口持有回调，控制器反向持有弱引用。
//! 每个回调注册时捕获一个 Arc，仅在派发后台任务时再复制。
use super::dnd::MovedFile;
use super::*;
use crate::app::DragOutApi;

impl Controller {
    pub(super) fn bind_ui(self: &Arc<Self>) {
        let c = Arc::clone(self);
        self.set_ui_state(move |ui| {
            c.bind_login(ui);
            c.bind_files(ui);
            c.bind_transfers(ui);
            c.bind_links(ui);
            c.bind_settings(ui);
            c.bind_drag(ui);
            c.bind_mount(ui);
            c.bind_close(ui);
        });
    }

    fn bind_login(self: &Arc<Self>, ui: &MainWindow) {
        let c = Arc::clone(self);
        ui.on_login_request(move |user, pass, captcha, save| {
            c.handle_login(user.as_str(), pass.as_str(), captcha.as_str(), save)
        });
        let c = Arc::clone(self);
        ui.on_qr_refresh(move || c.handle_qr_login());
        let c = Arc::clone(self);
        ui.on_switch_mode(move |qr| c.handle_switch_mode(qr));
        let c = Arc::clone(self);
        ui.on_quick_login(move |name| c.handle_quick_login(name.as_str()));
        let c = Arc::clone(self);
        ui.on_logout(move || c.logout());
    }

    fn bind_files(self: &Arc<Self>, ui: &MainWindow) {
        let c = Arc::clone(self);
        ui.on_open_item(move |id, name, is_dir| {
            c.handle_open_item(id.as_str(), name.as_str(), is_dir)
        });
        let c = Arc::clone(self);
        ui.on_open_selected(move || c.open_selected());
        let c = Arc::clone(self);
        ui.on_select_item(move |id, ctrl, shift| c.handle_select_item(id.as_str(), ctrl, shift));
        let c = Arc::clone(self);
        ui.on_select_all(move || c.select_all_items());
        let c = Arc::clone(self);
        ui.on_move_selection(move |delta, extend| c.handle_move_selection(delta, extend));
        let c = Arc::clone(self);
        ui.on_clear_selection(move || c.set_selection(Vec::new()));
        let c = Arc::clone(self);
        ui.on_sort_changed(move |key| c.sort_changed(key));

        // ---------------- 确认对话框 ----------------
        let c = Arc::clone(self);
        ui.on_dialog_confirm(move || c.dialog_confirm());
        let c = Arc::clone(self);
        ui.on_dialog_cancel(move || c.dialog_cancel());
        let c = Arc::clone(self);
        ui.on_context_requested(move |id, name, is_dir, x, y| {
            c.handle_context(id.as_str(), name.as_str(), is_dir, x, y)
        });
        let c = Arc::clone(self);
        ui.on_refresh_files(move || c.refresh_files());
        let c = Arc::clone(self);
        ui.on_cancel_loading(move || c.cancel_loading());
        let c = Arc::clone(self);
        ui.on_navigate_up(move || c.navigate_up());
        let c = Arc::clone(self);
        ui.on_navigate_crumb(move |idx| c.navigate_crumb(idx.max(0) as usize));
        let c = Arc::clone(self);
        ui.on_switch_space(move |space| c.switch_space(space.as_str()));
        let c = Arc::clone(self);
        ui.on_upload_files(move || c.upload_files());
        let c = Arc::clone(self);
        ui.on_create_folder(move || c.create_folder());

        // ---------------- 文件操作 ----------------
        let c = Arc::clone(self);
        ui.on_download_selected(move || c.download_selected());
        let c = Arc::clone(self);
        ui.on_rename_selected(move || c.rename_selected());
        let c = Arc::clone(self);
        ui.on_rename_submitted(move |id, name| c.rename_submitted(id.as_str(), name.as_str()));
        let c = Arc::clone(self);
        ui.on_rename_cancelled(move |id| c.rename_cancelled(id.as_str()));
        let c = Arc::clone(self);
        ui.on_copy_selected(move || c.copy_selected());
        let c = Arc::clone(self);
        ui.on_move_selected_up(move || c.move_selected_up());
        let c = Arc::clone(self);
        ui.on_delete_selected(move || c.delete_selected());
        let c = Arc::clone(self);
        ui.on_link_selected(move || c.link_selected());

        // ---------------- 搜索 ----------------
        let c = Arc::clone(self);
        ui.on_search_changed(move |kw| c.search_changed(kw.as_str()));
        let c = Arc::clone(self);
        ui.on_search_submitted(move |kw| c.search_changed(kw.as_str()));
        let c = Arc::clone(self);
        ui.on_clear_search(move || c.clear_search());
    }

    fn bind_transfers(self: &Arc<Self>, ui: &MainWindow) {
        let c = Arc::clone(self);
        ui.on_pause_task(move |id| c.pause_task(id.max(0) as u64));
        let c = Arc::clone(self);
        ui.on_resume_task(move |id| c.resume_task(id.max(0) as u64));
        let c = Arc::clone(self);
        ui.on_cancel_task(move |id| c.cancel_task(id.max(0) as u64));
        let c = Arc::clone(self);
        ui.on_retry_task(move |id| c.retry_task(id.max(0) as u64));
        let c = Arc::clone(self);
        ui.on_remove_task(move |id| c.remove_task(id.max(0) as u64));
        let c = Arc::clone(self);
        ui.on_reveal_task(move |id| c.reveal_task(id.max(0) as u64));
        let c = Arc::clone(self);
        ui.on_clear_finished_tasks(move || c.clear_finished_tasks());
        let c = Arc::clone(self);
        ui.on_toggle_transfer_panel(move || c.toggle_transfer_panel());
        let c = Arc::clone(self);
        ui.on_transfer_view_changed(move || {
            c.force_publish.store(true, Ordering::SeqCst);
            c.refresh_transfers();
        });
        let c = Arc::clone(self);
        ui.on_transfer_filter_changed(move |_idx| {
            // 筛选器变化不体现在任务快照里（快照只记 id/状态/进度），必须强制
            // 推一次，否则用户切页签会继续看到上一次筛选的旧列表
            c.force_publish.store(true, Ordering::SeqCst);
            c.refresh_transfers();
        });
        let c = Arc::clone(self);
        ui.on_open_download_dir(move || c.open_download_dir());
    }

    fn bind_links(self: &Arc<Self>, ui: &MainWindow) {
        let c = Arc::clone(self);
        ui.on_copy_link(move |url| c.copy_link(url.as_str()));
        let c = Arc::clone(self);
        ui.on_clear_links(move || c.clear_links());
        let c = Arc::clone(self);
        ui.on_open_link(move |url| c.open_link(url.as_str()));
        let c = Arc::clone(self);
        ui.on_copy_all_links(move || c.copy_all_links());
    }

    fn bind_settings(self: &Arc<Self>, ui: &MainWindow) {
        let c = Arc::clone(self);
        ui.on_theme_changed(move |idx| c.set_theme_index(idx));
        let c = Arc::clone(self);
        ui.on_reduce_motion_changed(move |on| c.set_reduce_motion(on));

        // 界面语言：Slint 只上报"点了第几段"，钳制/落盘/切包/重推文案全在控制器里，
        // 保证设置页高亮的段位永远等于 AppConfig 里真正生效的那个模式。
        let c = Arc::clone(self);
        ui.on_language_changed(move |idx| c.set_language_index(idx));

        // 并发分片数：Slint 只上报"+/-被点了一下"的目标值，钳制/落盘/回填都在控制器里，
        // 保证"界面上显示的数字"永远等于 AppConfig 里真正生效的数字。
        let c = Arc::clone(self);
        ui.on_thread_count_changed(move |download, upload| c.set_thread_counts(download, upload));

        // 速度限制：与并发分片数同一条约定——Slint 只上报"点了第几段"，
        // 钳制/落盘/回填（含非预设值的 -1）全部在控制器里完成。
        let c = Arc::clone(self);
        ui.on_speed_limit_changed(move |idx| c.set_speed_limit(idx));
        let c = Arc::clone(self);
        ui.on_choose_download_dir(move || c.choose_download_dir());
        let c = Arc::clone(self);
        ui.on_open_config_dir(move || c.open_config_dir());
        let c = Arc::clone(self);
        ui.on_open_log_dir(move || c.open_log_dir());
        let c = Arc::clone(self);
        ui.on_copy_text(move |text| {
            let text = text.to_string();
            if text.trim().is_empty() {
                return;
            }
            match copy_to_clipboard(&text) {
                Ok(()) => c.notice("success", t("toast.copied")),
                Err(e) => c.notice("error", tf("error.copy_failed", &[("e", &e)])),
            }
        });
        let c = Arc::clone(self);
        ui.on_notice_closed(move || c.dismiss_notice());
    }

    fn bind_drag(self: &Arc<Self>, ui: &MainWindow) {
        let c = Arc::clone(self);
        ui.on_files_dropped(move |joined| {
            let joined = joined.to_string();
            let paths: Vec<PathBuf> = joined
                .split('\n')
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect();
            c.handle_files_dropped(paths);
        });

        // 网盘内拖动：构造拖拽载荷
        ui.on_make_drag_data(move |id, name, _is_dir| {
            let mut dt = slint::private_unstable_api::re_exports::DataTransfer::default();
            dt.set_user_data(std::rc::Rc::new(MovedFile {
                id: id.to_string(),
                name: name.to_string(),
            }));
            dt
        });
        let c = Arc::clone(self);
        ui.on_drop_can_accept(move |event, folder_id| {
            c.check_drop_target(&event, folder_id.as_str())
        });
        let c = Arc::clone(self);
        ui.on_drop_requested(move |event, folder_id| {
            c.handle_drop_move(&event, folder_id.as_str());
            slint::language::DragAction::Move
        });

        // 修饰键拖出下载
        let c = Arc::clone(self);
        let api = ui.global::<DragOutApi>();
        api.on_drag_out(move |id, name| c.handle_drag_out(id.as_str(), name.as_str()));
    }

    fn bind_mount(self: &Arc<Self>, ui: &MainWindow) {
        let c = Arc::clone(self);
        ui.on_mount_space_changed(move |idx| c.set_mount_space(idx));
        let c = Arc::clone(self);
        ui.on_mount_point_changed(move |point| c.set_mount_point(point.to_string()));
        let c = Arc::clone(self);
        ui.on_mount_targets_refresh(move || c.refresh_mount_targets());
        let c = Arc::clone(self);
        ui.on_mount_request(move || c.request_mount());
        let c = Arc::clone(self);
        ui.on_unmount_request(move || c.request_unmount());
        let c = Arc::clone(self);
        ui.on_open_mount_point(move || c.open_mount_point());
        let c = Arc::clone(self);
        ui.on_mount_error_clear(move || c.clear_mount_error());
        let c = Arc::clone(self);
        ui.on_mount_page_opened(move || c.mount_page_opened());
    }

    fn bind_close(self: &Arc<Self>, ui: &MainWindow) {
        // 用户点 × 时不再"直接把传输 future 丢掉"：先取消在途传输、把任务状态归一化
        // 并落盘，再让窗口关闭。这条路径上**绝不等**传输 future 结束（那会把关窗卡住
        // 几秒），只做"发取消信号 + 用当前状态落盘"。
        let c = Arc::clone(self);
        let weak = ui.as_weak();
        ui.window().on_close_requested(move || {
            c.begin_close();
            // 显式 hide：即便某个平台不按 CloseRequested 的返回值收窗口，也能关掉
            if let Some(win) = weak.upgrade() {
                let _ = win.window().hide();
            }
            slint::CloseRequestResponse::HideWindow
        });
    }
}
