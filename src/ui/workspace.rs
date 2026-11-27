//! Root `MicaWorkspace`: Rex × macOS Sequoia de-sidebar workspace with pinned `[⌂ 资产库]`
//! full-width `VaultView`, zero-reflow Command & Quick Connect Palette (`Cmd/Ctrl+Shift+P`),
//! zero-reflow Toolbar Snippets & Live Broadcast `Popover`, balanced 2D batch split-grid
//! orchestration, optional denoised compact left sidebar, and right SFTP File Manager.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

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
    Anchor, AnyElement, AnyView, App, AppContext as _, Axis, Bounds, Context, Decorations, Entity,
    FocusHandle, Focusable as _, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _,
    PathPromptOptions, Pixels, Point, Render, SharedString, StatefulInteractiveElement as _,
    StyleRefinement, Styled as _, WeakEntity, Window, WindowControlArea, canvas, div,
    prelude::FluentBuilder as _, px,
};
use tokio::sync::mpsc;

use crate::domain::{
    AppSettings, CredentialStore, HostNode, HostTree, KeychainEntry, KeychainKind,
    ResolvedSshConfig, RightClickAction, SecretPayload, ShortcutAction, ShortcutChord,
    ShortcutScope, SnippetItem, SshAuthConfig, host_secret_key, keychain_secret_key, tooltip,
};
use crate::sftp::posix_sh_quote;
use crate::ssh::{
    KeyDeployOutcome, KnownHostsStore, SshSessionEvent, deploy_public_key_to_host,
    write_private_key_file_secure,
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
use crate::ui::modals::{
    ConnectedSessionChoice, SshHostModalInit, open_confirm_dialog, open_deploy_public_key_modal,
    open_generate_ssh_key_modal, open_keychain_modal, open_session_picker_modal,
    open_settings_modal, open_simple_name_dialog, open_snippet_modal, open_ssh_host_modal,
};
use crate::ui::selection::ListSelection;
use crate::ui::sftp_panel::{SftpBindingKey, SftpPanelEvent, SftpPanelView, SftpTarget};
use crate::ui::sidebar::{LeftSidebar, SidebarSection};
use crate::ui::terminal_view::{PanePreferences, TerminalPaneEvent, TerminalPaneView};
use crate::ui::theme::{apply_workspace_theme, terminal_tab_chrome};
use crate::ui::theme_catalog::ThemeRegistry;
use crate::ui::vault_view::{HostVaultLayout, SnippetTargetScope, VaultSection, VaultView};

pub const MAX_PANES_PER_TAB: usize = 6;
const SPLIT_HALF_GAP: f32 = 3.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceCenterMode {
    Vault(VaultSection),
    Terminals,
}

#[derive(Clone)]
enum PaletteAction {
    ConnectHostTab(String),
    ConnectHostSplitH(String),
    ConnectGroupGrid(String),
    RunSnippetActive(String),
    RunSnippetAllSsh(String),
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

pub struct MicaWorkspace {
    pub paths: AppPaths,
    store: WorkspaceStore,
    credentials: Arc<dyn CredentialStore>,
    known_hosts: KnownHostsStore,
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
    pub selected_vault_identity_id: Option<String>,

    pub sidebar_section: SidebarSection,
    pub sidebar_query: String,
    pub selected_sidebar_id: Option<String>,
    sidebar_search_input: Entity<InputState>,

    pub command_palette_open: bool,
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
    floating_drag: Option<ActiveFloatingDrag>,

    pub sftp_panel: Entity<SftpPanelView>,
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
        if theme_pack.reconcile_settings(&mut snap.settings) {
            let _ = store.save_settings(&snap.settings);
        }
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
        let show_sftp = snap.settings.show_sftp_panel;
        let init_font_family = snap.settings.font_family.clone();
        let init_font_size = snap.settings.font_size;
        let dl_dir = paths.downloads_dir.clone();
        let rt_sftp = tokio_handle.clone();
        let sftp_panel = cx.new(|_| {
            SftpPanelView::new(
                follow_sftp,
                show_sftp,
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
                        pane.focus_handle(cx).focus(window, cx);
                        cx.notify();
                    }
                }
            },
        )
        .detach();
        cx.observe(&sftp_panel, |_, _, cx| cx.notify()).detach();
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() && this.floating_drag.take().is_some() {
                cx.notify();
            }
        })
        .detach();

        Self {
            paths,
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
            selected_vault_identity_id: None,
            sidebar_section: SidebarSection::Hosts,
            sidebar_query: String::new(),
            selected_sidebar_id: None,
            sidebar_search_input,
            command_palette_open: false,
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
            floating_drag: None,
            sftp_panel,
        }
    }

    pub fn tokio_handle(&self) -> tokio::runtime::Handle {
        self.tokio_handle.clone()
    }

    pub fn set_vault_section(&mut self, section: VaultSection, cx: &mut Context<Self>) {
        self.last_vault_section = section;
        self.center_mode = WorkspaceCenterMode::Vault(section);
        cx.notify();
    }

    pub fn toggle_vault_hub(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.floating_drag = None;
        self.command_palette_open = false;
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
        cx.notify();
    }

    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.command_palette_open = true;
        let state = self.command_palette_state.clone();
        state.update(cx, |st, cx| {
            st.set_query("", window, cx);
            st.focus(window, cx);
        });
        cx.notify();
    }

    pub fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.command_palette_open {
            self.command_palette_open = false;
            self.focus_active_pane(window, cx);
            cx.notify();
        }
    }

    pub fn toggle_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.command_palette_open {
            self.close_command_palette(window, cx);
        } else {
            self.open_command_palette(window, cx);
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
        self.settings.show_left_sidebar = !self.settings.show_left_sidebar;
        let _ = self.store.save_settings(&self.settings);
        self.focus_active_pane(window, cx);
        cx.notify();
    }

    pub fn toggle_sftp_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.show_sftp_panel = !self.settings.show_sftp_panel;
        let visible = self.settings.show_sftp_panel;
        let _ = self.store.save_settings(&self.settings);
        self.sftp_panel
            .update(cx, |p, cx| p.set_panel_visible(visible, window, cx));
        self.focus_active_pane(window, cx);
        cx.notify();
    }

    pub fn set_dark_mode(&mut self, dark: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.dark_mode = dark;
        let _ = self.store.save_settings(&self.settings);
        apply_workspace_theme(&self.settings, Some(window), cx);
        self.propagate_pane_preferences(cx);
        if !window.has_active_dialog(cx) {
            self.focus_active_pane(window, cx);
        }
        cx.notify();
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
        let _ = self.store.save_settings(&self.settings);
        apply_workspace_theme(&self.settings, Some(window), cx);
        self.propagate_pane_preferences(cx);
        if !window.has_active_dialog(cx) {
            self.focus_active_pane(window, cx);
        }
        cx.notify();
    }

    pub fn set_tint_ui_with_theme(
        &mut self,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings.tint_ui_with_theme = enabled;
        let _ = self.store.save_settings(&self.settings);
        apply_workspace_theme(&self.settings, Some(window), cx);
        cx.notify();
    }

    pub fn reload_custom_themes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pack = ThemeRegistry::global().reload_from_dir(Some(&self.paths.themes_dir));
        if pack.reconcile_settings(&mut self.settings) {
            let _ = self.store.save_settings(&self.settings);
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
        let win_handle = window.window_handle();
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("选择要导入的终端主题文件 (Ghostty / iTerm2 .itermcolors)".into()),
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
                                if let Some(fname) = first_fname
                                    && let Some(entry) =
                                        pack.custom_entries.iter().find(|e| e.file_name == fname)
                                    && let Some(ref tid) = entry.theme_id
                                {
                                    ws.select_theme(tid, window, cx);
                                } else {
                                    if pack.reconcile_settings(&mut ws.settings) {
                                        let _ = ws.store.save_settings(&ws.settings);
                                    }
                                    apply_workspace_theme(&ws.settings, Some(window), cx);
                                    ws.propagate_pane_preferences(cx);
                                }
                                let loaded = pack.loaded_custom_count();
                                window.push_notification(
                                    Notification::success(format!(
                                        "已导入 {selected_count} 个主题文件（当前生效自定义主题 {loaded} 个）",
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

    pub fn remove_custom_theme(
        &mut self,
        file_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ThemeRegistry::global().remove_custom_file(&self.paths.themes_dir, file_name) {
            Ok(pack) => {
                if pack.reconcile_settings(&mut self.settings) {
                    let _ = self.store.save_settings(&self.settings);
                }
                apply_workspace_theme(&self.settings, Some(window), cx);
                self.propagate_pane_preferences(cx);
                window.refresh();
                cx.notify();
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
        let _ = self.store.save_settings(&self.settings);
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
            let _ = self.store.save_settings(&self.settings);
            self.propagate_pane_preferences(cx);
            cx.notify();
        }
    }

    pub fn set_scrollback_lines(&mut self, lines: usize, cx: &mut Context<Self>) {
        self.settings.scrollback_lines = lines;
        let _ = self.store.save_settings(&self.settings);
        self.propagate_pane_preferences(cx);
        cx.notify();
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
        let _ = self.store.save_settings(&self.settings);
        self.propagate_pane_preferences(cx);
        cx.notify();
    }

    pub fn set_semantic_highlighting(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.semantic_highlighting = enabled;
        let _ = self.store.save_settings(&self.settings);
        self.propagate_pane_preferences(cx);
        cx.notify();
    }

    pub fn set_code_highlighting(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.code_highlighting = enabled;
        let _ = self.store.save_settings(&self.settings);
        self.propagate_pane_preferences(cx);
        cx.notify();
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
        let _ = self.store.save_settings(&self.settings);
        self.propagate_pane_preferences(cx);
        cx.notify();
    }

    pub fn set_follow_sftp_cwd(
        &mut self,
        follow: bool,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.settings.follow_sftp_cwd = follow;
        let _ = self.store.save_settings(&self.settings);
        self.sftp_panel.update(cx, |p, cx| {
            p.follow_cwd = follow;
            cx.notify();
        });
        if follow {
            self.follow_active_shell_directory(window, cx);
        }
        cx.notify();
    }

    pub fn set_right_click_action(&mut self, action: RightClickAction, cx: &mut Context<Self>) {
        self.settings.right_click_action = action;
        let _ = self.store.save_settings(&self.settings);
        self.propagate_pane_preferences(cx);
        cx.notify();
    }

    pub fn set_copy_on_select(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.copy_on_select = enabled;
        let _ = self.store.save_settings(&self.settings);
        self.propagate_pane_preferences(cx);
        cx.notify();
    }

    pub fn set_shortcut(
        &mut self,
        action: ShortcutAction,
        chord: Option<ShortcutChord>,
        cx: &mut Context<Self>,
    ) -> Option<ShortcutAction> {
        let displaced = self.settings.shortcuts.set(action, chord);
        let _ = self.store.save_settings(&self.settings);
        self.propagate_pane_preferences(cx);
        cx.notify();
        displaced
    }

    pub fn reset_shortcut(&mut self, action: ShortcutAction, cx: &mut Context<Self>) {
        self.settings.shortcuts.reset_one(action);
        let _ = self.store.save_settings(&self.settings);
        self.propagate_pane_preferences(cx);
        cx.notify();
    }

    pub fn reset_all_shortcuts(&mut self, cx: &mut Context<Self>) {
        self.settings.shortcuts.reset_all();
        let _ = self.store.save_settings(&self.settings);
        self.propagate_pane_preferences(cx);
        cx.notify();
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
                        this.sync_sftp_binding(Some(window), cx);
                    }
                    cx.notify();
                }
                SessionEntityEvent::PhaseChanged => {
                    this.reconcile_broadcast_targets(cx);
                    if this.is_active_session(session_ent, cx) {
                        this.sync_sftp_binding(Some(window), cx);
                    }
                    this.sync_all_tabs_pane_states(cx);
                    cx.notify();
                }
                SessionEntityEvent::RemoteCwdChanged => {
                    if this.is_active_session(session_ent, cx) {
                        if this.settings.follow_sftp_cwd {
                            this.follow_active_shell_directory(Some(window), cx);
                        } else if this.sftp_panel.read(cx).current_path().is_empty() {
                            this.sync_sftp_binding(Some(window), cx);
                        }
                    }
                }
            },
        )
        .detach();

        let prefs = self.current_pane_preferences();
        let pane = cx.new(|cx| TerminalPaneView::new(session, prefs, window, cx));
        cx.subscribe_in(&pane, window, |this, pane, event, window, cx| match event {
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
            self.sync_sftp_binding(window, cx);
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
        self.sync_sftp_binding(Some(window), cx);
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
        self.sync_sftp_binding(Some(window), cx);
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
        self.sync_sftp_binding(Some(window), cx);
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
        self.sync_sftp_binding(Some(window), cx);
        cx.notify();
    }

    pub fn open_local_shell_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.floating_drag = None;
        self.command_palette_open = false;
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
        self.sync_sftp_binding(Some(window), cx);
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
    ) {
        self.floating_drag = None;
        self.command_palette_open = false;
        let Some(pane) = self.spawn_ssh_pane_for_host(host_id, window, cx) else {
            return;
        };
        let focus = pane.focus_handle(cx);
        let tab_id = uuid::Uuid::new_v4().to_string();
        self.tabs.push(WorkspaceTab::new(tab_id.clone(), pane));
        self.active_tab_id = Some(tab_id);
        self.center_mode = WorkspaceCenterMode::Terminals;
        self.sync_all_tabs_pane_states(cx);
        self.sync_sftp_binding(Some(window), cx);
        self.scroll_active_tab_into_view();
        focus.focus(window, cx);
        cx.notify();
    }

    pub fn connect_hosts_in_tabs(
        &mut self,
        node_ids: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host_ids = self.hosts.expand_host_ids(node_ids);
        if host_ids.is_empty() {
            return;
        }
        self.floating_drag = None;
        self.command_palette_open = false;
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
            self.sync_sftp_binding(Some(window), cx);
            self.scroll_active_tab_into_view();
            focus.focus(window, cx);
            cx.notify();
        }
    }

    pub fn connect_hosts_in_grid(
        &mut self,
        node_ids: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host_ids = self.hosts.expand_host_ids(node_ids);
        if host_ids.is_empty() {
            return;
        }
        self.floating_drag = None;
        self.command_palette_open = false;
        let mut panes = Vec::with_capacity(host_ids.len());
        for hid in &host_ids {
            if let Some(pane) = self.spawn_ssh_pane_for_host(hid, window, cx) {
                panes.push(pane);
            }
        }
        if panes.is_empty() {
            return;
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
            self.sync_sftp_binding(Some(window), cx);
            self.scroll_active_tab_into_view();
            if let Some(focus) = first_focus {
                focus.focus(window, cx);
            }
            cx.notify();
        }
    }

    pub fn connect_host_in_split(
        &mut self,
        host_id: &str,
        horizontal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target_pane) = self.active_tab().and_then(WorkspaceTab::active_pane) else {
            self.connect_host_in_new_tab(host_id, window, cx);
            return;
        };
        if self
            .active_tab()
            .is_some_and(|t| t.panes().len() >= MAX_PANES_PER_TAB)
        {
            window.push_notification(
                Notification::info(format!("单个标签页最多支持 {MAX_PANES_PER_TAB} 个分屏面板")),
                cx,
            );
            return;
        }
        let Some(pane) = self.spawn_ssh_pane_for_host(host_id, window, cx) else {
            return;
        };
        self.center_mode = WorkspaceCenterMode::Terminals;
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
        );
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
    ) {
        self.floating_drag = None;
        let focus = new_pane.focus_handle(cx);
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|t| t.panes().contains(target_pane))
        else {
            return;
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
            return;
        }
        tab.active_pane = new_pane;
        self.active_tab_id = Some(tab_id);
        self.center_mode = WorkspaceCenterMode::Terminals;
        self.sync_all_tabs_pane_states(cx);
        self.sync_sftp_binding(Some(window), cx);
        focus.focus(window, cx);
        cx.notify();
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
        self.command_palette_open = false;
        self.active_tab_id = Some(tab_id.to_string());
        self.center_mode = WorkspaceCenterMode::Terminals;
        self.sync_all_tabs_pane_states(cx);
        self.focus_active_pane(window, cx);
        self.sync_sftp_binding(Some(window), cx);
        self.scroll_active_tab_into_view();
        cx.notify();
    }

    pub fn close_tab(&mut self, tab_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.floating_drag = None;
        let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        self.tabs.remove(idx);
        if self.tabs.is_empty() {
            self.active_tab_id = None;
            self.center_mode = WorkspaceCenterMode::Vault(self.last_vault_section);
            self.focus_handle.focus(window, cx);
        } else if self.active_tab_id.as_deref() == Some(tab_id) {
            let next_idx = idx.min(self.tabs.len() - 1);
            self.active_tab_id = Some(self.tabs[next_idx].id.clone());
        }
        self.reconcile_broadcast_targets(cx);
        self.sync_all_tabs_pane_states(cx);
        self.focus_active_pane(window, cx);
        self.sync_sftp_binding(Some(window), cx);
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
        self.sync_sftp_binding(Some(window), cx);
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
                self.sync_sftp_binding(Some(window), cx);
                self.scroll_active_tab_into_view();
                focus.focus(window, cx);
                cx.notify();
            }
        }
    }

    fn sync_sftp_binding(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let target = self
            .active_tab()
            .and_then(WorkspaceTab::active_pane)
            .and_then(|p| {
                let s = p.read(cx).session.read(cx);
                let service = s.sftp_service()?;
                // Do not bail on `None` dir: empty `dir` triggers lazy `resolve_initial_dir()` in SftpPanelView
                let dir = s
                    .sftp_directory(self.settings.follow_sftp_cwd)
                    .unwrap_or("")
                    .to_owned();
                Some((
                    service,
                    SftpTarget {
                        binding: SftpBindingKey {
                            session_id: s.id.clone(),
                            conn_epoch: s.conn_epoch,
                        },
                        session_label: s.tab_title(),
                        dir,
                    },
                ))
            });
        self.sftp_panel
            .update(cx, |p, cx| p.bind_session(target, window, cx));
    }

    fn follow_active_shell_directory(&self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let Some(pane) = self.active_tab().and_then(WorkspaceTab::active_pane) else {
            return;
        };
        let Some(dir) = pane
            .read(cx)
            .session
            .read(cx)
            .remote_cwd()
            .map(str::to_owned)
        else {
            return;
        };
        self.sftp_panel.update(cx, |p, cx| {
            if p.current_path() != dir {
                p.navigate_to(dir, window, cx);
            }
        });
    }

    fn record_recent_host(&mut self, host_id: &str) {
        self.recent_host_ids.retain(|id| id != host_id);
        self.recent_host_ids.insert(0, host_id.to_string());
        self.recent_host_ids.truncate(12);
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
            move |name, _, cx| {
                ws.update(cx, |this, cx| {
                    this.hosts
                        .upsert(HostNode::new_folder(name, parent_id.clone()));
                    let _ = this.store.save_hosts(&this.hosts);
                    cx.notify();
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
            move |new_name, _, cx| {
                ws.update(cx, |this, cx| {
                    if this.hosts.rename_node(&fid, new_name) {
                        let _ = this.store.save_hosts(&this.hosts);
                        cx.notify();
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
        self.hosts.upsert(node);
        let _ = self.store.save_hosts(&self.hosts);
        cx.notify();
        true
    }

    pub fn clone_host(&mut self, host_id: &str, cx: &mut Context<Self>) {
        let Some(orig) = self.hosts.get(host_id).cloned() else {
            return;
        };
        let Some(cfg) = orig.as_host().cloned() else {
            return;
        };
        let copy_node = HostNode::new_host(
            format!("{} (副本)", orig.name),
            orig.parent_id.clone(),
            cfg,
        );
        if let Ok(Some(sec)) = self.credentials.get_payload(&host_secret_key(host_id)) {
            let _ = self
                .credentials
                .put_payload(&host_secret_key(&copy_node.id), &sec);
        }
        self.hosts.upsert(copy_node);
        let _ = self.store.save_hosts(&self.hosts);
        cx.notify();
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
            move |_, cx| {
                ws.update(cx, |this, cx| {
                    for id in &host_ids {
                        let removed = this.hosts.remove_cascade(id);
                        for rid in &removed {
                            let _ = this.credentials.delete(&host_secret_key(rid));
                            this.recent_host_ids.retain(|x| x != rid);
                        }
                    }
                    this.vault_host_selection.clear();
                    let _ = this.store.save_hosts(&this.hosts);
                    let _ = this.store.save_recent_hosts(&this.recent_host_ids);
                    cx.notify();
                });
            },
        );
    }

    pub fn delete_host_node(&mut self, node_id: &str, cx: &mut Context<Self>) {
        let removed = self.hosts.remove_cascade(node_id);
        for rid in &removed {
            let _ = self.credentials.delete(&host_secret_key(rid));
            self.recent_host_ids.retain(|id| id != rid);
        }
        let existing_ids: Vec<String> = self.hosts.hosts().into_iter().map(|h| h.id.clone()).collect();
        self.vault_host_selection.retain_existing(&existing_ids);
        let _ = self.store.save_hosts(&self.hosts);
        let _ = self.store.save_recent_hosts(&self.recent_host_ids);
        cx.notify();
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
        if let Some(ex) = self.keychain.iter_mut().find(|k| k.id == entry.id) {
            *ex = entry;
        } else {
            self.keychain.push(entry);
        }
        if self.selected_vault_identity_id.is_none() {
            self.selected_vault_identity_id = Some(saved_id);
        }
        let _ = self.store.save_keychain(&self.keychain);
        cx.notify();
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
        self.keychain.retain(|k| k.id != keychain_id);
        for item in &mut self.keychain {
            if item.key_id.as_deref() == Some(keychain_id) {
                item.key_id = None;
            }
        }
        if self.selected_vault_identity_id.as_deref() == Some(keychain_id) {
            self.selected_vault_identity_id = self.keychain.first().map(|k| k.id.clone());
        }
        let _ = self.credentials.delete(&keychain_secret_key(keychain_id));
        let _ = self.store.save_keychain(&self.keychain);
        cx.notify();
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

        cx.spawn(async move |weak, cx| {
            let mut installed = 0usize;
            let mut already = 0usize;
            let mut succeeded_host_ids = Vec::new();
            let mut errors = resolve_failures;

            for (hid, cfg) in tasks_input {
                let host_label = cfg.name.clone();
                let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<SshSessionEvent>();
                let ev_pump = cx.spawn(async move |cx| {
                    while let Some(ev) = ev_rx.recv().await {
                        if let SshSessionEvent::HostKeyPrompt(prompt) = ev {
                            let (ok_tx, ok_rx) = tokio::sync::oneshot::channel::<bool>();
                            let ok_cell = Rc::new(std::cell::RefCell::new(Some(ok_tx)));
                            let host_str = format!("{}:{}", prompt.host, prompt.port);
                            let fp = prompt.fingerprint.clone();
                            let opened = cx.update_window(win_h, |_, window, cx| {
                                let ok_confirm = ok_cell.clone();
                                open_confirm_dialog(
                                    "验证首次连接服务器指纹",
                                    format!(
                                        "部署公钥前请确认服务器 {host_str} 的主机指纹：\n{fp}"
                                    ),
                                    "信任并继续部署",
                                    window,
                                    cx,
                                    move |_, _| {
                                        if let Some(ch) = ok_confirm.borrow_mut().take() {
                                            let _ = ch.send(true);
                                        }
                                    },
                                );
                            });
                            let accepted = if opened.is_ok() {
                                ok_rx.await.unwrap_or(false)
                            } else {
                                false
                            };
                            let _ = prompt.decision_tx.send(accepted);
                        }
                    }
                });

                let kh_run = kh.clone();
                let pub_run = pub_line.clone();
                let res = rt
                    .spawn(async move {
                        deploy_public_key_to_host(cfg, kh_run, pub_run, ev_tx).await
                    })
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|r| r);
                let _ = ev_pump.await;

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
                        for hid in &succeeded_host_ids {
                            if let Some(node) = ws.hosts.get(hid).cloned()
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
                                ws.hosts.upsert(HostNode {
                                    kind: crate::domain::HostNodeKind::Host(Box::new(hcfg)),
                                    ..node
                                });
                            }
                        }
                        let _ = ws.store.save_hosts(&ws.hosts);
                        cx.notify();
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
        if let Some(ex) = self.snippets.iter_mut().find(|s| s.id == item.id) {
            *ex = item;
        } else {
            self.snippets.push(item);
        }
        let _ = self.store.save_snippets(&self.snippets);
        cx.notify();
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
        self.snippets.retain(|s| s.id != snippet_id);
        let _ = self.store.save_snippets(&self.snippets);
        cx.notify();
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
                self.center_mode = WorkspaceCenterMode::Terminals;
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
                self.center_mode = WorkspaceCenterMode::Terminals;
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
                self.center_mode = WorkspaceCenterMode::Terminals;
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
                            this.center_mode = WorkspaceCenterMode::Terminals;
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

    fn execute_palette_action(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.command_palette_open = false;
        match action {
            PaletteAction::ConnectHostTab(hid) => self.connect_host_in_new_tab(&hid, window, cx),
            PaletteAction::ConnectHostSplitH(hid) => {
                self.connect_host_in_split(&hid, true, window, cx)
            }
            PaletteAction::ConnectGroupGrid(fid) => {
                let ids = self.hosts.expand_host_ids(std::slice::from_ref(&fid));
                self.connect_hosts_in_grid(&ids, window, cx);
            }
            PaletteAction::RunSnippetActive(sid) => {
                self.run_snippet_to_scope(&sid, SnippetTargetScope::ActivePane, window, cx)
            }
            PaletteAction::RunSnippetAllSsh(sid) => {
                self.run_snippet_to_scope(&sid, SnippetTargetScope::AllConnectedSsh, window, cx)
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
            PaletteAction::OpenSettings => {
                let ws = cx.entity();
                let paths = self.paths.clone();
                window.defer(cx, move |window, cx| open_settings_modal(ws, paths, window, cx));
            }
        }
        cx.notify();
    }

    #[inline(never)]
    fn render_command_palette_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.command_palette_open {
            return None;
        }
        let mut groups: Vec<(String, Vec<(CommandItem, PaletteAction)>)> = Vec::new();

        // 1. Recent SSH Hosts
        let mut recent_items = Vec::new();
        for rid in self.recent_host_ids.iter().take(5) {
            if let Some(node) = self.hosts.get(rid)
                && let Some(cfg) = node.as_host()
            {
                let endpoint = cfg.effective_endpoint_label(&self.keychain);
                recent_items.push((
                    CommandItem::new()
                        .icon(LucideIcon::Server)
                        .label(format!("{}  ·  {endpoint}", node.name))
                        .keywords([node.name.clone(), cfg.host.clone(), endpoint]),
                    PaletteAction::ConnectHostTab(node.id.clone()),
                ));
            }
        }
        if !recent_items.is_empty() {
            groups.push(("最近连接主机".to_string(), recent_items));
        }

        // 2. All Hosts + Folder Grid Actions
        let mut host_items = Vec::new();
        for (fid, fpath) in self.hosts.folders() {
            let count = self.hosts.expand_host_ids(std::slice::from_ref(&fid)).len();
            if count >= 2 {
                host_items.push((
                    CommandItem::new()
                        .icon(LucideIcon::LayoutGrid)
                        .label(format!("分屏网格打开整组：{fpath} ({count} 台)"))
                        .keywords([fpath, "grid".into(), "分屏".into()]),
                    PaletteAction::ConnectGroupGrid(fid),
                ));
            }
        }
        for node in self.hosts.hosts() {
            if let Some(cfg) = node.as_host() {
                let endpoint = cfg.effective_endpoint_label(&self.keychain);
                host_items.push((
                    CommandItem::new()
                        .icon(LucideIcon::Terminal)
                        .label(format!("连接 {}  ·  {endpoint}", node.name))
                        .keywords([
                            node.name.clone(),
                            cfg.host.clone(),
                            cfg.environment_tag.clone(),
                            cfg.remark.clone(),
                        ]),
                    PaletteAction::ConnectHostTab(node.id.clone()),
                ));
                if !self.tabs.is_empty() {
                    host_items.push((
                        CommandItem::new()
                            .icon(LucideIcon::Columns2)
                            .label(format!("分屏连接 {}  ·  {endpoint}", node.name))
                            .keywords([node.name.clone(), "split".into(), "分屏".into()]),
                        PaletteAction::ConnectHostSplitH(node.id.clone()),
                    ));
                }
            }
        }
        if !host_items.is_empty() {
            groups.push(("SSH 主机与分组编排".to_string(), host_items));
        }

        // 3. Snippets
        let all_ssh_cnt = self.connected_ssh_sessions_all(cx).len();
        let mut snip_items = Vec::new();
        for snip in &self.snippets {
            if !self.tabs.is_empty() {
                snip_items.push((
                    CommandItem::new()
                        .icon(LucideIcon::Send)
                        .label(format!("发送片段：{}", snip.title))
                        .keywords([snip.title.clone(), snip.group.clone(), snip.command.clone()]),
                    PaletteAction::RunSnippetActive(snip.id.clone()),
                ));
            }
            if all_ssh_cnt > 0 {
                snip_items.push((
                    CommandItem::new()
                        .icon(LucideIcon::Radio)
                        .label(format!("广播片段到全部 SSH ({all_ssh_cnt} 台)：{}", snip.title))
                        .keywords([snip.title.clone(), "broadcast".into(), "广播".into()]),
                    PaletteAction::RunSnippetAllSsh(snip.id.clone()),
                ));
            }
        }
        if !snip_items.is_empty() {
            groups.push(("命令片段".to_string(), snip_items));
        }

        // 4. Workspace & Key Studio Commands
        let bcast_active = self.broadcast_targets.is_some();
        let ws_cmds = vec![
            (
                CommandItem::new()
                    .icon(LucideIcon::SquareTerminal)
                    .label("新建本地终端标签页"),
                PaletteAction::NewLocalTab,
            ),
            (
                CommandItem::new()
                    .icon(LucideIcon::Plus)
                    .label("新建 SSH 主机连接…"),
                PaletteAction::NewSshHost,
            ),
            (
                CommandItem::new()
                    .icon(LucideIcon::Sparkles)
                    .label("生成新 SSH 密钥对 (Ed25519 / ECDSA / RSA)…"),
                PaletteAction::GenerateSshKey,
            ),
            (
                CommandItem::new()
                    .icon(LucideIcon::Code)
                    .label("新建命令片段…"),
                PaletteAction::NewSnippet,
            ),
            (
                CommandItem::new()
                    .icon(LucideIcon::Radio)
                    .label(if bcast_active {
                        "停止实时多机键盘广播".to_string()
                    } else {
                        format!("开启全部 SSH 实时键盘广播 ({all_ssh_cnt} 台)")
                    }),
                PaletteAction::ToggleLiveBroadcastAllSsh,
            ),
            (
                CommandItem::new()
                    .icon(LucideIcon::Check)
                    .label("自定义选择实时键盘广播目标会话…"),
                PaletteAction::ChooseLiveBroadcastSessions,
            ),
            (
                CommandItem::new()
                    .icon(LucideIcon::House)
                    .label("打开资产库 · 主机"),
                PaletteAction::OpenVault(VaultSection::Hosts),
            ),
            (
                CommandItem::new()
                    .icon(LucideIcon::KeyRound)
                    .label("打开资产库 · 身份与密钥"),
                PaletteAction::OpenVault(VaultSection::Identities),
            ),
            (
                CommandItem::new()
                    .icon(LucideIcon::PanelRightOpen)
                    .label("切换右侧 SFTP 文件管理器"),
                PaletteAction::ToggleSftpPanel,
            ),
            (
                CommandItem::new()
                    .icon(LucideIcon::PanelLeftOpen)
                    .label("切换左侧紧凑资产栏"),
                PaletteAction::ToggleLeftSidebar,
            ),
            (
                CommandItem::new()
                    .icon(LucideIcon::SlidersHorizontal)
                    .label("打开偏好设置…"),
                PaletteAction::OpenSettings,
            ),
        ];
        groups.push(("工作区与密钥工具".to_string(), ws_cmds));

        let mut action_matrix: Vec<Vec<PaletteAction>> = Vec::with_capacity(groups.len());
        let mut cmd = Command::new(&self.command_palette_state)
            .placeholder("输入主机名、IP、片段名或操作（回车立即执行，Esc 关闭）...")
            .highlight_matches(true)
            .max_h(px(360.0));

        for (heading, entries) in groups {
            let mut grp = CommandGroup::new().label(heading);
            let mut acts = Vec::with_capacity(entries.len());
            for (item, act) in entries {
                grp = grp.item(item);
                acts.push(act);
            }
            cmd = cmd.group(grp);
            action_matrix.push(acts);
        }

        let ws_confirm = cx.entity();
        let ws_cancel = cx.entity();
        let ws_backdrop = cx.entity();

        cmd = cmd
            .on_confirm(move |ix: IndexPath, window, cx| {
                if let Some(action) = action_matrix
                    .get(ix.section)
                    .and_then(|sec| sec.get(ix.row))
                    .cloned()
                {
                    ws_confirm.update(cx, |ws, cx| ws.execute_palette_action(action, window, cx));
                }
            })
            .on_cancel(move |window, cx| {
                ws_cancel.update(cx, |ws, cx| ws.close_command_palette(window, cx));
            });

        Some(
            div()
                .id("mica-command-palette-backdrop")
                .absolute()
                .occlude()
                .inset_0()
                .bg(cx.theme().overlay)
                .flex()
                .justify_center()
                .items_start()
                .pt(px(68.0))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    ws_backdrop.update(cx, |ws, cx| ws.close_command_palette(window, cx));
                })
                .child(
                    div()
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
        if self.command_palette_open {
            if matched == Some(ShortcutAction::OpenCommandPalette) {
                cx.stop_propagation();
                self.close_command_palette(window, cx);
            }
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
            .on_mouse_down(MouseButton::Left, |_, window, _| {
                window.prevent_default();
            })
            .on_click(move |_, window, cx| {
                ws_sel.update(cx, |ws, cx| ws.select_tab(&tid, window, cx));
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
            .h(px(28.0))
            .px_2p5()
            .icon(LucideIcon::Code)
            .label("片段")
            .tooltip("快捷命令片段与多机广播（零尺寸重排）");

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
    fn render_titlebar_element(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let ws_ent = cx.entity().clone();
        let ws_sidebar = ws_ent.clone();
        let ws_vault = ws_ent.clone();
        let ws_new_local = ws_ent.clone();
        let ws_quick_palette = ws_ent.clone();
        let ws_menu_local = ws_ent.clone();
        let ws_menu_ssh = ws_ent.clone();
        let ws_menu_vault = ws_ent.clone();
        let ws_stop_bcast = ws_ent.clone();
        let ws_sftp = ws_ent.clone();
        let ws_theme = ws_ent.clone();
        let ws_settings = ws_ent.clone();

        let show_sidebar = self.settings.show_left_sidebar;
        let in_vault = matches!(self.center_mode, WorkspaceCenterMode::Vault(_));
        let show_sftp = self.settings.show_sftp_panel;
        let dark_mode = self.settings.dark_mode;
        let broadcast_count = self.broadcast_targets.as_ref().map(|v| v.len());
        let theme_pack = ThemeRegistry::global().current();
        let alt_theme_name = if dark_mode {
            theme_pack.resolve(&self.settings.light_theme, false).name
        } else {
            theme_pack.resolve(&self.settings.dark_theme, true).name
        };
        let transfers = self.sftp_panel.read(cx).active_transfer_count();
        let shortcut_tooltip =
            |label: &str, action| tooltip(label, self.settings.shortcuts.get(action).as_ref());
        let app_paths = self.paths.clone();
        let paths_for_logs = self.paths.clone();
        let snippets_popover = self.render_toolbar_snippets_popover(cx);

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
            div().flex_1().min_w(px(32.0)).h_full(),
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
                            .flex_shrink_0()
                            .gap_1()
                            .items_center()
                            .on_mouse_down(MouseButton::Left, |_, window, _| {
                                window.prevent_default();
                            })
                            .child(
                                icon_button("open-vault-hub-btn")
                                    .w_auto()
                                    .px_2p5()
                                    .selected(in_vault)
                                    .icon(LucideIcon::House)
                                    .label("资产库")
                                    .tooltip("打开全宽主机、片段与密钥资产库（后台保留所有终端连接）")
                                    .on_click(move |_, window, cx| {
                                        ws_vault
                                            .update(cx, |ws, cx| ws.toggle_vault_hub(window, cx));
                                    }),
                            )
                            .child(
                                icon_button("toggle-left-sidebar")
                                    .selected(show_sidebar)
                                    .icon(if show_sidebar {
                                        LucideIcon::PanelLeftClose
                                    } else {
                                        LucideIcon::PanelLeftOpen
                                    })
                                    .tooltip(shortcut_tooltip(
                                        if show_sidebar {
                                            "隐藏紧凑侧栏"
                                        } else {
                                            "展开紧凑侧栏（可选）"
                                        },
                                        ShortcutAction::ToggleLeftSidebar,
                                    ))
                                    .on_click(move |_, window, cx| {
                                        ws_sidebar.update(cx, |ws, cx| {
                                            ws.toggle_left_sidebar(window, cx)
                                        });
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(1.0))
                            .h(px(14.0))
                            .bg(cx.theme().border),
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
                    .child(
                        // Keep `new-local-tab-btn` immediately adjacent to `#workspace-tab-strip` (+20px invariant)
                        h_flex()
                            .flex_shrink_0()
                            .gap_0p5()
                            .items_center()
                            .on_mouse_down(MouseButton::Left, |_, window, _| {
                                window.prevent_default();
                            })
                            .child(
                                icon_button("new-local-tab-btn")
                                    .icon(LucideIcon::Plus)
                                    .tooltip(shortcut_tooltip(
                                        ShortcutAction::NewLocalTab.label(),
                                        ShortcutAction::NewLocalTab,
                                    ))
                                    .on_click(move |_, window, cx| {
                                        ws_new_local.update(cx, |ws, cx| {
                                            ws.open_local_shell_tab(window, cx)
                                        });
                                    }),
                            )
                            .child(
                                icon_button("open-quick-connect-btn")
                                    .w_auto()
                                    .px_2()
                                    .icon(LucideIcon::Command)
                                    .label("连接…")
                                    .tooltip(shortcut_tooltip(
                                        ShortcutAction::OpenCommandPalette.label(),
                                        ShortcutAction::OpenCommandPalette,
                                    ))
                                    .on_click(move |_, window, cx| {
                                        ws_quick_palette.update(cx, |ws, cx| {
                                            ws.toggle_command_palette(window, cx)
                                        });
                                    }),
                            )
                            .child(
                                icon_button("new-session-more-menu")
                                    .size(px(24.0))
                                    .icon(LucideIcon::ChevronDown)
                                    .tooltip("更多新建选项")
                                    .dropdown_menu(move |menu, _, _| {
                                        let wl = ws_menu_local.clone();
                                        let ws = ws_menu_ssh.clone();
                                        let wv = ws_menu_vault.clone();
                                        menu.item(
                                            PopupMenuItem::new("新建本地终端")
                                                .icon(LucideIcon::Terminal)
                                                .on_click(move |_, window, cx| {
                                                    wl.update(cx, |w, cx| {
                                                        w.open_local_shell_tab(window, cx)
                                                    });
                                                }),
                                        )
                                        .item(
                                            PopupMenuItem::new("新建 SSH 主机…")
                                                .icon(LucideIcon::Server)
                                                .on_click(move |_, window, cx| {
                                                    ws.update(cx, |w, cx| {
                                                        w.open_host_dialog(None, None, window, cx)
                                                    });
                                                }),
                                        )
                                        .separator()
                                        .item(
                                            PopupMenuItem::new("生成新 SSH 密钥对…")
                                                .icon(LucideIcon::Sparkles)
                                                .on_click(move |_, window, cx| {
                                                    wv.update(cx, |w, cx| {
                                                        w.open_generate_ssh_key_dialog(window, cx)
                                                    });
                                                }),
                                        )
                                    }),
                            ),
                    )
                    .child(drag_space),
            )
            .child(
                h_flex()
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
                            .on_click(move |_, window, cx| {
                                ws_stop_bcast.update(cx, |ws, cx| ws.stop_broadcast(window, cx));
                            })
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
                    .child(snippets_popover)
                    .child(
                        icon_button("toggle-sftp-panel")
                            .w_auto()
                            .px_2p5()
                            .selected(show_sftp)
                            .icon(if show_sftp {
                                LucideIcon::PanelRightClose
                            } else {
                                LucideIcon::PanelRightOpen
                            })
                            .label(if transfers > 0 {
                                format!("SFTP · {transfers}")
                            } else {
                                "SFTP".into()
                            })
                            .tooltip(shortcut_tooltip(
                                "切换右侧 SFTP 文件管理器",
                                ShortcutAction::ToggleSftpPanel,
                            ))
                            .on_click(move |_, window, cx| {
                                ws_sftp.update(cx, |ws, cx| ws.toggle_sftp_panel(window, cx));
                            }),
                    )
                    .child(
                        icon_button("quick-theme-toggle-btn")
                            .icon(if dark_mode {
                                LucideIcon::Sun
                            } else {
                                LucideIcon::Moon
                            })
                            .tooltip(if dark_mode {
                                format!("切换为浅色模式 ({alt_theme_name})")
                            } else {
                                format!("切换为深色模式 ({alt_theme_name})")
                            })
                            .on_click(move |_, window, cx| {
                                ws_theme.update(cx, |ws, cx| {
                                    ws.set_dark_mode(!dark_mode, window, cx)
                                });
                            }),
                    )
                    .when(self.settings.debug_logging, |bar| {
                        bar.child(
                            icon_button("open-logs-btn")
                                .icon(LucideIcon::Terminal)
                                .accessibility_label("诊断日志")
                                .tooltip("查看运行与崩溃诊断日志")
                                .on_click(move |_, window, cx| {
                                    crate::ui::modals::open_logs_modal(
                                        paths_for_logs.clone(),
                                        window,
                                        cx,
                                    );
                                }),
                        )
                    })
                    .child(
                        icon_button("open-settings-btn")
                            .icon(LucideIcon::SlidersHorizontal)
                            .tooltip(shortcut_tooltip("偏好设置", ShortcutAction::OpenSettings))
                            .on_click(move |_, window, cx| {
                                open_settings_modal(
                                    ws_settings.clone(),
                                    app_paths.clone(),
                                    window,
                                    cx,
                                );
                            }),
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
        let title_bar = self.render_titlebar_element(window, cx);
        let center_content = self.render_center_workspace(cx);
        let palette_overlay = self.render_command_palette_overlay(cx);

        let show_left = self.settings.show_left_sidebar;
        let show_right = self.settings.show_sftp_panel;

        let body = if !show_left && !show_right {
            div()
                .flex_1()
                .min_h_0()
                .child(center_content)
                .into_any_element()
        } else {
            let layout_key = match (show_left, show_right) {
                (true, true) => "main-layout-lcr",
                (true, false) => "main-layout-lc",
                (false, true) => "main-layout-cr",
                (false, false) => "main-layout-c",
            };
            let mut group = with_gap_handle(h_resizable(layout_key));

            if show_left {
                let has_active = self.active_tab().is_some();
                let tab_ssh = self
                    .active_tab()
                    .map(|t| Self::connected_ssh_sessions_in_tab(t, cx).len())
                    .unwrap_or(0);
                let all_ssh = self.connected_ssh_sessions_all(cx).len();
                let sidebar = LeftSidebar::new(
                    cx.entity().clone(),
                    self.sidebar_section,
                    self.sidebar_search_input.clone(),
                    self.hosts
                        .flatten_visible_with_keychain(&self.sidebar_query, &self.keychain),
                    self.filtered_snippets(),
                    self.filtered_keychain(),
                    self.selected_sidebar_id.clone(),
                    has_active,
                    tab_ssh,
                    all_ssh,
                );
                group = group.child(
                    resizable_panel()
                        .size(px(252.0))
                        .size_range(px(200.0)..px(400.0))
                        .child(div().size_full().pr(px(SPLIT_HALF_GAP)).child(sidebar)),
                );
            }

            let center_pad_l = if show_left { px(SPLIT_HALF_GAP) } else { px(0.0) };
            let center_pad_r = if show_right { px(SPLIT_HALF_GAP) } else { px(0.0) };
            group = group.child(
                resizable_panel().child(
                    div()
                        .size_full()
                        .pl(center_pad_l)
                        .pr(center_pad_r)
                        .child(center_content),
                ),
            );

            if show_right {
                group = group.child(
                    resizable_panel()
                        .size(px(344.0))
                        .size_range(px(260.0)..px(560.0))
                        .child(
                            div()
                                .size_full()
                                .pl(px(SPLIT_HALF_GAP))
                                .child(self.sftp_panel.clone()),
                        ),
                );
            }

            div().flex_1().min_h_0().child(group).into_any_element()
        };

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
                    .track_focus(&self.focus_handle)
                    .flex_1()
                    .min_h_0()
                    .mx(px(6.0))
                    .mb(px(6.0))
                    .bg(cx.theme().title_bar)
                    .child(body),
            )
            .children(palette_overlay)
    }
}
