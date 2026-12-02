//! Root `MicaWorkspace`: Rex × macOS Sequoia de-sidebar workspace with pinned `[⌂ 资产库]`
//! full-width `VaultView`, zero-reflow Command & Quick Connect Palette (`Cmd/Ctrl+Shift+P`),
//! zero-reflow Toolbar Snippets & Live Broadcast `Popover`, balanced 2D batch split-grid
//! orchestration, optional denoised compact left sidebar, and right SFTP File Manager.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, GlobalState, Icon, IndexPath, ResizableState,
    Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    command::{Command, CommandGroup, CommandItem, CommandState},
    h_flex, h_resizable,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
    notification::Notification,
    popover::Popover,
    resizable_panel,
    scroll::ScrollableElement as _,
    v_flex, v_resizable,
};
use gpui_kit::{
    Anchor, AnyElement, AnyView, AnyWindowHandle, App, AppContext as _, Axis, Bounds, Context,
    Decorations, Entity, FocusHandle, Focusable as _, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _,
    PathPromptOptions, Pixels, Point, Render, SharedString, StatefulInteractiveElement as _,
    StyleRefinement, Styled as _, Task, WeakEntity, WeakFocusHandle, Window, WindowControlArea,
    canvas, div, prelude::FluentBuilder as _, px,
};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use crate::storage::store::{KEY_SYNC_CONFIG, KEY_SYNC_META, KEY_SYNC_PROFILES};
use crate::sync::{
    engine::{self, RestoreMode, SnapshotListItem, SnapshotSource, SyncRound, SyncRoundOutcome},
    http_client::{SyncHttpClient, is_same_sync_target},
    local_store::{
        LocalSyncMeta, LocalSyncState, apply_merged_payload_to_local, extract_local_sync_state,
        load_or_migrate_sync_profiles,
    },
    merge::merge_vault_payloads,
    model::{
        SyncBackendSecret, SyncConfig, SyncError, SyncProviderKind, SyncSavedProfile,
        SyncSavedProfiles, SyncSnapshotBundle, SyncVaultPayload,
    },
};

use crate::domain::{
    AppSettings, CredentialStore, HostNode, HostTree, KeychainEntry, KeychainKind,
    ResolvedSshConfig, RightClickAction, SecretPayload, ShortcutAction, ShortcutChord,
    ShortcutScope, SnippetItem, SshAuthConfig, host_secret_key, keychain_secret_key, tooltip,
};
use crate::sftp::posix_sh_quote;
use crate::ssh::{
    KeyDeployOutcome, KnownHostsStore, SshHostKeyPrompt, SshSessionEvent,
    deploy_public_key_to_host, write_private_key_file_secure,
};
use crate::storage::{AppPaths, WorkspaceSnapshot, WorkspaceStore};
use crate::terminal::{
    SemanticOptions, SessionKind, TerminalSessionEntity,
    session::{SessionEntityEvent, SessionPhase},
};
use crate::ui::floating_pane::{
    FloatingBorderParticles, FloatingRect, ResizeEdge, apply_resize_delta, clamp_floating_rect,
    render_floating_pane_shell,
};
use crate::ui::marquee::{MarqueeHost, MarqueeState};
use crate::ui::modals::{
    ConnectedSessionChoice, SshHostModalInit, open_confirm_dialog, open_deploy_public_key_modal,
    open_generate_ssh_key_modal, open_keychain_modal, open_session_picker_modal,
    SettingsTab, open_settings_modal_at, open_settings_modal, open_simple_name_dialog, open_snippet_modal, open_ssh_host_modal,
};
use crate::ui::selection::ListSelection;
use crate::ui::sftp_panel::{SftpBindingKey, SftpPanelEvent, SftpPanelView, SftpTarget};
use crate::ui::sidebar::{LeftSidebar, SidebarSection};
use crate::ui::terminal_view::{PanePreferences, TerminalPaneEvent, TerminalPaneView};
use crate::ui::theme::{apply_workspace_theme, terminal_tab_chrome};
use crate::ui::theme_catalog::{
    ThemeRegistry, ThemeSpec, serialize_theme_for_path, suggested_export_filename,
};
use crate::ui::vscode_theme::{FetchedVsCodeExtension, fetch_vscode_themes};
use crate::ui::vault_view::{HostVaultLayout, SnippetTargetScope, VaultSection, VaultView};

pub const MAX_PANES_PER_TAB: usize = 6;
const SPLIT_HALF_GAP: f32 = 3.0;

pub(crate) fn spawn_ssh_host_key_prompt_bridge(
    win_h: AnyWindowHandle,
    cx: &mut App,
) -> mpsc::UnboundedSender<SshSessionEvent> {
    spawn_host_key_prompt_bridge(win_h, cx, |p| {
        (
            "验证首次连接 Git SSH 服务器指纹",
            format!(
                "连接 {}:{} 前请确认服务器主机指纹：\n{}",
                p.host, p.port, p.fingerprint
            ),
            "信任并继续",
        )
    })
}

fn spawn_host_key_prompt_bridge(
    win_h: AnyWindowHandle,
    cx: &mut App,
    labels: fn(&SshHostKeyPrompt) -> (&'static str, String, &'static str),
) -> mpsc::UnboundedSender<SshSessionEvent> {
    let (events, mut receiver) = mpsc::unbounded_channel();
    cx.spawn(async move |cx| {
        while let Some(event) = receiver.recv().await {
            if let SshSessionEvent::HostKeyPrompt(prompt) = event {
                let (title, message, confirm) = labels(&prompt);
                let (accepted, decision) = tokio::sync::oneshot::channel();
                let opened = cx.update_window(win_h, move |_, window, cx| {
                    // The dialog owns the only sender. Dismissing it drops the sender.
                    let accepted = Cell::new(Some(accepted));
                    open_confirm_dialog(title, message, confirm, window, cx, move |_, _| {
                        if let Some(reply) = accepted.take() {
                            let _ = reply.send(());
                        }
                    });
                });
                let confirmed = opened.is_ok() && decision.await.is_ok();
                let _ = prompt.decision_tx.send(confirmed);
            }
        }
    })
    .detach();
    events
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceCenterMode {
    Vault(VaultSection),
    Terminals,
}

gpui_kit::actions!(
    mica_launcher,
    [
        LauncherConfirmSplitHorizontal,
        LauncherConfirmSplitVertical,
        LauncherNextCategory,
        LauncherPrevCategory,
    ]
);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum LauncherCategory {
    #[default]
    All,
    Hosts,
    Snippets,
    Commands,
}

impl LauncherCategory {
    const ORDER: [Self; 4] = [Self::All, Self::Hosts, Self::Snippets, Self::Commands];
}

fn parse_launcher_query(raw: &str, category: LauncherCategory) -> (LauncherCategory, &str) {
    for (prefix, forced) in [
        ('@', LauncherCategory::Hosts),
        ('>', LauncherCategory::Commands),
        ('/', LauncherCategory::Snippets),
    ] {
        if let Some(query) = raw.strip_prefix(prefix) {
            return (forced, query.trim());
        }
    }
    (category, raw.trim())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteAction {
    ConnectHostTab(String),
    ConnectGroupGrid(String),
    RunSnippetActive(String),
    OpenVault(VaultSection),
    NewLocalTab,
    NewSshHost,
    NewSnippet,
    GenerateSshKey,
    ToggleLiveBroadcastAllSsh,
    ChooseLiveBroadcastSessions,
    ToggleSftpPanel,
    ToggleLeftSidebar,
    OpenSettings,
    SyncNow,
    OpenSyncSettings,
    SwitchCategory(LauncherCategory),
    LoadMoreHosts,
}

const LAUNCHER_PAGE_SIZE: usize = 50;

pub struct LauncherHostCandidate {
    id: String,
    name: String,
    name_lower: String,
    endpoint: String,
    endpoint_lower: String,
    host_lower: String,
    folder_path: String,
    folder_lower: String,
    env_tag: String,
    search_blob: String,
    recent_rank: Option<usize>,
}

impl LauncherHostCandidate {
    fn score(&self, query: &str) -> Option<usize> {
        let weight = if self.name_lower == query {
            1000
        } else if self.name_lower.starts_with(query) {
            800
        } else if self.host_lower.starts_with(query) || self.endpoint_lower.starts_with(query) {
            650
        } else if self.name_lower.contains(query) {
            500
        } else if self.host_lower.contains(query) || self.endpoint_lower.contains(query) {
            450
        } else if self.folder_lower.contains(query) {
            350
        } else if self.env_tag.contains(query) || self.search_blob.contains(query) {
            200
        } else {
            return None;
        };
        Some(
            weight
                + self
                    .recent_rank
                    .map_or(0, |rank| 12usize.saturating_sub(rank)),
        )
    }
}

pub struct LauncherSessionState {
    pub open: bool,
    pub category: LauncherCategory,
    pub raw_query: String,
    pub host_page_limit: usize,
    pub restore_focus: Option<WeakFocusHandle>,
    pub cached_hosts: Vec<LauncherHostCandidate>,
    cached_groups: Vec<(String, String, usize)>,
    pub rendered_actions: Rc<[Vec<PaletteAction>]>,
}

impl Default for LauncherSessionState {
    fn default() -> Self {
        Self {
            open: false,
            category: LauncherCategory::All,
            raw_query: String::new(),
            host_page_limit: LAUNCHER_PAGE_SIZE,
            restore_focus: None,
            cached_hosts: Vec::new(),
            cached_groups: Vec::new(),
            rendered_actions: Rc::default(),
        }
    }
}

enum LauncherEntry<'a> {
    Host(&'a LauncherHostCandidate),
    Snippet(&'a SnippetItem),
    Action(LucideIcon, SharedString, PaletteAction),
}

impl LauncherEntry<'_> {
    fn item_and_action(&self) -> (CommandItem, PaletteAction) {
        let (icon, label, action) = match self {
            Self::Host(host) => (
                LucideIcon::Server,
                format!(
                    "{}  ·  {}  ·  {}",
                    host.name, host.endpoint, host.folder_path
                )
                .into(),
                PaletteAction::ConnectHostTab(host.id.clone()),
            ),
            Self::Snippet(snip) => (
                LucideIcon::Send,
                format!("发送片段：{}", snip.title).into(),
                PaletteAction::RunSnippetActive(snip.id.clone()),
            ),
            Self::Action(icon, label, action) => (*icon, label.clone(), action.clone()),
        };
        (CommandItem::new().icon(icon).label(label), action)
    }
}

impl LauncherSessionState {
    fn cache_hosts(&mut self, tree: &HostTree, keychain: &[KeychainEntry], recent: &[String]) {
        self.cached_hosts.clear();
        self.cached_groups.clear();
        self.collect_hosts(tree, None, "", keychain, recent);
    }

    fn collect_hosts(
        &mut self,
        tree: &HostTree,
        parent: Option<&str>,
        path: &str,
        keychain: &[KeychainEntry],
        recent: &[String],
    ) {
        for node in tree.children_of(parent) {
            if let Some(cfg) = node.as_host() {
                let endpoint = cfg.effective_endpoint_label(keychain);
                let folder_path = if path.is_empty() { "未分组" } else { path };
                self.cached_hosts.push(LauncherHostCandidate {
                    id: node.id.clone(),
                    name: node.name.clone(),
                    name_lower: node.name.to_lowercase(),
                    host_lower: format!("{}:{}", cfg.host.to_lowercase(), cfg.port),
                    endpoint_lower: endpoint.to_lowercase(),
                    endpoint,
                    folder_lower: folder_path.to_lowercase(),
                    folder_path: folder_path.into(),
                    env_tag: cfg.environment_tag.to_lowercase(),
                    search_blob: cfg.remark.to_lowercase(),
                    recent_rank: recent.iter().position(|id| id == &node.id),
                });
            } else {
                let folder = if path.is_empty() {
                    node.name.clone()
                } else {
                    format!("{path} / {}", node.name)
                };
                let start = self.cached_hosts.len();
                let ix = self.cached_groups.len();
                self.cached_groups
                    .push((node.id.clone(), folder.clone(), 0));
                self.collect_hosts(tree, Some(&node.id), &folder, keychain, recent);
                self.cached_groups[ix].2 = self.cached_hosts.len() - start;
            }
        }
    }

    fn rows<'a>(
        &'a self,
        snippets: &'a [SnippetItem],
        broadcasting: bool,
    ) -> Vec<(usize, &'static str, LauncherEntry<'a>)> {
        use LauncherCategory::*;
        use LauncherEntry::{Action, Host, Snippet};
        use PaletteAction::*;

        let (category, query) = parse_launcher_query(&self.raw_query, self.category);
        let query = query.to_lowercase();
        let total = self.cached_hosts.len();
        let commands = [
            (
                LucideIcon::SquareTerminal,
                "新建本地终端标签页",
                NewLocalTab,
            ),
            (LucideIcon::Plus, "新建 SSH 主机连接…", NewSshHost),
            (
                LucideIcon::FolderOpen,
                "切换右侧 SFTP 文件管理器",
                ToggleSftpPanel,
            ),
            (
                LucideIcon::Radio,
                if broadcasting {
                    "停止实时多机键盘广播"
                } else {
                    "开启全部 SSH 实时键盘广播"
                },
                ToggleLiveBroadcastAllSsh,
            ),
            (
                LucideIcon::House,
                "打开资产库 · 主机",
                OpenVault(VaultSection::Hosts),
            ),
            (LucideIcon::SlidersHorizontal, "打开偏好设置…", OpenSettings),
            (
                LucideIcon::Sparkles,
                "生成新 SSH 密钥对 (Ed25519 / ECDSA / RSA)…",
                GenerateSshKey,
            ),
            (LucideIcon::Code, "新建命令片段…", NewSnippet),
            (
                LucideIcon::Check,
                "自定义选择实时键盘广播目标会话…",
                ChooseLiveBroadcastSessions,
            ),
            (
                LucideIcon::KeyRound,
                "打开资产库 · 身份与密钥",
                OpenVault(VaultSection::Identities),
            ),
            (
                LucideIcon::PanelLeftOpen,
                "切换左侧快捷抽屉",
                ToggleLeftSidebar,
            ),
            (LucideIcon::RefreshCw, "立即执行数据云同步", SyncNow),
            (LucideIcon::ShieldCheck, "打开数据云同步与历史备份设置…", OpenSyncSettings),
        ];
        let mut rows = Vec::new();
        let groups = self
            .cached_groups
            .iter()
            .filter(|(_, _, count)| *count >= 2);
        let grid = |(id, path, count): &(String, String, usize)| {
            Action(
                LucideIcon::LayoutGrid,
                format!("分屏网格打开整组：{path} ({count} 台)").into(),
                ConnectGroupGrid(id.clone()),
            )
        };
        if query.is_empty() && category == All {
            let mut commands = commands.into_iter();
            for (icon, label, action) in commands.by_ref().take(2) {
                rows.push((0, "快捷开始", Action(icon, label.into(), action)));
            }
            let mut recent: Vec<_> = self
                .cached_hosts
                .iter()
                .filter(|h| h.recent_rank.is_some())
                .collect();
            recent.sort_by_key(|h| h.recent_rank);
            rows.extend(recent.into_iter().take(5).map(|h| (0, "最近连接", Host(h))));
            // Leave room for four headings, the four tools and the browse action.
            let grid_slots = 18 - rows.len() - 4 - 4 - usize::from(total > 5);
            rows.extend(
                groups
                    .take(3.min(grid_slots))
                    .map(|g| (0, "常用分组编排", grid(g))),
            );
            if total > 5 {
                rows.push((
                    0,
                    "常用分组编排",
                    Action(
                        LucideIcon::Server,
                        format!("浏览全部 {total} 台主机…").into(),
                        SwitchCategory(Hosts),
                    ),
                ));
            }
            for (icon, label, action) in commands.take(4) {
                rows.push((0, "常用工具", Action(icon, label.into(), action)));
            }
            return rows;
        }
        if query.is_empty() && category == Hosts {
            let shown = total.min(self.host_page_limit);
            rows.extend(
                self.cached_hosts[..shown]
                    .iter()
                    .map(|h| (0, "SSH 主机", Host(h))),
            );
            if shown < total {
                rows.push((
                    0,
                    "SSH 主机",
                    Action(
                        LucideIcon::ChevronDown,
                        format!("加载更多主机（已显示 {shown} / {total}）…").into(),
                        LoadMoreHosts,
                    ),
                ));
            }
            return rows;
        }
        let name_score = |text: &str| {
            let text = text.to_lowercase();
            if text == query {
                Some(1000)
            } else if text.starts_with(&query) {
                Some(800)
            } else if text.contains(&query) {
                Some(500)
            } else {
                None
            }
        };
        if matches!(category, All | Hosts) {
            rows.extend(
                self.cached_hosts
                    .iter()
                    .filter_map(|h| Some((h.score(&query)?, "搜索结果", Host(h)))),
            );
        }
        if matches!(category, All | Snippets) {
            for snip in snippets {
                let score = name_score(&snip.title).or_else(|| {
                    (snip.group.to_lowercase().contains(&query)
                        || snip.command.to_lowercase().contains(&query))
                    .then_some(200)
                });
                if let Some(score) = score {
                    rows.push((score, "命令片段", Snippet(snip)));
                }
            }
        }
        if matches!(category, All | Commands) {
            for (icon, label, action) in commands {
                if let Some(score) = name_score(label) {
                    rows.push((score, "工作区命令", Action(icon, label.into(), action)));
                }
            }
            for group in groups {
                let score = name_score(&group.1)
                    .or_else(|| "分屏网格打开整组 grid".contains(&query).then_some(200));
                if let Some(score) = score {
                    rows.push((score, "分组编排", grid(group)));
                }
            }
        }
        if !query.is_empty() {
            rows.sort_by_key(|(score, _, _)| std::cmp::Reverse(*score));
            rows.truncate(LAUNCHER_PAGE_SIZE);
            for (_, heading, _) in &mut rows {
                *heading = "搜索结果";
            }
        }
        rows
    }
}

fn cached_pane_element(pane: &Entity<TerminalPaneView>) -> AnyElement {
    AnyView::from(pane.clone())
        .cached(StyleRefinement::default().size_full())
        .into_any_element()
}

fn with_gap_handle(
    group: gpui_kit::component::ResizablePanelGroup,
) -> gpui_kit::component::ResizablePanelGroup {
    group.with_handle_appearance(Rc::new(|handle, _window, cx| {
        if handle.state() == Default::default() {
            return Some(div().size_full().into_any_element());
        }
        let axis = handle.axis();
        let (length, opacity) = if handle.is_active() {
            (px(36.0), 0.82)
        } else {
            (px(22.0), 0.42)
        };
        let pill = div()
            .flex_none()
            .rounded_full()
            .bg(cx.theme().muted_foreground.opacity(opacity))
            .map(|p| match axis {
                Axis::Horizontal => p.w(px(3.0)).h(length).ml(px(-1.0)),
                Axis::Vertical => p.h(px(3.0)).w(length).mt(px(-1.0)),
            });
        Some(
            div()
                .flex_none()
                .flex()
                .map(|line| match axis {
                    Axis::Horizontal => line.w(px(1.0)).h_full().items_center(),
                    Axis::Vertical => line.h(px(1.0)).w_full().items_start().justify_center(),
                })
                .child(pill)
                .into_any_element(),
        )
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabSplitAxis {
    Horizontal,
    Vertical,
}

#[derive(Clone)]
pub struct DockAnchor {
    pub neighbor: WeakEntity<TerminalPaneView>,
    pub axis: TabSplitAxis,
    pub before: bool,
}

/// Recursive 2D split layout tree inside a single workspace tab.
#[derive(Clone)]
pub enum PaneLayoutNode {
    Leaf(Entity<TerminalPaneView>),
    Split {
        id: String,
        axis: TabSplitAxis,
        state: Entity<ResizableState>,
        children: Vec<PaneLayoutNode>,
    },
}

impl PaneLayoutNode {
    pub fn split_group(axis: TabSplitAxis, children: Vec<Self>, cx: &mut App) -> Self {
        debug_assert!(!children.is_empty());
        if children.len() == 1 {
            return children.into_iter().next().unwrap();
        }
        Self::Split {
            id: uuid::Uuid::new_v4().to_string(),
            axis,
            state: cx.new(|_| ResizableState::default()),
            children,
        }
    }

    /// Builds a balanced 2D split-pane grid for `1..=6` panes:
    /// - 1: `[1]`
    /// - 2: `[1 | 1]`
    /// - 3: `[1 | (1 / 1)]`
    /// - 4: `[(1 | 1) / (1 | 1)]` (2×2)
    /// - 5: `[(1 | 1 | 1) / (1 | 1)]`
    /// - 6: `[(1 | 1 | 1) / (1 | 1 | 1)]` (3×2)
    pub fn build_balanced_grid(panes: &[Entity<TerminalPaneView>], cx: &mut App) -> Option<Self> {
        let leaves: Vec<Self> = panes.iter().cloned().map(Self::Leaf).collect();
        match leaves.len() {
            0 => None,
            1 => leaves.into_iter().next(),
            2 => Some(Self::split_group(TabSplitAxis::Horizontal, leaves, cx)),
            3 => {
                let mut it = leaves.into_iter();
                let left = it.next().unwrap();
                let right = Self::split_group(TabSplitAxis::Vertical, it.collect(), cx);
                Some(Self::split_group(
                    TabSplitAxis::Horizontal,
                    vec![left, right],
                    cx,
                ))
            }
            4 => {
                let mut it = leaves.into_iter();
                let top = Self::split_group(
                    TabSplitAxis::Horizontal,
                    vec![it.next().unwrap(), it.next().unwrap()],
                    cx,
                );
                let bottom = Self::split_group(
                    TabSplitAxis::Horizontal,
                    vec![it.next().unwrap(), it.next().unwrap()],
                    cx,
                );
                Some(Self::split_group(
                    TabSplitAxis::Vertical,
                    vec![top, bottom],
                    cx,
                ))
            }
            _ => {
                let top_count = leaves.len().div_ceil(2);
                let mut bottom_vec = leaves;
                let top_vec: Vec<Self> = bottom_vec.drain(..top_count).collect();
                let top = Self::split_group(TabSplitAxis::Horizontal, top_vec, cx);
                let bottom = Self::split_group(TabSplitAxis::Horizontal, bottom_vec, cx);
                Some(Self::split_group(
                    TabSplitAxis::Vertical,
                    vec![top, bottom],
                    cx,
                ))
            }
        }
    }

    pub fn collect_panes(&self, out: &mut Vec<Entity<TerminalPaneView>>) {
        match self {
            Self::Leaf(pane) => out.push(pane.clone()),
            Self::Split { children, .. } => {
                for c in children {
                    c.collect_panes(out);
                }
            }
        }
    }

    fn first_leaf(&self) -> Option<Entity<TerminalPaneView>> {
        match self {
            Self::Leaf(p) => Some(p.clone()),
            Self::Split { children, .. } => children.first().and_then(Self::first_leaf),
        }
    }

    fn last_leaf(&self) -> Option<Entity<TerminalPaneView>> {
        match self {
            Self::Leaf(p) => Some(p.clone()),
            Self::Split { children, .. } => children.last().and_then(Self::last_leaf),
        }
    }

    pub fn find_dock_anchor(&self, target: &Entity<TerminalPaneView>) -> Option<DockAnchor> {
        match self {
            Self::Leaf(_) => None,
            Self::Split { axis, children, .. } => {
                if let Some(pos) = children
                    .iter()
                    .position(|child| matches!(child, Self::Leaf(p) if p == target))
                {
                    if let Some(next_node) = children.get(pos + 1)
                        && let Some(neighbor) = next_node.first_leaf()
                    {
                        return Some(DockAnchor {
                            neighbor: neighbor.downgrade(),
                            axis: *axis,
                            before: true,
                        });
                    }
                    if pos > 0
                        && let Some(prev_node) = children.get(pos - 1)
                        && let Some(neighbor) = prev_node.last_leaf()
                    {
                        return Some(DockAnchor {
                            neighbor: neighbor.downgrade(),
                            axis: *axis,
                            before: false,
                        });
                    }
                }
                for child in children {
                    if let Some(found) = child.find_dock_anchor(target) {
                        return Some(found);
                    }
                }
                None
            }
        }
    }

    pub fn split_target(
        &mut self,
        target: &Entity<TerminalPaneView>,
        axis: TabSplitAxis,
        new_pane: Entity<TerminalPaneView>,
        insert_before: bool,
        cx: &mut App,
    ) -> bool {
        match self {
            Self::Leaf(existing) => {
                if existing == target {
                    let old_leaf = Self::Leaf(existing.clone());
                    let new_leaf = Self::Leaf(new_pane);
                    let children = if insert_before {
                        vec![new_leaf, old_leaf]
                    } else {
                        vec![old_leaf, new_leaf]
                    };
                    let state = cx.new(|_| ResizableState::default());
                    *self = Self::Split {
                        id: uuid::Uuid::new_v4().to_string(),
                        axis,
                        state,
                        children,
                    };
                    true
                } else {
                    false
                }
            }
            Self::Split {
                axis: cur_axis,
                state,
                children,
                ..
            } => {
                if *cur_axis == axis
                    && let Some(pos) = children
                        .iter()
                        .position(|child| matches!(child, Self::Leaf(p) if p == target))
                {
                    let insert_ix = if insert_before { pos } else { pos + 1 };
                    children.insert(insert_ix, Self::Leaf(new_pane));
                    state.update(cx, |s, cx| {
                        if !s.sizes().is_empty() {
                            let hint = s.sizes().get(pos).copied().map(|sz| sz * 0.5);
                            s.insert_panel(hint, Some(insert_ix), cx);
                        }
                    });
                    return true;
                }
                for child in children.iter_mut() {
                    if child.split_target(target, axis, new_pane.clone(), insert_before, cx) {
                        return true;
                    }
                }
                false
            }
        }
    }

    pub fn remove_pane(self, target: &Entity<TerminalPaneView>, cx: &mut App) -> Option<Self> {
        match self {
            Self::Leaf(pane) => (&pane != target).then_some(Self::Leaf(pane)),
            Self::Split {
                id,
                axis,
                state,
                children,
            } => {
                let mut kept = Vec::with_capacity(children.len());
                let mut removed_indices = Vec::new();
                for (ix, child) in children.into_iter().enumerate() {
                    match child.remove_pane(target, cx) {
                        Some(node) => kept.push(node),
                        None => removed_indices.push(ix),
                    }
                }
                match kept.len() {
                    0 => None,
                    1 => kept.pop(),
                    _ => {
                        if !removed_indices.is_empty() {
                            state.update(cx, |s, cx| {
                                for &rm_ix in removed_indices.iter().rev() {
                                    if rm_ix < s.sizes().len() {
                                        s.remove_panel(rm_ix, cx);
                                    }
                                }
                            });
                        }
                        Some(Self::Split {
                            id,
                            axis,
                            state,
                            children: kept,
                        })
                    }
                }
            }
        }
    }

    #[inline(never)]
    pub fn render_element(&self) -> AnyElement {
        match self {
            Self::Leaf(pane) => cached_pane_element(pane),
            Self::Split {
                id,
                axis,
                state,
                children,
            } => {
                let group_id = SharedString::from(format!("split-node-{id}"));
                let count = children.len();
                match axis {
                    TabSplitAxis::Horizontal => {
                        let mut group = with_gap_handle(h_resizable(group_id)).with_state(state);
                        for (ix, child) in children.iter().enumerate() {
                            let pad_l = if ix > 0 { px(SPLIT_HALF_GAP) } else { px(0.0) };
                            let pad_r = if ix + 1 < count {
                                px(SPLIT_HALF_GAP)
                            } else {
                                px(0.0)
                            };
                            group = group.child(
                                resizable_panel().child(
                                    div()
                                        .size_full()
                                        .pl(pad_l)
                                        .pr(pad_r)
                                        .child(child.render_element()),
                                ),
                            );
                        }
                        group.into_any_element()
                    }
                    TabSplitAxis::Vertical => {
                        let mut group = with_gap_handle(v_resizable(group_id)).with_state(state);
                        for (ix, child) in children.iter().enumerate() {
                            let pad_t = if ix > 0 { px(SPLIT_HALF_GAP) } else { px(0.0) };
                            let pad_b = if ix + 1 < count {
                                px(SPLIT_HALF_GAP)
                            } else {
                                px(0.0)
                            };
                            group = group.child(
                                resizable_panel().child(
                                    div()
                                        .size_full()
                                        .pt(pad_t)
                                        .pb(pad_b)
                                        .child(child.render_element()),
                                ),
                            );
                        }
                        group.into_any_element()
                    }
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct FloatingPaneEntry {
    pub pane: Entity<TerminalPaneView>,
    pub rect: FloatingRect,
    pub collapsed: bool,
    pub dock_anchor: Option<DockAnchor>,
    pub particles: Entity<FloatingBorderParticles>,
}

pub struct WorkspaceTab {
    pub id: String,
    pub root: PaneLayoutNode,
    pub floating: Vec<FloatingPaneEntry>,
    pub active_pane: Entity<TerminalPaneView>,
    pub maximized_pane: Option<Entity<TerminalPaneView>>,
}

impl WorkspaceTab {
    pub fn new(id: String, pane: Entity<TerminalPaneView>) -> Self {
        Self {
            id,
            root: PaneLayoutNode::Leaf(pane.clone()),
            floating: Vec::new(),
            active_pane: pane,
            maximized_pane: None,
        }
    }

    pub fn from_layout(id: String, root: PaneLayoutNode, active_pane: Entity<TerminalPaneView>) -> Self {
        Self {
            id,
            root,
            floating: Vec::new(),
            active_pane,
            maximized_pane: None,
        }
    }

    pub fn tiled_panes(&self) -> Vec<Entity<TerminalPaneView>> {
        let mut out = Vec::new();
        self.root.collect_panes(&mut out);
        out
    }

    pub fn panes(&self) -> Vec<Entity<TerminalPaneView>> {
        let mut out = self.tiled_panes();
        for entry in &self.floating {
            out.push(entry.pane.clone());
        }
        out
    }

    pub fn active_pane(&self) -> Option<Entity<TerminalPaneView>> {
        debug_assert!(
            self.panes().contains(&self.active_pane),
            "WorkspaceTab.active_pane invariant violated: active_pane is missing from tab"
        );
        Some(self.active_pane.clone())
    }

    pub fn title(&self, cx: &App) -> String {
        let count = self.panes().len();
        let base = self.active_pane.read(cx).session.read(cx).tab_title();
        if count > 1 {
            format!("{base} · {count}")
        } else {
            base
        }
    }

    pub fn sync_pane_states(
        &self,
        is_tab_active: bool,
        broadcast_set: &HashSet<(String, u64)>,
        cx: &mut App,
    ) {
        let total = self.panes().len();
        let max_target = self.maximized_pane.as_ref();

        for pane in self.tiled_panes() {
            let active = pane == self.active_pane;
            let maximized = max_target == Some(&pane);
            let is_bcast = {
                let s = pane.read(cx).session.read(cx);
                matches!(s.phase, SessionPhase::Connected)
                    && broadcast_set.contains(&(s.id.clone(), s.conn_epoch))
            };
            pane.update(cx, |p, cx| {
                if p.pane_count_in_tab != total
                    || p.is_active_pane != active
                    || p.is_maximized_pane != maximized
                    || p.is_floating_pane
                    || p.is_floating_collapsed
                    || p.is_broadcast_target != is_bcast
                {
                    p.pane_count_in_tab = total;
                    p.is_active_pane = active;
                    p.is_maximized_pane = maximized;
                    p.is_floating_pane = false;
                    p.is_floating_collapsed = false;
                    p.is_broadcast_target = is_bcast;
                    cx.notify();
                }
            });
        }

        for entry in &self.floating {
            let active = entry.pane == self.active_pane;
            let maximized = max_target == Some(&entry.pane);
            let eff_collapsed = entry.collapsed && !maximized;
            let is_bcast = {
                let s = entry.pane.read(cx).session.read(cx);
                matches!(s.phase, SessionPhase::Connected)
                    && broadcast_set.contains(&(s.id.clone(), s.conn_epoch))
            };
            entry.pane.update(cx, |p, cx| {
                if p.pane_count_in_tab != total
                    || p.is_active_pane != active
                    || p.is_maximized_pane != maximized
                    || !p.is_floating_pane
                    || p.is_floating_collapsed != eff_collapsed
                    || p.is_broadcast_target != is_bcast
                {
                    p.pane_count_in_tab = total;
                    p.is_active_pane = active;
                    p.is_maximized_pane = maximized;
                    p.is_floating_pane = true;
                    p.is_floating_collapsed = eff_collapsed;
                    p.is_broadcast_target = is_bcast;
                    cx.notify();
                }
            });

            let particles_visible = is_tab_active && max_target.is_none();
            entry.particles.update(cx, |pt, cx| {
                if pt.active != active || pt.visible_in_foreground != particles_visible {
                    pt.active = active;
                    pt.visible_in_foreground = particles_visible;
                    cx.notify();
                }
            });
        }
    }
}

enum ActiveFloatingDrag {
    Move {
        tab_id: String,
        pane: Entity<TerminalPaneView>,
        start_mouse: Point<Pixels>,
        start_rect: FloatingRect,
    },
    Resize {
        tab_id: String,
        pane: Entity<TerminalPaneView>,
        edge: ResizeEdge,
        start_mouse: Point<Pixels>,
        start_rect: FloatingRect,
    },
}

#[derive(Default)]
pub struct LeftDrawerRuntime {
    pub open: bool,
    pub pinned: bool,
    pub active_popup_count: usize,
    pub hover_inside: bool,
    peek_timer: Option<Task<()>>,
    hide_timer: Option<Task<()>>,
}

impl LeftDrawerRuntime {
    pub(super) fn finish_action(&mut self, success: bool) {
        if success && !self.pinned {
            self.close();
        }
    }

    fn close(&mut self) {
        self.open = false;
        self.hover_inside = false;
        self.active_popup_count = 0;
        self.peek_timer = None;
        self.hide_timer = None;
    }
}

struct WorkspaceSftpState {
    ssh_tab: bool,
    toolbar_visible: bool,
    open: bool,
    transfer_count: usize,
    session: Option<Entity<TerminalSessionEntity>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncUiStatus {
    Disabled,
    Locked,
    Idle {
        last_sync_ms: Option<i64>,
        revision: u64,
    },
    PendingPush,
    Syncing(SharedString),
    Error(String),
}

impl SyncUiStatus {
    pub fn caption(&self) -> (LucideIcon, &'static str) {
        match self {
            Self::Disabled => (LucideIcon::Shield, "云同步"),
            Self::Locked | Self::Error(_) => (LucideIcon::TriangleAlert, "同步待处理"),
            Self::Syncing(_) => (LucideIcon::RefreshCw, "同步中…"),
            Self::Idle { .. } => (LucideIcon::ShieldCheck, "已同步"),
            Self::PendingPush => (LucideIcon::ShieldCheck, "待同步"),
        }
    }
}

enum SyncCompletion {
    Round(SyncRoundOutcome),
    Restore(engine::PreparedRestore),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SyncTimelineState {
    #[default]
    Uninitialized,
    Loading,
    Ready,
    Warning(String),
    Error(String),
}

impl SyncTimelineState {
    pub fn is_loading(&self) -> bool {
        matches!(self, Self::Loading)
    }
}

pub(super) type SyncActionCallback = Box<dyn FnOnce(Result<u64, SyncError>, &mut Window, &mut App)>;

enum SyncOperation<C = SyncActionCallback> {
    Round,
    Pair(SyncBackendSecret, Zeroizing<String>),
    Restore(SnapshotSource, RestoreMode),
    Rotate(Zeroizing<String>, Option<C>),
}

pub struct MicaWorkspace {
    pub paths: AppPaths,
    pub sync_config: SyncConfig,
    pub sync_profiles: SyncSavedProfiles,
    sync_meta: LocalSyncMeta,
    pub snippets_initialized: bool,
    local_mutation_seq: u64,
    sync_epoch: u64,
    pub last_sync_action_error: Option<String>,
    pub(super) sync_password_clear_seq: u64,
    sync_in_flight: bool,
    sync_queued_rerun: bool,
    sync_queued_manual: bool,
    sync_debounce_task: Option<Task<()>>,
    sync_poll_task: Option<Task<()>>,
    pub(super) sync_http: SyncHttpClient,
    sync_window: gpui_kit::AnyWindowHandle,
    pub sync_status: SyncUiStatus,
    pub sync_timeline: Vec<SnapshotListItem>,
    pub sync_timeline_state: SyncTimelineState,
    store: WorkspaceStore,
    pub(super) credentials: Arc<dyn CredentialStore>,
    pub(super) known_hosts: KnownHostsStore,
    tokio_handle: tokio::runtime::Handle,
    focus_handle: FocusHandle,

    pub hosts: HostTree,
    pub keychain: Vec<KeychainEntry>,
    pub snippets: Vec<SnippetItem>,
    pub recent_host_ids: Vec<String>,
    pub settings: AppSettings,

    pub center_mode: WorkspaceCenterMode,
    last_vault_section: VaultSection,
    pub vault_query: String,
    vault_search_input: Entity<InputState>,
    pub vault_host_layout: HostVaultLayout,
    pub vault_host_selection: ListSelection,
    pub vault_marquee: MarqueeState,
    pub selected_vault_identity_id: Option<String>,

    pub sidebar_section: SidebarSection,
    pub sidebar_query: String,
    pub selected_sidebar_id: Option<String>,
    sidebar_search_input: Entity<InputState>,

    pub drawer: LeftDrawerRuntime,
    pub launcher: LauncherSessionState,
    command_palette_state: Entity<CommandState>,
    toolbar_snippet_query: String,
    toolbar_snippet_search_input: Entity<InputState>,
    toolbar_snippet_scope: SnippetTargetScope,

    pub broadcast_targets: Option<Vec<SftpBindingKey>>,

    pub tabs: Vec<WorkspaceTab>,
    pub active_tab_id: Option<String>,
    tab_scroll_handle: gpui_kit::ScrollHandle,
    local_shell_counter: usize,
    center_stage_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    left_vault_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    left_launcher_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    drag_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    floating_drag: Option<ActiveFloatingDrag>,

    pub sftp_panel: Entity<SftpPanelView>,
    sftp_queue_open: bool,
}

impl MarqueeHost for MicaWorkspace {
    fn marquee_selection(&mut self) -> (&mut MarqueeState, &mut ListSelection) {
        (&mut self.vault_marquee, &mut self.vault_host_selection)
    }
}

impl MicaWorkspace {
    pub fn new(
        paths: AppPaths,
        store: WorkspaceStore,
        mut snap: WorkspaceSnapshot,
        credentials: Arc<dyn CredentialStore>,
        tokio_handle: tokio::runtime::Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let known_hosts = KnownHostsStore::new(&paths.known_hosts_path);
        crate::syntax::SyntaxRegistry::global().reload_from_dir(Some(&paths.syntaxes_dir));
        let theme_pack = ThemeRegistry::global().reload_from_dir(Some(&paths.themes_dir));
        let reconciled_theme = theme_pack.reconcile_settings(&mut snap.settings);
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        apply_workspace_theme(&snap.settings, Some(window), cx);

        let vault_search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("搜索主机、IP、分组、片段、密钥...")
        });
        cx.subscribe_in(&vault_search_input, window, |this, state, ev, _, cx| {
            if matches!(ev, InputEvent::Change) {
                this.vault_query = state.read(cx).value().to_string();
                cx.notify();
            }
        })
        .detach();

        let sidebar_search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("搜索主机、IP、片段..."));
        cx.subscribe_in(&sidebar_search_input, window, |this, state, ev, _, cx| {
            if matches!(ev, InputEvent::Change) {
                this.sidebar_query = state.read(cx).value().to_string();
                cx.notify();
            }
        })
        .detach();

        cx.on_blur(
            &sidebar_search_input.focus_handle(cx),
            window,
            |ws, window, cx| {
                ws.schedule_drawer_hide(window, cx);
            },
        )
        .detach();

        let toolbar_snippet_search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("筛选片段并立即发送..."));
        cx.subscribe_in(
            &toolbar_snippet_search_input,
            window,
            |this, state, ev, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.toolbar_snippet_query = state.read(cx).value().to_string();
                    cx.notify();
                }
            },
        )
        .detach();

        let command_palette_state = cx.new(|cx| CommandState::new(window, cx));

        let follow_sftp = snap.settings.follow_sftp_cwd;
        let init_font_family = snap.settings.font_family.clone();
        let init_font_size = snap.settings.font_size;
        let dl_dir = paths.downloads_dir.clone();
        let rt_sftp = tokio_handle.clone();
        let sftp_panel = cx.new(|_| {
            SftpPanelView::new(
                follow_sftp,
                false,
                init_font_family,
                init_font_size,
                dl_dir,
                rt_sftp,
            )
        });
        cx.subscribe_in(
            &sftp_panel,
            window,
            |this, _, event, window, cx| match event {
                SftpPanelEvent::FollowChanged(follow) => {
                    this.set_follow_sftp_cwd(*follow, Some(window), cx);
                }
                SftpPanelEvent::Navigated { binding, path } => {
                    let session = this
                        .tabs
                        .iter()
                        .flat_map(WorkspaceTab::panes)
                        .map(|p| p.read(cx).session.clone())
                        .find(|s| {
                            let s = s.read(cx);
                            s.id == binding.session_id && s.conn_epoch == binding.conn_epoch
                        });
                    if let Some(session) = session {
                        session.update(cx, |s, _| s.remember_sftp_directory(path.clone()));
                    }
                }
                SftpPanelEvent::CdInTerminal(remote_dir) => {
                    if let Some(pane) = this.active_tab().and_then(WorkspaceTab::active_pane) {
                        let cmd = format!("cd {}", posix_sh_quote(remote_dir));
                        let session = pane.read(cx).session.clone();
                        session.update(cx, |s, cx| {
                            s.send_command_snippet(&cmd, true, cx);
                        });
                        this.center_mode = WorkspaceCenterMode::Terminals;
                        this.sync_sftp_state(Some(window), cx);
                        pane.focus_handle(cx).focus(window, cx);
                        cx.notify();
                    }
                }
            },
        )
        .detach();
        cx.observe_in(&sftp_panel, window, |this, panel, window, cx| {
            if this.sftp_queue_open && !panel.read(cx).has_active_or_failed_transfers() {
                this.sync_sftp_state(Some(window), cx);
            }
            cx.notify();
        })
        .detach();
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.floating_drag = None;
                this.vault_marquee.cancel();
                cx.notify();
            }
        })
        .detach();

        let config = store.read_kv_json::<SyncConfig>(KEY_SYNC_CONFIG);
        let meta = store.read_kv_json::<LocalSyncMeta>(KEY_SYNC_META);
        let mut read_errors = [config.as_ref().err(), meta.as_ref().err()]
            .into_iter()
            .flatten()
            .map(|err| format!("{err:#}"))
            .collect::<Vec<_>>();
        let sync_config = config.ok().flatten().unwrap_or_default();
        let sync_meta = meta.ok().flatten().unwrap_or_default();
        let sync_profiles =
            load_or_migrate_sync_profiles(&store, credentials.as_ref(), &sync_config)
                .unwrap_or_else(|err| {
                    read_errors.push(format!("{err:#}"));
                    SyncSavedProfiles::default()
                });
        let sync_status = if !read_errors.is_empty() {
            SyncUiStatus::Error(format!("读取本机同步配置失败：{}", read_errors.join("；")))
        } else if sync_config.enabled {
            match engine::cached_subkeys(&sync_config, credentials.as_ref()) {
                Ok(_) => SyncUiStatus::Idle {
                    last_sync_ms: None,
                    revision: sync_meta.last_revision,
                },
                Err(SyncError::MissingMasterKey) => SyncUiStatus::Locked,
                Err(err) => SyncUiStatus::Error(err.to_string()),
            }
        } else {
            SyncUiStatus::Disabled
        };
        let mut workspace = Self {
            paths,
            sync_config,
            sync_profiles,
            sync_meta,
            sync_status,
            snippets_initialized: snap.snippets_initialized,
            local_mutation_seq: 0,
            sync_epoch: 0,
            last_sync_action_error: None,
            sync_password_clear_seq: 0,
            sync_in_flight: false,
            sync_queued_rerun: false,
            sync_queued_manual: false,
            sync_debounce_task: None,
            sync_poll_task: None,
            sync_http: SyncHttpClient::default(),
            sync_window: window.window_handle(),
            sync_timeline: Vec::new(),
            sync_timeline_state: SyncTimelineState::Uninitialized,
            store,
            credentials,
            known_hosts,
            tokio_handle,
            focus_handle,
            hosts: snap.hosts,
            keychain: snap.keychain,
            snippets: snap.snippets,
            recent_host_ids: snap.recent_host_ids,
            settings: snap.settings,
            center_mode: WorkspaceCenterMode::Vault(VaultSection::Hosts),
            last_vault_section: VaultSection::Hosts,
            vault_query: String::new(),
            vault_search_input,
            vault_host_layout: HostVaultLayout::Grid,
            vault_host_selection: ListSelection::default(),
            vault_marquee: MarqueeState::default(),
            selected_vault_identity_id: None,
            sidebar_section: SidebarSection::Hosts,
            sidebar_query: String::new(),
            selected_sidebar_id: None,
            sidebar_search_input,
            drawer: LeftDrawerRuntime::default(),
            launcher: LauncherSessionState::default(),
            command_palette_state,
            toolbar_snippet_query: String::new(),
            toolbar_snippet_search_input,
            toolbar_snippet_scope: SnippetTargetScope::ActivePane,
            broadcast_targets: None,
            tabs: Vec::new(),
            active_tab_id: None,
            tab_scroll_handle: gpui_kit::ScrollHandle::new(),
            local_shell_counter: 0,
            center_stage_bounds: Rc::new(Cell::new(None)),
            left_vault_bounds: Rc::default(),
            left_launcher_bounds: Rc::default(),
            drag_bounds: Rc::default(),
            floating_drag: None,
            sftp_panel,
            sftp_queue_open: false,
        };
        workspace.start_sync_poll(true, cx);
        if reconciled_theme {
            workspace.persist_settings(Some(window), cx);
        }
        workspace
    }

    pub fn open_sync_settings(&self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = cx.entity();
        let paths = self.paths.clone();
        window.defer(cx, move |window, cx| {
            open_settings_modal_at(workspace, paths, SettingsTab::Sync, window, cx);
        });
    }

    pub fn saved_sync_profile(&self, provider: SyncProviderKind) -> Option<SyncSavedProfile> {
        if provider == self.sync_config.provider && self.sync_config.has_configured_target() {
            Some(SyncSavedProfile::from_config(&self.sync_config))
        } else {
            self.sync_profiles.get(provider).cloned()
        }
    }

    pub(super) fn reset_saved_sync_profile(
        &mut self,
        provider: SyncProviderKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.sync_config.provider == provider;
        if self.sync_in_flight || (self.sync_config.enabled && current) {
            return;
        }
        let mut next_profiles = self.sync_profiles.clone();
        next_profiles.remove(provider);
        let next_config = current.then(|| self.sync_config.reset_for_provider(provider));
        let reset = (|| -> anyhow::Result<()> {
            let profiles = serde_json::to_vec(&next_profiles)?;
            let config = next_config.as_ref().map(serde_json::to_vec).transpose()?;
            let mut writes = vec![(KEY_SYNC_PROFILES, Some(profiles.as_slice()))];
            if let Some(bytes) = &config {
                writes.push((KEY_SYNC_CONFIG, Some(bytes.as_slice())));
            }
            // Keep the profile available for retry until its credential has been removed.
            engine::delete_backend_secret_for(self.credentials.as_ref(), provider, current)?;
            self.store.commit_kv_batch(&writes)
        })();
        if let Err(err) = reset {
            window.push_notification(
                Notification::error(format!("清除同步配置失败：{err:#}")),
                cx,
            );
            return;
        }
        self.sync_profiles = next_profiles;
        if let Some(config) = next_config {
            self.sync_config = config;
        }
        self.sync_password_clear_seq = self.sync_password_clear_seq.wrapping_add(1);
        window.push_notification(
            Notification::success(format!("已清除「{}」已保存的同步配置", provider.label())),
            cx,
        );
        window.refresh();
        cx.notify();
    }

    fn start_sync_poll(&mut self, startup: bool, cx: &mut Context<Self>) {
        self.sync_poll_task = None;
        if !self.sync_config.enabled || !self.sync_config.auto_sync {
            return;
        }
        let interval = Duration::from_secs(self.sync_config.poll_interval_secs.max(60));
        self.sync_poll_task = Some(cx.spawn(async move |weak, cx| {
            let mut delay = if startup {
                Duration::from_millis(1500)
            } else {
                interval
            };
            loop {
                cx.background_executor().timer(delay).await;
                if weak
                    .update(cx, |ws, cx| ws.trigger_sync(false, None, cx))
                    .is_err()
                {
                    break;
                }
                delay = interval;
            }
        }));
    }

    pub(super) fn set_sync_auto(
        &mut self,
        auto_sync: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let config = SyncConfig {
            auto_sync,
            ..self.sync_config.clone()
        };
        if let Err(err) = self.store.write_kv_json(KEY_SYNC_CONFIG, &config) {
            let message = format!("保存自动同步偏好失败：{err:#}");
            self.last_sync_action_error = Some(message.clone());
            window.push_notification(Notification::error(message), cx);
            cx.notify();
            return;
        }
        self.sync_config.auto_sync = auto_sync;
        if !auto_sync {
            self.sync_poll_task = None;
            self.sync_debounce_task = None;
            if !self.sync_in_flight && self.sync_status == SyncUiStatus::PendingPush {
                self.sync_status = if self.sync_config.enabled {
                    SyncUiStatus::Idle {
                        last_sync_ms: None,
                        revision: self.sync_meta.last_revision,
                    }
                } else {
                    SyncUiStatus::Disabled
                };
            }
        } else if self.sync_config.enabled {
            self.start_sync_poll(false, cx);
        }
        window.refresh();
        cx.notify();
    }

    fn schedule_sync(&mut self, manual: bool, cx: &mut Context<Self>) {
        self.sync_queued_manual |= manual;
        if !self.sync_in_flight
            && !matches!(
                self.sync_status,
                SyncUiStatus::Locked | SyncUiStatus::Error(_)
            )
        {
            self.sync_status = SyncUiStatus::PendingPush;
        }
        let handle = self.sync_window;
        self.sync_debounce_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            let _ = cx.update_window(handle, |_, window, cx| {
                let _ = weak.update(cx, |ws, cx| ws.trigger_sync(false, Some(window), cx));
            });
        }));
        cx.notify();
    }

    pub fn record_syncable_mutation(&mut self, cx: &mut Context<Self>) {
        self.local_mutation_seq += 1;
        if self.sync_config.enabled && self.sync_config.auto_sync {
            self.schedule_sync(false, cx);
        }
        cx.notify();
    }

    fn capture_sync_state(
        &mut self,
        now: i64,
        meta: Option<&mut LocalSyncMeta>,
    ) -> Result<LocalSyncState, SyncError> {
        extract_local_sync_state(
            &self.hosts,
            &self.keychain,
            &self.snippets,
            &self.settings,
            self.snippets_initialized,
            self.credentials.as_ref(),
            &self.paths,
            meta.unwrap_or(&mut self.sync_meta),
            &self.sync_config.device_id,
            now,
        )
        .map_err(engine::storage_error)
    }

    pub fn trigger_sync(
        &mut self,
        manual: bool,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if !self.sync_config.enabled {
            if manual && let Some(window) = window {
                window.push_notification(Notification::info("请先在数据云同步设置中开启同步"), cx);
                self.open_sync_settings(window, cx);
            }
            return;
        }
        if self.sync_in_flight {
            self.sync_queued_rerun = true;
            self.sync_queued_manual |= manual;
            if manual && let Some(window) = window {
                window.push_notification(Notification::info("当前同步完成后将立即再同步一次"), cx);
            }
            return;
        }
        let manual = manual | std::mem::take(&mut self.sync_queued_manual);
        self.run_sync_operation(
            self.sync_config.clone(),
            SyncOperation::Round,
            manual,
            window,
            cx,
        );
    }

    pub(super) fn pair_sync(
        &mut self,
        config: SyncConfig,
        secret: SyncBackendSecret,
        password: Zeroizing<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_sync_operation(
            config,
            SyncOperation::Pair(secret, password),
            true,
            Some(window),
            cx,
        );
    }

    pub(super) fn rotate_sync_password(
        &mut self,
        password: Zeroizing<String>,
        on_done: Option<SyncActionCallback>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_sync_operation(
            self.sync_config.clone(),
            SyncOperation::Rotate(password, on_done),
            true,
            Some(window),
            cx,
        );
    }

    pub fn restore_snapshot(
        &mut self,
        source: SnapshotSource,
        mode: RestoreMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_sync_operation(
            self.sync_config.clone(),
            SyncOperation::Restore(source, mode),
            true,
            Some(window),
            cx,
        );
    }

    fn report_sync_error(
        &mut self,
        err: &SyncError,
        is_pair: bool,
        previous_status: Option<SyncUiStatus>,
        has_callback: bool,
        notify_window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if !has_callback && let Some(window) = notify_window {
            window.push_notification(Notification::error(err.to_string()), cx);
        }
        if !has_callback {
            self.last_sync_action_error = Some(err.to_string());
        }
        self.sync_status = match previous_status {
            Some(SyncUiStatus::Syncing(_)) => {
                if engine::has_cached_master_key(&self.sync_config, self.credentials.as_ref()) {
                    SyncUiStatus::Idle {
                        last_sync_ms: None,
                        revision: self.sync_meta.last_revision,
                    }
                } else {
                    SyncUiStatus::Locked
                }
            }
            Some(status) => status,
            None if !self.sync_config.enabled => SyncUiStatus::Disabled,
            None => match err {
                SyncError::MissingMasterKey | SyncError::InvalidMasterPassword
                    if !(is_pair
                        && engine::has_cached_master_key(
                            &self.sync_config,
                            self.credentials.as_ref(),
                        )) =>
                {
                    SyncUiStatus::Locked
                }
                _ => SyncUiStatus::Error(err.to_string()),
            },
        };
        cx.notify();
    }

    fn run_sync_operation(
        &mut self,
        mut config: SyncConfig,
        operation: SyncOperation,
        manual: bool,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        // Keep the window callback on the UI thread. Only the operation data goes to Tokio.
        let (operation, on_done, label) = match operation {
            SyncOperation::Round => (SyncOperation::Round, None, "云同步"),
            SyncOperation::Pair(secret, password) => {
                (SyncOperation::Pair(secret, password), None, "保存并同步")
            }
            SyncOperation::Restore(source, mode) => {
                (SyncOperation::Restore(source, mode), None, "恢复历史快照")
            }
            SyncOperation::Rotate(password, done) => (
                SyncOperation::<()>::Rotate(password, None),
                done,
                "修改同步主密码",
            ),
        };
        if self.sync_in_flight {
            if let Some(window) = window {
                let message = "正在同步，完成后即可执行此操作";
                window.push_notification(Notification::info(message), cx);
                if let Some(done) = on_done {
                    done(Err(SyncError::Storage(message.into())), window, cx);
                }
            }
            return;
        }
        self.last_sync_action_error = None;
        let is_pair = matches!(operation, SyncOperation::Pair(..));
        let refresh_history = is_pair || matches!(operation, SyncOperation::Rotate(..));
        let same_target = is_pair && is_same_sync_target(&self.sync_config, &config);
        let require_existing_manifest = if same_target {
            config.vault_id.clone_from(&self.sync_config.vault_id);
            self.sync_config.enabled && config.vault_id.is_some()
        } else if is_pair
            && let Some(saved) = self.saved_sync_profile(config.provider)
            && is_same_sync_target(&saved.apply_to_config(&self.sync_config), &config)
        {
            config.vault_id = saved.vault_id;
            config.vault_id.is_some()
        } else {
            false
        };
        let previous_status = self.sync_status.clone();
        let active_status =
            (is_pair && !same_target && self.sync_config.enabled).then_some(previous_status);
        if is_pair && !same_target {
            self.sync_epoch = self.sync_epoch.wrapping_add(1);
            if self.sync_timeline_state.is_loading() {
                self.sync_timeline_state = SyncTimelineState::Uninitialized;
            }
        }
        let op_epoch = self.sync_epoch;
        let meta_vault_id = self.sync_meta.vault_id.clone();
        let now = chrono::Utc::now().timestamp_millis();
        let mut clean_meta = LocalSyncMeta::default();
        let captured = self.capture_sync_state(now, None).and_then(|before| {
            let clean = (is_pair && meta_vault_id.is_some())
                .then(|| self.capture_sync_state(now, Some(&mut clean_meta)))
                .transpose()?;
            Ok((Arc::new(before), clean.map(Arc::new)))
        });
        let has_callback = on_done.is_some();
        let (before, clean_before) = match captured {
            Ok(states) => states,
            Err(err) => {
                self.report_sync_error(
                    &err,
                    is_pair,
                    active_status,
                    has_callback,
                    window.as_deref_mut().filter(|_| manual),
                    cx,
                );
                if let (Some(done), Some(window)) = (on_done, window) {
                    done(Err(err), window, cx);
                }
                return;
            }
        };
        let seq = self.local_mutation_seq;
        let rollback = matches!(
            operation,
            SyncOperation::Restore(_, RestoreMode::FullRollback)
        );
        self.sync_in_flight = true;
        self.sync_status = SyncUiStatus::Syncing(label.into());
        self.sync_debounce_task = None;
        let last_commit = self.sync_meta.last_commit_id.clone();
        let known_hosts = self.known_hosts.clone();
        let ssh_events = window
            .as_ref()
            .filter(|_| manual)
            .map(|window| spawn_ssh_host_key_prompt_bridge(window.window_handle(), cx));
        let (paths, credentials, http) = (
            self.paths.clone(),
            self.credentials.clone(),
            self.sync_http.clone(),
        );
        let previous_scopes = self.sync_config.scopes.clone();
        let initial_auto_sync = self.sync_config.auto_sync;
        let local = before.clone();
        let clean_local = clean_before.clone();
        let job = self.tokio_handle.spawn(async move {
            let round = SyncRound {
                config: &config,
                credentials: credentials.as_ref(),
                paths: &paths,
                local: &local,
                last_commit_id: last_commit.as_deref(),
                http,
                known_hosts: Some(known_hosts),
                ssh_events,
            };
            let result = match operation {
                SyncOperation::Round => {
                    SyncCompletion::Round(engine::execute_sync_round(&round).await?)
                }
                SyncOperation::Pair(secret, password) => {
                    let (bound, confirmed) = engine::setup_or_pair_vault(
                        &round,
                        &secret,
                        &password,
                        &previous_scopes,
                        meta_vault_id.as_deref(),
                        clean_local.as_deref(),
                        require_existing_manifest,
                    )
                    .await?;
                    return Ok((
                        bound,
                        SyncCompletion::Round(SyncRoundOutcome::Confirmed(confirmed)),
                    ));
                }
                SyncOperation::Restore(source, mode) => {
                    SyncCompletion::Restore(engine::prepare_restore(&round, &source, mode).await?)
                }
                SyncOperation::Rotate(password, _) => {
                    SyncCompletion::Round(SyncRoundOutcome::Confirmed(
                        engine::rotate_vault_master_password(&round, &password).await?,
                    ))
                }
            };
            Ok::<_, SyncError>((config, result))
        });
        let handle = self.sync_window;
        cx.spawn(async move |weak, cx| {
            let result = job.await.map_err(engine::storage_error).and_then(|r| r);
            let _ = cx.update_window(handle, |_, window, cx| {
                let completion = weak.update(cx, |ws, cx| {
                    ws.sync_in_flight = false;
                    if ws.sync_epoch != op_epoch {
                        window.refresh();
                        cx.notify();
                        return Err(SyncError::Storage(
                            "同步操作已取消，本机同步目标或启用状态已变更".into(),
                        ));
                    }
                    let rerun = std::mem::take(&mut ws.sync_queued_rerun);
                    let queued_manual = std::mem::take(&mut ws.sync_queued_manual);
                    let edited = ws.local_mutation_seq > seq;
                    let mut restored = false;
                    let result = result.and_then(|(mut config, result)| {
                        if ws.sync_config.auto_sync != initial_auto_sync {
                            config.auto_sync = ws.sync_config.auto_sync;
                        }
                        let changed_config = ws.sync_config != config;
                        let mut warnings = Vec::new();
                        match result {
                            SyncCompletion::Round(SyncRoundOutcome::UpToDate { revision }) => {
                                ws.sync_status = SyncUiStatus::Idle {
                                    last_sync_ms: Some(chrono::Utc::now().timestamp_millis()),
                                    revision,
                                };
                            }
                            SyncCompletion::Round(SyncRoundOutcome::Confirmed(c)) => {
                                let clean = clean_before
                                    .filter(|_| ws.sync_meta.vault_id != config.vault_id);
                                let new_meta = clean.as_ref().map(|_| clean_meta);
                                let next_profiles = is_pair.then(|| {
                                    let mut profiles = ws.sync_profiles.clone();
                                    if ws.sync_config.has_configured_target() {
                                        profiles.upsert_from_config(&ws.sync_config);
                                    }
                                    profiles.upsert_from_config(&config);
                                    profiles
                                });
                                warnings.extend(ws.apply_sync_result(
                                    clean.as_deref().unwrap_or(&before),
                                    new_meta,
                                    edited,
                                    &config,
                                    next_profiles.as_ref(),
                                    &c.bundle.payload,
                                    Some(&c.bundle),
                                    &c.keys,
                                    c.overwrote_unpushed_local,
                                    false,
                                    window,
                                    cx,
                                )?);
                                if let Some(profiles) = next_profiles {
                                    ws.sync_profiles = profiles;
                                }
                                warnings.extend(
                                    c.prune_error
                                        .map(|err| format!("同步已提交，历史清理失败：{err}")),
                                );
                            }
                            SyncCompletion::Restore(r) => {
                                warnings.extend(ws.apply_sync_result(
                                    &before,
                                    None,
                                    edited,
                                    &config,
                                    None,
                                    &r.payload,
                                    r.head.as_ref(),
                                    &r.keys,
                                    r.overwrote_unpushed_local,
                                    rollback,
                                    window,
                                    cx,
                                )?);
                                restored = true;
                                warnings.extend(r.cloud_error.map(|err| {
                                    format!("历史快照已恢复到本机，等待下次同步上传：{err}")
                                }));
                            }
                        };
                        ws.sync_config = config;
                        if changed_config {
                            ws.start_sync_poll(false, cx);
                        }
                        Ok(warnings)
                    });
                    match result {
                        Err(err) => {
                            ws.report_sync_error(
                                &err,
                                is_pair,
                                active_status,
                                has_callback,
                                (manual || queued_manual).then_some(&mut *window),
                                cx,
                            );
                            window.refresh();
                            return Err(err);
                        }
                        Ok(warnings) => {
                            ws.last_sync_action_error = None;
                            if !warnings.is_empty() {
                                let message = warnings.join("\n");
                                ws.last_sync_action_error = Some(message.clone());
                                if (manual || queued_manual) && !has_callback {
                                    window.push_notification(
                                        Notification::error(message.clone()),
                                        cx,
                                    );
                                }
                                ws.sync_status = SyncUiStatus::Error(message);
                            } else if manual && !has_callback {
                                let message = if restored {
                                    "历史快照已恢复到本机".into()
                                } else {
                                    format!("{label}完成（r{}）", ws.sync_meta.last_revision)
                                };
                                window.push_notification(Notification::success(message), cx);
                            }
                            if refresh_history {
                                ws.sync_password_clear_seq =
                                    ws.sync_password_clear_seq.wrapping_add(1);
                                // A pending preview may still be using the previous vault or key.
                                ws.sync_epoch = ws.sync_epoch.wrapping_add(1);
                                ws.sync_timeline.clear();
                                ws.sync_timeline_state = SyncTimelineState::Uninitialized;
                                ws.refresh_sync_timeline(window, cx);
                            }
                            if ws.sync_config.enabled
                                && !(restored && matches!(ws.sync_status, SyncUiStatus::Error(_)))
                            {
                                if edited {
                                    if ws.sync_config.auto_sync || queued_manual || restored {
                                        ws.schedule_sync(queued_manual || restored, cx);
                                    } else {
                                        ws.sync_status = SyncUiStatus::PendingPush;
                                    }
                                } else if restored
                                    || (rerun && (ws.sync_config.auto_sync || queued_manual))
                                {
                                    ws.trigger_sync(restored || queued_manual, Some(window), cx);
                                }
                            }
                        }
                    }
                    window.refresh();
                    cx.notify();
                    Ok(ws.sync_meta.last_revision)
                });
                if let Some(done) = on_done {
                    done(
                        completion.map_err(engine::storage_error).and_then(|r| r),
                        window,
                        cx,
                    );
                }
            });
        })
        .detach();
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_sync_result(
        &mut self,
        before: &LocalSyncState,
        mut new_vault_meta: Option<LocalSyncMeta>,
        edited: bool,
        config: &SyncConfig,
        profiles: Option<&SyncSavedProfiles>,
        target: &SyncVaultPayload,
        confirmed: Option<&SyncSnapshotBundle>,
        keys: &crate::sync::crypto::SyncSubkeys,
        conflict: bool,
        full_rollback: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Option<String>, SyncError> {
        let now = chrono::Utc::now().timestamp_millis();
        let live = if edited {
            &self.capture_sync_state(target.next_edit_time(now), new_vault_meta.as_mut())?
        } else {
            before
        };
        let mut outcome = merge_vault_payloads(
            Some(&before.payload),
            &live.payload,
            target,
            &config.scopes,
            false,
            now,
        );
        outcome.overwrote_unpushed_local |= conflict;
        let current = WorkspaceSnapshot {
            hosts: self.hosts.clone(),
            keychain: self.keychain.clone(),
            snippets: self.snippets.clone(),
            snippets_initialized: self.snippets_initialized,
            settings: self.settings.clone(),
            recent_host_ids: self.recent_host_ids.clone(),
        };
        let meta = new_vault_meta.as_mut().unwrap_or(&mut self.sync_meta);
        let (snap, cleanup_err) = apply_merged_payload_to_local(
            &self.store,
            &self.paths,
            self.credentials.as_ref(),
            &current,
            live,
            &outcome,
            config,
            profiles,
            meta,
            keys,
            confirmed,
            full_rollback,
            now,
        )
        .map_err(engine::storage_error)?;
        if let Some(meta) = new_vault_meta {
            self.sync_meta = meta;
        }
        self.hosts = snap.hosts;
        self.keychain = snap.keychain;
        self.snippets = snap.snippets;
        self.snippets_initialized = snap.snippets_initialized;
        self.settings = snap.settings;
        let pack = ThemeRegistry::global().reload_from_dir(Some(&self.paths.themes_dir));
        if pack.reconcile_settings(&mut self.settings) {
            self.persist_settings(Some(window), cx);
        }
        apply_workspace_theme(&self.settings, Some(window), cx);
        self.propagate_pane_preferences(cx);
        self.sftp_panel.update(cx, |panel, cx| {
            panel.follow_cwd = self.settings.follow_sftp_cwd;
            cx.notify();
        });
        self.refresh_launcher_hosts();
        let ids: Vec<_> = self
            .hosts
            .hosts()
            .iter()
            .map(|host| host.id.clone())
            .collect();
        self.vault_host_selection.retain_existing(&ids);
        self.sync_status = if config.enabled {
            SyncUiStatus::Idle {
                last_sync_ms: Some(now),
                revision: self.sync_meta.last_revision,
            }
        } else {
            SyncUiStatus::Disabled
        };
        cx.notify();
        Ok(cleanup_err.map(|err| format!("{err:#}")))
    }

    pub(super) fn disable_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut config = self.sync_config.clone();
        config.enabled = false;
        match self.store.write_kv_json(KEY_SYNC_CONFIG, &config) {
            Ok(()) => {
                self.sync_epoch = self.sync_epoch.wrapping_add(1);
                self.sync_config = config;
                self.last_sync_action_error = None;
                self.sync_poll_task = None;
                self.sync_debounce_task = None;
                self.sync_queued_rerun = false;
                self.sync_queued_manual = false;
                self.sync_status = SyncUiStatus::Disabled;
                self.sync_timeline
                    .retain(|i| matches!(i.source, SnapshotSource::LocalBackup { .. }));
                match self.sync_timeline_state {
                    SyncTimelineState::Warning(_) | SyncTimelineState::Error(_) => {
                        self.sync_timeline_state = SyncTimelineState::Ready;
                    }
                    SyncTimelineState::Loading => {
                        self.sync_timeline_state = SyncTimelineState::Uninitialized;
                        self.refresh_sync_timeline(window, cx);
                    }
                    _ => {}
                }
                window.push_notification(Notification::success("已在此设备停用云同步"), cx);
            }
            Err(err) => {
                self.report_sync_error(
                    &engine::storage_error(err),
                    false,
                    None,
                    false,
                    Some(window),
                    cx,
                )
            }
        }
        window.refresh();
        cx.notify();
    }

    pub fn refresh_sync_timeline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sync_timeline_state.is_loading() {
            return;
        }
        self.sync_timeline_state = SyncTimelineState::Loading;
        let epoch = self.sync_epoch;
        let (config, paths, creds, http) = (
            self.sync_config.clone(),
            self.paths.clone(),
            self.credentials.clone(),
            self.sync_http.clone(),
        );
        let requested = config.clone();
        let known_hosts = self.known_hosts.clone();
        let job = self.tokio_handle.spawn(async move {
            let result = engine::load_snapshot_timeline(
                &config,
                creds.as_ref(),
                &paths,
                http.clone(),
                Some(known_hosts),
            )
            .await;
            match result {
                Err(err) if config.enabled => {
                    let local = SyncConfig {
                        enabled: false,
                        ..config
                    };
                    engine::load_snapshot_timeline(&local, creds.as_ref(), &paths, http, None)
                        .await
                        .map(|items| {
                            (
                                items,
                                SyncTimelineState::Warning(format!(
                                    "已加载本机保护点，云端历史读取失败：{err}"
                                )),
                            )
                        })
                        .map_err(|local_err| {
                            format!("云端历史读取失败：{err}；本机保护点读取失败：{local_err}")
                        })
                }
                result => result
                    .map(|items| (items, SyncTimelineState::Ready))
                    .map_err(|err| err.to_string()),
            }
        });
        cx.spawn_in(window, async move |weak, cx| {
            let result = job.await.map_err(|err| err.to_string()).and_then(|r| r);
            let _ = weak.update_in(cx, |ws, window, cx| {
                if ws.sync_epoch != epoch || !is_same_sync_target(&ws.sync_config, &requested) {
                    return;
                }
                ws.sync_timeline_state = match result {
                    Ok((items, state)) => {
                        ws.sync_timeline = items;
                        if let SyncTimelineState::Warning(message) = &state {
                            window.push_notification(Notification::error(message.clone()), cx);
                        }
                        state
                    }
                    Err(message) => {
                        ws.sync_timeline.clear();
                        window.push_notification(Notification::error(message.clone()), cx);
                        SyncTimelineState::Error(message)
                    }
                };
                window.refresh();
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub fn tokio_handle(&self) -> tokio::runtime::Handle {
        self.tokio_handle.clone()
    }

    pub fn set_vault_section(&mut self, section: VaultSection, cx: &mut Context<Self>) {
        self.last_vault_section = section;
        self.center_mode = WorkspaceCenterMode::Vault(section);
        self.sync_sftp_state(None, cx);
        cx.notify();
    }

    pub fn toggle_vault_hub(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.floating_drag = None;
        self.launcher.open = false;
        match self.center_mode {
            WorkspaceCenterMode::Vault(_) if !self.tabs.is_empty() => {
                self.center_mode = WorkspaceCenterMode::Terminals;
                self.focus_active_pane(window, cx);
            }
            WorkspaceCenterMode::Vault(_) => {}
            WorkspaceCenterMode::Terminals => {
                self.center_mode = WorkspaceCenterMode::Vault(self.last_vault_section);
                self.focus_handle.focus(window, cx);
            }
        }
        self.sync_sftp_state(Some(window), cx);
        cx.notify();
    }

    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.launcher.open {
            return;
        }
        self.launcher = LauncherSessionState {
            open: true,
            restore_focus: window.focused(cx).map(|handle| handle.downgrade()),
            ..Default::default()
        };
        self.refresh_launcher_hosts();
        self.command_palette_state.update(cx, |st, cx| {
            st.set_query("", window, cx);
            if st.matched_count() > 0 {
                st.set_selected_index(Some(IndexPath::new(0)), window, cx);
            }
            st.focus(window, cx);
        });
        cx.notify();
    }

    pub fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.launcher.open {
            self.launcher.open = false;
            if let Some(handle) = self
                .launcher
                .restore_focus
                .take()
                .and_then(|weak| weak.upgrade())
            {
                handle.focus(window, cx);
            } else {
                self.focus_active_pane(window, cx);
            }
            cx.notify();
        }
    }

    pub fn toggle_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.launcher.open {
            self.close_command_palette(window, cx);
        } else {
            self.open_command_palette(window, cx);
        }
    }

    fn refresh_launcher_hosts(&mut self) {
        if self.launcher.open {
            self.launcher
                .cache_hosts(&self.hosts, &self.keychain, &self.recent_host_ids);
        }
    }

    fn current_pane_preferences(&self) -> PanePreferences {
        PanePreferences {
            font_family: self.settings.font_family.clone(),
            default_font_size: self.settings.font_size,
            dark_mode: self.settings.dark_mode,
            theme_id: self.settings.active_theme_id().to_string(),
            scrollback_lines: self.settings.scrollback_lines,
            right_click_action: self.settings.right_click_action,
            copy_on_select: self.settings.copy_on_select,
            shortcuts: self.settings.shortcuts.clone(),
            semantic: SemanticOptions {
                command_blocks: self.settings.command_blocks,
                semantic_highlighting: self.settings.semantic_highlighting,
                code_highlighting: self.settings.code_highlighting,
                overview_markers: self.settings.overview_markers,
            },
        }
    }

    pub fn set_sidebar_section(&mut self, section: SidebarSection, cx: &mut Context<Self>) {
        self.sidebar_section = section;
        cx.notify();
    }

    pub fn toggle_left_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.drawer.open {
            self.drawer.close();
            self.focus_active_pane(window, cx);
        } else {
            self.drawer.peek_timer = None;
            self.drawer.open = true;
            self.sidebar_search_input.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    fn schedule_drawer_hide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.drawer.hide_timer = None;
        if !self.drawer.open
            || self.drawer.pinned
            || self.drawer.hover_inside
            || self.drawer.active_popup_count > 0
        {
            return;
        }
        self.drawer.hide_timer = Some(cx.spawn_in(window, async |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(220))
                .await;
            let _ = weak.update_in(cx, |ws, window, cx| {
                if !ws.drawer.hover_inside
                    && !ws.drawer.pinned
                    && ws.drawer.active_popup_count == 0
                    && !ws.sidebar_search_input.focus_handle(cx).is_focused(window)
                {
                    ws.drawer.close();
                    cx.notify();
                }
            });
        }));
    }

    pub(super) fn toggle_drawer_pin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.drawer.pinned = !self.drawer.pinned;
        self.schedule_drawer_hide(window, cx);
        cx.notify();
    }

    pub(super) fn drawer_popup_changed(
        &mut self,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if open {
            self.drawer.active_popup_count += 1;
            self.drawer.hide_timer = None;
        } else if self.drawer.open {
            self.drawer.active_popup_count = self.drawer.active_popup_count.saturating_sub(1);
            self.schedule_drawer_hide(window, cx);
        }
    }

    pub fn toggle_sftp_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.sftp_state(cx);
        if state.ssh_tab {
            self.settings.show_sftp_panel = !state.open;
            self.persist_settings(Some(window), cx);
        } else if state.toolbar_visible {
            self.sftp_queue_open = !state.open;
        } else {
            return;
        }
        self.sync_sftp_state(Some(window), cx);
        self.focus_active_pane(window, cx);
        cx.notify();
    }

    fn persist_settings(&self, window: Option<&mut Window>, cx: &mut App) {
        if let Err(err) = self.store.save_settings(&self.settings) {
            if let Some(window) = window {
                window.push_notification(
                    Notification::error(format!("保存偏好设置失败：{err:#}")),
                    cx,
                );
            } else {
                tracing::error!(error = %err, "保存偏好设置失败");
            }
        }
    }

    pub fn set_dark_mode(&mut self, dark: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.dark_mode = dark;
        self.persist_settings(Some(window), cx);
        apply_workspace_theme(&self.settings, Some(window), cx);
        self.propagate_pane_preferences(cx);
        if !window.has_active_dialog(cx) {
            self.focus_active_pane(window, cx);
        }
        self.record_syncable_mutation(cx);
    }

    pub fn select_theme(&mut self, theme_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let pack = ThemeRegistry::global().current();
        let Some(spec) = pack.get(theme_id).cloned() else {
            return;
        };
        if spec.dark {
            self.settings.dark_theme = spec.id;
            self.settings.dark_mode = true;
        } else {
            self.settings.light_theme = spec.id;
            self.settings.dark_mode = false;
        }
        self.persist_settings(Some(window), cx);
        apply_workspace_theme(&self.settings, Some(window), cx);
        self.propagate_pane_preferences(cx);
        if !window.has_active_dialog(cx) {
            self.focus_active_pane(window, cx);
        }
        self.record_syncable_mutation(cx);
    }

    pub fn set_tint_ui_with_theme(
        &mut self,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings.tint_ui_with_theme = enabled;
        self.persist_settings(Some(window), cx);
        apply_workspace_theme(&self.settings, Some(window), cx);
        self.record_syncable_mutation(cx);
    }

    pub fn reload_custom_themes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pack = ThemeRegistry::global().reload_from_dir(Some(&self.paths.themes_dir));
        if pack.reconcile_settings(&mut self.settings) {
            self.persist_settings(Some(window), cx);
        }
        let loaded = pack.loaded_custom_count();
        let failed = pack.custom_entries.len().saturating_sub(loaded);
        apply_workspace_theme(&self.settings, Some(window), cx);
        self.propagate_pane_preferences(cx);
        let msg = if failed > 0 {
            format!("主题库已重载：成功加载 {loaded} 个外部主题，{failed} 个条目存在读取或格式错误")
        } else {
            format!(
                "主题库已重载：内置 {} 款主题，已加载 {loaded} 个自定义主题",
                pack.builtin_count
            )
        };
        window.push_notification(Notification::info(msg), cx);
        window.refresh();
        cx.notify();
    }

    pub fn import_custom_themes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let themes_dir = self.paths.themes_dir.clone();
        let before_files: std::collections::HashSet<String> = ThemeRegistry::global()
            .current()
            .custom_entries
            .iter()
            .map(|e| e.file_name.clone())
            .collect();
        let win_handle = window.window_handle();
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(
                "选择要导入的主题文件 (Mica JSON / VS Code .json/.vsix / Ghostty / iTerm2 .itermcolors)"
                    .into(),
            ),
        });

        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(source_paths))) = rx.await else {
                return;
            };
            if source_paths.is_empty() {
                return;
            }
            let selected_count = source_paths.len();
            let first_fname = source_paths
                .first()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned());
            let import_res = cx
                .background_executor()
                .spawn(async move {
                    ThemeRegistry::global().import_files(&themes_dir, &source_paths)
                })
                .await;

            let _ = cx.update_window(win_handle, |_, window, cx| {
                if let Some(ws_ent) = weak.upgrade() {
                    ws_ent.update(cx, |ws, cx| {
                        match import_res {
                            Ok(pack) => {
                                let picked_tid = first_fname
                                    .as_deref()
                                    .and_then(|fname| {
                                        pack.custom_entries
                                            .iter()
                                            .find(|e| e.file_name == fname)
                                            .and_then(|e| e.theme_id.clone())
                                    })
                                    .or_else(|| {
                                        pack.custom_entries
                                            .iter()
                                            .find(|e| !before_files.contains(&e.file_name))
                                            .and_then(|e| e.theme_id.clone())
                                    });
                                if let Some(tid) = picked_tid {
                                    ws.select_theme(&tid, window, cx);
                                } else {
                                    if pack.reconcile_settings(&mut ws.settings) {
                                        ws.persist_settings(Some(window), cx);
                                    }
                                    apply_workspace_theme(&ws.settings, Some(window), cx);
                                    ws.propagate_pane_preferences(cx);
                                    ws.record_syncable_mutation(cx);
                                }
                                let loaded = pack.loaded_custom_count();
                                window.push_notification(
                                    Notification::success(format!(
                                        "已导入 {selected_count} 个文件（当前已启用自定义主题 {loaded} 款）",
                                    )),
                                    cx,
                                );
                            }
                            Err(err) => {
                                window.push_notification(
                                    Notification::error(format!("导入主题文件失败：{err:#}")),
                                    cx,
                                );
                            }
                        }
                        window.refresh();
                        cx.notify();
                    });
                }
            });
        })
        .detach();
    }

    pub fn save_custom_theme_spec(
        &mut self,
        existing_file_name: Option<&str>,
        spec: &ThemeSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<String> {
        let (_, saved_file, theme_id) = ThemeRegistry::global().save_custom_theme(
            &self.paths.themes_dir,
            existing_file_name,
            spec,
        )?;
        self.select_theme(&theme_id, window, cx);
        window.refresh();
        cx.notify();
        Ok(saved_file)
    }

    pub fn export_theme_spec(
        &mut self,
        spec: ThemeSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let suggested = suggested_export_filename(&spec);
        let rx = cx.prompt_for_new_path(&self.paths.downloads_dir, Some(&suggested));
        let win_h = window.window_handle();
        let theme_name = spec.name.clone();
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(dest))) = rx.await else {
                return;
            };
            let content = serialize_theme_for_path(&spec, &dest);
            let res = tokio::fs::write(&dest, content.as_bytes()).await;
            let _ = cx.update_window(win_h, |_, window, cx| match res {
                Ok(()) => window.push_notification(
                    Notification::success(format!(
                        "已导出主题「{theme_name}」到 {}",
                        dest.display()
                    )),
                    cx,
                ),
                Err(err) => window.push_notification(
                    Notification::error(format!("导出主题失败：{err}")),
                    cx,
                ),
            });
        })
        .detach();
    }

    pub fn export_theme_by_id(
        &mut self,
        theme_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pack = ThemeRegistry::global().current();
        if let Some(spec) = pack.get(theme_id).cloned() {
            self.export_theme_spec(spec, window, cx);
        }
    }

    pub fn export_active_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let spec = ThemeRegistry::global()
            .resolve(self.settings.active_theme_id(), self.settings.dark_mode);
        self.export_theme_spec(spec, window, cx);
    }

    pub fn commit_vscode_themes(
        &mut self,
        slug_prefix: &str,
        specs: &[ThemeSpec],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<usize> {
        let prefer_dark = self.settings.dark_mode;
        let (pack, saved_ids) =
            ThemeRegistry::global().save_vscode_themes(&self.paths.themes_dir, slug_prefix, specs)?;
        let chosen_id = saved_ids
            .iter()
            .find(|id| pack.get(id).is_some_and(|s| s.dark == prefer_dark))
            .or_else(|| saved_ids.first())
            .cloned();
        if let Some(tid) = chosen_id {
            self.select_theme(&tid, window, cx);
        } else {
            apply_workspace_theme(&self.settings, Some(window), cx);
            self.propagate_pane_preferences(cx);
            self.record_syncable_mutation(cx);
        }
        window.refresh();
        cx.notify();
        Ok(saved_ids.len())
    }

    pub fn fetch_vscode_extension_themes(
        &self,
        raw_input: String,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_result: impl FnOnce(anyhow::Result<FetchedVsCodeExtension>, &mut Window, &mut App) + 'static,
    ) {
        let rt = self.tokio_handle.clone();
        let win_h = window.window_handle();
        cx.spawn(async move |_, cx| {
            let res = rt
                .spawn(async move { fetch_vscode_themes(&raw_input).await })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r);
            let _ = cx.update_window(win_h, |_, window, cx| {
                on_result(res, window, cx);
            });
        })
        .detach();
    }

    pub fn remove_custom_theme(
        &mut self,
        file_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ThemeRegistry::global().remove_custom_file(&self.paths.themes_dir, file_name) {
            Ok(pack) => {
                if pack.reconcile_settings(&mut self.settings) {
                    self.persist_settings(Some(window), cx);
                }
                apply_workspace_theme(&self.settings, Some(window), cx);
                self.propagate_pane_preferences(cx);
                window.refresh();
                self.record_syncable_mutation(cx);
            }
            Err(err) => {
                window.push_notification(
                    Notification::error(format!("移除主题文件失败：{err:#}")),
                    cx,
                );
            }
        }
    }

    pub fn adjust_default_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.settings.font_size = (self.settings.font_size + delta).clamp(9.0, 36.0);
        let new_size = self.settings.font_size;
        self.persist_settings(None, cx);
        for tab in &self.tabs {
            for pane in tab.panes() {
                let session = pane.read(cx).session.clone();
                session.update(cx, |s, cx| s.reset_font(new_size, cx));
            }
        }
        self.propagate_pane_preferences(cx);
        cx.notify();
    }

    pub fn set_font_family(&mut self, family: String, cx: &mut Context<Self>) {
        let normalized = if family.trim().is_empty() {
            crate::domain::default_terminal_font_family()
        } else {
            family.trim().to_owned()
        };
        if self.settings.font_family != normalized {
            self.settings.font_family = normalized;
            self.persist_settings(None, cx);
            self.propagate_pane_preferences(cx);
            self.record_syncable_mutation(cx);
        }
    }

    pub fn set_scrollback_lines(&mut self, lines: usize, cx: &mut Context<Self>) {
        self.settings.scrollback_lines = lines;
        self.persist_settings(None, cx);
        self.propagate_pane_preferences(cx);
        self.record_syncable_mutation(cx);
    }

    pub fn set_debug_logging(
        &mut self,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        if self.settings.debug_logging == enabled {
            return Ok(());
        }
        crate::logging::set_debug_logging(enabled)?;
        self.settings.debug_logging = enabled;
        self.store.save_settings(&self.settings)?;
        cx.notify();
        Ok(())
    }

    pub fn set_command_blocks(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.command_blocks = enabled;
        self.persist_settings(None, cx);
        self.propagate_pane_preferences(cx);
        self.record_syncable_mutation(cx);
    }

    pub fn set_semantic_highlighting(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.semantic_highlighting = enabled;
        self.persist_settings(None, cx);
        self.propagate_pane_preferences(cx);
        self.record_syncable_mutation(cx);
    }

    pub fn set_code_highlighting(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.code_highlighting = enabled;
        self.persist_settings(None, cx);
        self.propagate_pane_preferences(cx);
        self.record_syncable_mutation(cx);
    }

    pub fn reload_syntax_extensions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pack = crate::syntax::SyntaxRegistry::global()
            .reload_from_dir(Some(&self.paths.syntaxes_dir));
        let loaded = pack.loaded_custom_count();
        let failed = pack.custom_entries.len().saturating_sub(loaded);
        self.propagate_pane_preferences(cx);
        let msg = if failed > 0 {
            format!("语法库已重载：成功加载 {loaded} 个拓展，{failed} 个文件存在错误")
        } else {
            format!(
                "语法库已重载：内置 {} 种语言，已加载 {loaded} 个自定义语法",
                pack.builtin_count
            )
        };
        window.push_notification(Notification::info(msg), cx);
        window.refresh();
        cx.notify();
    }

    pub fn import_syntax_extensions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let syntaxes_dir = self.paths.syntaxes_dir.clone();
        let win_handle = window.window_handle();
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("选择语法定义文件 (.sublime-syntax / .tmLanguage.json)".into()),
        });

        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(source_paths))) = rx.await else {
                return;
            };
            if source_paths.is_empty() {
                return;
            }
            let import_res = crate::syntax::SyntaxRegistry::global()
                .import_files(&syntaxes_dir, &source_paths);

            let _ = cx.update_window(win_handle, |_, window, cx| {
                if let Some(ws_ent) = weak.upgrade() {
                    ws_ent.update(cx, |ws, cx| {
                        ws.propagate_pane_preferences(cx);
                        match import_res {
                            Ok(pack) => {
                                let loaded = pack.loaded_custom_count();
                                window.push_notification(
                                    Notification::success(format!(
                                        "已导入 {} 个文件（当前生效自定义语法 {loaded} 个）",
                                        source_paths.len()
                                    )),
                                    cx,
                                );
                            }
                            Err(err) => {
                                window.push_notification(
                                    Notification::error(format!("导入语法文件失败：{err:#}")),
                                    cx,
                                );
                            }
                        }
                        window.refresh();
                        cx.notify();
                    });
                }
            });
        })
        .detach();
    }

    pub fn remove_syntax_extension(
        &mut self,
        file_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match crate::syntax::SyntaxRegistry::global()
            .remove_custom_file(&self.paths.syntaxes_dir, file_name)
        {
            Ok(_) => {
                self.propagate_pane_preferences(cx);
                window.refresh();
                cx.notify();
            }
            Err(err) => {
                window.push_notification(
                    Notification::error(format!("移除语法文件失败：{err:#}")),
                    cx,
                );
            }
        }
    }

    pub fn set_overview_markers(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.overview_markers = enabled;
        self.persist_settings(None, cx);
        self.propagate_pane_preferences(cx);
        self.record_syncable_mutation(cx);
    }

    pub fn set_follow_sftp_cwd(
        &mut self,
        follow: bool,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.settings.follow_sftp_cwd = follow;
        self.persist_settings(window.as_deref_mut(), cx);
        self.sftp_panel.update(cx, |p, cx| {
            p.follow_cwd = follow;
            cx.notify();
        });
        if follow && let Some(session) = self.sftp_state(cx).session {
            session.update(cx, |s, _| {
                if let Some(dir) = s.remote_cwd() {
                    s.remember_sftp_directory(dir.to_owned());
                }
            });
        }
        self.sync_sftp_state(window, cx);
        self.record_syncable_mutation(cx);
    }

    pub fn set_right_click_action(&mut self, action: RightClickAction, cx: &mut Context<Self>) {
        self.settings.right_click_action = action;
        self.persist_settings(None, cx);
        self.propagate_pane_preferences(cx);
        self.record_syncable_mutation(cx);
    }

    pub fn set_copy_on_select(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.copy_on_select = enabled;
        self.persist_settings(None, cx);
        self.propagate_pane_preferences(cx);
        self.record_syncable_mutation(cx);
    }

    pub fn set_shortcut(
        &mut self,
        action: ShortcutAction,
        chord: Option<ShortcutChord>,
        cx: &mut Context<Self>,
    ) -> Option<ShortcutAction> {
        let displaced = self.settings.shortcuts.set(action, chord);
        self.persist_settings(None, cx);
        self.propagate_pane_preferences(cx);
        self.record_syncable_mutation(cx);
        displaced
    }

    pub fn reset_shortcut(&mut self, action: ShortcutAction, cx: &mut Context<Self>) {
        self.settings.shortcuts.reset_one(action);
        self.persist_settings(None, cx);
        self.propagate_pane_preferences(cx);
        self.record_syncable_mutation(cx);
    }

    pub fn reset_all_shortcuts(&mut self, cx: &mut Context<Self>) {
        self.settings.shortcuts.reset_all();
        self.persist_settings(None, cx);
        self.propagate_pane_preferences(cx);
        self.record_syncable_mutation(cx);
    }

    fn propagate_pane_preferences(&mut self, cx: &mut Context<Self>) {
        let prefs = self.current_pane_preferences();
        let fam = self.settings.font_family.clone();
        let fsize = self.settings.font_size;
        self.sftp_panel.update(cx, |p, _| {
            p.set_editor_typography(fam, fsize);
        });
        for tab in &self.tabs {
            for pane in tab.panes() {
                pane.update(cx, |p, cx| p.sync_preferences(&prefs, cx));
            }
        }
    }

    fn create_pane_for_session(
        &self,
        session: Entity<TerminalSessionEntity>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TerminalPaneView> {
        cx.subscribe_in(
            &session,
            window,
            move |this, session_ent, event, window, cx| match event {
                SessionEntityEvent::TitleChanged(_) => {
                    if this.is_active_session(session_ent, cx) {
                        this.sync_sftp_state(Some(window), cx);
                    }
                    cx.notify();
                }
                SessionEntityEvent::PhaseChanged => {
                    this.reconcile_broadcast_targets(cx);
                    if this.is_active_session(session_ent, cx) {
                        this.sync_sftp_state(Some(window), cx);
                    }
                    this.sync_all_tabs_pane_states(cx);
                    cx.notify();
                }
                SessionEntityEvent::RemoteCwdChanged => {
                    if this.is_active_session(session_ent, cx) {
                        this.sync_sftp_state(Some(window), cx);
                    }
                }
            },
        )
        .detach();

        let prefs = self.current_pane_preferences();
        let pane = cx.new(|cx| TerminalPaneView::new(session, prefs, window, cx));
        cx.subscribe_in(&pane, window, |this, pane, event, window, cx| match event {
            TerminalPaneEvent::ReconnectRequested => {
                let session = pane.read(cx).session.clone();
                session.update(cx, |s, cx| {
                    if let Some(id) = s.ssh_host_id()
                        && this.hosts.get(id).is_some()
                    {
                        match ResolvedSshConfig::resolve_from_tree(
                            id,
                            &this.hosts,
                            &this.keychain,
                            this.credentials.as_ref(),
                        ) {
                            Ok(config) => s.replace_ssh_config(config),
                            Err(err) => {
                                window.push_notification(
                                    Notification::error(format!("读取重连凭据失败：{err:#}")),
                                    cx,
                                );
                                return;
                            }
                        }
                    }
                    s.reconnect(this.settings.scrollback_lines, cx);
                });
            }
            TerminalPaneEvent::Activate => this.activate_pane(pane, Some(window), cx),
            TerminalPaneEvent::SplitRequested(axis) => this.split_pane(pane, *axis, window, cx),
            TerminalPaneEvent::ToggleFloatRequested => this.toggle_float_pane(pane, window, cx),
            TerminalPaneEvent::ToggleMaximizeRequested => {
                this.toggle_maximize_pane(pane, window, cx)
            }
            TerminalPaneEvent::ToggleCollapseFloatingRequested => {
                this.toggle_collapse_floating_pane(pane, cx)
            }
            TerminalPaneEvent::BeginFloatingMove(pos) => this.begin_floating_move(pane, *pos, cx),
            TerminalPaneEvent::CloseRequested => this.close_pane(pane, window, cx),
            TerminalPaneEvent::BroadcastKeystroke(ks) => {
                this.forward_broadcast_keystroke(pane, ks, cx)
            }
            TerminalPaneEvent::BroadcastImeText(text) => {
                this.forward_broadcast_ime(pane, text, cx)
            }
            TerminalPaneEvent::BroadcastPaste(text) => {
                this.forward_broadcast_paste(pane, text, cx)
            }
        })
        .detach();
        pane
    }

    fn broadcast_key_set(&self) -> HashSet<(String, u64)> {
        self.broadcast_targets
            .as_ref()
            .map(|list| {
                list.iter()
                    .map(|b| (b.session_id.clone(), b.conn_epoch))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn reconcile_broadcast_targets(&mut self, cx: &App) {
        let Some(ref mut targets) = self.broadcast_targets else {
            return;
        };
        let mut live = HashSet::new();
        for tab in &self.tabs {
            for pane in tab.panes() {
                let s = pane.read(cx).session.read(cx);
                if matches!(s.phase, SessionPhase::Connected) {
                    live.insert((s.id.clone(), s.conn_epoch));
                }
            }
        }
        targets.retain(|b| live.contains(&(b.session_id.clone(), b.conn_epoch)));
        if targets.is_empty() {
            self.broadcast_targets = None;
        }
    }

    fn other_broadcast_sessions(
        &self,
        origin_pane: &Entity<TerminalPaneView>,
        cx: &App,
    ) -> Vec<Entity<TerminalSessionEntity>> {
        let Some(ref targets) = self.broadcast_targets else {
            return Vec::new();
        };
        let origin_session = origin_pane.read(cx).session.clone();
        let origin_key = {
            let s = origin_session.read(cx);
            (s.id.clone(), s.conn_epoch)
        };
        if !targets
            .iter()
            .any(|b| b.session_id == origin_key.0 && b.conn_epoch == origin_key.1)
        {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        seen.insert(origin_key);
        let mut peers = Vec::new();
        for tab in &self.tabs {
            for pane in tab.panes() {
                let sess = pane.read(cx).session.clone();
                let key = {
                    let s = sess.read(cx);
                    if !matches!(s.phase, SessionPhase::Connected) {
                        continue;
                    }
                    (s.id.clone(), s.conn_epoch)
                };
                if targets
                    .iter()
                    .any(|b| b.session_id == key.0 && b.conn_epoch == key.1)
                    && seen.insert(key)
                {
                    peers.push(sess);
                }
            }
        }
        peers
    }

    fn forward_broadcast_keystroke(
        &self,
        origin: &Entity<TerminalPaneView>,
        ks: &gpui_kit::Keystroke,
        cx: &mut Context<Self>,
    ) {
        for peer in self.other_broadcast_sessions(origin, cx) {
            peer.update(cx, |s, cx| {
                s.handle_keystroke(ks, cx);
            });
        }
    }

    fn forward_broadcast_ime(
        &self,
        origin: &Entity<TerminalPaneView>,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        for peer in self.other_broadcast_sessions(origin, cx) {
            peer.update(cx, |s, cx| s.send_ime_text(text, cx));
        }
    }

    fn forward_broadcast_paste(
        &self,
        origin: &Entity<TerminalPaneView>,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        for peer in self.other_broadcast_sessions(origin, cx) {
            peer.update(cx, |s, cx| s.send_paste(text, cx));
        }
    }

    pub fn start_broadcast_all_ssh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sessions = self.connected_ssh_sessions_all(cx);
        if sessions.is_empty() {
            window.push_notification(
                Notification::info("当前没有已连接的 SSH 会话可供广播"),
                cx,
            );
            return;
        }
        let bindings: Vec<SftpBindingKey> = sessions
            .iter()
            .map(|s| {
                let sr = s.read(cx);
                SftpBindingKey {
                    session_id: sr.id.clone(),
                    conn_epoch: sr.conn_epoch,
                }
            })
            .collect();
        let count = bindings.len();
        self.broadcast_targets = Some(bindings);
        self.center_mode = WorkspaceCenterMode::Terminals;
        self.sync_sftp_state(Some(window), cx);
        self.sync_all_tabs_pane_states(cx);
        self.focus_active_pane(window, cx);
        window.push_notification(
            Notification::info(format!("已开启实时键盘广播（共 {count} 台 SSH 会话）")),
            cx,
        );
        cx.notify();
    }

    pub fn open_broadcast_session_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let choices = self.all_connected_session_choices(cx);
        if choices.is_empty() {
            window.push_notification(Notification::info("当前没有已连接的终端会话"), cx);
            return;
        }
        let preselected: Vec<(String, u64)> = self
            .broadcast_targets
            .as_ref()
            .map(|list| {
                list.iter()
                    .map(|b| (b.session_id.clone(), b.conn_epoch))
                    .collect()
            })
            .unwrap_or_default();
        let ws = cx.entity();
        open_session_picker_modal(
            "选择实时键盘广播目标会话",
            "开启同步广播",
            choices,
            preselected,
            window,
            cx,
            move |picked, window, cx| {
                ws.update(cx, |this, cx| {
                    let bindings: Vec<SftpBindingKey> = picked
                        .into_iter()
                        .map(|(session_id, conn_epoch)| SftpBindingKey {
                            session_id,
                            conn_epoch,
                        })
                        .collect();
                    this.broadcast_targets = (!bindings.is_empty()).then_some(bindings);
                    this.center_mode = WorkspaceCenterMode::Terminals;
                    this.sync_sftp_state(Some(window), cx);
                    this.sync_all_tabs_pane_states(cx);
                    this.focus_active_pane(window, cx);
                    cx.notify();
                });
            },
        );
    }

    pub fn stop_broadcast(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.broadcast_targets.take().is_some() {
            self.sync_all_tabs_pane_states(cx);
            self.focus_active_pane(window, cx);
            cx.notify();
        }
    }

    fn sync_all_tabs_pane_states(&self, cx: &mut App) {
        let active_tid = self.active_tab_id.as_deref();
        let bcast = self.broadcast_key_set();
        for tab in &self.tabs {
            let is_tab_active = self.center_mode == WorkspaceCenterMode::Terminals
                && active_tid == Some(tab.id.as_str());
            tab.sync_pane_states(is_tab_active, &bcast, cx);
        }
    }

    fn current_stage_dimensions(&self) -> (f32, f32) {
        if let Some(b) = self.center_stage_bounds.get() {
            (
                f32::from(b.size.width).max(1.0),
                f32::from(b.size.height).max(1.0),
            )
        } else {
            (960.0, 640.0)
        }
    }

    fn dock_floating_entry_into_root(
        root: &mut PaneLayoutNode,
        entry: FloatingPaneEntry,
        cx: &mut App,
    ) {
        if let Some(anchor) = entry.dock_anchor
            && let Some(neighbor) = anchor.neighbor.upgrade()
            && root.split_target(&neighbor, anchor.axis, entry.pane.clone(), anchor.before, cx)
        {
            return;
        }
        if let Some(last) = root.last_leaf() {
            let _ = root.split_target(&last, TabSplitAxis::Horizontal, entry.pane, false, cx);
        }
    }

    fn is_active_session(&self, session: &Entity<TerminalSessionEntity>, cx: &App) -> bool {
        let Some(active_id) = &self.active_tab_id else {
            return false;
        };
        let Some(tab) = self.tabs.iter().find(|t| &t.id == active_id) else {
            return false;
        };
        let Some(pane) = tab.active_pane() else {
            return false;
        };
        &pane.read(cx).session == session
    }

    pub fn activate_pane(
        &mut self,
        pane: &Entity<TerminalPaneView>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.panes().contains(pane)) else {
            return;
        };
        let mut changed = false;
        if let Some(ix) = tab.floating.iter().position(|e| &e.pane == pane)
            && ix + 1 < tab.floating.len()
        {
            let entry = tab.floating.remove(ix);
            tab.floating.push(entry);
            changed = true;
        }
        if tab.maximized_pane.as_ref().is_some_and(|mp| mp != pane) {
            tab.maximized_pane = None;
            changed = true;
        }
        if tab.active_pane != *pane {
            tab.active_pane = pane.clone();
            changed = true;
        }
        if changed {
            self.sync_all_tabs_pane_states(cx);
            self.sync_sftp_state(window, cx);
            cx.notify();
        }
    }

    pub fn toggle_maximize_pane(
        &mut self,
        pane: &Entity<TerminalPaneView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.floating_drag = None;
        let Some(tab) = self.tabs.iter_mut().find(|t| t.panes().contains(pane)) else {
            return;
        };
        if tab.panes().len() <= 1 {
            tab.maximized_pane = None;
            return;
        }
        if tab.maximized_pane.as_ref() == Some(pane) {
            tab.maximized_pane = None;
        } else {
            tab.maximized_pane = Some(pane.clone());
        }
        if let Some(ix) = tab.floating.iter().position(|e| &e.pane == pane)
            && ix + 1 < tab.floating.len()
        {
            let entry = tab.floating.remove(ix);
            tab.floating.push(entry);
        }
        tab.active_pane = pane.clone();
        pane.focus_handle(cx).focus(window, cx);
        self.sync_all_tabs_pane_states(cx);
        self.sync_sftp_state(Some(window), cx);
        cx.notify();
    }

    pub fn toggle_float_pane(
        &mut self,
        pane: &Entity<TerminalPaneView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.floating_drag = None;
        let (stage_w, stage_h) = self.current_stage_dimensions();
        let Some(tab) = self.tabs.iter_mut().find(|t| t.panes().contains(pane)) else {
            return;
        };
        if tab.panes().len() <= 1 {
            return;
        }

        if let Some(ix) = tab.floating.iter().position(|e| &e.pane == pane) {
            let entry = tab.floating.remove(ix);
            Self::dock_floating_entry_into_root(&mut tab.root, entry, cx);
            if tab.maximized_pane.as_ref() == Some(pane) {
                tab.maximized_pane = None;
            }
            tab.active_pane = pane.clone();
        } else {
            if tab.tiled_panes().len() == 1 && !tab.floating.is_empty() {
                let oldest = tab.floating.remove(0);
                Self::dock_floating_entry_into_root(&mut tab.root, oldest, cx);
            }
            let dock_anchor = tab.root.find_dock_anchor(pane);
            let Some(new_root) = tab.root.clone().remove_pane(pane, cx) else {
                return;
            };
            tab.root = new_root;
            tab.maximized_pane = None;

            let mut rect = FloatingRect::default_for_stage(stage_w, stage_h);
            let stagger = (tab.floating.len() as f32) * 22.0;
            rect.x = (rect.x - stagger).max(8.0);
            rect.y = (rect.y - stagger).max(8.0);
            let rect = clamp_floating_rect(rect, stage_w, stage_h, false);
            let particles = cx.new(FloatingBorderParticles::new);
            tab.floating.push(FloatingPaneEntry {
                pane: pane.clone(),
                rect,
                collapsed: false,
                dock_anchor,
                particles,
            });
            tab.active_pane = pane.clone();
        }

        pane.focus_handle(cx).focus(window, cx);
        self.sync_all_tabs_pane_states(cx);
        self.sync_sftp_state(Some(window), cx);
        cx.notify();
    }

    pub fn toggle_collapse_floating_pane(
        &mut self,
        pane: &Entity<TerminalPaneView>,
        cx: &mut Context<Self>,
    ) {
        self.floating_drag = None;
        let (stage_w, stage_h) = self.current_stage_dimensions();
        let Some(tab) = self.tabs.iter_mut().find(|t| t.panes().contains(pane)) else {
            return;
        };
        let Some(entry) = tab.floating.iter_mut().find(|e| &e.pane == pane) else {
            return;
        };
        entry.collapsed = !entry.collapsed;
        entry.rect = clamp_floating_rect(entry.rect, stage_w, stage_h, entry.collapsed);
        self.sync_all_tabs_pane_states(cx);
        cx.notify();
    }

    fn begin_floating_move(
        &mut self,
        pane: &Entity<TerminalPaneView>,
        mouse_pos: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let (stage_w, stage_h) = self.current_stage_dimensions();
        let Some(active_tid) = self.active_tab_id.clone() else {
            return;
        };
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == active_tid) else {
            return;
        };
        if tab.maximized_pane.is_some() {
            return;
        }
        let Some(ix) = tab.floating.iter().position(|e| &e.pane == pane) else {
            return;
        };
        let mut entry = tab.floating.remove(ix);
        let start_rect = clamp_floating_rect(entry.rect, stage_w, stage_h, entry.collapsed);
        entry.rect = start_rect;
        tab.floating.push(entry);
        tab.active_pane = pane.clone();
        self.floating_drag = Some(ActiveFloatingDrag::Move {
            tab_id: active_tid,
            pane: pane.clone(),
            start_mouse: mouse_pos,
            start_rect,
        });
        self.sync_all_tabs_pane_states(cx);
        cx.notify();
    }

    fn begin_floating_resize(
        &mut self,
        pane: Entity<TerminalPaneView>,
        edge: ResizeEdge,
        mouse_pos: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        pane.focus_handle(cx).focus(window, cx);
        let (stage_w, stage_h) = self.current_stage_dimensions();
        let Some(active_tid) = self.active_tab_id.clone() else {
            return;
        };
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == active_tid) else {
            return;
        };
        if tab.maximized_pane.is_some() {
            return;
        }
        let Some(ix) = tab.floating.iter().position(|e| e.pane == pane) else {
            return;
        };
        if tab.floating[ix].collapsed {
            return;
        }
        let mut entry = tab.floating.remove(ix);
        let start_rect = clamp_floating_rect(entry.rect, stage_w, stage_h, false);
        entry.rect = start_rect;
        tab.floating.push(entry);
        tab.active_pane = pane.clone();
        self.floating_drag = Some(ActiveFloatingDrag::Resize {
            tab_id: active_tid,
            pane,
            edge,
            start_mouse: mouse_pos,
            start_rect,
        });
        self.sync_all_tabs_pane_states(cx);
        self.sync_sftp_state(Some(window), cx);
        cx.notify();
    }

    fn update_floating_drag(&mut self, mouse_pos: Point<Pixels>, cx: &mut Context<Self>) {
        let (stage_w, stage_h) = self.current_stage_dimensions();
        match &self.floating_drag {
            Some(ActiveFloatingDrag::Move {
                tab_id,
                pane,
                start_mouse,
                start_rect,
            }) => {
                let dx = f32::from(mouse_pos.x - start_mouse.x);
                let dy = f32::from(mouse_pos.y - start_mouse.y);
                let sr = *start_rect;
                if let Some(tab) = self.tabs.iter_mut().find(|t| &t.id == tab_id)
                    && let Some(entry) = tab.floating.iter_mut().find(|e| &e.pane == pane)
                {
                    let candidate = FloatingRect {
                        x: sr.x + dx,
                        y: sr.y + dy,
                        ..sr
                    };
                    entry.rect = clamp_floating_rect(candidate, stage_w, stage_h, entry.collapsed);
                    cx.notify();
                }
            }
            Some(ActiveFloatingDrag::Resize {
                tab_id,
                pane,
                edge,
                start_mouse,
                start_rect,
            }) => {
                let dx = f32::from(mouse_pos.x - start_mouse.x);
                let dy = f32::from(mouse_pos.y - start_mouse.y);
                let sr = *start_rect;
                let resize_edge = *edge;
                if let Some(tab) = self.tabs.iter_mut().find(|t| &t.id == tab_id)
                    && let Some(entry) = tab.floating.iter_mut().find(|e| &e.pane == pane)
                {
                    entry.rect = apply_resize_delta(sr, resize_edge, dx, dy, stage_w, stage_h);
                    cx.notify();
                }
            }
            None => {}
        }
    }

    pub fn close_pane(
        &mut self,
        pane: &Entity<TerminalPaneView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .floating_drag
            .as_ref()
            .is_some_and(|drag| match drag {
                ActiveFloatingDrag::Move { pane: p, .. }
                | ActiveFloatingDrag::Resize { pane: p, .. } => p == pane,
            })
        {
            self.floating_drag = None;
        }

        let Some(tab) = self.tabs.iter_mut().find(|t| t.panes().contains(pane)) else {
            return;
        };

        if tab.panes().len() <= 1 {
            let tab_id = tab.id.clone();
            self.close_tab(&tab_id, window, cx);
            return;
        }

        if tab.maximized_pane.as_ref() == Some(pane) {
            tab.maximized_pane = None;
        }

        if let Some(fl_ix) = tab.floating.iter().position(|e| &e.pane == pane) {
            tab.floating.remove(fl_ix);
        } else if let Some(updated_root) = tab.root.clone().remove_pane(pane, cx) {
            tab.root = updated_root;
        } else if !tab.floating.is_empty() {
            let promoted = tab.floating.remove(0);
            tab.root = PaneLayoutNode::Leaf(promoted.pane);
        } else {
            let tab_id = tab.id.clone();
            self.close_tab(&tab_id, window, cx);
            return;
        }

        if tab.panes().len() <= 1 {
            tab.maximized_pane = None;
        }

        if tab.active_pane == *pane {
            let next_pane = tab
                .floating
                .last()
                .map(|e| e.pane.clone())
                .or_else(|| tab.tiled_panes().pop());
            if let Some(next_pane) = next_pane {
                next_pane.focus_handle(cx).focus(window, cx);
                tab.active_pane = next_pane;
            }
        }
        self.reconcile_broadcast_targets(cx);
        self.sync_all_tabs_pane_states(cx);
        self.sync_sftp_state(Some(window), cx);
        cx.notify();
    }

    pub fn open_local_shell_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.floating_drag = None;
        self.launcher.open = false;
        self.local_shell_counter += 1;
        let title = format!("本地终端 {}", self.local_shell_counter);
        tracing::info!(title = %title, "打开新建本地终端标签页");
        let fsize = self.settings.font_size;
        let sb = self.settings.scrollback_lines;
        let rt = self.tokio_handle.clone();

        let session = cx.new(|cx| TerminalSessionEntity::new_local(title, fsize, sb, rt, cx));
        let pane = self.create_pane_for_session(session, window, cx);
        let focus = pane.focus_handle(cx);

        let tab_id = uuid::Uuid::new_v4().to_string();
        self.tabs.push(WorkspaceTab::new(tab_id.clone(), pane));
        self.active_tab_id = Some(tab_id);
        self.center_mode = WorkspaceCenterMode::Terminals;
        self.sync_all_tabs_pane_states(cx);
        self.sync_sftp_state(Some(window), cx);
        self.scroll_active_tab_into_view();
        focus.focus(window, cx);
        cx.notify();
    }

    fn spawn_ssh_pane_for_host(
        &mut self,
        host_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<TerminalPaneView>> {
        let resolved = match ResolvedSshConfig::resolve_from_tree(
            host_id,
            &self.hosts,
            &self.keychain,
            self.credentials.as_ref(),
        ) {
            Ok(cfg) => cfg,
            Err(err) => {
                tracing::warn!(host_id = %host_id, error = ?err, "解析 SSH 主机连接配置失败");
                window.push_notification(
                    Notification::error(format!("无法发起连接：{err:#}")),
                    cx,
                );
                return None;
            }
        };
        self.record_recent_host(host_id);
        let kh = self.known_hosts.clone();
        let fsize = self.settings.font_size;
        let sb = self.settings.scrollback_lines;
        let rt = self.tokio_handle.clone();
        let session =
            cx.new(|cx| TerminalSessionEntity::new_ssh(resolved, kh, fsize, sb, rt, cx));
        Some(self.create_pane_for_session(session, window, cx))
    }

    pub fn connect_host_in_new_tab(
        &mut self,
        host_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.floating_drag = None;
        self.launcher.open = false;
        let Some(pane) = self.spawn_ssh_pane_for_host(host_id, window, cx) else {
            return false;
        };
        let focus = pane.focus_handle(cx);
        let tab_id = uuid::Uuid::new_v4().to_string();
        self.tabs.push(WorkspaceTab::new(tab_id.clone(), pane));
        self.active_tab_id = Some(tab_id);
        self.center_mode = WorkspaceCenterMode::Terminals;
        self.sync_all_tabs_pane_states(cx);
        self.sync_sftp_state(Some(window), cx);
        self.scroll_active_tab_into_view();
        focus.focus(window, cx);
        cx.notify();
        true
    }

    pub fn connect_hosts_in_tabs(
        &mut self,
        node_ids: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let host_ids = self.hosts.expand_host_ids(node_ids);
        if host_ids.is_empty() {
            return false;
        }
        self.floating_drag = None;
        self.launcher.open = false;
        let mut last_focus = None;
        for hid in &host_ids {
            if let Some(pane) = self.spawn_ssh_pane_for_host(hid, window, cx) {
                last_focus = Some(pane.focus_handle(cx));
                let tab_id = uuid::Uuid::new_v4().to_string();
                self.tabs.push(WorkspaceTab::new(tab_id.clone(), pane));
                self.active_tab_id = Some(tab_id);
            }
        }
        if let Some(focus) = last_focus {
            self.center_mode = WorkspaceCenterMode::Terminals;
            self.sync_all_tabs_pane_states(cx);
            self.sync_sftp_state(Some(window), cx);
            self.scroll_active_tab_into_view();
            focus.focus(window, cx);
            cx.notify();
            return true;
        }
        false
    }

    pub fn connect_hosts_in_grid(
        &mut self,
        node_ids: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let host_ids = self.hosts.expand_host_ids(node_ids);
        if host_ids.is_empty() {
            return false;
        }
        self.floating_drag = None;
        self.launcher.open = false;
        let mut panes = Vec::with_capacity(host_ids.len());
        for hid in &host_ids {
            if let Some(pane) = self.spawn_ssh_pane_for_host(hid, window, cx) {
                panes.push(pane);
            }
        }
        if panes.is_empty() {
            return false;
        }
        let mut first_new_tab_id = None;
        let mut first_focus = None;
        for chunk in panes.chunks(MAX_PANES_PER_TAB) {
            if let Some(root) = PaneLayoutNode::build_balanced_grid(chunk, cx) {
                let active_pane = chunk[0].clone();
                if first_focus.is_none() {
                    first_focus = Some(active_pane.focus_handle(cx));
                }
                let tab_id = uuid::Uuid::new_v4().to_string();
                if first_new_tab_id.is_none() {
                    first_new_tab_id = Some(tab_id.clone());
                }
                self.tabs
                    .push(WorkspaceTab::from_layout(tab_id, root, active_pane));
            }
        }
        if let Some(tid) = first_new_tab_id {
            self.active_tab_id = Some(tid);
            self.center_mode = WorkspaceCenterMode::Terminals;
            self.sync_all_tabs_pane_states(cx);
            self.sync_sftp_state(Some(window), cx);
            self.scroll_active_tab_into_view();
            if let Some(focus) = first_focus {
                focus.focus(window, cx);
            }
            cx.notify();
            return true;
        }
        false
    }

    pub fn connect_host_in_split(
        &mut self,
        host_id: &str,
        horizontal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(target_pane) = self.active_tab().and_then(WorkspaceTab::active_pane) else {
            return self.connect_host_in_new_tab(host_id, window, cx);
        };
        if self
            .active_tab()
            .is_some_and(|t| t.panes().len() >= MAX_PANES_PER_TAB)
        {
            window.push_notification(
                Notification::info(format!("单个标签页最多支持 {MAX_PANES_PER_TAB} 个分屏面板")),
                cx,
            );
            return false;
        }
        let Some(pane) = self.spawn_ssh_pane_for_host(host_id, window, cx) else {
            return false;
        };
        self.attach_split_to_target(
            &target_pane,
            pane,
            if horizontal {
                TabSplitAxis::Horizontal
            } else {
                TabSplitAxis::Vertical
            },
            window,
            cx,
        )
    }

    pub fn split_active_tab(
        &mut self,
        axis: TabSplitAxis,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(cur_pane) = self.active_tab().and_then(WorkspaceTab::active_pane) else {
            return;
        };
        self.split_pane(&cur_pane, axis, window, cx);
    }

    pub fn split_pane(
        &mut self,
        target_pane: &Entity<TerminalPaneView>,
        axis: TabSplitAxis,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.iter().find(|t| t.panes().contains(target_pane)) else {
            return;
        };
        if tab.panes().len() >= MAX_PANES_PER_TAB {
            window.push_notification(
                Notification::info(format!("单个标签页最多支持 {MAX_PANES_PER_TAB} 个分屏面板")),
                cx,
            );
            return;
        }
        let cur_kind = target_pane.read(cx).session.read(cx).kind.clone();
        let fsize = self.settings.font_size;
        let sb = self.settings.scrollback_lines;
        let rt = self.tokio_handle.clone();

        let new_session = match cur_kind {
            SessionKind::LocalShell => {
                self.local_shell_counter += 1;
                let t = format!("本地终端 {}", self.local_shell_counter);
                cx.new(|cx| TerminalSessionEntity::new_local(t, fsize, sb, rt, cx))
            }
            SessionKind::Ssh {
                config,
                known_hosts,
            } => {
                cx.new(|cx| TerminalSessionEntity::new_ssh(*config, known_hosts, fsize, sb, rt, cx))
            }
        };

        let new_pane = self.create_pane_for_session(new_session, window, cx);
        self.attach_split_to_target(target_pane, new_pane, axis, window, cx);
    }

    fn attach_split_to_target(
        &mut self,
        target_pane: &Entity<TerminalPaneView>,
        new_pane: Entity<TerminalPaneView>,
        axis: TabSplitAxis,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.floating_drag = None;
        let focus = new_pane.focus_handle(cx);
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|t| t.panes().contains(target_pane))
        else {
            return false;
        };
        let tab_id = tab.id.clone();
        tab.maximized_pane = None;
        if let Some(fl_ix) = tab.floating.iter().position(|e| &e.pane == target_pane) {
            let entry = tab.floating.remove(fl_ix);
            Self::dock_floating_entry_into_root(&mut tab.root, entry, cx);
        }
        if !tab
            .root
            .split_target(target_pane, axis, new_pane.clone(), false, cx)
        {
            return false;
        }
        tab.active_pane = new_pane;
        self.active_tab_id = Some(tab_id);
        self.center_mode = WorkspaceCenterMode::Terminals;
        self.sync_all_tabs_pane_states(cx);
        self.sync_sftp_state(Some(window), cx);
        focus.focus(window, cx);
        cx.notify();
        true
    }

    fn active_tab(&self) -> Option<&WorkspaceTab> {
        let id = self.active_tab_id.as_ref()?;
        self.tabs.iter().find(|tab| &tab.id == id)
    }

    fn focus_active_pane(&self, window: &mut Window, cx: &mut App) {
        if self.center_mode == WorkspaceCenterMode::Terminals
            && let Some(pane) = self.active_tab().and_then(WorkspaceTab::active_pane)
        {
            pane.focus_handle(cx).focus(window, cx);
        } else {
            self.focus_handle.focus(window, cx);
        }
    }

    pub fn tab_strip_scroll_handle(&self) -> &gpui_kit::ScrollHandle {
        &self.tab_scroll_handle
    }

    pub fn left_vault_btn_bounds(&self) -> Option<Bounds<Pixels>> {
        self.left_vault_bounds.get()
    }

    pub fn left_launcher_btn_bounds(&self) -> Option<Bounds<Pixels>> {
        self.left_launcher_bounds.get()
    }

    pub fn titlebar_drag_bounds(&self) -> Option<Bounds<Pixels>> {
        self.drag_bounds.get()
    }

    fn scroll_active_tab_into_view(&self) {
        if let Some(ix) = self
            .tabs
            .iter()
            .position(|t| Some(&t.id) == self.active_tab_id.as_ref())
        {
            self.tab_scroll_handle.scroll_to_item(ix * 2);
        }
    }

    pub fn select_tab(&mut self, tab_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.floating_drag = None;
        self.launcher.open = false;
        self.active_tab_id = Some(tab_id.to_string());
        self.center_mode = WorkspaceCenterMode::Terminals;
        self.sync_all_tabs_pane_states(cx);
        self.focus_active_pane(window, cx);
        self.sync_sftp_state(Some(window), cx);
        self.scroll_active_tab_into_view();
        cx.notify();
    }

    pub fn close_tab(&mut self, tab_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        let closing_active = self.active_tab_id.as_deref() == Some(tab_id);
        self.tabs.remove(idx);
        self.reconcile_broadcast_targets(cx);
        if closing_active {
            self.floating_drag = None;
            self.active_tab_id = self
                .tabs
                .get(idx)
                .or_else(|| self.tabs.last())
                .map(|t| t.id.clone());
            let was_in_terminals = self.center_mode == WorkspaceCenterMode::Terminals;
            if self.tabs.is_empty() {
                self.center_mode = WorkspaceCenterMode::Vault(self.last_vault_section);
            }
            if was_in_terminals {
                self.focus_active_pane(window, cx);
            }
            self.sync_sftp_state(Some(window), cx);
        }
        self.sync_all_tabs_pane_states(cx);
        self.scroll_active_tab_into_view();
        cx.notify();
    }

    pub fn close_other_tabs(&mut self, keep_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.floating_drag = None;
        self.tabs.retain(|t| t.id == keep_id);
        self.active_tab_id = self.tabs.first().map(|t| t.id.clone());
        if self.tabs.is_empty() {
            self.center_mode = WorkspaceCenterMode::Vault(self.last_vault_section);
        } else {
            self.center_mode = WorkspaceCenterMode::Terminals;
        }
        self.reconcile_broadcast_targets(cx);
        self.sync_all_tabs_pane_states(cx);
        self.focus_active_pane(window, cx);
        self.sync_sftp_state(Some(window), cx);
        self.scroll_active_tab_into_view();
        cx.notify();
    }

    pub fn clone_tab(&mut self, tab_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else {
            return;
        };
        let Some(pane) = tab.active_pane() else {
            return;
        };
        let kind = pane.read(cx).session.read(cx).kind.clone();
        match kind {
            SessionKind::LocalShell => self.open_local_shell_tab(window, cx),
            SessionKind::Ssh {
                config,
                known_hosts,
            } => {
                self.floating_drag = None;
                let fsize = self.settings.font_size;
                let sb = self.settings.scrollback_lines;
                let rt = self.tokio_handle.clone();
                let session = cx.new(|cx| {
                    TerminalSessionEntity::new_ssh(*config, known_hosts, fsize, sb, rt, cx)
                });
                let new_pane = self.create_pane_for_session(session, window, cx);
                let focus = new_pane.focus_handle(cx);
                let new_id = uuid::Uuid::new_v4().to_string();
                self.tabs.push(WorkspaceTab::new(new_id.clone(), new_pane));
                self.active_tab_id = Some(new_id);
                self.center_mode = WorkspaceCenterMode::Terminals;
                self.sync_all_tabs_pane_states(cx);
                self.sync_sftp_state(Some(window), cx);
                self.scroll_active_tab_into_view();
                focus.focus(window, cx);
                cx.notify();
            }
        }
    }

    fn active_tab_has_ssh(&self, cx: &App) -> bool {
        self.active_tab().is_some_and(|tab| {
            tab.panes()
                .iter()
                .any(|pane| pane.read(cx).session.read(cx).is_ssh())
        })
    }

    fn sftp_state(&self, cx: &App) -> WorkspaceSftpState {
        let ssh_tab =
            self.center_mode == WorkspaceCenterMode::Terminals && self.active_tab_has_ssh(cx);
        let transfer_count = self.sftp_panel.read(cx).active_or_failed_transfer_count();
        let session = self
            .active_tab()
            .filter(|_| ssh_tab)
            .map(|tab| tab.active_pane.read(cx).session.clone());
        WorkspaceSftpState {
            ssh_tab,
            toolbar_visible: ssh_tab || transfer_count > 0,
            open: if ssh_tab {
                self.settings.show_sftp_panel
            } else {
                self.sftp_queue_open && transfer_count > 0
            },
            transfer_count,
            session,
        }
    }

    pub fn effective_sftp_panel_open(&self, cx: &App) -> bool {
        self.sftp_state(cx).open
    }

    fn sync_sftp_state(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if self.center_mode != WorkspaceCenterMode::Vault(VaultSection::Hosts) {
            self.vault_marquee.cancel();
        }
        let state = self.sftp_state(cx);
        if state.ssh_tab || !state.toolbar_visible {
            self.sftp_queue_open = false;
        }
        let binding = state.session.and_then(|session| {
            let s = session.read(cx);
            Some((
                s.sftp_service()?,
                SftpTarget {
                    binding: SftpBindingKey {
                        session_id: s.id.clone(),
                        conn_epoch: s.conn_epoch,
                    },
                    session_label: s.tab_title(),
                    dir: s
                        .sftp_directory(self.settings.follow_sftp_cwd)
                        .unwrap_or("")
                        .to_owned(),
                },
            ))
        });
        self.sftp_panel
            .update(cx, |p, cx| p.sync_session(state.open, binding, window, cx));
    }

    fn record_recent_host(&mut self, host_id: &str) {
        self.recent_host_ids.retain(|id| id != host_id);
        self.recent_host_ids.insert(0, host_id.to_string());
        self.recent_host_ids.truncate(12);
        self.refresh_launcher_hosts();
        let _ = self.store.save_recent_hosts(&self.recent_host_ids);
    }

    // --- Asset, Snippet Broadcast & SSH Key Studio CRUD ---

    pub fn toggle_folder(&mut self, folder_id: &str, cx: &mut Context<Self>) {
        if self.hosts.toggle_folder_expanded(folder_id) {
            let _ = self.store.save_hosts(&self.hosts);
            cx.notify();
        }
    }

    pub fn open_folder_dialog(
        &mut self,
        parent_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ws = cx.entity().clone();
        open_simple_name_dialog(
            "新建主机分组文件夹",
            "文件夹名称",
            "",
            window,
            cx,
            move |name, window, cx| {
                ws.update(cx, |this, cx| {
                    let mut hosts = this.hosts.clone();
                    hosts.upsert(HostNode::new_folder(name, parent_id.clone()));
                    if let Err(err) = this.store.save_hosts(&hosts) {
                        window.push_notification(
                            Notification::error(format!("新建主机分组失败：{err:#}")),
                            cx,
                        );
                        return;
                    }
                    this.hosts = hosts;
                    this.refresh_launcher_hosts();
                    this.record_syncable_mutation(cx);
                });
            },
        );
    }

    pub fn open_rename_folder_dialog(
        &mut self,
        folder_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(node) = self.hosts.get(folder_id) else {
            return;
        };
        let cur_name = node.name.clone();
        let fid = folder_id.to_string();
        let ws = cx.entity().clone();
        open_simple_name_dialog(
            "重命名分组文件夹",
            "新分组名称",
            &cur_name,
            window,
            cx,
            move |new_name, window, cx| {
                ws.update(cx, |this, cx| {
                    let mut hosts = this.hosts.clone();
                    if hosts.rename_node(&fid, new_name) {
                        if let Err(err) = this.store.save_hosts(&hosts) {
                            window.push_notification(
                                Notification::error(format!("重命名主机分组失败：{err:#}")),
                                cx,
                            );
                            return;
                        }
                        this.hosts = hosts;
                        this.refresh_launcher_hosts();
                        this.record_syncable_mutation(cx);
                    }
                });
            },
        );
    }

    pub fn open_host_dialog(
        &mut self,
        editing_id: Option<String>,
        default_parent_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editing_node = editing_id
            .as_deref()
            .and_then(|id| self.hosts.get(id))
            .cloned();
        let existing_secrets = match editing_id.as_deref() {
            Some(id) => match self.credentials.get_payload(&host_secret_key(id)) {
                Ok(sec) => sec.unwrap_or_default(),
                Err(err) => {
                    window.push_notification(
                        Notification::error(format!("读取已保存主机凭据失败：{err:#}")),
                        cx,
                    );
                    return;
                }
            },
            None => SecretPayload::default(),
        };
        let folders = self.hosts.folders();
        let jump_candidates: Vec<(String, String)> = self
            .hosts
            .hosts()
            .into_iter()
            .filter(|n| editing_id.as_deref() != Some(n.id.as_str()))
            .map(|n| (n.id.clone(), n.name.clone()))
            .collect();
        let keychains = self.keychain.clone();
        let ws = cx.entity().clone();

        open_ssh_host_modal(
            ws,
            SshHostModalInit {
                editing_node,
                existing_secrets,
                default_parent_id,
                folders,
                jump_candidates,
                keychains,
            },
            window,
            cx,
        );
    }

    pub fn save_host_node(
        &mut self,
        node: HostNode,
        secrets: SecretPayload,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Err(err) = self
            .credentials
            .put_payload(&host_secret_key(&node.id), &secrets)
        {
            window.push_notification(
                Notification::error(format!("保存安全凭据失败：{err:#}")),
                cx,
            );
            return false;
        }
        let mut hosts = self.hosts.clone();
        hosts.upsert(node);
        if let Err(err) = self.store.save_hosts(&hosts) {
            window.push_notification(Notification::error(format!("保存主机失败：{err:#}")), cx);
            return false;
        }
        self.hosts = hosts;
        self.refresh_launcher_hosts();
        self.record_syncable_mutation(cx);
        true
    }

    pub fn clone_host(&mut self, host_id: &str, cx: &mut Context<Self>) {
        let Some(orig) = self.hosts.get(host_id).cloned() else {
            return;
        };
        let Some(cfg) = orig.as_host().cloned() else {
            return;
        };
        let copy_node =
            HostNode::new_host(format!("{} (副本)", orig.name), orig.parent_id.clone(), cfg);
        let copied = self
            .credentials
            .get_payload(&host_secret_key(host_id))
            .and_then(|secrets| {
                if let Some(secrets) = secrets {
                    self.credentials
                        .put_payload(&host_secret_key(&copy_node.id), &secrets)?;
                }
                Ok(())
            });
        if let Err(err) = copied {
            tracing::error!(error = %err, "复制主机凭据失败");
            return;
        }
        let mut hosts = self.hosts.clone();
        hosts.upsert(copy_node);
        if let Err(err) = self.store.save_hosts(&hosts) {
            tracing::error!(error = %err, "保存主机副本失败");
            return;
        }
        self.hosts = hosts;
        self.refresh_launcher_hosts();
        self.record_syncable_mutation(cx);
    }

    pub fn confirm_delete_host_node(
        &mut self,
        node_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(node) = self.hosts.get(node_id) else {
            return;
        };
        let desc = self.hosts.descendant_count(node_id);
        let (title, msg) = if node.is_folder() {
            (
                "删除分组文件夹",
                if desc > 0 {
                    format!(
                        "确定删除分组 `{}` 及其包含的 {} 个子项（含保存的凭据）吗？",
                        node.name, desc
                    )
                } else {
                    format!("确定删除空分组 `{}` 吗？", node.name)
                },
            )
        } else {
            (
                "删除主机",
                format!("确定永久删除 SSH 主机 `{}` 及其保存的凭据吗？", node.name),
            )
        };
        let ws = cx.entity().clone();
        let target_id = node_id.to_string();
        open_confirm_dialog(title, msg, "确认删除", window, cx, move |_, cx| {
            ws.update(cx, |this, cx| this.delete_host_node(&target_id, cx));
        });
    }

    pub fn confirm_delete_multiple_hosts(
        &mut self,
        host_ids: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if host_ids.is_empty() {
            return;
        }
        let count = host_ids.len();
        let ws = cx.entity().clone();
        open_confirm_dialog(
            format!("批量删除 {count} 台主机"),
            format!("确定永久删除选中的 {count} 台 SSH 主机及其保存的凭据吗？此操作无法撤销。"),
            "确认删除",
            window,
            cx,
            move |window, cx| {
                ws.update(cx, |this, cx| {
                    let mut hosts = this.hosts.clone();
                    let mut removed_all = Vec::new();
                    for id in &host_ids {
                        removed_all.extend(hosts.remove_cascade(id));
                    }
                    if let Err(err) = this.store.save_hosts(&hosts) {
                        window.push_notification(
                            Notification::error(format!("批量删除主机失败：{err:#}")),
                            cx,
                        );
                        return;
                    }
                    this.hosts = hosts;
                    for rid in &removed_all {
                        if let Err(err) = this.credentials.delete(&host_secret_key(rid)) {
                            tracing::error!(error = %err, "清理已删除主机的凭据失败");
                        }
                        this.recent_host_ids.retain(|x| x != rid);
                    }
                    this.vault_host_selection.clear();
                    this.refresh_launcher_hosts();
                    if let Err(err) = this.store.save_recent_hosts(&this.recent_host_ids) {
                        tracing::error!(error = %err, "保存最近主机列表失败");
                    }
                    this.record_syncable_mutation(cx);
                });
            },
        );
    }

    pub fn delete_host_node(&mut self, node_id: &str, cx: &mut Context<Self>) {
        let mut hosts = self.hosts.clone();
        let removed = hosts.remove_cascade(node_id);
        if let Err(err) = self.store.save_hosts(&hosts) {
            tracing::error!(error = %err, "删除主机条目失败");
            return;
        }
        self.hosts = hosts;
        for rid in &removed {
            if let Err(err) = self.credentials.delete(&host_secret_key(rid)) {
                tracing::error!(error = %err, "清理已删除主机的凭据失败");
            }
            self.recent_host_ids.retain(|id| id != rid);
        }
        let existing_ids: Vec<String> = self.hosts.hosts().into_iter().map(|h| h.id.clone()).collect();
        self.vault_host_selection.retain_existing(&existing_ids);
        self.refresh_launcher_hosts();
        if let Err(err) = self.store.save_recent_hosts(&self.recent_host_ids) {
            tracing::error!(error = %err, "保存最近主机列表失败");
        }
        self.record_syncable_mutation(cx);
    }

    pub fn open_keychain_dialog(
        &mut self,
        editing_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editing = editing_id
            .as_deref()
            .and_then(|id| self.keychain.iter().find(|k| k.id == id))
            .cloned();
        let secrets = match editing_id.as_deref() {
            Some(id) => match self.credentials.get_payload(&keychain_secret_key(id)) {
                Ok(sec) => sec.unwrap_or_default(),
                Err(err) => {
                    window.push_notification(
                        Notification::error(format!("读取身份/密钥凭据失败：{err:#}")),
                        cx,
                    );
                    return;
                }
            },
            None => SecretPayload::default(),
        };
        let available_ssh_keys: Vec<KeychainEntry> = self
            .keychain
            .iter()
            .filter(|k| {
                k.kind == KeychainKind::SshKey
                    && editing.as_ref().is_none_or(|ed| ed.id != k.id)
            })
            .cloned()
            .collect();
        open_keychain_modal(
            cx.entity().clone(),
            editing,
            secrets,
            available_ssh_keys,
            window,
            cx,
        );
    }

    pub fn open_generate_ssh_key_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        open_generate_ssh_key_modal(cx.entity(), window, cx);
    }

    pub fn open_deploy_public_key_dialog(
        &mut self,
        keychain_id: Option<String>,
        preselected_host_ids: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let all_kc = self.keychain.clone();
        let hosts: Vec<HostNode> = self.hosts.hosts().into_iter().cloned().collect();
        open_deploy_public_key_modal(
            cx.entity(),
            all_kc,
            hosts,
            keychain_id,
            preselected_host_ids,
            window,
            cx,
        );
    }

    pub fn save_keychain(
        &mut self,
        entry: KeychainEntry,
        secrets: SecretPayload,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Err(err) = self
            .credentials
            .put_payload(&keychain_secret_key(&entry.id), &secrets)
        {
            window.push_notification(
                Notification::error(format!("保存密钥凭据失败：{err:#}")),
                cx,
            );
            return false;
        }
        let saved_id = entry.id.clone();
        let mut keychain = self.keychain.clone();
        if let Some(ex) = keychain.iter_mut().find(|k| k.id == entry.id) {
            *ex = entry;
        } else {
            keychain.push(entry);
        }
        if let Err(err) = self.store.save_keychain(&keychain) {
            window.push_notification(
                Notification::error(format!("保存密钥条目失败：{err:#}")),
                cx,
            );
            return false;
        }
        self.keychain = keychain;
        if self.selected_vault_identity_id.is_none() {
            self.selected_vault_identity_id = Some(saved_id);
        }
        self.refresh_launcher_hosts();
        self.record_syncable_mutation(cx);
        true
    }

    pub fn confirm_delete_keychain(
        &mut self,
        keychain_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.keychain.iter().find(|k| k.id == keychain_id) else {
            return;
        };
        let host_refs = self
            .hosts
            .hosts()
            .into_iter()
            .filter(|h| {
                h.as_host().is_some_and(|c| {
                    matches!(&c.auth, SshAuthConfig::Keychain { keychain_id: kid } if kid == keychain_id)
                })
            })
            .count();
        let identity_refs = self
            .keychain
            .iter()
            .filter(|k| k.key_id.as_deref() == Some(keychain_id))
            .count();
        let ref_note = if host_refs > 0 || identity_refs > 0 {
            format!(
                "（当前有 {host_refs} 台主机、{identity_refs} 个登录身份正在引用此凭据，删除后需重新配置认证）"
            )
        } else {
            String::new()
        };
        let msg = format!(
            "确定永久删除凭据 `{}` 吗？{ref_note}",
            entry.name
        );
        let ws = cx.entity().clone();
        let kid = keychain_id.to_string();
        open_confirm_dialog("删除身份或密钥凭据", msg, "确认删除", window, cx, move |_, cx| {
            ws.update(cx, |this, cx| this.delete_keychain(&kid, cx));
        });
    }

    pub fn delete_keychain(&mut self, keychain_id: &str, cx: &mut Context<Self>) {
        let mut keychain = self.keychain.clone();
        keychain.retain(|k| k.id != keychain_id);
        for item in &mut keychain {
            if item.key_id.as_deref() == Some(keychain_id) {
                item.key_id = None;
            }
        }
        if let Err(err) = self.store.save_keychain(&keychain) {
            tracing::error!(error = %err, "删除密钥条目失败");
            return;
        }
        self.keychain = keychain;
        if self.selected_vault_identity_id.as_deref() == Some(keychain_id) {
            self.selected_vault_identity_id = self.keychain.first().map(|k| k.id.clone());
        }
        if let Err(err) = self.credentials.delete(&keychain_secret_key(keychain_id)) {
            tracing::error!(error = %err, "清理已删除密钥的凭据失败");
        }
        self.refresh_launcher_hosts();
        self.record_syncable_mutation(cx);
    }

    pub fn export_keychain_public_key(
        &mut self,
        keychain_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.keychain.iter().find(|k| k.id == keychain_id) else {
            return;
        };
        let Some(pub_text) = entry.public_key_openssh.clone() else {
            window.push_notification(Notification::info("该密钥尚未提取公钥信息"), cx);
            return;
        };
        let suggested = format!("{}.pub", entry.name.replace(['/', '\\', ' '], "_"));
        let rx = cx.prompt_for_new_path(&self.paths.downloads_dir, Some(&suggested));
        let win_h = window.window_handle();
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(dest))) = rx.await else {
                return;
            };
            let res = tokio::fs::write(&dest, format!("{}\n", pub_text.trim())).await;
            let _ = cx.update_window(win_h, |_, window, cx| match res {
                Ok(()) => window.push_notification(
                    Notification::success(format!("已导出公钥到 {}", dest.display())),
                    cx,
                ),
                Err(e) => window.push_notification(
                    Notification::error(format!("导出公钥失败：{e}")),
                    cx,
                ),
            });
        })
        .detach();
    }

    pub fn export_keychain_private_key(
        &mut self,
        keychain_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.keychain.iter().find(|k| k.id == keychain_id) else {
            return;
        };
        let pem = match self
            .credentials
            .get_payload(&keychain_secret_key(keychain_id))
        {
            Ok(Some(sec)) => match sec.private_key_pem.as_deref() {
                Some(p) if !p.trim().is_empty() => p.to_owned(),
                _ => {
                    window.push_notification(Notification::error("未找到保存的私钥内容"), cx);
                    return;
                }
            },
            Ok(None) => {
                window.push_notification(Notification::error("未找到保存的私钥内容"), cx);
                return;
            }
            Err(err) => {
                window.push_notification(
                    Notification::error(format!("读取安全密钥环失败：{err:#}")),
                    cx,
                );
                return;
            }
        };
        let suggested = entry.name.replace(['/', '\\', ' '], "_");
        let rx = cx.prompt_for_new_path(&self.paths.downloads_dir, Some(&suggested));
        let rt = self.tokio_handle.clone();
        let win_h = window.window_handle();
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(dest))) = rx.await else {
                return;
            };
            let dest_disp = dest.display().to_string();
            let res = rt
                .spawn_blocking(move || write_private_key_file_secure(&dest, &pem))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r);
            let _ = cx.update_window(win_h, |_, window, cx| match res {
                Ok(()) => window.push_notification(
                    Notification::success(format!("已安全导出私钥 (0600) 到 {dest_disp}")),
                    cx,
                ),
                Err(err) => window.push_notification(
                    Notification::error(format!("{err:#}")),
                    cx,
                ),
            });
        })
        .detach();
    }

    pub fn deploy_public_key_to_hosts(
        &mut self,
        keychain_id: String,
        host_ids: Vec<String>,
        switch_host_auth: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(key_entry) = self.keychain.iter().find(|k| k.id == keychain_id).cloned() else {
            return;
        };
        let Some(pub_line) = key_entry.public_key_openssh.clone() else {
            window.push_notification(Notification::error("所选密钥缺少 OpenSSH 公钥记录"), cx);
            return;
        };

        let mut tasks_input = Vec::new();
        let mut resolve_failures = Vec::new();
        for hid in &host_ids {
            match ResolvedSshConfig::resolve_from_tree(
                hid,
                &self.hosts,
                &self.keychain,
                self.credentials.as_ref(),
            ) {
                Ok(cfg) => tasks_input.push((hid.clone(), cfg)),
                Err(err) => resolve_failures.push(format!("{hid}: {err:#}")),
            }
        }
        if tasks_input.is_empty() {
            window.push_notification(
                Notification::error(format!(
                    "无法解析待部署主机的现有登录凭据：{}",
                    resolve_failures.join("；")
                )),
                cx,
            );
            return;
        }

        window.push_notification(
            Notification::info(format!(
                "正在向 {} 台服务器部署公钥 `{}`…",
                tasks_input.len(),
                key_entry.name
            )),
            cx,
        );

        let kh = self.known_hosts.clone();
        let rt = self.tokio_handle.clone();
        let win_h = window.window_handle();

        let events = spawn_host_key_prompt_bridge(win_h, cx, |p| {
            (
                "验证首次连接服务器指纹",
                format!(
                    "部署公钥前请确认服务器 {}:{} 的主机指纹：\n{}",
                    p.host, p.port, p.fingerprint
                ),
                "信任并继续部署",
            )
        });
        cx.spawn(async move |weak, cx| {
            let mut installed = 0usize;
            let mut already = 0usize;
            let mut succeeded_host_ids = Vec::new();
            let mut errors = resolve_failures;

            for (hid, cfg) in tasks_input {
                let host_label = cfg.name.clone();
                let ev_tx = events.clone();
                let kh_run = kh.clone();
                let pub_run = pub_line.clone();
                let res = rt
                    .spawn(async move {
                        deploy_public_key_to_host(cfg, kh_run, pub_run, ev_tx).await
                    })
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|r| r);

                match res {
                    Ok(KeyDeployOutcome::Installed) => {
                        installed += 1;
                        succeeded_host_ids.push(hid);
                    }
                    Ok(KeyDeployOutcome::AlreadyPresent) => {
                        already += 1;
                        succeeded_host_ids.push(hid);
                    }
                    Err(err) => {
                        errors.push(format!("{host_label}: {err:#}"));
                    }
                }
            }

            let _ = cx.update_window(win_h, |_, window, cx| {
                let _ = weak.update(cx, |ws, cx| {
                    if switch_host_auth && !succeeded_host_ids.is_empty() {
                        let mut hosts = ws.hosts.clone();
                        let mut changed = false;
                        for hid in &succeeded_host_ids {
                            if let Some(node) = hosts.get(hid).cloned()
                                && let Some(mut hcfg) = node.as_host().cloned()
                            {
                                // Preserve explicit username if set; if inherited from previous keychain, pin effective username
                                let eff_user = hcfg.effective_user(&ws.keychain);
                                if hcfg.user.trim().is_empty() && key_entry.username.trim().is_empty()
                                {
                                    hcfg.user = eff_user;
                                }
                                hcfg.auth = SshAuthConfig::Keychain {
                                    keychain_id: keychain_id.clone(),
                                };
                                if node.as_host() == Some(&hcfg) { continue; }
                                changed = true;
                                hosts.upsert(HostNode {
                                    kind: crate::domain::HostNodeKind::Host(Box::new(hcfg)),
                                    ..node
                                });
                            }
                        }
                        if changed {
                            match ws.store.save_hosts(&hosts) {
                                Ok(()) => {
                                    ws.hosts = hosts;
                                    ws.refresh_launcher_hosts();
                                    ws.record_syncable_mutation(cx);
                                    cx.notify();
                                }
                                Err(err) => {
                                    errors.push(format!("保存本地主机认证配置失败：{err:#}"));
                                }
                            }
                        }
                    }

                    if errors.is_empty() {
                        window.push_notification(
                            Notification::success(format!(
                                "公钥部署完成：新写入 {installed} 台，远端已存在 {already} 台"
                            )),
                            cx,
                        );
                    } else {
                        window.push_notification(
                            Notification::error(format!(
                                "新写入 {installed} 台，已存在 {already} 台；失败 {} 台：{}",
                                errors.len(),
                                errors.join("；")
                            )),
                            cx,
                        );
                    }
                });
            });
        })
        .detach();
    }

    pub fn open_snippet_dialog(
        &mut self,
        editing_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editing = editing_id
            .as_deref()
            .and_then(|id| self.snippets.iter().find(|s| s.id == id))
            .cloned();
        open_snippet_modal(cx.entity().clone(), editing, window, cx);
    }

    pub fn save_snippet(&mut self, item: SnippetItem, cx: &mut Context<Self>) {
        let mut snippets = self.snippets.clone();
        if let Some(ex) = snippets.iter_mut().find(|s| s.id == item.id) {
            *ex = item;
        } else {
            snippets.push(item);
        }
        if let Err(err) = self.store.save_snippets(&snippets) {
            tracing::error!(error = %err, "保存命令片段失败");
            return;
        }
        self.snippets = snippets;
        self.snippets_initialized = true;
        self.record_syncable_mutation(cx);
    }

    pub fn confirm_delete_snippet(
        &mut self,
        snippet_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(snip) = self.snippets.iter().find(|s| s.id == snippet_id) else {
            return;
        };
        let msg = format!("确定删除命令片段 `{}` 吗？", snip.title);
        let ws = cx.entity().clone();
        let sid = snippet_id.to_string();
        open_confirm_dialog("删除命令片段", msg, "确认删除", window, cx, move |_, cx| {
            ws.update(cx, |this, cx| this.delete_snippet(&sid, cx));
        });
    }

    pub fn delete_snippet(&mut self, snippet_id: &str, cx: &mut Context<Self>) {
        let mut snippets = self.snippets.clone();
        snippets.retain(|s| s.id != snippet_id);
        if let Err(err) = self.store.save_snippets(&snippets) {
            tracing::error!(error = %err, "删除命令片段失败");
            return;
        }
        self.snippets = snippets;
        self.snippets_initialized = true;
        self.record_syncable_mutation(cx);
    }

    fn connected_ssh_sessions_in_tab(
        tab: &WorkspaceTab,
        cx: &App,
    ) -> Vec<Entity<TerminalSessionEntity>> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for pane in tab.panes() {
            let sess = pane.read(cx).session.clone();
            let s = sess.read(cx);
            if s.is_ssh()
                && matches!(s.phase, SessionPhase::Connected)
                && seen.insert((s.id.clone(), s.conn_epoch))
            {
                out.push(sess.clone());
            }
        }
        out
    }

    fn connected_ssh_sessions_all(&self, cx: &App) -> Vec<Entity<TerminalSessionEntity>> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for tab in &self.tabs {
            for pane in tab.panes() {
                let sess = pane.read(cx).session.clone();
                let s = sess.read(cx);
                if s.is_ssh()
                    && matches!(s.phase, SessionPhase::Connected)
                    && seen.insert((s.id.clone(), s.conn_epoch))
                {
                    out.push(sess.clone());
                }
            }
        }
        out
    }

    fn all_connected_session_choices(&self, cx: &App) -> Vec<ConnectedSessionChoice> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for tab in &self.tabs {
            for pane in tab.panes() {
                let s = pane.read(cx).session.read(cx);
                if matches!(s.phase, SessionPhase::Connected)
                    && seen.insert((s.id.clone(), s.conn_epoch))
                {
                    out.push(ConnectedSessionChoice {
                        session_id: s.id.clone(),
                        conn_epoch: s.conn_epoch,
                        title: s.tab_title(),
                        subtitle: s.endpoint_subtitle(),
                        is_ssh: s.is_ssh(),
                    });
                }
            }
        }
        out
    }

    pub fn run_snippet(&mut self, snippet_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.run_snippet_to_scope(snippet_id, SnippetTargetScope::ActivePane, window, cx);
    }

    pub fn run_snippet_to_scope(
        &mut self,
        snippet_id: &str,
        scope: SnippetTargetScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.send_snippet_to_scope(snippet_id, scope, false, window, cx);
    }

    pub(super) fn send_snippet_to_scope(
        &mut self,
        snippet_id: &str,
        scope: SnippetTargetScope,
        from_drawer: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(snip) = self.snippets.iter().find(|s| s.id == snippet_id).cloned() else {
            return;
        };
        match scope {
            SnippetTargetScope::ActivePane => {
                let Some(pane) = self.active_tab().and_then(WorkspaceTab::active_pane) else {
                    window.push_notification(Notification::info("请先打开一个终端会话"), cx);
                    return;
                };
                let session = pane.read(cx).session.clone();
                let sent = session.update(cx, |s, cx| {
                    s.send_command_snippet(&snip.command, snip.auto_enter, cx)
                });
                if !sent {
                    window.push_notification(Notification::info("当前终端会话尚未连接就绪"), cx);
                    return;
                }
                self.drawer.finish_action(from_drawer);
                self.center_mode = WorkspaceCenterMode::Terminals;
                self.sync_sftp_state(Some(window), cx);
                self.focus_active_pane(window, cx);
                cx.notify();
            }
            SnippetTargetScope::ActiveTabSshPanes => {
                let targets = self
                    .active_tab()
                    .map(|t| Self::connected_ssh_sessions_in_tab(t, cx))
                    .unwrap_or_default();
                if targets.is_empty() {
                    window.push_notification(
                        Notification::info("当前标签页没有已连接的 SSH 分屏"),
                        cx,
                    );
                    return;
                }
                let mut sent_cnt = 0usize;
                for sess in targets {
                    if sess.update(cx, |s, cx| {
                        s.send_command_snippet(&snip.command, snip.auto_enter, cx)
                    }) {
                        sent_cnt += 1;
                    }
                }
                self.drawer.finish_action(from_drawer && sent_cnt > 0);
                self.center_mode = WorkspaceCenterMode::Terminals;
                self.sync_sftp_state(Some(window), cx);
                self.focus_active_pane(window, cx);
                window.push_notification(
                    Notification::success(format!("已发送片段 `{}` 到本标签 {sent_cnt} 个 SSH 分屏", snip.title)),
                    cx,
                );
                cx.notify();
            }
            SnippetTargetScope::AllConnectedSsh => {
                let targets = self.connected_ssh_sessions_all(cx);
                if targets.is_empty() {
                    window.push_notification(
                        Notification::info("当前没有已连接的远程 SSH 主机"),
                        cx,
                    );
                    return;
                }
                let mut sent_cnt = 0usize;
                for sess in targets {
                    if sess.update(cx, |s, cx| {
                        s.send_command_snippet(&snip.command, snip.auto_enter, cx)
                    }) {
                        sent_cnt += 1;
                    }
                }
                self.drawer.finish_action(from_drawer && sent_cnt > 0);
                self.center_mode = WorkspaceCenterMode::Terminals;
                self.sync_sftp_state(Some(window), cx);
                self.focus_active_pane(window, cx);
                window.push_notification(
                    Notification::success(format!(
                        "已广播片段 `{}` 到全部 {sent_cnt} 台已连接 SSH 主机",
                        snip.title
                    )),
                    cx,
                );
                cx.notify();
            }
            SnippetTargetScope::ChooseSessions => {
                let choices = self.all_connected_session_choices(cx);
                if choices.is_empty() {
                    window.push_notification(Notification::info("当前没有已连接的终端会话"), cx);
                    return;
                }
                let ws = cx.entity();
                let cmd = snip.command.clone();
                let auto_enter = snip.auto_enter;
                let title_name = snip.title.clone();
                open_session_picker_modal(
                    format!("选择接收片段 `{}` 的会话", snip.title),
                    "立即发送",
                    choices,
                    Vec::new(),
                    window,
                    cx,
                    move |picked, window, cx| {
                        ws.update(cx, |this, cx| {
                            let picked_set: HashSet<(String, u64)> = picked.into_iter().collect();
                            let mut seen = HashSet::new();
                            let mut sent_cnt = 0usize;
                            for tab in &this.tabs {
                                for pane in tab.panes() {
                                    let sess = pane.read(cx).session.clone();
                                    let key = {
                                        let s = sess.read(cx);
                                        (s.id.clone(), s.conn_epoch)
                                    };
                                    if picked_set.contains(&key)
                                        && seen.insert(key)
                                        && sess.update(cx, |s, cx| {
                                            s.send_command_snippet(&cmd, auto_enter, cx)
                                        })
                                    {
                                        sent_cnt += 1;
                                    }
                                }
                            }
                            this.drawer.finish_action(from_drawer && sent_cnt > 0);
                            this.center_mode = WorkspaceCenterMode::Terminals;
                            this.sync_sftp_state(Some(window), cx);
                            this.focus_active_pane(window, cx);
                            window.push_notification(
                                Notification::success(format!(
                                    "已将 `{title_name}` 发送到 {sent_cnt} 个会话"
                                )),
                                cx,
                            );
                            cx.notify();
                        });
                    },
                );
            }
        }
    }

    fn filtered_snippets(&self) -> Vec<SnippetItem> {
        let q = self.sidebar_query.trim().to_lowercase();
        if q.is_empty() {
            return self.snippets.clone();
        }
        self.snippets
            .iter()
            .filter(|s| {
                s.title.to_lowercase().contains(&q)
                    || s.command.to_lowercase().contains(&q)
                    || s.group.to_lowercase().contains(&q)
            })
            .cloned()
            .collect()
    }

    fn filtered_keychain(&self) -> Vec<KeychainEntry> {
        let q = self.sidebar_query.trim().to_lowercase();
        if q.is_empty() {
            return self.keychain.clone();
        }
        self.keychain
            .iter()
            .filter(|k| {
                k.name.to_lowercase().contains(&q)
                    || k.username.to_lowercase().contains(&q)
                    || k.remark.to_lowercase().contains(&q)
            })
            .cloned()
            .collect()
    }

    fn switch_launcher_category(
        &mut self,
        category: LauncherCategory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (_, query) = parse_launcher_query(&self.launcher.raw_query, self.launcher.category);
        let query = query.to_owned();
        self.launcher.category = category;
        self.launcher.raw_query = query.clone();
        self.launcher.host_page_limit = LAUNCHER_PAGE_SIZE;
        self.command_palette_state.update(cx, |state, cx| {
            state.set_query(query, window, cx);
            if state.matched_count() > 0 {
                state.set_selected_index(Some(IndexPath::new(0)), window, cx);
            }
            state.focus(window, cx);
        });
        cx.notify();
    }

    fn cycle_launcher_category(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (current, _) = parse_launcher_query(&self.launcher.raw_query, self.launcher.category);
        let categories = LauncherCategory::ORDER;
        let i = current as usize;
        let step = if forward { 1 } else { categories.len() - 1 };
        self.switch_launcher_category(categories[(i + step) % categories.len()], window, cx);
    }

    fn confirm_launcher_split(
        &mut self,
        horizontal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ix) = self.command_palette_state.read(cx).selected_index()
            && let Some(PaletteAction::ConnectHostTab(host)) = self
                .launcher
                .rendered_actions
                .get(ix.section)
                .and_then(|section| section.get(ix.row))
                .cloned()
        {
            self.close_command_palette(window, cx);
            self.connect_host_in_split(&host, horizontal, window, cx);
        }
    }

    fn execute_palette_action(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(
            action,
            PaletteAction::SwitchCategory(_) | PaletteAction::LoadMoreHosts
        ) {
            self.close_command_palette(window, cx);
        }
        match action {
            PaletteAction::SwitchCategory(category) => {
                self.switch_launcher_category(category, window, cx);
            }
            PaletteAction::LoadMoreHosts => {
                let next_row = self.launcher.host_page_limit;
                self.launcher.host_page_limit += LAUNCHER_PAGE_SIZE;
                // The old “load more” row becomes the first host of the next page.
                self.command_palette_state.update(cx, |st, cx| {
                    st.set_selected_index(Some(IndexPath::new(next_row)), window, cx);
                    st.focus(window, cx);
                });
            }
            PaletteAction::ConnectHostTab(hid) => {
                self.connect_host_in_new_tab(&hid, window, cx);
            }
            PaletteAction::ConnectGroupGrid(fid) => {
                self.connect_hosts_in_grid(&[fid], window, cx);
            }
            PaletteAction::RunSnippetActive(sid) => {
                self.run_snippet_to_scope(&sid, SnippetTargetScope::ActivePane, window, cx)
            }
            PaletteAction::OpenVault(sec) => {
                self.set_vault_section(sec, cx);
                self.focus_handle.focus(window, cx);
            }
            PaletteAction::NewLocalTab => self.open_local_shell_tab(window, cx),
            PaletteAction::NewSshHost => self.open_host_dialog(None, None, window, cx),
            PaletteAction::NewSnippet => self.open_snippet_dialog(None, window, cx),
            PaletteAction::GenerateSshKey => self.open_generate_ssh_key_dialog(window, cx),
            PaletteAction::ToggleLiveBroadcastAllSsh => {
                if self.broadcast_targets.is_some() {
                    self.stop_broadcast(window, cx);
                } else {
                    self.start_broadcast_all_ssh(window, cx);
                }
            }
            PaletteAction::ChooseLiveBroadcastSessions => {
                self.open_broadcast_session_picker(window, cx)
            }
            PaletteAction::ToggleSftpPanel => self.toggle_sftp_panel(window, cx),
            PaletteAction::ToggleLeftSidebar => self.toggle_left_sidebar(window, cx),
            PaletteAction::SyncNow => self.trigger_sync(true, Some(window), cx),
            PaletteAction::OpenSyncSettings => self.open_sync_settings(window, cx),
            PaletteAction::OpenSettings => {
                let ws = cx.entity();
                let paths = self.paths.clone();
                window.defer(cx, move |window, cx| open_settings_modal(ws, paths, window, cx));
            }
        }
        cx.notify();
    }

    #[inline(never)]
    fn render_command_palette_overlay(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.launcher.open {
            return None;
        }
        let (category, _) = parse_launcher_query(&self.launcher.raw_query, self.launcher.category);
        let host_count = self.launcher.cached_hosts.len();
        let snippet_count = self.snippets.len();
        let mut cmd = Command::new(&self.command_palette_state)
            .bordered(false)
            .filterable(false)
            .placeholder("搜索主机、端点或分组，输入 @ 查主机、/ 查片段、> 查命令…")
            .max_h(px(360.0));
        let rows = self
            .launcher
            .rows(&self.snippets, self.broadcast_targets.is_some());
        let mut actions = Vec::new();
        for group in rows.chunk_by(|a, b| a.1 == b.1) {
            let (items, section): (Vec<_>, Vec<_>) = group
                .iter()
                .map(|(_, _, entry)| entry.item_and_action())
                .unzip();
            cmd = cmd.group(CommandGroup::new().label(group[0].1).items(items));
            actions.push(section);
        }
        self.launcher.rendered_actions = actions.into();
        let confirm_actions = self.launcher.rendered_actions.clone();
        let footer_actions = confirm_actions.clone();
        let weak = cx.weak_entity();
        let ws_header = weak.clone();
        let ws_footer = weak.clone();
        let ws_query = weak.clone();
        let ws_confirm = weak.clone();
        let ws_cancel = weak.clone();

        cmd = cmd
            .header(move |_, _, _| {
                let mut header = h_flex().px_2().py_1().gap_1().items_center();
                for (i, cat) in LauncherCategory::ORDER.into_iter().enumerate() {
                    let label = match cat {
                        LauncherCategory::All => "全部".into(),
                        LauncherCategory::Hosts => format!("主机 ({host_count})"),
                        LauncherCategory::Snippets => format!("片段 ({snippet_count})"),
                        LauncherCategory::Commands => "命令".into(),
                    };
                    let ws = ws_header.clone();
                    header = header.child(
                        Button::new(("launcher-category", i))
                            .tab_stop(false)
                            .ghost()
                            .xsmall()
                            .label(label)
                            .selected(cat == category)
                            .on_click(move |_, window, cx| {
                                let _ = ws.update(cx, |ws, cx| {
                                    ws.switch_launcher_category(cat, window, cx)
                                });
                            }),
                    );
                }
                let ws = ws_header.clone();
                header.child(div().flex_1()).child(
                    Button::new("launcher-new-local-btn")
                        .tab_stop(false)
                        .ghost()
                        .xsmall()
                        .icon(LucideIcon::SquareTerminal)
                        .label("新建本地终端")
                        .on_click(move |_, window, cx| {
                            let _ = ws.update(cx, |ws, cx| {
                                ws.execute_palette_action(PaletteAction::NewLocalTab, window, cx)
                            });
                        }),
                )
            })
            .footer(move |state, _, cx| {
                let selected = state
                    .selected_index()
                    .and_then(|ix| footer_actions.get(ix.section)?.get(ix.row));
                let mut footer = h_flex()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .items_center()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(div().flex_1().child(
                        "↵ 打开 · ⇧↵ 水平分屏 · ⌥↵ 垂直分屏 · Tab 分类 · Esc 清空/关闭",
                    ));
                if let Some(PaletteAction::ConnectHostTab(_)) = selected {
                    for (id, label, icon, horizontal) in [
                        (
                            "launcher-split-horizontal",
                            "水平分屏",
                            LucideIcon::Columns2,
                            true,
                        ),
                        (
                            "launcher-split-vertical",
                            "垂直分屏",
                            LucideIcon::Rows2,
                            false,
                        ),
                    ] {
                        let ws = ws_footer.clone();
                        footer = footer.child(
                            Button::new(id)
                                .tab_stop(false)
                                .ghost()
                                .xsmall()
                                .compact()
                                .icon(icon)
                                .label(label)
                                .on_click(move |_, window, cx| {
                                    let _ = ws.update(cx, |ws, cx| {
                                        ws.confirm_launcher_split(horizontal, window, cx)
                                    });
                                }),
                        );
                    }
                }
                footer
            })
            .on_query(move |query, _, cx| {
                let _ = ws_query.update(cx, |ws, cx| {
                    ws.launcher.raw_query = query.to_owned();
                    ws.launcher.host_page_limit = LAUNCHER_PAGE_SIZE;
                    cx.notify();
                });
            })
            .on_confirm(move |ix, window, cx| {
                if let Some(action) = confirm_actions.get(ix.section).and_then(|s| s.get(ix.row)) {
                    let _ = ws_confirm.update(cx, |ws, cx| {
                        ws.execute_palette_action(action.clone(), window, cx)
                    });
                }
            })
            .on_cancel(move |window, cx| {
                let _ = ws_cancel.update(cx, |ws, cx| ws.close_command_palette(window, cx));
            });

        Some(
            div()
                .id("mica-command-palette-backdrop")
                .absolute()
                .occlude()
                .inset_0()
                .bg(gpui_kit::black().opacity(if self.settings.dark_mode { 0.24 } else { 0.12 }))
                .flex()
                .justify_center()
                .items_start()
                .pt(px(68.0))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    let _ = weak.update(cx, |ws, cx| ws.close_command_palette(window, cx));
                })
                .child(
                    div()
                        .key_context("MicaLauncher")
                        .on_action(cx.listener(
                            |ws, _: &LauncherConfirmSplitHorizontal, window, cx| {
                                ws.confirm_launcher_split(true, window, cx)
                            },
                        ))
                        .on_action(cx.listener(
                            |ws, _: &LauncherConfirmSplitVertical, window, cx| {
                                ws.confirm_launcher_split(false, window, cx)
                            },
                        ))
                        .on_action(cx.listener(|ws, _: &LauncherNextCategory, window, cx| {
                            ws.cycle_launcher_category(true, window, cx)
                        }))
                        .on_action(cx.listener(|ws, _: &LauncherPrevCategory, window, cx| {
                            ws.cycle_launcher_category(false, window, cx)
                        }))
                        .w(px(600.0))
                        .max_w(px(640.0))
                        .rounded(px(12.0))
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().popover)
                        .shadow_lg()
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(cmd),
                )
                .into_any_element(),
        )
    }

    fn handle_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx)
            || self
                .active_tab()
                .is_some_and(|tab| tab.active_pane.read(cx).has_marked_text())
        {
            return;
        }
        let matched = self
            .settings
            .shortcuts
            .match_action(&event.keystroke, ShortcutScope::Workspace);
        if self.launcher.open {
            if matched == Some(ShortcutAction::OpenCommandPalette) {
                cx.stop_propagation();
                self.close_command_palette(window, cx);
            }
            return;
        }
        if self.drawer.open
            && !self.drawer.pinned
            && self.drawer.active_popup_count == 0
            && event.keystroke.key == "escape"
            && !event.keystroke.modifiers.modified()
        {
            cx.stop_propagation();
            self.drawer.close();
            self.focus_active_pane(window, cx);
            cx.notify();
            return;
        }
        let Some(action) = matched else {
            return;
        };
        cx.stop_propagation();
        match action {
            ShortcutAction::OpenCommandPalette => self.toggle_command_palette(window, cx),
            ShortcutAction::NewLocalTab => self.open_local_shell_tab(window, cx),
            ShortcutAction::NewSshHost => self.open_host_dialog(None, None, window, cx),
            ShortcutAction::ClosePaneOrTab => {
                if self.center_mode == WorkspaceCenterMode::Terminals
                    && let Some(pane) = self.active_tab().and_then(WorkspaceTab::active_pane)
                {
                    self.close_pane(&pane, window, cx);
                }
            }
            ShortcutAction::SplitHorizontal => {
                self.split_active_tab(TabSplitAxis::Horizontal, window, cx)
            }
            ShortcutAction::SplitVertical => {
                self.split_active_tab(TabSplitAxis::Vertical, window, cx)
            }
            ShortcutAction::NextTab | ShortcutAction::PrevTab => {
                let count = self.tabs.len();
                if count == 0 {
                    return;
                }
                if self.center_mode != WorkspaceCenterMode::Terminals {
                    if let Some(tid) = self.active_tab_id.clone() {
                        self.select_tab(&tid, window, cx);
                    }
                    return;
                }
                if count < 2 {
                    return;
                }
                let Some(index) = self
                    .tabs
                    .iter()
                    .position(|t| Some(&t.id) == self.active_tab_id.as_ref())
                else {
                    return;
                };
                let next = if action == ShortcutAction::PrevTab {
                    (index + count - 1) % count
                } else {
                    (index + 1) % count
                };
                let id = self.tabs[next].id.clone();
                self.select_tab(&id, window, cx);
            }
            ShortcutAction::ToggleLeftSidebar => self.toggle_left_sidebar(window, cx),
            ShortcutAction::ToggleSftpPanel => self.toggle_sftp_panel(window, cx),
            ShortcutAction::OpenSettings => {
                let workspace = cx.entity();
                let paths = self.paths.clone();
                window.defer(cx, move |window, cx| {
                    open_settings_modal(workspace, paths, window, cx)
                });
            }
            tab => {
                let index = tab.tab_index().expect("工作区快捷键缺少分发操作");
                if let Some(tab) = self.tabs.get(index) {
                    let id = tab.id.clone();
                    self.select_tab(&id, window, cx);
                }
            }
        }
    }

    #[inline(never)]
    fn render_single_tab_pill(
        &self,
        tab: &WorkspaceTab,
        workspace: Entity<MicaWorkspace>,
        cx: &App,
    ) -> AnyElement {
        let tid = tab.id.clone();
        let tid_middle = tid.clone();
        let ws_middle = workspace.clone();
        let tid_close = tid.clone();
        let tid_ctx_h = tid.clone();
        let tid_ctx_v = tid.clone();
        let tid_ctx_clone = tid.clone();
        let tid_ctx_others = tid.clone();
        let tid_ctx_close = tid.clone();

        let is_active = self.center_mode == WorkspaceCenterMode::Terminals
            && self.active_tab_id.as_deref() == Some(tid.as_str());
        let tab_chrome = terminal_tab_chrome(cx);
        let tab_title = tab.title(cx);
        let (is_ssh, dot_color) = tab
            .active_pane()
            .map(|p| {
                let s = p.read(cx).session.read(cx);
                let c = match s.phase {
                    SessionPhase::Connected => cx.theme().success,
                    SessionPhase::Connecting(_) | SessionPhase::AwaitingHostKey(_) => {
                        cx.theme().warning
                    }
                    SessionPhase::Error(_) => cx.theme().danger,
                    SessionPhase::Disconnected(_) => cx.theme().muted_foreground.opacity(0.55),
                };
                (s.is_ssh(), c)
            })
            .unwrap_or((false, cx.theme().muted_foreground));

        let ws_sel = workspace.clone();
        let ws_close = workspace.clone();
        let ws_c_h = workspace.clone();
        let ws_c_v = workspace.clone();
        let ws_c_clone = workspace.clone();
        let ws_c_others = workspace.clone();
        let ws_c_close = workspace;

        let badge = if is_ssh {
            div()
                .flex_shrink_0()
                .w(px(18.0))
                .h(px(18.0))
                .rounded(px(4.5))
                .bg(dot_color.opacity(0.16))
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(LucideIcon::Server).size(px(11.5)).text_color(dot_color))
        } else {
            div()
                .flex_shrink_0()
                .w(px(18.0))
                .h(px(18.0))
                .rounded(px(4.5))
                .bg(tab_chrome.local_badge_bg)
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Icon::new(LucideIcon::Terminal)
                        .size(px(11.5))
                        .text_color(tab_chrome.local_badge_fg),
                )
        };

        h_flex()
            .id(SharedString::from(format!("ws-tab-{tid}")))
            .group("ws-tab-pill")
            .flex_shrink_0()
            .max_w(px(228.0))
            .h(px(30.0))
            .pl_2p5()
            .pr_2()
            .gap(px(7.0))
            .items_center()
            .rounded(px(8.0))
            .cursor_pointer()
            .bg(if is_active {
                tab_chrome.active_bg
            } else {
                cx.theme().transparent
            })
            .border_1()
            .border_color(if is_active {
                tab_chrome.active_border
            } else {
                cx.theme().transparent
            })
            .when(is_active, |el| el.shadow_2xs())
            .hover(|s| {
                if is_active {
                    s
                } else {
                    s.bg(cx.theme().list_hover)
                }
            })
            .on_any_mouse_down(|_, window, _| window.prevent_default())
            .on_click(move |_, window, cx| {
                ws_sel.update(cx, |ws, cx| ws.select_tab(&tid, window, cx));
            })
            .on_aux_click(move |ev, window, cx| {
                if ev.is_middle_click() {
                    ws_middle.update(cx, |ws, cx| ws.close_tab(&tid_middle, window, cx));
                }
            })
            .context_menu(move |menu, _, _| {
                let wh = ws_c_h.clone();
                let th = tid_ctx_h.clone();
                let wv = ws_c_v.clone();
                let tv = tid_ctx_v.clone();
                let wc = ws_c_clone.clone();
                let tc = tid_ctx_clone.clone();
                let wo = ws_c_others.clone();
                let to = tid_ctx_others.clone();
                let wx = ws_c_close.clone();
                let tx = tid_ctx_close.clone();

                menu.item(
                    PopupMenuItem::new("向右水平分屏")
                        .icon(LucideIcon::Columns2)
                        .on_click(move |_, window, cx| {
                            wh.update(cx, |ws, cx| {
                                ws.select_tab(&th, window, cx);
                                ws.split_active_tab(TabSplitAxis::Horizontal, window, cx);
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("向下垂直分屏")
                        .icon(LucideIcon::Rows2)
                        .on_click(move |_, window, cx| {
                            wv.update(cx, |ws, cx| {
                                ws.select_tab(&tv, window, cx);
                                ws.split_active_tab(TabSplitAxis::Vertical, window, cx);
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("克隆会话标签")
                        .icon(LucideIcon::Copy)
                        .on_click(move |_, window, cx| {
                            wc.update(cx, |ws, cx| ws.clone_tab(&tc, window, cx));
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("关闭其他标签").on_click(move |_, window, cx| {
                        wo.update(cx, |ws, cx| ws.close_other_tabs(&to, window, cx));
                    }),
                )
                .item(
                    PopupMenuItem::new("关闭标签").on_click(move |_, window, cx| {
                        wx.update(cx, |ws, cx| ws.close_tab(&tx, window, cx));
                    }),
                )
            })
            .child(badge)
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .font_weight(if is_active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if is_active {
                        tab_chrome.active_fg
                    } else {
                        tab_chrome.inactive_fg
                    })
                    .child(tab_title),
            )
            .child(
                div()
                    .flex_none()
                    .size(px(20.0))
                    .when(!is_active, |slot| {
                        slot.invisible()
                            .group_hover("ws-tab-pill", |slot| slot.visible())
                    })
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .child(
                        Button::new(SharedString::from(format!("close-tab-{tid_close}")))
                            .tab_stop(false)
                            .ghost()
                            .xsmall()
                            .compact()
                            .size(px(20.0))
                            .icon(LucideIcon::X)
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                ws_close
                                    .update(cx, |ws, cx| ws.close_tab(&tid_close, window, cx));
                            }),
                    ),
            )
            .into_any_element()
    }

    #[inline(never)]
    fn render_toolbar_snippets_popover(&self, cx: &mut Context<Self>) -> AnyElement {
        let ws_popover = cx.entity();
        let search_in = self.toolbar_snippet_search_input.clone();
        let in_snippets_popover = Button::new("toolbar-snippets-btn")
            .tab_stop(false)
            .ghost()
            .small()
            .size(px(28.0))
            .icon(LucideIcon::Code)
            .accessibility_label("快捷命令片段")
            .tooltip("快捷命令片段与多机广播");

        Popover::new("toolbar-snippets-popover")
            .anchor(Anchor::TopRight)
            .offset(px(6.0))
            .trigger(in_snippets_popover)
            .content(move |pop_state, _, cx| {
                let ws_ref = ws_popover.read(cx);
                let cur_scope = ws_ref.toolbar_snippet_scope;
                let q = ws_ref.toolbar_snippet_query.trim().to_lowercase();
                let all_ssh_cnt = ws_ref.connected_ssh_sessions_all(cx).len();
                let tab_ssh_cnt = ws_ref
                    .active_tab()
                    .map(|t| Self::connected_ssh_sessions_in_tab(t, cx).len())
                    .unwrap_or(0);
                let has_active = ws_ref.active_tab().is_some();
                let bcast_cnt = ws_ref.broadcast_targets.as_ref().map(|v| v.len());

                let matched_snippets: Vec<SnippetItem> = ws_ref
                    .snippets
                    .iter()
                    .filter(|s| {
                        q.is_empty()
                            || s.title.to_lowercase().contains(&q)
                            || s.command.to_lowercase().contains(&q)
                            || s.group.to_lowercase().contains(&q)
                    })
                    .cloned()
                    .collect();

                let pop_ent = cx.entity();
                let ws_new = ws_popover.clone();
                let ws_bcast_all = ws_popover.clone();
                let ws_bcast_pick = ws_popover.clone();
                let ws_bcast_stop = ws_popover.clone();
                let pop_for_new = pop_ent.clone();
                let pop_for_bcast1 = pop_ent.clone();
                let pop_for_bcast2 = pop_ent.clone();
                let pop_for_bcast3 = pop_ent.clone();

                let scope_pill =
                    |id: &'static str, sc: SnippetTargetScope, lbl: String| -> AnyElement {
                        let ws_sc = ws_popover.clone();
                        let active = cur_scope == sc;
                        Button::new(id)
                            .tab_stop(false)
                            .ghost()
                            .xsmall()
                            .compact()
                            .px_2()
                            .selected(active)
                            .label(lbl)
                            .on_click(move |_, _, cx| {
                                ws_sc.update(cx, |ws, cx| {
                                    ws.toolbar_snippet_scope = sc;
                                    cx.notify();
                                });
                            })
                            .into_any_element()
                    };

                let _ = pop_state;
                v_flex()
                    .w(px(364.0))
                    .gap_2p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div().flex_1().child(
                                    Input::new(&search_in)
                                        .small()
                                        .min_h(px(28.0))
                                        .prefix(
                                            Icon::new(LucideIcon::Search)
                                                .xsmall()
                                                .text_color(cx.theme().muted_foreground),
                                        )
                                        .cleanable(true),
                                ),
                            )
                            .child(
                                Button::new("pop-new-snippet")
                                    .tab_stop(false)
                                    .secondary()
                                    .xsmall()
                                    .border_1()
                                    .icon(LucideIcon::Plus)
                                    .label("新建")
                                    .on_click(move |_, window, cx| {
                                        pop_for_new.update(cx, |s, cx| s.dismiss(window, cx));
                                        ws_new.update(cx, |ws, cx| {
                                            ws.open_snippet_dialog(None, window, cx)
                                        });
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .px_2p5()
                            .py_1p5()
                            .rounded(px(6.5))
                            .bg(if bcast_cnt.is_some() {
                                cx.theme().warning.opacity(0.14)
                            } else {
                                cx.theme().secondary.opacity(0.6)
                            })
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(Icon::new(LucideIcon::Radio).xsmall().text_color(
                                        if bcast_cnt.is_some() {
                                            cx.theme().warning
                                        } else {
                                            cx.theme().muted_foreground
                                        },
                                    ))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(cx.theme().foreground)
                                            .child(if let Some(n) = bcast_cnt {
                                                format!("实时广播中 ({n} 台)")
                                            } else {
                                                "实时键盘广播".to_string()
                                            }),
                                    ),
                            )
                            .child(if bcast_cnt.is_some() {
                                Button::new("pop-stop-bcast")
                                    .tab_stop(false)
                                    .secondary()
                                    .xsmall()
                                    .border_1()
                                    .label("停止")
                                    .on_click(move |_, window, cx| {
                                        pop_for_bcast3.update(cx, |s, cx| s.dismiss(window, cx));
                                        ws_bcast_stop.update(cx, |ws, cx| {
                                            ws.stop_broadcast(window, cx)
                                        });
                                    })
                                    .into_any_element()
                            } else {
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Button::new("pop-start-bcast-all")
                                            .tab_stop(false)
                                            .secondary()
                                            .xsmall()
                                            .border_1()
                                            .disabled(all_ssh_cnt == 0)
                                            .label(format!("全部 SSH ({all_ssh_cnt})"))
                                            .on_click(move |_, window, cx| {
                                                pop_for_bcast1
                                                    .update(cx, |s, cx| s.dismiss(window, cx));
                                                ws_bcast_all.update(cx, |ws, cx| {
                                                    ws.start_broadcast_all_ssh(window, cx)
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("pop-start-bcast-pick")
                                            .tab_stop(false)
                                            .ghost()
                                            .xsmall()
                                            .compact()
                                            .disabled(!has_active && all_ssh_cnt == 0)
                                            .label("自选…")
                                            .on_click(move |_, window, cx| {
                                                pop_for_bcast2
                                                    .update(cx, |s, cx| s.dismiss(window, cx));
                                                ws_bcast_pick.update(cx, |ws, cx| {
                                                    ws.open_broadcast_session_picker(window, cx)
                                                });
                                            }),
                                    )
                                    .into_any_element()
                            }),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("点击投递范围："),
                            )
                            .child(
                                h_flex()
                                    .gap_0p5()
                                    .child(scope_pill(
                                        "pop-sc-active",
                                        SnippetTargetScope::ActivePane,
                                        "当前面板".into(),
                                    ))
                                    .child(scope_pill(
                                        "pop-sc-tab",
                                        SnippetTargetScope::ActiveTabSshPanes,
                                        format!("本标签 ({tab_ssh_cnt})"),
                                    ))
                                    .child(scope_pill(
                                        "pop-sc-all",
                                        SnippetTargetScope::AllConnectedSsh,
                                        format!("全部 SSH ({all_ssh_cnt})"),
                                    )),
                            ),
                    )
                    .child(if matched_snippets.is_empty() {
                        div()
                            .py_6()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .flex()
                            .justify_center()
                            .child("暂无匹配的命令片段")
                            .into_any_element()
                    } else {
                        div()
                            .max_h(px(260.0))
                            .overflow_y_scrollbar()
                            .child(v_flex().gap_0p5().children(matched_snippets.into_iter().map(
                                |snip| {
                                    let sid = snip.id.clone();
                                    let ws_run = ws_popover.clone();
                                    let pop_close = pop_ent.clone();
                                    let preview = snip
                                        .command
                                        .lines()
                                        .next()
                                        .unwrap_or("")
                                        .to_string();
                                    v_flex()
                                        .id(SharedString::from(format!("pop-snip-{sid}")))
                                        .px_2p5()
                                        .py_1p5()
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(cx.theme().list_hover))
                                        .on_click(move |_, window, cx| {
                                            pop_close.update(cx, |s, cx| s.dismiss(window, cx));
                                            ws_run.update(cx, |ws, cx| {
                                                let sc = ws.toolbar_snippet_scope;
                                                ws.run_snippet_to_scope(&sid, sc, window, cx);
                                            });
                                        })
                                        .child(
                                            h_flex()
                                                .justify_between()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(cx.theme().foreground)
                                                        .child(snip.title),
                                                )
                                                .child(
                                                    Icon::new(LucideIcon::Send)
                                                        .xsmall()
                                                        .text_color(cx.theme().muted_foreground),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .truncate()
                                                .font_family(cx.theme().mono_font_family.clone())
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(preview),
                                        )
                                },
                            )))
                            .into_any_element()
                    })
            })
            .into_any_element()
    }

    #[inline(never)]
    fn render_titlebar_element(
        &self,
        sftp: &WorkspaceSftpState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ws_ent = cx.entity();
        let in_vault = matches!(self.center_mode, WorkspaceCenterMode::Vault(_));
        let broadcast_count = self.broadcast_targets.as_ref().map(|v| v.len());
        let shortcut_tooltip =
            |label: &str, action| tooltip(label, self.settings.shortcuts.get(action).as_ref());
        let vault_bounds = self.left_vault_bounds.clone();
        let launcher_bounds = self.left_launcher_bounds.clone();
        let drag_bounds = self.drag_bounds.clone();

        let tab_chrome = terminal_tab_chrome(cx);
        let active_tid = (self.center_mode == WorkspaceCenterMode::Terminals)
            .then_some(self.active_tab_id.as_deref())
            .flatten();
        let mut tab_strip_children: Vec<AnyElement> =
            Vec::with_capacity(self.tabs.len().saturating_mul(2));
        for (idx, tab) in self.tabs.iter().enumerate() {
            if idx > 0 {
                let prev_active = active_tid == Some(self.tabs[idx - 1].id.as_str());
                let cur_active = active_tid == Some(tab.id.as_str());
                tab_strip_children.push(
                    div()
                        .flex_shrink_0()
                        .w(px(1.0))
                        .h(px(14.0))
                        .mx(px(2.0))
                        .bg(if !prev_active && !cur_active {
                            tab_chrome.divider
                        } else {
                            cx.theme().transparent
                        })
                        .into_any_element(),
                );
            }
            tab_strip_children.push(self.render_single_tab_pill(tab, ws_ent.clone(), cx));
        }

        let linux_client = cfg!(target_os = "linux")
            && matches!(window.window_decorations(), Decorations::Client { .. });
        let client_move = linux_client || cfg!(target_os = "macos");
        let drag_pressed = window.use_state(cx, |_, _| false);
        let is_drag_armed = client_move && *drag_pressed.read(cx);

        let bind_drag_region = |id: &'static str, area: gpui_kit::Div, window: &mut Window| {
            let pressed = drag_pressed.clone();
            area.id(id)
                .when(cfg!(target_os = "windows"), |el| {
                    el.window_control_area(WindowControlArea::Drag)
                })
                .when(client_move, |el| {
                    el.on_mouse_down(
                        MouseButton::Left,
                        window.listener_for(
                            &pressed,
                            |pressed, event: &MouseDownEvent, window, cx| {
                                GlobalState::suppress_text_selection(cx);
                                *pressed = event.click_count == 1;
                                cx.notify();
                                if event.click_count == 2 {
                                    if cfg!(target_os = "macos") {
                                        window.titlebar_double_click();
                                    } else {
                                        window.zoom_window();
                                    }
                                }
                            },
                        ),
                    )
                    .when(linux_client, |el| {
                        el.on_mouse_down(MouseButton::Right, |event, window, _| {
                            window.show_window_menu(event.position);
                        })
                    })
                })
        };

        let client_drag_tracker = is_drag_armed.then(|| {
            let pressed_move = drag_pressed.clone();
            let pressed_up = drag_pressed.clone();
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                        if phase.capture() {
                            if ev.pressed_button == Some(MouseButton::Left) {
                                let armed = pressed_move.update(cx, |p, cx| {
                                    let was = std::mem::replace(p, false);
                                    if was {
                                        cx.notify();
                                    }
                                    was
                                });
                                if armed {
                                    window.start_window_move();
                                }
                            } else {
                                pressed_move.update(cx, |p, cx| {
                                    if std::mem::replace(p, false) {
                                        cx.notify();
                                    }
                                });
                            }
                        }
                    });
                    window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                        if phase.capture() {
                            pressed_up.update(cx, |p, cx| {
                                if std::mem::replace(p, false) {
                                    cx.notify();
                                }
                            });
                        }
                    });
                },
            )
            .size(px(0.0))
        });

        let drag_space = bind_drag_region(
            "titlebar-drag-space",
            div()
                .flex_1()
                .min_w(px(40.0))
                .h_full()
                .on_prepaint(move |b, _, _| drag_bounds.set(Some(b))),
            window,
        );
        let understrip_drag = bind_drag_region(
            "titlebar-controls-understrip",
            div().w_full().h(px(8.0)),
            window,
        );

        let icon_button = |id| {
            Button::new(id)
                .tab_stop(false)
                .ghost()
                .small()
                .size(px(28.0))
        };

        let tools_and_tabs = h_flex()
            .h_full()
            .min_w_0()
            .flex_1()
            .overflow_hidden()
            .child(
                h_flex()
                    .h_full()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .gap_1p5()
                    .items_center()
                    .child(
                        h_flex()
                            .id("titlebar-left-anchors")
                            .flex_shrink_0()
                            .gap_1()
                            .items_center()
                            .on_mouse_down(MouseButton::Left, |_, window, _| {
                                window.prevent_default()
                            })
                            .child(
                                div()
                                    .relative()
                                    .flex_shrink_0()
                                    .size(px(28.0))
                                    .on_prepaint(move |b, _, _| vault_bounds.set(Some(b)))
                                    .child(
                                        icon_button("open-vault-hub-btn")
                                            .selected(in_vault)
                                            .icon(LucideIcon::House)
                                            .accessibility_label("资产库")
                                            .tooltip("打开主机、片段与密钥资产库")
                                            .on_click(cx.listener(|ws, _, window, cx| {
                                                ws.toggle_vault_hub(window, cx)
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .relative()
                                    .flex_shrink_0()
                                    .size(px(28.0))
                                    .on_prepaint(move |b, _, _| launcher_bounds.set(Some(b)))
                                    .child(
                                        icon_button("open-quick-connect-btn")
                                            .selected(self.launcher.open)
                                            .icon(LucideIcon::Search)
                                            .accessibility_label("命令与主机启动器")
                                            .tooltip(shortcut_tooltip(
                                                "打开命令与主机面板",
                                                ShortcutAction::OpenCommandPalette,
                                            ))
                                            .on_click(cx.listener(|ws, _, window, cx| {
                                                ws.toggle_command_palette(window, cx)
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .w(px(1.0))
                                    .h(px(14.0))
                                    .bg(cx.theme().border),
                            ),
                    )
                    .children((!tab_strip_children.is_empty()).then(|| {
                        div()
                            .relative()
                            .flex()
                            .flex_row()
                            .w_auto()
                            .min_w_0()
                            .h_full()
                            .overflow_hidden()
                            .child(
                                h_flex()
                                    .id("workspace-tab-strip")
                                    .w_auto()
                                    .min_w_0()
                                    .h_full()
                                    .items_center()
                                    .overflow_x_scroll()
                                    .track_scroll(&self.tab_scroll_handle)
                                    .children(tab_strip_children),
                            )
                            .horizontal_scrollbar(&self.tab_scroll_handle)
                    }))
                    .child(drag_space),
            )
            .child(
                h_flex()
                    .id("titlebar-right-tools")
                    .h_full()
                    .flex_shrink_0()
                    .pr_1p5()
                    .gap_1()
                    .items_center()
                    .on_mouse_down(MouseButton::Left, |_, window, _| {
                        window.prevent_default();
                    })
                    .children(broadcast_count.map(|cnt| {
                        h_flex()
                            .id("stop-live-broadcast-btn")
                            .h(px(26.0))
                            .px_2p5()
                            .gap_1p5()
                            .items_center()
                            .rounded(px(6.5))
                            .border_1()
                            .border_color(cx.theme().warning.opacity(0.5))
                            .bg(cx.theme().warning.opacity(0.18))
                            .cursor_pointer()
                            .on_click(
                                cx.listener(|ws, _, window, cx| ws.stop_broadcast(window, cx)),
                            )
                            .child(
                                Icon::new(LucideIcon::Radio)
                                    .xsmall()
                                    .text_color(cx.theme().warning),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(cx.theme().warning)
                                    .child(format!("广播 · {cnt} 台 ✕")),
                            )
                    }))
                    .when(!in_vault && !self.tabs.is_empty(), |bar| {
                        bar.child(self.render_toolbar_snippets_popover(cx))
                    })
                    .when(sftp.toolbar_visible, |bar| {
                        bar.child(
                            icon_button("toggle-sftp-panel")
                                .relative()
                                .selected(sftp.open)
                                .icon(LucideIcon::FolderOpen)
                                .accessibility_label("SFTP 文件与传输队列")
                                .tooltip(shortcut_tooltip(
                                    "切换右侧 SFTP 文件面板",
                                    ShortcutAction::ToggleSftpPanel,
                                ))
                                .when(sftp.transfer_count > 0, |button| {
                                    button.child(
                                        div()
                                            .absolute()
                                            .top_0()
                                            .right_0()
                                            .rounded_full()
                                            .px(px(3.0))
                                            .bg(cx.theme().primary)
                                            .text_color(cx.theme().primary_foreground)
                                            .text_size(px(9.0))
                                            .line_height(px(12.0))
                                            .child(sftp.transfer_count.to_string()),
                                    )
                                })
                                .on_click(cx.listener(|ws, _, window, cx| {
                                    ws.toggle_sftp_panel(window, cx)
                                })),
                        )
                    })
                    .child(
                        icon_button("workspace-more-menu-btn")
                            .icon(LucideIcon::SlidersHorizontal)
                            .accessibility_label("工作区菜单")
                            .tooltip("工作区菜单")
                            .dropdown_menu_with_anchor(
                                Anchor::TopRight,
                                move |menu, window, cx| {
                                    let ws = ws_ent.read(cx);
                                    let settings = &ws.settings;
                                    let dark = settings.dark_mode;
                                    let themes = ThemeRegistry::global().current();
                                    let alt_theme = if dark {
                                        themes.resolve(&settings.light_theme, false)
                                    } else {
                                        themes.resolve(&settings.dark_theme, true)
                                    };
                                    let mode = if dark { "浅色" } else { "深色" };
                                    let label = |text, action| {
                                        tooltip(text, settings.shortcuts.get(action).as_ref())
                                    };
                                    let state = ws.sftp_state(cx);
                                    let paths = ws.paths.clone();
                                    let ws_settings = ws_ent.clone();
                                    menu.item(
                                        PopupMenuItem::new(format!(
                                            "切换为{mode}模式 ({})",
                                            alt_theme.name
                                        ))
                                        .icon(if dark {
                                            LucideIcon::Sun
                                        } else {
                                            LucideIcon::Moon
                                        })
                                        .on_click(
                                            window.listener_for(
                                                &ws_ent,
                                                move |ws, _, window, cx| {
                                                    ws.set_dark_mode(!dark, window, cx)
                                                },
                                            ),
                                        ),
                                    )
                                    .item(
                                        PopupMenuItem::new(label(
                                            "左侧快捷抽屉",
                                            ShortcutAction::ToggleLeftSidebar,
                                        ))
                                        .checked(ws.drawer.open)
                                        .on_click(
                                            window.listener_for(&ws_ent, |ws, _, window, cx| {
                                                ws.toggle_left_sidebar(window, cx)
                                            }),
                                        ),
                                    )
                                    .when(state.toolbar_visible, |menu| {
                                        menu.item(
                                            PopupMenuItem::new(label(
                                                "右侧 SFTP 文件面板",
                                                ShortcutAction::ToggleSftpPanel,
                                            ))
                                            .checked(state.open)
                                            .on_click(window.listener_for(
                                                &ws_ent,
                                                |ws, _, window, cx| {
                                                    ws.toggle_sftp_panel(window, cx)
                                                },
                                            )),
                                        )
                                    })
                                    .when(settings.debug_logging, |menu| {
                                        menu.item(PopupMenuItem::new("查看运行诊断日志…").on_click(
                                            move |_, window, cx| {
                                                crate::ui::modals::open_logs_modal(
                                                    paths.clone(),
                                                    window,
                                                    cx,
                                                )
                                            },
                                        ))
                                    })
                                    .separator()
                                    .when(ws.sync_config.enabled, |menu| menu.item(
                                        PopupMenuItem::new("立即云同步").icon(LucideIcon::RefreshCw)
                                            .on_click(window.listener_for(&ws_ent, |ws, _, window, cx| ws.trigger_sync(true, Some(window), cx))),
                                    ))
                                    .item(PopupMenuItem::new("数据云同步…").icon(LucideIcon::ShieldCheck)
                                        .on_click(window.listener_for(&ws_ent, |ws, _, window, cx| ws.open_sync_settings(window, cx))))
                                    .item(
                                        PopupMenuItem::new(label(
                                            "偏好设置…",
                                            ShortcutAction::OpenSettings,
                                        ))
                                        .on_click(
                                            move |_, window, cx| {
                                                let paths = ws_settings.read(cx).paths.clone();
                                                open_settings_modal(
                                                    ws_settings.clone(),
                                                    paths,
                                                    window,
                                                    cx,
                                                );
                                            },
                                        ),
                                    )
                                },
                            ),
                    ),
            );

        if !cfg!(target_os = "windows") && !linux_client {
            let left_pad = if cfg!(target_os = "macos") && !window.is_fullscreen() {
                px(80.0)
            } else {
                px(12.0)
            };
            return h_flex()
                .id("mica-title-bar")
                .flex_shrink_0()
                .w_full()
                .h(px(40.0))
                .pl(left_pad)
                .overflow_hidden()
                .bg(cx.theme().title_bar)
                .children(client_drag_tracker)
                .child(tools_and_tabs)
                .into_any_element();
        }

        let supported = window.window_controls();
        let maximized = window.is_maximized();
        let control = |label: &'static str, area, icon, click: fn(&mut Window)| {
            let theme = cx.theme();
            let (hover_bg, active_bg, interaction_fg) = if area == WindowControlArea::Close {
                (theme.danger, theme.danger_active, gpui_kit::white())
            } else {
                (
                    theme.secondary_hover,
                    theme.secondary_active,
                    theme.foreground,
                )
            };
            div()
                .id(label)
                .role(gpui_kit::Role::Button)
                .aria_label(label)
                .flex()
                .flex_shrink_0()
                .w(px(46.0))
                .h(px(32.0))
                .justify_center()
                .items_center()
                .text_color(theme.foreground)
                .hover(|style| style.bg(hover_bg).text_color(interaction_fg))
                .active(|style| style.bg(active_bg).text_color(interaction_fg))
                .when(cfg!(target_os = "windows"), |button| {
                    button.window_control_area(area)
                })
                .when(linux_client, |button| {
                    button
                        .on_mouse_down(MouseButton::Left, |_, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                        })
                        .on_click(move |_, window, _| click(window))
                })
                .child(Icon::new(icon).small())
        };
        let buttons = h_flex()
            .h(px(32.0))
            .when(supported.minimize, |bar| {
                bar.child(control(
                    "最小化",
                    WindowControlArea::Min,
                    LucideIcon::WindowMinimize,
                    |window| window.minimize_window(),
                ))
            })
            .when(supported.maximize, |bar| {
                bar.child(control(
                    if maximized { "还原" } else { "最大化" },
                    WindowControlArea::Max,
                    if maximized {
                        LucideIcon::WindowRestore
                    } else {
                        LucideIcon::WindowMaximize
                    },
                    |window| window.zoom_window(),
                ))
            })
            .child(control(
                "关闭窗口",
                WindowControlArea::Close,
                LucideIcon::WindowClose,
                Window::remove_window,
            ));
        h_flex()
            .flex_shrink_0()
            .w_full()
            .h(px(40.0))
            .pl_2()
            .overflow_hidden()
            .bg(cx.theme().title_bar)
            .children(client_drag_tracker)
            .child(tools_and_tabs)
            .child(
                v_flex()
                    .h_full()
                    .flex_shrink_0()
                    .child(buttons)
                    .child(understrip_drag),
            )
            .into_any_element()
    }

    #[inline(never)]
    fn render_center_workspace(&self, cx: &mut Context<Self>) -> AnyElement {
        let active_tab = (self.center_mode == WorkspaceCenterMode::Terminals)
            .then(|| {
                self.active_tab_id
                    .as_ref()
                    .and_then(|id| self.tabs.iter().find(|t| &t.id == id))
            })
            .flatten();

        let Some(tab) = active_tab else {
            let section = match self.center_mode {
                WorkspaceCenterMode::Vault(s) => s,
                WorkspaceCenterMode::Terminals => self.last_vault_section,
            };
            let has_active = self.active_tab().is_some();
            let tab_ssh = self
                .active_tab()
                .map(|t| Self::connected_ssh_sessions_in_tab(t, cx).len())
                .unwrap_or(0);
            let all_ssh = self.connected_ssh_sessions_all(cx).len();

            return VaultView::new(
                cx.entity(),
                section,
                self.vault_host_layout,
                self.vault_search_input.clone(),
                self.vault_query.clone(),
                self.hosts.clone(),
                self.recent_host_ids.clone(),
                self.snippets.clone(),
                self.keychain.clone(),
                self.vault_host_selection.clone(),
                self.selected_vault_identity_id.clone(),
                has_active,
                tab_ssh,
                all_ssh,
            )
            .into_any_element();
        };

        let stage_bounds_cell = self.center_stage_bounds.clone();
        let (stage_w, stage_h) = self.current_stage_dimensions();

        if let Some(ref max_pane) = tab.maximized_pane {
            return div()
                .id("mica-center-stage")
                .relative()
                .size_full()
                .on_prepaint(move |b, _, _| stage_bounds_cell.set(Some(b)))
                .child(cached_pane_element(max_pane))
                .into_any_element();
        }

        let ws_ent = cx.entity().clone();
        let floating_elements: Vec<AnyElement> = tab
            .floating
            .iter()
            .enumerate()
            .map(|(ix, entry)| {
                let rect = clamp_floating_rect(entry.rect, stage_w, stage_h, entry.collapsed);
                let active = entry.pane == tab.active_pane;
                let pane_for_resize = entry.pane.clone();
                let ws_resize = ws_ent.clone();
                let suffix = format!("{}-{ix}", tab.id);
                render_floating_pane_shell(
                    &suffix,
                    rect,
                    entry.collapsed,
                    active,
                    entry.particles.clone(),
                    cached_pane_element(&entry.pane),
                    move |edge, pos, window, cx| {
                        let p = pane_for_resize.clone();
                        ws_resize.update(cx, |ws, cx| {
                            ws.begin_floating_resize(p, edge, pos, window, cx)
                        });
                    },
                    cx,
                )
            })
            .collect();

        div()
            .id("mica-center-stage")
            .relative()
            .size_full()
            .on_prepaint(move |b, _, _| stage_bounds_cell.set(Some(b)))
            .child(tab.root.render_element())
            .children(floating_elements)
            .into_any_element()
    }
}

impl Render for MicaWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sftp = self.sftp_state(cx);
        let title_bar = self.render_titlebar_element(&sftp, window, cx);
        let center_content = self.render_center_workspace(cx);
        let palette_overlay = self.render_command_palette_overlay(cx);

        let body = div().flex_1().min_h_0().map(|body| {
            if sftp.open {
                body.child(
                    with_gap_handle(h_resizable("main-layout-cr"))
                        .child(
                            resizable_panel().child(
                                div()
                                    .size_full()
                                    .pr(px(SPLIT_HALF_GAP))
                                    .child(center_content),
                            ),
                        )
                        .child(
                            resizable_panel()
                                .size(px(344.0))
                                .size_range(px(260.0)..px(560.0))
                                .child(
                                    div()
                                        .size_full()
                                        .pl(px(SPLIT_HALF_GAP))
                                        .child(self.sftp_panel.clone()),
                                ),
                        ),
                )
            } else {
                body.child(center_content)
            }
        });
        // Observe above the terminal grid's occluding hitbox; the press still reaches the grid.
        let outside_drawer = (self.drawer.open && !self.drawer.pinned).then(|| {
            div()
                .absolute()
                .left(px(248.0))
                .right_0()
                .top_0()
                .bottom_0()
                .capture_any_mouse_down(cx.listener(|ws, _, _, cx| {
                    if ws.drawer.active_popup_count == 0 {
                        ws.drawer.close();
                        cx.notify();
                    }
                }))
        });

        let drawer = self.drawer.open.then(|| {
            let sidebar = LeftSidebar::new(
                cx.entity(),
                self.sidebar_section,
                self.sidebar_search_input.clone(),
                self.hosts
                    .flatten_visible_with_keychain(&self.sidebar_query, &self.keychain),
                self.filtered_snippets(),
                self.filtered_keychain(),
                self.selected_sidebar_id.clone(),
                self.active_tab().is_some(),
                self.active_tab()
                    .map(|t| Self::connected_ssh_sessions_in_tab(t, cx).len())
                    .unwrap_or(0),
                self.connected_ssh_sessions_all(cx).len(),
            );
            div()
                .id("left-floating-drawer")
                .absolute()
                .occlude()
                .top_0()
                .bottom_0()
                .left_0()
                .w(px(248.0))
                .shadow_lg()
                .hover_listener_mode(gpui_kit::HoverListenerMode::InputModalityIndependent)
                .on_hover(cx.listener(|ws, inside: &bool, window, cx| {
                    ws.drawer.hover_inside = *inside;
                    ws.schedule_drawer_hide(window, cx);
                }))
                .child(sidebar)
        });
        let sensor = (!self.drawer.open && self.center_mode == WorkspaceCenterMode::Terminals)
            .then(|| {
                div()
                    .id("left-drawer-edge-sensor")
                    .group("left-edge-handle")
                    .absolute()
                    .left(px(1.0))
                    .top_1_2()
                    .mt(px(-32.0))
                    .h(px(64.0))
                    .w(px(8.0))
                    .occlude()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_hover(cx.listener(|ws, inside: &bool, window, cx| {
                        ws.drawer.peek_timer = inside.then(|| {
                            cx.spawn_in(window, async |weak, cx| {
                                cx.background_executor()
                                    .timer(Duration::from_millis(140))
                                    .await;
                                let _ = weak.update(cx, |ws, cx| {
                                    if ws.center_mode == WorkspaceCenterMode::Terminals {
                                        ws.drawer.open = true;
                                        cx.notify();
                                    }
                                });
                            })
                        });
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|ws, _, window, cx| {
                            window.prevent_default();
                            ws.drawer.peek_timer = None;
                            ws.drawer.open = true;
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .w(px(3.0))
                            .h(px(32.0))
                            .rounded_full()
                            .bg(cx.theme().muted_foreground.opacity(0.24))
                            .group_hover("left-edge-handle", |pill| {
                                pill.bg(cx.theme().primary.opacity(0.75)).h(px(40.0))
                            }),
                    )
            });

        let floating_drag_capture = self.floating_drag.is_some().then(|| {
            let ws_move = cx.entity().downgrade();
            let ws_up = cx.entity().downgrade();
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _, cx| {
                        if phase.capture() {
                            let _ = ws_move.update(cx, |this, cx| {
                                if ev.pressed_button == Some(MouseButton::Left) {
                                    this.update_floating_drag(ev.position, cx);
                                } else if this.floating_drag.take().is_some() {
                                    cx.notify();
                                }
                            });
                        }
                    });
                    window.on_mouse_event(move |ev: &MouseUpEvent, phase, _, cx| {
                        if phase.capture() && ev.button == MouseButton::Left {
                            let _ = ws_up.update(cx, |this, cx| {
                                if this.floating_drag.take().is_some() {
                                    cx.notify();
                                }
                            });
                        }
                    });
                },
            )
            .size(px(0.0))
        });

        // `.track_focus` stays on `#mica-workspace-stage` BELOW `title_bar` so Win32 HTCAPTION is never swallowed!
        v_flex()
            .id("mica-workspace-root")
            .relative()
            .on_modifiers_changed(cx.listener(
                |this, ev: &gpui_kit::ModifiersChangedEvent, _, cx| {
                    if let Some(tab) = this.active_tab() {
                        for pane in tab.panes() {
                            pane.update(cx, |p, cx| p.sync_modifiers(ev.modifiers, cx));
                        }
                    }
                },
            ))
            .children(floating_drag_capture)
            .capture_key_down(cx.listener(Self::handle_capture_key_down))
            .size_full()
            .bg(cx.theme().title_bar)
            .text_color(cx.theme().foreground)
            .child(title_bar)
            .child(
                v_flex()
                    .id("mica-workspace-stage")
                    .relative()
                    .track_focus(&self.focus_handle)
                    .flex_1()
                    .min_h_0()
                    .mx(px(6.0))
                    .mb(px(6.0))
                    .bg(cx.theme().title_bar)
                    .child(body)
                    .children(outside_drawer)
                    .children(sensor)
                    .children(drawer),
            )
            .children(palette_overlay)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::SshHostConfig;

    #[cfg(target_os = "linux")]
    #[test]
    fn dismissing_foreground_ssh_prompt_replies_false() {
        use crate::ui::modals::dialog_button_bounds;
        use tokio::sync::oneshot::{self, error::TryRecvError};

        gpui_kit::platform::headless()
            .with_assets(gpui_kit::assets::AllAssets)
            .run(|cx| {
                gpui_kit::init(cx);
                let (handle, _) = gpui_kit::open_window(Default::default(), cx, |_, cx| {
                    cx.new(|_| gpui_kit::Empty)
                })
                .unwrap();
                let events = spawn_ssh_host_key_prompt_bridge(handle, cx);
                let (decision_tx, mut decision) = oneshot::channel();
                events
                    .send(SshSessionEvent::HostKeyPrompt(SshHostKeyPrompt {
                        host: "fixture".into(),
                        port: 2222,
                        fingerprint: "SHA256:test".into(),
                        openssh_key: String::new(),
                        decision_tx,
                    }))
                    .unwrap();
                cx.spawn(async move |cx| {
                    let mut dismissed = false;
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    loop {
                        cx.background_executor()
                            .timer(Duration::from_millis(20))
                            .await;
                        handle
                            .update(cx, |_, window, cx| {
                                window.refresh();
                                window.draw(cx).clear(cx);
                                if !dismissed
                                    && dialog_button_bounds("confirm-dialog-ok", window, cx)
                                        .is_some()
                                {
                                    window.close_dialog(cx);
                                    dismissed = true;
                                }
                            })
                            .unwrap();
                        match decision.try_recv() {
                            Ok(confirmed) => {
                                assert!(dismissed && !confirmed);
                                break;
                            }
                            Err(TryRecvError::Empty) => assert!(
                                std::time::Instant::now() < deadline,
                                "dismissal must settle the SSH handshake"
                            ),
                            Err(TryRecvError::Closed) => {
                                panic!("prompt dropped without a decision")
                            }
                        }
                    }
                    cx.update(|cx| cx.quit());
                })
                .detach();
            });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn single_flight_reconciles_edits_and_publishes_one_debounced_followup() {
        use crate::domain::{MemoryCredentialStore, sync_backend_secret_key, sync_vault_key_id};
        use crate::sync::{
            backend::{build_sync_client, fetch_remote_head, publish_merged_snapshot},
            crypto::{MasterSyncKey, SyncSubkeys, fast_for_tests},
            http_client::test_http::Server,
            model::SyncedRecord,
            webdav::tests::{Dav, config, password},
        };

        let root = std::env::temp_dir().join(format!("mica-flight-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_root(&root).unwrap();
        let store = WorkspaceStore::open(&paths.db_path).unwrap();
        let snapshot = store.load_snapshot().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let dav = Arc::new(std::sync::Mutex::new(Dav::default()));
        let wire = dav.clone();
        let delayed_get = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = Arc::new(tokio::sync::Notify::new());
        let gate = delayed_get.clone();
        let signal = release.clone();
        let server = runtime.block_on(Server::start(false, move |req| {
            let delay = req.method() == http::Method::GET
                && gate.swap(false, std::sync::atomic::Ordering::SeqCst);
            let reply = wire.lock().unwrap().respond(req);
            let signal = signal.clone();
            async move {
                if delay {
                    signal.notified().await;
                }
                reply
            }
        }));
        let id = "workspace-flight-vault";
        let cfg = SyncConfig {
            enabled: true,
            vault_id: Some(id.into()),
            ..config(&server.endpoint)
        };
        store.write_kv_json(KEY_SYNC_CONFIG, &cfg).unwrap();
        let credentials = Arc::new(MemoryCredentialStore::default());
        let master = MasterSyncKey::from_hex(&"ab".repeat(32)).unwrap();
        credentials
            .put_raw(&sync_vault_key_id(id), &master.to_hex())
            .unwrap();
        credentials
            .put_raw(sync_backend_secret_key(), &serde_json::to_string(&password()).unwrap())
            .unwrap();
        let keys = SyncSubkeys::derive(&master, id);
        let client = build_sync_client(&cfg, &password(), server.http.clone()).unwrap();
        let snippet = |id: &str, command: &str| SnippetItem {
            id: id.into(),
            title: id.into(),
            group: String::new(),
            command: command.into(),
            auto_enter: false,
        };
        let mut remote = SyncVaultPayload::default();
        for name in ["same-id", "only-in-cloud"] {
            remote.snippets.insert(
                name.into(),
                SyncedRecord {
                    id: name.into(),
                    updated_by: "fast-clock".into(),
                    updated_at_ms: chrono::Utc::now().timestamp_millis() + 600_000,
                    value: snippet(name, "old"),
                },
            );
        }
        runtime
            .block_on(publish_merged_snapshot(
                &client,
                &keys,
                &cfg,
                id,
                &fast_for_tests(),
                None,
                remote,
            ))
            .unwrap();
        dav.lock().unwrap().requests.clear();
        delayed_get.store(true, std::sync::atomic::Ordering::SeqCst);
        gpui_kit::platform::headless()
            .with_assets(gpui_kit::assets::AllAssets)
            .run(move |cx| {
                gpui_kit::init(cx);
                let (handle, ws) = gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    cx.new(|cx| {
                        let mut ws = MicaWorkspace::new(
                            paths,
                            store,
                            snapshot,
                            credentials,
                            runtime.handle().clone(),
                            window,
                            cx,
                        );
                        ws.sync_http = server.http.clone();
                        ws
                    })
                })
                .unwrap();
                cx.spawn(async move |cx| {
                    let deadline = std::time::Instant::now() + Duration::from_secs(20);
                    while delayed_get.load(std::sync::atomic::Ordering::SeqCst) {
                        cx.background_executor()
                            .timer(Duration::from_millis(20))
                            .await;
                        assert!(
                            std::time::Instant::now() < deadline,
                            "automatic startup pull did not run"
                        );
                    }
                    handle
                        .update(cx, |_, window, cx| {
                            ws.update(cx, |ws, cx| {
                                assert!(ws.sync_in_flight);
                                ws.save_snippet(snippet("same-id", "edited during GET"), cx);
                                ws.trigger_sync(true, Some(window), cx);
                                ws.trigger_sync(true, Some(window), cx);
                                assert!(ws.sync_queued_rerun);
                            })
                        })
                        .unwrap();
                    release.notify_one();
                    let mut saw_pending = false;
                    loop {
                        cx.background_executor()
                            .timer(Duration::from_millis(20))
                            .await;
                        let done = ws.update(cx, |ws, _| {
                            if ws.sync_status == SyncUiStatus::PendingPush {
                                assert!(ws.snippets.iter().any(|s| s.id == "only-in-cloud"));
                                assert!(
                                    ws.snippets.iter().any(|s| s.command == "edited during GET")
                                );
                                saw_pending = true;
                            }
                            matches!(ws.sync_status, SyncUiStatus::Idle { revision: 2, .. })
                        });
                        if done {
                            break;
                        }
                        assert!(
                            std::time::Instant::now() < deadline,
                            "debounced sync did not complete"
                        );
                    }
                    assert!(saw_pending);
                    {
                        let requests = &dav.lock().unwrap().requests;
                        assert_eq!(
                            requests
                                .iter()
                                .filter(|(method, path, _)| method == "PUT"
                                    && path.ends_with("/manifest.json"))
                                .count(),
                            1
                        );
                        assert_eq!(
                            requests
                                .iter()
                                .filter(|(method, path, _)| method == "GET"
                                    && path.ends_with(".mica.enc"))
                                .count(),
                            1
                        );
                    }
                    let head = runtime
                        .block_on(fetch_remote_head(&client, &keys, Some(id)))
                        .unwrap()
                        .unwrap();
                    assert_eq!(
                        head.head_bundle.payload.snippets["same-id"].value.command,
                        "edited during GET"
                    );
                    handle
                        .update(cx, |_, window, cx| {
                            ws.update(cx, |ws, cx| {
                                ws.trigger_sync(true, Some(window), cx);
                                ws.set_sync_auto(false, window, cx);
                                ws.save_snippet(snippet("manual-only", "pending"), cx);
                            })
                        })
                        .unwrap();
                    while ws.read_with(cx, |ws, _| ws.sync_in_flight) {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "manual sync did not finish"
                        );
                        cx.background_executor()
                            .timer(Duration::from_millis(20))
                            .await;
                    }
                    handle
                        .update(cx, |_, window, cx| {
                            ws.update(cx, |ws, cx| {
                                assert_eq!(ws.sync_status, SyncUiStatus::PendingPush);
                                assert!(
                                    ws.sync_poll_task.is_none() && ws.sync_debounce_task.is_none()
                                );
                                assert!(
                                    !ws.store
                                        .read_kv_json::<SyncConfig>(KEY_SYNC_CONFIG)
                                        .unwrap()
                                        .unwrap()
                                        .auto_sync
                                );
                                ws.trigger_sync(true, Some(window), cx);
                                ws.disable_sync(window, cx);
                            })
                        })
                        .unwrap();
                    while ws.read_with(cx, |ws, _| ws.sync_in_flight) {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "obsolete sync did not finish"
                        );
                        cx.background_executor()
                            .timer(Duration::from_millis(20))
                            .await;
                    }
                    ws.update(cx, |ws, _| {
                        assert_eq!(ws.sync_status, SyncUiStatus::Disabled);
                        assert!(ws.last_sync_action_error.is_none());
                        let saved = ws
                            .store
                            .read_kv_json::<SyncConfig>(KEY_SYNC_CONFIG)
                            .unwrap()
                            .unwrap();
                        assert!(!saved.enabled);
                        assert_eq!(saved.vault_id.as_deref(), Some(id));
                    });
                    drop(server);
                    cx.update(|cx| cx.quit());
                })
                .detach();
            });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ssh_preference_and_temporary_transfer_queue_follow_the_current_view() {
        use crate::domain::MemoryCredentialStore;
        use crate::sftp::{TransferDirection, TransferRecord, TransferStatus};

        let root = std::env::temp_dir().join(format!("mica-sftp-view-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_root(&root).unwrap();
        let store = WorkspaceStore::open(&paths.db_path).unwrap();
        let mut snap = WorkspaceSnapshot::default();
        snap.settings.show_sftp_panel = true;
        let host = HostNode::new_host(
            "SSH",
            None,
            SshHostConfig {
                host: "example.invalid".into(),
                auth: SshAuthConfig::PrivateKeyPath {
                    path: "test-key".into(),
                },
                ..Default::default()
            },
        );
        let id = host.id.clone();
        snap.hosts.upsert(host);
        // Only tab and panel transitions are under test. No SSH I/O is driven.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        gpui_kit::platform::headless()
            .with_assets(gpui_kit::assets::AllAssets)
            .run(move |cx| {
                gpui_kit::init(cx);
                let (window, workspace) =
                    gpui_kit::open_window(Default::default(), cx, |window, cx| {
                        cx.new(|cx| {
                            MicaWorkspace::new(
                                paths,
                                store,
                                snap,
                                Arc::new(MemoryCredentialStore::default()),
                                runtime.handle().clone(),
                                window,
                                cx,
                            )
                        })
                    })
                    .unwrap();
                window
                    .update(cx, |_, window, cx| {
                        workspace.update(cx, |ws, cx| {
                            assert!(!ws.sftp_state(cx).toolbar_visible);
                            assert!(ws.connect_host_in_new_tab(&id, window, cx));
                            assert!(
                                ws.effective_sftp_panel_open(cx)
                                    && ws.sftp_panel.read(cx).panel_visible
                            );
                            ws.toggle_vault_hub(window, cx);
                            assert!(!ws.effective_sftp_panel_open(cx));
                            ws.sftp_panel.update(cx, |p, cx| {
                                p.transfers.push(TransferRecord {
                                    id: "upload".into(),
                                    session_label: "SSH".into(),
                                    direction: TransferDirection::Upload,
                                    file_name: "example".into(),
                                    bytes_done: 0,
                                    bytes_total: None,
                                    status: TransferStatus::Failed("interrupted".into()),
                                });
                                cx.notify();
                            });
                            assert!(ws.sftp_state(cx).toolbar_visible);
                            assert!(!ws.effective_sftp_panel_open(cx));
                            ws.toggle_sftp_panel(window, cx);
                            assert!(
                                ws.effective_sftp_panel_open(cx)
                                    && ws.sftp_state(cx).session.is_none()
                            );
                            ws.toggle_sftp_panel(window, cx);
                            assert!(
                                !ws.sftp_panel.read(cx).panel_visible
                                    && ws.settings.show_sftp_panel
                            );
                            ws.toggle_vault_hub(window, cx);
                            assert!(ws.sftp_panel.read(cx).panel_visible);
                        });
                    })
                    .unwrap();
                cx.spawn(async |cx| cx.update(|cx| cx.quit())).detach();
            });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn launcher_prefix_overrides_the_selected_category() {
        use LauncherCategory::*;
        for (raw, expected) in [
            ("@  ops@主机:2222  ", (Hosts, "ops@主机:2222")),
            ("> 切换", (Commands, "切换")),
            ("/  df -h / ", (Snippets, "df -h /")),
            ("@", (Hosts, "")),
            ("  qa/staging  ", (Commands, "qa/staging")),
        ] {
            assert_eq!(parse_launcher_query(raw, Commands), expected);
        }
    }

    #[test]
    fn launcher_scores_identity_before_endpoint_path_and_notes() {
        let folder = HostNode::new_folder("OPS", None);
        let mut tree = HostTree {
            nodes: vec![folder.clone()],
        };
        for (name, host, parent, tag, note) in [
            ("OPS", "a", None, "", ""),
            ("ops-api", "b", None, "", ""),
            ("edge", "ops.example", None, "", ""),
            ("my-ops", "d", None, "", ""),
            ("store", "e", Some(folder.id.clone()), "", ""),
            ("cache", "f", None, "Ops", ""),
            ("worker", "g", None, "", "team OPS"),
        ] {
            tree.nodes.push(HostNode::new_host(
                name,
                parent,
                SshHostConfig {
                    host: host.into(),
                    environment_tag: tag.into(),
                    remark: note.into(),
                    ..Default::default()
                },
            ));
        }
        let mut launcher = LauncherSessionState {
            raw_query: "@oPs".into(),
            ..Default::default()
        };
        let recent = [tree.nodes.last().unwrap().id.clone()];
        launcher.cache_hosts(&tree, &[], &recent);
        let names: Vec<_> = launcher
            .rows(&[], false)
            .into_iter()
            .map(|(_, _, entry)| {
                let LauncherEntry::Host(h) = entry else {
                    panic!("expected a host")
                };
                h.name.as_str()
            })
            .collect();
        assert_eq!(
            names,
            [
                "OPS", "ops-api", "edge", "my-ops", "store", "worker", "cache"
            ]
        );
        for query in ["@root@ops.", "@ops.example:2"] {
            launcher.raw_query = query.into();
            assert_eq!(launcher.rows(&[], false).len(), 1);
        }
    }

    #[test]
    fn large_nested_host_trees_have_bounded_search_and_reachable_pages() {
        for total in [100, 1000] {
            let root = HostNode::new_folder("Fleet", None);
            let folder = HostNode::new_folder("East", Some(root.id.clone()));
            let mut tree = HostTree {
                nodes: vec![root, folder.clone()],
            };
            for i in (0..total).rev() {
                tree.nodes.push(HostNode::new_host(
                    format!("node-{i:04}"),
                    Some(folder.id.clone()),
                    SshHostConfig::default(),
                ));
            }
            let recent: Vec<_> = tree.nodes[2..10].iter().map(|h| h.id.clone()).collect();
            let mut launcher = LauncherSessionState::default();
            launcher.cache_hosts(&tree, &[], &recent);
            let actions = |launcher: &LauncherSessionState| {
                launcher
                    .rows(&[], false)
                    .iter()
                    .map(|(_, _, entry)| entry.item_and_action().1)
                    .collect::<Vec<_>>()
            };
            let home = actions(&launcher);
            assert_eq!(
                home[..2],
                [PaletteAction::NewLocalTab, PaletteAction::NewSshHost]
            );
            assert_eq!(
                home[2..7],
                recent[..5]
                    .iter()
                    .cloned()
                    .map(PaletteAction::ConnectHostTab)
                    .collect::<Vec<_>>()
            );
            let rows = launcher.rows(&[], false);
            let headings = rows.chunk_by(|a, b| a.1 == b.1).count();
            assert!(home.len() + headings <= 18);
            assert!(home.contains(&PaletteAction::SwitchCategory(LauncherCategory::Hosts)));

            launcher.raw_query = "@fleet / east".into();
            let matches = actions(&launcher);
            assert_eq!(matches.len(), 50);
            assert_eq!(matches[0], PaletteAction::ConnectHostTab(recent[0].clone()));
            launcher.raw_query.clear();
            launcher.category = LauncherCategory::Hosts;
            let mut reached = Vec::new();
            loop {
                let mut page = actions(&launcher);
                let more = page.last() == Some(&PaletteAction::LoadMoreHosts);
                if more {
                    page.pop();
                }
                assert_eq!(page.len(), launcher.host_page_limit.min(total));
                assert!(page.starts_with(&reached));
                reached = page;
                if !more {
                    break;
                }
                launcher.host_page_limit += LAUNCHER_PAGE_SIZE;
            }
            let tree_order: Vec<_> = tree.nodes[2..]
                .iter()
                .rev()
                .map(|node| PaletteAction::ConnectHostTab(node.id.clone()))
                .collect();
            assert_eq!(reached, tree_order);
        }
    }
}
