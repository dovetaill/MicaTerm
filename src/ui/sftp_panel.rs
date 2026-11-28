//! Context-aware Right SFTP File Manager Panel with lazy home resolution, multi-selection,
//! 3-state right-click context menus (blank space / single item / batch), native file dialogs,
//! external OS drag-and-drop upload (`ExternalPaths`), recursive folder transfers, safe conflict
//! resolution, recursive non-empty directory deletion, and visual `chmod` / `chown` management.

use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
    notification::Notification,
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, EventEmitter, ExternalPaths,
    FocusHandle, Focusable, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, ParentElement as _, PathPromptOptions, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
    relative,
};
use tokio::sync::{mpsc, oneshot};

use crate::sftp::{
    RemoteEntry, RemoteEntryKind, SftpService, TransferDirection, TransferRecord, TransferStatus,
    UploadConflictPolicy, format_bytes, join_remote_path, parent_remote_path,
    plan_local_upload_batch, posix_sh_quote, validate_local_download_name,
};
use crate::ui::modals::{
    open_confirm_dialog, open_remote_editor_dialog, open_sftp_name_dialog,
    open_sftp_permissions_modal, open_upload_conflict_dialog,
};
use crate::ui::marquee::{MarqueeHost, MarqueeState};
use crate::ui::selection::{ListSelection, MarqueeModifierMode};
use crate::ui::theme::macos_squircle_badge;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SftpBindingKey {
    pub session_id: String,
    pub conn_epoch: u64,
}

#[derive(Clone, Debug)]
pub struct SftpTarget {
    pub binding: SftpBindingKey,
    pub dir: String,
    pub session_label: String,
}

pub enum SftpPanelEvent {
    Navigated {
        binding: SftpBindingKey,
        path: String,
    },
    FollowChanged(bool),
    CdInTerminal(String),
}

pub struct SftpPanelView {
    target: Option<SftpTarget>,
    service: Option<SftpService>,
    nav_seq: u64,
    pub follow_cwd: bool,
    pub panel_visible: bool,
    pub loading: bool,
    pub error_message: Option<String>,
    pub entries: Vec<RemoteEntry>,
    pub selection: ListSelection,
    pub marquee: MarqueeState,
    pub transfers: Vec<TransferRecord>,
    path_input: Option<Entity<InputState>>,
    focus_handle: Option<FocusHandle>,
    editor_font_family: String,
    editor_font_size: f32,
    downloads_dir: PathBuf,
    tokio_handle: tokio::runtime::Handle,
}

impl EventEmitter<SftpPanelEvent> for SftpPanelView {}

impl SftpPanelView {
    pub fn new(
        follow_cwd: bool,
        panel_visible: bool,
        editor_font_family: String,
        editor_font_size: f32,
        downloads_dir: PathBuf,
        tokio_handle: tokio::runtime::Handle,
    ) -> Self {
        Self {
            target: None,
            service: None,
            nav_seq: 0,
            follow_cwd,
            panel_visible,
            loading: false,
            error_message: None,
            entries: Vec::new(),
            selection: ListSelection::default(),
            marquee: MarqueeState::default(),
            transfers: Vec::new(),
            path_input: None,
            focus_handle: None,
            editor_font_family,
            editor_font_size,
            downloads_dir,
            tokio_handle,
        }
    }

    fn ensure_focus_handle(&mut self, window: &mut Window, cx: &mut Context<Self>) -> FocusHandle {
        self.focus_handle
            .get_or_insert_with(|| {
                cx.observe_window_activation(window, |this, window, cx| {
                    if !window.is_window_active() {
                        this.marquee.cancel();
                        cx.notify();
                    }
                })
                .detach();
                cx.focus_handle()
            })
            .clone()
    }

    pub fn set_editor_typography(&mut self, family: String, size: f32) {
        self.editor_font_family = family;
        self.editor_font_size = size;
    }

    pub fn active_transfer_count(&self) -> usize {
        self.transfers
            .iter()
            .filter(|t| matches!(t.status, TransferStatus::Queued | TransferStatus::Running))
            .count()
    }

    pub fn active_or_failed_transfer_count(&self) -> usize {
        self.transfers
            .iter()
            .filter(|t| !matches!(t.status, TransferStatus::Completed))
            .count()
    }

    pub fn has_active_or_failed_transfers(&self) -> bool {
        self.active_or_failed_transfer_count() > 0
    }

    pub fn ordered_entry_paths(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.path.clone()).collect()
    }

    pub fn selected_entries(&self) -> Vec<RemoteEntry> {
        let ordered = self.ordered_entry_paths();
        let selected_paths = self.selection.ordered_selected(&ordered);
        selected_paths
            .into_iter()
            .filter_map(|p| self.entries.iter().find(|e| e.path == p).cloned())
            .collect()
    }

    fn selection_summary(&self, selected: &HashSet<&str>) -> String {
        let mut entries = self
            .entries
            .iter()
            .filter(|entry| selected.contains(entry.path.as_str()));
        let Some(first) = entries.next() else {
            return format!("{} 个项目", self.entries.len());
        };
        if selected.len() == 1 {
            let owner = first
                .owner
                .clone()
                .or_else(|| first.uid.map(|id| id.to_string()));
            let group = first
                .group
                .clone()
                .or_else(|| first.gid.map(|id| id.to_string()));
            let permissions = if first.permissions.is_empty() {
                "--"
            } else {
                &first.permissions
            };
            return format!(
                "{permissions} · {}:{} · {}",
                owner.as_deref().unwrap_or("--"),
                group.as_deref().unwrap_or("--"),
                first.formatted_mtime()
            );
        }
        let bytes: u64 = std::iter::once(first)
            .chain(entries)
            .filter(|e| e.kind == RemoteEntryKind::File)
            .filter_map(|e| e.size_bytes)
            .sum();
        format!("已选 {} 项 · 合计 {}", selected.len(), format_bytes(bytes))
    }

    pub fn sync_session(
        &mut self,
        visible: bool,
        binding: Option<(SftpService, SftpTarget)>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let next = binding.as_ref().map(|(_, target)| target);
        fn location(t: &SftpTarget) -> (&SftpBindingKey, &str) {
            (&t.binding, &t.dir)
        }
        let reload = self.panel_visible != visible
            || self.target.as_ref().map(location) != next.map(location);
        let label_changed =
            self.target.as_ref().map(|t| &t.session_label) != next.map(|t| &t.session_label);
        self.panel_visible = visible;
        (self.service, self.target) = binding.unzip();
        if reload {
            self.load_directory(window, cx, false);
        } else if label_changed {
            cx.notify();
        }
    }

    pub fn current_path(&self) -> &str {
        self.target.as_ref().map_or("", |t| &t.dir)
    }

    fn operation_target(&self) -> Option<(SftpService, SftpTarget)> {
        self.service.clone().zip(self.target.clone())
    }

    fn shows_target(&self, target: &SftpTarget) -> bool {
        self.target
            .as_ref()
            .is_some_and(|t| t.binding == target.binding && t.dir == target.dir)
    }

    fn begin_listing(&mut self, preserve_selection: bool) {
        self.marquee.cancel();
        self.nav_seq += 1;
        self.entries.clear();
        if !preserve_selection {
            self.selection.clear();
        }
        self.error_message = None;
        self.loading = self.panel_visible && self.target.is_some();
    }

    pub fn navigate_to(
        &mut self,
        path: String,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if let Some(target) = &mut self.target {
            target.dir = path.clone();
            let binding = target.binding.clone();
            cx.emit(SftpPanelEvent::Navigated { binding, path });
            self.load_directory(window, cx, false);
        }
    }

    fn load_directory(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
        preserve_selection: bool,
    ) {
        self.begin_listing(preserve_selection);
        let cur_path = self.current_path().to_owned();
        if let Some(window) = window {
            if let Some(input) = &self.path_input {
                input.update(cx, |input, cx| {
                    input.set_value(cur_path, window, cx);
                });
            }
        } else {
            self.path_input = None;
        }

        if self.panel_visible
            && let Some((service, target)) = self.operation_target()
        {
            let seq = self.nav_seq;
            let binding = target.binding.clone();
            let requested_dir = target.dir.clone();
            let listing = self.tokio_handle.spawn(async move {
                let effective_dir = if requested_dir.is_empty() {
                    service.resolve_initial_dir().await?
                } else {
                    requested_dir
                };
                let entries = service.list_dir(&effective_dir).await?;
                Ok::<(String, Vec<RemoteEntry>), anyhow::Error>((effective_dir, entries))
            });
            cx.spawn(async move |weak, cx| {
                let result = listing.await.map_err(anyhow::Error::from).and_then(|r| r);
                let _ = weak.update(cx, |this, cx| {
                    if let Some(event) = this.finish_listing_resolved(binding, seq, result) {
                        cx.emit(event);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        cx.notify();
    }

    fn finish_listing_resolved(
        &mut self,
        binding: SftpBindingKey,
        seq: u64,
        result: anyhow::Result<(String, Vec<RemoteEntry>)>,
    ) -> Option<SftpPanelEvent> {
        if self.target.as_ref().map(|t| &t.binding) != Some(&binding) || self.nav_seq != seq {
            return None;
        }
        self.loading = false;
        match result {
            Ok((resolved_dir, entries)) => {
                if let Some(target) = &mut self.target
                    && target.dir != resolved_dir
                {
                    target.dir = resolved_dir.clone();
                    // Force path_input recreation on next render so lazy home path shows immediately
                    self.path_input = None;
                }
                self.entries = entries;
                let ordered = self.ordered_entry_paths();
                self.selection.retain_existing(&ordered);
                Some(SftpPanelEvent::Navigated {
                    binding,
                    path: resolved_dir,
                })
            }
            Err(err) => {
                self.selection.clear();
                self.error_message = Some(format!("{err:#}"));
                None
            }
        }
    }

    #[cfg(test)]
    fn finish_listing(
        &mut self,
        binding: SftpBindingKey,
        seq: u64,
        result: anyhow::Result<Vec<RemoteEntry>>,
    ) -> Option<SftpPanelEvent> {
        let dir = self.current_path().to_owned();
        self.finish_listing_resolved(binding, seq, result.map(|entries| (dir, entries)))
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load_directory(None, cx, true);
    }

    pub fn go_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(parent) = parent_remote_path(self.current_path()) {
            self.navigate_to(parent, Some(window), cx);
        }
    }

    fn report_error_for_target(
        &mut self,
        target: &SftpTarget,
        err_text: String,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.panel_visible && self.target.as_ref().map(|t| &t.binding) == Some(&target.binding) {
            self.error_message = Some(err_text);
            cx.notify();
        } else if let Some(window) = window {
            window.push_notification(
                Notification::error(format!("{}：{err_text}", target.session_label)),
                cx,
            );
        }
    }

    fn ensure_path_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(existing) = &self.path_input {
            return existing.clone();
        }
        let initial = self.current_path().to_owned();
        let input = cx.new(|cx| {
            let mut st = InputState::new(window, cx).placeholder("/远程路径（回车跳转）");
            st.set_value(initial, window, cx);
            st
        });
        cx.subscribe_in(&input, window, |this, state, ev, window, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) {
                let value = state.read(cx).value();
                let target = value.trim();
                this.navigate_to(
                    if target.is_empty() {
                        "/".into()
                    } else {
                        target.into()
                    },
                    Some(window),
                    cx,
                );
            }
        })
        .detach();
        self.path_input = Some(input.clone());
        input
    }

    fn copy_selected_paths(&self, shell_escaped: bool, cx: &mut App) {
        let entries = self.selected_entries();
        if entries.is_empty() {
            return;
        }
        let text = if shell_escaped {
            entries
                .iter()
                .map(|e| posix_sh_quote(&e.path))
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            entries
                .iter()
                .map(|e| e.path.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .path_input
            .as_ref()
            .is_some_and(|inp| inp.focus_handle(cx).is_focused(window))
        {
            return;
        }
        let ks = &event.keystroke;
        let primary = if cfg!(target_os = "macos") {
            ks.modifiers.platform && !ks.modifiers.control && !ks.modifiers.alt
        } else {
            ks.modifiers.control && !ks.modifiers.platform && !ks.modifiers.alt
        };
        match ks.key.as_str() {
            "a" if primary && !ks.modifiers.shift => {
                let ordered = self.ordered_entry_paths();
                self.selection.select_all(&ordered);
                cx.stop_propagation();
                cx.notify();
            }
            "c" if primary && !ks.modifiers.shift => {
                if !self.selection.is_empty() {
                    self.copy_selected_paths(false, cx);
                    cx.stop_propagation();
                }
            }
            "f5" if !ks.modifiers.modified() => {
                self.load_directory(Some(window), cx, true);
                cx.stop_propagation();
            }
            "delete" | "backspace" if !ks.modifiers.modified() => {
                let selected = self.selected_entries();
                if !selected.is_empty() {
                    self.confirm_delete_entries(selected, window, cx);
                    cx.stop_propagation();
                }
            }
            "escape" if !ks.modifiers.modified() => {
                if !self.selection.is_empty() {
                    self.selection.clear();
                    cx.stop_propagation();
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    pub fn trigger_upload_files(
        &mut self,
        dest_dir_override: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prompt_upload_paths(false, dest_dir_override, window, cx);
    }

    pub fn trigger_upload_folders(
        &mut self,
        dest_dir_override: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prompt_upload_paths(true, dest_dir_override, window, cx);
    }

    fn prompt_upload_paths(
        &mut self,
        folders: bool,
        dest_dir_override: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((service, target)) = self.operation_target() else {
            return;
        };
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: !folders,
            directories: folders,
            multiple: true,
            prompt: Some(
                if folders {
                    "选择要上传的文件夹"
                } else {
                    "选择要上传的文件"
                }
                .into(),
            ),
        });
        cx.spawn_in(window, async move |weak, cx| {
            let result = rx
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result);
            let _ = weak.update_in(cx, |this, window, cx| match result {
                Ok(Some(paths)) => this.enqueue_upload_paths_for_target(
                    service,
                    target,
                    paths,
                    dest_dir_override,
                    window,
                    cx,
                ),
                Ok(None) => {}
                Err(err) => window.push_notification(
                    Notification::error(format!("选择上传路径失败：{err:#}")),
                    cx,
                ),
            });
        })
        .detach();
    }

    pub fn enqueue_upload_paths(
        &mut self,
        sources: Vec<PathBuf>,
        dest_dir_override: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((service, target)) = self.operation_target() {
            self.enqueue_upload_paths_for_target(
                service,
                target,
                sources,
                dest_dir_override,
                window,
                cx,
            );
        }
    }

    fn enqueue_upload_paths_for_target(
        &mut self,
        service: SftpService,
        mut target: SftpTarget,
        sources: Vec<PathBuf>,
        dest_dir_override: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if sources.is_empty() {
            return;
        }
        if self.shows_target(&target) {
            self.error_message = None;
            cx.notify();
        }

        let rt = self.tokio_handle.clone();
        let win_handle = window.window_handle();

        cx.spawn(async move |weak, cx| {
            let service_plan = service.clone();
            if let Some(dir) = dest_dir_override {
                target.dir = dir;
            }
            let target_dir_seed = target.dir.clone();
            let plan_res = rt
                .spawn(async move {
                    let base_dir = if target_dir_seed.is_empty() {
                        service_plan.resolve_initial_dir().await?
                    } else {
                        target_dir_seed
                    };
                    let plan = plan_local_upload_batch(&sources, &base_dir).await?;
                    for dir in &plan.directories {
                        service_plan.ensure_remote_dir_all(dir).await?;
                    }
                    Ok::<(String, crate::sftp::UploadBatchPlan), anyhow::Error>((base_dir, plan))
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r);

            let (base_dir, plan) = match plan_res {
                Ok(pair) => pair,
                Err(err) => {
                    let _ = cx.update_window(win_handle, |_, window, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.finish_file_operation(
                                &target,
                                Err(err.context("准备上传失败")),
                                window,
                                cx,
                            );
                        });
                    });
                    return;
                }
            };
            target.dir = base_dir;

            if plan.files.is_empty() {
                let _ = cx.update_window(win_handle, |_, window, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.finish_file_operation(&target, Ok(()), window, cx);
                        if !plan.directories.is_empty() {
                            window.push_notification(
                                Notification::success(format!(
                                    "已在远程创建 {} 个文件夹",
                                    plan.directories.len()
                                )),
                                cx,
                            );
                        }
                    });
                });
                return;
            }

            let total_files = plan.files.len();
            let mut queued_items: Vec<(String, crate::sftp::UploadPlanItem)> =
                Vec::with_capacity(total_files);
            for item in plan.files {
                let tid = uuid::Uuid::new_v4().to_string();
                queued_items.push((tid, item));
            }

            let _ = weak.update(cx, |this, cx| {
                for (tid, item) in queued_items.iter().rev() {
                    let display_name = item
                        .remote_path
                        .strip_prefix(&format!("{}/", target.dir.trim_end_matches('/')))
                        .unwrap_or(&item.remote_path)
                        .to_string();
                    this.transfers.insert(
                        0,
                        TransferRecord {
                            id: tid.clone(),
                            session_label: target.session_label.clone(),
                            direction: TransferDirection::Upload,
                            file_name: display_name,
                            bytes_done: 0,
                            bytes_total: Some(item.size_bytes),
                            status: TransferStatus::Queued,
                        },
                    );
                }
                cx.notify();
            });

            let mut sticky_policy: Option<UploadConflictPolicy> = None;
            let mut any_succeeded = !plan.directories.is_empty();
            let mut first_error: Option<String> = None;

            for (idx, (tid, item)) in queued_items.iter().enumerate() {
                let remaining = total_files.saturating_sub(idx + 1);
                let tid_cur = tid.clone();
                let _ = weak.update(cx, |this, cx| {
                    if let Some(rec) = this.transfers.iter_mut().find(|r| r.id == tid_cur) {
                        rec.status = TransferStatus::Running;
                        cx.notify();
                    }
                });

                let effective_policy = if let Some(policy) = sticky_policy {
                    policy
                } else {
                    let svc_check = service.clone();
                    let remote_check = item.remote_path.clone();
                    let exists_res = rt
                        .spawn(async move { svc_check.remote_exists(&remote_check).await })
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|r| r);
                    match exists_res {
                        Ok(false) => UploadConflictPolicy::FailIfExists,
                        Ok(true) => {
                            let (tx, rx) = oneshot::channel();
                            let conflict_path = item.remote_path.clone();
                            let opened = cx.update_window(win_handle, |_, window, cx| {
                                open_upload_conflict_dialog(
                                    conflict_path,
                                    remaining,
                                    window,
                                    cx,
                                    tx,
                                );
                            });
                            if opened.is_err() {
                                break;
                            }
                            match rx.await {
                                Ok(Some((chosen, apply_all))) => {
                                    if apply_all {
                                        sticky_policy = Some(chosen);
                                    }
                                    chosen
                                }
                                _ => {
                                    // User cancelled remaining batch
                                    let cancelled_ids: Vec<String> = queued_items[idx..]
                                        .iter()
                                        .map(|(id, _)| id.clone())
                                        .collect();
                                    let _ = weak.update(cx, |this, cx| {
                                        this.transfers.retain(|r| {
                                            !cancelled_ids.contains(&r.id)
                                                || matches!(r.status, TransferStatus::Completed)
                                        });
                                        cx.notify();
                                    });
                                    break;
                                }
                            }
                        }
                        Err(err) => {
                            let err_str = format!("{err:#}");
                            if first_error.is_none() {
                                first_error = Some(err_str.clone());
                            }
                            let _ = weak.update(cx, |this, cx| {
                                if let Some(rec) =
                                    this.transfers.iter_mut().find(|r| r.id == tid_cur)
                                {
                                    rec.status = TransferStatus::Failed(err_str);
                                    cx.notify();
                                }
                            });
                            continue;
                        }
                    }
                };

                let (prog_tx, mut prog_rx) = mpsc::unbounded_channel::<(u64, Option<u64>)>();
                let tid_prog = tid_cur.clone();
                let weak_prog = weak.clone();
                let prog_task = cx.spawn(async move |cx| {
                    while let Some((done, total)) = prog_rx.recv().await {
                        let ok = weak_prog.update(cx, |this, cx| {
                            if let Some(rec) = this.transfers.iter_mut().find(|r| r.id == tid_prog)
                            {
                                rec.bytes_done = done;
                                rec.bytes_total = total;
                                cx.notify();
                            }
                        });
                        if ok.is_err() {
                            break;
                        }
                    }
                });

                let svc = service.clone();
                let local_path = item.local_path.clone();
                let remote_path = item.remote_path.clone();
                let res = rt
                    .spawn(async move {
                        let mut last_emit = Instant::now() - Duration::from_secs(1);
                        svc.upload_local_file_with_policy(
                            &local_path,
                            &remote_path,
                            effective_policy,
                            |done, total| {
                                let now = Instant::now();
                                if done == 0
                                    || done >= total
                                    || now.duration_since(last_emit) >= Duration::from_millis(45)
                                {
                                    last_emit = now;
                                    let _ = prog_tx.send((done, Some(total)));
                                }
                            },
                        )
                        .await
                    })
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|r| r);
                let _ = prog_task.await;

                match res {
                    Ok(bytes) => {
                        any_succeeded = true;
                        let _ = weak.update(cx, |this, cx| {
                            if let Some(rec) = this.transfers.iter_mut().find(|r| r.id == tid_cur) {
                                rec.bytes_done = bytes;
                                rec.bytes_total = Some(bytes);
                                rec.status = TransferStatus::Completed;
                                cx.notify();
                            }
                        });
                    }
                    Err(err) => {
                        let err_str = format!("{err:#}");
                        if first_error.is_none() {
                            first_error = Some(err_str.clone());
                        }
                        let _ = weak.update(cx, |this, cx| {
                            if let Some(rec) = this.transfers.iter_mut().find(|r| r.id == tid_cur) {
                                rec.status = TransferStatus::Failed(err_str);
                                cx.notify();
                            }
                        });
                    }
                }
            }

            let _ = cx.update_window(win_handle, |_, window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    if any_succeeded {
                        this.finish_file_operation(&target, Ok(()), window, cx);
                    }
                    if let Some(err) = first_error {
                        this.finish_file_operation(&target, Err(anyhow::anyhow!(err)), window, cx);
                    }
                });
            });
        })
        .detach();
    }

    fn trigger_download_single(
        &mut self,
        entry: RemoteEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if entry.kind.is_dir() {
            self.trigger_download_batch(vec![entry], window, cx);
            return;
        }
        if entry.kind == RemoteEntryKind::Other {
            self.error_message = Some("特殊设备或套接字文件不支持下载".into());
            cx.notify();
            return;
        }
        let Some((service, target)) = self.operation_target() else {
            return;
        };
        let rx = cx.prompt_for_new_path(&self.downloads_dir, Some(&entry.name));
        let rt = self.tokio_handle.clone();
        let win_handle = window.window_handle();

        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(local_path))) = rx.await else {
                return;
            };
            let tid = uuid::Uuid::new_v4().to_string();
            let fname = entry.name.clone();
            let expected = entry.size_bytes;

            let _ = weak.update(cx, |this, cx| {
                this.transfers.insert(
                    0,
                    TransferRecord {
                        id: tid.clone(),
                        session_label: target.session_label.clone(),
                        direction: TransferDirection::Download,
                        file_name: fname,
                        bytes_done: 0,
                        bytes_total: expected,
                        status: TransferStatus::Running,
                    },
                );
                cx.notify();
            });

            let (prog_tx, mut prog_rx) = mpsc::unbounded_channel::<(u64, Option<u64>)>();
            let tid_prog = tid.clone();
            let weak_prog = weak.clone();
            let prog_task = cx.spawn(async move |cx| {
                while let Some((done, total)) = prog_rx.recv().await {
                    let ok = weak_prog.update(cx, |this, cx| {
                        if let Some(rec) = this.transfers.iter_mut().find(|r| r.id == tid_prog) {
                            rec.bytes_done = done;
                            if total.is_some() {
                                rec.bytes_total = total;
                            }
                            cx.notify();
                        }
                    });
                    if ok.is_err() {
                        break;
                    }
                }
            });

            let remote_path = entry.path.clone();
            let res = rt
                .spawn(async move {
                    let mut last_emit = Instant::now() - Duration::from_secs(1);
                    service
                        .download_to_local_with_progress(&remote_path, &local_path, |done, total| {
                            let now = Instant::now();
                            let finished = total.is_some_and(|t| done >= t);
                            if done == 0
                                || finished
                                || now.duration_since(last_emit) >= Duration::from_millis(45)
                            {
                                last_emit = now;
                                let _ = prog_tx.send((done, total));
                            }
                        })
                        .await
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r);
            let _ = prog_task.await;

            let _ = cx.update_window(win_handle, |_, window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    match res {
                        Ok(bytes) => {
                            if let Some(rec) = this.transfers.iter_mut().find(|r| r.id == tid) {
                                rec.bytes_done = bytes;
                                rec.bytes_total = Some(bytes);
                                rec.status = TransferStatus::Completed;
                            }
                        }
                        Err(err) => {
                            let err_str = format!("{err:#}");
                            if let Some(rec) = this.transfers.iter_mut().find(|r| r.id == tid) {
                                rec.status = TransferStatus::Failed(err_str.clone());
                            }
                            this.report_error_for_target(&target, err_str, Some(window), cx);
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn trigger_download_batch(
        &mut self,
        entries: Vec<RemoteEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let downloadable: Vec<RemoteEntry> = entries
            .into_iter()
            .filter(|e| e.kind != RemoteEntryKind::Other)
            .collect();
        if downloadable.is_empty() {
            return;
        }
        let Some((service, target)) = self.operation_target() else {
            return;
        };
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择保存到本地的目标文件夹".into()),
        });
        let rt = self.tokio_handle.clone();
        let win_handle = window.window_handle();

        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(mut dirs))) = rx.await else {
                return;
            };
            let Some(dest_root) = dirs.pop() else {
                return;
            };

            let mut records: Vec<(String, RemoteEntry)> = Vec::with_capacity(downloadable.len());
            for entry in downloadable {
                records.push((uuid::Uuid::new_v4().to_string(), entry));
            }

            let _ = weak.update(cx, |this, cx| {
                for (tid, entry) in records.iter().rev() {
                    this.transfers.insert(
                        0,
                        TransferRecord {
                            id: tid.clone(),
                            session_label: target.session_label.clone(),
                            direction: TransferDirection::Download,
                            file_name: entry.name.clone(),
                            bytes_done: 0,
                            bytes_total: entry.size_bytes,
                            status: TransferStatus::Queued,
                        },
                    );
                }
                cx.notify();
            });

            let mut first_error: Option<String> = None;
            for (tid, entry) in records {
                let tid_cur = tid.clone();
                let _ = weak.update(cx, |this, cx| {
                    if let Some(rec) = this.transfers.iter_mut().find(|r| r.id == tid_cur) {
                        rec.status = TransferStatus::Running;
                        cx.notify();
                    }
                });

                let res = match validate_local_download_name(&entry.name) {
                    Err(err) => Err(err),
                    Ok(_) if entry.kind.is_dir() => {
                        let local_dest = dest_root.join(&entry.name);
                        let svc = service.clone();
                        let remote_path = entry.path.clone();
                        rt.spawn(async move {
                            svc.download_directory_to_local(&remote_path, &local_dest)
                                .await
                        })
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|r| r)
                    }
                    Ok(_) => {
                        let local_dest = dest_root.join(&entry.name);
                        let svc = service.clone();
                        let remote_path = entry.path.clone();
                        let (prog_tx, mut prog_rx) =
                            mpsc::unbounded_channel::<(u64, Option<u64>)>();
                        let tid_prog = tid_cur.clone();
                        let weak_prog = weak.clone();
                        let prog_task = cx.spawn(async move |cx| {
                            while let Some((done, total)) = prog_rx.recv().await {
                                let ok = weak_prog.update(cx, |this, cx| {
                                    if let Some(rec) =
                                        this.transfers.iter_mut().find(|r| r.id == tid_prog)
                                    {
                                        rec.bytes_done = done;
                                        if total.is_some() {
                                            rec.bytes_total = total;
                                        }
                                        cx.notify();
                                    }
                                });
                                if ok.is_err() {
                                    break;
                                }
                            }
                        });
                        let out = rt
                            .spawn(async move {
                                let mut last_emit = Instant::now() - Duration::from_secs(1);
                                svc.download_to_local_with_progress(
                                    &remote_path,
                                    &local_dest,
                                    |done, total| {
                                        let now = Instant::now();
                                        let finished = total.is_some_and(|t| done >= t);
                                        if done == 0
                                            || finished
                                            || now.duration_since(last_emit)
                                                >= Duration::from_millis(45)
                                        {
                                            last_emit = now;
                                            let _ = prog_tx.send((done, total));
                                        }
                                    },
                                )
                                .await
                            })
                            .await
                            .map_err(anyhow::Error::from)
                            .and_then(|r| r);
                        let _ = prog_task.await;
                        out
                    }
                };

                match res {
                    Ok(bytes) => {
                        let _ = weak.update(cx, |this, cx| {
                            if let Some(rec) = this.transfers.iter_mut().find(|r| r.id == tid_cur) {
                                rec.bytes_done = bytes;
                                rec.bytes_total = Some(bytes);
                                rec.status = TransferStatus::Completed;
                                cx.notify();
                            }
                        });
                    }
                    Err(err) => {
                        let err_str = format!("{err:#}");
                        if first_error.is_none() {
                            first_error = Some(err_str.clone());
                        }
                        let _ = weak.update(cx, |this, cx| {
                            if let Some(rec) = this.transfers.iter_mut().find(|r| r.id == tid_cur) {
                                rec.status = TransferStatus::Failed(err_str);
                                cx.notify();
                            }
                        });
                    }
                }
            }

            if let Some(err) = first_error {
                let _ = cx.update_window(win_handle, |_, window, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.report_error_for_target(&target, err, Some(window), cx);
                    });
                });
            }
        })
        .detach();
    }

    fn run_file_operation(
        &mut self,
        target: SftpTarget,
        op: impl Future<Output = anyhow::Result<()>> + Send + 'static,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let task = self.tokio_handle.spawn(op);
        cx.spawn_in(window, async move |weak, cx| {
            let result = task.await.map_err(anyhow::Error::from).and_then(|r| r);
            let _ = weak.update_in(cx, |this, window, cx| {
                this.finish_file_operation(&target, result, window, cx);
            });
        })
        .detach();
    }

    fn finish_file_operation(
        &mut self,
        target: &SftpTarget,
        result: anyhow::Result<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(()) if self.shows_target(target) => self.load_directory(Some(window), cx, true),
            Ok(()) => {}
            Err(err) if self.panel_visible && self.shows_target(target) => {
                self.error_message = Some(format!("{err:#}"));
                cx.notify();
            }
            Err(err) => window.push_notification(
                Notification::error(format!(
                    "{} · {}：{err:#}",
                    target.session_label, target.dir
                )),
                cx,
            ),
        }
    }

    pub fn prompt_create_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((service, target)) = self.operation_target() else {
            return;
        };
        if target.dir.is_empty() {
            return;
        }
        let panel = cx.entity();
        open_sftp_name_dialog(
            "新建远程文件",
            "文件名称",
            "",
            true,
            window,
            cx,
            move |name, open_editor, window, cx| {
                let remote_path = join_remote_path(&target.dir, &name);
                let file_name = name.clone();
                let service_create = service.clone();
                let target_after = target.clone();
                let panel_inner = panel.clone();
                panel.update(cx, |this, cx| {
                    let rt = this.tokio_handle.clone();
                    let create_task = rt.spawn(async move {
                        service_create.create_empty_file(&remote_path).await?;
                        Ok::<String, anyhow::Error>(remote_path)
                    });
                    cx.spawn_in(window, async move |weak, cx| {
                        let res = create_task
                            .await
                            .map_err(anyhow::Error::from)
                            .and_then(|r| r);
                        let _ = weak.update_in(cx, |this, window, cx| match res {
                            Ok(created_path) => {
                                if this.shows_target(&target_after) {
                                    this.selection.select_only(created_path.clone());
                                    this.load_directory(Some(window), cx, true);
                                }
                                if open_editor {
                                    let entry = RemoteEntry {
                                        name: file_name,
                                        path: created_path,
                                        kind: RemoteEntryKind::File,
                                        points_to_dir: false,
                                        size_bytes: Some(0),
                                        modified_unix: None,
                                        permissions: String::new(),
                                        raw_mode: Some(0o100644),
                                        uid: None,
                                        gid: None,
                                        owner: None,
                                        group: None,
                                    };
                                    let _ = &panel_inner;
                                    this.open_remote_file_editor(entry, window, cx);
                                }
                            }
                            Err(err) => {
                                this.finish_file_operation(&target_after, Err(err), window, cx)
                            }
                        });
                    })
                    .detach();
                });
            },
        );
    }

    pub fn prompt_mkdir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((service, target)) = self.operation_target() else {
            return;
        };
        if target.dir.is_empty() {
            return;
        }
        let panel = cx.entity();
        open_sftp_name_dialog(
            "新建远程文件夹",
            "文件夹名称",
            "",
            false,
            window,
            cx,
            move |name, _, window, cx| {
                let path = join_remote_path(&target.dir, &name);
                let service = service.clone();
                panel.update(cx, |this, cx| {
                    this.run_file_operation(
                        target.clone(),
                        async move { service.mkdir(&path).await },
                        window,
                        cx,
                    )
                });
            },
        );
    }

    fn prompt_rename(&mut self, entry: RemoteEntry, window: &mut Window, cx: &mut Context<Self>) {
        let Some((service, target)) = self.operation_target() else {
            return;
        };
        let panel = cx.entity();
        let initial_name = entry.name.clone();
        open_sftp_name_dialog(
            "重命名远程条目",
            "新名称",
            &initial_name,
            false,
            window,
            cx,
            move |name, _, window, cx| {
                if name == entry.name {
                    return;
                }
                let from = entry.path.clone();
                let to = join_remote_path(&target.dir, &name);
                let to_sel = to.clone();
                let service = service.clone();
                panel.update(cx, |this, cx| {
                    this.selection.select_only(to_sel);
                    this.run_file_operation(
                        target.clone(),
                        async move { service.rename(&from, &to).await },
                        window,
                        cx,
                    )
                });
            },
        );
    }

    fn prompt_permissions(
        &mut self,
        entries: Vec<RemoteEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if entries.is_empty() {
            return;
        }
        let Some((service, target)) = self.operation_target() else {
            return;
        };
        let panel = cx.entity();
        let session_label = target.session_label.clone();
        let paths: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
        open_sftp_permissions_modal(
            entries,
            session_label,
            window,
            cx,
            move |mode, owner, group, recursive, window, cx| {
                let service = service.clone();
                let paths = paths.clone();
                let target = target.clone();
                panel.update(cx, |this, cx| {
                    this.run_file_operation(
                        target,
                        async move {
                            service
                                .apply_permissions_and_ownership(
                                    &paths,
                                    mode,
                                    owner.as_deref(),
                                    group.as_deref(),
                                    recursive,
                                )
                                .await
                        },
                        window,
                        cx,
                    );
                });
            },
        );
    }

    fn confirm_delete_entries(
        &mut self,
        entries: Vec<RemoteEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if entries.is_empty() {
            return;
        }
        let Some((service, target)) = self.operation_target() else {
            return;
        };
        let panel = cx.entity();
        let dir_count = entries.iter().filter(|e| e.kind.is_dir()).count();
        let (title, msg) = if entries.len() == 1 {
            let entry = &entries[0];
            let kind_label = match entry.kind {
                RemoteEntryKind::Directory => "远程文件夹（含其内全部子文件）",
                RemoteEntryKind::Symlink => "软链接（不会删除链接指向的目标）",
                RemoteEntryKind::File => "远程文件",
                RemoteEntryKind::Other => "特殊条目",
            };
            (
                "确认删除远程条目".to_string(),
                format!(
                    "确定要永久删除 {} 上的{kind_label} `{}` 吗？此操作不可撤销。",
                    target.session_label, entry.path
                ),
            )
        } else {
            let dir_hint = if dir_count > 0 {
                format!("（含 {dir_count} 个文件夹，将递归清空删除，软链接仅移除链接本身）")
            } else {
                String::new()
            };
            let preview: Vec<&str> = entries.iter().take(4).map(|e| e.name.as_str()).collect();
            let suffix = if entries.len() > 4 { " 等" } else { "" };
            (
                format!("批量删除 {} 个条目", entries.len()),
                format!(
                    "确定永久删除 {} 上的 {} 个条目{dir_hint}吗？\n包含：{}{}。此操作不可撤销。",
                    target.session_label,
                    entries.len(),
                    preview.join("、"),
                    suffix
                ),
            )
        };

        open_confirm_dialog(title, msg, "确认删除", window, cx, move |window, cx| {
            let service = service.clone();
            let to_remove = entries.clone();
            panel.update(cx, |this, cx| {
                this.selection.clear();
                this.run_file_operation(
                    target.clone(),
                    async move {
                        service.remove_entries(&to_remove).await?;
                        Ok(())
                    },
                    window,
                    cx,
                );
            });
        });
    }

    fn open_remote_file_editor(
        &mut self,
        entry: RemoteEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if entry.kind == RemoteEntryKind::Other {
            self.error_message = Some("特殊设备或套接字文件不支持在线文本编辑".into());
            cx.notify();
            return;
        }
        let Some((service, target)) = self.operation_target() else {
            return;
        };
        let read_path = entry.path.clone();
        let rt = self.tokio_handle.clone();
        let read_service = service.clone();
        let read = rt.spawn(async move { read_service.read_text(&read_path).await });
        let family = self.editor_font_family.clone();
        let size = self.editor_font_size;
        cx.spawn_in(window, async move |weak, cx| {
            let result = read.await.map_err(anyhow::Error::from).and_then(|r| r);
            let _ = weak.update_in(cx, |this, window, cx| {
                let content = match result {
                    Ok(content) if this.shows_target(&target) => content,
                    Ok(_) => return,
                    Err(err) => return this.finish_file_operation(&target, Err(err), window, cx),
                };
                let panel = cx.weak_entity();
                open_remote_editor_dialog(
                    &entry.name,
                    &format!("{} · {}", target.session_label, entry.path),
                    &content,
                    &family,
                    size,
                    window,
                    cx,
                    move |text, cx| {
                        let target = target.clone();
                        let service = service.clone();
                        let path = entry.path.clone();
                        let write = rt.spawn(async move { service.write_text(&path, text).await });
                        let panel = panel.clone();
                        cx.spawn(async move |cx| {
                            write.await??;
                            let _ = panel.update(cx, |this, cx| {
                                if this.shows_target(&target) {
                                    this.refresh(cx);
                                }
                            });
                            Ok(())
                        })
                    },
                );
            });
        })
        .detach();
    }
}

impl MarqueeHost for SftpPanelView {
    fn marquee_selection(&mut self) -> (&mut MarqueeState, &mut ListSelection) {
        (&mut self.marquee, &mut self.selection)
    }
}

impl Focusable for SftpPanelView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.focus_handle
            .clone()
            .unwrap_or_else(|| cx.focus_handle())
    }
}

#[inline(never)]
fn render_sftp_entry_row(
    panel_ent: Entity<SftpPanelView>,
    entry: RemoteEntry,
    marquee: &MarqueeState,
    nav_seq: u64,
    is_sel: bool,
    cx: &App,
) -> AnyElement {
    let nav_dir = entry.is_navigable_dir();
    let is_real_dir = entry.kind.is_dir();
    let is_symlink = entry.kind == RemoteEntryKind::Symlink;
    let is_other = entry.kind == RemoteEntryKind::Other;
    let size_label = entry.formatted_size();
    let display_name = if is_symlink {
        format!("{} ↗", entry.name)
    } else {
        entry.name.clone()
    };

    let row_path = entry.path.clone();
    let panel_click = panel_ent.clone();
    let panel_right = panel_ent.clone();
    let panel_ctx = panel_ent.clone();
    let panel_dl = panel_ent;
    let entry_click = entry.clone();
    let entry_ctx = entry.clone();
    let entry_dl = entry.clone();

    h_flex()
        .id(SharedString::from(format!("sftp-row-{}", entry.path)))
        .group("sftp-entry")
        .on_prepaint(marquee.item_prepaint(entry.path.clone()))
        .h(px(30.0))
        .flex_shrink_0()
        .px_2p5()
        .gap_2()
        .items_center()
        .justify_between()
        .rounded(px(6.0))
        .cursor_pointer()
        .bg(if is_sel {
            cx.theme().list_active
        } else {
            cx.theme().transparent
        })
        .hover(|s| {
            if is_sel {
                s
            } else {
                s.bg(cx.theme().list_hover)
            }
        })
        .on_mouse_down(
            MouseButton::Right,
            move |_: &MouseDownEvent, window, cx| {
                // Update selection for context menu WITHOUT stopping propagation so ContextMenuExt opens cleanly
                panel_right.update(cx, |panel, cx| {
                    if panel.nav_seq == nav_seq {
                        let fh = panel.ensure_focus_handle(window, cx);
                        fh.focus(window, cx);
                        panel.selection.prepare_context_menu(&row_path);
                        cx.notify();
                    }
                });
            },
        )
        .on_click(move |ev, window, cx| {
            panel_click.update(cx, |panel, cx| {
                if panel.marquee.consume_post_drag_click() {
                    return;
                }
                if panel.nav_seq != nav_seq {
                    return;
                }
                let fh = panel.ensure_focus_handle(window, cx);
                fh.focus(window, cx);
                if ev.click_count() >= 2 {
                    panel.selection.select_only(entry_click.path.clone());
                    if nav_dir {
                        panel.navigate_to(entry_click.path.clone(), Some(window), cx);
                    } else {
                        panel.open_remote_file_editor(entry_click.clone(), window, cx);
                    }
                } else {
                    match MarqueeModifierMode::from(ev.modifiers()) {
                        MarqueeModifierMode::Additive => {
                            let ordered = panel.ordered_entry_paths();
                            panel.selection.select_range(&ordered, &entry_click.path);
                        }
                        MarqueeModifierMode::ToggleInvert => {
                            panel.selection.toggle(entry_click.path.clone());
                        }
                        MarqueeModifierMode::Replace => {
                            panel.selection.select_only(entry_click.path.clone());
                        }
                    }
                    cx.notify();
                }
            });
        })
        .context_menu(move |menu, _, cx| {
            let selected = {
                let p = panel_ctx.read(cx);
                if p.nav_seq != nav_seq {
                    return menu;
                }
                let list = p.selected_entries();
                if list.is_empty() {
                    vec![entry_ctx.clone()]
                } else {
                    list
                }
            };

            if selected.len() > 1 {
                let count = selected.len();
                let p_dl = panel_ctx.clone();
                let dl_items = selected.clone();
                let p_copy_lines = panel_ctx.clone();
                let p_copy_shell = panel_ctx.clone();
                let p_perm = panel_ctx.clone();
                let perm_items = selected.clone();
                let p_del = panel_ctx.clone();
                let del_items = selected;

                return menu
                    .item(
                        PopupMenuItem::new(format!("批量下载 {count} 项到本地目录…"))
                            .icon(LucideIcon::Download)
                            .on_click(move |_, window, cx| {
                                p_dl.update(cx, |p, cx| {
                                    p.trigger_download_batch(dl_items.clone(), window, cx)
                                });
                            }),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new(format!("复制全部路径 ({count} 行)"))
                            .icon(LucideIcon::Copy)
                            .on_click(move |_, _, cx| {
                                p_copy_lines.update(cx, |p, cx| p.copy_selected_paths(false, cx));
                            }),
                    )
                    .item(
                        PopupMenuItem::new("复制为单行 Shell 参数")
                            .icon(LucideIcon::Terminal)
                            .on_click(move |_, _, cx| {
                                p_copy_shell.update(cx, |p, cx| p.copy_selected_paths(true, cx));
                            }),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new(format!("批量修改权限与归属 ({count} 项)…"))
                            .icon(LucideIcon::Shield)
                            .on_click(move |_, window, cx| {
                                p_perm.update(cx, |p, cx| {
                                    p.prompt_permissions(perm_items.clone(), window, cx)
                                });
                            }),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new(format!("批量删除 {count} 项…"))
                            .icon(LucideIcon::Trash)
                            .on_click(move |_, window, cx| {
                                p_del.update(cx, |p, cx| {
                                    p.confirm_delete_entries(del_items.clone(), window, cx)
                                });
                            }),
                    );
            }

            let target_entry = selected.into_iter().next().unwrap_or_else(|| entry_ctx.clone());
            let p_open = panel_ctx.clone();
            let e_open = target_entry.clone();
            let p_cd = panel_ctx.clone();
            let cd_path = target_entry.path.clone();
            let p_up_f = panel_ctx.clone();
            let up_dir_f = target_entry.path.clone();
            let p_up_d = panel_ctx.clone();
            let up_dir_d = target_entry.path.clone();
            let p_dl = panel_ctx.clone();
            let e_dl = target_entry.clone();
            let p_rename = panel_ctx.clone();
            let e_rename = target_entry.clone();
            let p_perm = panel_ctx.clone();
            let e_perm = target_entry.clone();
            let p_del = panel_ctx.clone();
            let e_del = target_entry.clone();

            let full_path = target_entry.path.clone();
            let file_name = target_entry.name.clone();
            let shell_path = posix_sh_quote(&target_entry.path);

            let mut menu = if nav_dir {
                let m = menu
                    .item(
                        PopupMenuItem::new("进入目录")
                            .icon(LucideIcon::FolderOpen)
                            .on_click(move |_, window, cx| {
                                p_open.update(cx, |p, cx| {
                                    p.navigate_to(e_open.path.clone(), Some(window), cx)
                                });
                            }),
                    )
                    .item(
                        PopupMenuItem::new("在终端中 cd 到此目录")
                            .icon(LucideIcon::Terminal)
                            .on_click(move |_, _, cx| {
                                p_cd.update(cx, |_, cx| {
                                    cx.emit(SftpPanelEvent::CdInTerminal(cd_path.clone()));
                                });
                            }),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new("上传文件到此文件夹…")
                            .icon(LucideIcon::FileUp)
                            .on_click(move |_, window, cx| {
                                p_up_f.update(cx, |p, cx| {
                                    p.trigger_upload_files(Some(up_dir_f.clone()), window, cx)
                                });
                            }),
                    )
                    .item(
                        PopupMenuItem::new("上传文件夹到此文件夹…")
                            .icon(LucideIcon::FolderUp)
                            .on_click(move |_, window, cx| {
                                p_up_d.update(cx, |p, cx| {
                                    p.trigger_upload_folders(Some(up_dir_d.clone()), window, cx)
                                });
                            }),
                    );
                if is_real_dir {
                    m.item(
                        PopupMenuItem::new("下载整个文件夹…")
                            .icon(LucideIcon::FolderDown)
                            .on_click(move |_, window, cx| {
                                p_dl.update(cx, |p, cx| {
                                    p.trigger_download_batch(vec![e_dl.clone()], window, cx)
                                });
                            }),
                    )
                } else {
                    m
                }
            } else if !is_other {
                menu.item(
                    PopupMenuItem::new("在线编辑文本")
                        .icon(LucideIcon::FileText)
                        .on_click(move |_, window, cx| {
                            p_open.update(cx, |p, cx| {
                                p.open_remote_file_editor(e_open.clone(), window, cx)
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("下载到本地…")
                        .icon(LucideIcon::Download)
                        .on_click(move |_, window, cx| {
                            p_dl.update(cx, |p, cx| {
                                p.trigger_download_single(e_dl.clone(), window, cx)
                            });
                        }),
                )
            } else {
                menu
            };

            menu = menu
                .separator()
                .item(
                    PopupMenuItem::new("复制完整路径")
                        .icon(LucideIcon::Copy)
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(full_path.clone()));
                        }),
                )
                .item(PopupMenuItem::new("复制文件名").on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(file_name.clone()));
                }))
                .item(
                    PopupMenuItem::new("复制 Shell 安全路径")
                        .icon(LucideIcon::Terminal)
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(shell_path.clone()));
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("重命名…")
                        .icon(LucideIcon::Pencil)
                        .on_click(move |_, window, cx| {
                            p_rename.update(cx, |p, cx| {
                                p.prompt_rename(e_rename.clone(), window, cx)
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("修改权限与归属…")
                        .icon(LucideIcon::Shield)
                        .on_click(move |_, window, cx| {
                            p_perm.update(cx, |p, cx| {
                                p.prompt_permissions(vec![e_perm.clone()], window, cx)
                            });
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("删除…")
                        .icon(LucideIcon::Trash)
                        .on_click(move |_, window, cx| {
                            p_del.update(cx, |p, cx| {
                                p.confirm_delete_entries(vec![e_del.clone()], window, cx)
                            });
                        }),
                );
            menu
        })
        .child(
            Icon::new(if nav_dir {
                LucideIcon::Folder
            } else {
                LucideIcon::File
            })
            .small()
            .text_color(if nav_dir {
                cx.theme().primary
            } else {
                cx.theme().muted_foreground
            }),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .truncate()
                .text_xs()
                .font_weight(if nav_dir {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(cx.theme().foreground)
                .child(display_name),
        )
        .child(
            div()
                .text_xs()
                .text_right()
                .text_color(cx.theme().muted_foreground)
                .child(size_label),
        )
        .child(
            div()
                .w(px(20.0))
                .flex_shrink_0()
                .invisible()
                .group_hover("sftp-entry", |s| s.visible())
                .children((!nav_dir && !is_other).then(|| {
                    Button::new(SharedString::from(format!("dl-btn-{}", entry.path)))
                        .tab_stop(false)
                        .ghost()
                        .xsmall()
                        .compact()
                        .icon(LucideIcon::Download)
                        .tooltip("下载到本地")
                        .accessibility_label("下载到本地")
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            panel_dl.update(cx, |p, cx| {
                                if p.nav_seq == nav_seq {
                                    p.trigger_download_single(entry_dl.clone(), window, cx);
                                }
                            });
                        })
                })),
        )
        .into_any_element()
}

impl Render for SftpPanelView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.marquee.item_bounds.borrow_mut().clear();
        let focus_handle = self.ensure_focus_handle(window, cx);
        let connected = self.service.is_some();
        let cur_dir = self.current_path().to_owned();
        let has_resolved_dir = connected && !cur_dir.is_empty();
        let can_up = has_resolved_dir && parent_remote_path(&cur_dir).is_some();
        let path_input = self.ensure_path_input(window, cx);
        let follow = self.follow_cwd;
        let selected = self.selection.selected_set();
        let session_badge = self
            .target
            .as_ref()
            .map_or("未绑定 SSH 会话", |t| &t.session_label);

        let view_up = cx.entity().clone();
        let view_refresh = cx.entity().clone();
        let view_new_menu = cx.entity().clone();
        let view_upload_menu = cx.entity().clone();
        let view_clear_tx = cx.entity().clone();
        let view_dismiss_err = cx.entity().clone();

        let blank_hit_area = connected.then(|| {
            let panel_blank_click = cx.entity().clone();
            let panel_blank_ctx = cx.entity().clone();
            let blank_dir = cur_dir.clone();
            let empty_hint = !self.loading && self.error_message.is_none() && self.entries.is_empty();
            div()
                .id("sftp-blank-hit-area")
                .flex_1()
                .min_h(px(84.0))
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .on_click(move |_, window, cx| {
                    panel_blank_click.update(cx, |this, cx| {
                        if this.marquee.consume_post_drag_click() {
                            return;
                        }
                        let fh = this.ensure_focus_handle(window, cx);
                        fh.focus(window, cx);
                        if !this.selection.is_empty() {
                            this.selection.clear();
                            cx.notify();
                        }
                    });
                })
                .context_menu(move |menu, _, _| {
                    let p_new_f = panel_blank_ctx.clone();
                    let p_new_d = panel_blank_ctx.clone();
                    let p_up_f = panel_blank_ctx.clone();
                    let p_up_d = panel_blank_ctx.clone();
                    let p_ref = panel_blank_ctx.clone();
                    let p_cd = panel_blank_ctx.clone();
                    let dir_copy = blank_dir.clone();
                    let dir_cd = blank_dir.clone();
                    let dir_ready = !blank_dir.is_empty();

                    menu.item(
                        PopupMenuItem::new("新建文件…")
                            .icon(LucideIcon::FilePlus)
                            .disabled(!dir_ready)
                            .on_click(move |_, window, cx| {
                                p_new_f.update(cx, |p, cx| p.prompt_create_file(window, cx));
                            }),
                    )
                    .item(
                        PopupMenuItem::new("新建文件夹…")
                            .icon(LucideIcon::FolderPlus)
                            .disabled(!dir_ready)
                            .on_click(move |_, window, cx| {
                                p_new_d.update(cx, |p, cx| p.prompt_mkdir(window, cx));
                            }),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new("上传文件…")
                            .icon(LucideIcon::FileUp)
                            .on_click(move |_, window, cx| {
                                p_up_f.update(cx, |p, cx| p.trigger_upload_files(None, window, cx));
                            }),
                    )
                    .item(
                        PopupMenuItem::new("上传文件夹…")
                            .icon(LucideIcon::FolderUp)
                            .on_click(move |_, window, cx| {
                                p_up_d.update(cx, |p, cx| {
                                    p.trigger_upload_folders(None, window, cx)
                                });
                            }),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new("刷新目录")
                            .icon(LucideIcon::RefreshCw)
                            .on_click(move |_, window, cx| {
                                p_ref.update(cx, |p, cx| p.load_directory(Some(window), cx, true));
                            }),
                    )
                    .item(
                        PopupMenuItem::new("复制当前目录路径")
                            .icon(LucideIcon::Copy)
                            .disabled(!dir_ready)
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(dir_copy.clone()));
                            }),
                    )
                    .item(
                        PopupMenuItem::new("在终端中 cd 到此目录")
                            .icon(LucideIcon::Terminal)
                            .disabled(!dir_ready)
                            .on_click(move |_, _, cx| {
                                p_cd.update(cx, |_, cx| {
                                    cx.emit(SftpPanelEvent::CdInTerminal(dir_cd.clone()));
                                });
                            }),
                    )
                })
                .children(empty_hint.then(|| {
                    v_flex()
                        .py_6()
                        .gap_1()
                        .items_center()
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("当前远程目录为空"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground.opacity(0.75))
                                .child("拖入本地文件/文件夹上传，或右键空白处新建"),
                        )
                }))
                .into_any_element()
        });

        let list_body = if !connected {
            v_flex()
                .py_12()
                .px_4()
                .gap_3()
                .items_center()
                .child(macos_squircle_badge(
                    LucideIcon::FolderOpen,
                    cx.theme().muted_foreground,
                    38.0,
                    9.5,
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("切换到已连接的 SSH 会话即可浏览、拖拽上传并管理远程文件"),
                )
                .into_any_element()
        } else {
            let panel_ent = cx.entity().clone();
            let rows: Vec<AnyElement> = self
                .entries
                .iter()
                .cloned()
                .map(|entry| {
                    let is_sel = selected.contains(entry.path.as_str());
                    render_sftp_entry_row(
                        panel_ent.clone(),
                        entry,
                        &self.marquee,
                        self.nav_seq,
                        is_sel,
                        cx,
                    )
                })
                .collect();

            v_flex()
                .min_h_full()
                .w_full()
                .gap_0p5()
                .children((self.loading && self.entries.is_empty()).then(|| {
                    div()
                        .py_6()
                        .px_3()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("正在读取远程目录...")
                        .into_any_element()
                }))
                .children(rows)
                .children(blank_hit_area)
                .into_any_element()
        };

        v_flex()
            .id("sftp-panel-root")
            .track_focus(&focus_handle)
            .on_key_down(cx.listener(Self::handle_key_down))
            .size_full()
            .rounded(px(8.0))
            .border_1()
            .border_color(cx.theme().border)
            .overflow_hidden()
            .bg(cx.theme().sidebar)
            .when(connected, |el| {
                el.drag_over::<ExternalPaths>(|style, _, _, cx| {
                    style
                        .border_color(cx.theme().primary)
                        .bg(cx.theme().primary.opacity(0.06))
                })
                .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                    this.enqueue_upload_paths(paths.paths().to_vec(), None, window, cx);
                }))
            })
            .child(
                v_flex()
                    .px_3()
                    .pt_2p5()
                    .pb_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().sidebar_border)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .w(px(7.0))
                                            .h(px(7.0))
                                            .rounded_full()
                                            .bg(if connected {
                                                cx.theme().success
                                            } else {
                                                cx.theme().muted_foreground.opacity(0.45)
                                            }),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(cx.theme().foreground)
                                            .child(format!("SFTP · {session_badge}")),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_0p5()
                                    .items_center()
                                    .child(
                                        Button::new("sftp-follow-toggle")
                                            .tab_stop(false)
                                            .ghost()
                                            .xsmall()
                                            .compact()
                                            .selected(follow)
                                            .icon(LucideIcon::Link)
                                            .tooltip("跟随终端当前目录")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.emit(SftpPanelEvent::FollowChanged(
                                                    !this.follow_cwd,
                                                ));
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("sftp-up")
                                            .tab_stop(false)
                                            .ghost()
                                            .xsmall()
                                            .compact()
                                            .disabled(!can_up)
                                            .icon(LucideIcon::ArrowUp)
                                            .tooltip("上级目录")
                                            .on_click(move |_, window, cx| {
                                                view_up
                                                    .update(cx, |this, cx| this.go_up(window, cx));
                                            }),
                                    )
                                    .child(
                                        Button::new("sftp-refresh")
                                            .tab_stop(false)
                                            .ghost()
                                            .xsmall()
                                            .compact()
                                            .disabled(!connected)
                                            .icon(LucideIcon::RefreshCw)
                                            .tooltip("刷新目录 (F5)")
                                            .on_click(move |_, window, cx| {
                                                view_refresh.update(cx, |this, cx| {
                                                    this.load_directory(Some(window), cx, true)
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("sftp-upload")
                                            .tab_stop(false)
                                            .ghost()
                                            .xsmall()
                                            .compact()
                                            .disabled(!connected)
                                            .icon(LucideIcon::Upload)
                                            .tooltip("上传文件或文件夹（支持直接拖拽入面板）")
                                            .dropdown_menu(move |menu, _, _| {
                                                let vf = view_upload_menu.clone();
                                                let vd = view_upload_menu.clone();
                                                menu.item(
                                                    PopupMenuItem::new("上传文件…")
                                                        .icon(LucideIcon::FileUp)
                                                        .on_click(move |_, window, cx| {
                                                            vf.update(cx, |p, cx| {
                                                                p.trigger_upload_files(
                                                                    None, window, cx,
                                                                )
                                                            });
                                                        }),
                                                )
                                                .item(
                                                    PopupMenuItem::new("上传文件夹…")
                                                        .icon(LucideIcon::FolderUp)
                                                        .on_click(move |_, window, cx| {
                                                            vd.update(cx, |p, cx| {
                                                                p.trigger_upload_folders(
                                                                    None, window, cx,
                                                                )
                                                            });
                                                        }),
                                                )
                                            }),
                                    )
                                    .child(
                                        Button::new("sftp-mkdir")
                                            .tab_stop(false)
                                            .ghost()
                                            .xsmall()
                                            .compact()
                                            .disabled(!has_resolved_dir)
                                            .icon(LucideIcon::Plus)
                                            .tooltip("新建文件或文件夹")
                                            .dropdown_menu(move |menu, _, _| {
                                                let vf = view_new_menu.clone();
                                                let vd = view_new_menu.clone();
                                                menu.item(
                                                    PopupMenuItem::new("新建文件…")
                                                        .icon(LucideIcon::FilePlus)
                                                        .on_click(move |_, window, cx| {
                                                            vf.update(cx, |p, cx| {
                                                                p.prompt_create_file(window, cx)
                                                            });
                                                        }),
                                                )
                                                .item(
                                                    PopupMenuItem::new("新建文件夹…")
                                                        .icon(LucideIcon::FolderPlus)
                                                        .on_click(move |_, window, cx| {
                                                            vd.update(cx, |p, cx| {
                                                                p.prompt_mkdir(window, cx)
                                                            });
                                                        }),
                                                )
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        Input::new(&path_input)
                            .small()
                            .min_h(px(28.0))
                            .prefix(
                                Icon::new(LucideIcon::Folder)
                                    .xsmall()
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .disabled(!connected),
                    ),
            )
            .children(self.error_message.as_ref().map(|err| {
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .bg(cx.theme().danger.opacity(0.14))
                    .border_b_1()
                    .border_color(cx.theme().danger.opacity(0.3))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_xs()
                            .text_color(cx.theme().danger)
                            .child(err.clone()),
                    )
                    .child(
                        Button::new("sftp-dismiss-error")
                            .tab_stop(false)
                            .ghost()
                            .xsmall()
                            .compact()
                            .icon(LucideIcon::X)
                            .on_click(move |_, _, cx| {
                                view_dismiss_err.update(cx, |this, cx| {
                                    this.error_message = None;
                                    cx.notify();
                                });
                            }),
                    )
            }))
            .child(
                self.marquee.viewport(
                    div()
                        .id("sftp-entries-scroll")
                        .child(div().px_2().py_1p5().min_h_full().child(list_body)),
                    cx.entity(),
                    self.ordered_entry_paths().into(),
                    cx,
                ),
            )
            .child(
                h_flex()
                    .h(px(24.0))
                    .flex_shrink_0()
                    .items_center()
                    .px_3()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(self.selection_summary(&selected)),
                    ),
            )
            .children((!self.transfers.is_empty()).then(|| {
                let mut queue: Vec<_> = self.transfers.iter().collect();
                queue.sort_by_key(|t| match t.status {
                    TransferStatus::Running => 0,
                    TransferStatus::Queued => 1,
                    TransferStatus::Failed(_) => 2,
                    TransferStatus::Completed => 3,
                });
                v_flex()
                    .max_h(px(176.0))
                    .border_t_1()
                    .border_color(cx.theme().sidebar_border)
                    .bg(cx.theme().secondary.opacity(0.35))
                    .px_3()
                    .py_2()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(cx.theme().foreground)
                                    .child(format!("传输队列 ({})", self.transfers.len())),
                            )
                            .child(
                                Button::new("sftp-clear-transfers")
                                    .tab_stop(false)
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .label("清理已完成")
                                    .on_click(move |_, _, cx| {
                                        view_clear_tx.update(cx, |this, cx| {
                                            this.transfers.retain(|t| {
                                                !matches!(t.status, TransferStatus::Completed)
                                            });
                                            cx.notify();
                                        });
                                    }),
                            ),
                    )
                    .child(
                        div().w_full().min_h_0().min_w_0().overflow_y_scrollbar().child(
                            v_flex()
                                .gap_1p5()
                                .children(queue.into_iter().map(|tr| {
                                    let ratio = tr.progress_ratio();
                                    let is_running = matches!(tr.status, TransferStatus::Running);
                                    let is_failed = matches!(tr.status, TransferStatus::Failed(_));
                                    let status_text = match &tr.status {
                                        TransferStatus::Queued => {
                                            if let Some(total) = tr.bytes_total {
                                                format!("等待中 · {}", format_bytes(total))
                                            } else {
                                                "等待中".to_string()
                                            }
                                        }
                                        TransferStatus::Running => {
                                            if let Some(total) = tr.bytes_total {
                                                let pct =
                                                    (ratio.unwrap_or(0.0) * 100.0).round() as u32;
                                                format!(
                                                    "{pct}% · {} / {}",
                                                    format_bytes(tr.bytes_done),
                                                    format_bytes(total)
                                                )
                                            } else {
                                                format!("传输中 · {}", format_bytes(tr.bytes_done))
                                            }
                                        }
                                        TransferStatus::Completed => {
                                            format!("已完成 · {}", format_bytes(tr.bytes_done))
                                        }
                                        TransferStatus::Failed(e) => format!("失败: {e}"),
                                    };
                                    let dir_icon = match tr.direction {
                                        TransferDirection::Upload => LucideIcon::Upload,
                                        TransferDirection::Download => LucideIcon::Download,
                                    };
                                    let status = div()
                                        .id(SharedString::from(format!("transfer-status-{}", tr.id)))
                                        .flex_shrink_0()
                                        .max_w(px(184.0))
                                        .truncate()
                                        .text_xs()
                                        .text_color(if is_failed {
                                            cx.theme().danger
                                        } else {
                                            cx.theme().muted_foreground
                                        })
                                        .child(status_text);
                                    let status = if let TransferStatus::Failed(error) = &tr.status {
                                        let error = error.clone();
                                        status.tooltip(move |window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new(error.clone())
                                                .build(window, cx)
                                        })
                                    } else {
                                        status
                                    };
                                    let remove = matches!(
                                        tr.status,
                                        TransferStatus::Completed | TransferStatus::Failed(_)
                                    ).then(|| {
                                        let id = tr.id.clone();
                                        let panel = cx.entity();
                                        Button::new(SharedString::from(format!("remove-transfer-{id}")))
                                            .ghost()
                                            .xsmall()
                                            .compact()
                                            .icon(LucideIcon::X)
                                            .accessibility_label("移除传输记录")
                                            .tooltip("移除这条记录")
                                            .on_click(move |_, _, cx| {
                                                panel.update(cx, |p, cx| {
                                                    p.transfers.retain(|t| t.id != id);
                                                    cx.notify();
                                                });
                                            })
                                    });
                                    v_flex()
                                        .gap_1()
                                        .child(
                                            h_flex()
                                                .justify_between()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    h_flex()
                                                        .min_w_0()
                                                        .flex_1()
                                                        .gap_1p5()
                                                        .items_center()
                                                        .child(
                                                            Icon::new(dir_icon)
                                                                .xsmall()
                                                                .text_color(if is_failed {
                                                                    cx.theme().danger
                                                                } else {
                                                                    cx.theme().primary
                                                                }),
                                                        )
                                                        .child(
                                                            div()
                                                                .truncate()
                                                                .text_xs()
                                                                .text_color(cx.theme().foreground)
                                                                .child(format!(
                                                                    "{} · {}",
                                                                    tr.session_label, tr.file_name
                                                                )),
                                                        ),
                                                )
                                                .child(status)
                                                .children(remove),
                                        )
                                        .children(is_running.then(|| {
                                            let fill_pct = ratio.unwrap_or(0.15).clamp(0.03, 1.0);
                                            div()
                                                .w_full()
                                                .h(px(3.0))
                                                .rounded_full()
                                                .bg(cx.theme().border)
                                                .child(
                                                    div()
                                                        .w(relative(fill_pct))
                                                        .h_full()
                                                        .rounded_full()
                                                        .bg(cx.theme().primary),
                                                )
                                        }))
                                })),
                        ),
                    )
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::{sftp, ssh};
    #[cfg(target_os = "linux")]
    mod peer {
        include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/sftp.rs"));
    }

    fn panel() -> SftpPanelView {
        SftpPanelView::new(
            true,
            true,
            String::new(),
            14.,
            PathBuf::new(),
            tokio::runtime::Handle::current(),
        )
    }

    fn target(id: &str, epoch: u64, path: &str) -> SftpTarget {
        SftpTarget {
            binding: SftpBindingKey {
                session_id: id.into(),
                conn_epoch: epoch,
            },
            dir: path.into(),
            session_label: "同名 SSH".into(),
        }
    }

    fn file(name: &str) -> RemoteEntry {
        RemoteEntry {
            name: name.into(),
            path: format!("/{name}"),
            kind: RemoteEntryKind::File,
            points_to_dir: false,
            size_bytes: None,
            modified_unix: None,
            permissions: String::new(),
            raw_mode: None,
            uid: None,
            gid: None,
            owner: None,
            group: None,
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn upload_picker_snapshot_survives_navigation_rebinding_and_disconnect() {
        let known_hosts =
            std::env::temp_dir().join(format!("mica-upload-{}", uuid::Uuid::new_v4()));
        let service = peer::binding(&known_hosts).await;
        gpui_kit::platform::headless()
            .with_assets(gpui_kit::assets::AllAssets)
            .run(move |cx| {
                gpui_kit::init(cx);
                let (window, view) =
                    gpui_kit::open_window(Default::default(), cx, |_, cx| cx.new(|_| panel()))
                        .unwrap();
                window
                    .update(cx, |_, window, cx| {
                        view.update(cx, |p, cx| {
                            let a = target("A", 1, "/origin");
                            p.sync_session(
                                true,
                                Some((service.clone(), a.clone())),
                                Some(window),
                                cx,
                            );
                            let (origin_service, origin) = p.operation_target().unwrap();
                            p.navigate_to("/other".into(), Some(window), cx);
                            assert!(!p.shows_target(&origin));
                            p.sync_session(
                                true,
                                Some((service, target("B", 2, "/new"))),
                                Some(window),
                                cx,
                            );
                            assert_ne!(p.operation_target().unwrap().1.binding, origin.binding);
                            p.sync_session(false, None, Some(window), cx);
                            assert!(p.operation_target().is_none());
                            assert_eq!((origin.binding, origin.dir), (a.binding, a.dir));
                            assert_eq!(origin_service.configured_initial_dir(), Some("/files"));
                        });
                    })
                    .unwrap();
                cx.spawn(async |cx| cx.update(|cx| cx.quit())).detach();
            });
        std::fs::remove_file(known_hosts).unwrap();
    }

    #[tokio::test]
    async fn status_summary_shows_metadata_and_sums_only_regular_files() {
        let mut p = panel();
        let mut entry = file("a");
        entry.permissions = "-rwxr-xr-x".into();
        entry.owner = Some("dev".into());
        entry.group = Some("dev".into());
        entry.size_bytes = Some(1536);
        let mut link = file("link");
        link.kind = RemoteEntryKind::Symlink;
        link.size_bytes = Some(1024);
        p.entries = vec![entry, link];
        assert_eq!(p.selection_summary(&p.selection.selected_set()), "2 个项目");
        p.selection.select_only("/a");
        assert_eq!(
            p.selection_summary(&p.selection.selected_set()),
            "-rwxr-xr-x · dev:dev · --"
        );
        p.selection.toggle("/link");
        assert_eq!(
            p.selection_summary(&p.selection.selected_set()),
            "已选 2 项 · 合计 1.5 KB"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn detached_path_inputs_and_file_errors_follow_the_originating_directory() {
        gpui_kit::platform::headless()
            .with_assets(gpui_kit::assets::AllAssets)
            .run(|cx| {
                gpui_kit::init(cx);
                let (window, view) =
                    gpui_kit::open_window(Default::default(), cx, |_, cx| cx.new(|_| panel()))
                        .unwrap();
                window
                    .update(cx, |_, window, cx| {
                        view.update(cx, |p, cx| {
                            let a = target("A", 1, "/documents");
                            p.target = Some(a.clone());
                            p.load_directory(Some(window), cx, false);
                            let seq = p.nav_seq;
                            let input = p.ensure_path_input(window, cx);
                            assert_eq!(input.read(cx).value().as_str(), "/documents");
                            p.finish_file_operation(
                                &a,
                                Err(anyhow::anyhow!("mkdir: permission denied")),
                                window,
                                cx,
                            );
                            assert_eq!(p.nav_seq, seq);
                            p.finish_listing(a.binding.clone(), seq, Ok(vec![]));
                            assert_eq!(
                                p.error_message.as_deref(),
                                Some("mkdir: permission denied")
                            );

                            p.navigate_to("/elsewhere".into(), None, cx);
                            assert!(p.path_input.is_none());
                            let new_input = p.ensure_path_input(window, cx);
                            assert_ne!(new_input, input);
                            assert_eq!(new_input.read(cx).value().as_str(), "/elsewhere");
                            let seq = p.nav_seq;
                            p.finish_file_operation(&a, Ok(()), window, cx);
                            assert_eq!(p.nav_seq, seq);
                            p.sync_session(true, None, Some(window), cx);
                            assert!(new_input.read(cx).value().is_empty());
                            assert!(p.current_path().is_empty() && !p.loading);
                        })
                    })
                    .unwrap();
                cx.spawn(async |cx| cx.update(|cx| cx.quit())).detach();
            });
    }

    #[tokio::test]
    async fn slow_listings_cannot_replace_another_tab_directory_or_connection() {
        let mut p = panel();
        let a = target("A", 1, "/home");
        p.target = Some(a.clone());
        p.begin_listing(false);
        let slow = p.nav_seq;
        p.entries.push(file("old"));
        p.selection.select_only("/old");
        let b = target("B", 1, "/home");
        p.target = Some(b.clone());
        p.begin_listing(false);
        assert!(p.entries.is_empty() && p.selection.is_empty() && p.loading);
        assert!(!p.shows_target(&a));
        let ready = p.finish_listing(b.binding.clone(), p.nav_seq, Ok(vec![file("B-only")]));
        assert!(
            matches!(ready, Some(SftpPanelEvent::Navigated { binding, path }) if binding == b.binding && path == "/home")
        );
        assert!(
            p.finish_listing(a.binding.clone(), slow, Ok(vec![file("late-A")]))
                .is_none()
        );
        assert_eq!(p.entries, [file("B-only")]);

        let denied = target("A", 2, "/private");
        p.target = Some(denied.clone());
        p.begin_listing(false);
        let pending = p.nav_seq;
        assert!(p.finish_listing(a.binding, pending, Ok(vec![])).is_none());
        assert!(p.loading);
        assert!(
            p.finish_listing(
                denied.binding.clone(),
                pending,
                Err(anyhow::anyhow!("permission denied"))
            )
            .is_none()
        );
        assert_eq!(p.error_message.as_deref(), Some("permission denied"));
        assert!(
            p.finish_listing(denied.binding.clone(), slow, Ok(vec![file("late")]))
                .is_none()
        );
        assert_eq!(p.error_message.as_deref(), Some("permission denied"));
        assert!(!p.loading && p.entries.is_empty());

        p.target = None;
        p.begin_listing(false);
        assert_eq!(p.current_path(), "");
        assert!(
            p.finish_listing(denied.binding, pending, Ok(vec![file("late")]))
                .is_none()
        );
        assert!(!p.loading && p.entries.is_empty() && p.error_message.is_none());
    }

    #[tokio::test]
    async fn lazy_home_resolution_and_refresh_selection_retention_work() {
        let mut p = panel();
        let initial = target("S1", 1, "");
        p.target = Some(initial.clone());
        p.begin_listing(false);
        let seq = p.nav_seq;
        let ev = p.finish_listing_resolved(
            initial.binding.clone(),
            seq,
            Ok(("/home/ops".into(), vec![file("alpha"), file("beta"), file("gamma")])),
        );
        assert!(
            matches!(ev, Some(SftpPanelEvent::Navigated { path, .. }) if path == "/home/ops")
        );
        assert_eq!(p.current_path(), "/home/ops");

        p.selection.select_only("/alpha");
        p.selection.toggle("/gamma");
        assert_eq!(p.selected_entries().len(), 2);

        // Refreshing same directory preserves surviving selected items
        p.begin_listing(true);
        let refresh_seq = p.nav_seq;
        p.finish_listing_resolved(
            initial.binding,
            refresh_seq,
            Ok(("/home/ops".into(), vec![file("alpha"), file("delta")])),
        );
        let remaining: Vec<String> = p.selected_entries().into_iter().map(|e| e.path).collect();
        assert_eq!(remaining, vec!["/alpha".to_string()]);
    }
}
