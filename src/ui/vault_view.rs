//! Full-width Rex × macOS Sequoia × Termius Asset Vault Hub (`VaultView`).
//!
//! Replaces the legacy static welcome screen with an interactive, zero-clutter workspace hub
//! organizing **SSH Hosts** (multi-select, group batch connect, 2D split-grid launch),
//! **Command Snippets** (indentation-preserving preview & multi-target broadcast dispatch),
//! and **Identities & SSH Keys** (Master-Detail inspector, SHA256 fingerprint, `.pub` copy/export,
//! built-in SSH key generation, and one-click `ssh-copy-id` public key deployment).

use std::{collections::BTreeMap, rc::Rc};

use gpui_kit::base::ElementExt as _;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, ClipboardItem, Div, Entity, FontWeight, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, RenderOnce, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};

use crate::domain::{
    HostNode, HostTree, KeychainEntry, KeychainKind, SnippetItem, SshAuthConfig, SshProxyConfig,
};
use crate::ui::selection::{ListSelection, MarqueeModifierMode};
use crate::ui::theme::{
    macos_env_badge_colors, macos_inset_group, macos_segmented_track, macos_squircle_badge,
};
use crate::ui::workspace::{MicaWorkspace, SyncUiStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VaultSection {
    #[default]
    Hosts,
    Snippets,
    Identities,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HostVaultLayout {
    #[default]
    Grid,
    Table,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnippetTargetScope {
    ActivePane,
    ActiveTabSshPanes,
    AllConnectedSsh,
    ChooseSessions,
}

#[derive(Clone)]
pub struct HostGroupBucket {
    pub folder_id: Option<String>,
    pub title: String,
    pub hosts: Vec<HostNode>,
}

#[derive(IntoElement)]
pub struct VaultView {
    workspace: Entity<MicaWorkspace>,
    section: VaultSection,
    host_layout: HostVaultLayout,
    search_input: Entity<InputState>,
    query: String,
    hosts_tree: HostTree,
    recent_host_ids: Vec<String>,
    snippets: Vec<SnippetItem>,
    keychain: Vec<KeychainEntry>,
    host_selection: ListSelection,
    selected_identity_id: Option<String>,
    has_active_session: bool,
    active_tab_ssh_count: usize,
    all_connected_ssh_count: usize,
}

impl VaultView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        workspace: Entity<MicaWorkspace>,
        section: VaultSection,
        host_layout: HostVaultLayout,
        search_input: Entity<InputState>,
        query: String,
        hosts_tree: HostTree,
        recent_host_ids: Vec<String>,
        snippets: Vec<SnippetItem>,
        keychain: Vec<KeychainEntry>,
        host_selection: ListSelection,
        selected_identity_id: Option<String>,
        has_active_session: bool,
        active_tab_ssh_count: usize,
        all_connected_ssh_count: usize,
    ) -> Self {
        Self {
            workspace,
            section,
            host_layout,
            search_input,
            query,
            hosts_tree,
            recent_host_ids,
            snippets,
            keychain,
            host_selection,
            selected_identity_id,
            has_active_session,
            active_tab_ssh_count,
            all_connected_ssh_count,
        }
    }
}

fn collect_grouped_hosts(
    tree: &HostTree,
    keychain: &[KeychainEntry],
    query: &str,
) -> (Vec<HostGroupBucket>, Vec<String>) {
    let q = query.trim().to_lowercase();
    let matches_host = |node: &HostNode| -> bool {
        if q.is_empty() {
            return true;
        }
        if node.name.to_lowercase().contains(&q) {
            return true;
        }
        if let Some(cfg) = node.as_host() {
            let eff_user = cfg.effective_user(keychain).to_lowercase();
            cfg.host.to_lowercase().contains(&q)
                || eff_user.contains(&q)
                || cfg.environment_tag.to_lowercase().contains(&q)
                || cfg.remark.to_lowercase().contains(&q)
        } else {
            false
        }
    };

    let mut buckets = Vec::new();
    let mut ordered_ids = Vec::new();

    // 1. Root-level ungrouped hosts
    let root_hosts: Vec<HostNode> = tree
        .children_of(None)
        .into_iter()
        .filter(|n| !n.is_folder() && matches_host(n))
        .cloned()
        .collect();
    if !root_hosts.is_empty() {
        for h in &root_hosts {
            ordered_ids.push(h.id.clone());
        }
        buckets.push(HostGroupBucket {
            folder_id: None,
            title: "未分组主机".to_string(),
            hosts: root_hosts,
        });
    }

    // 2. Folder groups in tree order
    for (folder_id, folder_path) in tree.folders() {
        let folder_matches_q = !q.is_empty() && folder_path.to_lowercase().contains(&q);
        let direct_hosts: Vec<HostNode> = tree
            .children_of(Some(folder_id.as_str()))
            .into_iter()
            .filter(|n| !n.is_folder() && (folder_matches_q || matches_host(n)))
            .cloned()
            .collect();
        if !direct_hosts.is_empty() || q.is_empty() {
            for h in &direct_hosts {
                ordered_ids.push(h.id.clone());
            }
            buckets.push(HostGroupBucket {
                folder_id: Some(folder_id),
                title: folder_path,
                hosts: direct_hosts,
            });
        }
    }

    (buckets, ordered_ids)
}

fn auth_mode_label(auth: &SshAuthConfig, keychain: &[KeychainEntry]) -> String {
    match auth {
        SshAuthConfig::Password => "密码".to_string(),
        SshAuthConfig::PrivateKeyPath { .. } => "私钥文件".to_string(),
        SshAuthConfig::PrivateKeyInline => "内联密钥".to_string(),
        SshAuthConfig::Keychain { keychain_id } => keychain
            .iter()
            .find(|k| &k.id == keychain_id)
            .map(|k| k.name.clone())
            .unwrap_or_else(|| "凭据".to_string()),
    }
}

#[inline(never)]
fn render_vault_segment(
    id: &'static str,
    icon: LucideIcon,
    label: &'static str,
    count: usize,
    active: bool,
    target: VaultSection,
    workspace: Entity<MicaWorkspace>,
    cx: &App,
) -> AnyElement {
    h_flex()
        .id(id)
        .h(px(28.0))
        .px_3()
        .gap_1p5()
        .items_center()
        .rounded(px(5.5))
        .cursor_pointer()
        .bg(if active {
            cx.theme().popover
        } else {
            cx.theme().transparent
        })
        .when(active, |el| el.shadow_2xs())
        .hover(|s| {
            if active {
                s
            } else {
                s.bg(cx.theme().list_hover)
            }
        })
        .on_click(move |_, _, cx| {
            workspace.update(cx, |ws, cx| ws.set_vault_section(target, cx));
        })
        .child(Icon::new(icon).xsmall().text_color(if active {
            cx.theme().foreground
        } else {
            cx.theme().muted_foreground
        }))
        .child(
            div()
                .text_xs()
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if active {
                    cx.theme().foreground
                } else {
                    cx.theme().muted_foreground
                })
                .child(format!("{label} ({count})")),
        )
        .into_any_element()
}

#[inline(never)]
fn render_host_context_menu(
    menu: gpui_kit::component::menu::PopupMenu,
    workspace: Entity<MicaWorkspace>,
    host_id: String,
    selected_ids: Vec<String>,
) -> gpui_kit::component::menu::PopupMenu {
    if selected_ids.len() > 1 {
        let count = selected_ids.len();
        let ws_tabs = workspace.clone();
        let ids_tabs = selected_ids.clone();
        let ws_grid = workspace.clone();
        let ids_grid = selected_ids.clone();
        let ws_deploy = workspace.clone();
        let ids_deploy = selected_ids.clone();
        let ws_del = workspace;
        let ids_del = selected_ids;

        return menu
            .item(
                PopupMenuItem::new(format!("在多个新标签中打开 ({count} 台)"))
                    .icon(LucideIcon::Layers)
                    .on_click(move |_, window, cx| {
                        ws_tabs.update(cx, |ws, cx| {
                            ws.connect_hosts_in_tabs(&ids_tabs, window, cx)
                        });
                    }),
            )
            .item(
                PopupMenuItem::new(format!("在分屏网格中同时打开 ({count} 台)"))
                    .icon(LucideIcon::LayoutGrid)
                    .on_click(move |_, window, cx| {
                        ws_grid.update(cx, |ws, cx| {
                            ws.connect_hosts_in_grid(&ids_grid, window, cx)
                        });
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new("部署 SSH 公钥到所选主机…")
                    .icon(LucideIcon::KeyRound)
                    .on_click(move |_, window, cx| {
                        ws_deploy.update(cx, |ws, cx| {
                            ws.open_deploy_public_key_dialog(None, ids_deploy.clone(), window, cx)
                        });
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new(format!("批量删除所选主机 ({count} 台)…"))
                    .icon(LucideIcon::Trash)
                    .on_click(move |_, window, cx| {
                        ws_del.update(cx, |ws, cx| {
                            ws.confirm_delete_multiple_hosts(ids_del.clone(), window, cx)
                        });
                    }),
            );
    }

    let ws_conn = workspace.clone();
    let id1 = host_id.clone();
    let ws_sh = workspace.clone();
    let id2 = host_id.clone();
    let ws_sv = workspace.clone();
    let id3 = host_id.clone();
    let ws_dep = workspace.clone();
    let id4 = host_id.clone();
    let ws_edit = workspace.clone();
    let id5 = host_id.clone();
    let ws_clone = workspace.clone();
    let id6 = host_id.clone();
    let ws_del = workspace;
    let id7 = host_id;

    menu.item(
        PopupMenuItem::new("在新标签中连接")
            .icon(LucideIcon::Terminal)
            .on_click(move |_, window, cx| {
                ws_conn.update(cx, |ws, cx| ws.connect_host_in_new_tab(&id1, window, cx));
            }),
    )
    .item(
        PopupMenuItem::new("在当前标签水平分屏连接")
            .icon(LucideIcon::Columns2)
            .on_click(move |_, window, cx| {
                ws_sh.update(cx, |ws, cx| ws.connect_host_in_split(&id2, true, window, cx));
            }),
    )
    .item(
        PopupMenuItem::new("在当前标签垂直分屏连接")
            .icon(LucideIcon::Rows2)
            .on_click(move |_, window, cx| {
                ws_sv.update(cx, |ws, cx| ws.connect_host_in_split(&id3, false, window, cx));
            }),
    )
    .separator()
    .item(
        PopupMenuItem::new("部署 SSH 公钥到此主机…")
            .icon(LucideIcon::KeyRound)
            .on_click(move |_, window, cx| {
                ws_dep.update(cx, |ws, cx| {
                    ws.open_deploy_public_key_dialog(None, vec![id4.clone()], window, cx)
                });
            }),
    )
    .separator()
    .item(
        PopupMenuItem::new("编辑主机…")
            .icon(LucideIcon::Pencil)
            .on_click(move |_, window, cx| {
                ws_edit.update(cx, |ws, cx| {
                    ws.open_host_dialog(Some(id5.clone()), None, window, cx)
                });
            }),
    )
    .item(
        PopupMenuItem::new("克隆主机")
            .icon(LucideIcon::Copy)
            .on_click(move |_, _, cx| {
                ws_clone.update(cx, |ws, cx| ws.clone_host(&id6, cx));
            }),
    )
    .separator()
    .item(
        PopupMenuItem::new("删除主机…")
            .icon(LucideIcon::Trash)
            .on_click(move |_, window, cx| {
                ws_del.update(cx, |ws, cx| ws.confirm_delete_host_node(&id7, window, cx));
            }),
    )
}

fn host_quick_actions(
    workspace: &Entity<MicaWorkspace>,
    host_id: &str,
    id_prefix: &str,
    selected: bool,
    cx: &App,
) -> impl IntoElement + use<> {
    let ws_connect = workspace.clone();
    let ws_split = workspace.clone();
    let connect_id = host_id.to_owned();
    let split_id = host_id.to_owned();
    let connect_button_id = SharedString::from(format!("{id_prefix}-conn-{host_id}"));
    let split_button_id = SharedString::from(format!("{id_prefix}-split-{host_id}"));
    let buttons = h_flex()
        .gap_0p5()
        .invisible()
        .group_hover("vault-host", |s| s.visible())
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            Button::new(connect_button_id)
                .ghost()
                .compact()
                .xsmall()
                .tab_stop(false)
                .icon(LucideIcon::Terminal)
                .tooltip("在新标签中连接")
                .accessibility_label("连接")
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    ws_connect.update(cx, |ws, cx| {
                        ws.connect_host_in_new_tab(&connect_id, window, cx);
                    });
                }),
        )
        .child(
            Button::new(split_button_id)
                .ghost()
                .compact()
                .xsmall()
                .tab_stop(false)
                .icon(LucideIcon::Columns2)
                .tooltip("水平分屏连接")
                .accessibility_label("水平分屏")
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    ws_split.update(cx, |ws, cx| {
                        ws.connect_host_in_split(&split_id, true, window, cx);
                    });
                }),
        );
    h_flex()
        .flex_shrink_0()
        .gap_1()
        .children(selected.then(|| {
            div()
                .size(px(16.0))
                .rounded_full()
                .bg(cx.theme().primary)
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Icon::new(LucideIcon::Check)
                        .size(px(11.0))
                        .text_color(cx.theme().primary_foreground),
                )
        }))
        .child(buttons)
}

fn host_item(
    item: Stateful<Div>,
    workspace: Entity<MicaWorkspace>,
    id: String,
    order: Rc<[String]>,
    cx: &App,
) -> AnyElement {
    let click_ws = workspace.clone();
    let right_ws = workspace.clone();
    let click_id = id.clone();
    let right_id = id.clone();
    let click_order = order.clone();
    item.group("vault-host")
        .on_prepaint(workspace.read(cx).vault_marquee.item_prepaint(id.clone()))
        .on_mouse_down(MouseButton::Right, move |_, _, cx| {
            right_ws.update(cx, |ws, cx| {
                ws.vault_host_selection.prepare_context_menu(&right_id);
                cx.notify();
            });
        })
        .on_click(move |ev, window, cx| {
            click_ws.update(cx, |ws, cx| {
                if ws.vault_marquee.consume_post_drag_click() {
                    cx.stop_propagation();
                    return;
                }
                cx.stop_propagation();
                if ev.click_count() >= 2 {
                    ws.vault_host_selection.select_only(click_id.clone());
                    ws.connect_host_in_new_tab(&click_id, window, cx);
                } else {
                    match MarqueeModifierMode::from(ev.modifiers()) {
                        MarqueeModifierMode::Additive => ws
                            .vault_host_selection
                            .select_range(&click_order, &click_id),
                        MarqueeModifierMode::ToggleInvert => {
                            ws.vault_host_selection.toggle(click_id.clone())
                        }
                        MarqueeModifierMode::Replace => {
                            ws.vault_host_selection.select_only(click_id.clone())
                        }
                    }
                    cx.notify();
                }
            });
        })
        .context_menu(move |menu, _, cx| {
            let selected = workspace
                .read(cx)
                .vault_host_selection
                .ordered_selected(&order);
            render_host_context_menu(menu, workspace.clone(), id.clone(), selected)
        })
        .into_any_element()
}

#[inline(never)]
fn render_host_grid_card(
    workspace: Entity<MicaWorkspace>,
    node: HostNode,
    keychain: &[KeychainEntry],
    ordered_ids: Rc<[String]>,
    is_selected: bool,
    cx: &App,
) -> AnyElement {
    let Some(cfg) = node.as_host() else {
        return div().into_any_element();
    };
    let host_id = node.id.clone();
    let endpoint = cfg.effective_endpoint_label(keychain);
    let auth_badge = auth_mode_label(&cfg.auth, keychain);
    let has_jump = matches!(cfg.proxy, SshProxyConfig::JumpHost { .. });
    let remark = cfg.remark.clone();

    let env_pill = (!cfg.environment_tag.is_empty()).then(|| {
        let (bg, fg) = macos_env_badge_colors(&cfg.environment_tag, cx);
        div()
            .flex_shrink_0()
            .px_1p5()
            .py_0p5()
            .rounded(px(4.5))
            .bg(bg)
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .child(cfg.environment_tag.clone())
    });

    let actions = host_quick_actions(&workspace, &host_id, "vault-card", is_selected, cx);
    let item = v_flex()
        .id(SharedString::from(format!("vault-host-card-{host_id}")))
        .w(px(320.0))
        .flex_1()
        .min_w(px(290.0))
        .max_w(px(480.0))
        .p_3p5()
        .gap_2()
        .rounded(px(10.0))
        .border_1()
        .border_color(if is_selected {
            cx.theme().primary
        } else {
            cx.theme().border
        })
        .bg(if is_selected {
            cx.theme().list_active
        } else {
            cx.theme().popover
        })
        .cursor_pointer()
        .hover(|s| {
            if is_selected {
                s
            } else {
                s.bg(cx.theme().list_hover)
            }
        })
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
                                .flex_shrink_0()
                                .size(px(28.0))
                                .rounded(px(7.0))
                                .bg(cx.theme().secondary)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Icon::new(LucideIcon::Server)
                                        .small()
                                        .text_color(cx.theme().foreground.opacity(0.8)),
                                ),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(cx.theme().foreground)
                                .child(node.name),
                        )
                        .children(env_pill),
                )
                .child(actions),
        )
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(endpoint),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_1()
                        .items_center()
                        .children(has_jump.then(|| {
                            div()
                                .px_1p5()
                                .rounded(px(4.0))
                                .bg(cx.theme().secondary)
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("跳板")
                        }))
                        .child(
                            div()
                                .max_w(px(108.0))
                                .truncate()
                                .px_1p5()
                                .rounded(px(4.0))
                                .bg(cx.theme().secondary)
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(auth_badge),
                        ),
                ),
        )
        .children((!remark.is_empty()).then(|| {
            div()
                .truncate()
                .text_xs()
                .text_color(cx.theme().muted_foreground.opacity(0.8))
                .child(remark)
        }));
    host_item(item, workspace, host_id, ordered_ids, cx)
}

#[inline(never)]
fn render_host_table_row(
    workspace: Entity<MicaWorkspace>,
    node: HostNode,
    keychain: &[KeychainEntry],
    ordered_ids: Rc<[String]>,
    is_selected: bool,
    show_divider: bool,
    cx: &App,
) -> AnyElement {
    let Some(cfg) = node.as_host() else {
        return div().into_any_element();
    };
    let host_id = node.id.clone();
    let endpoint = cfg.effective_endpoint_label(keychain);
    let auth_badge = auth_mode_label(&cfg.auth, keychain);

    let env_pill = (!cfg.environment_tag.is_empty()).then(|| {
        let (bg, fg) = macos_env_badge_colors(&cfg.environment_tag, cx);
        div()
            .flex_shrink_0()
            .px_1p5()
            .py_0p5()
            .rounded(px(4.5))
            .bg(bg)
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .child(cfg.environment_tag.clone())
    });

    let actions = host_quick_actions(&workspace, &host_id, "vault-row", is_selected, cx);
    let item = h_flex()
        .id(SharedString::from(format!("vault-host-row-{host_id}")))
        .px_3p5()
        .py_2p5()
        .gap_3()
        .items_center()
        .justify_between()
        .when(show_divider, |el| {
            el.border_t_1().border_color(cx.theme().border)
        })
        .bg(if is_selected {
            cx.theme().list_active
        } else {
            cx.theme().popover
        })
        .cursor_pointer()
        .hover(|s| {
            if is_selected {
                s
            } else {
                s.bg(cx.theme().list_hover)
            }
        })
        .child(
            h_flex()
                .min_w_0()
                .flex_1()
                .gap_3()
                .items_center()
                .child(
                    Icon::new(LucideIcon::Server)
                        .small()
                        .text_color(cx.theme().muted_foreground),
                )
                .child(
                    div()
                        .w(px(196.0))
                        .truncate()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(cx.theme().foreground)
                        .child(node.name),
                )
                .children(env_pill)
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(endpoint),
                )
                .child(
                    div()
                        .max_w(px(136.0))
                        .truncate()
                        .px_2()
                        .py_0p5()
                        .rounded(px(4.5))
                        .bg(cx.theme().secondary)
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(auth_badge),
                ),
        )
        .child(actions);
    host_item(item, workspace, host_id, ordered_ids, cx)
}

#[inline(never)]
fn render_hosts_section(
    workspace: Entity<MicaWorkspace>,
    layout: HostVaultLayout,
    query: &str,
    tree: &HostTree,
    buckets: Vec<HostGroupBucket>,
    ordered_ids: Rc<[String]>,
    recent_ids: &[String],
    keychain: &[KeychainEntry],
    selection: &ListSelection,
    cx: &App,
) -> AnyElement {
    let total_hosts = tree.hosts().len();
    if total_hosts == 0 && tree.folders().is_empty() {
        let ws_new = workspace.clone();
        let ws_local = workspace;
        return macos_inset_group(cx)
            .p_10()
            .gap_4()
            .items_center()
            .bg(cx.theme().popover)
            .child(macos_squircle_badge(
                LucideIcon::Server,
                cx.theme().muted_foreground,
                44.0,
                11.0,
            ))
            .child(
                v_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(cx.theme().foreground)
                            .child("尚无已保存的 SSH 服务器"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("添加服务器后可按分组批量打开多标签或 2D 分屏网格，并自动同步 SFTP 与身份凭据"),
                    ),
            )
            .child(
                h_flex()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .gap_2p5()
                    .child(
                        Button::new("vault-empty-local")
                            .secondary()
                            .small()
                            .border_1()
                            .icon(LucideIcon::Terminal)
                            .label("打开本地终端")
                            .on_click(move |_, window, cx| {
                                ws_local.update(cx, |ws, cx| ws.open_local_shell_tab(window, cx));
                            }),
                    )
                    .child(
                        Button::new("vault-empty-new-ssh")
                            .primary()
                            .small()
                            .icon(LucideIcon::Plus)
                            .label("新建第一台 SSH 主机")
                            .on_click(move |_, window, cx| {
                                ws_new.update(cx, |ws, cx| {
                                    ws.open_host_dialog(None, None, window, cx)
                                });
                            }),
                    ),
            )
            .into_any_element();
    }

    // Recent strip when query is empty
    let recent_strip = if query.trim().is_empty() {
        let recent_nodes: Vec<HostNode> = recent_ids
            .iter()
            .take(4)
            .filter_map(|id| tree.get(id).filter(|n| !n.is_folder()).cloned())
            .collect();
        (!recent_nodes.is_empty()).then(|| {
            v_flex()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(cx.theme().muted_foreground)
                        .child("最近连接"),
                )
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap_2p5()
                        .children(recent_nodes.into_iter().map(|node| {
                            let hid = node.id.clone();
                            let ws = workspace.clone();
                            let endpoint = node
                                .as_host()
                                .map(|c| c.effective_endpoint_label(keychain))
                                .unwrap_or_default();
                            h_flex()
                                .id(SharedString::from(format!("vault-recent-{hid}")))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .px_3()
                                .py_2()
                                .gap_2p5()
                                .items_center()
                                .rounded(px(8.0))
                                .border_1()
                                .border_color(cx.theme().border)
                                .bg(cx.theme().popover)
                                .cursor_pointer()
                                .hover(|s| s.bg(cx.theme().list_hover))
                                .on_click(move |_, window, cx| {
                                    ws.update(cx, |ws, cx| {
                                        ws.connect_host_in_new_tab(&hid, window, cx)
                                    });
                                })
                                .child(
                                    Icon::new(LucideIcon::Terminal)
                                        .xsmall()
                                        .text_color(cx.theme().primary),
                                )
                                .child(
                                    v_flex()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(cx.theme().foreground)
                                                .child(node.name),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_family(cx.theme().mono_font_family.clone())
                                                .text_color(cx.theme().muted_foreground)
                                                .child(endpoint),
                                        ),
                                )
                        })),
                )
                .into_any_element()
        })
    } else {
        None
    };

    if buckets.is_empty() {
        return v_flex()
            .py_12()
            .items_center()
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("没有匹配搜索条件的主机"),
            )
            .into_any_element();
    }

    let selected = selection.selected_set();
    let group_elements: Vec<AnyElement> = buckets
        .into_iter()
        .map(|bucket| {
            let group_host_ids: Vec<String> = if let Some(ref fid) = bucket.folder_id {
                tree.expand_host_ids(std::slice::from_ref(fid))
            } else {
                bucket.hosts.iter().map(|h| h.id.clone()).collect()
            };
            let group_total = group_host_ids.len();

            let header = {
                let ws_tabs = workspace.clone();
                let ids_tabs = group_host_ids.clone();
                let ws_grid = workspace.clone();
                let ids_grid = group_host_ids;
                let folder_opt = bucket.folder_id.clone();
                let ws_folder_menu = workspace.clone();

                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(if bucket.folder_id.is_some() {
                                    LucideIcon::Folder
                                } else {
                                    LucideIcon::Layers
                                })
                                .xsmall()
                                .text_color(cx.theme().muted_foreground),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(cx.theme().foreground)
                                    .child(if group_total == bucket.hosts.len() {
                                        format!("{} · {group_total} 台", bucket.title)
                                    } else {
                                        format!(
                                            "{} · 当前 {} 台 / 整组 {group_total} 台",
                                            bucket.title,
                                            bucket.hosts.len()
                                        )
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .gap_1()
                            .items_center()
                            .when(group_total >= 2, |bar| {
                                let key_suffix =
                                    folder_opt.clone().unwrap_or_else(|| "root".into());
                                bar.child(
                                    Button::new(SharedString::from(format!(
                                        "group-open-tabs-{key_suffix}"
                                    )))
                                    .tab_stop(false)
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .icon(LucideIcon::Layers)
                                    .label(format!("多标签打开整组 ({group_total} 台)"))
                                    .on_click(move |_, window, cx| {
                                        ws_tabs.update(cx, |ws, cx| {
                                            ws.connect_hosts_in_tabs(&ids_tabs, window, cx)
                                        });
                                    }),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "group-open-grid-{key_suffix}"
                                    )))
                                    .tab_stop(false)
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .icon(LucideIcon::LayoutGrid)
                                    .label(format!("分屏网格打开 ({group_total} 台)"))
                                    .on_click(move |_, window, cx| {
                                        ws_grid.update(cx, |ws, cx| {
                                            ws.connect_hosts_in_grid(&ids_grid, window, cx)
                                        });
                                    }),
                                )
                            })
                            .children(folder_opt.map(|fid| {
                                Button::new(SharedString::from(format!("group-more-{fid}")))
                                    .tab_stop(false)
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .icon(LucideIcon::Ellipsis)
                                    .dropdown_menu(move |menu, _, _| {
                                        let w_add = ws_folder_menu.clone();
                                        let f_add = fid.clone();
                                        let w_ren = ws_folder_menu.clone();
                                        let f_ren = fid.clone();
                                        let w_del = ws_folder_menu.clone();
                                        let f_del = fid.clone();
                                        menu.item(
                                            PopupMenuItem::new("在此分组新建主机…")
                                                .icon(LucideIcon::Plus)
                                                .on_click(move |_, window, cx| {
                                                    w_add.update(cx, |ws, cx| {
                                                        ws.open_host_dialog(
                                                            None,
                                                            Some(f_add.clone()),
                                                            window,
                                                            cx,
                                                        )
                                                    });
                                                }),
                                        )
                                        .item(
                                            PopupMenuItem::new("重命名分组…")
                                                .icon(LucideIcon::Pencil)
                                                .on_click(move |_, window, cx| {
                                                    w_ren.update(cx, |ws, cx| {
                                                        ws.open_rename_folder_dialog(
                                                            &f_ren, window, cx,
                                                        )
                                                    });
                                                }),
                                        )
                                        .separator()
                                        .item(
                                            PopupMenuItem::new("删除分组…")
                                                .icon(LucideIcon::Trash)
                                                .on_click(move |_, window, cx| {
                                                    w_del.update(cx, |ws, cx| {
                                                        ws.confirm_delete_host_node(
                                                            &f_del, window, cx,
                                                        )
                                                    });
                                                }),
                                        )
                                    })
                            })),
                    )
            };

            let content = if bucket.hosts.is_empty() {
                let fid_add = bucket.folder_id.clone();
                let ws_add = workspace.clone();
                macos_inset_group(cx)
                    .p_4()
                    .items_center()
                    .bg(cx.theme().popover)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("此分组暂无主机"),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "empty-folder-add-{}",
                                    fid_add.as_deref().unwrap_or("root")
                                )))
                                .tab_stop(false)
                                .secondary()
                                .xsmall()
                                .border_1()
                                .icon(LucideIcon::Plus)
                                .label("添加主机")
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, window, cx| {
                                    ws_add.update(cx, |ws, cx| {
                                        ws.open_host_dialog(None, fid_add.clone(), window, cx)
                                    });
                                }),
                            ),
                    )
                    .into_any_element()
            } else {
                match layout {
                    HostVaultLayout::Grid => h_flex()
                        .flex_wrap()
                        .gap_3()
                        .children(bucket.hosts.into_iter().map(|node| {
                            let sel = selected.contains(node.id.as_str());
                            render_host_grid_card(
                                workspace.clone(),
                                node,
                                keychain,
                                ordered_ids.clone(),
                                sel,
                                cx,
                            )
                        }))
                        .into_any_element(),
                    HostVaultLayout::Table => macos_inset_group(cx)
                        .bg(cx.theme().popover)
                        .children(bucket.hosts.into_iter().enumerate().map(|(ix, node)| {
                            let sel = selected.contains(node.id.as_str());
                            render_host_table_row(
                                workspace.clone(),
                                node,
                                keychain,
                                ordered_ids.clone(),
                                sel,
                                ix > 0,
                                cx,
                            )
                        }))
                        .into_any_element(),
                }
            };

            v_flex().gap_2p5().child(header).child(content).into_any_element()
        })
        .collect();

    v_flex()
        .gap_6()
        .children(recent_strip)
        .children(group_elements)
        .into_any_element()
}

#[inline(never)]
fn render_snippets_section(
    workspace: Entity<MicaWorkspace>,
    snippets: Vec<SnippetItem>,
    query: &str,
    has_active_session: bool,
    active_tab_ssh_count: usize,
    all_connected_ssh_count: usize,
    cx: &App,
) -> AnyElement {
    if snippets.is_empty() {
        let ws_new = workspace;
        let is_filtering = !query.trim().is_empty();
        return macos_inset_group(cx)
            .p_10()
            .gap_3p5()
            .items_center()
            .bg(cx.theme().popover)
            .child(macos_squircle_badge(
                LucideIcon::Code,
                cx.theme().muted_foreground,
                42.0,
                10.5,
            ))
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(if is_filtering {
                        "没有匹配的命令片段"
                    } else {
                        "尚无常用命令片段。创建的脚本可一键投递到当前终端、本标签分屏或全部已连接的 SSH 服务器。"
                    }),
            )
            .children((!is_filtering).then(|| {
                Button::new("vault-empty-new-snippet")
                    .primary()
                    .small()
                    .icon(LucideIcon::Plus)
                    .label("新建命令片段")
                    .on_click(move |_, window, cx| {
                        ws_new.update(cx, |ws, cx| ws.open_snippet_dialog(None, window, cx));
                    })
            }))
            .into_any_element();
    }

    let mut groups: BTreeMap<String, Vec<SnippetItem>> = BTreeMap::new();
    for item in snippets {
        let g = if item.group.trim().is_empty() {
            "默认分组".to_string()
        } else {
            item.group.trim().to_string()
        };
        groups.entry(g).or_default().push(item);
    }

    let sections: Vec<AnyElement> = groups
        .into_iter()
        .map(|(group_name, items)| {
            let rows: Vec<AnyElement> = items
                .into_iter()
                .enumerate()
                .map(|(ix, snip)| {
                    let sid = snip.id.clone();
                    let cmd_preview: String = snip
                        .command
                        .lines()
                        .take(2)
                        .collect::<Vec<_>>()
                        .join("  ⏎  ");
                    let cmd_copy = snip.command.clone();
                    let ws_active = workspace.clone();
                    let ws_menu = workspace.clone();
                    let ws_ctx = workspace.clone();
                    let sid_active = sid.clone();
                    let sid_menu = sid.clone();
                    let sid_ctx = sid.clone();

                    h_flex()
                        .id(SharedString::from(format!("vault-snip-{sid}")))
                        .px_4()
                        .py_3()
                        .gap_3()
                        .items_center()
                        .justify_between()
                        .when(ix > 0, |el| el.border_t_1().border_color(cx.theme().border))
                        .hover(|s| s.bg(cx.theme().list_hover))
                        .context_menu(move |menu, _, _| {
                            let w1 = ws_ctx.clone();
                            let id1 = sid_ctx.clone();
                            let w2 = ws_ctx.clone();
                            let id2 = sid_ctx.clone();
                            let w3 = ws_ctx.clone();
                            let id3 = sid_ctx.clone();
                            let w4 = ws_ctx.clone();
                            let id4 = sid_ctx.clone();
                            let w_edit = ws_ctx.clone();
                            let id_edit = sid_ctx.clone();
                            let w_del = ws_ctx.clone();
                            let id_del = sid_ctx.clone();
                            let copy_str = cmd_copy.clone();

                            menu.item(
                                PopupMenuItem::new("发送到当前面板")
                                    .icon(LucideIcon::Send)
                                    .disabled(!has_active_session)
                                    .on_click(move |_, window, cx| {
                                        w1.update(cx, |ws, cx| {
                                            ws.run_snippet_to_scope(
                                                &id1,
                                                SnippetTargetScope::ActivePane,
                                                window,
                                                cx,
                                            )
                                        });
                                    }),
                            )
                            .item(
                                PopupMenuItem::new(format!(
                                    "发送到本标签 SSH 分屏 ({active_tab_ssh_count})"
                                ))
                                .icon(LucideIcon::Columns2)
                                .disabled(active_tab_ssh_count == 0)
                                .on_click(move |_, window, cx| {
                                    w2.update(cx, |ws, cx| {
                                        ws.run_snippet_to_scope(
                                            &id2,
                                            SnippetTargetScope::ActiveTabSshPanes,
                                            window,
                                            cx,
                                        )
                                    });
                                }),
                            )
                            .item(
                                PopupMenuItem::new(format!(
                                    "广播到全部已连接 SSH 主机 ({all_connected_ssh_count} 台)"
                                ))
                                .icon(LucideIcon::Radio)
                                .disabled(all_connected_ssh_count == 0)
                                .on_click(move |_, window, cx| {
                                    w3.update(cx, |ws, cx| {
                                        ws.run_snippet_to_scope(
                                            &id3,
                                            SnippetTargetScope::AllConnectedSsh,
                                            window,
                                            cx,
                                        )
                                    });
                                }),
                            )
                            .item(
                                PopupMenuItem::new("选择目标会话发送…")
                                    .icon(LucideIcon::Check)
                                    .disabled(all_connected_ssh_count == 0 && !has_active_session)
                                    .on_click(move |_, window, cx| {
                                        w4.update(cx, |ws, cx| {
                                            ws.run_snippet_to_scope(
                                                &id4,
                                                SnippetTargetScope::ChooseSessions,
                                                window,
                                                cx,
                                            )
                                        });
                                    }),
                            )
                            .separator()
                            .item(
                                PopupMenuItem::new("复制命令原文")
                                    .icon(LucideIcon::Copy)
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_str.clone(),
                                        ));
                                    }),
                            )
                            .item(
                                PopupMenuItem::new("编辑片段…")
                                    .icon(LucideIcon::Pencil)
                                    .on_click(move |_, window, cx| {
                                        w_edit.update(cx, |ws, cx| {
                                            ws.open_snippet_dialog(
                                                Some(id_edit.clone()),
                                                window,
                                                cx,
                                            )
                                        });
                                    }),
                            )
                            .separator()
                            .item(
                                PopupMenuItem::new("删除片段…")
                                    .icon(LucideIcon::Trash)
                                    .on_click(move |_, window, cx| {
                                        w_del.update(cx, |ws, cx| {
                                            ws.confirm_delete_snippet(&id_del, window, cx)
                                        });
                                    }),
                            )
                        })
                        .child(
                            v_flex()
                                .min_w_0()
                                .flex_1()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .truncate()
                                                .text_sm()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(cx.theme().foreground)
                                                .child(snip.title),
                                        )
                                        .child(
                                            div()
                                                .px_1p5()
                                                .rounded(px(4.0))
                                                .bg(cx.theme().secondary)
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(if snip.auto_enter {
                                                    "自动执行"
                                                } else {
                                                    "仅粘贴"
                                                }),
                                        ),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(cmd_preview),
                                ),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    Button::new(SharedString::from(format!("vault-snip-run-{sid}")))
                                        .tab_stop(false)
                                        .secondary()
                                        .xsmall()
                                        .px_2p5()
                                        .border_1()
                                        .disabled(!has_active_session)
                                        .icon(LucideIcon::Send)
                                        .label("发送")
                                        .on_click(move |_, window, cx| {
                                            ws_active.update(cx, |ws, cx| {
                                                ws.run_snippet_to_scope(
                                                    &sid_active,
                                                    SnippetTargetScope::ActivePane,
                                                    window,
                                                    cx,
                                                )
                                            });
                                        }),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("vault-snip-more-{sid}")))
                                        .tab_stop(false)
                                        .secondary()
                                        .xsmall()
                                        .px_2()
                                        .border_1()
                                        .icon(LucideIcon::Radio)
                                        .label(if all_connected_ssh_count > 0 {
                                            format!("广播 ({all_connected_ssh_count})")
                                        } else {
                                            "投递…".into()
                                        })
                                        .dropdown_menu(move |menu, _, _| {
                                            let w_all = ws_menu.clone();
                                            let id_all = sid_menu.clone();
                                            let w_tab = ws_menu.clone();
                                            let id_tab = sid_menu.clone();
                                            let w_pick = ws_menu.clone();
                                            let id_pick = sid_menu.clone();
                                            let w_ed = ws_menu.clone();
                                            let id_ed = sid_menu.clone();
                                            menu.item(
                                                PopupMenuItem::new(format!(
                                                    "发送到全部已连接 SSH ({all_connected_ssh_count} 台)"
                                                ))
                                                .icon(LucideIcon::Radio)
                                                .disabled(all_connected_ssh_count == 0)
                                                .on_click(move |_, window, cx| {
                                                    w_all.update(cx, |ws, cx| {
                                                        ws.run_snippet_to_scope(
                                                            &id_all,
                                                            SnippetTargetScope::AllConnectedSsh,
                                                            window,
                                                            cx,
                                                        )
                                                    });
                                                }),
                                            )
                                            .item(
                                                PopupMenuItem::new(format!(
                                                    "发送到本标签 SSH 分屏 ({active_tab_ssh_count})"
                                                ))
                                                .icon(LucideIcon::Columns2)
                                                .disabled(active_tab_ssh_count == 0)
                                                .on_click(move |_, window, cx| {
                                                    w_tab.update(cx, |ws, cx| {
                                                        ws.run_snippet_to_scope(
                                                            &id_tab,
                                                            SnippetTargetScope::ActiveTabSshPanes,
                                                            window,
                                                            cx,
                                                        )
                                                    });
                                                }),
                                            )
                                            .item(
                                                PopupMenuItem::new("自定义选择目标会话…")
                                                    .icon(LucideIcon::Check)
                                                    .disabled(
                                                        all_connected_ssh_count == 0
                                                            && !has_active_session,
                                                    )
                                                    .on_click(move |_, window, cx| {
                                                        w_pick.update(cx, |ws, cx| {
                                                            ws.run_snippet_to_scope(
                                                                &id_pick,
                                                                SnippetTargetScope::ChooseSessions,
                                                                window,
                                                                cx,
                                                            )
                                                        });
                                                    }),
                                            )
                                            .separator()
                                            .item(
                                                PopupMenuItem::new("编辑此片段…")
                                                    .icon(LucideIcon::Pencil)
                                                    .on_click(move |_, window, cx| {
                                                        w_ed.update(cx, |ws, cx| {
                                                            ws.open_snippet_dialog(
                                                                Some(id_ed.clone()),
                                                                window,
                                                                cx,
                                                            )
                                                        });
                                                    }),
                                            )
                                        }),
                                ),
                        )
                        .into_any_element()
                })
                .collect();

            v_flex()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(cx.theme().muted_foreground)
                        .child(group_name),
                )
                .child(macos_inset_group(cx).bg(cx.theme().popover).children(rows))
                .into_any_element()
        })
        .collect();

    v_flex().gap_5().children(sections).into_any_element()
}

#[inline(never)]
fn render_identities_section(
    workspace: Entity<MicaWorkspace>,
    keychain: Vec<KeychainEntry>,
    all_keychain_unfiltered: &[KeychainEntry],
    hosts_tree: &HostTree,
    selected_id: Option<String>,
    query: &str,
    cx: &App,
) -> AnyElement {
    if keychain.is_empty() {
        let ws_gen = workspace.clone();
        let ws_new = workspace;
        let filtering = !query.trim().is_empty();
        return macos_inset_group(cx)
            .p_10()
            .gap_4()
            .items_center()
            .bg(cx.theme().popover)
            .child(macos_squircle_badge(
                LucideIcon::KeyRound,
                cx.theme().muted_foreground,
                44.0,
                11.0,
            ))
            .child(
                v_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(cx.theme().foreground)
                            .child(if filtering {
                                "没有匹配的身份或密钥"
                            } else {
                                "集中管理登录身份 (Identity) 与 SSH 密钥对"
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("支持内置生成 Ed25519 / ECDSA / RSA 密钥、用户名绑定复用，以及一键部署公钥 (ssh-copy-id)"),
                    ),
            )
            .children((!filtering).then(|| {
                h_flex()
                    .gap_2p5()
                    .child(
                        Button::new("vault-empty-gen-key")
                            .secondary()
                            .small()
                            .border_1()
                            .icon(LucideIcon::Sparkles)
                            .label("生成 SSH 密钥对")
                            .on_click(move |_, window, cx| {
                                ws_gen.update(cx, |ws, cx| {
                                    ws.open_generate_ssh_key_dialog(window, cx)
                                });
                            }),
                    )
                    .child(
                        Button::new("vault-empty-new-identity")
                            .primary()
                            .small()
                            .icon(LucideIcon::Plus)
                            .label("新建登录身份 / 导入密钥")
                            .on_click(move |_, window, cx| {
                                ws_new.update(cx, |ws, cx| ws.open_keychain_dialog(None, window, cx));
                            }),
                    )
            }))
            .into_any_element();
    }

    let active_entry = selected_id
        .as_deref()
        .and_then(|id| keychain.iter().find(|k| k.id == id))
        .or_else(|| keychain.first())
        .cloned();
    let active_id_str = active_entry.as_ref().map(|e| e.id.clone());

    let identities: Vec<KeychainEntry> = keychain
        .iter()
        .filter(|k| k.kind == KeychainKind::PasswordIdentity)
        .cloned()
        .collect();
    let ssh_keys: Vec<KeychainEntry> = keychain
        .iter()
        .filter(|k| k.kind == KeychainKind::SshKey)
        .cloned()
        .collect();

    let render_master_item = |entry: KeychainEntry| -> AnyElement {
        let kid = entry.id.clone();
        let is_active = active_id_str.as_deref() == Some(kid.as_str());
        let ws_sel = workspace.clone();
        let ws_edit = workspace.clone();
        let id_sel = kid.clone();
        let id_edit = kid.clone();
        let sub = match entry.kind {
            KeychainKind::PasswordIdentity => {
                let u = if entry.username.is_empty() {
                    "未设用户名"
                } else {
                    entry.username.as_str()
                };
                if entry.key_id.is_some() {
                    format!("{u} · 密钥+身份")
                } else {
                    format!("{u} · 密码身份")
                }
            }
            KeychainKind::SshKey => entry
                .algorithm
                .clone()
                .unwrap_or_else(|| "SSH 私钥".to_string()),
        };

        h_flex()
            .id(SharedString::from(format!("vault-kc-master-{kid}")))
            .px_3()
            .py_2()
            .gap_2p5()
            .items_center()
            .rounded(px(7.0))
            .cursor_pointer()
            .bg(if is_active {
                cx.theme().list_active
            } else {
                cx.theme().transparent
            })
            .hover(|s| {
                if is_active {
                    s
                } else {
                    s.bg(cx.theme().list_hover)
                }
            })
            .on_click(move |ev, window, cx| {
                if ev.click_count() >= 2 {
                    ws_edit.update(cx, |ws, cx| {
                        ws.open_keychain_dialog(Some(id_edit.clone()), window, cx)
                    });
                } else {
                    ws_sel.update(cx, |ws, cx| {
                        ws.selected_vault_identity_id = Some(id_sel.clone());
                        cx.notify();
                    });
                }
            })
            .child(
                Icon::new(match entry.kind {
                    KeychainKind::PasswordIdentity => LucideIcon::User,
                    KeychainKind::SshKey => LucideIcon::KeyRound,
                })
                .small()
                .text_color(if is_active {
                    cx.theme().primary
                } else {
                    cx.theme().muted_foreground
                }),
            )
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(cx.theme().foreground)
                            .child(entry.name),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(sub),
                    ),
            )
            .into_any_element()
    };

    let master_pane = v_flex()
        .w(px(300.0))
        .flex_shrink_0()
        .p_3()
        .gap_4()
        .rounded(px(10.0))
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().popover)
        .children((!identities.is_empty()).then(|| {
            v_flex()
                .gap_1()
                .child(
                    div()
                        .px_2()
                        .pb_1()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(cx.theme().muted_foreground)
                        .child(format!("登录身份 ({})", identities.len())),
                )
                .children(identities.into_iter().map(render_master_item))
        }))
        .children((!ssh_keys.is_empty()).then(|| {
            v_flex()
                .gap_1()
                .child(
                    div()
                        .px_2()
                        .pb_1()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(cx.theme().muted_foreground)
                        .child(format!("SSH 密钥 ({})", ssh_keys.len())),
                )
                .children(ssh_keys.into_iter().map(render_master_item))
        }));

    let detail_pane = if let Some(entry) = active_entry {
        let linked_key = entry
            .key_id
            .as_deref()
            .and_then(|kid| all_keychain_unfiltered.iter().find(|k| k.id == kid))
            .cloned();
        let pub_source = if entry.kind == KeychainKind::SshKey {
            Some(entry.clone())
        } else {
            linked_key.clone()
        };

        let referencing_hosts: Vec<HostNode> = hosts_tree
            .hosts()
            .into_iter()
            .filter(|h| {
                h.as_host().is_some_and(|cfg| match &cfg.auth {
                    SshAuthConfig::Keychain { keychain_id } => {
                        keychain_id == &entry.id
                            || all_keychain_unfiltered
                                .iter()
                                .any(|k| &k.id == keychain_id && k.key_id.as_deref() == Some(entry.id.as_str()))
                    }
                    _ => false,
                })
            })
            .cloned()
            .collect();

        let ws_edit = workspace.clone();
        let id_edit = entry.id.clone();
        let ws_del = workspace.clone();
        let id_del = entry.id.clone();

        v_flex()
            .flex_1()
            .min_w_0()
            .p_6()
            .gap_5()
            .rounded(px(10.0))
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().popover)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .child(
                        h_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_3()
                            .items_center()
                            .child(macos_squircle_badge(
                                match entry.kind {
                                    KeychainKind::PasswordIdentity => LucideIcon::User,
                                    KeychainKind::SshKey => LucideIcon::KeyRound,
                                },
                                cx.theme().primary,
                                38.0,
                                9.5,
                            ))
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_base()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(cx.theme().foreground)
                                            .child(entry.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(entry.kind.label()),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("vault-kc-edit")
                                    .secondary()
                                    .small()
                                    .border_1()
                                    .icon(LucideIcon::Pencil)
                                    .label("编辑")
                                    .on_click(move |_, window, cx| {
                                        ws_edit.update(cx, |ws, cx| {
                                            ws.open_keychain_dialog(
                                                Some(id_edit.clone()),
                                                window,
                                                cx,
                                            )
                                        });
                                    }),
                            )
                            .child(
                                Button::new("vault-kc-delete")
                                    .ghost()
                                    .small()
                                    .icon(LucideIcon::Trash)
                                    .tooltip("删除此凭据")
                                    .on_click(move |_, window, cx| {
                                        ws_del.update(cx, |ws, cx| {
                                            ws.confirm_delete_keychain(&id_del, window, cx)
                                        });
                                    }),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .gap_2p5()
                    .p_3p5()
                    .rounded(px(8.0))
                    .bg(cx.theme().secondary.opacity(0.55))
                    .child(
                        h_flex()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("默认登录用户名"),
                            )
                            .child(
                                div()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(cx.theme().foreground)
                                    .child(if entry.username.is_empty() {
                                        "未设置（由目标主机指定）".to_string()
                                    } else {
                                        entry.username.clone()
                                    }),
                            ),
                    )
                    .children(linked_key.as_ref().map(|lk| {
                        h_flex()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("关联 SSH 密钥"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(cx.theme().foreground)
                                    .child(lk.name.clone()),
                            )
                    }))
                    .children((!entry.remark.is_empty()).then(|| {
                        h_flex()
                            .justify_between()
                            .gap_4()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child("备注"),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(cx.theme().foreground)
                                    .child(entry.remark.clone()),
                            )
                    })),
            )
            .children(pub_source.map(|src_key| {
                let alg = src_key
                    .algorithm
                    .clone()
                    .unwrap_or_else(|| "SSH 私钥".to_string());
                let fp = src_key
                    .fingerprint_sha256
                    .clone()
                    .unwrap_or_else(|| "打开编辑保存后自动提取指纹".to_string());
                let pub_line = src_key.public_key_openssh.clone();
                let fp_copy = src_key.fingerprint_sha256.clone();
                let key_id_for_actions = src_key.id.clone();
                let ws_exp_pub = workspace.clone();
                let ws_exp_priv = workspace.clone();
                let ws_deploy = workspace.clone();

                v_flex()
                    .gap_3()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("SSH 密钥详情 · {alg}")),
                            )
                            .children(fp_copy.map(|fp_val| {
                                Button::new("vault-copy-fp")
                                    .tab_stop(false)
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .icon(LucideIcon::Copy)
                                    .label("复制指纹")
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            fp_val.clone(),
                                        ));
                                    })
                            })),
                    )
                    .child(
                        div()
                            .p_2p5()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().background)
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_xs()
                            .text_color(cx.theme().foreground)
                            .child(fp),
                    )
                    .children(pub_line.map(|pub_text| {
                        let pub_copy = pub_text.clone();
                        let kid1 = key_id_for_actions.clone();
                        let kid2 = key_id_for_actions.clone();
                        let kid3 = key_id_for_actions;
                        v_flex()
                            .gap_2p5()
                            .child(
                                div()
                                    .p_3()
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(cx.theme().border)
                                    .bg(cx.theme().background)
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(pub_text),
                            )
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(
                                        Button::new("vault-copy-pub")
                                            .secondary()
                                            .small()
                                            .border_1()
                                            .icon(LucideIcon::Copy)
                                            .label("复制 .pub 公钥")
                                            .on_click(move |_, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    pub_copy.clone(),
                                                ));
                                            }),
                                    )
                                    .child(
                                        Button::new("vault-export-pub")
                                            .secondary()
                                            .small()
                                            .border_1()
                                            .icon(LucideIcon::Download)
                                            .label("导出公钥 (.pub)")
                                            .on_click(move |_, window, cx| {
                                                ws_exp_pub.update(cx, |ws, cx| {
                                                    ws.export_keychain_public_key(&kid1, window, cx)
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("vault-export-priv")
                                            .secondary()
                                            .small()
                                            .border_1()
                                            .icon(LucideIcon::Lock)
                                            .label("导出私钥 (0600)")
                                            .on_click(move |_, window, cx| {
                                                ws_exp_priv.update(cx, |ws, cx| {
                                                    ws.export_keychain_private_key(
                                                        &kid2, window, cx,
                                                    )
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("vault-deploy-pub")
                                            .primary()
                                            .small()
                                            .icon(LucideIcon::Send)
                                            .label("部署公钥到主机 (ssh-copy-id)…")
                                            .on_click(move |_, window, cx| {
                                                ws_deploy.update(cx, |ws, cx| {
                                                    ws.open_deploy_public_key_dialog(
                                                        Some(kid3.clone()),
                                                        Vec::new(),
                                                        window,
                                                        cx,
                                                    )
                                                });
                                            }),
                                    ),
                            )
                    }))
            }))
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "使用此凭据的主机 ({})",
                                referencing_hosts.len()
                            )),
                    )
                    .child(if referencing_hosts.is_empty() {
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("暂无主机绑定此凭据，可在编辑主机时选择「身份与密钥库」进行关联。")
                            .into_any_element()
                    } else {
                        h_flex()
                            .flex_wrap()
                            .gap_2()
                            .children(referencing_hosts.into_iter().map(|h| {
                                let hid = h.id.clone();
                                let ws_c = workspace.clone();
                                Button::new(SharedString::from(format!("vault-ref-host-{hid}")))
                                    .tab_stop(false)
                                    .secondary()
                                    .xsmall()
                                    .border_1()
                                    .icon(LucideIcon::Server)
                                    .label(h.name)
                                    .on_click(move |_, window, cx| {
                                        ws_c.update(cx, |ws, cx| {
                                            ws.connect_host_in_new_tab(&hid, window, cx)
                                        });
                                    })
                            }))
                            .into_any_element()
                    }),
            )
            .into_any_element()
    } else {
        div().flex_1().into_any_element()
    };

    h_flex()
        .items_start()
        .gap_4()
        .w_full()
        .child(master_pane)
        .child(detail_pane)
        .into_any_element()
}

impl RenderOnce for VaultView {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        self.workspace
            .read(cx)
            .vault_marquee
            .item_bounds
            .borrow_mut()
            .clear();
        let host_count = self.hosts_tree.hosts().len();
        let snippet_count = self.snippets.len();
        let keychain_count = self.keychain.len();

        let (buckets, ordered_host_ids) =
            collect_grouped_hosts(&self.hosts_tree, &self.keychain, &self.query);
        let ordered_host_ids: Rc<[String]> = ordered_host_ids.into();
        let selected_batch_ids = self.host_selection.ordered_selected(&ordered_host_ids);
        let batch_count = selected_batch_ids.len();

        let filtered_snippets: Vec<SnippetItem> = if self.query.trim().is_empty() {
            self.snippets.clone()
        } else {
            let q = self.query.trim().to_lowercase();
            self.snippets
                .iter()
                .filter(|s| {
                    s.title.to_lowercase().contains(&q)
                        || s.command.to_lowercase().contains(&q)
                        || s.group.to_lowercase().contains(&q)
                })
                .cloned()
                .collect()
        };

        let filtered_keychain: Vec<KeychainEntry> = if self.query.trim().is_empty() {
            self.keychain.clone()
        } else {
            let q = self.query.trim().to_lowercase();
            self.keychain
                .iter()
                .filter(|k| {
                    k.name.to_lowercase().contains(&q)
                        || k.username.to_lowercase().contains(&q)
                        || k.remark.to_lowercase().contains(&q)
                        || k.algorithm
                            .as_deref()
                            .is_some_and(|a| a.to_lowercase().contains(&q))
                })
                .cloned()
                .collect()
        };

        let ws_local = self.workspace.clone();
        let ws_sync = self.workspace.clone();
        let ws_menu = self.workspace.clone();
        let status = &self.workspace.read(cx).sync_status;
        let (icon, caption) = status.caption();
        let quick_sync = matches!(
            status,
            SyncUiStatus::Idle { .. } | SyncUiStatus::PendingPush
        );
        let sync_button = Button::new("vault-sync-status-btn")
            .ghost()
            .xsmall()
            .compact()
            .rounded_full()
            .icon(icon)
            .label(caption)
            .on_click(move |_, window, cx| {
                ws_sync.update(cx, |ws, cx| {
                    if quick_sync {
                        ws.trigger_sync(true, Some(window), cx);
                    } else {
                        ws.open_sync_settings(window, cx);
                    }
                });
            });
        let button = div().id("vault-sync-menu").child(sync_button);
        let sync_status = if quick_sync {
            button
                .context_menu(move |menu, window, _| {
                    menu.item(
                        PopupMenuItem::new("立即同步")
                            .icon(LucideIcon::RefreshCw)
                            .on_click(window.listener_for(&ws_menu, |ws, _, window, cx| {
                                ws.trigger_sync(true, Some(window), cx)
                            })),
                    )
                    .item(
                        PopupMenuItem::new("云同步与历史快照设置…")
                            .icon(LucideIcon::ShieldCheck)
                            .on_click(window.listener_for(&ws_menu, |ws, _, window, cx| {
                                ws.open_sync_settings(window, cx)
                            })),
                    )
                })
                .into_any_element()
        } else {
            button.into_any_element()
        };

        let section_actions = match self.section {
            VaultSection::Hosts => {
                let ws_grid = self.workspace.clone();
                let ws_table = self.workspace.clone();
                let ws_folder = self.workspace.clone();
                let ws_host = self.workspace.clone();
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        macos_segmented_track(cx)
                            .h(px(30.0))
                            .child(
                                Button::new("vault-layout-grid")
                                    .tab_stop(false)
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .size(px(26.0))
                                    .selected(self.host_layout == HostVaultLayout::Grid)
                                    .icon(LucideIcon::LayoutGrid)
                                    .tooltip("卡片网格视图")
                                    .on_click(move |_, _, cx| {
                                        ws_grid.update(cx, |ws, cx| {
                                            ws.vault_host_layout = HostVaultLayout::Grid;
                                            cx.notify();
                                        });
                                    }),
                            )
                            .child(
                                Button::new("vault-layout-table")
                                    .tab_stop(false)
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .size(px(26.0))
                                    .selected(self.host_layout == HostVaultLayout::Table)
                                    .icon(LucideIcon::LayoutList)
                                    .tooltip("紧凑列表视图")
                                    .on_click(move |_, _, cx| {
                                        ws_table.update(cx, |ws, cx| {
                                            ws.vault_host_layout = HostVaultLayout::Table;
                                            cx.notify();
                                        });
                                    }),
                            ),
                    )
                    .child(
                        Button::new("vault-new-folder-btn")
                            .secondary()
                            .small()
                            .border_1()
                            .icon(LucideIcon::FolderPlus)
                            .label("新建分组")
                            .on_click(move |_, window, cx| {
                                ws_folder.update(cx, |ws, cx| {
                                    ws.open_folder_dialog(None, window, cx)
                                });
                            }),
                    )
                    .child(
                        Button::new("vault-new-host-btn")
                            .primary()
                            .small()
                            .icon(LucideIcon::Plus)
                            .label("新建主机")
                            .on_click(move |_, window, cx| {
                                ws_host.update(cx, |ws, cx| {
                                    ws.open_host_dialog(None, None, window, cx)
                                });
                            }),
                    )
                    .into_any_element()
            }
            VaultSection::Snippets => {
                let ws_snip = self.workspace.clone();
                Button::new("vault-new-snippet-btn")
                    .primary()
                    .small()
                    .icon(LucideIcon::Plus)
                    .label("新建片段")
                    .on_click(move |_, window, cx| {
                        ws_snip.update(cx, |ws, cx| ws.open_snippet_dialog(None, window, cx));
                    })
                    .into_any_element()
            }
            VaultSection::Identities => {
                let ws_gen = self.workspace.clone();
                let ws_kc = self.workspace.clone();
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("vault-gen-ssh-key-btn")
                            .secondary()
                            .small()
                            .border_1()
                            .icon(LucideIcon::Sparkles)
                            .label("生成 SSH 密钥")
                            .on_click(move |_, window, cx| {
                                ws_gen.update(cx, |ws, cx| {
                                    ws.open_generate_ssh_key_dialog(window, cx)
                                });
                            }),
                    )
                    .child(
                        Button::new("vault-new-identity-btn")
                            .primary()
                            .small()
                            .icon(LucideIcon::Plus)
                            .label("新建身份 / 密钥")
                            .on_click(move |_, window, cx| {
                                ws_kc.update(cx, |ws, cx| {
                                    ws.open_keychain_dialog(None, window, cx)
                                });
                            }),
                    )
                    .into_any_element()
            }
        };

        let body_section = match self.section {
            VaultSection::Hosts => render_hosts_section(
                self.workspace.clone(),
                self.host_layout,
                &self.query,
                &self.hosts_tree,
                buckets,
                ordered_host_ids.clone(),
                &self.recent_host_ids,
                &self.keychain,
                &self.host_selection,
                cx,
            ),
            VaultSection::Snippets => render_snippets_section(
                self.workspace.clone(),
                filtered_snippets,
                &self.query,
                self.has_active_session,
                self.active_tab_ssh_count,
                self.all_connected_ssh_count,
                cx,
            ),
            VaultSection::Identities => render_identities_section(
                self.workspace.clone(),
                filtered_keychain,
                &self.keychain,
                &self.hosts_tree,
                self.selected_identity_id,
                &self.query,
                cx,
            ),
        };

        let floating_batch_dock =
            (self.section == VaultSection::Hosts && batch_count >= 2).then(|| {
                let ws_tabs = self.workspace.clone();
                let ids_tabs = selected_batch_ids.clone();
                let ws_grid = self.workspace.clone();
                let ids_grid = selected_batch_ids.clone();
                let ws_dep = self.workspace.clone();
                let ids_dep = selected_batch_ids.clone();
                let ws_del = self.workspace.clone();
                let ids_del = selected_batch_ids;
                let ws_clear = self.workspace.clone();

                div()
                    .absolute()
                    .bottom_5()
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        h_flex()
                            .occlude()
                            .px_4()
                            .py_2p5()
                            .gap_2p5()
                            .items_center()
                            .rounded(px(12.0))
                            .border_1()
                            .border_color(cx.theme().primary.opacity(0.45))
                            .bg(cx.theme().popover)
                            .shadow_md()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(cx.theme().foreground)
                                    .child(format!("已选 {batch_count} 台主机")),
                            )
                            .child(div().w(px(1.0)).h(px(16.0)).bg(cx.theme().border))
                            .child(
                                Button::new("batch-dock-open-tabs")
                                    .primary()
                                    .small()
                                    .icon(LucideIcon::Layers)
                                    .label(format!("新标签打开 ({batch_count})"))
                                    .on_click(move |_, window, cx| {
                                        ws_tabs.update(cx, |ws, cx| {
                                            ws.connect_hosts_in_tabs(&ids_tabs, window, cx)
                                        });
                                    }),
                            )
                            .child(
                                Button::new("batch-dock-open-grid")
                                    .secondary()
                                    .small()
                                    .border_1()
                                    .icon(LucideIcon::LayoutGrid)
                                    .label("分屏网格同时打开")
                                    .on_click(move |_, window, cx| {
                                        ws_grid.update(cx, |ws, cx| {
                                            ws.connect_hosts_in_grid(&ids_grid, window, cx)
                                        });
                                    }),
                            )
                            .child(
                                Button::new("batch-dock-deploy-key")
                                    .secondary()
                                    .small()
                                    .border_1()
                                    .icon(LucideIcon::KeyRound)
                                    .label("部署公钥…")
                                    .on_click(move |_, window, cx| {
                                        ws_dep.update(cx, |ws, cx| {
                                            ws.open_deploy_public_key_dialog(
                                                None,
                                                ids_dep.clone(),
                                                window,
                                                cx,
                                            )
                                        });
                                    }),
                            )
                            .child(
                                Button::new("batch-dock-delete")
                                    .ghost()
                                    .small()
                                    .icon(LucideIcon::Trash)
                                    .tooltip("批量删除选中主机")
                                    .on_click(move |_, window, cx| {
                                        ws_del.update(cx, |ws, cx| {
                                            ws.confirm_delete_multiple_hosts(
                                                ids_del.clone(),
                                                window,
                                                cx,
                                            )
                                        });
                                    }),
                            )
                            .child(
                                Button::new("batch-dock-clear")
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .icon(LucideIcon::X)
                                    .tooltip("取消多选")
                                    .on_click(move |_, _, cx| {
                                        ws_clear.update(cx, |ws, cx| {
                                            ws.vault_host_selection.clear();
                                            cx.notify();
                                        });
                                    }),
                            ),
                    )
            });

        let content = div().flex().justify_center().child(
            v_flex()
                .w_full()
                .max_w(px(1100.0))
                .px_6()
                .pt_4()
                .pb(px(88.0))
                .child(body_section),
        );
        let viewport = if self.section == VaultSection::Hosts {
            let marquee = &self.workspace.read(cx).vault_marquee;
            let blank = self.workspace.clone();
            let scroll =
                div()
                    .id("vault-blank-hit-area")
                    .child(content)
                    .on_click(move |_, _, cx| {
                        blank.update(cx, |ws, cx| {
                            if ws.vault_marquee.consume_post_drag_click() {
                                return;
                            }
                            ws.vault_host_selection.clear();
                            cx.notify();
                        });
                    });
            marquee
                .viewport(scroll, self.workspace.clone(), ordered_host_ids, cx)
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .child(content)
                .into_any_element()
        };

        v_flex()
            .id("mica-vault-hub")
            .relative()
            .size_full()
            .rounded(px(8.0))
            .border_1()
            .border_color(cx.theme().border)
            .overflow_hidden()
            .bg(cx.theme().background)
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .items_center()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        macos_segmented_track(cx)
                            .flex_shrink_0()
                            .h(px(32.0))
                            .child(render_vault_segment(
                                "vault-seg-hosts",
                                LucideIcon::Server,
                                "主机",
                                host_count,
                                self.section == VaultSection::Hosts,
                                VaultSection::Hosts,
                                self.workspace.clone(),
                                cx,
                            ))
                            .child(render_vault_segment(
                                "vault-seg-snippets",
                                LucideIcon::Code,
                                "片段",
                                snippet_count,
                                self.section == VaultSection::Snippets,
                                VaultSection::Snippets,
                                self.workspace.clone(),
                                cx,
                            ))
                            .child(render_vault_segment(
                                "vault-seg-identities",
                                LucideIcon::KeyRound,
                                "身份与密钥",
                                keychain_count,
                                self.section == VaultSection::Identities,
                                VaultSection::Identities,
                                self.workspace.clone(),
                                cx,
                            )),
                    )
                    .child(
                        div().flex_1().min_w(px(160.0)).max_w(px(320.0)).child(
                            Input::new(&self.search_input)
                                .small()
                                .min_h(px(30.0))
                                .prefix(
                                    Icon::new(LucideIcon::Search)
                                        .xsmall()
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .cleanable(true),
                        ),
                    )
                    .child(
                        h_flex()
                            .ml_auto()
                            .flex_shrink_0()
                            .items_center()
                            .gap_1()
                            .child(section_actions)
                            .child(sync_status)
                            .child(
                                Button::new("vault-open-local-btn")
                                    .ghost()
                                    .xsmall()
                                    .compact()
                                    .icon(LucideIcon::SquareTerminal)
                                    .tooltip("新建本地终端")
                                    .accessibility_label("新建本地终端")
                                    .on_click(move |_, window, cx| {
                                        ws_local.update(cx, |ws, cx| {
                                            ws.open_local_shell_tab(window, cx)
                                        });
                                    }),
                            ),
                    ),
            )
            .child(viewport)
            .children(floating_batch_dock)
    }
}
