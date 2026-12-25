//! 目录浏览与文件操作：空间 / 面包屑 / 行模型 / 选择 / 排序 / 搜索 / 打开 / 重命名 / 复制 / 移动 / 删除 / 直链 / 预览 / 容量。
use super::*;
use crate::app::{CrumbEntry, DirectLink, FileEntry};
use slint::{Model, ModelNotify, ModelTracker, SharedString};
use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tianyi_core::file::{self, FileKind};
use tianyi_core::models::FileObject;
use tianyi_core::task::{Task, TaskDirection, TaskStatus};
use tokio::io::{AsyncWriteExt, BufWriter};

/// 目录、控制器与 ListView 共享同一个快照。只为视口真正请求的行构造带格式的
/// FileEntry；选择变化不换模型，也不需要第二份预格式化的全表。
pub(crate) struct FileListModel {
    rows: RefCell<Arc<Vec<FileObject>>>,
    // 按 id 排列的行号，避免重复保存所有 id 字符串。
    by_id: Vec<usize>,
    selected: RefCell<HashSet<usize>>,
    notify: ModelNotify,
}

impl FileListModel {
    pub(crate) fn new(rows: Arc<Vec<FileObject>>) -> Self {
        let mut by_id: Vec<_> = (0..rows.len()).collect();
        by_id.sort_unstable_by(|&a, &b| rows[a].id.cmp(&rows[b].id));
        Self {
            rows: RefCell::new(rows),
            by_id,
            selected: RefCell::default(),
            notify: ModelNotify::default(),
        }
    }

    /// 同一目录刷新后，如果行顺序未变，保留视口和双击判定。
    fn refresh(&self, next: &Arc<Vec<FileObject>>) -> bool {
        let old = self.rows.borrow();
        if Arc::ptr_eq(&old, next) {
            return true;
        }
        if old.len() != next.len() || old.iter().zip(next.iter()).any(|(a, b)| a.id != b.id) {
            return false;
        }
        drop(old);
        let old = self.rows.replace(Arc::clone(next));
        for (i, (a, b)) in old.iter().zip(next.iter()).enumerate() {
            if a.name != b.name
                || a.size != b.size
                || a.is_dir != b.is_dir
                || a.last_op_time != b.last_op_time
            {
                self.notify.row_changed(i);
            }
        }
        true
    }

    fn selected_indices(&self, ids: &[String]) -> HashSet<usize> {
        let rows = self.rows.borrow();
        ids.iter()
            .filter_map(|id| {
                self.by_id
                    .binary_search_by(|&i| rows[i].id.cmp(id))
                    .ok()
                    .map(|p| self.by_id[p])
            })
            .collect()
    }

    pub(crate) fn update_selection(&self, ids: &[String], anchor: &str) -> i32 {
        let next = self.selected_indices(ids);
        let index = selection_index(&self.rows.borrow(), anchor, &next);
        let prev = self.selected.replace(next);
        // row_changed 可能同步触发 Slint 回读 row_data，此时只能持有不可变借用。
        for &i in prev.symmetric_difference(&self.selected.borrow()) {
            self.notify.row_changed(i);
        }
        index
    }
}

impl Model for FileListModel {
    type Data = FileEntry;

    fn row_count(&self) -> usize {
        self.rows.borrow().len()
    }

    fn row_data(&self, i: usize) -> Option<Self::Data> {
        let rows = self.rows.borrow();
        Some(file_entry(
            rows.get(i)?,
            self.selected.borrow().contains(&i),
        ))
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Controller {
    // ==================================================================
    // 目录浏览
    // ==================================================================
    fn space_label(&self) -> &'static str {
        if lock_or_recover(&self.space).as_str() == "family" {
            t("space.family")
        } else {
            t("space.personal")
        }
    }

    /// 构建面包屑：根 + 已进入的目录栈
    fn crumbs(&self) -> Vec<CrumbEntry> {
        let mut out = vec![CrumbEntry {
            id: ROOT_FOLDER_ID.into(),
            name: self.space_label().into(),
        }];
        for (id, name) in lock_or_recover(&self.path_stack).iter() {
            out.push(CrumbEntry {
                id: id.clone().into(),
                name: name.clone().into(),
            });
        }
        out
    }

    fn push_crumbs(&self) {
        let crumbs = self.crumbs();
        self.set_ui_state(move |ui| {
            ui.set_crumbs(slint::ModelRc::new(slint::VecModel::from(crumbs)));
        });
    }

    pub(super) fn refresh_file_labels(&self) {
        let Some(ui) = self.upgrade_on_ui_thread().filter(|ui| ui.get_logged_in()) else {
            return;
        };
        self.push_crumbs();
        if let Some(model) = ui.get_file_list().as_any().downcast_ref::<FileListModel>() {
            model.notify.reset();
        }
    }

    /// 当前应当显示的行：处于搜索态时显示搜索结果，否则显示目录内容。
    ///
    /// 抽成纯函数，保证“清空搜索后恢复目录内容”这一行为有唯一实现。
    pub(super) fn rows_for_display(
        dir: &Arc<Vec<FileObject>>,
        search: Option<&Arc<Vec<FileObject>>>,
    ) -> Arc<Vec<FileObject>> {
        Arc::clone(search.unwrap_or(dir))
    }

    /// 在 UI 线程提交已排序的数据，目录刷新和搜索结果共用同一条发布路径。
    pub(super) fn install_rows(&self, files: Vec<FileObject>, search: bool) {
        let rows = Arc::new(files);
        if !search {
            *lock_or_recover(&self.dir_rows) = Arc::clone(&rows);
        }
        self.show_rows(rows);
    }

    fn show_rows(&self, rows: Arc<Vec<FileObject>>) {
        *lock_or_recover(&self.visible_rows) = Arc::clone(&rows);
        let selected = {
            let mut ids = lock_or_recover(&self.selected_ids);
            if !ids.is_empty() {
                let live: HashSet<_> = rows.iter().map(|f| f.id.as_str()).collect();
                Arc::make_mut(&mut ids).retain(|id| live.contains(id.as_str()));
            }
            Arc::clone(&ids)
        };
        let anchor = lock_or_recover(&self.selection_anchor).clone();
        self.set_ui_state(move |ui| {
            let model = ui.get_file_list();
            let index = if let Some(current) = model
                .as_any()
                .downcast_ref::<FileListModel>()
                .filter(|m| m.refresh(&rows))
            {
                current.update_selection(&selected, &anchor)
            } else {
                let model = FileListModel::new(rows);
                let index = model.update_selection(&selected, &anchor);
                ui.set_file_list(slint::ModelRc::new(model));
                index
            };
            ui.set_selected_count(selected.len() as i32);
            ui.set_selection_index(index);
        });
    }

    /// 释放整份目录快照与选择集，避免退出后保留大目录的容量。
    pub(super) fn clear_entries(&self) {
        *lock_or_recover(&self.dir_rows) = Arc::default();
        *lock_or_recover(&self.visible_rows) = Arc::default();
        *lock_or_recover(&self.selected_ids) = Arc::default();
        *lock_or_recover(&self.selection_anchor) = String::new();
        *lock_or_recover(&self.pending_confirm) = None;
        *lock_or_recover(&self.previews) = PreviewCache::default();
        self.set_ui_state(|ui| {
            ui.set_file_list(slint::ModelRc::default());
            ui.set_selected_count(0);
            ui.set_selection_index(-1);
        });
    }

    /// 更新选择集
    ///
    /// 这是选择状态的唯一事实来源：UI 侧只读 FileEntry.selected 与 selected-count，
    /// 不允许自己维护一份"看起来选中了"的状态，避免出现界面多选、操作只作用于一个文件。
    pub(super) fn set_selection(&self, ids: Vec<String>) {
        let mut anchor = lock_or_recover(&self.selection_anchor);
        if ids.is_empty() {
            anchor.clear();
        }
        let cursor = anchor.clone();
        drop(anchor);
        self.set_selection_at(ids, cursor);
    }

    /// Shift 扩选时保持锚点不变，让滚动跟随移动的一端。
    fn set_selection_at(&self, ids: Vec<String>, cursor: String) {
        let ids = Arc::new(ids);
        *lock_or_recover(&self.selected_ids) = Arc::clone(&ids);
        let rows = lock_or_recover(&self.visible_rows).clone();
        self.set_ui_state(move |ui| {
            let model = ui.get_file_list();
            if let Some(model) = model.as_any().downcast_ref::<FileListModel>() {
                if !Arc::ptr_eq(&model.rows.borrow(), &rows) {
                    return;
                }
                ui.set_selection_index(model.update_selection(&ids, &cursor));
            }
            ui.set_selected_count(ids.len() as i32);
        });
    }

    fn sort_key_pair(&self) -> (i32, bool) {
        (
            *lock_or_recover(&self.sort_key),
            *lock_or_recover(&self.sort_asc),
        )
    }

    fn sorted_rows(&self, rows: &mut [FileObject]) {
        let (key, asc) = self.sort_key_pair();
        sort_files(rows, key, asc);
    }

    fn push_sort_state(&self) {
        let (key, asc) = self.sort_key_pair();
        self.set_ui_state(move |ui| {
            ui.set_sort_key(key);
            ui.set_sort_asc(asc);
        });
    }

    /// 列表状态与状态栏文案一起更新，避免"加载中"标志和文案不同步
    pub(super) fn set_list_state(&self, state: &str, status: &str) {
        let state = state.to_string();
        let status = status.to_string();
        self.set_ui_state(move |ui| {
            ui.set_list_state(SharedString::from(state));
            ui.set_status_text(SharedString::from(status));
        });
    }

    pub(super) fn set_file_error(&self, msg: impl Into<String>) {
        let msg = msg.into();
        self.set_ui_state(move |ui| {
            ui.set_file_error(SharedString::from(msg));
        });
    }

    /// 切换排序：同一列再次点击变为反向
    pub(super) fn sort_changed(self: &Arc<Self>, key: i32) {
        let key = key.clamp(0, 2);
        {
            let mut cur = lock_or_recover(&self.sort_key);
            let mut asc = lock_or_recover(&self.sort_asc);
            if *cur == key {
                *asc = !*asc;
            } else {
                *cur = key;
                *asc = true;
            }
        }
        let mut rows = lock_or_recover(&self.visible_rows).clone();
        let search = !Arc::ptr_eq(&rows, &lock_or_recover(&self.dir_rows));
        self.sorted_rows(Arc::make_mut(&mut rows).as_mut_slice());
        if search {
            let mut dir = lock_or_recover(&self.dir_rows);
            self.sorted_rows(Arc::make_mut(&mut *dir).as_mut_slice());
        } else {
            *lock_or_recover(&self.dir_rows) = Arc::clone(&rows);
        }
        let (key, asc) = self.sort_key_pair();
        self.push_sort_state();
        self.show_rows(rows);
        let field = sort_label(key);
        let order = if asc {
            t("status.sort_asc")
        } else {
            t("status.sort_desc")
        };
        self.set_status(tf(
            "status.sort_applied",
            &[("field", &field), ("order", &order)],
        ));
    }

    /// 加载当前目录（F5 / 刷新按钮 / 操作后刷新）
    ///
    /// 同一目录的刷新保留选中项与已有列表内容，只给非侵入式刷新指示；
    /// 目录切换由 `load_dir(false)` 走另一条路径。
    pub fn refresh_files(self: &Arc<Self>) {
        let this = Arc::clone(self);
        self.set_ui_state(move |ui| {
            if ui.get_searching() && !ui.get_search_keyword().trim().is_empty() {
                this.search_changed(&ui.get_search_keyword());
            } else {
                this.load_dir(true);
            }
        });
    }

    /// 重新加载当前目录
    ///
    /// keep_selection=true → 视为刷新：保留选中项与列表内容
    /// keep_selection=false → 视为目录切换：清空选择，重新进入加载态
    pub(super) fn load_dir(self: &Arc<Self>, keep_selection: bool) {
        let gen = self.dir_gen.fetch_add(1, Ordering::SeqCst) + 1;
        // 任何目录加载都会终止搜索结果
        let search_gen = self.search_gen.fetch_add(1, Ordering::SeqCst) + 1;
        if !keep_selection {
            self.set_selection(Vec::new());
        }
        let Some(client) = self.client() else {
            self.set_list_state("error", t("state.not_logged_in"));
            self.set_file_error(t("state.not_logged_in"));
            return;
        };
        let had_rows = !lock_or_recover(&self.visible_rows).is_empty();
        let silent = keep_selection && had_rows;
        let folder_id = lock_or_recover(&self.folder_id).clone();
        let this = Arc::clone(self);
        let backend = self.backend.clone();

        self.push_crumbs();
        self.push_sort_state();
        self.set_ui_state(move |ui| {
            ui.set_searching(false);
            if !keep_selection {
                ui.set_search_keyword(SharedString::default());
            }
            ui.set_renaming_id(SharedString::default());
            ui.set_file_error(SharedString::default());
        });
        self.set_list_state(
            if silent { "refreshing" } else { "loading" },
            if silent {
                t("status.refreshing_dir")
            } else {
                t("status.loading_dir")
            },
        );

        backend.spawn(move || async move {
            match client.list_files(&folder_id).await {
                Ok(mut files) => {
                    if this.dir_gen.load(Ordering::SeqCst) != gen {
                        return; // 已被更新的请求取代
                    }
                    let sort = this.sort_key_pair();
                    sort_files(&mut files, sort.0, sort.1);
                    let c = Arc::clone(&this);
                    this.set_ui_state(move |ui| {
                        // 排序和等待 UI 期间可能已经切换目录、退出账号或发起搜索。
                        if c.dir_gen.load(Ordering::SeqCst) != gen {
                            return;
                        }
                        if sort != c.sort_key_pair() {
                            c.sorted_rows(&mut files);
                        }
                        if search_gen != c.search_gen.load(Ordering::SeqCst) && ui.get_searching() {
                            *lock_or_recover(&c.dir_rows) = Arc::new(files);
                            return;
                        }
                        let count = files.len();
                        c.install_rows(files, false);
                        c.set_list_state(
                            if count == 0 { "empty" } else { "ready" },
                            &tf("status.item_count", &[("count", &count)]),
                        );
                    });
                }
                Err(e) => {
                    let c = Arc::clone(&this);
                    this.set_ui_state(move |ui| {
                        if c.dir_gen.load(Ordering::SeqCst) == gen && !ui.get_searching() {
                            let msg = tf("error.load_dir_failed", &[("e", &e)]);
                            c.set_file_error(msg.clone());
                            c.set_list_state("error", &msg);
                        }
                    });
                }
            }
        });
    }

    /// 取消在途加载（加载态上的"取消"入口）
    ///
    /// 不新增"取消网络请求"的机制：两颗代数各加一次，在途结果回来时
    /// `load_dir` / `search_changed` 里的 `*_gen.load() != gen` 判定就把它丢掉，
    /// 走的是既有的丢结果路径。列表状态就地归一，用户不必再对着转圈等下去。
    ///
    /// **搜索态是例外**：此时的"取消"按钮实际语义是"退出搜索"，只归一 `list-state`
    /// 会留下 `searching == true` + 0 行，界面于是落到「没有找到匹配的文件」——
    /// 那是"搜过、确实没有结果"的意思，与实际（用户主动取消）相反。
    /// 所以搜索态直接复用 `clear_search()`：它会把 `searching` 置假、恢复目录行、
    /// 按恢复后的行数重算列表状态，与搜索框旁边的"退出搜索"按钮走同一条路径。
    ///
    /// 取消按钮只在 `show-loading`（list_state == "loading" 且当前没有任何行）时
    /// 可见，所以目录态实际几乎总落到 `empty`；`ready` 那一支留给"取消的同一帧里结果
    /// 已经先到"的情形，免得把刚到手的行又藏起来。
    pub(super) fn cancel_loading(self: &Arc<Self>) {
        // 搜索态是 UI 侧属性：只有站在 UI 线程上才读得到。读不到时按"非搜索态"处理，
        // 保持原有的归一逻辑（宁可少切一次，也不要在后台线程上猜 UI 状态）。
        let searching = match self.upgrade_on_ui_thread() {
            Some(ui) => ui.get_searching(),
            None => false,
        };
        if searching {
            self.clear_search();
            self.notice("info", t("toast.search_exited"));
            return;
        }
        self.dir_gen.fetch_add(1, Ordering::SeqCst);
        self.search_gen.fetch_add(1, Ordering::SeqCst);
        let count = lock_or_recover(&self.visible_rows).len();
        self.set_list_state(
            cancelled_list_state(count),
            &tf("status.item_count", &[("count", &count)]),
        );
        self.notice("info", t("toast.load_canceled"));
    }

    pub(super) fn load_capacity(self: &Arc<Self>) {
        let gen = self.space_gen.load(Ordering::SeqCst);
        let Some(client) = self.client() else { return };
        let this = Arc::clone(self);
        self.backend.spawn(move || async move {
            let Ok(cap) = client.get_capacity().await else {
                return;
            };
            if this.space_gen.load(Ordering::SeqCst) != gen {
                return;
            }
            let (total, used) = if client.is_family() {
                (
                    cap.family_capacity_info.total_size,
                    cap.family_capacity_info.used_size,
                )
            } else {
                (
                    cap.cloud_capacity_info.total_size,
                    cap.cloud_capacity_info.used_size,
                )
            };
            let total_s = file::format_size(total.max(0) as u64);
            let used_s = file::format_size(used.max(0) as u64);
            let ratio = if total > 0 {
                (used.max(0) as f32 / total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            this.set_ui_state(move |ui| {
                ui.set_total_space(SharedString::from(total_s));
                ui.set_used_space(SharedString::from(used_s));
                ui.set_capacity_ratio(ratio);
            });
        });
    }

    pub(super) fn navigate_crumb(self: &Arc<Self>, index: usize) {
        let mut stack = lock_or_recover(&self.path_stack);
        let Some(id) = folder_at_depth(&stack, index) else {
            return;
        };
        *lock_or_recover(&self.folder_id) = id.to_owned();
        stack.truncate(index);
        drop(stack);
        self.load_dir(false);
    }

    pub(super) fn navigate_up(self: &Arc<Self>) {
        let depth = lock_or_recover(&self.path_stack).len();
        if depth > 0 {
            self.navigate_crumb(depth - 1);
        }
    }

    /// 「再点一次同一个云空间」是否真的需要执行切换。
    ///
    /// `true` = 必须走完整切换（清路径栈 / 行缓存 / 选择集，并发起目录请求）；
    /// `false` = 这次点击是空操作，调用方原样返回即可。
    ///
    /// 抽成纯函数是为了让这条判定能被单测直接覆盖：真跑一遍 `switch_space` 需要一个
    /// UI 窗口加一个后端客户端，而要守住的恰恰是「不发请求、不清状态」这个**负向**
    /// 行为——用副作用去察觉"什么都没发生"本来就不可靠。
    ///
    /// `current_space` 与 `target` 都应是归一化后的空间名（personal / family）；
    /// `at_root` = 当前 folder_id 是根目录且路径栈为空；`searching` = 当前处于搜索态。
    pub(super) fn should_switch_space(
        current_space: &str,
        at_root: bool,
        searching: bool,
        target: &str,
    ) -> bool {
        current_space != target || !at_root || searching
    }

    pub(super) fn switch_space(self: &Arc<Self>, space: &str) {
        let space = if space == "family" {
            "family"
        } else {
            "personal"
        }
        .to_string();

        // —— 空操作早退 ——
        // 导航栏的「个人云 / 家庭云」每点一次都走这里。原实现无条件清空
        // path_stack / dir_rows / visible_rows / 选择集与搜索代际，于是在
        // 「个人云」根目录再点一次「个人云」= 选择被清空 + 一次多余的网络往返，
        // 而用户根本没有改变任何东西。页面切换由 UI 的 current-page 负责，不依赖这里。
        //
        // 只挡「同一空间 + 已在根目录 + 非搜索态」这一种：子目录里点回根目录
        // 仍然要切换（那是真实的目录变更），必须保留。
        let current_space = lock_or_recover(&self.space).clone();
        let at_root = lock_or_recover(&self.folder_id).as_str() == ROOT_FOLDER_ID
            && lock_or_recover(&self.path_stack).is_empty();
        // 搜索态是 UI 侧属性：只有站在 UI 线程上才读得到。读不到（跨线程调用这条
        // 路径本来也存在）时按"正在搜索"处理——宁可多刷一次，也不要把搜索结果
        // 静默留在屏幕上，那看起来像"点了没反应"。
        let searching = match self.upgrade_on_ui_thread() {
            Some(ui) => ui.get_searching(),
            None => true,
        };
        if !Self::should_switch_space(&current_space, at_root, searching, &space) {
            return;
        }

        *lock_or_recover(&self.space) = space.clone();
        let gen = self.space_gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.dir_gen.fetch_add(1, Ordering::SeqCst);
        self.search_gen.fetch_add(1, Ordering::SeqCst);
        *lock_or_recover(&self.folder_id) = ROOT_FOLDER_ID.to_string();
        lock_or_recover(&self.path_stack).clear();
        self.clear_entries();

        let Some(client) = self.client() else { return };
        client.set_account(|acc| acc.space_type = space.clone());

        self.set_ui_state(|ui| {
            ui.set_searching(false);
            ui.set_search_keyword(SharedString::default());
            ui.set_renaming_id(SharedString::default());
            ui.set_file_error(SharedString::default());
        });
        self.set_list_state("loading", t("status.switching_space"));
        self.push_crumbs();

        if space == "personal" {
            self.load_dir(false);
            self.load_capacity();
            return;
        }

        // 家庭云需要先拿到 familyId
        let this = Arc::clone(self);
        self.backend.spawn(move || async move {
            match client.ensure_family_id().await {
                Ok(_) => {
                    if this.space_gen.load(Ordering::SeqCst) != gen {
                        return;
                    }
                    this.load_dir(false);
                    this.load_capacity();
                }
                Err(e) => {
                    if this.space_gen.load(Ordering::SeqCst) != gen {
                        return;
                    }
                    // 回退个人云，并如实告知失败原因
                    if let Some(c) = this.client() {
                        c.set_account(|acc| acc.space_type = "personal".to_string());
                    }
                    *lock_or_recover(&this.space) = "personal".to_string();
                    this.set_ui_state(|ui| {
                        ui.set_current_page(0);
                    });
                    this.notice("error", tf("error.family_unavailable", &[("e", &e)]));
                    this.load_dir(false);
                    this.load_capacity();
                }
            }
        });
    }

    pub(super) fn handle_open_item(self: &Arc<Self>, id: &str, name: &str, is_dir: bool) {
        if !is_dir {
            self.preview_file(id, name);
            return;
        }
        lock_or_recover(&self.path_stack).push((id.to_owned(), name.to_owned()));
        *lock_or_recover(&self.folder_id) = id.to_string();
        self.load_dir(false);
    }

    /// Enter 键的「打开」：与双击同义，作用于当前唯一选中项。
    ///
    /// 目标从选择集（`targets()`）取，而不是让 UI 自己去列表里猜哪一行被选中——
    /// 选择状态只有一份事实来源。
    pub(super) fn open_selected(self: &Arc<Self>) {
        let targets = self.targets();
        let [item] = targets.as_slice() else {
            return;
        };
        self.handle_open_item(&item.id, &item.name, item.is_dir);
    }

    /// 单击选择：普通点击=单选，Ctrl=切换，Shift=从锚点范围选择
    pub(super) fn handle_select_item(self: &Arc<Self>, id: &str, ctrl: bool, shift: bool) {
        let rows = lock_or_recover(&self.visible_rows).clone();
        if rows.is_empty() {
            return;
        }
        let anchor = lock_or_recover(&self.selection_anchor).clone();

        if shift && !anchor.is_empty() && !ctrl {
            // 范围选择：用锚点到目标之间的连续区间替换当前选择
            if let Some(range) = range_selection(&rows, &anchor, id) {
                self.set_selection_at(range, id.to_owned());
                self.set_ui_state(|ui| ui.set_renaming_id(SharedString::default()));
                return;
            }
            // 锚点已被刷新掉：退化为单选
        }

        if ctrl {
            let mut ids = lock_or_recover(&self.selected_ids).as_ref().clone();
            if let Some(pos) = ids.iter().position(|x| x == id) {
                ids.remove(pos);
            } else {
                ids.push(id.to_string());
            }
            *lock_or_recover(&self.selection_anchor) = id.to_string();
            self.set_selection(ids);
            self.set_ui_state(|ui| ui.set_renaming_id(SharedString::default()));
            return;
        }

        *lock_or_recover(&self.selection_anchor) = id.to_string();
        self.set_selection(vec![id.to_string()]);
        self.set_ui_state(|ui| ui.set_renaming_id(SharedString::default()));
    }

    /// 方向键 / Home / End / PageUp / PageDown 移动当前行
    ///
    /// 只决定"目标行是谁"：选择集的事实来源仍是 `selected_ids`，
    /// 扩选交给既有的 `range_selection`（与 Shift+单击同一条区间算法），
    /// 因此键盘与鼠标得到的选择语义天然一致，不会出现"键盘选出来的范围
    /// 和 Shift+单击选出来的不一样"。
    pub(super) fn handle_move_selection(self: &Arc<Self>, delta: i32, extend: bool) {
        let rows = lock_or_recover(&self.visible_rows).clone();
        let anchor = lock_or_recover(&self.selection_anchor).clone();
        let base = self
            .upgrade_on_ui_thread()
            .and_then(|ui| usize::try_from(ui.get_selection_index()).ok())
            .filter(|&i| i < rows.len())
            .or_else(|| rows.iter().position(|f| f.id == anchor));
        let Some(target) = moved_index(rows.len(), base, delta) else {
            return;
        };
        let target_id = rows[target].id.clone();

        if extend {
            // 锚点为空时 range_selection 返回 None：退化为单选目标行，并把锚点补上，
            // 于是后续的 Shift+方向键能正常扩选（而不是每次都退化）。
            match range_selection(&rows, &anchor, &target_id) {
                Some(range) => self.set_selection_at(range, target_id),
                None => {
                    *lock_or_recover(&self.selection_anchor) = target_id.clone();
                    self.set_selection(vec![target_id]);
                }
            }
        } else {
            *lock_or_recover(&self.selection_anchor) = target_id.clone();
            self.set_selection(vec![target_id]);
        }
        // 与 handle_select_item 一致：任何改变选择集的路径都要收起行内重命名输入
        self.set_ui_state(|ui| ui.set_renaming_id(SharedString::default()));
    }

    /// 全选当前目录 / 搜索结果
    pub(super) fn select_all_items(self: &Arc<Self>) {
        let ids: Vec<String> = lock_or_recover(&self.visible_rows)
            .iter()
            .map(|f| f.id.clone())
            .collect();
        if ids.is_empty() {
            return;
        }
        let count = ids.len();
        self.set_selection(ids);
        self.set_status(tf("status.select_all", &[("count", &count)]));
    }

    pub(super) fn handle_context(
        self: &Arc<Self>,
        id: &str,
        name: &str,
        is_dir: bool,
        x: f32,
        y: f32,
    ) {
        // 右键的行若不在当前选择里，则先把选择切到这一行，
        // 保证菜单里的操作对象与用户看到的选中项一致。
        let in_selection = lock_or_recover(&self.selected_ids).iter().any(|s| s == id);
        if !in_selection {
            *lock_or_recover(&self.selection_anchor) = id.to_string();
            self.set_selection(vec![id.to_string()]);
        }
        let id_s = id.to_string();
        let name_s = name.to_string();
        self.set_ui_state(move |ui| {
            ui.set_renaming_id(SharedString::default());
            ui.set_context_open(true);
            ui.set_context_x(x);
            ui.set_context_y(y);
            ui.set_context_item_id(SharedString::from(id_s));
            ui.set_context_item_name(SharedString::from(name_s));
            ui.set_context_is_dir(is_dir);
        });
    }

    /// 当前操作的目标文件集合（全部来自选择模型的唯一事实来源）
    fn targets(&self) -> Vec<FileObject> {
        let ids = lock_or_recover(&self.selected_ids).clone();
        if ids.is_empty() {
            return Vec::new();
        }
        let set: HashSet<_> = ids.iter().map(String::as_str).collect();
        lock_or_recover(&self.visible_rows)
            .iter()
            .filter(|f| set.contains(f.id.as_str()))
            .cloned()
            .collect()
    }

    // ==================================================================
    // 文件操作
    // ==================================================================
    pub(super) fn download_selected(self: &Arc<Self>) {
        let targets: Vec<FileObject> = self.targets().into_iter().filter(|f| !f.is_dir).collect();
        if targets.is_empty() {
            self.notice("info", t("toast.select_files_to_download"));
            return;
        }
        let default_dir = self
            .store
            .load_config()
            .map(|c| c.download_dir)
            .unwrap_or_else(|_| PathBuf::from("."));
        if targets.len() == 1 {
            let f = &targets[0];
            let Some(dest) = rfd::FileDialog::new()
                .set_title(t("dialog.download_location_title"))
                .set_directory(&default_dir)
                .set_file_name(&f.name)
                .save_file()
            else {
                return;
            };
            self.enqueue_download(f.clone(), dest);
            self.refresh_transfers();
            self.notice("info", tf("toast.downloads_added", &[("count", &1)]));
            return;
        }
        // 多选：选一个目录，按文件名保存
        let Some(dir) = rfd::FileDialog::new()
            .set_title(tf(
                "dialog.download_dir_multi_title",
                &[("count", &targets.len())],
            ))
            .set_directory(&default_dir)
            .pick_folder()
        else {
            return;
        };
        let count = targets.len();
        for f in targets {
            let dest = dir.join(sanitize_file_name(&f.name));
            self.enqueue_download(f, dest);
        }
        self.refresh_transfers();
        self.notice("info", tf("toast.downloads_added", &[("count", &count)]));
    }

    fn enqueue_download(self: &Arc<Self>, file: FileObject, dest: PathBuf) {
        let task_id = self.tasks.next_id();
        let size = file.size.max(0) as u64;
        let task = Task {
            id: task_id,
            direction: TaskDirection::Download,
            file_name: file.name,
            file_size: size,
            local_path: dest,
            remote_folder_id: file.id,
            status: TaskStatus::Pending,
            progress: 0.0,
            bytes_done: 0,
            speed: 0,
            last_done: 0,
            last_speed_time: 0,
            error: None,
            created_at: now_secs(),
        };
        self.tasks.add(task);
        self.spawn_transfer(task_id);
    }

    pub(super) fn rename_selected(self: &Arc<Self>) {
        let targets = self.targets();
        if targets.len() != 1 {
            self.notice("info", t("toast.rename_single_only"));
            return;
        }
        let id = targets[0].id.clone();
        self.set_ui_state(move |ui| {
            ui.set_renaming_id(SharedString::from(id));
            ui.set_status_text(SharedString::from(t("status.rename_hint")));
        });
    }

    pub(super) fn rename_submitted(self: &Arc<Self>, id: &str, new_name: &str) {
        let new_name = new_name.trim().to_string();
        let Some(file) = self.find_visible(id) else {
            self.set_ui_state(|ui| ui.set_renaming_id(SharedString::default()));
            return;
        };
        if new_name.is_empty() {
            self.set_ui_state(|ui| {
                ui.set_renaming_id(SharedString::default());
            });
            self.notice("error", t("error.name_empty"));
            return;
        }
        if new_name == file.name {
            self.set_ui_state(|ui| ui.set_renaming_id(SharedString::default()));
            return;
        }
        let Some(client) = self.client() else { return };
        let this = Arc::clone(self);
        self.backend.spawn(move || async move {
            match client.rename(&file, &new_name).await {
                Ok(_) => {
                    this.set_ui_state(|ui| ui.set_renaming_id(SharedString::default()));
                    this.notice("success", tf("toast.renamed", &[("name", &new_name)]));
                    this.refresh_files();
                }
                Err(e) => {
                    this.set_ui_state(|ui| ui.set_renaming_id(SharedString::default()));
                    this.notice("error", tf("error.rename_failed", &[("e", &e)]));
                }
            }
        });
    }

    /// Esc 取消重命名：不碰后端，只把行从输入态退回展示态
    ///
    /// 必须与 rename_submitted 走同一条"清空 renaming-id"的路径——
    /// 行内 TouchArea 在 renaming 时被禁用，不清空就再也点不回来。
    pub(super) fn rename_cancelled(&self, id: &str) {
        log::debug!("rename cancelled: {id}");
        let (renaming_id, status) = rename_cancelled_state();
        self.set_ui_state(move |ui| {
            ui.set_renaming_id(renaming_id);
            ui.set_status_text(SharedString::from(status));
        });
    }

    pub(super) fn copy_selected(self: &Arc<Self>) {
        let targets = self.targets();
        if targets.is_empty() {
            return;
        }
        let dst = lock_or_recover(&self.folder_id).clone();
        let Some(client) = self.client() else { return };
        let count = targets.len();
        let this = Arc::clone(self);
        self.backend.spawn(move || async move {
            let mut failed = Vec::new();
            for f in targets {
                if let Err(e) = client.copy_to(&f, &dst).await {
                    failed.push(format!("{}: {e}", f.name));
                }
            }
            if failed.is_empty() {
                this.notice("success", tf("toast.copied_items", &[("count", &count)]));
                this.refresh_files();
            } else {
                this.notice(
                    "error",
                    tf("error.copy_partial_failed", &[("list", &failed.join("；"))]),
                );
                this.refresh_files();
            }
        });
    }

    pub(super) fn move_selected_up(self: &Arc<Self>) {
        let parent_id = {
            let stack = lock_or_recover(&self.path_stack);
            let Some(depth) = stack.len().checked_sub(1) else {
                return;
            };
            folder_at_depth(&stack, depth).unwrap().to_owned()
        };
        let targets = self.targets();
        if targets.is_empty() {
            return;
        }
        let Some(client) = self.client() else { return };
        let count = targets.len();
        let this = Arc::clone(self);
        self.backend.spawn(move || async move {
            let mut failed = Vec::new();
            for f in targets {
                if let Err(e) = client.move_to(&f, &parent_id).await {
                    failed.push(format!("{}: {e}", f.name));
                }
            }
            if failed.is_empty() {
                this.notice("success", tf("toast.moved_items", &[("count", &count)]));
            } else {
                this.notice(
                    "error",
                    tf("error.move_partial_failed", &[("list", &failed.join("；"))]),
                );
            }
            this.refresh_files();
        });
    }

    /// 删除：先弹出应用内确认对话框（同步的 rfd::MessageDialog 会阻塞 UI 线程），
    /// 用户确认后才真正执行，取消则完全不动数据。
    pub(super) fn delete_selected(self: &Arc<Self>) {
        let targets = self.targets();
        if targets.is_empty() {
            self.notice("info", t("toast.select_items_to_delete"));
            return;
        }
        let message = if targets.len() == 1 {
            let t = &targets[0];
            if t.is_dir {
                tf("dialog.delete_folder_message", &[("name", &t.name)])
            } else {
                tf("dialog.delete_file_message", &[("name", &t.name)])
            }
        } else {
            tf("dialog.delete_items_message", &[("count", &targets.len())])
        };
        let title = if targets.len() == 1 {
            t("dialog.confirm_delete_title").to_string()
        } else {
            tf(
                "dialog.confirm_delete_items_title",
                &[("count", &targets.len())],
            )
        };
        *lock_or_recover(&self.pending_confirm) = Some(PendingConfirm::DeleteFiles(targets));
        self.set_ui_state(move |ui| {
            ui.set_dialog_title(SharedString::from(title));
            ui.set_dialog_message(SharedString::from(message));
            ui.set_dialog_confirm_text(SharedString::from(t("dialog.delete_action")));
            ui.set_dialog_danger(true);
            ui.set_dialog_open(true);
        });
    }

    pub(super) fn dialog_cancel(self: &Arc<Self>) {
        *lock_or_recover(&self.pending_confirm) = None;
        self.set_ui_state(|ui| ui.set_dialog_open(false));
    }

    pub(super) fn dialog_confirm(self: &Arc<Self>) {
        let action = lock_or_recover(&self.pending_confirm).take();
        self.set_ui_state(|ui| ui.set_dialog_open(false));
        match action {
            Some(PendingConfirm::DeleteFiles(targets)) => self.perform_delete(targets),
            None => {}
        }
    }

    fn perform_delete(self: &Arc<Self>, targets: Vec<FileObject>) {
        let Some(client) = self.client() else { return };
        let count = targets.len();
        let this = Arc::clone(self);
        self.set_status(tf("status.deleting", &[("count", &count)]));
        self.backend.spawn(move || async move {
            let mut failed = Vec::new();
            for f in targets {
                if let Err(e) = client.delete(&f).await {
                    failed.push(format!("{}: {e}", f.name));
                }
            }
            if failed.is_empty() {
                this.notice("success", tf("toast.deleted", &[("count", &count)]));
            } else {
                this.notice(
                    "error",
                    tf(
                        "error.delete_partial_failed",
                        &[("list", &failed.join("；"))],
                    ),
                );
            }
            this.refresh_files();
        });
    }

    fn current_file_session(&self, generation: u64, client: &Arc<TianyiClient>) -> bool {
        self.space_gen.load(Ordering::SeqCst) == generation
            && self
                .client()
                .is_some_and(|active| Arc::ptr_eq(&active, client))
    }

    pub(super) fn link_selected(self: &Arc<Self>) {
        let targets: Vec<FileObject> = self.targets().into_iter().filter(|f| !f.is_dir).collect();
        if targets.is_empty() {
            self.notice("info", t("toast.select_file_for_link"));
            return;
        }
        let Some(client) = self.client() else { return };
        let this = Arc::clone(self);
        let generation = self.space_gen.load(Ordering::SeqCst);
        self.backend.spawn(move || async move {
            let mut links = Vec::new();
            let mut failure = None;
            for f in targets {
                let result = client.get_download_url(&f.id).await;
                if !this.current_file_session(generation, &client) {
                    return;
                }
                match result {
                    Ok(url) => links.push(DirectLink {
                        name: f.name.into(),
                        url: url.into(),
                    }),
                    Err(e) => {
                        let e = link_error(e);
                        failure = Some(tf(
                            "error.direct_link_failed",
                            &[("name", &f.name), ("e", &e)],
                        ));
                    }
                }
            }
            let count = links.len();
            let text = join_links(&links);
            let c = Arc::clone(&this);
            this.set_ui_state(move |_| {
                // 等待事件循环时可能已登出。剪贴板、历史和通知都必须在检查之后提交。
                if !c.current_file_session(generation, &client) {
                    return;
                }
                if count == 0 {
                    if let Some(message) = failure {
                        c.notice("error", message);
                    }
                    return;
                }
                let copy = copy_to_clipboard(&text);
                {
                    let mut history = lock_or_recover(&c.links);
                    for link in links {
                        history.retain(|old| old.name != link.name);
                        history.insert(0, link);
                        history.truncate(50);
                    }
                }
                c.push_links();
                let (kind, message) = link_notice(count, copy, failure);
                c.notice_with_action(kind, message, "links");
            });
        });
    }

    fn push_links(&self) {
        let links: Vec<DirectLink> = lock_or_recover(&self.links).clone();
        self.set_ui_state(move |ui| {
            ui.set_links(slint::ModelRc::new(slint::VecModel::from(links)));
        });
    }

    pub(super) fn copy_link(&self, url: &str) {
        match copy_to_clipboard(url) {
            Ok(()) => self.notice("success", t("toast.link_copied")),
            Err(e) => self.notice("error", tf("error.copy_failed", &[("e", &e)])),
        }
    }

    pub(super) fn clear_links(self: &Arc<Self>) {
        lock_or_recover(&self.links).clear();
        self.push_links();
        self.notice("info", t("toast.links_cleared"));
    }

    /// 用系统默认浏览器打开一条直链
    pub(super) fn open_link(&self, url: &str) {
        match open_url_in_browser(url) {
            Ok(()) => {
                // 状态栏只显示文件名，不重复呈现带临时凭证的完整下载地址。
                let name = lock_or_recover(&self.links)
                    .iter()
                    .find(|item| item.url.as_str() == url)
                    .map_or_else(|| "…".into(), |item| item.name.clone());
                self.set_status(tf("status.opened_in_browser", &[("url", &name.as_str())]));
            }
            Err(e) => self.notice("error", tf("error.open_browser_failed", &[("e", &e)])),
        }
    }

    /// 把直链列表的全部链接按行拼起来复制到剪贴板
    pub(super) fn copy_all_links(self: &Arc<Self>) {
        let links = lock_or_recover(&self.links).clone();
        let text = join_links(&links);
        if links.is_empty() {
            self.notice("info", t("toast.no_links"));
            return;
        }
        match copy_to_clipboard(&text) {
            Ok(()) => self.notice(
                "success",
                tf("toast.links_copied", &[("count", &links.len())]),
            ),
            Err(e) => self.notice("error", tf("error.copy_failed", &[("e", &e)])),
        }
    }

    pub(super) fn find_visible(&self, id: &str) -> Option<FileObject> {
        lock_or_recover(&self.visible_rows)
            .iter()
            .find(|f| f.id == id)
            .cloned()
    }

    // ==================================================================
    // 搜索
    // ==================================================================
    pub(super) fn search_changed(self: &Arc<Self>, keyword: &str) {
        let keyword = keyword.trim().to_string();
        if keyword.is_empty() {
            self.clear_search();
            return;
        }
        let gen = self.search_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let Some(client) = self.client() else { return };
        let this = Arc::clone(self);
        self.set_selection(Vec::new());
        self.set_ui_state(|ui| {
            ui.set_searching(true);
        });
        self.set_list_state("loading", t("status.searching"));
        // 去抖已在 UI 侧完成；这里只做乱序丢弃
        self.backend.spawn(move || async move {
            if this.search_gen.load(Ordering::SeqCst) != gen {
                return;
            }
            match client.search_files(&keyword).await {
                Ok(mut files) => {
                    if this.search_gen.load(Ordering::SeqCst) != gen {
                        return;
                    }
                    let sort = this.sort_key_pair();
                    sort_files(&mut files, sort.0, sort.1);
                    let c = Arc::clone(&this);
                    this.set_ui_state(move |ui| {
                        if c.search_gen.load(Ordering::SeqCst) != gen {
                            return;
                        }
                        if sort != c.sort_key_pair() {
                            c.sorted_rows(&mut files);
                        }
                        let count = files.len();
                        c.install_rows(files, true);
                        ui.set_searching(true);
                        c.set_list_state(
                            if count == 0 { "empty-search" } else { "ready" },
                            &tf(
                                "status.search_result",
                                &[("keyword", &keyword), ("count", &count)],
                            ),
                        );
                    });
                }
                Err(e) => {
                    let c = Arc::clone(&this);
                    this.set_ui_state(move |_| {
                        if c.search_gen.load(Ordering::SeqCst) == gen {
                            let msg = tf("error.search_failed", &[("e", &e)]);
                            c.set_file_error(msg.clone());
                            c.set_list_state("error", &msg);
                            c.notice("error", msg);
                        }
                    });
                }
            }
        });
    }

    pub(super) fn clear_search(self: &Arc<Self>) {
        // 让任何在途搜索失效，并恢复当前目录内容
        self.search_gen.fetch_add(1, Ordering::SeqCst);
        let dir = lock_or_recover(&self.dir_rows).clone();
        let rows = Self::rows_for_display(&dir, None);
        let count = rows.len();
        self.show_rows(rows);
        self.set_ui_state(|ui| {
            ui.set_searching(false);
            ui.set_search_keyword(SharedString::default());
        });
        self.set_list_state(
            if count == 0 { "empty" } else { "ready" },
            &tf("status.item_count", &[("count", &count)]),
        );
    }

    // ==================================================================
    // 预览
    // ==================================================================
    fn preview_file(self: &Arc<Self>, id: &str, name: &str) {
        let kind = file::classify(name);
        let Some(client) = self.client() else { return };
        let generation = self.space_gen.load(Ordering::SeqCst);
        let media = matches!(kind, FileKind::Video | FileKind::Audio);
        let key = self.find_visible(id).and_then(PreviewKey::from_file);
        let id = id.to_string();
        let name = name.to_string();
        let this = Arc::clone(self);
        self.set_status(tf("status.opening", &[("name", &name)]));
        self.backend.spawn(move || async move {
            if !media {
                let cached = lock_or_recover(&this.previews).find(key.as_ref());
                if let Some(file) = cached {
                    if this.current_file_session(generation, &client) {
                        this.open_preview(&file.path, &name);
                    }
                    return;
                }
            }
            let result = client.get_download_url(&id).await;
            if !this.current_file_session(generation, &client) {
                return;
            }
            let url = match result {
                Ok(u) => u,
                Err(e) => {
                    this.notice(
                        "error",
                        tf("error.get_link_failed", &[("e", &link_error(e))]),
                    );
                    return;
                }
            };
            // 音视频：交给系统播放器流式播放，不落盘
            if media {
                match file::open_media_url_with_player(&name, &url) {
                    Ok(()) => this.set_status(tf("status.opened_with_player", &[("name", &name)])),
                    Err(e) => this.notice("error", tf("error.open_player_failed", &[("e", &e)])),
                }
                return;
            }
            // 其它类型：下载到临时目录后用系统默认程序打开
            match download_preview(client.http_client(), &url, &name, &std::env::temp_dir()).await {
                Ok(path) => {
                    let preview = Arc::new(PreviewFile::new(key, path));
                    if !this.current_file_session(generation, &client) {
                        return;
                    }
                    if let Err(e) = preview.verify_size() {
                        this.notice("error", tf("error.preview_failed", &[("e", &e)]));
                        return;
                    }
                    if !this.open_preview(&preview.path, &name) {
                        return;
                    }
                    let mut cache = lock_or_recover(&this.previews);
                    if this.current_file_session(generation, &client) {
                        cache.remember(preview);
                    }
                }
                Err(e) if this.current_file_session(generation, &client) => {
                    this.notice("error", tf("error.preview_failed", &[("e", &e)]));
                }
                Err(_) => {}
            }
        });
    }

    fn open_preview(&self, path: &Path, name: &str) -> bool {
        if let Err(e) = file::open_with_system(path) {
            self.notice("error", tf("error.open_file_failed", &[("e", &e)]));
            return false;
        }
        self.set_status(tf("status.opened", &[("name", &name)]));
        true
    }
}

#[derive(Clone, PartialEq, Eq)]
struct PreviewKey {
    id: String,
    name: String,
    size: i64,
    md5: String,
    modified: String,
}

impl PreviewKey {
    fn from_file(file: FileObject) -> Option<Self> {
        // 只有文件名或文件 id 无法区分同名文件、同一文件的新版本。
        if file.id.is_empty() || (file.md5.is_empty() && file.last_op_time.is_empty()) {
            return None;
        }
        Some(Self {
            id: file.id,
            name: file.name,
            size: file.size,
            md5: file.md5,
            modified: file.last_op_time,
        })
    }
}

struct PreviewFile {
    key: Option<PreviewKey>,
    path: PathBuf,
    original: Option<PreviewStamp>,
}

#[derive(PartialEq, Eq)]
struct PreviewStamp {
    size: u64,
    modified: std::time::SystemTime,
    created: Option<std::time::SystemTime>,
}

fn preview_stamp(path: &Path) -> Option<PreviewStamp> {
    let metadata = path.symlink_metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    Some(PreviewStamp {
        size: metadata.len(),
        modified: metadata.modified().ok()?,
        created: metadata.created().ok(),
    })
}

impl PreviewFile {
    fn new(key: Option<PreviewKey>, path: PathBuf) -> Self {
        let original = preview_stamp(&path);
        Self {
            key,
            path,
            original,
        }
    }

    fn size(&self) -> u64 {
        self.original.as_ref().map_or(0, |m| m.size)
    }

    fn unchanged(&self) -> bool {
        self.original.is_some() && preview_stamp(&self.path) == self.original
    }

    fn verify_size(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.original.is_some(), "File metadata unavailable");
        if let Some(key) = &self.key {
            anyhow::ensure!(
                key.size <= 0 || key.size as u64 == self.size(),
                "Unexpected size: {}/{}",
                self.size(),
                key.size
            );
        }
        Ok(())
    }
}

impl Drop for PreviewFile {
    fn drop(&mut self) {
        // 若外部程序已保存编辑、替换文件或元数据不可读，保留用户副本。
        if self.unchanged() {
            remove_preview(&self.path);
        }
    }
}

fn remove_preview(path: &Path) {
    // 仅移除本次创建的文件和空目录，保留外部程序创建的其它文件。
    let _ = std::fs::remove_file(path);
    if let Some(dir) = path.parent() {
        let _ = std::fs::remove_dir(dir);
    }
}

#[derive(Default)]
pub(super) struct PreviewCache(VecDeque<Arc<PreviewFile>>);

impl PreviewCache {
    fn find(&mut self, key: Option<&PreviewKey>) -> Option<Arc<PreviewFile>> {
        let key = key?;
        let index = self
            .0
            .iter()
            .position(|item| item.key.as_ref() == Some(key))?;
        let item = self.0.remove(index)?;
        if !item.unchanged() {
            return None;
        }
        self.0.push_back(Arc::clone(&item));
        Some(item)
    }

    fn remember(&mut self, file: Arc<PreviewFile>) {
        // 至少保留刚交给系统程序的文件，即使它本身已超过缓存预算。
        const LIMIT: u64 = 512 * 1024 * 1024;
        let mut bytes = self
            .0
            .iter()
            .fold(file.size(), |sum, f| sum.saturating_add(f.size()));
        while self.0.len() >= 8 || bytes > LIMIT {
            let Some(old) = self.0.pop_front() else { break };
            bytes = bytes.saturating_sub(old.size());
        }
        self.0.push_back(file);
    }
}

struct PartialPreview(PathBuf);

impl Drop for PartialPreview {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            remove_preview(&self.0);
        }
    }
}

/// 分块写入独占的临时目录。失败、取消或响应截断都只留下可回收的临时文件，
/// 只有在完整写入后才发布最终路径。成功路径由 PreviewFile 接管。
pub(super) async fn download_preview(
    client: &reqwest::Client,
    url: &str,
    name: &str,
    temp_root: &Path,
) -> anyhow::Result<PathBuf> {
    let mut resp = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(reqwest::Error::without_url)?;
    anyhow::ensure!(
        resp.status() == reqwest::StatusCode::OK,
        "HTTP {}",
        resp.status()
    );
    let expected = resp.content_length();
    let dir = temp_root.join(format!("tianyi-preview-{}", uuid::Uuid::new_v4()));
    let builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    builder.create(&dir)?;
    let mut partial = PartialPreview(dir.join(".download.part"));
    // 只带入扩展名供系统匹配查看器，不让云端文件名进入系统启动命令。
    let mut path = dir.join("preview");
    if let Some(ext) = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .filter(|ext| ext.len() <= 24 && ext.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        path.set_extension(ext);
    }
    let file = tokio::fs::File::from_std(std::fs::File::create_new(&partial.0)?);
    let mut out = BufWriter::with_capacity(64 * 1024, file);
    let mut written = 0u64;
    while let Some(block) = resp.chunk().await.map_err(reqwest::Error::without_url)? {
        for bytes in block.chunks(64 * 1024) {
            out.write_all(bytes).await?;
        }
        written += block.len() as u64;
    }
    out.flush().await?;
    drop(out);
    if let Some(len) = expected {
        anyhow::ensure!(written == len, "Unexpected size: {written}/{len}");
    }
    std::fs::rename(&partial.0, &path)?;
    partial.0.clear();
    Ok(path)
}

/// 需要用户确认后才执行的动作
///
/// 危险操作不直接执行：先落到这里，由 UI 的对话框回传确认或取消。
pub(super) enum PendingConfirm {
    DeleteFiles(Vec<FileObject>),
}

/// 路径栈只存已进入的子目录，根目录固定占据面包屑第 0 项。
fn folder_at_depth(stack: &[(String, String)], depth: usize) -> Option<&str> {
    match depth {
        0 => Some(ROOT_FOLDER_ID),
        n => stack.get(n - 1).map(|(id, _)| id.as_str()),
    }
}

fn file_entry(f: &FileObject, selected: bool) -> FileEntry {
    let (kind, kind_text) = if f.is_dir {
        ("folder", t("kind.folder"))
    } else {
        let file_kind = file::classify(&f.name);
        let kind = match file_kind {
            FileKind::Image => "image",
            FileKind::Video => "video",
            FileKind::Audio => "audio",
            FileKind::Pdf => "pdf",
            FileKind::Text => "text",
            FileKind::Archive | FileKind::Torrent => "archive",
            FileKind::Office => "office",
            FileKind::Other => "other",
        };
        (kind, crate::i18n::label_kind(file_kind))
    };
    FileEntry {
        id: f.id.as_str().into(),
        name: f.name.as_str().into(),
        size: f.size as i32,
        size_text: if f.is_dir {
            "—".to_string()
        } else {
            file::format_size(f.size.max(0) as u64)
        }
        .into(),
        is_dir: f.is_dir,
        modified: file::format_datetime(&f.last_op_time).into(),
        kind: kind.into(),
        kind_text: kind_text.into(),
        selected,
    }
}

#[cfg(test)]
pub(super) fn files_to_entries(files: &[FileObject], selected: &HashSet<String>) -> Vec<FileEntry> {
    files
        .iter()
        .map(|f| file_entry(f, selected.contains(&f.id)))
        .collect()
}

/// Shift 范围选择：返回锚点到目标之间（含两端）的 id 列表，按显示顺序
///
/// 锚点或目标已不在当前列表中时返回 None，调用方退化为单选。
pub fn range_selection(rows: &[FileObject], anchor: &str, target: &str) -> Option<Vec<String>> {
    let from = rows.iter().position(|f| f.id == anchor)?;
    let to = rows.iter().position(|f| f.id == target)?;
    let (lo, hi) = if from <= to { (from, to) } else { (to, from) };
    Some(rows[lo..=hi].iter().map(|f| f.id.clone()).collect())
}

/// 「从基准下标移动 delta 步」→ 目标下标（钳制在 `0..len`）
///
/// 抽成纯函数是为了让钳制规则能被表驱动测试钉住：六个键里有四个
/// （Home / End / PageUp / PageDown）本质都是"一个大 delta"，
/// 边界行为全集中在这一处，不必让每个按键各自判一次越界。
///
/// * `len == 0` 或 `delta == 0` → `None`：没有可移动的目标，调用方直接返回
/// * `base == None`（还没建立锚点，或锚点已被刷新掉）：
///   - `delta > 0` 视作"从第 0 行之前出发"，于是 +1 落到第 0 行；
///   - `delta < 0` 视作"从最后一行之后出发"，于是 -1 落到最后一行。
///
///   少了这一条，第一次按方向键会跳过首行（或尾行）——纯键盘用户第一步就丢一行。
/// * 其余情况把 `base + delta` 钳进 `[0, len-1]`
pub(super) fn moved_index(len: usize, base: Option<usize>, delta: i32) -> Option<usize> {
    if len == 0 || delta == 0 {
        return None;
    }
    let base = match base {
        Some(i) => i.min(len - 1) as i64,
        None if delta > 0 => -1,
        None => len as i64,
    };
    Some((base + delta as i64).clamp(0, len as i64 - 1) as usize)
}

/// 选中行在 `rows` 里的下标（-1 = 没有可跟随的行）
///
/// 优先取**锚点**：Shift 扩选之后选中集是一整段区间，用户的视觉参照是锚点那一端，
/// 每次刷新都跳到区间另一端会让视口来回弹。锚点不在选中集里（例如 Ctrl 点掉了
/// 锚点自己）或锚点为空时，退化为"选中集里显示顺序最靠前的一项"。
fn selection_index(rows: &[FileObject], anchor: &str, selected: &HashSet<usize>) -> i32 {
    let mut first = None;
    for &i in selected {
        if !anchor.is_empty() && rows[i].id == anchor {
            return i as i32;
        }
        first = Some(i.min(first.unwrap_or(i)));
    }
    first.map_or(-1, |i| i as i32)
}

/// 排序键的显示名称（状态栏提示用）
fn sort_label(key: i32) -> &'static str {
    match key {
        1 => t("status.sort_size"),
        2 => t("status.sort_mtime"),
        _ => t("status.sort_name"),
    }
}

/// 取消加载后的列表状态归一
///
/// 有已就绪的行就回到 `ready`（不把刚到手的内容被"取消"藏起来），否则 `empty`
/// （交给空状态去说明这里没有内容）。
///
/// 抽成独立函数是为了能单测：`cancel_loading` 本身要碰 UI 状态与 `Arc<Controller>`，
/// 而"归一到哪个状态"是它唯一的纯逻辑分支。
fn cancelled_list_state(row_count: usize) -> &'static str {
    if row_count == 0 {
        "empty"
    } else {
        "ready"
    }
}

/// 按指定列排序：文件夹始终排在文件前面，组内按列比较
///
/// * 名称：忽略大小写比较，完全相同再按原始字节比较，保证顺序稳定
/// * 大小：数值比较
/// * 修改时间：沿用接口返回的原始时间串（`yyyy-MM-dd HH:mm:ss`），空值始终排在最后
pub fn sort_files(rows: &mut [FileObject], key: i32, asc: bool) {
    rows.sort_by(|a, b| {
        let dir_ord = b.is_dir.cmp(&a.is_dir); // 文件夹（true）在前
        if dir_ord != std::cmp::Ordering::Equal {
            return dir_ord;
        }
        let ord = match key {
            1 => a.size.cmp(&b.size),
            2 => match (a.last_op_time.is_empty(), b.last_op_time.is_empty()) {
                (true, true) => std::cmp::Ordering::Equal,
                (true, false) => return std::cmp::Ordering::Greater,
                (false, true) => return std::cmp::Ordering::Less,
                (false, false) => a.last_op_time.cmp(&b.last_op_time),
            },
            _ => {
                let la = a.name.to_lowercase();
                let lb = b.name.to_lowercase();
                la.cmp(&lb).then_with(|| a.name.cmp(&b.name))
            }
        };
        if asc {
            ord
        } else {
            ord.reverse()
        }
    });
}

// 文件名消毒已下沉到 tianyi-core：GUI 的下载落盘与 CLI 的下载落盘必须用同一套规则，
// 否则同一个云端文件名在两个前端会落成两个不同的本地名字。
pub(super) use tianyi_core::cloudpath::sanitize_file_name;

/// 取消重命名后要写回 UI 的 (renaming-id, 状态栏文案)
///
/// 抽成纯函数，让"取消之后 renaming-id 必定为空"这条约定能被单元测试钉住：
/// 重命名输入框原本只有 accepted 一个出口，Esc 必须走同一条清空路径。
pub(super) fn rename_cancelled_state() -> (SharedString, &'static str) {
    (SharedString::default(), t("status.rename_canceled"))
}

/// 把直链列表拼成一段多行文本（每行一条，无尾随换行）
///
/// 0 条 → 空串；N 条 → 用 `\n` 连接。`\n` 而不是 `\r\n`：粘贴到下载工具
/// （IDM / aria2 / Motrix 等）时两种都认，而 `\r` 在部分工具里会被当成链接的一部分。
pub(super) fn join_links(links: &[DirectLink]) -> String {
    links
        .iter()
        .map(|link| link.url.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn link_error(error: tianyi_core::Error) -> String {
    match error {
        tianyi_core::Error::Http(error) => error.without_url().to_string(),
        tianyi_core::Error::HttpStatus { status, .. } => format!("HTTP {status}"),
        other => {
            let message = other.to_string();
            if message.contains("://") {
                return "API".into();
            }
            message
        }
    }
}

fn link_notice(
    count: usize,
    copy: anyhow::Result<()>,
    failure: Option<String>,
) -> (&'static str, String) {
    let (mut kind, mut message) = match copy {
        Ok(()) if count == 1 => ("success", t("toast.link_copied").to_owned()),
        Ok(()) => ("success", tf("toast.links_copied", &[("count", &count)])),
        Err(error) => (
            "error",
            format!(
                "{} · {}",
                tf("error.copy_failed", &[("e", &error)]),
                tf("toast.links_extracted", &[("ok", &count)])
            ),
        ),
    };
    if let Some(error) = failure {
        kind = "error";
        message.push_str(" · ");
        message.push_str(&error);
    }
    (kind, message)
}

/// 只放行 http(s)：直链一定是这两者，其它 scheme 交给系统打开只会扩大攻击面
fn is_openable_url(url: &str) -> bool {
    let url = url.trim();
    url.starts_with("http://") || url.starts_with("https://")
}

/// 用系统默认浏览器打开一个 URL
///
/// 不能复用 `tianyi_core::file::open_with_system`：它按“文件路径”处理参数，Windows 上
/// 会把 `/` 换成 `\`（`https://host/a/b` → `https:\\host\a\b`），URL 会打不开。这里按
/// “URL 交给系统打开程序”单独实现，且刻意放在本层，不去改 core 的既有行为。
fn open_url_in_browser(url: &str) -> Result<(), String> {
    if !is_openable_url(url) {
        return Err(tf("error.invalid_link", &[("url", &"…")]));
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // 直链普遍带 `&`（查询串），cmd 会把它当成命令分隔符，所以整条 URL 必须显式
        // 加引号；`start` 又会把第一个带引号的参数当作窗口标题，因此先给一个空标题。
        let quoted = format!("\"{}\"", url.trim().replace('"', "%22"));
        let mut cmd = std::process::Command::new("cmd");
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd.args(["/C", "start", ""]).raw_arg(quoted);
        cmd.spawn()
            .map(|_| ())
            .map_err(|e| format!("launch browser: {e}"))
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("launch browser: {e}"))
    }

    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("launch browser: {e}"))
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Err("unsupported platform".to_string())
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    fn scratch() -> PathBuf {
        let root = std::env::temp_dir().join(format!("preview-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        root
    }

    async fn response(status: &str, declared: usize, actual: usize) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/file?ticket=private",
            listener.local_addr().unwrap()
        );
        let header =
            format!("HTTP/1.1 {status}\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            socket.write_all(header.as_bytes()).await.unwrap();
            let block = [0xab; 8192];
            for offset in (0..actual).step_by(block.len()) {
                socket
                    .write_all(&block[..(actual - offset).min(block.len())])
                    .await
                    .unwrap();
            }
        });
        url
    }

    fn key(id: &str, time: &str) -> Option<PreviewKey> {
        PreviewKey::from_file(FileObject {
            id: id.into(),
            name: "same.pdf".into(),
            last_op_time: time.into(),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn previews_stream_completely_and_isolate_names_and_versions() {
        let root = scratch();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let size = 3 * 65536 + 17;
        let url = response("200 OK", size, size).await;
        let first = download_preview(&client, &url, "same.pdf", &root)
            .await
            .unwrap();
        let url = response("200 OK", 1, 1).await;
        let second = download_preview(&client, &url, "same.pdf", &root)
            .await
            .unwrap();
        assert_ne!(first.parent(), second.parent());
        assert!(first.starts_with(&root));
        assert_eq!(first.extension().unwrap(), "pdf");
        assert_eq!(std::fs::read(&first).unwrap(), vec![0xab; size]);
        assert_eq!(std::fs::read(&second).unwrap(), [0xab]);
        let mut cache = PreviewCache::default();
        cache.remember(Arc::new(PreviewFile::new(key("a", "v1"), first)));
        cache.remember(Arc::new(PreviewFile::new(key("b", "v1"), second)));
        assert_eq!(
            cache.find(key("a", "v1").as_ref()).unwrap().size(),
            size as u64
        );
        assert!(cache.find(key("a", "v2").as_ref()).is_none());
        assert!(cache.find(key("c", "v1").as_ref()).is_none());
        assert!(cache.find(key("a", "").as_ref()).is_none());
        drop(cache);
        std::fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn cache_never_reuses_or_deletes_an_edited_copy_even_at_the_same_length() {
        let root = scratch();
        let path = root.join("preview.txt");
        std::fs::write(&path, "original").unwrap();
        let mut metadata = key("a", "v1").unwrap();
        metadata.size = 42;
        let file = PreviewFile::new(Some(metadata.clone()), path.clone());
        assert!(file.verify_size().is_err());
        let mut cache = PreviewCache::default();
        cache.remember(Arc::new(file));
        std::fs::write(&path, "modified").unwrap();
        // 文件系统的时间精度不同，显式写入有别于下载时间的修改时间。
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .unwrap();
        assert!(cache.find(Some(&metadata)).is_none());
        drop(cache);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "modified");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[tokio::test]
    async fn errors_and_incomplete_previews_leave_no_files_or_signed_url() {
        let root = scratch();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (status, declared, actual) in [
            ("403 Forbidden", 0, 0),
            ("206 Partial Content", 0, 0),
            ("200 OK", 128 * 1024, 65537),
        ] {
            let url = response(status, declared, actual).await;
            let error = download_preview(&client, &url, "../same.pdf", &root)
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("ticket"));
            assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        }
        std::fs::remove_dir(&root).unwrap();
    }
}

#[cfg(test)]
mod link_tests {
    use super::*;

    fn link(name: &str, url: &str) -> DirectLink {
        DirectLink {
            name: name.into(),
            url: url.into(),
        }
    }

    #[test]
    fn join_links_is_empty_when_there_is_nothing_to_copy() {
        assert_eq!(join_links(&[]), "");
    }

    #[test]
    fn link_errors_never_include_remote_response_bodies_or_urls() {
        let sensitive = "https://example.invalid/file?ticket=private".to_string();
        let error = tianyi_core::Error::HttpStatus {
            status: 404,
            body: sensitive.clone(),
        };
        assert_eq!(link_error(error), "HTTP 404");
        assert!(!link_error(tianyi_core::Error::Api(sensitive)).contains("ticket"));
    }

    #[test]
    fn extracting_links_does_not_hide_clipboard_or_partial_failures() {
        let (kind, message) = link_notice(2, Err(anyhow::anyhow!("clipboard busy")), None);
        assert_eq!(kind, "error");
        assert!(message.contains("clipboard busy"));
        assert!(message.contains(&tf("toast.links_extracted", &[("ok", &2)])));
        let (kind, message) = link_notice(1, Ok(()), Some("failed.bin".into()));
        assert_eq!(kind, "error");
        assert!(message.contains("failed.bin"));
        assert_eq!(link_notice(2, Ok(()), None).0, "success");
    }

    #[test]
    fn join_links_joins_with_single_newline_and_no_trailing_break() {
        let links = [
            link("a.bin", "https://x.test/1?a=1&b=2"),
            link("b.bin", "https://x.test/2"),
        ];
        assert_eq!(
            join_links(&links),
            "https://x.test/1?a=1&b=2\nhttps://x.test/2"
        );
        assert!(!join_links(&links).ends_with('\n'), "不能有尾随换行");
        assert!(!join_links(&links).contains('\r'), "不能用 CRLF");
    }

    #[test]
    fn is_openable_url_accepts_only_http_and_https() {
        assert!(is_openable_url("https://x.test/a"));
        assert!(is_openable_url("http://x.test/a?b=1&c=2"));
        // 前后空白被忽略（从剪贴板/配置里粘贴回来的常见形态）
        assert!(is_openable_url("  https://x.test/a  "));
        assert!(!is_openable_url(""));
        assert!(!is_openable_url("   "));
        assert!(!is_openable_url("file:///C:/Windows/win.ini"));
        assert!(!is_openable_url("javascript:alert(1)"));
        assert!(!is_openable_url("ftp://x.test/a"));
    }

    #[test]
    fn open_link_rejects_non_http_url_without_touching_the_system() {
        // 非法 scheme 必须在启动任何进程之前就被拦下（这里能返回 Err 即为证明）
        let error = open_url_in_browser("javascript:alert(1)").unwrap_err();
        assert!(!error.contains("alert(1)"));
    }
}

#[cfg(test)]
mod cancel_tests {
    use super::*;

    /// 取消不是"清空"，而是"把状态归一到当前真有的内容"。
    #[test]
    fn cancel_loading_normalizes_list_state_by_row_count() {
        assert_eq!(cancelled_list_state(0), "empty");
        assert_eq!(cancelled_list_state(1), "ready");
        assert_eq!(cancelled_list_state(8), "ready");
    }
}

#[cfg(test)]
mod move_selection_tests {
    use super::*;

    /// 钳制规则的表驱动用例：`(len, 基准下标, delta, 期望目标)`
    ///
    /// 六个按键全部折算成 delta 走这一个函数，所以这张表就是
    /// 「方向键 / Home / End / PageUp / PageDown 在边界上到底停在哪」的完整说明。
    #[test]
    fn moved_index_clamps_every_edge() {
        let cases: &[(usize, Option<usize>, i32, Option<usize>)] = &[
            // ---- 空表：任何方向都没有目标 ----
            (0, None, 1, None),
            (0, Some(0), -1, None),
            (0, None, 10, None),
            // ---- 单元素：停不出来 ----
            (1, Some(0), 1, Some(0)),
            (1, Some(0), -1, Some(0)),
            (1, None, 1, Some(0)),
            (1, None, -1, Some(0)),
            (1, Some(0), 5, Some(0)),
            // ---- 无选中时向下：+1 必须落在第 0 行（不是第 1 行） ----
            (5, None, 1, Some(0)),
            (5, None, 2, Some(1)),
            (5, None, 5, Some(4)),
            // ---- 无选中时向上：-1 必须落在最后一行 ----
            (5, None, -1, Some(4)),
            (5, None, -2, Some(3)),
            (5, None, -5, Some(0)),
            // ---- 有基准：普通上下移动 ----
            (5, Some(2), 1, Some(3)),
            (5, Some(2), -1, Some(1)),
            // ---- 越界上下：钳到两端，不 panic、不绕回 ----
            (5, Some(0), -1, Some(0)),
            (5, Some(4), 1, Some(4)),
            (5, Some(0), -10, Some(0)),
            (5, Some(4), 10, Some(4)),
            // ---- Home / End 是"大 delta"：从任意位置一步到两端 ----
            (10, Some(3), -10, Some(0)),
            (10, Some(3), 10, Some(9)),
            (10, None, -10, Some(0)),
            (10, None, 10, Some(9)),
            // ---- PageUp / PageDown 超界：钳到两端 ----
            (3, Some(0), 5, Some(2)),
            (3, Some(2), -5, Some(0)),
            // ---- delta == 0：不动，也不返回"当前行"（调用方据此早退） ----
            (5, Some(2), 0, None),
            (5, None, 0, None),
        ];
        for (len, base, delta, want) in cases {
            assert_eq!(
                moved_index(*len, *base, *delta),
                *want,
                "len={len} base={base:?} delta={delta}"
            );
        }
    }

    fn row(id: &str) -> FileObject {
        FileObject {
            id: id.to_string(),
            name: id.to_string(),
            ..Default::default()
        }
    }

    fn rows(ids: &[&str]) -> Vec<FileObject> {
        ids.iter().map(|id| row(id)).collect()
    }

    #[test]
    fn large_directory_uses_shared_rows_and_updates_selection_in_place() {
        let all = Arc::new((0..10_000).rev().map(|i| row(&i.to_string())).collect());
        let model = FileListModel::new(Arc::clone(&all));
        assert!(Arc::ptr_eq(&all, &model.rows.borrow()));
        assert_eq!(model.row_count(), 10_000);
        assert_eq!(model.update_selection(&["9999".into()], "9999"), 0);
        assert!(model.row_data(0).unwrap().selected);
        assert_eq!(model.update_selection(&["0".into()], "0"), 9999);
        assert!(!model.row_data(0).unwrap().selected);
        assert!(model.row_data(9999).unwrap().selected);
        assert!(model.row_data(10_000).is_none());
        assert_eq!(model.selected.borrow().len(), 1);
        assert!(Arc::ptr_eq(&all, &model.rows.borrow()));
    }

    #[test]
    fn refresh_preserves_selection_but_reorder_needs_a_new_index() {
        let model = FileListModel::new(Arc::new(rows(&["b", "a"])));
        model.update_selection(&["a".into()], "a");
        let mut updated = rows(&["b", "a"]);
        updated[1].name = "renamed".into();
        assert!(model.refresh(&Arc::new(updated)));
        assert!(model.row_data(1).unwrap().selected);
        assert_eq!(model.row_data(1).unwrap().name.as_str(), "renamed");
        assert!(!model.refresh(&Arc::new(rows(&["a", "b"]))));
        assert!(!model.refresh(&Arc::new(rows(&["b"]))));
    }

    /// 视口跟随取哪一行：锚点优先，锚点不可用时取显示顺序最靠前的选中项
    #[test]
    fn selection_index_prefers_the_anchor_then_the_first_selected_row() {
        let all = Arc::new(rows(&["a", "b", "c", "d", "e"]));
        let model = FileListModel::new(Arc::clone(&all));
        let set = |ids: &[&str]| {
            model.selected_indices(&ids.iter().map(|id| id.to_string()).collect::<Vec<_>>())
        };
        // 空选择：-1（UI 侧据此完全不滚动）
        assert_eq!(selection_index(&all, "c", &set(&[])), -1);
        // 锚点在选中集里：取锚点（Shift 扩选后视口跟着锚点那一端走，不来回弹）
        assert_eq!(selection_index(&all, "d", &set(&["b", "c", "d"])), 3);
        // 锚点为空：取显示顺序最靠前的选中项
        assert_eq!(selection_index(&all, "", &set(&["c", "a"])), 0);
        // 锚点已被刷新掉（不在 rows 里 / 不在选中集里）：同样退化为最靠前的选中项
        assert_eq!(selection_index(&all, "zzz", &set(&["b", "e"])), 1);
        // 选中项一个都不在 rows 里：没有可跟随的行
        assert_eq!(selection_index(&all, "zzz", &set(&["x", "y"])), -1);
    }
}

#[cfg(test)]
mod space_tests {
    use super::*;
    use crate::ui_tests::{boot, settle};

    #[test]
    fn two_download_batches_preserve_search_cursor_and_release_hidden_details() {
        let root = std::env::temp_dir().join(format!("tianyi-ui-test-{}", uuid::Uuid::new_v4()));
        let ui = boot((1180., 760.));
        let c = Controller::with_store(
            ui.as_weak(),
            Arc::new(Backend::new(ui.as_weak())),
            ConfigStore::open_at(root.clone()).unwrap(),
        );
        // 占住许可，仅验证选择位置之后的真实入队和视图更新，无网络、无系统对话框。
        let permits = c
            .transfer_permits
            .try_acquire_many(MAX_CONCURRENT_TRANSFERS as u32)
            .unwrap();
        ui.set_logged_in(true);
        ui.set_search_keyword("季度".into());
        ui.set_searching(true);
        ui.set_list_state("ready".into());
        *lock_or_recover(&c.folder_id) = "nested".into();
        c.install_rows(
            (0..100)
                .map(|i| FileObject {
                    id: i.to_string(),
                    name: format!("季度报告{i}.pdf"),
                    ..Default::default()
                })
                .collect(),
            true,
        );
        settle();
        let original = ui.get_file_list();
        for start in [51, 68] {
            c.handle_select_item(&start.to_string(), false, false);
            c.handle_move_selection(1, true);
            c.handle_move_selection(1, true);
            settle();
            assert_eq!(ui.get_selected_count(), 3);
            for file in c.targets() {
                let dest = root.join(&file.name);
                c.enqueue_download(file, dest);
            }
            c.refresh_transfers();
            settle();
            assert_eq!(*lock_or_recover(&c.folder_id), "nested");
            assert_eq!(ui.get_search_keyword(), "季度");
            assert!(ui.get_searching());
            assert_eq!(ui.get_selection_index(), start + 2);
            assert!(std::ptr::eq(original.as_any(), ui.get_file_list().as_any()));
            assert!(!ui.get_transfer_panel_open());
            assert_eq!(ui.get_transfer_list().row_count(), 0);
            assert_eq!(ui.get_active_transfer_list().row_count(), 0);
        }
        assert_eq!(ui.get_active_transfers(), 6);
        ui.set_transfer_panel_open(true);
        settle();
        assert_eq!(ui.get_active_transfer_list().row_count(), 6);
        ui.set_transfer_panel_open(false);
        ui.set_current_page(2);
        settle();
        assert_eq!(ui.get_active_transfer_list().row_count(), 0);
        assert_eq!(ui.get_transfer_list().row_count(), 6);
        ui.set_current_page(0);
        settle();
        assert_eq!(ui.get_transfer_list().row_count(), 0);
        assert_eq!(ui.get_selection_index(), 70);
        c.logout();
        settle();
        assert!(c
            .tasks
            .list()
            .iter()
            .all(|t| t.status == TaskStatus::Paused));
        assert_eq!(ui.get_file_list().row_count(), 0);
        drop(permits);
        drop(ui);
        drop(c);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn nested_folders_navigate_by_id_even_with_identical_names() {
        let stack = vec![
            ("first".into(), "资料".into()),
            ("second".into(), "资料".into()),
        ];
        assert_eq!(folder_at_depth(&stack, 0), Some(ROOT_FOLDER_ID));
        assert_eq!(folder_at_depth(&stack, stack.len() - 1), Some("first"));
        assert_eq!(folder_at_depth(&stack, 2), Some("second"));
        assert_eq!(folder_at_depth(&stack, 3), None);
    }

    /// 空操作只发生在「同一空间 + 已在根目录 + 非搜索态」这一种组合上。
    ///
    /// 反过来说：另外三条分支里任何一条成立，都必须真切换——尤其是
    /// 「同一空间但在子目录」，那是用户点导航项回根目录的正常路径，
    /// 被一起挡掉就会变成"点了没反应，还停在子目录里"。
    #[test]
    fn switch_space_is_a_noop_only_at_the_same_space_root() {
        // (当前空间, 已在根目录, 搜索态, 目标空间, 期望"必须切换")
        let cases = [
            ("personal", true, false, "personal", false), // 根目录再点一次 = 空操作
            ("family", true, false, "family", false),
            ("personal", true, true, "personal", true), // 搜索态要恢复成目录列表
            ("personal", false, false, "personal", true), // 子目录里点回根目录
            ("family", false, false, "family", true),
            ("personal", true, false, "family", true), // 换空间永远要切换
            ("family", true, false, "personal", true),
            ("personal", false, true, "family", true),
        ];
        for (cur, at_root, searching, target, want) in cases {
            assert_eq!(
                Controller::should_switch_space(cur, at_root, searching, target),
                want,
                "current={cur} at_root={at_root} searching={searching} target={target}"
            );
        }
    }
}
