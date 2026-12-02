#![cfg(target_os = "linux")]

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::component::{ActiveTheme as _, TitleBar, WindowExt as _};
use gpui_kit::{
    App, AppContext as _, AsyncWindowContext, Bounds, ElementId, Entity, Hsla, Keystroke,
    Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, PlatformInput,
    Point, ScrollDelta, ScrollEvent, Window, WindowBounds, WindowOptions, point, px, size,
};
use mica_term_gpui::domain::{
    CredentialStore as _, DEFAULT_DARK_THEME_ID, DEFAULT_LIGHT_THEME_ID, HostNode,
    MemoryCredentialStore, NEUTRAL_DARK_THEME_ID, NEUTRAL_LIGHT_THEME_ID, SshAuthConfig,
    SshHostConfig, SshProxyConfig,
};
use mica_term_gpui::storage::{AppPaths, WorkspaceStore};
use mica_term_gpui::ui::modals::{
    SettingsTab, SyncSettingsView, dialog_button_bounds, open_confirm_dialog, open_logs_modal,
    open_remote_editor_dialog, open_settings_modal_at, open_theme_editor_dialog,
    open_vscode_variants_dialog,
};
use mica_term_gpui::ui::theme::{apply_theme_specs, terminal_tab_chrome};
use mica_term_gpui::ui::theme_catalog::{
    ThemeRegistry, builtin_default_dark, builtin_default_light, builtin_themes, contrast_ratio,
    relative_luminance,
};
use mica_term_gpui::ui::vscode_theme::FetchedVsCodeExtension;
use mica_term_gpui::ui::workspace::{PaneLayoutNode, TabSplitAxis};
use mica_term_gpui::ui::{MicaWorkspace, register_bundled_fonts, register_keybindings};

use mica_term_gpui::{sftp, ssh};
#[path = "support/clipboard_platform.rs"]
mod clipboard_platform;
#[path = "support/git.rs"]
mod git_peer;
#[path = "support/sftp.rs"]
mod sftp_peer;

struct TestDirectory(PathBuf);

impl Drop for TestDirectory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).expect("remove settings test data");
    }
}

fn rgb(color: Hsla) -> u32 {
    let color = color.to_rgb();
    let [r, g, b] = [color.r, color.g, color.b].map(|v| (v * 255.).round() as u8);
    u32::from_be_bytes([0, r, g, b])
}

fn click(position: Point<Pixels>, window: &mut Window, cx: &mut App) {
    click_button(MouseButton::Left, position, window, cx);
}

fn click_button(button: MouseButton, position: Point<Pixels>, window: &mut Window, cx: &mut App) {
    window.dispatch_event(
        PlatformInput::MouseDown(MouseDownEvent {
            position,
            button,
            click_count: 1,
            ..Default::default()
        }),
        cx,
    );
    window.dispatch_event(
        PlatformInput::MouseUp(MouseUpEvent {
            position,
            button,
            click_count: 1,
            ..Default::default()
        }),
        cx,
    );
}

fn draw_and_close(window: &mut Window, cx: &mut App) {
    assert!(window.has_active_dialog(cx));
    window.refresh();
    window.draw(cx).clear(cx);
    window.close_dialog(cx);
    assert!(!window.has_active_dialog(cx));
}

fn drag(
    start: Point<Pixels>,
    moves: &[Point<Pixels>],
    modifiers: Modifiers,
    window: &mut Window,
    cx: &mut App,
) {
    window.dispatch_event(
        PlatformInput::MouseDown(MouseDownEvent {
            position: start,
            button: MouseButton::Left,
            click_count: 1,
            modifiers,
            ..Default::default()
        }),
        cx,
    );
    for &position in moves {
        window.dispatch_event(
            PlatformInput::MouseMove(MouseMoveEvent {
                position,
                pressed_button: Some(MouseButton::Left),
                modifiers,
            }),
            cx,
        );
        window.refresh();
        window.draw(cx).clear(cx);
    }
    window.dispatch_event(
        PlatformInput::MouseUp(MouseUpEvent {
            position: *moves.last().unwrap(),
            button: MouseButton::Left,
            click_count: 1,
            modifiers,
            ..Default::default()
        }),
        cx,
    );
}

#[test]
fn sftp_marquee_merges_against_the_press_and_leaves_external_drags_alone() {
    use gpui_kit::{ExternalPaths, FileDropEvent};
    use mica_term_gpui::sftp::{RemoteEntry, RemoteEntryKind};
    use mica_term_gpui::ui::sftp_panel::{SftpBindingKey, SftpPanelView, SftpTarget};

    let dir =
        TestDirectory(std::env::temp_dir().join(format!("mica-marquee-{}", uuid::Uuid::new_v4())));
    std::fs::create_dir(&dir.0).unwrap();
    let upload = dir.0.join("upload.txt");
    std::fs::write(&upload, b"upload fixture").unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let service = rt.block_on(sftp_peer::binding(&dir.0.join("known_hosts")));
    gpui_kit::platform::headless()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let (handle, panel) = gpui_kit::open_window(Default::default(), cx, |_, cx| {
                cx.new(|_| {
                    SftpPanelView::new(
                        false,
                        true,
                        String::new(),
                        14.,
                        dir.0.clone(),
                        rt.handle().clone(),
                    )
                })
            })
            .unwrap();
            let edge = handle
                .update(cx, |_, window, cx| {
                    window.resize(size(px(344.), px(460.)));
                    window.bounds_changed(cx);
                    panel.update(cx, |p, cx| {
                        let target = SftpTarget {
                            binding: SftpBindingKey {
                                session_id: "fixture".into(),
                                conn_epoch: 1,
                            },
                            dir: "/files".into(),
                            session_label: "fixture".into(),
                        };
                        p.sync_session(true, Some((service, target)), Some(window), cx);
                        // Tokio is paused while the window handles input. Use a deterministic
                        // directory snapshot with the panel's normal connected hit targets.
                        p.entries = (0..5)
                            .map(|i| RemoteEntry {
                                name: format!("file-{i}"),
                                path: format!("/files/{i}"),
                                kind: RemoteEntryKind::File,
                                points_to_dir: false,
                                size_bytes: Some(1024),
                                modified_unix: None,
                                permissions: "-rw-r--r--".into(),
                                raw_mode: Some(0o100644),
                                uid: Some(1000),
                                gid: Some(1000),
                                owner: None,
                                group: None,
                            })
                            .collect();
                        p.loading = false;
                        cx.notify();
                    });
                    window.refresh();
                    window.draw(cx).clear(cx);
                    let rows: Vec<_> = panel
                        .read(cx)
                        .marquee
                        .item_bounds
                        .borrow()
                        .iter()
                        .map(|(_, b)| *b)
                        .collect();
                    assert_eq!(rows.len(), 5);
                    assert!(rows.iter().all(|r| r.size.height == px(30.)));
                    let order = panel.read(cx).ordered_entry_paths();
                    let check = |indices: &[usize], cx: &App| {
                        let expected: Vec<_> = indices.iter().map(|&i| order[i].clone()).collect();
                        assert_eq!(panel.read(cx).selection.ordered_selected(&order), expected);
                    };
                    let left = |i: usize| point(rows[i].left() + px(32.), rows[i].center().y);
                    let right = |i: usize| point(rows[i].right() - px(52.), rows[i].center().y);
                    let shift = Modifiers {
                        shift: true,
                        ..Default::default()
                    };
                    let ctrl = Modifiers {
                        control: true,
                        ..Default::default()
                    };
                    drag(left(1), &[right(2)], Modifiers::default(), window, cx);
                    check(&[1, 2], cx);
                    drag(right(4), &[left(3)], shift, window, cx);
                    check(&[1, 2, 3, 4], cx);
                    drag(left(2), &[right(4), right(2)], ctrl, window, cx);
                    check(&[1, 3, 4], cx);

                    let download = point(rows[1].right() - px(20.), rows[1].center().y);
                    window.dispatch_event(
                        PlatformInput::MouseMove(MouseMoveEvent {
                            position: download,
                            ..Default::default()
                        }),
                        cx,
                    );
                    window.refresh();
                    window.draw(cx).clear(cx);
                    drag(download, &[right(4)], Modifiers::default(), window, cx);
                    check(&[1, 3, 4], cx);

                    // Start and end in the blank hit area, forcing GPUI's synthetic blank click.
                    let blank = point(left(0).x, rows[4].bottom() + px(34.));
                    drag(blank, &[right(3), blank], shift, window, cx);
                    check(&[1, 3, 4], cx);
                    panel.update(cx, |p, _| p.error_message = Some("prior file error".into()));
                    window.dispatch_event(
                        PlatformInput::FileDrop(FileDropEvent::Entered {
                            position: left(0),
                            paths: ExternalPaths([upload].into_iter().collect()),
                        }),
                        cx,
                    );
                    window.dispatch_event(
                        PlatformInput::FileDrop(FileDropEvent::Pending { position: right(4) }),
                        cx,
                    );
                    assert!(cx.has_active_drag());
                    check(&[1, 3, 4], cx);
                    window.dispatch_event(
                        PlatformInput::FileDrop(FileDropEvent::Submit { position: right(4) }),
                        cx,
                    );
                    assert!(!cx.has_active_drag());
                    // The upload handler clears the previous operation error as it accepts the paths.
                    assert!(panel.read(cx).error_message.is_none());
                    check(&[1, 3, 4], cx);
                    click(blank, window, cx);
                    check(&[], cx);

                    panel.update(cx, |p, cx| {
                        let file = p.entries[0].clone();
                        p.entries.extend((5..20).map(|i| RemoteEntry {
                            name: format!("file-{i}"),
                            path: format!("/files/{i}"),
                            ..file.clone()
                        }));
                        cx.notify();
                    });
                    window.refresh();
                    window.draw(cx).clear(cx);
                    let viewport = panel.read(cx).marquee.viewport_bounds.get().unwrap();
                    let edge = point(right(0).x, viewport.bottom() - px(3.));
                    window.dispatch_event(
                        PlatformInput::MouseDown(MouseDownEvent {
                            position: left(0),
                            button: MouseButton::Left,
                            click_count: 1,
                            ..Default::default()
                        }),
                        cx,
                    );
                    window.dispatch_event(
                        PlatformInput::MouseMove(MouseMoveEvent {
                            position: edge,
                            pressed_button: Some(MouseButton::Left),
                            ..Default::default()
                        }),
                        cx,
                    );
                    assert!(!panel.read(cx).selection.contains("/files/19"));
                    edge
                })
                .unwrap();
            cx.spawn(async move |cx| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(16))
                        .await;
                    let finished = handle
                        .update(cx, |_, window, cx| {
                            window.refresh();
                            window.draw(cx).clear(cx);
                            if !panel.read(cx).selection.contains("/files/19") {
                                return false;
                            }
                            assert!(panel.read(cx).marquee.scroll_handle.offset().y < px(-30.));
                            window.dispatch_event(
                                PlatformInput::MouseUp(MouseUpEvent {
                                    position: edge,
                                    button: MouseButton::Left,
                                    click_count: 1,
                                    ..Default::default()
                                }),
                                cx,
                            );
                            let p = panel.read(cx);
                            assert_eq!(
                                p.selection.ordered_selected(&p.ordered_entry_paths()),
                                p.ordered_entry_paths()
                            );
                            true
                        })
                        .unwrap();
                    if finished {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "a stationary pointer at the bottom must extend selection"
                    );
                }
                drop(rt);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
}

#[test]
fn settings_and_business_dialogs_render_with_readable_chrome() {
    let path = std::env::temp_dir().join(format!("mica-settings-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&path).unwrap();
    let dir = TestDirectory(path);
    let paths = AppPaths::from_root(&dir.0).unwrap();
    let store = WorkspaceStore::open(&paths.db_path).unwrap();
    let mut snapshot = store.load_snapshot().unwrap();
    let folder = HostNode::new_folder("开发", None);
    let host = HostNode::new_host(
        "测试主机",
        Some(folder.id.clone()),
        SshHostConfig {
            host: "example.invalid".into(),
            port: 2222,
            auth: SshAuthConfig::PrivateKeyInline,
            proxy: SshProxyConfig::Socks5 {
                host: "localhost".into(),
                port: 1081,
                username: None,
            },
            ..Default::default()
        },
    );
    let host_id = host.id.clone();
    snapshot.hosts.nodes.extend([folder, host]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    gpui_kit::platform::headless()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            register_keybindings(cx);
            register_bundled_fonts(cx);
            let system_font = cx.theme().font_family.clone();
            for spec in builtin_themes() {
                apply_theme_specs(&spec, &spec, None, cx);
                let theme = cx.theme();
                assert_eq!(theme.font_family, system_font);
                assert!(!theme.focus_ring);
                assert_eq!((theme.radius, theme.radius_lg), (px(6.), px(10.)));
                assert_eq!(theme.overlay.a, if spec.dark { 0.56 } else { 0.30 });
                for bg in [
                    theme.title_bar,
                    theme.sidebar,
                    theme.background,
                    theme.popover,
                    theme.button,
                    theme.button_hover,
                    theme.button_active,
                ] {
                    assert!(
                        contrast_ratio(rgb(theme.foreground), rgb(bg)) >= 4.5,
                        "foreground on {}",
                        spec.id
                    );
                    assert!(
                        contrast_ratio(rgb(theme.muted_foreground), rgb(bg)) >= 4.5,
                        "{}",
                        spec.id
                    );
                    assert!(
                        contrast_ratio(rgb(bg.blend(theme.ring)), rgb(bg)) >= 3.,
                        "focus on {}",
                        spec.id
                    );
                }
                if spec.id == DEFAULT_LIGHT_THEME_ID {
                    assert_eq!(rgb(theme.sidebar), 0xECEEF2);
                    assert_eq!(rgb(theme.background), 0xFAFAFC);
                    assert_eq!(rgb(theme.popover), 0xFFFFFF);
                    assert!(
                        relative_luminance(rgb(theme.button))
                            < relative_luminance(rgb(theme.popover))
                    );
                } else if spec.id == DEFAULT_DARK_THEME_ID {
                    assert_eq!(rgb(theme.background), 0x12141A);
                    for bg in [theme.background, theme.sidebar] {
                        assert!(
                            relative_luminance(rgb(bg)) < relative_luminance(rgb(theme.popover))
                        );
                    }
                    assert!(
                        relative_luminance(rgb(theme.popover))
                            < relative_luminance(rgb(theme.button))
                    );
                }

                let tab_chrome = terminal_tab_chrome(cx);
                let eff_active_bg = theme.title_bar.blend(tab_chrome.active_bg);
                let eff_active_fg = eff_active_bg.blend(tab_chrome.active_fg);
                let eff_inactive_fg = theme.title_bar.blend(tab_chrome.inactive_fg);
                assert!(
                    contrast_ratio(rgb(eff_active_fg), rgb(eff_active_bg)) >= 4.5,
                    "active tab contrast on {}",
                    spec.id
                );
                assert!(
                    contrast_ratio(rgb(eff_inactive_fg), rgb(theme.title_bar)) >= 4.5,
                    "inactive tab contrast on {}",
                    spec.id
                );
                if spec.dark {
                    assert!(
                        relative_luminance(rgb(eff_active_bg))
                            > relative_luminance(rgb(theme.title_bar)),
                        "dark active tab should lift above title_bar on {}",
                        spec.id
                    );
                } else {
                    assert!(
                        relative_luminance(rgb(eff_active_bg))
                            >= relative_luminance(rgb(theme.title_bar)),
                        "light active tab should stay bright on {}",
                        spec.id
                    );
                }
            }
            let bounds = Bounds::centered(None, size(px(1320.), px(820.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..TitleBar::window_options()
            };
            let (handle, workspace) = gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    MicaWorkspace::new(
                        paths.clone(),
                        store,
                        snapshot,
                        Arc::new(MemoryCredentialStore::default()),
                        runtime.handle().clone(),
                        window,
                        cx,
                    )
                })
            })
            .unwrap();
            for (w, h, modal_w, modal_h) in [(1320., 820., 1080., 688.), (880., 560., 774.4, 500.)]
            {
                handle
                    .update(cx, |_, window, cx| {
                        let viewport = size(px(w), px(h));
                        window.resize(viewport);
                        window.bounds_changed(cx);
                        assert_eq!(window.viewport_size(), viewport);
                        for dark in [w != 1320., w == 1320.] {
                            workspace.update(cx, |ws, cx| ws.set_dark_mode(dark, window, cx));
                            for tab in [
                                SettingsTab::Themes,
                                SettingsTab::General,
                                SettingsTab::Shortcuts,
                                SettingsTab::Sync,
                            ] {
                                open_settings_modal_at(
                                    workspace.clone(),
                                    paths.clone(),
                                    tab,
                                    window,
                                    cx,
                                );
                                assert!(window.has_active_dialog(cx));
                                window.refresh();
                                window.draw(cx).clear(cx);
                                let top = (h - modal_h) / 2.;
                                let right = (w + modal_w) / 2.;
                                click(point(px(right - 52.), px(top + 20.)), window, cx);
                                assert!(window.has_active_dialog(cx), "header inside {tab:?}");
                                click(point(px(right - 20.), px(top + 20.)), window, cx);
                                assert!(!window.has_active_dialog(cx), "close {tab:?} at {w}×{h}");
                            }
                        }
                        for id in [None, Some(host_id.clone())] {
                            workspace
                                .update(cx, |ws, cx| ws.open_host_dialog(id, None, window, cx));
                            draw_and_close(window, cx);
                        }
                        workspace.update(cx, |ws, cx| ws.open_keychain_dialog(None, window, cx));
                        draw_and_close(window, cx);
                        workspace.update(cx, |ws, cx| ws.open_snippet_dialog(None, window, cx));
                        draw_and_close(window, cx);
                        workspace.update(cx, |ws, cx| ws.open_folder_dialog(None, window, cx));
                        draw_and_close(window, cx);
                        open_confirm_dialog(
                            "删除主机",
                            "确认删除此主机？",
                            "删除",
                            window,
                            cx,
                            |_, _| {},
                        );
                        draw_and_close(window, cx);
                        open_remote_editor_dialog(
                            "empty.txt",
                            "/empty.txt",
                            "",
                            "",
                            14.,
                            window,
                            cx,
                            |_, _| panic!("opening the editor must not save the file"),
                        );
                        draw_and_close(window, cx);
                        open_logs_modal(paths.clone(), window, cx);
                        draw_and_close(window, cx);
                    })
                    .unwrap();
            }
            cx.spawn(async |cx| cx.update(|cx| cx.quit())).detach();
        });
}

#[test]
fn rex_tabs_splits_floating_and_header_invariants() {
    let path = std::env::temp_dir().join(format!("mica-rex-ui-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&path).unwrap();
    let dir = TestDirectory(path);
    let paths = AppPaths::from_root(&dir.0).unwrap();
    let store = WorkspaceStore::open(&paths.db_path).unwrap();
    let mut snapshot = store.load_snapshot().unwrap();
    let cred_store = Arc::new(MemoryCredentialStore::default());
    let host = HostNode::new_host(
        "生产节点-B",
        None,
        SshHostConfig {
            host: "127.0.0.1".into(),
            port: 1,
            user: "ops".into(),
            auth: SshAuthConfig::Password,
            ..Default::default()
        },
    );
    let host_id = host.id.clone();
    let mut secret = mica_term_gpui::domain::SecretPayload::default();
    secret.password = Some("secret".into());
    cred_store
        .put_payload(&mica_term_gpui::domain::host_secret_key(&host_id), &secret)
        .unwrap();
    snapshot.hosts.nodes.push(host);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    gpui_kit::platform::headless()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            register_keybindings(cx);
            register_bundled_fonts(cx);

            let bounds = Bounds::centered(None, size(px(1320.), px(820.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..TitleBar::window_options()
            };
            let (handle, workspace) = gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    MicaWorkspace::new(
                        paths.clone(),
                        store,
                        snapshot,
                        cred_store,
                        runtime.handle().clone(),
                        window,
                        cx,
                    )
                })
            })
            .unwrap();

            let redraw = |cx: &mut App| {
                handle
                    .update(cx, |_, window, cx| {
                        window.refresh();
                        window.draw(cx).clear(cx);
                    })
                    .unwrap();
            };
            let click_in_window = |pos: Point<Pixels>, cx: &mut App| {
                handle
                    .update(cx, |_, window, cx| {
                        click(pos, window, cx);
                    })
                    .unwrap();
            };

            handle.update(cx, |_, window, cx| {
                window.resize(size(px(1320.), px(820.)));
                window.bounds_changed(cx);
            }).unwrap();
            redraw(cx);
            let anchors = |cx: &App| {
                let ws = workspace.read(cx);
                [ws.left_vault_btn_bounds().unwrap(), ws.left_launcher_btn_bounds().unwrap()]
            };
            assert!(workspace.read(cx).tabs.is_empty());
            let zero_tab_anchors = anchors(cx);
            assert!(zero_tab_anchors.iter().all(|b| b.size == size(px(28.), px(28.))));
            let launch_local = |cx: &mut App| {
                let count = workspace.read(cx).tabs.len();
                click_in_window(anchors(cx)[1].center(), cx);
                redraw(cx);
                assert!(workspace.read(cx).launcher.open);
                handle.update(cx, |_, window, cx| {
                    window.dispatch_keystroke(gpui_kit::Keystroke::parse("enter").unwrap(), cx);
                }).unwrap();
                redraw(cx);
                assert!(!workspace.read(cx).launcher.open);
                assert_eq!(workspace.read(cx).tabs.len(), count + 1);
                let tab = workspace.read(cx).tabs.last().unwrap();
                assert_eq!(workspace.read(cx).active_tab_id.as_ref(), Some(&tab.id));
                assert!(!tab.active_pane.read(cx).session.read(cx).is_ssh());
                assert_eq!(anchors(cx), zero_tab_anchors);
            };
            launch_local(cx);

            let strip_b = workspace.read(cx).tab_strip_scroll_handle().bounds();
            assert!(
                f32::from(strip_b.size.width) > 40.0 && f32::from(strip_b.size.width) < 250.0,
                "1 tab strip must hug tab width instead of stretching full width, got {:?}",
                strip_b
            );
            assert_eq!(
                workspace.read(cx).tab_strip_scroll_handle().max_offset().x,
                px(0.0)
            );

            launch_local(cx);

            let active_pane_2 = workspace.read(cx).tabs[1].active_pane.clone();
            handle
                .update(cx, |_, window, cx| {
                    assert!(
                        gpui_kit::Focusable::focus_handle(&active_pane_2, cx).is_focused(window)
                    );
                })
                .unwrap();
            click_in_window(workspace.read(cx).titlebar_drag_bounds().unwrap().center(), cx);
            redraw(cx);
            assert_eq!(workspace.read(cx).tabs.len(), 2);
            handle
                .update(cx, |_, window, cx| {
                    assert!(
                        gpui_kit::Focusable::focus_handle(&active_pane_2, cx).is_focused(window),
                        "clicking empty titlebar drag space must not steal terminal focus or trigger root track_focus"
                    );
                })
                .unwrap();

            let background = workspace.read(cx).tabs[0].id.clone();
            let first_tab_id = workspace.read(cx).tabs[1].id.clone();
            let tab_center = workspace.read(cx).tab_strip_scroll_handle().bounds_for_item(0).unwrap().center();
            handle.update(cx, |_, window, cx| click_button(MouseButton::Middle, tab_center, window, cx)).unwrap();
            redraw(cx);
            assert_eq!(workspace.read(cx).tabs.len(), 1);
            assert_ne!(workspace.read(cx).tabs[0].id, background);
            assert_eq!(workspace.read(cx).active_tab_id.as_ref(), Some(&first_tab_id));
            assert_eq!(anchors(cx), zero_tab_anchors);
            handle.update(cx, |_, window, cx| {
                assert!(gpui_kit::Focusable::focus_handle(&active_pane_2, cx).is_focused(window));
            }).unwrap();

            // 2. Single pane has no close button (rightmost action is `pane-split-v`, NOT `close-pane`)
            //    and terminal grid sits strictly below the 28px header
            let pane_a = workspace.read(cx).tabs[0].active_pane.clone();
            assert_eq!(pane_a.read(cx).pane_count_in_tab, 1);
            let header_a = pane_a.read(cx).last_header_bounds().unwrap();
            let grid_a = pane_a.read(cx).last_grid_bounds().unwrap();
            assert_eq!(f32::from(header_a.size.height), 28.0);
            assert!(
                f32::from(grid_a.origin.y) >= f32::from(header_a.bottom()),
                "terminal grid ({:?}) must not overlap 28px pane header ({:?})",
                grid_a,
                header_a
            );
            assert!(!workspace.read(cx).settings.tint_ui_with_theme);
            for (shell_id, terminal_id) in [
                (NEUTRAL_DARK_THEME_ID, DEFAULT_LIGHT_THEME_ID),
                (NEUTRAL_LIGHT_THEME_ID, DEFAULT_DARK_THEME_ID),
            ] {
                let themes = builtin_themes();
                let chrome = themes.iter().find(|t| t.id == shell_id).unwrap();
                let terminal = themes.iter().find(|t| t.id == terminal_id).unwrap();
                handle.update(cx, |_, window, cx| {
                    workspace.update(cx, |ws, cx| ws.select_theme(terminal_id, window, cx));
                    apply_theme_specs(chrome, terminal, Some(window), cx);
                }).unwrap();
                redraw(cx);
                let pane = pane_a.read(cx);
                let (bg, title, secondary) = pane.header_colors();
                assert_eq!(rgb(bg), terminal.term_bg);
                assert_eq!(cx.theme().mode.is_dark(), chrome.dark);
                assert_ne!(chrome.dark, terminal.dark);
                assert_eq!(pane.last_header_bounds().unwrap(), header_a);
                for ink in [title, secondary] {
                    assert!(contrast_ratio(rgb(bg), rgb(bg.blend(ink))) >= 4.5, "{shell_id} / {terminal_id}");
                }
            }
            // Clicking rightmost header button on a single pane triggers `pane-split-v` (splits to 2 panes),
            // proving `close-pane` is absent when `pane_count == 1`; then clicking that exact same rightmost
            // slot on the 2-pane header hits `close-pane` and restores back to 1 pane!
            click_in_window(
                point(header_a.right() - px(19.0), header_a.origin.y + px(14.0)),
                cx,
            );
            redraw(cx);
            redraw(cx);
            assert_eq!(
                workspace.read(cx).tabs.len(),
                1,
                "single pane must not close the tab when clicking rightmost header button"
            );
            assert_eq!(
                workspace.read(cx).tabs[0].panes().len(),
                2,
                "rightmost button on single-pane header should be vertical split"
            );
            let temp_split_pane = workspace.read(cx).tabs[0].active_pane.clone();
            let temp_header = temp_split_pane.read(cx).last_header_bounds().unwrap();
            click_in_window(
                point(temp_header.right() - px(19.0), temp_header.origin.y + px(14.0)),
                cx,
            );
            redraw(cx);
            assert_eq!(
                workspace.read(cx).tabs[0].panes(),
                vec![pane_a.clone()],
                "rightmost button on multi-pane header should close the split pane back to 1 pane"
            );

            // 3. Overflowing 15 tabs shrinks horizontally, scrolls to newest tab, and keeps right toolbar intact
            handle
                .update(cx, |_, window, cx| {
                    for _ in 0..14 {
                        workspace.update(cx, |ws, cx| ws.open_local_shell_tab(window, cx));
                    }
                })
                .unwrap();
            redraw(cx);
            assert_eq!(workspace.read(cx).tabs.len(), 15);
            assert_eq!(anchors(cx), zero_tab_anchors);
            let strip_15 = workspace.read(cx).tab_strip_scroll_handle().bounds();
            let max_off_15 = workspace.read(cx).tab_strip_scroll_handle().max_offset();
            let cur_off_15 = workspace.read(cx).tab_strip_scroll_handle().offset();
            assert!(
                strip_15.right() <= workspace.read(cx).titlebar_drag_bounds().unwrap().left(),
                "15-tab strip must shrink so drag space and the right toolbar fit inside 1320px: {:?}",
                strip_15
            );
            assert!(
                f32::from(max_off_15.x) > 200.0,
                "15 tabs must be horizontally scrollable, got max_offset {:?}",
                max_off_15
            );
            assert!(
                f32::from(cur_off_15.x) < -100.0,
                "opening 15th tab must auto-scroll tab strip into view, got offset {:?}",
                cur_off_15
            );

            handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |ws, cx| ws.close_other_tabs(&first_tab_id, window, cx));
                })
                .unwrap();
            redraw(cx);

            assert_eq!(workspace.read(cx).tabs.len(), 1);
            assert_eq!(anchors(cx), zero_tab_anchors);

            // 4. Split horizontally with SSH host -> 6px shell gap & hover-target split clones target
            handle
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |ws, cx| {
                        ws.connect_host_in_split(&host_id, true, window, cx);
                    });
                })
                .unwrap();
            redraw(cx);
            redraw(cx);

            let pane_b = workspace.read(cx).tabs[0].active_pane.clone();
            assert_ne!(pane_a, pane_b);
            assert!(pane_b.read(cx).session.read(cx).is_ssh());

            let header_a_split = pane_a.read(cx).last_header_bounds().unwrap();
            let header_b_split = pane_b.read(cx).last_header_bounds().unwrap();
            // Inner header gap = 1px right border of card A + 6px shell gap + 1px left border of card B = 8px
            let inner_header_gap = f32::from(header_b_split.origin.x - header_a_split.right());
            assert!(
                (7.5..=8.5).contains(&inner_header_gap),
                "expected 6px outer shell gap (8px between inner header boxes), got {inner_header_gap} (a={header_a_split:?}, b={header_b_split:?})"
            );

            // Activate local `pane_a`, then split non-active SSH `pane_b` -> new pane C must clone SSH `pane_b`
            handle
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |ws, cx| ws.activate_pane(&pane_a, Some(window), cx));
                    workspace.update(cx, |ws, cx| {
                        ws.split_pane(&pane_b, TabSplitAxis::Vertical, window, cx);
                    });
                })
                .unwrap();
            // Draw 2 frames so newly mounted `v_resizable` settles its container bounds
            redraw(cx);
            redraw(cx);

            let pane_c = workspace.read(cx).tabs[0].active_pane.clone();
            assert_eq!(workspace.read(cx).tabs[0].panes().len(), 3);
            assert!(
                pane_c.read(cx).session.read(cx).is_ssh(),
                "splitting hovered non-active SSH pane B must clone B, not active local pane A"
            );

            // Real hit-test on `close-pane` button in `pane_c`'s 28px header (flushes `TerminalPaneEvent::CloseRequested`)
            let header_c = pane_c.read(cx).last_header_bounds().unwrap();
            click_in_window(
                point(header_c.right() - px(19.0), header_c.origin.y + px(14.0)),
                cx,
            );
            redraw(cx);
            assert_eq!(
                workspace.read(cx).tabs[0].panes().len(),
                2,
                "clicking top-right X button on split pane header must close that split pane (header_c={header_c:?})"
            );

            // 5. Unequal split ratio -> Maximize -> Restore preserves custom `Entity<ResizableState>` proportions
            let split_state_before = match &workspace.read(cx).tabs[0].root {
                PaneLayoutNode::Split { state, .. } => state.clone(),
                PaneLayoutNode::Leaf(_) => panic!("expected split root"),
            };
            handle
                .update(cx, |_, window, cx| {
                    split_state_before.update(cx, |s, cx| {
                        s.resize_panel(0, px(240.0), window, cx);
                    });
                })
                .unwrap();
            redraw(cx);
            redraw(cx);
            let sizes_before = split_state_before.read(cx).sizes().clone();
            let w_split = f32::from(pane_a.read(cx).last_header_bounds().unwrap().size.width);
            let w_split_b = f32::from(pane_b.read(cx).last_header_bounds().unwrap().size.width);
            assert!(
                w_split_b > w_split + 80.0,
                "expected unequal split widths before maximize ({w_split} vs {w_split_b})"
            );

            // Clicking `pane_a`'s header focuses `pane_a` without `#mica-workspace-stage` stealing focus
            let header_a_click = pane_a.read(cx).last_header_bounds().unwrap();
            click_in_window(
                point(header_a_click.origin.x + px(40.0), header_a_click.origin.y + px(14.0)),
                cx,
            );
            redraw(cx);
            handle
                .update(cx, |_, window, cx| {
                    assert!(
                        gpui_kit::Focusable::focus_handle(&pane_a, cx).is_focused(window),
                        "clicking tiled pane header must keep terminal pane focused"
                    );
                })
                .unwrap();

            handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |ws, cx| ws.toggle_maximize_pane(&pane_a, window, cx));
                })
                .unwrap();
            redraw(cx);
            assert!(pane_a.read(cx).is_maximized_pane);
            let w_max = f32::from(pane_a.read(cx).last_header_bounds().unwrap().size.width);
            assert!(
                w_max > w_split * 2.2,
                "maximized pane must fill full center stage width ({w_max} vs split {w_split})"
            );

            handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |ws, cx| ws.toggle_maximize_pane(&pane_a, window, cx));
                })
                .unwrap();
            redraw(cx);
            assert!(!pane_a.read(cx).is_maximized_pane);
            let w_restored = f32::from(pane_a.read(cx).last_header_bounds().unwrap().size.width);
            assert!((w_restored - w_split).abs() < 1.0);
            let split_state_after = match &workspace.read(cx).tabs[0].root {
                PaneLayoutNode::Split { state, .. } => state.clone(),
                PaneLayoutNode::Leaf(_) => panic!("expected split root after restore"),
            };
            assert_eq!(split_state_before, split_state_after);
            assert_eq!(split_state_after.read(cx).sizes(), &sizes_before);

            // 6. Floating pane continuous drag over `.occlude()` body + collapse tab-switch focus + promotion
            handle
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |ws, cx| ws.toggle_float_pane(&pane_b, window, cx));
                })
                .unwrap();
            redraw(cx);
            assert!(pane_b.read(cx).is_floating_pane);
            assert_eq!(workspace.read(cx).tabs[0].tiled_panes(), vec![pane_a.clone()]);
            assert_eq!(workspace.read(cx).tabs[0].floating.len(), 1);

            // Drag floating `pane_b` by its 28px header while cursor remains inside `.occlude()` card
            let rect_before_drag = workspace.read(cx).tabs[0].floating[0].rect;
            let float_hdr = pane_b.read(cx).last_header_bounds().unwrap();
            let start_pt = point(float_hdr.origin.x + px(60.0), float_hdr.origin.y + px(14.0));
            let mid_pt = point(start_pt.x - px(45.0), start_pt.y + px(30.0));
            handle
                .update(cx, |_, window, cx| {
                    window.dispatch_event(
                        PlatformInput::MouseDown(MouseDownEvent {
                            position: start_pt,
                            button: MouseButton::Left,
                            click_count: 1,
                            ..Default::default()
                        }),
                        cx,
                    );
                })
                .unwrap();
            redraw(cx);
            handle
                .update(cx, |_, window, cx| {
                    window.dispatch_event(
                        PlatformInput::MouseMove(gpui_kit::MouseMoveEvent {
                            position: mid_pt,
                            pressed_button: Some(MouseButton::Left),
                            modifiers: Default::default(),
                        }),
                        cx,
                    );
                    window.dispatch_event(
                        PlatformInput::MouseUp(MouseUpEvent {
                            position: mid_pt,
                            button: MouseButton::Left,
                            click_count: 1,
                            ..Default::default()
                        }),
                        cx,
                    );
                })
                .unwrap();
            redraw(cx);
            let rect_after_drag = workspace.read(cx).tabs[0].floating[0].rect;
            assert!(
                (rect_after_drag.x - (rect_before_drag.x - 45.0)).abs() < 1.0,
                "floating drag over occluded body must track continuously ({rect_before_drag:?} -> {rect_after_drag:?})"
            );

            let expanded_h = workspace.read(cx).tabs[0].floating[0].rect.height;

            // Collapse floating `pane_b`, switch to a temporary tab and back -> focus stays mounted & active!
            handle
                .update(cx, |_, _, cx| {
                    workspace
                        .update(cx, |ws, cx| ws.toggle_collapse_floating_pane(&pane_b, cx));
                })
                .unwrap();
            redraw(cx);
            assert!(pane_b.read(cx).is_floating_collapsed);
            handle
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |ws, cx| ws.open_local_shell_tab(window, cx));
                })
                .unwrap();
            redraw(cx);
            let extra_tid = workspace.read(cx).tabs[1].id.clone();
            handle
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |ws, cx| ws.close_tab(&extra_tid, window, cx));
                })
                .unwrap();
            redraw(cx);
            handle
                .update(cx, |_, window, cx| {
                    assert!(
                        gpui_kit::Focusable::focus_handle(&pane_b, cx).is_focused(window),
                        "collapsed active floating pane must retain mounted focus across tab switches"
                    );
                })
                .unwrap();

            handle
                .update(cx, |_, _, cx| {
                    workspace
                        .update(cx, |ws, cx| ws.toggle_collapse_floating_pane(&pane_b, cx));
                })
                .unwrap();
            redraw(cx);
            assert!(!pane_b.read(cx).is_floating_collapsed);
            assert_eq!(
                workspace.read(cx).tabs[0].floating[0].rect.height,
                expanded_h
            );

            // Floating sole tiled pane `pane_a` swaps `pane_b` onto tiled floor so root stays non-empty
            handle
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |ws, cx| ws.toggle_float_pane(&pane_a, window, cx));
                })
                .unwrap();
            redraw(cx);
            assert_eq!(workspace.read(cx).tabs[0].tiled_panes(), vec![pane_b.clone()]);
            assert_eq!(workspace.read(cx).tabs[0].floating.len(), 1);
            assert!(pane_a.read(cx).is_floating_pane);

            // Closing sole tiled floor `pane_b` promotes floating `pane_a` to sole tiled root
            handle
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |ws, cx| ws.close_pane(&pane_b, window, cx));
                })
                .unwrap();
            redraw(cx);
            assert_eq!(workspace.read(cx).tabs.len(), 1);
            assert_eq!(workspace.read(cx).tabs[0].panes(), vec![pane_a.clone()]);
            assert!(workspace.read(cx).tabs[0].floating.is_empty());
            assert!(!pane_a.read(cx).is_floating_pane);
            assert_eq!(pane_a.read(cx).pane_count_in_tab, 1);

            cx.spawn(async |cx| cx.update(|cx| cx.quit())).detach();
        });
}

#[test]
fn vault_hub_batch_grid_command_palette_and_new_modals_work() {
    use mica_term_gpui::domain::{KeychainEntry, KeychainKind};
    use mica_term_gpui::sftp::{RemoteEntry, RemoteEntryKind};
    use mica_term_gpui::ui::modals::open_sftp_permissions_modal;
    use mica_term_gpui::ui::vault_view::VaultSection;
    use mica_term_gpui::ui::workspace::{MAX_PANES_PER_TAB, WorkspaceCenterMode};

    let path = std::env::temp_dir().join(format!("mica-vault-ui-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&path).unwrap();
    let dir = TestDirectory(path);
    let paths = AppPaths::from_root(&dir.0).unwrap();
    let store = WorkspaceStore::open(&paths.db_path).unwrap();
    let mut snapshot = store.load_snapshot().unwrap();
    let cred_store = Arc::new(MemoryCredentialStore::default());

    let folder = HostNode::new_folder("生产集群", None);
    let folder_id = folder.id.clone();
    snapshot.hosts.nodes.push(folder);

    let mut host_ids = Vec::new();
    for idx in 1..=7 {
        let h = HostNode::new_host(
            format!("节点-{idx}"),
            Some(folder_id.clone()),
            SshHostConfig {
                host: "127.0.0.1".into(),
                port: 1,
                user: String::new(),
                auth: SshAuthConfig::Password,
                environment_tag: if idx % 2 == 0 {
                    "PROD".into()
                } else {
                    "NONPROD".into()
                },
                ..Default::default()
            },
        );
        let mut sec = mica_term_gpui::domain::SecretPayload::default();
        sec.password = Some("secret".into());
        cred_store
            .put_payload(&mica_term_gpui::domain::host_secret_key(&h.id), &sec)
            .unwrap();
        host_ids.push(h.id.clone());
        snapshot.hosts.nodes.push(h);
    }

    let mut sample_key = KeychainEntry::new("主密钥", KeychainKind::SshKey, "ubuntu", "");
    sample_key.algorithm = Some("ssh-ed25519".into());
    sample_key.public_key_openssh =
        Some("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGbM7wD6 test@mica".into());
    sample_key.fingerprint_sha256 = Some("SHA256:testfp".into());
    let sample_key_id = sample_key.id.clone();
    snapshot.keychain.push(sample_key);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    gpui_kit::platform::headless()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            register_keybindings(cx);
            register_bundled_fonts(cx);

            let bounds = Bounds::centered(None, size(px(1320.), px(820.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..TitleBar::window_options()
            };
            let (handle, workspace) = gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    MicaWorkspace::new(
                        paths.clone(),
                        store,
                        snapshot,
                        cred_store,
                        runtime.handle().clone(),
                        window,
                        cx,
                    )
                })
            })
            .unwrap();

            let redraw = |cx: &mut App| {
                handle
                    .update(cx, |_, window, cx| {
                        window.refresh();
                        window.draw(cx).clear(cx);
                    })
                    .unwrap();
            };

            redraw(cx);
            // 1. Fresh install defaults: sidebar-free, neutral chrome, Vault Hub active
            assert!(!workspace.read(cx).settings.show_left_sidebar);
            assert!(!workspace.read(cx).settings.tint_ui_with_theme);
            assert_eq!(
                workspace.read(cx).center_mode,
                WorkspaceCenterMode::Vault(VaultSection::Hosts)
            );

            // Drag across two actual cards, then release inside a single selected
            // card with Shift. Both the ancestor and row click paths are exercised.
            let check_hosts = |ids: &[String], cx: &App| {
                assert_eq!(
                    workspace
                        .read(cx)
                        .vault_host_selection
                        .ordered_selected(&host_ids),
                    ids
                );
            };
            for layout in [
                mica_term_gpui::ui::vault_view::HostVaultLayout::Grid,
                mica_term_gpui::ui::vault_view::HostVaultLayout::Table,
            ] {
                workspace.update(cx, |ws, cx| {
                    ws.vault_host_layout = layout;
                    ws.vault_host_selection.clear();
                    cx.notify();
                });
                redraw(cx);
                let [first, second] = {
                    let items = workspace.read(cx).vault_marquee.item_bounds.borrow();
                    assert_eq!(items.len(), host_ids.len());
                    assert_eq!(items[0].0, host_ids[0]);
                    assert_eq!(items[1].0, host_ids[1]);
                    [items[0].1, items[1].1]
                };
                handle
                    .update(cx, |_, window, cx| {
                        let start = point(first.left() + px(8.), first.top() + px(10.));
                        let end = point(second.left() + px(32.), second.bottom() - px(8.));
                        drag(start, &[end], Modifiers::default(), window, cx);
                    })
                    .unwrap();
                redraw(cx);
                check_hosts(&host_ids[..2], cx);
                handle
                    .update(cx, |_, window, cx| {
                        let start = first.center();
                        drag(
                            start,
                            &[start + point(px(10.), px(5.))],
                            Modifiers {
                                shift: true,
                                ..Default::default()
                            },
                            window,
                            cx,
                        );
                    })
                    .unwrap();
                redraw(cx);
                check_hosts(&host_ids[..2], cx);
            }

            // Switch Vault sections cleanly
            handle
                .update(cx, |_, _, cx| {
                    workspace.update(cx, |ws, cx| ws.set_vault_section(VaultSection::Snippets, cx));
                })
                .unwrap();
            redraw(cx);
            handle
                .update(cx, |_, _, cx| {
                    workspace
                        .update(cx, |ws, cx| ws.set_vault_section(VaultSection::Identities, cx));
                })
                .unwrap();
            redraw(cx);

            // 2. Batch 4 hosts -> 2x2 balanced split grid in 1 tab
            let four_hosts = host_ids[..4].to_vec();
            handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |ws, cx| ws.connect_hosts_in_grid(&four_hosts, window, cx));
                })
                .unwrap();
            redraw(cx);
            redraw(cx);
            assert_eq!(
                workspace.read(cx).center_mode,
                WorkspaceCenterMode::Terminals
            );
            assert_eq!(workspace.read(cx).tabs.len(), 1);
            assert_eq!(workspace.read(cx).tabs[0].panes().len(), 4);
            match &workspace.read(cx).tabs[0].root {
                PaneLayoutNode::Split {
                    axis: TabSplitAxis::Vertical,
                    children,
                    ..
                } => {
                    assert_eq!(children.len(), 2);
                }
                _ => panic!("4-host grid must form 2x2 vertical-of-horizontal split tree"),
            }

            // 3. Zero-reflow Command Palette & Vault Hub round-trip preserve terminal dimensions
            let pane0 = workspace.read(cx).tabs[0].active_pane.clone();
            let dims_before = pane0.read(cx).session.read(cx).dimensions();
            let bounds_before = pane0.read(cx).last_grid_bounds().unwrap();

            let assert_grid = |cx: &App| {
                assert_eq!(pane0.read(cx).session.read(cx).dimensions(), dims_before);
                assert_eq!(pane0.read(cx).last_grid_bounds(), Some(bounds_before));
            };
            let titlebar = workspace.read(cx).titlebar_drag_bounds().unwrap();
            let stage_top = titlebar.bottom();
            let stage_left = px(6.);
            let sensor = point(stage_left + px(4.), (stage_top + px(820. - 6.)) / 2.);
            let pin = point(stage_left + px(248. - 22.), stage_top + px(24.));
            let hit = |position, cx: &mut App| {
                handle
                    .update(cx, |_, window, cx| click(position, window, cx))
                    .unwrap();
                redraw(cx);
                assert_grid(cx);
            };
            hit(sensor, cx);
            assert!(workspace.read(cx).drawer.open);
            hit(pin, cx);
            assert!(workspace.read(cx).drawer.pinned);
            workspace.update(cx, |ws, cx| {
                ws.set_sidebar_section(mica_term_gpui::ui::sidebar::SidebarSection::Snippets, cx)
            });
            redraw(cx);
            hit(point(pin.x - px(26.), pin.y), cx);
            handle
                .update(cx, |_, window, cx| draw_and_close(window, cx))
                .unwrap();
            redraw(cx);
            assert_grid(cx);
            let outside = point(bounds_before.right() - px(12.), bounds_before.center().y);
            hit(outside, cx);
            assert!(workspace.read(cx).drawer.open);
            hit(pin, cx);
            assert!(!workspace.read(cx).drawer.pinned);
            hit(outside, cx);
            assert!(!workspace.read(cx).drawer.open);

            handle
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |ws, cx| ws.toggle_command_palette(window, cx));
                })
                .unwrap();
            redraw(cx);
            assert!(workspace.read(cx).launcher.open);
            assert_eq!(pane0.read(cx).session.read(cx).dimensions(), dims_before);
            assert_eq!(pane0.read(cx).last_grid_bounds().unwrap(), bounds_before);

            handle
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |ws, cx| ws.toggle_command_palette(window, cx));
                })
                .unwrap();
            redraw(cx);
            assert!(!workspace.read(cx).launcher.open);

            // Toggle to Vault Hub and back without losing open tabs
            handle
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |ws, cx| ws.toggle_vault_hub(window, cx));
                })
                .unwrap();
            redraw(cx);
            assert!(matches!(
                workspace.read(cx).center_mode,
                WorkspaceCenterMode::Vault(_)
            ));
            assert_eq!(workspace.read(cx).tabs.len(), 1);

            handle
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |ws, cx| ws.toggle_vault_hub(window, cx));
                })
                .unwrap();
            redraw(cx);
            assert_eq!(
                workspace.read(cx).center_mode,
                WorkspaceCenterMode::Terminals
            );

            // 4. Folder expansion of 7 hosts chunks into `6 + 1` two tabs
            let first_tid = workspace.read(cx).tabs[0].id.clone();
            handle
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |ws, cx| ws.close_tab(&first_tid, window, cx));
                    workspace.update(cx, |ws, cx| {
                        ws.connect_hosts_in_grid(std::slice::from_ref(&folder_id), window, cx)
                    });
                })
                .unwrap();
            redraw(cx);
            assert_eq!(workspace.read(cx).tabs.len(), 2);
            assert_eq!(workspace.read(cx).tabs[0].panes().len(), MAX_PANES_PER_TAB);
            assert_eq!(workspace.read(cx).tabs[1].panes().len(), 1);

            // 5. Render new modals cleanly via workspace entrypoints & SFTP permissions modal
            handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |ws, cx| ws.open_generate_ssh_key_dialog(window, cx));
                    draw_and_close(window, cx);

                    workspace.update(cx, |ws, cx| {
                        ws.open_deploy_public_key_dialog(
                            Some(sample_key_id.clone()),
                            vec![host_ids[0].clone()],
                            window,
                            cx,
                        )
                    });
                    draw_and_close(window, cx);

                    let sample_entry = RemoteEntry {
                        name: "deploy.sh".into(),
                        path: "/opt/deploy.sh".into(),
                        kind: RemoteEntryKind::File,
                        points_to_dir: false,
                        size_bytes: Some(512),
                        modified_unix: None,
                        permissions: "-rwxr-xr-x".into(),
                        raw_mode: Some(0o100755),
                        uid: Some(0),
                        gid: Some(0),
                        owner: Some("root".into()),
                        group: Some("root".into()),
                    };
                    open_sftp_permissions_modal(
                        vec![sample_entry],
                        "节点-1".into(),
                        window,
                        cx,
                        |_, _, _, _, _, _| {},
                    );
                    draw_and_close(window, cx);
                })
                .unwrap();

            cx.spawn(async |cx| cx.update(|cx| cx.quit())).detach();
        });
}

#[test]
fn applying_a_cloud_snapshot_keeps_in_flight_edits_and_refreshes_only_on_reconnect() {
    use mica_term_gpui::domain::{
        ResolvedAuthMaterial, SecretPayload, SnippetItem, host_secret_key, sync_vault_key_id,
    };
    use mica_term_gpui::storage::store::KEY_SYNC_CONFIG;
    use mica_term_gpui::sync::{
        crypto::{MasterSyncKey, SyncSubkeys, seal_snapshot_bundle},
        engine::{RestoreMode, SnapshotSource},
        local_store::{LocalSyncMeta, extract_local_sync_state},
        model::{SCHEMA_VERSION, SyncConfig, SyncSnapshotBundle},
    };
    use mica_term_gpui::terminal::SessionKind;
    use mica_term_gpui::ui::{terminal_view::TerminalPaneEvent, workspace::SyncUiStatus};
    use std::time::{Duration, Instant};

    let dir =
        TestDirectory(std::env::temp_dir().join(format!("mica-sync-ui-{}", uuid::Uuid::new_v4())));
    let paths = AppPaths::from_root(&dir.0).unwrap();
    let store = WorkspaceStore::open(&paths.db_path).unwrap();
    let mut snap = store.load_snapshot().unwrap();
    let host = HostNode::new_host(
        "original",
        None,
        SshHostConfig {
            host: "127.0.0.1".into(),
            port: 1,
            auth: SshAuthConfig::Password,
            ..Default::default()
        },
    );
    let host_id = host.id.clone();
    snap.hosts.nodes.push(host);
    let creds = Arc::new(MemoryCredentialStore::default());
    let mut secret = SecretPayload::default();
    secret.password = Some("previous".into());
    creds
        .put_payload(&host_secret_key(&host_id), &secret)
        .unwrap();
    let vault = "ui-vault";
    let master = MasterSyncKey::from_hex(&"24".repeat(32)).unwrap();
    creds
        .put_raw(&sync_vault_key_id(vault), &master.to_hex())
        .unwrap();
    let config = SyncConfig {
        vault_id: Some(vault.into()),
        ..Default::default()
    };
    store.write_kv_json(KEY_SYNC_CONFIG, &config).unwrap();
    let mut remote = extract_local_sync_state(
        &snap.hosts,
        &snap.keychain,
        &snap.snippets,
        &snap.settings,
        snap.snippets_initialized,
        creds.as_ref(),
        &paths,
        &mut LocalSyncMeta::default(),
        "other-device",
        1000,
    )
    .unwrap()
    .payload;
    let amended = remote.hosts.get_mut(&host_id).unwrap();
    amended.value.name = "remote name".into();
    amended.value.secrets.password = Some("synced password".into());
    let bundle = SyncSnapshotBundle {
        schema_version: SCHEMA_VERSION,
        vault_id: vault.into(),
        commit_id: uuid::Uuid::new_v4().simple().to_string(),
        revision: 4,
        parent_commit_ids: vec![],
        created_at_ms: 1000,
        device_id: "other-device".into(),
        device_name: "other device".into(),
        payload: remote,
    };
    // Deliver the authenticated remote bundle through the local history entry point. No socket or
    // test-only workspace constructor is needed; this goes through the shared async apply path.
    std::fs::create_dir_all(&paths.sync_backups_dir).unwrap();
    let file_name = "pre-rollback-1000-remote.mica.enc".to_string();
    let path = paths.sync_backups_dir.join(&file_name);
    std::fs::write(
        &path,
        seal_snapshot_bundle(&bundle, &SyncSubkeys::derive(&master, vault)).unwrap(),
    )
    .unwrap();
    let source = SnapshotSource::LocalBackup { file_name, path };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();

    gpui_kit::platform::headless().with_assets(gpui_kit::assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        cx.set_reduce_motion(true);
        register_bundled_fonts(cx);
        let options = WindowOptions { window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(880.), px(560.)), cx))),
            ..TitleBar::window_options() };
        let (handle, workspace) = gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| {
            MicaWorkspace::new(paths, store, snap, creds.clone(), runtime.handle().clone(), window, cx)
        })).unwrap();

        let (pane, epoch, anchors) = handle.update(cx, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            let ws = workspace.read(cx);
            let anchors = (ws.left_vault_btn_bounds().unwrap(), ws.left_launcher_btn_bounds().unwrap());
            workspace.update(cx, |ws, cx| ws.connect_host_in_new_tab(&host_id, window, cx));
            let pane = workspace.read(cx).tabs[0].active_pane.clone();
            let epoch = pane.read(cx).session.read(cx).conn_epoch;
            workspace.update(cx, |ws, cx| {
                ws.restore_snapshot(source, RestoreMode::FullRollback, window, cx);
                assert!(matches!(ws.sync_status, SyncUiStatus::Syncing(_)));
                ws.save_snippet(SnippetItem { id: "typed-in-flight".into(), title: "新片段".into(), group: String::new(),
                    command: "pwd".into(), auto_enter: false }, cx);
            });
            (pane, epoch, anchors)
        }).unwrap();
        cx.spawn(async move |cx| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                cx.background_executor().timer(Duration::from_millis(10)).await;
                if handle.update(cx, |_, _, cx| !matches!(workspace.read(cx).sync_status, SyncUiStatus::Syncing(_))).unwrap() { break; }
                assert!(Instant::now() < deadline, "timed out applying encrypted history");
            }
            let session = handle.update(cx, |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
                let ws = workspace.read(cx);
                assert_eq!(ws.sync_status, SyncUiStatus::Disabled);
                assert_eq!(ws.hosts.get(&host_id).unwrap().name, "remote name");
                assert!(ws.snippets.iter().any(|s| s.id == "typed-in-flight"));
                assert_eq!((ws.left_vault_btn_bounds().unwrap(), ws.left_launcher_btn_bounds().unwrap()), anchors);
                let session = pane.read(cx).session.clone();
                let existing = session.read(cx);
                assert_eq!(existing.conn_epoch, epoch);
                assert!(matches!(&existing.kind, SessionKind::Ssh { config, .. } if matches!(&config.auth, ResolvedAuthMaterial::Password(p) if p == "previous")));
                pane.update(cx, |_, cx| cx.emit(TerminalPaneEvent::ReconnectRequested));
                session
            }).unwrap();
            handle.update(cx, |_, _, cx| {
                let reconnected = session.read(cx);
                assert_eq!(reconnected.ssh_host_id(), Some(host_id.as_str()));
                assert_eq!(reconnected.title, "remote name");
                assert_eq!(reconnected.conn_epoch, epoch + 1);
                assert!(matches!(&reconnected.kind, SessionKind::Ssh { config, .. } if matches!(&config.auth, ResolvedAuthMaterial::Password(p) if p == "synced password")));
            }).unwrap();
            drop(runtime);
            cx.update(|cx| cx.quit());
        }).detach();
    });
}

fn redraw(window: &mut Window, cx: &mut App) {
    window.refresh();
    window.draw(cx).clear(cx);
}

async fn frame(ui: &mut AsyncWindowContext) {
    ui.background_executor()
        .timer(Duration::from_millis(25))
        .await;
    ui.update(redraw).unwrap();
}

async fn frames(
    ui: &mut AsyncWindowContext,
    count: usize,
    mut check: impl FnMut(&mut Window, &mut App),
) {
    for _ in 0..count {
        frame(ui).await;
        ui.update(&mut check).unwrap();
    }
}

async fn wait_for(
    ui: &mut AsyncWindowContext,
    operation: &str,
    mut done: impl FnMut(&mut Window, &mut App) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        frame(ui).await;
        if ui.update(&mut done).unwrap() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {operation}"
        );
    }
}

// Only the right pane scrolls. Re-measure after every real wheel event.
fn reveal(
    window: &mut Window,
    cx: &mut App,
    bounds: impl Fn(&App) -> Bounds<Pixels>,
) -> Bounds<Pixels> {
    let viewport = window.viewport_size();
    let modal_top = (viewport.height - px(500.)) / 2.;
    let top = modal_top + px(100.);
    let bottom = modal_top + px(500. - 24.);
    let margin = (viewport.width - (viewport.width * 0.88).clamp(px(760.), px(1080.))) / 2.;
    let center = point((viewport.width + px(208.)) / 2., (top + bottom) / 2.);
    for _ in 0..16 {
        let target = bounds(cx);
        assert!(
            target.size.width > px(0.) && target.size.height > px(0.),
            "{target:?}"
        );
        assert!(
            target.left() >= margin + px(208.) && target.right() <= viewport.width - margin,
            "control clipped horizontally: {target:?}"
        );
        if target.top() >= top && target.bottom() <= bottom {
            return target;
        }
        let dy = (center.y - target.center().y).clamp(px(-260.), px(260.));
        window.dispatch_event(
            PlatformInput::Scroll(ScrollEvent {
                position: center,
                delta: ScrollDelta::Pixels(point(px(0.), dy)),
                ..Default::default()
            }),
            cx,
        );
        redraw(window, cx);
    }
    panic!(
        "control {:?} did not scroll inside {top:?}..{bottom:?}",
        bounds(cx)
    );
}

fn click_dialog(id: impl Into<ElementId>, window: &mut Window, cx: &mut App) {
    let id = id.into();
    let bounds = dialog_button_bounds(id.clone(), window, cx)
        .unwrap_or_else(|| panic!("dialog button {id:?} is missing"));
    assert!(Bounds::new(Point::default(), window.viewport_size()).contains(&bounds.center()));
    click(bounds.center(), window, cx);
}

fn replace_text(value: &str, window: &mut Window, cx: &mut App) {
    for key in ["ctrl-a", "backspace"] {
        window.dispatch_keystroke(Keystroke::parse(key).unwrap(), cx);
    }
    for ch in value.chars() {
        let key = Keystroke::parse_with_os(&ch.to_string(), cx.platform_info().os).unwrap();
        assert!(
            window.dispatch_keystroke(key, cx),
            "unhandled character {ch:?}"
        );
    }
}

fn sync_button(
    view: &Entity<SyncSettingsView>,
    id: impl Into<ElementId>,
    ui: &mut AsyncWindowContext,
) {
    let id = id.into();
    ui.update(|window, cx| {
        let target = reveal(window, cx, |cx| {
            view.read(cx)
                .button_bounds(id.clone())
                .unwrap_or_else(|| panic!("missing sync control {id:?}"))
        });
        click(target.center(), window, cx);
    })
    .unwrap();
}

fn run_sync_ui(
    app: gpui_kit::Application,
    paths: AppPaths,
    runtime: &tokio::runtime::Runtime,
    credentials: Arc<MemoryCredentialStore>,
    exercise: impl AsyncFnOnce(&mut AsyncWindowContext, Entity<MicaWorkspace>, AppPaths) + 'static,
) {
    let store = WorkspaceStore::open(&paths.db_path).unwrap();
    let snapshot = store.load_snapshot().unwrap();
    let handle = runtime.handle().clone();
    app.with_assets(gpui_kit::assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        assert!(!cx.reduce_motion());
        register_keybindings(cx);
        register_bundled_fonts(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(880.), px(560.)),
                cx,
            ))),
            ..TitleBar::window_options()
        };
        let (window, workspace) = gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| {
                MicaWorkspace::new(
                    paths.clone(),
                    store,
                    snapshot,
                    credentials,
                    handle,
                    window,
                    cx,
                )
            })
        })
        .unwrap();
        let ui = window
            .update(cx, |_, window, cx| window.to_async(cx))
            .unwrap();
        ui.spawn(async move |ui| {
            exercise(ui, workspace, paths).await;
            ui.update(|_, cx| cx.quit()).unwrap();
        })
        .detach();
    });
}

mod sync_peer {
    use bytes::Bytes;
    use http::{Request, Response};
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        sync::oneshot,
    };

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(super) struct Requests {
        pub total: usize,
        pub propfind: usize,
        pub manifest_puts: usize,
        pub puts: usize,
        pub bucket_puts: usize,
    }

    #[derive(Default)]
    pub(super) struct Peer {
        pub counts: Requests,
        pub files: HashMap<String, Vec<u8>>,
    }

    impl Peer {
        pub fn respond(&mut self, request: Request<Bytes>) -> Response<Bytes> {
            const BUCKET: &str = "/my-first-bucket";
            let etag = |body: &[u8]| {
                use sha2::{Digest, Sha256};
                format!("\"{:x}\"", Sha256::digest(body))
            };
            let files = &mut self.files;
            let method = request.method().as_str();
            let path = request.uri().path();
            let header = |name: &str| request.headers().get(name).map(|v| v.to_str().unwrap());
            let s3 = path == BUCKET || path.starts_with("/my-first-bucket/");
            self.counts.total += 1;
            self.counts.propfind += usize::from(method == "PROPFIND");
            self.counts.manifest_puts +=
                usize::from(method == "PUT" && path == "/dav/MicaSync/manifest.json");
            self.counts.puts += usize::from(method == "PUT");
            self.counts.bucket_puts += usize::from(method == "PUT" && path == BUCKET);
            let mut response = Response::builder();
            let (status, reply) = if s3
                && !header("authorization")
                    .is_some_and(|auth| auth.starts_with("AWS4-HMAC-SHA256 Credential=access/"))
            {
                (403, b"<Error><Code>AccessDenied</Code></Error>".to_vec())
            } else if s3 && method == "PUT" && path == BUCKET {
                assert!(request.uri().query().is_none());
                files.insert(path.into(), vec![]);
                (200, vec![])
            } else if s3 && !files.contains_key(BUCKET) {
                (404, b"<Error><Code>NoSuchBucket</Code></Error>".to_vec())
            } else if path == BUCKET {
                assert_eq!(method, "GET");
                let prefix = url::form_urlencoded::parse(request.uri().query().unwrap().as_bytes())
                    .find(|(key, _)| key == "prefix")
                    .unwrap()
                    .1;
                let mut xml = String::from("<ListBucketResult><IsTruncated>false</IsTruncated>");
                for (path, bytes) in files.iter() {
                    if let Some(key) = path.strip_prefix("/my-first-bucket/")
                        && key.starts_with(prefix.as_ref())
                    {
                        xml.push_str(&format!(
                            "<Contents><Key>{key}</Key><Size>{}</Size></Contents>",
                            bytes.len()
                        ));
                    }
                }
                xml.push_str("</ListBucketResult>");
                (200, xml.into_bytes())
            } else if !s3 && header("authorization") != Some("Basic dXNlcjpwYXNz") {
                response = response.header("WWW-Authenticate", "Basic realm=\"MicaSync\"");
                (401, vec![])
            } else if !s3 && !path.starts_with("/dav/MicaSync/") {
                (404, vec![])
            } else {
                match method {
                    "MKCOL" if files.contains_key(path) => (405, vec![]),
                    "MKCOL" => {
                        files.insert(path.into(), vec![]);
                        (201, vec![])
                    }
                    "PROPFIND" if files.contains_key(path) => {
                        let mut xml = format!(
                            "<multistatus xmlns='DAV:'><response><href>{path}</href><propstat><status>HTTP/1.1 200 OK</status><prop><resourcetype><collection/></resourcetype></prop></propstat></response>"
                        );
                        match header("depth") {
                            Some("0") => {}
                            Some("1") => {
                                for (key, value) in files.iter() {
                                    if let Some(name) = key.strip_prefix(path)
                                        && !name.is_empty()
                                        && !name.contains('/')
                                    {
                                        xml.push_str(&format!("<response><href>{name}</href><propstat><status>HTTP/1.1 200 OK</status><prop><getcontentlength>{}</getcontentlength><getetag>{}</getetag></prop></propstat></response>", value.len(), etag(value)));
                                    }
                                }
                            }
                            depth => panic!("unexpected PROPFIND depth {depth:?}"),
                        }
                        xml.push_str("</multistatus>");
                        (207, xml.into_bytes())
                    }
                    "GET" if let Some(value) = files.get(path) => {
                        response = response.header("ETag", etag(value));
                        (200, value.clone())
                    }
                    "PUT"
                        if header("if-none-match") == Some("*") && files.contains_key(path)
                            || header("if-match").is_some_and(|tag| {
                                files.get(path).map(|v| etag(v)).as_deref() != Some(tag)
                            }) =>
                    {
                        (412, vec![])
                    }
                    "PUT" => {
                        response = response.header("ETag", etag(request.body()));
                        let replaced = files.insert(path.into(), request.body().to_vec()).is_some();
                        (if replaced { 204 } else { 201 }, vec![])
                    }
                    "DELETE" if files.remove(path).is_some() => (204, vec![]),
                    "GET" | "DELETE" | "PROPFIND" => (404, vec![]),
                    _ => (405, vec![]),
                }
            };
            response.status(status).body(reply.into()).unwrap()
        }
    }

    pub async fn serve(
        listener: TcpListener,
        peer: Arc<Mutex<Peer>>,
        mut stop: oneshot::Receiver<()>,
    ) {
        loop {
            let socket = tokio::select! {
                stopped = &mut stop => { stopped.unwrap(); return; }
                client = listener.accept() => client.unwrap().0,
            };
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            let mut words = line.split_ascii_whitespace();
            let mut request = Request::builder()
                .method(words.next().unwrap())
                .uri(words.next().unwrap());
            assert_eq!(words.next(), Some("HTTP/1.1"));
            loop {
                line.clear();
                assert_ne!(
                    socket.read_line(&mut line).await.unwrap(),
                    0,
                    "truncated headers"
                );
                if line == "\r\n" {
                    break;
                }
                let (key, value) = line.split_once(':').unwrap();
                request = request.header(key, value.trim());
            }
            let len = request
                .headers_ref()
                .unwrap()
                .get("content-length")
                .map_or(0, |size| size.to_str().unwrap().parse().unwrap());
            let mut body = vec![0; len];
            socket.read_exact(&mut body).await.unwrap();
            let response = peer
                .lock()
                .unwrap()
                .respond(request.body(body.into()).unwrap());
            let mut head = format!(
                "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                response.status(),
                response.body().len()
            );
            for (key, value) in response.headers() {
                head.push_str(&format!("{key}: {}\r\n", value.to_str().unwrap()));
            }
            head.push_str("\r\n");
            socket.get_mut().write_all(head.as_bytes()).await.unwrap();
            socket.get_mut().write_all(response.body()).await.unwrap();
        }
    }
}

#[test]
fn sync_settings_inputs_buttons_pairing_and_modals_work_end_to_end() {
    use gpui_kit::{
        Focusable as _,
        component::input::{InputState, SelectAll},
    };
    use mica_term_gpui::{
        domain::SnippetItem,
        storage::store::KEY_SYNC_CONFIG,
        sync::{
            engine::SnapshotSource,
            model::{SyncConfig, SyncError, SyncProviderKind},
        },
        ui::{
            modals::dialog_button_bounds,
            workspace::{SyncTimelineState, SyncUiStatus},
        },
    };
    use std::{cell::RefCell, rc::Rc, sync::Mutex};
    use sync_peer::{Peer, Requests};
    use tokio::{net::TcpListener, sync::oneshot};

    async fn exercise(
        ui: &mut AsyncWindowContext,
        workspace: Entity<MicaWorkspace>,
        paths: AppPaths,
        endpoint: String,
        requests: Arc<Mutex<Peer>>,
    ) {
        use SyncProviderKind::{AliyunOss, GenericS3, GenericWebDav, TencentCos};
        const INPUTS: [&str; 8] =
            ["device", "endpoint", "prefix", "region", "bucket", "user", "secret", "password"];
        let counts = || requests.lock().unwrap().counts;
        let states = Rc::new(RefCell::new(vec![SyncTimelineState::Uninitialized]));
        let (sync_cell, observation) = ui
            .update(|window, cx| {
                assert_eq!(window.viewport_size(), size(px(880.), px(560.)));
                assert_eq!(
                    workspace.read(cx).sync_timeline_state,
                    SyncTimelineState::Uninitialized
                );
                let seen = states.clone();
                let observation = cx.observe(&workspace, move |ws, cx| {
                    let state = &ws.read(cx).sync_timeline_state;
                    let mut seen = seen.borrow_mut();
                    if seen.last() != Some(state) {
                        seen.push(state.clone());
                    }
                });
                let sync_cell = open_settings_modal_at(
                    workspace.clone(),
                    paths.clone(),
                    SettingsTab::Themes,
                    window,
                    cx,
                );
                redraw(window, cx);
                assert!(sync_cell.get().is_none());
                (sync_cell, observation)
            })
            .unwrap();
        let tab = |tab: SettingsTab| ("settings-page", tab as usize);
        let (view, nav_focus) = ui
            .update(|window, cx| {
                click_dialog(tab(SettingsTab::Sync), window, cx);
                (
                    sync_cell.get().expect("the Sync navigation click creates the view").clone(),
                    window.focused(cx).expect("navigation focus"),
                )
            })
            .unwrap();
        let view_id = view.entity_id();
        let input = |name: &str, cx: &App| view.read(cx).input(name).unwrap().clone();
        let ids = |cx: &App| INPUTS.map(|name| input(name, cx).entity_id());
        let values = |cx: &App| INPUTS.map(|name| input(name, cx).read(cx).value());
        let (initial_ids, initial_values) = ui.update(|_, cx| (ids(cx), values(cx))).unwrap();
        let stable = |cx: &App| {
            assert_eq!(sync_cell.get().unwrap().entity_id(), view_id);
            assert_eq!(ids(cx), initial_ids);
        };
        frames(ui, 12, |window, cx| {
            stable(cx);
            assert_eq!(values(cx), initial_values);
            assert!(nav_focus.is_focused(window));
            assert!(window.focused_input(cx).is_none());
        })
        .await;
        ui.update(|window, cx| {
            assert_eq!(workspace.read(cx).sync_timeline_state, SyncTimelineState::Ready);
            assert!(workspace.read(cx).sync_timeline.is_empty());
            assert_eq!(counts(), Requests::default());
            window.dispatch_keystroke(Keystroke::parse("enter").unwrap(), cx);
        })
        .unwrap();
        frames(ui, 2, |window, cx| assert!(window.has_active_dialog(cx))).await;

        let button = |id: ElementId, ui: &mut AsyncWindowContext| {
            sync_button(&view, id, ui);
        };
        let select =
            async |index: usize, provider: SyncProviderKind, ui: &mut AsyncWindowContext| {
                button(("sync-provider", index).into(), ui);
                frames(ui, 2, |window, cx| {
                    stable(cx);
                    assert_eq!(view.read(cx).draft_provider(), provider);
                    for name in ["region", "bucket"] {
                        let focus = input(name, cx).focus_handle(cx);
                        assert_eq!(
                            window.is_action_available_in(&SelectAll, &focus),
                            provider.is_s3(),
                            "{name} on {provider:?}"
                        );
                    }
                    assert_eq!(
                        view.read(cx).button_bounds("sync-path-style").is_some(),
                        provider == GenericS3
                    );
                })
                .await;
            };
        for (index, provider) in [(2, TencentCos), (3, AliyunOss), (5, GenericS3)] {
            select(index, provider, ui).await;
        }
        let original = ui.update(|_, cx| view.read(cx).draft_path_style()).unwrap();
        button("sync-path-style".into(), ui);
        frames(ui, 2, |_, cx| assert_eq!(view.read(cx).draft_path_style(), !original)).await;
        select(1, GenericWebDav, ui).await;

        let fill = async |name: &str, value: &str, ui: &mut AsyncWindowContext| {
            let field = ui
                .update(|window, cx| {
                    let field = input(name, cx);
                    let bounds = reveal(window, cx, |cx| field.read(cx).input_bounds());
                    click(bounds.center(), window, cx);
                    field
                })
                .unwrap();
            let focused = |window: &Window, cx: &App| {
                stable(cx);
                assert!(field.focus_handle(cx).is_focused(window), "{name} lost focus");
            };
            frames(ui, 2, |window, cx| focused(window, cx)).await;
            ui.update(|window, cx| replace_text(value, window, cx)).unwrap();
            frames(ui, 2, |window, cx| {
                focused(window, cx);
                assert_eq!(field.read(cx).value().as_ref(), value, "{name}");
            })
            .await;
        };
        let draft = [
            ("device", "TestBench"),
            ("endpoint", endpoint.as_str()),
            ("prefix", "MicaSync"),
            ("user", "user"),
            ("secret", "pass"),
        ];
        for (name, value) in draft {
            fill(name, value, ui).await;
        }
        let check_draft = |cx: &App| {
            stable(cx);
            for (name, value) in draft {
                assert_eq!(input(name, cx).read(cx).value().as_ref(), value, "{name}");
            }
        };
        let password = ui
            .update(|_, cx| {
                check_draft(cx);
                let password = input("password", cx);
                assert_eq!(
                    password.read(cx).presentation().placeholder().as_str(),
                    "首次开启或接入已有金库必填"
                );
                assert!(password.read(cx).presentation().is_masked());
                password
            })
            .unwrap();
        for masked in [false, true] {
            ui.update(|window, cx| {
                let b = reveal(window, cx, |cx| {
                    view.read(cx).button_bounds("sync-password-box").unwrap()
                });
                click(point(b.right() - px(16.), b.center().y), window, cx);
            })
            .unwrap();
            frames(ui, 2, |_, cx| assert_eq!(password.read(cx).presentation().is_masked(), masked))
                .await;
        }
        let mut expected_scopes = [true; 4];
        for ix in [0, 0, 1, 1, 3, 3, 2] {
            button(("sync-scope", ix).into(), ui);
            expected_scopes[ix] = !expected_scopes[ix];
            frames(ui, 2, |_, cx| {
                let s = view.read(cx).draft_scopes();
                assert_eq!([s.hosts, s.keychain, s.snippets, s.settings_themes], expected_scopes);
            })
            .await;
        }
        for page in [SettingsTab::Shortcuts, SettingsTab::Sync] {
            ui.update(|window, cx| click_dialog(tab(page), window, cx)).unwrap();
            frames(ui, 2, |window, cx| {
                check_draft(cx);
                assert!(!view.read(cx).draft_scopes().snippets);
                assert_eq!(
                    window.is_action_available_in(&SelectAll, &password.focus_handle(cx)),
                    page == SettingsTab::Sync
                );
            })
            .await;
        }
        assert_eq!(
            *states.borrow(),
            [
                SyncTimelineState::Uninitialized,
                SyncTimelineState::Loading,
                SyncTimelineState::Ready
            ]
        );
        drop(observation);
        button(("sync-scope", 2usize).into(), ui);
        frames(ui, 2, |_, cx| assert!(view.read(cx).draft_scopes().snippets)).await;

        let settled = |_: &mut Window, cx: &mut App| {
            let ws = workspace.read(cx);
            !matches!(ws.sync_status, SyncUiStatus::Syncing(_))
                && !ws.sync_timeline_state.is_loading()
        };
        button("sync-save".into(), ui);
        wait_for(ui, "missing-password validation", settled).await;
        ui.update(|_, cx| {
            let ws = workspace.read(cx);
            assert_eq!(ws.sync_status, SyncUiStatus::Disabled);
            assert!(!ws.sync_config.enabled);
            assert_eq!(
                ws.last_sync_action_error.as_deref(),
                Some(SyncError::MissingMasterKey.to_string().as_str())
            );
            assert!(view.read(cx).last_error_from_save());
        })
        .unwrap();
        let before_probe = counts();
        button("sync-probe".into(), ui);
        wait_for(ui, "connection probe", |_, cx| !view.read(cx).probing()).await;
        ui.update(|_, cx| {
            let feedback = view.read(cx).probe_feedback();
            assert!(matches!(feedback, Some(Ok(msg)) if msg.contains("连接成功")), "{feedback:?}");
        })
        .unwrap();
        assert!(counts().propfind > before_probe.propfind);

        fill("password", "master-1", ui).await;
        button("sync-save".into(), ui);
        wait_for(ui, "pairing and r1 history", settled).await;
        let check_revision = |revision, cx: &App| {
            let ws = workspace.read(cx);
            assert_eq!(ws.last_sync_action_error, None);
            assert!(
                matches!(ws.sync_status, SyncUiStatus::Idle { revision: r, .. } if r == revision),
                "{:?}",
                ws.sync_status
            );
            assert_eq!(ws.sync_timeline_state, SyncTimelineState::Ready);
            assert!(
                ws.sync_timeline.iter().any(|item| matches!(
                    item.source,
                    SnapshotSource::Remote { .. }
                ) && item.can_restore
                    && item.revision == Some(revision)),
                "missing cloud r{revision}: {:?}",
                ws.sync_timeline
            );
        };
        frames(ui, 2, |_, cx| {
            check_revision(1, cx);
            let config = &workspace.read(cx).sync_config;
            assert!(config.enabled && config.auto_sync);
            assert_eq!(config.device_name, "TestBench");
            assert_eq!(password.read(cx).value().as_ref(), "");
            assert_eq!(
                password.read(cx).presentation().placeholder().as_str(),
                "本机已解锁，不换绑金库可留空"
            );
        })
        .await;
        select(5, GenericS3, ui).await;
        ui.update(|_, cx| {
            for name in ["user", "secret"] {
                assert_eq!(input(name, cx).read(cx).value().as_ref(), "");
            }
        })
        .unwrap();
        select(1, GenericWebDav, ui).await;
        ui.update(|_, cx| check_draft(cx)).unwrap();
        let before_auto = counts();
        button("sync-auto".into(), ui);
        ui.update(|_, cx| {
            assert!(!workspace.read(cx).sync_config.auto_sync);
            // redb holds an exclusive lock. Read the committed bytes before any later sync can write them.
            let copy = paths.root_dir.join("after-auto-switch.redb");
            std::fs::copy(&paths.db_path, &copy).unwrap();
            let store = WorkspaceStore::open(copy).unwrap();
            assert!(!store.read_kv_json::<SyncConfig>(KEY_SYNC_CONFIG).unwrap().unwrap().auto_sync);
        })
        .unwrap();
        frames(ui, 2, |_, cx| {
            assert!(!workspace.read(cx).sync_config.auto_sync);
            assert_eq!(counts(), before_auto);
        })
        .await;

        button("sync-rotate".into(), ui);
        let new_password: Entity<InputState> = ui
            .update(|window, cx| {
                redraw(window, cx);
                let focused =
                    window.focused_input(cx).expect("first frame focuses the new password");
                let field = focused.as_input().unwrap().clone();
                assert_eq!(
                    field.read(cx).presentation().placeholder().as_str(),
                    "请输入新的同步主密码"
                );
                field
            })
            .unwrap();
        frames(ui, 12, |window, cx| assert!(new_password.focus_handle(cx).is_focused(window)))
            .await;
        let initial_y = ui
            .update(|window, cx| {
                let y = new_password.read(cx).input_bounds().top();
                window.dispatch_keystroke(Keystroke::parse("enter").unwrap(), cx);
                y
            })
            .unwrap();
        frames(ui, 2, |window, cx| {
            assert!(dialog_button_bounds("sync-rotate-ok", window, cx).is_some());
            assert!(new_password.focus_handle(cx).is_focused(window));
            assert!(
                new_password.read(cx).input_bounds().top() > initial_y,
                "inline error above the password"
            );
            assert_eq!(counts(), before_auto);
        })
        .await;
        ui.update(|window, cx| {
            let b = new_password.read(cx).input_bounds();
            assert!(Bounds::new(Point::default(), window.viewport_size()).contains(&b.center()));
            click(b.center(), window, cx);
        })
        .unwrap();
        frames(ui, 2, |window, cx| assert!(new_password.focus_handle(cx).is_focused(window))).await;
        ui.update(|window, cx| replace_text("master-2", window, cx)).unwrap();
        frames(ui, 2, |window, cx| {
            assert!(new_password.focus_handle(cx).is_focused(window));
            assert_eq!(new_password.read(cx).value().as_ref(), "master-2");
            assert_eq!(new_password.read(cx).input_bounds().top(), initial_y);
        })
        .await;
        ui.update(|window, cx| window.dispatch_keystroke(Keystroke::parse("enter").unwrap(), cx))
            .unwrap();
        wait_for(ui, "password rotation, r2 history and dialog exit", |window, cx| {
            settled(window, cx) && dialog_button_bounds("sync-rotate-ok", window, cx).is_none()
        })
        .await;
        ui.update(|window, cx| {
            check_revision(2, cx);
            assert_eq!(counts().manifest_puts, before_auto.manifest_puts + 1);
            assert!(
                window.has_active_dialog(cx)
                    && dialog_button_bounds(tab(SettingsTab::Sync), window, cx).is_some()
            );
            let first = &workspace.read(cx).sync_timeline[0];
            assert!(
                first.can_restore
                    && first.revision == Some(2)
                    && matches!(first.source, SnapshotSource::Remote { .. })
            );
            workspace.update(cx, |ws, cx| {
                ws.save_snippet(
                    SnippetItem {
                        id: "after-rotation".into(),
                        title: "After r2".into(),
                        group: String::new(),
                        command: "pwd".into(),
                        auto_enter: false,
                    },
                    cx,
                )
            });
        })
        .unwrap();
        let has_snippet =
            |cx: &App| workspace.read(cx).snippets.iter().any(|s| s.id == "after-rotation");
        let backup_count = || {
            std::fs::read_dir(&paths.sync_backups_dir)
                .unwrap()
                .map(Result::unwrap)
                .filter(|entry| {
                    let name = entry.file_name();
                    let name = name.to_str().unwrap();
                    name.starts_with("pre-rollback-")
                        && name.ends_with(".mica.enc")
                        && entry.metadata().unwrap().len() > 0
                })
                .count()
        };
        let before_rollback = counts();
        for confirm in [false, true] {
            button(("sync-rollback", 0usize).into(), ui);
            frames(ui, 2, |window, cx| {
                assert!(dialog_button_bounds("confirm-dialog-ok", window, cx).is_some());
                assert!(has_snippet(cx));
            })
            .await;
            if !confirm {
                ui.update(|window, cx| {
                    window.dispatch_keystroke(Keystroke::parse("enter").unwrap(), cx)
                })
                .unwrap();
                frames(ui, 12, |window, cx| {
                    assert!(dialog_button_bounds("confirm-dialog-ok", window, cx).is_some());
                    assert!(has_snippet(cx));
                    assert_eq!(counts(), before_rollback);
                })
                .await;
            }
            let id = if confirm { "confirm-dialog-ok" } else { "confirm-dialog-cancel" };
            ui.update(|window, cx| click_dialog(id, window, cx)).unwrap();
            wait_for(ui, id, |window, cx| {
                dialog_button_bounds("confirm-dialog-ok", window, cx).is_none()
                    && settled(window, cx)
            })
            .await;
            ui.update(|window, cx| {
                assert!(
                    window.has_active_dialog(cx)
                        && dialog_button_bounds(tab(SettingsTab::Sync), window, cx).is_some()
                );
                assert_eq!(workspace.read(cx).last_sync_action_error, None);
                assert_eq!(has_snippet(cx), !confirm);
                assert_eq!(backup_count(), usize::from(confirm));
                if !confirm {
                    assert_eq!(counts(), before_rollback);
                }
            })
            .unwrap();
        }
    }

    let dir = TestDirectory(
        std::env::temp_dir().join(format!("mica-sync-settings-{}", uuid::Uuid::new_v4())),
    );
    let paths = AppPaths::from_root(&dir.0).unwrap();
    std::fs::create_dir(&paths.sync_backups_dir).unwrap();
    let runtime =
        tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let endpoint = format!("http://{}/dav/", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Peer::default()));
    let (stop, stopped) = oneshot::channel();
    let server = runtime.spawn(sync_peer::serve(listener, requests.clone(), stopped));
    run_sync_ui(
        gpui_kit::platform::headless(),
        paths,
        &runtime,
        Arc::default(),
        async move |ui, workspace, paths| {
            exercise(ui, workspace, paths, endpoint, requests).await;
        },
    );
    stop.send(()).unwrap();
    runtime.block_on(server).unwrap();
}

async fn open_sync_settings(
    ui: &mut AsyncWindowContext,
    workspace: &Entity<MicaWorkspace>,
    paths: AppPaths,
) -> Entity<SyncSettingsView> {
    let view = ui
        .update(|window, cx| {
            assert_eq!(window.viewport_size(), size(px(880.), px(560.)));
            open_settings_modal_at(workspace.clone(), paths, SettingsTab::Sync, window, cx)
                .get()
                .unwrap()
                .clone()
        })
        .unwrap();
    frame(ui).await;
    view
}

async fn edit_sync_input(
    view: &Entity<SyncSettingsView>,
    name: &str,
    value: &str,
    ui: &mut AsyncWindowContext,
) {
    let field = ui
        .update(|window, cx| {
            let input = view.read(cx).input(name).unwrap().clone();
            let bounds = reveal(window, cx, |cx| input.read(cx).input_bounds());
            click(bounds.center(), window, cx);
            input
        })
        .unwrap();
    frame(ui).await;
    ui.update(|window, cx| replace_text(value, window, cx))
        .unwrap();
    frame(ui).await;
    ui.update(|_, cx| assert_eq!(field.read(cx).value().as_ref(), value, "{name}"))
        .unwrap();
}

#[test]
fn s3_auto_create_bucket_and_multi_provider_profile_switch() {
    use mica_term_gpui::{
        storage::store::{KEY_SYNC_CONFIG, KEY_SYNC_PROFILES},
        sync::{
            engine::cached_backend_secret_for,
            model::{SyncConfig, SyncProviderKind::*, SyncSavedProfiles},
        },
        ui::workspace::SyncUiStatus,
    };
    use std::sync::Mutex;
    use tokio::{net::TcpListener, sync::oneshot};

    let dir = TestDirectory(
        std::env::temp_dir().join(format!("mica-multi-sync-{}", uuid::Uuid::new_v4())),
    );
    let paths = AppPaths::from_root(&dir.0).unwrap();
    let db_path = paths.db_path.clone();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    // A local path-style service stands in for s3.stored.cloud without public DNS.
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let dav = format!("{endpoint}/dav/");
    let peer = Arc::new(Mutex::new(sync_peer::Peer::default()));
    let (stop, stopped) = oneshot::channel();
    let server = runtime.spawn(sync_peer::serve(listener, peer.clone(), stopped));
    let credentials = Arc::new(MemoryCredentialStore::default());
    run_sync_ui(
        gpui_kit::platform::headless(),
        paths,
        &runtime,
        credentials.clone(),
        async move |ui, workspace, paths| {
            let view = open_sync_settings(ui, &workspace, paths).await;
            let button = |id: ElementId, ui: &mut AsyncWindowContext| sync_button(&view, id, ui);
            let value = |name, cx: &App| view.read(cx).input(name).unwrap().read(cx).value();
            let settled = |_: &mut Window, cx: &mut App| {
                let ws = workspace.read(cx);
                !matches!(ws.sync_status, SyncUiStatus::Syncing(_))
                    && !ws.sync_timeline_state.is_loading()
            };
            let active_vault = |provider, cx: &App| {
                let ws = workspace.read(cx);
                assert_eq!(ws.last_sync_action_error, None);
                assert!(ws.sync_config.enabled);
                assert_eq!(ws.sync_config.provider, provider);
                assert!(
                    matches!(ws.sync_status, SyncUiStatus::Idle { revision: 1, .. }),
                    "{:?}",
                    ws.sync_status
                );
                ws.sync_config.vault_id.clone().unwrap()
            };
            button("sync-auto".into(), ui);
            for (name, text) in [
                ("endpoint", dav.as_str()),
                ("prefix", "MicaSync"),
                ("user", "user"),
                ("secret", "pass"),
                ("password", "dav-master"),
            ] {
                edit_sync_input(&view, name, text, ui).await;
            }
            button(("sync-scope", 2usize).into(), ui);
            button("sync-save".into(), ui);
            wait_for(ui, "WebDAV r1", settled).await;
            let dav_vault = ui
                .update(|_, cx| active_vault(JianguoyunWebDav, cx))
                .unwrap();
            edit_sync_input(&view, "password", "unsaved-draft", ui).await;
            button(("sync-provider", 5usize).into(), ui);
            frame(ui).await;
            ui.update(|_, cx| {
                assert_eq!(view.read(cx).draft_provider(), GenericS3);
                for name in ["endpoint", "region", "bucket", "user", "secret", "password"] {
                    assert!(value(name, cx).is_empty(), "{name}");
                }
                assert_eq!(value("prefix", cx).as_ref(), "MicaTerm");
                assert!(view.read(cx).draft_path_style());
                assert!(!view.read(cx).draft_scopes().snippets);
            })
            .unwrap();

            for (name, text) in [
                ("endpoint", endpoint.as_str()),
                ("region", "us-east-1"),
                ("bucket", "my-first-bucket"),
                ("user", "access"),
                ("secret", "secret-key"),
            ] {
                edit_sync_input(&view, name, text, ui).await;
            }
            button(("sync-scope", 2usize).into(), ui);
            let before_probe = peer.lock().unwrap().counts.puts;
            button("sync-probe".into(), ui);
            wait_for(ui, "missing S3 bucket", |_, cx| !view.read(cx).probing()).await;
            assert_eq!(peer.lock().unwrap().counts.puts, before_probe);
            ui.update(|window, cx| {
                let feedback = view.read(cx).probe_feedback();
                assert!(matches!(feedback, Some(Ok(msg)) if msg.contains("尚不存在") && msg.contains("自动创建")), "{feedback:?}");
                reveal(window, cx, |cx| {
                    view.read(cx).button_bounds("sync-probe-bucket-warning").expect("amber missing-bucket banner")
                });
            }).unwrap();
            edit_sync_input(&view, "password", "s3-master", ui).await;
            button("sync-save".into(), ui);
            wait_for(ui, "create bucket and sync S3 r1", settled).await;
            assert_eq!(peer.lock().unwrap().counts.bucket_puts, 1);
            let s3_status = ui
                .update(|_, cx| {
                    assert_ne!(active_vault(GenericS3, cx), dav_vault);
                    assert!(view.read(cx).button_bounds("sync-reset-profile").is_none());
                    workspace.read(cx).sync_status.clone()
                })
                .unwrap();

            button(("sync-provider", 1usize).into(), ui);
            frame(ui).await;
            ui.update(|_, cx| {
                for name in ["region", "bucket", "user", "secret", "password"] {
                    assert!(value(name, cx).is_empty(), "{name}");
                }
            })
            .unwrap();
            for (name, text) in [
                ("endpoint", dav.as_str()),
                ("prefix", "MicaSync"),
                ("user", "user"),
                ("secret", "wrong-password"),
                ("password", "candidate"),
            ] {
                edit_sync_input(&view, name, text, ui).await;
            }
            button("sync-save".into(), ui);
            wait_for(ui, "candidate WebDAV authentication error", |_, cx| {
                workspace.read(cx).last_sync_action_error.is_some()
            })
            .await;
            ui.update(|_, cx| {
                let ws = workspace.read(cx);
                assert!(
                    ws.last_sync_action_error
                        .as_deref()
                        .unwrap()
                        .contains("401")
                );
                assert!(view.read(cx).last_error_from_save());
                assert_eq!(ws.sync_config.provider, GenericS3);
                assert_eq!(ws.sync_status, s3_status);
                assert!(ws.saved_sync_profile(GenericWebDav).is_none());
            })
            .unwrap();

            button(("sync-provider", 0usize).into(), ui);
            frame(ui).await;
            ui.update(|_, cx| {
                for (name, text) in [
                    ("endpoint", dav.as_str()),
                    ("prefix", "MicaSync"),
                    ("user", "user"),
                    ("secret", "pass"),
                    ("password", ""),
                ] {
                    assert_eq!(value(name, cx).as_ref(), text, "{name}");
                }
                assert!(!view.read(cx).draft_scopes().snippets);
                assert!(!view.read(cx).last_error_from_save());
                assert_eq!(
                    view.read(cx)
                        .input("password")
                        .unwrap()
                        .read(cx)
                        .presentation()
                        .placeholder()
                        .as_str(),
                    "本机已解锁，不换绑金库可留空"
                );
            })
            .unwrap();
            button("sync-save".into(), ui);
            wait_for(ui, "switch back to the cached WebDAV vault", settled).await;
            ui.update(|_, cx| assert_eq!(active_vault(JianguoyunWebDav, cx), dav_vault))
                .unwrap();

            button(("sync-provider", 5usize).into(), ui);
            frame(ui).await;
            ui.update(|window, cx| {
                assert!(view.read(cx).button_bounds("sync-reset-profile").is_some());
                assert_eq!(value("secret", cx).as_ref(), "secret-key");
                assert!(view.read(cx).draft_scopes().snippets);
                for ix in 0..10usize {
                    reveal(window, cx, |cx| {
                        view.read(cx).button_bounds(("sync-provider", ix)).unwrap()
                    });
                }
            })
            .unwrap();
            peer.lock()
                .unwrap()
                .files
                .retain(|key, _| !key.starts_with("/my-first-bucket"));
            let before_loss = peer.lock().unwrap().counts.puts;
            button("sync-probe".into(), ui);
            wait_for(ui, "missing previously bound bucket", |_, cx| {
                !view.read(cx).probing()
            })
            .await;
            ui.update(|_, cx| {
                assert!(matches!(view.read(cx).probe_feedback(), Some(Err(s)) if s.contains("恢复该存储桶")));
                assert!(view.read(cx).button_bounds("sync-probe-bucket-warning").is_none());
            }).unwrap();
            edit_sync_input(&view, "password", "s3-master", ui).await;
            button("sync-save".into(), ui);
            wait_for(ui, "reject recreating the saved vault", settled).await;
            ui.update(|_, cx| {
                let ws = workspace.read(cx);
                let error = ws.last_sync_action_error.as_deref().unwrap();
                assert!(error.contains("NoSuchBucket"), "{error}");
                assert_eq!(ws.sync_config.vault_id.as_ref(), Some(&dav_vault));
            })
            .unwrap();
            assert_eq!(peer.lock().unwrap().counts.puts, before_loss);
            button("sync-reset-profile".into(), ui);
            frame(ui).await;
            ui.update(|_, cx| {
                let ws = workspace.read(cx);
                assert!(ws.saved_sync_profile(GenericS3).is_none());
                assert!(view.read(cx).button_bounds("sync-reset-profile").is_none());
                for name in ["endpoint", "region", "bucket", "user", "secret", "password"] {
                    assert!(value(name, cx).is_empty(), "{name}");
                }
                assert!(
                    cached_backend_secret_for(credentials.as_ref(), GenericS3, false)
                        .unwrap()
                        .is_none()
                );
                assert_eq!(
                    cached_backend_secret_for(credentials.as_ref(), JianguoyunWebDav, false)
                        .unwrap()
                        .unwrap()
                        .password_or_secret_key,
                    "pass"
                );
            })
            .unwrap();
        },
    );
    stop.send(()).unwrap();
    runtime.block_on(server).unwrap();
    let store = WorkspaceStore::open(db_path).unwrap();
    let profiles = store
        .read_kv_json::<SyncSavedProfiles>(KEY_SYNC_PROFILES)
        .unwrap()
        .unwrap();
    let active = store
        .read_kv_json::<SyncConfig>(KEY_SYNC_CONFIG)
        .unwrap()
        .unwrap();
    assert!(active.enabled && active.provider == JianguoyunWebDav);
    assert_eq!(
        profiles.get(JianguoyunWebDav).unwrap().vault_id,
        active.vault_id
    );
    assert!(profiles.get(GenericS3).is_none());
}

#[test]
fn git_settings_presets_credentials_and_ssh_key_dialog() {
    use gpui_kit::{ClipboardItem, Focusable as _, component::input::SelectAll};
    use mica_term_gpui::{
        domain::sync_backend_secret_key,
        sync::model::{SyncBackendSecret, SyncConfig, SyncProviderKind::*},
    };

    let dir =
        TestDirectory(std::env::temp_dir().join(format!("mica-git-form-{}", uuid::Uuid::new_v4())));
    let paths = AppPaths::from_root(&dir.0).unwrap();
    let saved = SyncConfig {
        provider: GitHub,
        endpoint: "https://github.com/mica/vault.git".into(),
        username_or_access_key: "alice".into(),
        remote_prefix: "folder".into(),
        git_branch: Some("mica-sync".into()),
        git_web_base: Some("https://github.com".into()),
        ..SyncConfig::default()
    };
    WorkspaceStore::open(&paths.db_path)
        .unwrap()
        .write_kv_json(mica_term_gpui::storage::store::KEY_SYNC_CONFIG, &saved)
        .unwrap();
    let credentials = Arc::new(MemoryCredentialStore::default());
    credentials
        .put_raw(
            sync_backend_secret_key(),
            &serde_json::to_string(&SyncBackendSecret::password("saved-pat")).unwrap(),
        )
        .unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    run_sync_ui(
        clipboard_platform::headless_with_clipboard(),
        paths,
        &runtime,
        credentials.clone(),
        async move |ui, ws, paths| {
            let view = open_sync_settings(ui, &ws, paths).await;
            let fields = [
                "device", "endpoint", "prefix", "region", "bucket", "user", "secret", "password",
                "branch", "web_base",
            ];
            let ids = |cx: &App| fields.map(|name| view.read(cx).input(name).unwrap().entity_id());
            let value = |name, cx: &App| view.read(cx).input(name).unwrap().read(cx).value();
            let initial = ui.update(|_, cx| ids(cx)).unwrap();
            for (index, provider) in [(7, GitLab), (8, Gitee), (9, GenericGit), (6, GitHub)] {
                sync_button(&view, ("sync-provider", index as usize), ui);
                frames(ui, 1, |window, cx| {
                    assert_eq!(ids(cx), initial);
                    assert_eq!(view.read(cx).draft_provider(), provider);
                    assert!(window.is_action_available_in(
                        &SelectAll,
                        &view.read(cx).input("branch").unwrap().focus_handle(cx)
                    ));
                    assert!(!window.is_action_available_in(
                        &SelectAll,
                        &view.read(cx).input("region").unwrap().focus_handle(cx)
                    ));
                    assert_eq!(
                        value("secret", cx).as_ref(),
                        if provider == GitHub { "saved-pat" } else { "" }
                    );
                })
                .await;
            }
            for page in [SettingsTab::Shortcuts, SettingsTab::Sync] {
                ui.update(|window, cx| click_dialog(("settings-page", page as usize), window, cx))
                    .unwrap();
                frames(ui, 1, |window, cx| {
                    assert_eq!(ids(cx), initial);
                    assert_eq!(
                        window.is_action_available_in(
                            &SelectAll,
                            &view.read(cx).input("branch").unwrap().focus_handle(cx)
                        ),
                        page == SettingsTab::Sync
                    );
                })
                .await;
            }
            for (name, foreign, original) in [
                (
                    "endpoint",
                    "https://other.example/mica/vault.git",
                    saved.endpoint.as_str(),
                ),
                ("user", "other", "alice"),
                ("web_base", "https://other.example", "https://github.com"),
            ] {
                edit_sync_input(&view, "secret", "saved-pat", ui).await;
                edit_sync_input(&view, name, foreign, ui).await;
                ui.update(|_, cx| assert!(value("secret", cx).is_empty()))
                    .unwrap();
                edit_sync_input(&view, name, original, ui).await;
                ui.update(|_, cx| assert_eq!(value("secret", cx).as_ref(), "saved-pat"))
                    .unwrap();
            }
            sync_button(&view, "sync-git-ssh", ui);
            frames(ui, 1, |_, cx| {
                assert_eq!(
                    value("endpoint", cx).as_ref(),
                    "git@github.com:mica/vault.git"
                )
            })
            .await;
            sync_button(&view, "sync-git-https", ui);
            frames(ui, 1, |_, cx| {
                assert_eq!(value("endpoint", cx).as_ref(), saved.endpoint)
            })
            .await;
            sync_button(&view, ("sync-provider", 9usize), ui);
            frame(ui).await;
            sync_button(&view, "sync-git-ssh", ui);
            frames(ui, 1, |_, cx| {
                assert_eq!(
                    value("endpoint", cx).as_ref(),
                    "git@git.example.com:owner/mica-vault.git"
                )
            })
            .await;
            edit_sync_input(
                &view,
                "endpoint",
                "ssh://git@local:2222/Org/It's%20Mine.git",
                ui,
            )
            .await;
            sync_button(&view, "sync-ssh-generate", ui);
            let generated = ui
                .update(|_, cx| {
                    let public = view.read(cx).draft_ssh_public_key().unwrap().to_owned();
                    assert!(
                        public.starts_with("ssh-ed25519 ")
                            && public.ends_with("mica-term-git-sync")
                    );
                    assert_eq!(
                        cx.read_from_clipboard().unwrap().text().as_deref(),
                        Some(public.as_str())
                    );
                    cx.write_to_clipboard(ClipboardItem::new_string("other".into()));
                    public
                })
                .unwrap();
            frame(ui).await;
            sync_button(&view, "sync-ssh-copy-pub", ui);
            ui.update(|_, cx| {
                assert_eq!(cx.read_from_clipboard().unwrap().text().unwrap(), generated)
            })
            .unwrap();
            sync_button(&view, "sync-ssh-import", ui);
            frame(ui).await;
            ui.update(|window, cx| {
                window.dispatch_keystroke(Keystroke::parse("enter").unwrap(), cx);
                click_dialog("sync-ssh-import-ok", window, cx);
            })
            .unwrap();
            frames(ui, 1, |window, cx| {
                assert!(dialog_button_bounds("sync-ssh-import-ok", window, cx).is_some());
                assert_eq!(
                    view.read(cx).draft_ssh_public_key(),
                    Some(generated.as_str())
                );
            })
            .await;
            ui.update(|window, cx| click_dialog("sync-ssh-import-cancel", window, cx))
                .unwrap();
            wait_for(ui, "dismiss cancelled key import", |w, cx| {
                dialog_button_bounds("sync-ssh-import-ok", w, cx).is_none()
            })
            .await;
            sync_button(&view, "sync-ssh-import", ui);
            frame(ui).await;
            let key = ssh::generate_ssh_keypair(ssh::SshKeyAlgorithm::Ed25519, "import-test", None)
                .unwrap();
            let pem = ui
                .update(|window, cx| {
                    let pem = window
                        .focused_input(cx)
                        .unwrap()
                        .as_textarea()
                        .unwrap()
                        .clone();
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        key.private_key_openssh.to_string(),
                    ));
                    assert!(window.dispatch_keystroke(Keystroke::parse("ctrl-v").unwrap(), cx));
                    pem
                })
                .unwrap();
            frame(ui).await;
            ui.update(|window, cx| {
                assert!(
                    pem.read(cx).value().as_ref() == key.private_key_openssh.as_str(),
                    "paste must preserve multiline PEM"
                );
                click_dialog("sync-ssh-import-ok", window, cx);
            })
            .unwrap();
            wait_for(ui, "accepted imported key", |w, cx| {
                dialog_button_bounds("sync-ssh-import-ok", w, cx).is_none()
            })
            .await;
            ui.update(|_, cx| {
                assert_eq!(
                    view.read(cx).draft_ssh_public_key(),
                    Some(key.meta.public_key_openssh.as_str())
                )
            })
            .unwrap();
            sync_button(&view, ("sync-provider", 6usize), ui);
            frame(ui).await;
            sync_button(&view, "sync-reset-profile", ui);
            frame(ui).await;
            ui.update(|_, cx| {
                let ws = ws.read(cx);
                assert!(!ws.sync_config.has_configured_target());
                assert!(ws.saved_sync_profile(GitHub).is_none());
                for name in ["endpoint", "prefix", "user", "branch", "web_base", "secret"] {
                    assert!(value(name, cx).is_empty(), "{name}");
                }
            })
            .unwrap();
            assert!(
                mica_term_gpui::sync::engine::cached_backend_secret_for(
                    credentials.as_ref(),
                    GitHub,
                    true
                )
                .unwrap()
                .is_none()
            );
        },
    );
}

#[test]
fn git_settings_pair_over_ssh_and_stop_public_http_push() {
    use git_peer::{HttpTraffic, SshKeys};
    use mica_term_gpui::{
        domain::SnippetItem,
        sync::model::SyncError,
        ui::workspace::{SyncTimelineState, SyncUiStatus},
    };
    use parking_lot::Mutex;
    use russh::keys::{HashAlg, PublicKey};

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let keys = Arc::new(Mutex::new(SshKeys {
        host: git_peer::key(),
        authorized: None,
    }));
    let ssh = git_peer::git_ssh(&runtime, keys.clone());
    let ssh_addr = ssh.addr;
    let endpoint = format!("ssh://git@{ssh_addr}/Org/It's%20Mine.git");
    let traffic = Arc::new(Mutex::new(HttpTraffic::default()));
    let (http, repo) = git_peer::git_http(&runtime, traffic.clone());
    let http_endpoint = format!("http://{}/org/repo", http.addr);
    let dir =
        TestDirectory(std::env::temp_dir().join(format!("mica-git-pair-{}", uuid::Uuid::new_v4())));
    let paths = AppPaths::from_root(&dir.0).unwrap();
    run_sync_ui(
        clipboard_platform::headless_with_clipboard(),
        paths,
        &runtime,
        Arc::default(),
        async move |ui, ws, paths| {
            let hosts = ssh::KnownHostsStore::new(&paths.known_hosts_path);
            let original = keys.lock().host.public_key().clone();
            let trusted = || {
                hosts
                    .verify(&ssh_addr.ip().to_string(), ssh_addr.port(), &original)
                    .unwrap()
            };
            let view = open_sync_settings(ui, &ws, paths).await;
            let button = |id: ElementId, ui: &mut AsyncWindowContext| sync_button(&view, id, ui);
            let value = |name, cx: &App| view.read(cx).input(name).unwrap().read(cx).value();
            let settled = |_: &mut Window, cx: &mut App| {
                let ws = ws.read(cx);
                !matches!(ws.sync_status, SyncUiStatus::Syncing(_))
                    && !ws.sync_timeline_state.is_loading()
            };
            let check_pair = |cx: &App| {
                let ws = ws.read(cx);
                assert_eq!(ws.last_sync_action_error, None);
                assert!(
                    matches!(ws.sync_status, SyncUiStatus::Idle { revision: 1, .. }),
                    "{:?}",
                    ws.sync_status
                );
                assert_eq!(ws.sync_timeline_state, SyncTimelineState::Ready);
                assert!(
                    ws.sync_timeline
                        .iter()
                        .any(|s| s.revision == Some(1) && s.can_restore)
                );
                assert_eq!(value("branch", cx).as_ref(), "main");
                assert_eq!(
                    view.read(cx)
                        .input("password")
                        .unwrap()
                        .read(cx)
                        .presentation()
                        .placeholder()
                        .as_str(),
                    "本机已解锁，不换绑金库可留空"
                );
            };
            button("sync-auto".into(), ui);
            button(("sync-provider", 9usize).into(), ui);
            frame(ui).await;
            edit_sync_input(&view, "endpoint", &endpoint, ui).await;
            button("sync-ssh-generate".into(), ui);
            let public = ui
                .update(|_, cx| {
                    let public = view.read(cx).draft_ssh_public_key().unwrap().to_owned();
                    assert_eq!(
                        cx.read_from_clipboard().unwrap().text().as_deref(),
                        Some(public.as_str())
                    );
                    public
                })
                .unwrap();
            keys.lock().authorized = Some(PublicKey::from_openssh(&public).unwrap());
            for confirm in [false, true] {
                button("sync-probe".into(), ui);
                wait_for(ui, "first-use fingerprint dialog", |w, cx| {
                    dialog_button_bounds("confirm-dialog-ok", w, cx).is_some()
                })
                .await;
                ui.update(|w, cx| {
                    click_dialog(
                        if confirm {
                            "confirm-dialog-ok"
                        } else {
                            "confirm-dialog-cancel"
                        },
                        w,
                        cx,
                    )
                })
                .unwrap();
                wait_for(ui, "SSH connection probe", |w, cx| {
                    !view.read(cx).probing()
                        && dialog_button_bounds("confirm-dialog-ok", w, cx).is_none()
                })
                .await;
                ui.update(|_, cx| {
                    let feedback = view.read(cx).probe_feedback();
                    if confirm {
                        assert!(
                            matches!(feedback, Some(Ok(s)) if s.contains("连接成功")),
                            "{feedback:?}"
                        );
                        assert_eq!(trusted(), ssh::KnownHostStatus::Trusted);
                    } else {
                        assert!(
                            matches!(feedback, Some(Err(s)) if s.contains("拒绝未知主机指纹")),
                            "{feedback:?}"
                        );
                        assert!(matches!(trusted(), ssh::KnownHostStatus::Unknown { .. }));
                    }
                })
                .unwrap();
            }
            edit_sync_input(&view, "password", "git-master", ui).await;
            button("sync-save".into(), ui);
            wait_for(ui, "SSH r1 and timeline", settled).await;
            ui.update(|_, cx| check_pair(cx)).unwrap();
            button(("sync-provider", 5usize).into(), ui);
            frames(ui, 1, |_, cx| {
                assert!(view.read(cx).draft_ssh_public_key().is_none());
                for name in ["user", "secret", "branch", "web_base"] {
                    assert!(value(name, cx).is_empty());
                }
            })
            .await;
            button(("sync-provider", 9usize).into(), ui);
            frames(ui, 1, |_, cx| {
                assert_eq!(view.read(cx).draft_ssh_public_key(), Some(public.as_str()));
                assert_eq!(value("endpoint", cx).as_ref(), endpoint);
            })
            .await;
            edit_sync_input(&view, "endpoint", "ssh://git@foreign:2222/Org/Repo.git", ui).await;
            ui.update(|_, cx| assert!(view.read(cx).draft_ssh_public_key().is_none()))
                .unwrap();
            button("sync-probe".into(), ui);
            wait_for(ui, "foreign target rejected before dialing", |_, cx| {
                !view.read(cx).probing()
            })
            .await;
            ui.update(|_, cx| assert!(matches!(view.read(cx).probe_feedback(), Some(Err(s)) if s.contains("请填写同步专用 SSH 私钥")))).unwrap();
            edit_sync_input(&view, "endpoint", &endpoint, ui).await;
            ui.update(|_, cx| {
                assert_eq!(view.read(cx).draft_ssh_public_key(), Some(public.as_str()))
            })
            .unwrap();

            let changed = git_peer::key();
            let actual = changed.public_key().fingerprint(HashAlg::Sha256);
            keys.lock().host = changed;
            button("sync-now".into(), ui);
            wait_for(ui, "changed SSH host key", settled).await;
            ui.update(|w, cx| {
                let ws = ws.read(cx);
                let error = ws.last_sync_action_error.as_ref().unwrap();
                assert!(
                    error.contains(&format!("预期：{}", original.fingerprint(HashAlg::Sha256)))
                        && error.contains(&format!("实际：{actual}")),
                    "{error}"
                );
                assert!(dialog_button_bounds("confirm-dialog-ok", w, cx).is_none());
                assert_eq!(trusted(), ssh::KnownHostStatus::Trusted);
            })
            .unwrap();

            button(("sync-provider", 6usize).into(), ui);
            frame(ui).await;
            edit_sync_input(&view, "endpoint", &http_endpoint, ui).await;
            edit_sync_input(&view, "secret", "token", ui).await;
            edit_sync_input(&view, "password", "http-master", ui).await;
            button("sync-save".into(), ui);
            wait_for(ui, "private GitHub repository r1", settled).await;
            ui.update(|_, cx| check_pair(cx)).unwrap();
            let tip = repo.line(&["rev-parse", "HEAD"], b"");
            {
                let mut traffic = traffic.lock();
                assert!(traffic.pack_bytes > 0, "private pairing must upload a pack");
                traffic.pack_bytes = 0;
                traffic.public = true;
            }
            ui.update(|_, cx| {
                ws.update(cx, |ws, cx| {
                    ws.save_snippet(
                        SnippetItem {
                            id: "private-only".into(),
                            title: "local edit".into(),
                            group: String::new(),
                            command: "pwd".into(),
                            auto_enter: false,
                        },
                        cx,
                    )
                })
            })
            .unwrap();
            frame(ui).await;
            button("sync-now".into(), ui);
            wait_for(ui, "visibility change before push", settled).await;
            ui.update(|_, cx| {
                assert_eq!(
                    ws.read(cx).last_sync_action_error,
                    Some(
                        SyncError::RepositoryNotPrivate {
                            visibility: "public".into()
                        }
                        .to_string()
                    )
                )
            })
            .unwrap();
            assert_eq!(traffic.lock().pack_bytes, 0);
            assert_eq!(repo.line(&["rev-parse", "HEAD"], b""), tip);
        },
    );
    ssh.stop(&runtime);
    http.stop(&runtime);
}

#[test]
fn custom_theme_editor_and_vscode_variants_dialogs_save_and_apply() {
    let path = std::env::temp_dir().join(format!("mica-diy-themes-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&path).unwrap();
    let dir = TestDirectory(path);
    let paths = AppPaths::from_root(&dir.0).unwrap();
    let store = WorkspaceStore::open(&paths.db_path).unwrap();
    let snapshot = store.load_snapshot().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();

    gpui_kit::platform::headless()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
            register_keybindings(cx);
            register_bundled_fonts(cx);

            let bounds = Bounds::centered(None, size(px(1200.), px(780.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..TitleBar::window_options()
            };
            let (handle, workspace) = gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    MicaWorkspace::new(
                        paths.clone(),
                        store,
                        snapshot,
                        Arc::new(MemoryCredentialStore::default()),
                        runtime.handle().clone(),
                        window,
                        cx,
                    )
                })
            })
            .unwrap();

            handle
                .update(cx, |_, window, cx| {
                    window.resize(size(px(1200.), px(780.)));
                    window.bounds_changed(cx);

                    // 1. Open Settings -> Themes, then stack Theme Editor dialog on top and save
                    open_settings_modal_at(
                        workspace.clone(),
                        paths.clone(),
                        SettingsTab::Themes,
                        window,
                        cx,
                    );
                    window.refresh();
                    window.draw(cx).clear(cx);
                    assert!(window.has_active_dialog(cx));

                    let mut seed = builtin_default_dark();
                    seed.term_bg = 0x101B24;
                    open_theme_editor_dialog(workspace.clone(), None, seed, window, cx);
                    window.refresh();
                    window.draw(cx).clear(cx);

                    let save_b = dialog_button_bounds("theme-editor-save", window, cx)
                        .expect("theme editor save button");
                    click(save_b.center(), window, cx);
                    window.refresh();
                    window.draw(cx).clear(cx);

                    // Editor popped, Settings dialog remains open, custom theme active!
                    assert!(window.has_active_dialog(cx));
                    let active_id = workspace.read(cx).settings.dark_theme.clone();
                    assert!(
                        active_id.starts_with("custom-file:"),
                        "expected custom theme id, got {active_id}"
                    );
                    assert_eq!(
                        ThemeRegistry::global().current().get(&active_id).unwrap().term_bg,
                        0x101B24
                    );

                    // 2. Stack VS Code multi-variant dialog (e.g. Noctis dark + light) and import
                    let mut noctis_dark = builtin_default_dark();
                    noctis_dark.name = "Noctis".into();
                    noctis_dark.term_bg = 0x1B2932;
                    let mut noctis_lux = builtin_default_light();
                    noctis_lux.name = "Noctis Lux".into();
                    noctis_lux.term_bg = 0xFEF8EC;

                    open_vscode_variants_dialog(
                        workspace.clone(),
                        FetchedVsCodeExtension {
                            source_label: "liviuschera.noctis".into(),
                            slug_prefix: "liviuschera-noctis".into(),
                            themes: vec![noctis_dark, noctis_lux],
                        },
                        window,
                        cx,
                    );
                    window.refresh();
                    window.draw(cx).clear(cx);

                    let import_b = dialog_button_bounds("vscode-variants-ok", window, cx)
                        .expect("vscode variants import button");
                    click(import_b.center(), window, cx);
                    window.refresh();
                    window.draw(cx).clear(cx);

                    let pack = ThemeRegistry::global().current();
                    assert_eq!(pack.loaded_custom_count(), 3);
                    let vs_active = workspace.read(cx).settings.dark_theme.clone();
                    assert_eq!(pack.get(&vs_active).unwrap().name, "Noctis");
                    assert_eq!(pack.get(&vs_active).unwrap().term_bg, 0x1B2932);

                    window.close_dialog(cx);
                    assert!(!window.has_active_dialog(cx));
                })
                .unwrap();

            ThemeRegistry::global().reload_from_dir(None);
            cx.spawn(async |cx| cx.update(|cx| cx.quit())).detach();
        });
}
