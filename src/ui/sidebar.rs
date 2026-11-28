//! Floating workspace drawer for hosts, snippets and credentials.

use std::{cell::Cell, rc::Rc};

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem},
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, ClipboardItem, Context, DismissEvent, Entity, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, RenderOnce, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};

use crate::domain::{FlatHostRow, KeychainEntry, KeychainKind, SnippetItem};
use crate::ui::theme::{macos_env_badge_colors, macos_segmented_track, macos_squircle_badge};
use crate::ui::vault_view::SnippetTargetScope;
use crate::ui::workspace::MicaWorkspace;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarSection {
    #[default]
    Hosts,
    Snippets,
    Keys,
}

#[derive(IntoElement)]
pub struct LeftSidebar {
    workspace: Entity<MicaWorkspace>,
    section: SidebarSection,
    search_input: Entity<InputState>,
    host_rows: Vec<FlatHostRow>,
    snippets: Vec<SnippetItem>,
    keychain: Vec<KeychainEntry>,
    selected_id: Option<String>,
    has_active_session: bool,
    active_tab_ssh_count: usize,
    all_connected_ssh_count: usize,
}

impl LeftSidebar {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        workspace: Entity<MicaWorkspace>,
        section: SidebarSection,
        search_input: Entity<InputState>,
        host_rows: Vec<FlatHostRow>,
        snippets: Vec<SnippetItem>,
        keychain: Vec<KeychainEntry>,
        selected_id: Option<String>,
        has_active_session: bool,
        active_tab_ssh_count: usize,
        all_connected_ssh_count: usize,
    ) -> Self {
        Self {
            workspace,
            section,
            search_input,
            host_rows,
            snippets,
            keychain,
            selected_id,
            has_active_session,
            active_tab_ssh_count,
            all_connected_ssh_count,
        }
    }
}

#[inline(never)]
fn render_segment_pill(
    id: &'static str,
    label: &'static str,
    active: bool,
    target: SidebarSection,
    workspace: Entity<MicaWorkspace>,
    cx: &App,
) -> AnyElement {
    div()
        .id(id)
        .flex_1()
        .h(px(24.0))
        .rounded(px(5.5))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .bg(if active {
            cx.theme().popover
        } else {
            cx.theme().transparent
        })
        .hover(|s| {
            if active {
                s
            } else {
                s.bg(cx.theme().list_hover)
            }
        })
        .on_click(move |_, _, cx| {
            workspace.update(cx, |ws, cx| ws.set_sidebar_section(target, cx));
        })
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
                .child(label),
        )
        .into_any_element()
}

#[inline(never)]
fn render_sidebar_header(
    workspace: Entity<MicaWorkspace>,
    section: SidebarSection,
    cx: &App,
) -> AnyElement {
    let ws_create_host = workspace.clone();
    let ws_create_folder = workspace.clone();
    let ws_create_snippet = workspace.clone();
    let ws_create_key = workspace.clone();
    let ws_gen_key = workspace.clone();

    let popup_ws = workspace.downgrade();
    let popup_changed = move |open: &bool, window: &mut Window, cx: &mut App| {
        let _ = popup_ws.update(cx, |ws, cx| ws.drawer_popup_changed(*open, window, cx));
    };
    let pinned = workspace.read(cx).drawer.pinned;
    let create_control = match section {
        SidebarSection::Hosts => Button::new("sidebar-create-host-menu")
            .tab_stop(false)
            .ghost()
            .xsmall()
            .compact()
            .icon(LucideIcon::Plus)
            .tooltip("新建主机或分组文件夹")
            .dropdown_menu(move |menu, _, _| {
                let w1 = ws_create_host.clone();
                let w2 = ws_create_folder.clone();
                menu.item(
                    PopupMenuItem::new("新建 SSH 主机…")
                        .icon(LucideIcon::Server)
                        .on_click(move |_, window, cx| {
                            w1.update(cx, |ws, cx| ws.open_host_dialog(None, None, window, cx));
                        }),
                )
                .item(
                    PopupMenuItem::new("新建分组文件夹…")
                        .icon(LucideIcon::FolderPlus)
                        .on_click(move |_, window, cx| {
                            w2.update(cx, |ws, cx| ws.open_folder_dialog(None, window, cx));
                        }),
                )
            })
            .on_open_change(popup_changed)
            .into_any_element(),
        SidebarSection::Snippets => Button::new("sidebar-create-snippet")
            .tab_stop(false)
            .ghost()
            .xsmall()
            .compact()
            .icon(LucideIcon::Plus)
            .tooltip("新建命令片段")
            .on_click(move |_, window, cx| {
                ws_create_snippet.update(cx, |ws, cx| ws.open_snippet_dialog(None, window, cx));
            })
            .into_any_element(),
        SidebarSection::Keys => Button::new("sidebar-create-key")
            .tab_stop(false)
            .ghost()
            .xsmall()
            .compact()
            .icon(LucideIcon::Plus)
            .tooltip("新建身份或生成 SSH 密钥")
            .dropdown_menu(move |menu, _, _| {
                let w_kc = ws_create_key.clone();
                let w_gen = ws_gen_key.clone();
                menu.item(
                    PopupMenuItem::new("新建身份 / 导入密钥…")
                        .icon(LucideIcon::User)
                        .on_click(move |_, window, cx| {
                            w_kc.update(cx, |ws, cx| ws.open_keychain_dialog(None, window, cx));
                        }),
                )
                .item(
                    PopupMenuItem::new("生成 SSH 密钥对…")
                        .icon(LucideIcon::Sparkles)
                        .on_click(move |_, window, cx| {
                            w_gen.update(cx, |ws, cx| ws.open_generate_ssh_key_dialog(window, cx));
                        }),
                )
            })
            .on_open_change(popup_changed)
            .into_any_element(),
    };

    h_flex()
        .px_2p5()
        .pt_2p5()
        .pb_2()
        .gap_1p5()
        .items_center()
        .justify_between()
        .child(
            macos_segmented_track(cx)
                .h(px(28.0))
                .flex_1()
                .child(render_segment_pill(
                    "seg-hosts",
                    "主机",
                    section == SidebarSection::Hosts,
                    SidebarSection::Hosts,
                    workspace.clone(),
                    cx,
                ))
                .child(render_segment_pill(
                    "seg-snippets",
                    "片段",
                    section == SidebarSection::Snippets,
                    SidebarSection::Snippets,
                    workspace.clone(),
                    cx,
                ))
                .child(render_segment_pill(
                    "seg-keys",
                    "凭据",
                    section == SidebarSection::Keys,
                    SidebarSection::Keys,
                    workspace.clone(),
                    cx,
                )),
        )
        .child(create_control)
        .child(
            Button::new("pin-left-drawer")
                .tab_stop(false)
                .ghost()
                .xsmall()
                .compact()
                .selected(pinned)
                .icon(if pinned {
                    LucideIcon::PinOff
                } else {
                    LucideIcon::Pin
                })
                .accessibility_label("固定左侧快捷抽屉")
                .tooltip(if pinned {
                    "取消固定"
                } else {
                    "固定抽屉"
                })
                .on_click(move |_, window, cx| {
                    workspace.update(cx, |ws, cx| ws.toggle_drawer_pin(window, cx))
                }),
        )
        .into_any_element()
}

impl RenderOnce for LeftSidebar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let header = render_sidebar_header(self.workspace.clone(), self.section, cx);
        let filtered_empty = !self.workspace.read(cx).sidebar_query.trim().is_empty()
            && match self.section {
                SidebarSection::Hosts => self.host_rows.is_empty(),
                SidebarSection::Snippets => self.snippets.is_empty(),
                SidebarSection::Keys => self.keychain.is_empty(),
            };
        let body = if filtered_empty {
            let ws = self.workspace;
            let input = self.search_input.clone();
            v_flex()
                .py_10()
                .gap_2()
                .items_center()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child("未找到匹配项")
                .child(
                    Button::new("sidebar-clear-search")
                        .ghost()
                        .xsmall()
                        .label("清空搜索")
                        .on_click(move |_, window, cx| {
                            input.update(cx, |input, cx| input.set_value("", window, cx));
                            ws.update(cx, |ws, cx| {
                                ws.sidebar_query.clear();
                                cx.notify();
                            });
                        }),
                )
                .into_any_element()
        } else {
            match self.section {
                SidebarSection::Hosts => {
                    render_hosts_list(self.workspace, self.host_rows, self.selected_id, cx)
                }
                SidebarSection::Snippets => render_snippets_list(
                    self.workspace,
                    self.snippets,
                    self.has_active_session,
                    self.active_tab_ssh_count,
                    self.all_connected_ssh_count,
                    cx,
                ),
                SidebarSection::Keys => render_keys_list(self.workspace, self.keychain, cx),
            }
        };

        v_flex()
            .size_full()
            .rounded(px(8.0))
            .border_1()
            .border_color(cx.theme().border)
            .overflow_hidden()
            .bg(cx.theme().popover)
            .child(header)
            .child(
                div().px_2p5().pb_2().child(
                    Input::new(&self.search_input)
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
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .px_2()
                    .pb_3()
                    .child(body),
            )
    }
}

fn track_drawer_context_menu(
    workspace: &Entity<MicaWorkspace>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) {
    workspace.update(cx, |ws, cx| ws.drawer_popup_changed(true, window, cx));
    let ws = workspace.downgrade();
    let active = Rc::new(Cell::new(true));
    let close = move |window: &mut Window, cx: &mut App| {
        if active.replace(false) {
            let _ = ws.update(cx, |ws, cx| ws.drawer_popup_changed(false, window, cx));
        }
    };
    // A second right-click can replace this PopupMenu without a DismissEvent.
    let on_release = close.clone();
    cx.on_release_in(window, move |_, window, cx| on_release(window, cx))
        .detach();
    window
        .subscribe(&cx.entity(), cx, move |_, _: &DismissEvent, window, cx| {
            close(window, cx);
        })
        .detach();
}

#[inline(never)]
fn render_host_row(
    workspace: Entity<MicaWorkspace>,
    row: FlatHostRow,
    is_selected: bool,
    cx: &App,
) -> AnyElement {
    let id = row.id.clone();
    let indent = px((row.depth as f32) * 14.0 + 7.0);
    let is_folder = row.is_folder;

    let ws_click = workspace.clone();
    let id_click = id.clone();
    let ws_ctx = workspace;
    let id_ctx = id.clone();

    let leading_visual = if is_folder {
        h_flex()
            .gap_1()
            .items_center()
            .child(
                Icon::new(if row.expanded {
                    LucideIcon::ChevronDown
                } else {
                    LucideIcon::ChevronRight
                })
                .xsmall()
                .text_color(cx.theme().muted_foreground),
            )
            .child(
                Icon::new(if row.expanded {
                    LucideIcon::FolderOpen
                } else {
                    LucideIcon::Folder
                })
                .small()
                .text_color(cx.theme().muted_foreground),
            )
            .into_any_element()
    } else {
        Icon::new(LucideIcon::Server)
            .size(px(14.5))
            .text_color(cx.theme().muted_foreground)
            .into_any_element()
    };

    let env_pill = (!row.env_badge.is_empty()).then(|| {
        let (bg, fg) = macos_env_badge_colors(&row.env_badge, cx);
        div()
            .px_1p5()
            .rounded(px(4.5))
            .bg(bg)
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .child(row.env_badge)
    });

    h_flex()
        .id(SharedString::from(format!("host-row-{id}")))
        .pl(indent)
        .pr_2()
        .py_1p5()
        .gap_2()
        .items_center()
        .rounded(px(6.5))
        .cursor_pointer()
        .bg(if is_selected {
            cx.theme().list_active
        } else {
            cx.theme().transparent
        })
        .hover(|s| {
            if is_selected {
                s
            } else {
                s.bg(cx.theme().list_hover)
            }
        })
        .on_click(move |ev, window, cx| {
            ws_click.update(cx, |ws, cx| {
                ws.selected_sidebar_id = Some(id_click.clone());
                if is_folder {
                    ws.toggle_folder(&id_click, cx);
                } else if ev.click_count() >= 2 {
                    let opened = ws.connect_host_in_new_tab(&id_click, window, cx);
                    ws.drawer.finish_action(opened);
                } else {
                    cx.notify();
                }
            });
        })
        .context_menu(move |menu, window, cx| {
            track_drawer_context_menu(&ws_ctx, window, cx);
            if is_folder {
                let w_tabs = ws_ctx.clone();
                let fid_tabs = id_ctx.clone();
                let w_grid = ws_ctx.clone();
                let fid_grid = id_ctx.clone();
                let w_add = ws_ctx.clone();
                let fid_add = id_ctx.clone();
                let w_ren = ws_ctx.clone();
                let fid_ren = id_ctx.clone();
                let w_del = ws_ctx.clone();
                let fid_del = id_ctx.clone();
                menu.item(
                    PopupMenuItem::new("在多个新标签中打开整组")
                        .icon(LucideIcon::Layers)
                        .on_click(move |_, window, cx| {
                            w_tabs.update(cx, |ws, cx| {
                                let opened = ws.connect_hosts_in_tabs(
                                    std::slice::from_ref(&fid_tabs),
                                    window,
                                    cx,
                                );
                                ws.drawer.finish_action(opened);
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("在分屏网格中打开整组")
                        .icon(LucideIcon::LayoutGrid)
                        .on_click(move |_, window, cx| {
                            w_grid.update(cx, |ws, cx| {
                                let opened = ws.connect_hosts_in_grid(
                                    std::slice::from_ref(&fid_grid),
                                    window,
                                    cx,
                                );
                                ws.drawer.finish_action(opened);
                            });
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("在此分组新建主机…")
                        .icon(LucideIcon::Plus)
                        .on_click(move |_, window, cx| {
                            w_add.update(cx, |ws, cx| {
                                ws.open_host_dialog(None, Some(fid_add.clone()), window, cx)
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("重命名分组…")
                        .icon(LucideIcon::Pencil)
                        .on_click(move |_, window, cx| {
                            w_ren.update(cx, |ws, cx| {
                                ws.open_rename_folder_dialog(&fid_ren, window, cx)
                            });
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("删除分组…")
                        .icon(LucideIcon::Trash)
                        .on_click(move |_, window, cx| {
                            w_del.update(cx, |ws, cx| {
                                ws.confirm_delete_host_node(&fid_del, window, cx)
                            });
                        }),
                )
            } else {
                let w_conn = ws_ctx.clone();
                let hid1 = id_ctx.clone();
                let w_split = ws_ctx.clone();
                let hid2 = id_ctx.clone();
                let w_split_v = ws_ctx.clone();
                let hid2v = id_ctx.clone();
                let w_dep = ws_ctx.clone();
                let hid_dep = id_ctx.clone();
                let w_edit = ws_ctx.clone();
                let hid4 = id_ctx.clone();
                let w_clone = ws_ctx.clone();
                let hid5 = id_ctx.clone();
                let w_del = ws_ctx.clone();
                let hid6 = id_ctx.clone();

                menu.item(
                    PopupMenuItem::new("在新标签中连接")
                        .icon(LucideIcon::Terminal)
                        .on_click(move |_, window, cx| {
                            w_conn.update(cx, |ws, cx| {
                                let opened = ws.connect_host_in_new_tab(&hid1, window, cx);
                                ws.drawer.finish_action(opened);
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("在水平分屏中连接")
                        .icon(LucideIcon::Columns2)
                        .on_click(move |_, window, cx| {
                            w_split.update(cx, |ws, cx| {
                                let opened = ws.connect_host_in_split(&hid2, true, window, cx);
                                ws.drawer.finish_action(opened);
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("在垂直分屏中连接")
                        .icon(LucideIcon::Rows2)
                        .on_click(move |_, window, cx| {
                            w_split_v.update(cx, |ws, cx| {
                                let opened = ws.connect_host_in_split(&hid2v, false, window, cx);
                                ws.drawer.finish_action(opened);
                            });
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("部署 SSH 公钥到此主机…")
                        .icon(LucideIcon::KeyRound)
                        .on_click(move |_, window, cx| {
                            w_dep.update(cx, |ws, cx| {
                                ws.open_deploy_public_key_dialog(
                                    None,
                                    vec![hid_dep.clone()],
                                    window,
                                    cx,
                                )
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("编辑主机…")
                        .icon(LucideIcon::Pencil)
                        .on_click(move |_, window, cx| {
                            w_edit.update(cx, |ws, cx| {
                                ws.open_host_dialog(Some(hid4.clone()), None, window, cx)
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("克隆主机")
                        .icon(LucideIcon::Copy)
                        .on_click(move |_, _, cx| {
                            w_clone.update(cx, |ws, cx| ws.clone_host(&hid5, cx));
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("删除主机…")
                        .icon(LucideIcon::Trash)
                        .on_click(move |_, window, cx| {
                            w_del.update(cx, |ws, cx| {
                                ws.confirm_delete_host_node(&hid6, window, cx)
                            });
                        }),
                )
            }
        })
        .child(leading_visual)
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            div()
                                .truncate()
                                .text_xs()
                                .font_weight(if is_folder {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(cx.theme().foreground)
                                .child(row.name),
                        )
                        .children(env_pill),
                )
                .children((!row.subtitle.is_empty()).then(|| {
                    div()
                        .truncate()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_xs()
                        .text_color(cx.theme().muted_foreground.opacity(0.88))
                        .child(row.subtitle)
                })),
        )
        .into_any_element()
}

#[inline(never)]
fn render_hosts_list(
    workspace: Entity<MicaWorkspace>,
    rows: Vec<FlatHostRow>,
    selected_id: Option<String>,
    cx: &App,
) -> AnyElement {
    if rows.is_empty() {
        let ws = workspace;
        return v_flex()
            .py_10()
            .px_4()
            .gap_3()
            .items_center()
            .child(macos_squircle_badge(
                LucideIcon::Server,
                cx.theme().muted_foreground,
                34.0,
                8.5,
            ))
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("暂无主机资产"),
            )
            .child(
                Button::new("empty-add-ssh-host")
                    .tab_stop(false)
                    .secondary()
                    .xsmall()
                    .border_1()
                    .icon(LucideIcon::Plus)
                    .label("新建 SSH 主机")
                    .on_click(move |_, window, cx| {
                        ws.update(cx, |ws, cx| ws.open_host_dialog(None, None, window, cx));
                    }),
            )
            .into_any_element();
    }

    let items: Vec<AnyElement> = rows
        .into_iter()
        .map(|row| {
            let is_sel = selected_id.as_deref() == Some(row.id.as_str());
            render_host_row(workspace.clone(), row, is_sel, cx)
        })
        .collect();

    v_flex().gap_0p5().children(items).into_any_element()
}

#[inline(never)]
fn render_snippet_row(
    workspace: Entity<MicaWorkspace>,
    snip: SnippetItem,
    has_active_session: bool,
    active_tab_ssh_count: usize,
    all_connected_ssh_count: usize,
    cx: &App,
) -> AnyElement {
    let sid = snip.id.clone();
    let cmd_preview = snip
        .command
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    let cmd_copy = snip.command.clone();
    let ws_dbl = workspace.clone();
    let ws_ctx = workspace;
    let sid_dbl = sid.clone();
    let sid_ctx = sid.clone();

    h_flex()
        .id(SharedString::from(format!("snippet-row-{sid}")))
        .px_2p5()
        .py_1p5()
        .gap_2()
        .items_center()
        .rounded(px(6.5))
        .cursor_pointer()
        .hover(|s| s.bg(cx.theme().list_hover))
        .on_click(move |ev, window, cx| {
            if ev.click_count() >= 2 {
                ws_dbl.update(cx, |ws, cx| {
                    ws.send_snippet_to_scope(
                        &sid_dbl,
                        SnippetTargetScope::ActivePane,
                        true,
                        window,
                        cx,
                    )
                });
            }
        })
        .context_menu(move |menu, window, cx| {
            track_drawer_context_menu(&ws_ctx, window, cx);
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
            let c_copy = cmd_copy.clone();

            menu.item(
                PopupMenuItem::new("发送到当前面板")
                    .icon(LucideIcon::Send)
                    .disabled(!has_active_session)
                    .on_click(move |_, window, cx| {
                        w1.update(cx, |ws, cx| {
                            ws.send_snippet_to_scope(
                                &id1,
                                SnippetTargetScope::ActivePane,
                                true,
                                window,
                                cx,
                            )
                        });
                    }),
            )
            .item(
                PopupMenuItem::new(format!("发送到本标签 SSH 分屏 ({active_tab_ssh_count})"))
                    .icon(LucideIcon::Columns2)
                    .disabled(active_tab_ssh_count == 0)
                    .on_click(move |_, window, cx| {
                        w2.update(cx, |ws, cx| {
                            ws.send_snippet_to_scope(
                                &id2,
                                SnippetTargetScope::ActiveTabSshPanes,
                                true,
                                window,
                                cx,
                            )
                        });
                    }),
            )
            .item(
                PopupMenuItem::new(format!(
                    "广播到全部已连接 SSH ({all_connected_ssh_count} 台)"
                ))
                .icon(LucideIcon::Radio)
                .disabled(all_connected_ssh_count == 0)
                .on_click(move |_, window, cx| {
                    w3.update(cx, |ws, cx| {
                        ws.send_snippet_to_scope(
                            &id3,
                            SnippetTargetScope::AllConnectedSsh,
                            true,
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
                            ws.send_snippet_to_scope(
                                &id4,
                                SnippetTargetScope::ChooseSessions,
                                true,
                                window,
                                cx,
                            )
                        });
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new("复制命令")
                    .icon(LucideIcon::Copy)
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(c_copy.clone()));
                    }),
            )
            .item(
                PopupMenuItem::new("编辑片段…")
                    .icon(LucideIcon::Pencil)
                    .on_click(move |_, window, cx| {
                        w_edit.update(cx, |ws, cx| {
                            ws.open_snippet_dialog(Some(id_edit.clone()), window, cx)
                        });
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new("删除片段…")
                    .icon(LucideIcon::Trash)
                    .on_click(move |_, window, cx| {
                        w_del.update(cx, |ws, cx| ws.confirm_delete_snippet(&id_del, window, cx));
                    }),
            )
        })
        .child(
            Icon::new(LucideIcon::Code)
                .size(px(14.5))
                .text_color(cx.theme().muted_foreground),
        )
        .child(
            v_flex()
                .min_w_0()
                .flex_1()
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(cx.theme().foreground)
                        .child(snip.title),
                )
                .child(
                    div()
                        .truncate()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_xs()
                        .text_color(cx.theme().muted_foreground.opacity(0.88))
                        .child(cmd_preview),
                ),
        )
        .into_any_element()
}

#[inline(never)]
fn render_snippets_list(
    workspace: Entity<MicaWorkspace>,
    snippets: Vec<SnippetItem>,
    has_active_session: bool,
    active_tab_ssh_count: usize,
    all_connected_ssh_count: usize,
    cx: &App,
) -> AnyElement {
    if snippets.is_empty() {
        return v_flex()
            .py_10()
            .px_4()
            .gap_2()
            .items_center()
            .child(macos_squircle_badge(
                LucideIcon::Code,
                cx.theme().muted_foreground,
                34.0,
                8.5,
            ))
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("暂无命令片段，点击右上角「+」新建"),
            )
            .into_any_element();
    }

    let items: Vec<AnyElement> = snippets
        .into_iter()
        .map(|s| {
            render_snippet_row(
                workspace.clone(),
                s,
                has_active_session,
                active_tab_ssh_count,
                all_connected_ssh_count,
                cx,
            )
        })
        .collect();
    v_flex().gap_0p5().children(items).into_any_element()
}

#[inline(never)]
fn render_key_row(
    workspace: Entity<MicaWorkspace>,
    entry: KeychainEntry,
    cx: &App,
) -> AnyElement {
    let kid = entry.id.clone();
    let pub_key = entry.public_key_openssh.clone();
    let is_ssh_key = entry.kind == KeychainKind::SshKey && pub_key.is_some();
    let ws_dbl = workspace.clone();
    let ws_ctx = workspace;
    let id_dbl = kid.clone();
    let id_ctx = kid.clone();

    let subtitle = if entry.username.is_empty() {
        entry
            .algorithm
            .clone()
            .unwrap_or_else(|| entry.kind.label().to_string())
    } else {
        format!("{} · {}", entry.kind.label(), entry.username)
    };

    let icon = match entry.kind {
        KeychainKind::PasswordIdentity => LucideIcon::User,
        KeychainKind::SshKey => LucideIcon::KeyRound,
    };

    h_flex()
        .id(SharedString::from(format!("keychain-row-{kid}")))
        .px_2p5()
        .py_1p5()
        .gap_2()
        .items_center()
        .rounded(px(6.5))
        .cursor_pointer()
        .hover(|s| s.bg(cx.theme().list_hover))
        .on_click(move |ev, window, cx| {
            if ev.click_count() >= 2 {
                ws_dbl.update(cx, |ws, cx| {
                    ws.open_keychain_dialog(Some(id_dbl.clone()), window, cx)
                });
            }
        })
        .context_menu(move |menu, window, cx| {
            track_drawer_context_menu(&ws_ctx, window, cx);
            let w_e = ws_ctx.clone();
            let id_e = id_ctx.clone();
            let w_dep = ws_ctx.clone();
            let id_dep = id_ctx.clone();
            let w_d = ws_ctx.clone();
            let id_d = id_ctx.clone();
            let pub_copy = pub_key.clone();

            let m = menu.item(
                PopupMenuItem::new("编辑凭据…")
                    .icon(LucideIcon::Pencil)
                    .on_click(move |_, window, cx| {
                        w_e.update(cx, |ws, cx| {
                            ws.open_keychain_dialog(Some(id_e.clone()), window, cx)
                        });
                    }),
            );
            let m = if is_ssh_key {
                m.item(
                    PopupMenuItem::new("复制 .pub 公钥")
                        .icon(LucideIcon::Copy)
                        .on_click(move |_, _, cx| {
                            if let Some(ref p) = pub_copy {
                                cx.write_to_clipboard(ClipboardItem::new_string(p.clone()));
                            }
                        }),
                )
                .item(
                    PopupMenuItem::new("部署公钥到主机 (ssh-copy-id)…")
                        .icon(LucideIcon::Send)
                        .on_click(move |_, window, cx| {
                            w_dep.update(cx, |ws, cx| {
                                ws.open_deploy_public_key_dialog(
                                    Some(id_dep.clone()),
                                    Vec::new(),
                                    window,
                                    cx,
                                )
                            });
                        }),
                )
            } else {
                m
            };
            m.separator().item(
                PopupMenuItem::new("删除凭据…")
                    .icon(LucideIcon::Trash)
                    .on_click(move |_, window, cx| {
                        w_d.update(cx, |ws, cx| ws.confirm_delete_keychain(&id_d, window, cx));
                    }),
            )
        })
        .child(
            Icon::new(icon)
                .size(px(14.5))
                .text_color(cx.theme().muted_foreground),
        )
        .child(
            v_flex()
                .min_w_0()
                .flex_1()
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(cx.theme().foreground)
                        .child(entry.name),
                )
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground.opacity(0.88))
                        .child(subtitle),
                ),
        )
        .into_any_element()
}

#[inline(never)]
fn render_keys_list(
    workspace: Entity<MicaWorkspace>,
    keychain: Vec<KeychainEntry>,
    cx: &App,
) -> AnyElement {
    if keychain.is_empty() {
        return v_flex()
            .py_10()
            .px_4()
            .gap_2()
            .items_center()
            .child(macos_squircle_badge(
                LucideIcon::KeyRound,
                cx.theme().muted_foreground,
                34.0,
                8.5,
            ))
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("暂无身份或密钥，点击右上角「+」新建或生成"),
            )
            .into_any_element();
    }

    let items: Vec<AnyElement> = keychain
        .into_iter()
        .map(|k| render_key_row(workspace.clone(), k, cx))
        .collect();
    v_flex().gap_0p5().children(items).into_any_element()
}
