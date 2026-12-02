//! Clean GPUI Kit Dialog modals for SSH Hosts, Folders, Keychain, Snippets, SFTP Editor,
//! Destructive Confirmations, and Settings.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonCustomVariant, ButtonVariants as _},
    checkbox::Checkbox,
    color_picker::{ColorPickerEvent, ColorPickerState, ColorSelect},
    dialog::{Dialog, DialogContent, DialogFooter},
    h_flex,
    input::{Editor, EditorState, Input, InputEvent, InputState, Textarea, TextareaState},
    menu::{DropdownMenu as _, PopupMenuItem},
    notification::Notification,
    scroll::ScrollableElement as _,
    searchable_list::{SearchableListItem, SearchableVec},
    select::{Select, SelectEvent, SelectState},
    switch::Switch,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, ClipboardItem, Context, ElementId, Entity, FocusHandle,
    Focusable as _, FontWeight, Global, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, PathPromptOptions, Pixels, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, TextAlign, TextRun, Window, WindowId, canvas, div, prelude::FluentBuilder as _, px,
};

use crate::domain::{
    BUNDLED_SARASA_FONT_FAMILY, HostNode, HostNodeKind, KeychainEntry, KeychainKind,
    RightClickAction, SecretPayload, ShortcutAction, ShortcutCategory, ShortcutChord,
    ShortcutConfig, SnippetItem, SshAuthConfig, SshHostConfig, SshProxyConfig, format_chord,
};
use crate::logging::{open_directory_in_file_manager, read_recent_logs};
use crate::sftp::{
    RemoteEntry, UploadConflictPolicy, format_mode_octal, parse_octal_mode,
    validate_single_remote_name,
};
use crate::ssh::{SshKeyAlgorithm, SshKeyPublicMeta, generate_ssh_keypair, inspect_private_key};
use crate::storage::AppPaths;
use crate::sync::{
    engine::{self, RemoteProbeOutcome, RestoreMode},
    git::{git_address_for_transport, is_ssh_address},
    http_client::is_same_sync_target,
    model::{SyncBackendSecret, SyncConfig, SyncError, SyncProviderKind, SyncScopeConfig},
};
use crate::syntax::SyntaxRegistry;
use crate::terminal::{TerminalPalette, colors::rgb_to_hsla};
use crate::ui::fonts::{TerminalFont, font_choices, installed_font_names};
use crate::ui::theme::{hsla_to_hex, macos_hex, macos_inset_group, macos_segmented_track};
use crate::ui::theme_catalog::{
    ThemeCategory, ThemeRegistry, ThemeSpec, derive_chrome_surfaces, ensure_readable_fg,
    format_hex_rgb, relative_luminance,
};
use crate::ui::vscode_theme::{FetchedVsCodeExtension, parse_vscode_theme_source};
use crate::ui::workspace::{
    MicaWorkspace, SyncTimelineState, SyncUiStatus, spawn_ssh_host_key_prompt_bridge,
};
use zeroize::Zeroizing;

fn field_block(label: &'static str, control: impl IntoElement, cx: &App) -> gpui_kit::Div {
    v_flex()
        .gap_1p5()
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(control)
}

fn modal_shell(dialog: Dialog, cx: &App) -> Dialog {
    dialog
        .bg(cx.theme().popover)
        .rounded(cx.theme().radius_lg)
        .p_6()
}

fn dialog_body() -> gpui_kit::Div {
    v_flex().w_full().min_w_0().gap_3p5()
}

fn modal_footer(cx: &App) -> DialogFooter {
    DialogFooter::new()
        .pt_3p5()
        .border_t_1()
        .border_color(cx.theme().border)
        .gap_2()
}

fn footer_button(id: &'static str) -> Button {
    Button::new(id).px_3p5().border_1()
}

fn small_button(id: impl Into<ElementId>) -> Button {
    Button::new(id).small().h(px(28.0)).px_3().border_1()
}

fn choice_button(id: impl Into<ElementId>, selected: bool, cx: &App) -> Button {
    small_button(id)
        .secondary()
        .selected(selected)
        .when(selected, |button| button.border_color(cx.theme().primary))
}

type BoundsSlot = Rc<Cell<Option<Bounds<Pixels>>>>;
type WeakBoundsSlot = Weak<Cell<Option<Bounds<Pixels>>>>;

fn bounds_frame(slot: &BoundsSlot) -> gpui_kit::Div {
    let slot = slot.clone();
    div().relative().on_prepaint(move |bounds, _, _| slot.set(Some(bounds)))
}

// Navigation exists before the lazy sync view, and child dialogs have their own lifetimes.
// Only the open dialogs own these slots.
#[derive(Default)]
struct DialogButtonSlots(HashMap<(WindowId, ElementId), WeakBoundsSlot>);

impl Global for DialogButtonSlots {}

fn dialog_button_slots<const N: usize>(
    ids: [ElementId; N],
    window: &Window,
    cx: &mut App,
) -> [BoundsSlot; N] {
    let slots = &mut cx.default_global::<DialogButtonSlots>().0;
    slots.retain(|_, slot| slot.strong_count() != 0);
    ids.map(|id| {
        let slot = BoundsSlot::default();
        slots.insert(
            (window.window_handle().window_id(), id),
            Rc::downgrade(&slot),
        );
        slot
    })
}

#[doc(hidden)]
pub fn dialog_button_bounds(
    id: impl Into<ElementId>,
    window: &Window,
    cx: &App,
) -> Option<Bounds<Pixels>> {
    cx.try_global::<DialogButtonSlots>()?
        .0
        .get(&(window.window_handle().window_id(), id.into()))?
        .upgrade()?
        .get()
}

fn form_segments<T: Copy + Eq + 'static>(
    selection: &Rc<Cell<T>>,
    options: impl IntoIterator<Item = (&'static str, T, &'static str)>,
    cx: &App,
) -> gpui_kit::Div {
    let style = ButtonCustomVariant::new(cx)
        .hover(cx.theme().list_hover)
        .active(cx.theme().tab_active);
    macos_segmented_track(cx)
        .h(px(32.0))
        .p(px(3.0))
        .children(options.into_iter().map(|(id, value, label)| {
            let selection = selection.clone();
            Button::new(id)
                .custom(style)
                .border_1()
                .selected(selection.get() == value)
                .small()
                .flex_1()
                .h(px(26.0))
                .rounded(px(5.0))
                .label(label)
                .on_click(move |_, window, _| {
                    selection.set(value);
                    window.refresh();
                })
        }))
}

pub fn open_confirm_dialog(
    title: impl Into<SharedString>,
    message: impl Into<SharedString>,
    confirm_label: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
) {
    let title = title.into();
    let message = message.into();
    let confirm_label = confirm_label.into();
    let confirm_cb = Rc::new(on_confirm);
    let [cancel_bounds, ok_bounds] = dialog_button_slots(
        ["confirm-dialog-cancel".into(), "confirm-dialog-ok".into()],
        window,
        cx,
    );

    window.open_dialog(cx, move |dialog, _, cx| {
        let cb = confirm_cb.clone();
        modal_shell(dialog, cx)
            .on_ok(|_, _, _| false)
            .title(title.clone())
            .w(px(420.0))
            .child(
                div()
                    .text_sm()
                    .line_height(px(21.0))
                    .text_color(cx.theme().foreground)
                    .child(message.clone()),
            )
            .footer(
                modal_footer(cx)
                    .child(bounds_frame(&cancel_bounds).child(
                        footer_button("confirm-dialog-cancel")
                            .label("取消")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ))
                    .child(bounds_frame(&ok_bounds).child(
                        footer_button("confirm-dialog-ok")
                            .danger()
                            .label(confirm_label.clone())
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                cb(window, cx);
                            }),
                    )),
            )
    });
}

pub fn open_multiline_paste_confirm_dialog(
    text: String,
    window: &mut Window,
    cx: &mut App,
    on_confirm: impl Fn(&str, &mut App) + 'static,
) {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let line_vec: Vec<&str> = normalized.lines().collect();
    let line_count = line_vec.len().max(1);
    let title = if line_count == 1 {
        "粘贴含换行的命令（将立即执行）？".to_string()
    } else {
        format!("粘贴 {line_count} 行文本？")
    };
    let preview = line_vec.into_iter().take(6).collect::<Vec<_>>().join("\n");
    let confirm = Rc::new(move |cx: &mut App| on_confirm(&text, cx));
    window.open_alert_dialog(cx, move |dialog, _, cx| {
        let confirm = confirm.clone();
        dialog
            .confirm()
            .title(title.clone())
            .ok_text("确认粘贴")
            .cancel_text("取消")
            .child(
                div()
                    .text_sm()
                    .child("当前终端未开启括号粘贴保护，换行可能立即执行命令。"),
            )
            .child(
                div()
                    .font_family(BUNDLED_SARASA_FONT_FAMILY)
                    .text_xs()
                    .p_2()
                    .overflow_hidden()
                    .max_h(px(144.))
                    .bg(cx.theme().muted)
                    .child(preview.clone()),
            )
            .on_ok(move |_, _, cx| {
                confirm(cx);
                true
            })
    });
}

pub fn open_simple_name_dialog(
    title: &'static str,
    label: &'static str,
    initial_value: &str,
    window: &mut Window,
    cx: &mut App,
    on_submit: impl Fn(String, &mut Window, &mut App) + 'static,
) {
    let initial = initial_value.to_string();
    let input = cx.new(|cx| {
        let mut st = InputState::new(window, cx).placeholder("请输入名称");
        if !initial.is_empty() {
            st.set_value(initial, window, cx);
        }
        st
    });
    let first_focus = Cell::new(true);
    let submit_cb = Rc::new(on_submit);

    window.open_dialog(cx, move |dialog, window, cx| {
        if first_focus.replace(false) {
            input.focus_handle(cx).focus(window, cx);
        }
        let inp_ok = input.clone();
        let cb = submit_cb.clone();

        modal_shell(dialog, cx)
            .title(title)
            .w(px(420.0))
            .child(dialog_body().child(field_block(label, Input::new(&input), cx)))
            .footer(
                modal_footer(cx)
                    .child(
                        footer_button("simple-dialog-cancel")
                            .label("取消")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        footer_button("simple-dialog-ok")
                            .primary()
                            .label("确定")
                            .on_click(move |_, window, cx| {
                                let val = inp_ok.read(cx).value().trim().to_string();
                                if !val.is_empty() {
                                    cb(val, window, cx);
                                    window.close_dialog(cx);
                                }
                            }),
                    ),
            )
    });
}

const COMMON_EDITOR_LANGUAGES: &[(&str, &str)] = &[
    ("Bourne Again Shell (bash)", "Shell / Bash"),
    ("JSON", "JSON"),
    ("YAML", "YAML"),
    ("TOML", "TOML"),
    ("INI", "INI / Conf"),
    ("nginx", "Nginx"),
    ("Dockerfile", "Dockerfile"),
    ("Makefile", "Makefile"),
    ("Python", "Python"),
    ("Rust", "Rust"),
    ("Go", "Go"),
    ("JavaScript", "JavaScript"),
    ("TypeScript", "TypeScript"),
    ("SQL", "SQL"),
    ("HTML", "HTML"),
    ("CSS", "CSS"),
    ("XML", "XML"),
    ("Markdown", "Markdown"),
    ("Diff", "Diff / Patch"),
    ("C", "C"),
    ("C++", "C++"),
];

pub fn open_remote_editor_dialog(
    file_name: &str,
    remote_path: &str,
    initial_content: &str,
    font_family: &str,
    font_size: f32,
    window: &mut Window,
    cx: &mut App,
    on_save: impl Fn(String, &mut App) -> gpui_kit::Task<anyhow::Result<()>> + 'static,
) {
    let pack = SyntaxRegistry::global().current();
    let first_line = initial_content.lines().next();
    let detected_lang = pack
        .find_syntax(Some(file_name), first_line)
        .map(|s| s.name.clone())
        .unwrap_or_else(|| "Plain Text".to_string());

    let text_init = initial_content.to_string();
    let init_lang_for_editor = detected_lang.clone();
    let editor = cx.new(|cx| {
        let mut st = EditorState::new(window, cx)
            .language(init_lang_for_editor)
            .default_value(text_init);
        st.set_highlighter_factory(SyntaxRegistry::editor_highlighter_factory(), cx);
        st
    });

    let active_lang = Rc::new(RefCell::new(detected_lang.clone()));
    let custom_langs: Vec<String> = pack
        .custom_entries
        .iter()
        .filter_map(|e| e.syntax_name.clone())
        .collect();
    let editor_font = TerminalFont::resolve(font_family, cx.theme().mode.is_dark(), || {
        installed_font_names(cx)
    })
    .font
    .family;
    let editor_px = font_size.clamp(11.0, 24.0);
    let title_str = format!("编辑远程文件 · {file_name}");
    let path_str = remote_path.to_string();
    let save_cb = Rc::new(on_save);
    let saving = Rc::new(Cell::new(false));

    window.open_dialog(cx, move |dialog, _, cx| {
        let saving = saving.clone();
        let ed_save = editor.clone();
        let ed_lang = editor.clone();
        let cb = save_cb.clone();
        let cur_lang = active_lang.borrow().clone();
        let lang_state_menu = active_lang.clone();
        let detected_for_menu = detected_lang.clone();
        let custom_for_menu = custom_langs.clone();

        let lang_badge_label = if cur_lang == "Plain Text" {
            "纯文本 (Plain Text)".to_string()
        } else {
            COMMON_EDITOR_LANGUAGES
                .iter()
                .find(|(id, _)| *id == cur_lang)
                .map(|(_, label)| (*label).to_string())
                .unwrap_or_else(|| cur_lang.clone())
        };

        modal_shell(dialog, cx)
            .title(title_str.clone())
            .w(px(820.0))
            .child(
                dialog_body()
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
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(path_str.clone()),
                            )
                            .child(
                                small_button("remote-editor-lang-picker")
                                    .flex_shrink_0()
                                    .secondary()
                                    .icon(LucideIcon::Code)
                                    .label(format!("语法: {lang_badge_label}"))
                                    .dropdown_menu(move |mut menu, _, _| {
                                        let mut seen = std::collections::HashSet::new();

                                        // 1. Plain Text option
                                        {
                                            let ed = ed_lang.clone();
                                            let st = lang_state_menu.clone();
                                            seen.insert("Plain Text".to_string());
                                            menu = menu.item(
                                                PopupMenuItem::new("纯文本 (Plain Text)")
                                                    .checked(cur_lang == "Plain Text")
                                                    .on_click(move |_, window, cx| {
                                                        *st.borrow_mut() = "Plain Text".to_string();
                                                        ed.update(cx, |s, cx| {
                                                            s.set_highlighter("Plain Text", cx);
                                                            s.apply_highlighter_fold_candidates(Vec::new(), cx);
                                                        });
                                                        window.refresh();
                                                    }),
                                            );
                                        }

                                        // 2. Auto-detected syntax (if outside curated presets)
                                        if detected_for_menu != "Plain Text"
                                            && !COMMON_EDITOR_LANGUAGES
                                                .iter()
                                                .any(|(id, _)| *id == detected_for_menu)
                                            && seen.insert(detected_for_menu.clone())
                                        {
                                            let lang_id = detected_for_menu.clone();
                                            let ed = ed_lang.clone();
                                            let st = lang_state_menu.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new(format!(
                                                    "{lang_id} (自动识别)"
                                                ))
                                                .checked(cur_lang == lang_id)
                                                .on_click(move |_, window, cx| {
                                                    *st.borrow_mut() = lang_id.clone();
                                                    ed.update(cx, |s, cx| {
                                                        s.set_highlighter(lang_id.clone(), cx);
                                                    });
                                                    window.refresh();
                                                }),
                                            );
                                        }

                                        // 3. User-installed custom extensions
                                        if !custom_for_menu.is_empty() {
                                            menu = menu.separator();
                                            for cust in &custom_for_menu {
                                                if !seen.insert(cust.clone()) {
                                                    continue;
                                                }
                                                let lang_id = cust.clone();
                                                let ed = ed_lang.clone();
                                                let st = lang_state_menu.clone();
                                                menu = menu.item(
                                                    PopupMenuItem::new(format!(
                                                        "{lang_id} (拓展)"
                                                    ))
                                                    .checked(cur_lang == lang_id)
                                                    .on_click(move |_, window, cx| {
                                                        *st.borrow_mut() = lang_id.clone();
                                                        ed.update(cx, |s, cx| {
                                                            s.set_highlighter(lang_id.clone(), cx);
                                                        });
                                                        window.refresh();
                                                    }),
                                                );
                                            }
                                        }

                                        // 4. Common server & developer languages
                                        menu = menu.separator();
                                        for &(syn_id, label) in COMMON_EDITOR_LANGUAGES {
                                            if !seen.insert(syn_id.to_string()) {
                                                continue;
                                            }
                                            let lang_id = syn_id.to_string();
                                            let ed = ed_lang.clone();
                                            let st = lang_state_menu.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new(label)
                                                    .checked(cur_lang == syn_id)
                                                    .on_click(move |_, window, cx| {
                                                        *st.borrow_mut() = lang_id.clone();
                                                        ed.update(cx, |s, cx| {
                                                            s.set_highlighter(lang_id.clone(), cx);
                                                        });
                                                        window.refresh();
                                                    }),
                                            );
                                        }
                                        menu
                                    }),
                            ),
                    )
                    .child(
                        Editor::new(&editor)
                            .h(px(412.0))
                            .readonly(saving.get())
                            .font_family(editor_font.clone())
                            .text_size(px(editor_px))
                            .text_color(
                                cx.theme()
                                    .highlight_theme
                                    .style
                                    .editor_foreground
                                    .unwrap_or(cx.theme().foreground),
                            ),
                    ),
            )
            .footer(
                modal_footer(cx)
                    .child(
                        footer_button("remote-edit-cancel")
                            .disabled(saving.get())
                            .label("取消")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        footer_button("remote-edit-save")
                            .primary()
                            .disabled(saving.get())
                            .label(if saving.get() { "保存中…" } else { "保存到服务器" })
                            .on_click(move |_, window, cx| {
                                if saving.replace(true) {
                                    return;
                                }
                                let content = ed_save.read(cx).text().to_string();
                                let write = cb(content, cx);
                                let saving = saving.clone();
                                window.refresh();
                                window
                                    .spawn(cx, async move |cx| {
                                        let result = write.await;
                                        let _ = cx.update(|window, cx| {
                                            saving.set(false);
                                            match result {
                                                Ok(()) => window.close_dialog(cx),
                                                Err(err) => {
                                                    window.push_notification(
                                                        Notification::error(format!(
                                                            "保存失败：{err:#}"
                                                        )),
                                                        cx,
                                                    );
                                                    window.refresh();
                                                }
                                            }
                                        });
                                    })
                                    .detach();
                            }),
                    ),
            )
    });
}

#[derive(Clone)]
struct ModalChoice {
    value: SharedString,
    label: SharedString,
}

impl SearchableListItem for ModalChoice {
    type Value = SharedString;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &SharedString {
        &self.value
    }
}

fn error_banner_el(msg: impl Into<SharedString>, cx: &App) -> gpui_kit::Div {
    div()
        .px_3()
        .py_1p5()
        .rounded(cx.theme().radius)
        .bg(cx.theme().danger.opacity(0.14))
        .text_xs()
        .text_color(cx.theme().danger)
        .child(msg.into())
}

pub fn open_sftp_name_dialog(
    title: &'static str,
    label: &'static str,
    initial_value: &str,
    offer_open_editor: bool,
    window: &mut Window,
    cx: &mut App,
    on_submit: impl Fn(String, bool, &mut Window, &mut App) + 'static,
) {
    let initial = initial_value.to_string();
    let input = cx.new(|cx| {
        let mut st = InputState::new(window, cx).placeholder("请输入合法文件名（不含 /）");
        if !initial.is_empty() {
            st.set_value(initial, window, cx);
        }
        st
    });
    let open_editor = Rc::new(Cell::new(offer_open_editor));
    let error_msg = Rc::new(RefCell::new(Option::<String>::None));
    let first_focus = Cell::new(true);
    let submit_cb = Rc::new(on_submit);

    window.open_dialog(cx, move |dialog, window, cx| {
        if first_focus.replace(false) {
            input.focus_handle(cx).focus(window, cx);
        }
        let inp_ok = input.clone();
        let cb = submit_cb.clone();
        let open_toggle = open_editor.clone();
        let open_val = open_editor.clone();
        let err_state = error_msg.clone();
        let cur_err = error_msg.borrow().clone();

        modal_shell(dialog, cx)
            .title(title)
            .w(px(440.0))
            .child(
                dialog_body()
                    .children(cur_err.map(|e| error_banner_el(e, cx)))
                    .child(field_block(label, Input::new(&input), cx))
                    .children(offer_open_editor.then(|| {
                        Checkbox::new("sftp-new-file-open-editor")
                            .checked(open_editor.get())
                            .label("创建后立即在在线文本编辑器中打开")
                            .on_change(move |val, window, _| {
                                open_toggle.set(*val);
                                window.refresh();
                            })
                    })),
            )
            .footer(
                modal_footer(cx)
                    .child(
                        footer_button("sftp-name-cancel")
                            .label("取消")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        footer_button("sftp-name-ok")
                            .primary()
                            .label("确定")
                            .on_click(move |_, window, cx| {
                                let raw = inp_ok.read(cx).value().to_string();
                                match validate_single_remote_name(&raw) {
                                    Ok(_) => {
                                        window.close_dialog(cx);
                                        cb(raw, open_val.get(), window, cx);
                                    }
                                    Err(err) => {
                                        *err_state.borrow_mut() = Some(format!("{err:#}"));
                                        window.refresh();
                                    }
                                }
                            }),
                    ),
            )
    });
}

pub fn open_upload_conflict_dialog(
    remote_path: String,
    remaining_count: usize,
    window: &mut Window,
    cx: &mut App,
    tx: tokio::sync::oneshot::Sender<Option<(UploadConflictPolicy, bool)>>,
) {
    let sender = Rc::new(RefCell::new(Some(tx)));
    let apply_all = Rc::new(Cell::new(remaining_count > 0));

    window.open_dialog(cx, move |dialog, _, cx| {
        let tx_cancel = sender.clone();
        let tx_skip = sender.clone();
        let tx_rename = sender.clone();
        let tx_overwrite = sender.clone();
        let all_toggle = apply_all.clone();
        let all_skip = apply_all.clone();
        let all_rename = apply_all.clone();
        let all_overwrite = apply_all.clone();

        modal_shell(dialog, cx)
            .title("远程目标文件已存在")
            .w(px(500.0))
            .child(
                dialog_body()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("检测到远程目录中已存在同名文件，请选择处理方式（安全覆盖会先写入临时文件再替换，断网不会清空原文件）："),
                    )
                    .child(
                        div()
                            .p_2p5()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().secondary)
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_xs()
                            .text_color(cx.theme().foreground)
                            .child(remote_path.clone()),
                    )
                    .children((remaining_count > 0).then(|| {
                        Checkbox::new("upload-conflict-apply-all")
                            .checked(apply_all.get())
                            .label(format!("对本批剩余 {remaining_count} 个待上传文件应用相同选择"))
                            .on_change(move |val, window, _| {
                                all_toggle.set(*val);
                                window.refresh();
                            })
                    })),
            )
            .footer(
                modal_footer(cx)
                    .child(
                        footer_button("conflict-cancel")
                            .label("取消整批")
                            .on_click(move |_, window, cx| {
                                if let Some(ch) = tx_cancel.borrow_mut().take() {
                                    let _ = ch.send(None);
                                }
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        footer_button("conflict-skip")
                            .secondary()
                            .label("跳过")
                            .on_click(move |_, window, cx| {
                                if let Some(ch) = tx_skip.borrow_mut().take() {
                                    let _ = ch.send(Some((
                                        UploadConflictPolicy::SkipExisting,
                                        all_skip.get(),
                                    )));
                                }
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        footer_button("conflict-rename")
                            .secondary()
                            .label("自动重命名")
                            .on_click(move |_, window, cx| {
                                if let Some(ch) = tx_rename.borrow_mut().take() {
                                    let _ = ch.send(Some((
                                        UploadConflictPolicy::AutoRename,
                                        all_rename.get(),
                                    )));
                                }
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        footer_button("conflict-overwrite")
                            .primary()
                            .label("安全覆盖")
                            .on_click(move |_, window, cx| {
                                if let Some(ch) = tx_overwrite.borrow_mut().take() {
                                    let _ = ch.send(Some((
                                        UploadConflictPolicy::OverwriteSafe,
                                        all_overwrite.get(),
                                    )));
                                }
                                window.close_dialog(cx);
                            }),
                    ),
            )
    });
}

fn symbolic_rwx_preview(mode: u32) -> String {
    let mut out = String::with_capacity(9);
    let triples = [
        ((mode & 0o400) != 0, (mode & 0o200) != 0, (mode & 0o100) != 0, (mode & 0o4000) != 0, 's', 'S'),
        ((mode & 0o040) != 0, (mode & 0o020) != 0, (mode & 0o010) != 0, (mode & 0o2000) != 0, 's', 'S'),
        ((mode & 0o004) != 0, (mode & 0o002) != 0, (mode & 0o001) != 0, (mode & 0o1000) != 0, 't', 'T'),
    ];
    for (r, w, x, special, sp_exec, sp_noexec) in triples {
        out.push(if r { 'r' } else { '-' });
        out.push(if w { 'w' } else { '-' });
        out.push(match (special, x) {
            (true, true) => sp_exec,
            (true, false) => sp_noexec,
            (false, true) => 'x',
            (false, false) => '-',
        });
    }
    out
}

pub fn open_sftp_permissions_modal(
    entries: Vec<RemoteEntry>,
    session_label: String,
    window: &mut Window,
    cx: &mut App,
    on_apply: impl Fn(Option<u32>, Option<String>, Option<String>, bool, &mut Window, &mut App) + 'static,
) {
    if entries.is_empty() {
        return;
    }
    let is_multi = entries.len() > 1;
    let has_dir = entries.iter().any(|e| e.kind.is_dir());
    let first_mode = entries[0]
        .raw_mode
        .map(|m| m & 0o7777)
        .unwrap_or(if entries[0].is_navigable_dir() {
            0o0755
        } else {
            0o0644
        });
    let uniform_mode = entries
        .iter()
        .all(|e| e.raw_mode.map(|m| m & 0o7777) == entries[0].raw_mode.map(|m| m & 0o7777));

    let mode_bits = Rc::new(Cell::new(first_mode));
    let apply_mode = Rc::new(Cell::new(!is_multi || uniform_mode));
    let recursive = Rc::new(Cell::new(false));
    let syncing_octal = Rc::new(Cell::new(false));
    let error_msg = Rc::new(RefCell::new(Option::<String>::None));

    let octal_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("0755");
        s.set_value(format_mode_octal(first_mode), window, cx);
        s
    });
    {
        let bits_ref = mode_bits.clone();
        let apply_ref = apply_mode.clone();
        let sync_guard = syncing_octal.clone();
        let err_ref = error_msg.clone();
        window
            .subscribe(&octal_in, cx, move |state, ev, window, cx| {
                if matches!(ev, InputEvent::Change) && !sync_guard.get() {
                    let raw = state.read(cx).value().to_string();
                    if let Ok(parsed) = parse_octal_mode(&raw) {
                        bits_ref.set(parsed & 0o7777);
                        apply_ref.set(true);
                        *err_ref.borrow_mut() = None;
                        window.refresh();
                    }
                }
            })
            .detach();
    }

    let owner_placeholder = if !is_multi {
        match (&entries[0].owner, entries[0].uid) {
            (Some(name), Some(uid)) => format!("当前: {name} ({uid})，留空不变"),
            (Some(name), None) => format!("当前: {name}，留空不变"),
            (None, Some(uid)) => format!("当前 UID: {uid}，留空不变"),
            (None, None) => "用户名或数字 UID（留空保持不变）".to_string(),
        }
    } else {
        "新属主用户名或 UID（留空保持原属主不变）".to_string()
    };
    let group_placeholder = if !is_multi {
        match (&entries[0].group, entries[0].gid) {
            (Some(name), Some(gid)) => format!("当前: {name} ({gid})，留空不变"),
            (Some(name), None) => format!("当前: {name}，留空不变"),
            (None, Some(gid)) => format!("当前 GID: {gid}，留空不变"),
            (None, None) => "用户组名或数字 GID（留空保持不变）".to_string(),
        }
    } else {
        "新属组名或 GID（留空保持原属组不变）".to_string()
    };

    let owner_in = cx.new(|cx| InputState::new(window, cx).placeholder(owner_placeholder));
    let group_in = cx.new(|cx| InputState::new(window, cx).placeholder(group_placeholder));

    let header_summary = if is_multi {
        format!("{} · 已选中 {} 个条目", session_label, entries.len())
    } else {
        format!("{} · {}", session_label, entries[0].path)
    };
    let modal_title = if is_multi {
        format!("批量修改权限与归属 ({} 项)", entries.len())
    } else {
        format!("权限与归属 · {}", entries[0].name)
    };
    let apply_cb = Rc::new(on_apply);

    window.open_dialog(cx, move |dialog, _, cx| {
        let cur_bits = mode_bits.get();
        let mode_enabled = apply_mode.get();
        let cur_rec = recursive.get();
        let cur_err = error_msg.borrow().clone();

        let make_bit_checkbox =
            |id: &'static str, label: &'static str, mask: u32| -> Checkbox {
                let checked = (cur_bits & mask) != 0;
                let bits_cell = mode_bits.clone();
                let apply_cell = apply_mode.clone();
                let oct_ent = octal_in.clone();
                let sync_cell = syncing_octal.clone();
                Checkbox::new(id)
                    .checked(checked)
                    .disabled(!mode_enabled)
                    .label(label)
                    .on_change(move |val, window, cx| {
                        let next = if *val {
                            bits_cell.get() | mask
                        } else {
                            bits_cell.get() & !mask
                        };
                        bits_cell.set(next);
                        apply_cell.set(true);
                        sync_cell.set(true);
                        oct_ent.update(cx, |st, cx| {
                            st.set_value(format_mode_octal(next), window, cx);
                        });
                        sync_cell.set(false);
                        window.refresh();
                    })
            };

        let matrix = macos_inset_group(cx)
            .bg(cx.theme().secondary.opacity(0.45))
            .p_3()
            .gap_2p5()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .w(px(116.0))
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(cx.theme().foreground)
                            .child("所有者 (User)"),
                    )
                    .child(make_bit_checkbox("perm-u-r", "读取 r", 0o400))
                    .child(make_bit_checkbox("perm-u-w", "写入 w", 0o200))
                    .child(make_bit_checkbox("perm-u-x", "执行 x", 0o100)),
            )
            .child(
                h_flex()
                    .pt_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .w(px(116.0))
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(cx.theme().foreground)
                            .child("所属组 (Group)"),
                    )
                    .child(make_bit_checkbox("perm-g-r", "读取 r", 0o040))
                    .child(make_bit_checkbox("perm-g-w", "写入 w", 0o020))
                    .child(make_bit_checkbox("perm-g-x", "执行 x", 0o010)),
            )
            .child(
                h_flex()
                    .pt_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .w(px(116.0))
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(cx.theme().foreground)
                            .child("其他人 (Other)"),
                    )
                    .child(make_bit_checkbox("perm-o-r", "读取 r", 0o004))
                    .child(make_bit_checkbox("perm-o-w", "写入 w", 0o002))
                    .child(make_bit_checkbox("perm-o-x", "执行 x", 0o001)),
            )
            .child(
                h_flex()
                    .pt_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .w(px(116.0))
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("特殊位"),
                    )
                    .child(make_bit_checkbox("perm-suid", "SetUID", 0o4000))
                    .child(make_bit_checkbox("perm-sgid", "SetGID", 0o2000))
                    .child(make_bit_checkbox("perm-sticky", "Sticky", 0o1000)),
            );

        let apply_toggle = apply_mode.clone();
        let rec_toggle = recursive.clone();
        let oct_save = octal_in.clone();
        let own_save = owner_in.clone();
        let grp_save = group_in.clone();
        let apply_save = apply_mode.clone();
        let rec_save = recursive.clone();
        let err_save = error_msg.clone();
        let cb = apply_cb.clone();

        modal_shell(dialog, cx)
            .title(modal_title.clone())
            .w(px(520.0))
            .child(
                dialog_body()
                    .children(cur_err.map(|e| error_banner_el(e, cx)))
                    .child(
                        div()
                            .truncate()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(header_summary.clone()),
                    )
                    .children(is_multi.then(|| {
                        Switch::new("sftp-perm-enable-chmod")
                            .checked(mode_enabled)
                            .label("修改权限位 (chmod)")
                            .on_change(move |val, window, _| {
                                apply_toggle.set(*val);
                                window.refresh();
                            })
                    }))
                    .child(matrix)
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .child(
                                div()
                                    .w(px(150.0))
                                    .child(field_block(
                                        "八进制权限 (Octal)",
                                        Input::new(&octal_in).disabled(!mode_enabled),
                                        cx,
                                    )),
                            )
                            .child(
                                v_flex()
                                    .pt_4()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if mode_enabled {
                                                cx.theme().foreground
                                            } else {
                                                cx.theme().muted_foreground
                                            })
                                            .child(symbolic_rwx_preview(cur_bits)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("支持输入 0644 / 0755 / 4755 实时同步"),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_3p5()
                            .child(div().flex_1().child(field_block(
                                "属主 (Owner 用户名或 UID)",
                                Input::new(&owner_in),
                                cx,
                            )))
                            .child(div().flex_1().child(field_block(
                                "属组 (Group 组名或 GID)",
                                Input::new(&group_in),
                                cx,
                            ))),
                    )
                    .children(has_dir.then(|| {
                        Switch::new("sftp-perm-recursive")
                            .checked(cur_rec)
                            .label("递归应用到文件夹内的全部子目录与文件 (-R)")
                            .on_change(move |val, window, _| {
                                rec_toggle.set(*val);
                                window.refresh();
                            })
                    })),
            )
            .footer(
                modal_footer(cx)
                    .child(
                        footer_button("sftp-perm-cancel")
                            .label("取消")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        footer_button("sftp-perm-apply")
                            .primary()
                            .label("应用更改")
                            .on_click(move |_, window, cx| {
                                let mode_opt = if apply_save.get() {
                                    let raw_oct = oct_save.read(cx).value().to_string();
                                    match parse_octal_mode(&raw_oct) {
                                        Ok(m) => Some(m & 0o7777),
                                        Err(err) => {
                                            *err_save.borrow_mut() = Some(format!("{err:#}"));
                                            window.refresh();
                                            return;
                                        }
                                    }
                                } else {
                                    None
                                };
                                let owner = Some(own_save.read(cx).value().trim().to_string())
                                    .filter(|s| !s.is_empty());
                                let group = Some(grp_save.read(cx).value().trim().to_string())
                                    .filter(|s| !s.is_empty());
                                if owner.as_ref().is_some_and(|s| s.contains(':'))
                                    || group.as_ref().is_some_and(|s| s.contains(':'))
                                {
                                    *err_save.borrow_mut() =
                                        Some("属主和属组请分别填写，不要包含冒号 ':'".into());
                                    window.refresh();
                                    return;
                                }
                                if mode_opt.is_none() && owner.is_none() && group.is_none() {
                                    *err_save.borrow_mut() =
                                        Some("请开启权限位修改或填写要变更的属主 / 属组".into());
                                    window.refresh();
                                    return;
                                }
                                window.close_dialog(cx);
                                cb(mode_opt, owner, group, rec_save.get(), window, cx);
                            }),
                    ),
            )
    });
}

#[derive(Clone)]
pub struct ConnectedSessionChoice {
    pub session_id: String,
    pub conn_epoch: u64,
    pub title: String,
    pub subtitle: String,
    pub is_ssh: bool,
}

pub fn open_session_picker_modal(
    title: impl Into<SharedString>,
    confirm_label: impl Into<SharedString>,
    choices: Vec<ConnectedSessionChoice>,
    preselected: Vec<(String, u64)>,
    window: &mut Window,
    cx: &mut App,
    on_confirm: impl Fn(Vec<(String, u64)>, &mut Window, &mut App) + 'static,
) {
    let title = title.into();
    let confirm_label = confirm_label.into();
    let initial_set: Vec<(String, u64)> = if preselected.is_empty() {
        choices
            .iter()
            .filter(|c| c.is_ssh)
            .map(|c| (c.session_id.clone(), c.conn_epoch))
            .collect()
    } else {
        preselected
    };
    let selected = Rc::new(RefCell::new(initial_set));
    let confirm_cb = Rc::new(on_confirm);

    window.open_dialog(cx, move |dialog, _, cx| {
        let cur_sel = selected.borrow().clone();
        let all_ssh: Vec<(String, u64)> = choices
            .iter()
            .filter(|c| c.is_ssh)
            .map(|c| (c.session_id.clone(), c.conn_epoch))
            .collect();
        let sel_for_all = selected.clone();
        let sel_for_clear = selected.clone();
        let sel_for_ok = selected.clone();
        let cb = confirm_cb.clone();

        let rows: Vec<AnyElement> = choices
            .iter()
            .enumerate()
            .map(|(ix, item)| {
                let key = (item.session_id.clone(), item.conn_epoch);
                let checked = cur_sel.contains(&key);
                let sel_cell = selected.clone();
                let key_toggle = key.clone();
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_2p5()
                    .items_center()
                    .justify_between()
                    .when(ix > 0, |el| el.border_t_1().border_color(cx.theme().border))
                    .child(
                        Checkbox::new(("pick-sess", ix))
                            .checked(checked)
                            .label(item.title.clone())
                            .on_change(move |val, window, _| {
                                let mut guard = sel_cell.borrow_mut();
                                if *val {
                                    if !guard.contains(&key_toggle) {
                                        guard.push(key_toggle.clone());
                                    }
                                } else {
                                    guard.retain(|k| k != &key_toggle);
                                }
                                window.refresh();
                            }),
                    )
                    .child(
                        div()
                            .max_w(px(200.0))
                            .truncate()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(if item.is_ssh {
                                item.subtitle.clone()
                            } else {
                                "本地终端".to_string()
                            }),
                    )
                    .into_any_element()
            })
            .collect();

        modal_shell(dialog, cx)
            .title(title.clone())
            .w(px(500.0))
            .child(
                dialog_body()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("已选择 {} 个会话", cur_sel.len())),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .child(
                                        small_button("sess-pick-all-ssh")
                                            .secondary()
                                            .label("全选 SSH")
                                            .on_click(move |_, window, _| {
                                                *sel_for_all.borrow_mut() = all_ssh.clone();
                                                window.refresh();
                                            }),
                                    )
                                    .child(
                                        small_button("sess-pick-none")
                                            .secondary()
                                            .label("清空")
                                            .on_click(move |_, window, _| {
                                                sel_for_clear.borrow_mut().clear();
                                                window.refresh();
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .max_h(px(300.0))
                            .overflow_y_scrollbar()
                            .child(macos_inset_group(cx).children(rows)),
                    ),
            )
            .footer(
                modal_footer(cx)
                    .child(
                        footer_button("sess-pick-cancel")
                            .label("取消")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        footer_button("sess-pick-ok")
                            .primary()
                            .disabled(cur_sel.is_empty())
                            .label(confirm_label.clone())
                            .on_click(move |_, window, cx| {
                                let picked = sel_for_ok.borrow().clone();
                                if picked.is_empty() {
                                    return;
                                }
                                window.close_dialog(cx);
                                cb(picked, window, cx);
                            }),
                    ),
            )
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DraftAuthTab {
    Password,
    KeyPath,
    KeyInline,
    Keychain,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DraftProxyTab {
    None,
    Socks5,
    Http,
    JumpHost,
}

pub struct SshHostModalInit {
    pub editing_node: Option<HostNode>,
    pub existing_secrets: SecretPayload,
    pub default_parent_id: Option<String>,
    pub folders: Vec<(String, String)>,
    pub jump_candidates: Vec<(String, String)>,
    pub keychains: Vec<KeychainEntry>,
}

const ROOT_FOLDER_SENTINEL: &str = "__root__";

fn host_keychain_choices(keychains: &[KeychainEntry]) -> Vec<ModalChoice> {
    keychains
        .iter()
        .map(|kc| {
            let detail = match kc.kind {
                KeychainKind::PasswordIdentity => {
                    if kc.username.is_empty() {
                        kc.kind.label().to_string()
                    } else {
                        format!("{} · {}", kc.kind.label(), kc.username)
                    }
                }
                KeychainKind::SshKey => {
                    let alg = kc.algorithm.as_deref().unwrap_or("SSH 密钥");
                    if kc.username.is_empty() {
                        alg.to_string()
                    } else {
                        format!("{alg} · {}", kc.username)
                    }
                }
            };
            ModalChoice {
                value: SharedString::from(kc.id.clone()),
                label: SharedString::from(format!("{} ({detail})", kc.name)),
            }
        })
        .collect()
}

fn confirm_changed_entry(
    changed: anyhow::Result<bool>,
    warned: &Cell<bool>,
    error: &RefCell<Option<String>>,
    window: &mut Window,
) -> bool {
    let message = match changed {
        Ok(true) if !warned.replace(true) => {
            "该条目刚刚被云同步更新，再次点击保存将以当前编辑内容覆盖".into()
        }
        Err(err) => format!("读取当前条目失败：{err:#}"),
        _ => return true,
    };
    *error.borrow_mut() = Some(message);
    window.refresh();
    false
}

pub fn open_ssh_host_modal(
    workspace: Entity<MicaWorkspace>,
    init: SshHostModalInit,
    window: &mut Window,
    cx: &mut App,
) {
    let SshHostModalInit {
        editing_node,
        existing_secrets,
        default_parent_id,
        folders,
        jump_candidates,
        keychains,
    } = init;

    let is_edit = editing_node.is_some();
    let node_id = editing_node
        .as_ref()
        .map(|n| n.id.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let init_parent = editing_node
        .as_ref()
        .and_then(|n| n.parent_id.clone())
        .or(default_parent_id);
    let init_name = editing_node
        .as_ref()
        .map(|n| n.name.clone())
        .unwrap_or_default();
    let cfg = editing_node
        .as_ref()
        .and_then(|n| n.as_host().cloned())
        .unwrap_or_else(|| SshHostConfig {
            user: String::new(),
            ..SshHostConfig::default()
        });

    let (init_auth_tab, init_key_path, init_kc_id) = match &cfg.auth {
        SshAuthConfig::Password => (DraftAuthTab::Password, String::new(), String::new()),
        SshAuthConfig::PrivateKeyPath { path } => {
            (DraftAuthTab::KeyPath, path.clone(), String::new())
        }
        SshAuthConfig::PrivateKeyInline => (DraftAuthTab::KeyInline, String::new(), String::new()),
        SshAuthConfig::Keychain { keychain_id } => {
            (DraftAuthTab::Keychain, String::new(), keychain_id.clone())
        }
    };

    let (init_proxy_tab, init_px_host, init_px_port, init_px_user, init_jump_id) = match &cfg.proxy
    {
        SshProxyConfig::None => (
            DraftProxyTab::None,
            String::new(),
            "1080".to_string(),
            String::new(),
            String::new(),
        ),
        SshProxyConfig::Socks5 {
            host,
            port,
            username,
        } => (
            DraftProxyTab::Socks5,
            host.clone(),
            port.to_string(),
            username.clone().unwrap_or_default(),
            String::new(),
        ),
        SshProxyConfig::Http {
            host,
            port,
            username,
        } => (
            DraftProxyTab::Http,
            host.clone(),
            port.to_string(),
            username.clone().unwrap_or_default(),
            String::new(),
        ),
        SshProxyConfig::JumpHost { host_id } => (
            DraftProxyTab::JumpHost,
            String::new(),
            "1080".to_string(),
            String::new(),
            host_id.clone(),
        ),
    };

    let name_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("例如：生产环境 API-01");
        s.set_value(init_name, window, cx);
        s
    });
    let host_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("IP 或域名，如 192.168.1.10");
        s.set_value(cfg.host.clone(), window, cx);
        s
    });
    let port_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("22");
        s.set_value(cfg.port.to_string(), window, cx);
        s
    });
    let user_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("默认 root（选凭据时留空自动继承）");
        s.set_value(cfg.user.clone(), window, cx);
        s
    });
    let env_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("选填，如 PROD / STG / DEV");
        s.set_value(cfg.environment_tag.clone(), window, cx);
        s
    });
    let dir_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("选填，如 /var/www");
        s.set_value(cfg.default_remote_dir.clone(), window, cx);
        s
    });
    let remark_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("选填备注，支持资产库与命令面板搜索");
        s.set_value(cfg.remark.clone(), window, cx);
        s
    });
    let pass_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx)
            .placeholder("SSH 登录密码")
            .masked(true);
        if let Some(p) = existing_secrets.password.clone() {
            s.set_value(p, window, cx);
        }
        s
    });
    let key_path_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("~/.ssh/id_ed25519（自动展开 ~）");
        s.set_value(init_key_path, window, cx);
        s
    });
    let key_pem_in = cx.new(|cx| {
        let mut s = TextareaState::new(window, cx);
        if let Some(pem) = existing_secrets.private_key_pem.clone() {
            s.set_value(pem, window, cx);
        }
        s
    });
    let passphrase_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx)
            .placeholder("私钥密码短语（无则留空）")
            .masked(true);
        if let Some(pp) = existing_secrets.passphrase.clone() {
            s.set_value(pp, window, cx);
        }
        s
    });
    let px_host_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("127.0.0.1");
        s.set_value(init_px_host, window, cx);
        s
    });
    let px_port_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("1080");
        s.set_value(init_px_port, window, cx);
        s
    });
    let px_user_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("代理用户名（选填）");
        s.set_value(init_px_user, window, cx);
        s
    });
    let px_pass_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx)
            .placeholder("代理密码（选填）")
            .masked(true);
        if let Some(pp) = existing_secrets.proxy_password.clone() {
            s.set_value(pp, window, cx);
        }
        s
    });

    let auth_tab = Rc::new(Cell::new(init_auth_tab));
    let proxy_tab = Rc::new(Cell::new(init_proxy_tab));
    let selected_parent = Rc::new(RefCell::new(init_parent.clone()));
    let initial_kc_val = if init_kc_id.is_empty() {
        keychains.first().map(|k| k.id.clone()).unwrap_or_default()
    } else {
        init_kc_id
    };
    let selected_kc = Rc::new(RefCell::new(initial_kc_val.clone()));
    let initial_jump_val = if init_jump_id.is_empty() {
        jump_candidates
            .first()
            .map(|(id, _)| id.clone())
            .unwrap_or_default()
    } else {
        init_jump_id
    };
    let selected_jump = Rc::new(RefCell::new(initial_jump_val.clone()));

    let mut folder_opts = vec![ModalChoice {
        value: ROOT_FOLDER_SENTINEL.into(),
        label: "根目录（未分组）".into(),
    }];
    for (fid, flabel) in &folders {
        folder_opts.push(ModalChoice {
            value: SharedString::from(fid.clone()),
            label: SharedString::from(flabel.clone()),
        });
    }
    let folder_select = cx.new(|cx| {
        let mut st = SelectState::new(SearchableVec::new(folder_opts), None, window, cx)
            .searchable(folders.len() > 5);
        let init_val: SharedString = init_parent
            .clone()
            .unwrap_or_else(|| ROOT_FOLDER_SENTINEL.to_string())
            .into();
        st.set_selected_value(&init_val, window, cx);
        st
    });
    {
        let sp = selected_parent.clone();
        window
            .subscribe(&folder_select, cx, move |_, ev, window, _| {
                if let SelectEvent::Confirm(Some(val)) = ev {
                    if val.as_str() == ROOT_FOLDER_SENTINEL {
                        *sp.borrow_mut() = None;
                    } else {
                        *sp.borrow_mut() = Some(val.to_string());
                    }
                    window.refresh();
                }
            })
            .detach();
    }

    let kc_opts = host_keychain_choices(&keychains);
    let kc_select = cx.new(|cx| {
        let mut st = SelectState::new(SearchableVec::new(kc_opts), None, window, cx)
            .searchable(keychains.len() > 5);
        if !initial_kc_val.is_empty() {
            let v = SharedString::from(initial_kc_val.clone());
            st.set_selected_value(&v, window, cx);
        }
        st
    });
    {
        let skc = selected_kc.clone();
        window
            .subscribe(&kc_select, cx, move |_, ev, window, _| {
                if let SelectEvent::Confirm(Some(val)) = ev {
                    *skc.borrow_mut() = val.to_string();
                    window.refresh();
                }
            })
            .detach();
    }

    let jump_opts: Vec<ModalChoice> = jump_candidates
        .iter()
        .map(|(jid, jname)| ModalChoice {
            value: SharedString::from(jid.clone()),
            label: SharedString::from(jname.clone()),
        })
        .collect();
    let jump_select = cx.new(|cx| {
        let mut st = SelectState::new(SearchableVec::new(jump_opts), None, window, cx)
            .searchable(jump_candidates.len() > 5);
        if !initial_jump_val.is_empty() {
            let v = SharedString::from(initial_jump_val.clone());
            st.set_selected_value(&v, window, cx);
        }
        st
    });
    {
        let sj = selected_jump.clone();
        window
            .subscribe(&jump_select, cx, move |_, ev, window, _| {
                if let SelectEvent::Confirm(Some(val)) = ev {
                    *sj.borrow_mut() = val.to_string();
                    window.refresh();
                }
            })
            .detach();
    }

    let initial = Rc::new((editing_node, existing_secrets));
    let warned = Rc::new(Cell::new(false));
    let error_msg = Rc::new(RefCell::new(Option::<String>::None));
    let first_focus = Cell::new(true);

    window.open_dialog(cx, move |dialog, window, cx| {
        if first_focus.replace(false) {
            name_in.focus_handle(cx).focus(window, cx);
        }

        let cur_auth = auth_tab.get();
        let cur_proxy = proxy_tab.get();
        let cur_kc = selected_kc.borrow().clone();
        let cur_err = error_msg.borrow().clone();

        let inherited_kc_user: Option<String> = (cur_auth == DraftAuthTab::Keychain)
            .then(|| {
                workspace.read(cx).keychain
                    .iter()
                    .find(|k| k.id == cur_kc)
                    .map(|k| k.username.trim().to_string())
                    .filter(|u| !u.is_empty())
            })
            .flatten();

        let user_label: &'static str = if inherited_kc_user.is_some() {
            "用户名（留空继承凭据）"
        } else {
            "用户名"
        };

        let kp_browse = key_path_in.clone();
        let ws_new_kc = workspace.clone();
        let ws_gen_key = workspace.clone();

        let auth_section = match cur_auth {
            DraftAuthTab::Password => {
                field_block("登录密码", Input::new(&pass_in).mask_toggle(), cx)
            }
            DraftAuthTab::KeyPath => v_flex()
                .gap_3p5()
                .child(field_block(
                    "本机私钥文件路径",
                    h_flex()
                        .gap_2()
                        .child(div().flex_1().child(Input::new(&key_path_in)))
                        .child(
                            small_button("ssh-host-browse-key")
                                .secondary()
                                .label("浏览…")
                                .on_click(move |_, window, cx| {
                                    let rx = cx.prompt_for_paths(PathPromptOptions {
                                        files: true,
                                        directories: false,
                                        multiple: false,
                                        prompt: Some("选择 SSH 私钥文件".into()),
                                    });
                                    let kp = kp_browse.clone();
                                    let win_h = window.window_handle();
                                    window
                                        .spawn(cx, async move |cx| {
                                            if let Ok(Ok(Some(mut paths))) = rx.await
                                                && let Some(chosen) = paths.pop()
                                            {
                                                let _ = cx.update_window(win_h, |_, window, cx| {
                                                    kp.update(cx, |st, cx| {
                                                        st.set_value(
                                                            chosen.display().to_string(),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                    window.refresh();
                                                });
                                            }
                                        })
                                        .detach();
                                }),
                        ),
                    cx,
                ))
                .child(field_block(
                    "私钥密码短语（选填）",
                    Input::new(&passphrase_in).mask_toggle(),
                    cx,
                ))
                .child(small_button("ssh-import-sync-key").label("导入为可同步密钥库凭据").on_click({
                    let (ws, path_input, phrase_input) = (workspace.clone(), key_path_in.clone(), passphrase_in.clone());
                    let (selected, select, tab, error) = (selected_kc.clone(), kc_select.clone(), auth_tab.clone(), error_msg.clone());
                    move |_, window, cx| {
                        let path = std::path::PathBuf::from(crate::domain::expand_tilde_path(path_input.read(cx).value().trim()));
                        let passphrase = Some(phrase_input.read(cx).value().to_string()).filter(|s| !s.is_empty());
                        let imported = (|| -> anyhow::Result<_> {
                            let pem = std::fs::read_to_string(&path)?;
                            let meta = inspect_private_key(&pem, passphrase.as_deref())?;
                            let name = path.file_name().unwrap_or_default().to_string_lossy();
                            let mut entry = KeychainEntry::new(name, KeychainKind::SshKey, "", "");
                            entry.algorithm = Some(meta.algorithm);
                            entry.public_key_openssh = Some(meta.public_key_openssh);
                            entry.fingerprint_sha256 = Some(meta.fingerprint_sha256);
                            entry.created_at_unix = Some(current_unix_ts());
                            Ok((entry, SecretPayload { private_key_pem: Some(pem), passphrase, password: None, proxy_password: None }))
                        })();
                        match imported {
                            Ok((entry, secrets)) => {
                                let id = entry.id.clone();
                                if ws.update(cx, |ws, cx| ws.save_keychain(entry, secrets, window, cx)) {
                                    let choices = host_keychain_choices(&ws.read(cx).keychain);
                                    select.update(cx, |st, cx| {
                                        st.set_items(SearchableVec::new(choices), window, cx);
                                        st.set_selected_value(&id.clone().into(), window, cx);
                                    });
                                    *selected.borrow_mut() = id;
                                    tab.set(DraftAuthTab::Keychain);
                                    *error.borrow_mut() = None;
                                }
                            }
                            Err(err) => *error.borrow_mut() = Some(format!("导入私钥失败：{err:#}")),
                        }
                        window.refresh();
                    }
                })),
            DraftAuthTab::KeyInline => v_flex()
                .gap_3p5()
                .child(field_block(
                    "PEM / OpenSSH 私钥内容",
                    Textarea::new(&key_pem_in).h(px(120.0)),
                    cx,
                ))
                .child(field_block(
                    "私钥密码短语（选填）",
                    Input::new(&passphrase_in).mask_toggle(),
                    cx,
                )),
            DraftAuthTab::Keychain => {
                let quick_bar = h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        small_button("host-modal-new-kc")
                            .secondary()
                            .icon(LucideIcon::Plus)
                            .label("新建身份 / 密钥…")
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                ws_new_kc.update(cx, |ws, cx| {
                                    ws.open_keychain_dialog(None, window, cx)
                                });
                            }),
                    )
                    .child(
                        small_button("host-modal-gen-key")
                            .secondary()
                            .icon(LucideIcon::Sparkles)
                            .label("生成新 SSH 密钥…")
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                ws_gen_key.update(cx, |ws, cx| {
                                    ws.open_generate_ssh_key_dialog(window, cx)
                                });
                            }),
                    );

                if workspace.read(cx).keychain.is_empty() {
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("资产库中暂无已保存的登录身份或 SSH 密钥，可立即创建或切换为密码/私钥方式："),
                        )
                        .child(quick_bar)
                } else {
                    v_flex()
                        .gap_2()
                        .child(field_block(
                            "选择登录身份或 SSH 密钥",
                            Select::new(&kc_select).w_full().menu_width(px(460.0)),
                            cx,
                        ))
                        .children(inherited_kc_user.as_ref().map(|u| {
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(format!(
                                    "提示：上方用户名留空时将自动使用该凭据关联账号 `{u}`"
                                ))
                        }))
                        .child(quick_bar)
                }
            }
        };

        let proxy_section = match cur_proxy {
            DraftProxyTab::None => None,
            DraftProxyTab::Socks5 | DraftProxyTab::Http => Some(
                v_flex()
                    .gap_3p5()
                    .child(
                        h_flex()
                            .gap_3p5()
                            .child(div().flex_1().child(field_block(
                                "代理地址",
                                Input::new(&px_host_in),
                                cx,
                            )))
                            .child(div().w(px(100.0)).child(field_block(
                                "端口",
                                Input::new(&px_port_in),
                                cx,
                            ))),
                    )
                    .child(
                        h_flex()
                            .gap_3p5()
                            .child(div().flex_1().child(field_block(
                                "代理账号",
                                Input::new(&px_user_in),
                                cx,
                            )))
                            .child(div().flex_1().child(field_block(
                                "代理密码",
                                Input::new(&px_pass_in).mask_toggle(),
                                cx,
                            ))),
                    ),
            ),
            DraftProxyTab::JumpHost => Some(if jump_candidates.is_empty() {
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("暂无其他已保存主机可作为跳板机")
            } else {
                field_block(
                    "选择跳板机 (ProxyJump)",
                    Select::new(&jump_select).w_full().menu_width(px(460.0)),
                    cx,
                )
            }),
        };

        let build_save = {
            let ws = workspace.clone();
            let nid = node_id.clone();
            let name_in = name_in.clone();
            let host_in = host_in.clone();
            let port_in = port_in.clone();
            let user_in = user_in.clone();
            let env_in = env_in.clone();
            let dir_in = dir_in.clone();
            let remark_in = remark_in.clone();
            let pass_in = pass_in.clone();
            let key_path_in = key_path_in.clone();
            let key_pem_in = key_pem_in.clone();
            let passphrase_in = passphrase_in.clone();
            let px_host_in = px_host_in.clone();
            let px_port_in = px_port_in.clone();
            let px_user_in = px_user_in.clone();
            let px_pass_in = px_pass_in.clone();
            let auth_tab = auth_tab.clone();
            let proxy_tab = proxy_tab.clone();
            let selected_parent = selected_parent.clone();
            let selected_kc = selected_kc.clone();
            let selected_jump = selected_jump.clone();
            let error_msg = error_msg.clone();
            let initial = initial.clone();
            let warned = warned.clone();

            Rc::new(move |connect_now: bool, window: &mut Window, cx: &mut App| {
                let host_val = host_in.read(cx).value().trim().to_string();
                if host_val.is_empty() {
                    *error_msg.borrow_mut() = Some("请填写服务器主机地址 (IP 或域名)".into());
                    window.refresh();
                    return;
                }
                let mut name_val = name_in.read(cx).value().trim().to_string();
                if name_val.is_empty() {
                    name_val = host_val.clone();
                }
                let port_val: u16 = port_in.read(cx).value().trim().parse().unwrap_or(22);

                let auth = match auth_tab.get() {
                    DraftAuthTab::Password => SshAuthConfig::Password,
                    DraftAuthTab::KeyPath => {
                        let p = key_path_in.read(cx).value().trim().to_string();
                        if p.is_empty() {
                            *error_msg.borrow_mut() =
                                Some("请填写私钥文件路径（如 ~/.ssh/id_ed25519）".into());
                            window.refresh();
                            return;
                        }
                        SshAuthConfig::PrivateKeyPath { path: p }
                    }
                    DraftAuthTab::KeyInline => {
                        let pem = key_pem_in.read(cx).value().to_string();
                        let pp = Some(passphrase_in.read(cx).value().to_string())
                            .filter(|s| !s.is_empty());
                        if let Err(err) = inspect_private_key(&pem, pp.as_deref()) {
                            *error_msg.borrow_mut() =
                                Some(format!("私钥内容或密码短语无效：{err:#}"));
                            window.refresh();
                            return;
                        }
                        SshAuthConfig::PrivateKeyInline
                    }
                    DraftAuthTab::Keychain => {
                        let kid = selected_kc.borrow().clone();
                        if kid.is_empty() {
                            *error_msg.borrow_mut() = Some("请选择一个登录身份或 SSH 密钥".into());
                            window.refresh();
                            return;
                        }
                        SshAuthConfig::Keychain { keychain_id: kid }
                    }
                };

                let mut user_val = user_in.read(cx).value().trim().to_string();
                if user_val.is_empty() {
                    let kc_has_user = match &auth {
                        SshAuthConfig::Keychain { keychain_id } => ws.read(cx).keychain
                            .iter()
                            .find(|k| &k.id == keychain_id)
                            .is_some_and(|k| !k.username.trim().is_empty()),
                        _ => false,
                    };
                    if !kc_has_user {
                        user_val = "root".to_string();
                    }
                }

                let proxy = match proxy_tab.get() {
                    DraftProxyTab::None => SshProxyConfig::None,
                    DraftProxyTab::Socks5 => {
                        let px_h = px_host_in.read(cx).value().trim().to_string();
                        if px_h.is_empty() {
                            *error_msg.borrow_mut() = Some("请填写 SOCKS5 代理地址".into());
                            window.refresh();
                            return;
                        }
                        SshProxyConfig::Socks5 {
                            host: px_h,
                            port: px_port_in.read(cx).value().trim().parse().unwrap_or(1080),
                            username: Some(px_user_in.read(cx).value().trim().to_string())
                                .filter(|s| !s.is_empty()),
                        }
                    }
                    DraftProxyTab::Http => {
                        let px_h = px_host_in.read(cx).value().trim().to_string();
                        if px_h.is_empty() {
                            *error_msg.borrow_mut() = Some("请填写 HTTP 代理地址".into());
                            window.refresh();
                            return;
                        }
                        SshProxyConfig::Http {
                            host: px_h,
                            port: px_port_in.read(cx).value().trim().parse().unwrap_or(8080),
                            username: Some(px_user_in.read(cx).value().trim().to_string())
                                .filter(|s| !s.is_empty()),
                        }
                    }
                    DraftProxyTab::JumpHost => {
                        let jid = selected_jump.borrow().clone();
                        if jid.is_empty() {
                            SshProxyConfig::None
                        } else {
                            SshProxyConfig::JumpHost { host_id: jid }
                        }
                    }
                };

                let secrets = SecretPayload {
                    password: Some(pass_in.read(cx).value().to_string()).filter(|s| !s.is_empty()),
                    private_key_pem: Some(key_pem_in.read(cx).value().to_string())
                        .filter(|s| !s.trim().is_empty()),
                    passphrase: Some(passphrase_in.read(cx).value().to_string())
                        .filter(|s| !s.is_empty()),
                    proxy_password: Some(px_pass_in.read(cx).value().to_string())
                        .filter(|s| !s.is_empty()),
                };

                let node = HostNode {
                    id: nid.clone(),
                    parent_id: selected_parent.borrow().clone(),
                    name: name_val,
                    kind: HostNodeKind::Host(Box::new(SshHostConfig {
                        host: host_val,
                        port: port_val,
                        user: user_val,
                        auth,
                        proxy,
                        default_remote_dir: dir_in.read(cx).value().trim().to_string(),
                        environment_tag: env_in.read(cx).value().trim().to_string(),
                        remark: remark_in.read(cx).value().trim().to_string(),
                    })),
                };

                if let Some(original) = &initial.0 {
                    let current = ws.read(cx);
                    let changed = current.credentials.get_payload(&crate::domain::host_secret_key(&nid))
                        .map(|secret| current.hosts.get(&nid) != Some(original) || secret.unwrap_or_default() != initial.1);
                    if !confirm_changed_entry(changed, &warned, &error_msg, window) { return; }
                }
                let saved_id = node.id.clone();
                let saved_ok = ws.update(cx, |ws, cx| {
                    ws.save_host_node(node, secrets, window, cx)
                });
                if !saved_ok {
                    *error_msg.borrow_mut() =
                        Some("安全凭据写入系统密钥环失败，请检查密钥环权限后重试".into());
                    window.refresh();
                    return;
                }
                let ws_after_close = ws.clone();
                window.close_dialog(cx);
                if connect_now {
                    window.defer(cx, move |window, cx| {
                        ws_after_close.update(cx, |ws, cx| {
                            ws.connect_host_in_new_tab(&saved_id, window, cx);
                        });
                    });
                }
            })
        };

        let save_only = build_save.clone();
        let save_and_connect = build_save;

        modal_shell(dialog, cx)
            .title(if is_edit {
                "编辑 SSH 主机"
            } else {
                "新建 SSH 主机"
            })
            .w(px(620.0))
            .child(
                dialog_body()
                    .children(cur_err.map(|msg| error_banner_el(msg, cx)))
                    .child(
                        h_flex()
                            .gap_3p5()
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .child(field_block("显示名称", Input::new(&name_in), cx)),
                            )
                            .child(
                                div()
                                    .w(px(136.0))
                                    .child(field_block("环境标签", Input::new(&env_in), cx)),
                            )
                            .children((!folders.is_empty()).then(|| {
                                div().w(px(176.0)).child(field_block(
                                    "所属分组",
                                    Select::new(&folder_select).w_full().menu_width(px(220.0)),
                                    cx,
                                ))
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_3p5()
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .child(field_block("主机地址 *", Input::new(&host_in), cx)),
                            )
                            .child(
                                div()
                                    .w(px(88.0))
                                    .child(field_block("端口", Input::new(&port_in), cx)),
                            )
                            .child(
                                div()
                                    .w(px(164.0))
                                    .child(field_block(user_label, Input::new(&user_in), cx)),
                            ),
                    )
                    .child(field_block(
                        "认证方式",
                        form_segments(
                            &auth_tab,
                            [
                                ("auth-tab-pwd", DraftAuthTab::Password, "密码"),
                                ("auth-tab-keypath", DraftAuthTab::KeyPath, "私钥文件"),
                                ("auth-tab-keyinline", DraftAuthTab::KeyInline, "粘贴私钥"),
                                ("auth-tab-kc", DraftAuthTab::Keychain, "身份与密钥库"),
                            ],
                            cx,
                        ),
                        cx,
                    ))
                    .child(auth_section)
                    .child(field_block(
                        "网络代理 / 跳板机",
                        form_segments(
                            &proxy_tab,
                            [
                                ("px-tab-none", DraftProxyTab::None, "直连"),
                                ("px-tab-socks5", DraftProxyTab::Socks5, "SOCKS5"),
                                ("px-tab-http", DraftProxyTab::Http, "HTTP"),
                                ("px-tab-jump", DraftProxyTab::JumpHost, "SSH 跳板机"),
                            ],
                            cx,
                        ),
                        cx,
                    ))
                    .children(proxy_section)
                    .child(
                        h_flex()
                            .gap_3p5()
                            .child(
                                div().flex_1().child(field_block(
                                    "SFTP 初始远程路径（选填）",
                                    Input::new(&dir_in),
                                    cx,
                                )),
                            )
                            .child(
                                div().flex_1().child(field_block(
                                    "备注（选填）",
                                    Input::new(&remark_in),
                                    cx,
                                )),
                            ),
                    ),
            )
            .footer(
                modal_footer(cx)
                    .child(
                        footer_button("ssh-modal-cancel")
                            .label("取消")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        footer_button("ssh-modal-save")
                            .secondary()
                            .label("仅保存")
                            .on_click(move |_, window, cx| save_only(false, window, cx)),
                    )
                    .child(
                        footer_button("ssh-modal-connect")
                            .primary()
                            .label("保存并连接")
                            .on_click(move |_, window, cx| save_and_connect(true, window, cx)),
                    ),
            )
    });
}

const NO_LINKED_KEY_SENTINEL: &str = "__none__";

fn current_unix_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn open_keychain_modal(
    workspace: Entity<MicaWorkspace>,
    editing: Option<KeychainEntry>,
    existing_secrets: SecretPayload,
    available_ssh_keys: Vec<KeychainEntry>,
    window: &mut Window,
    cx: &mut App,
) {
    let is_edit = editing.is_some();
    let init_kind = editing
        .as_ref()
        .map(|e| e.kind)
        .unwrap_or(KeychainKind::PasswordIdentity);
    let init_remark = editing
        .as_ref()
        .map(|e| e.remark.clone())
        .unwrap_or_default();
    let init_linked_key = editing
        .as_ref()
        .and_then(|e| e.key_id.clone())
        .unwrap_or_default();

    let mut link_opts = vec![ModalChoice {
        value: NO_LINKED_KEY_SENTINEL.into(),
        label: "不绑定 SSH 密钥（仅密码认证）".into(),
    }];
    for sk in &available_ssh_keys {
        let alg = sk.algorithm.as_deref().unwrap_or("SSH 密钥");
        link_opts.push(ModalChoice {
            value: SharedString::from(sk.id.clone()),
            label: SharedString::from(format!("{} ({alg})", sk.name)),
        });
    }

    let selected_linked_key = Rc::new(RefCell::new(if init_linked_key.is_empty() {
        None
    } else {
        Some(init_linked_key.clone())
    }));
    let link_select = cx.new(|cx| {
        let mut st = SelectState::new(SearchableVec::new(link_opts), None, window, cx);
        let init_val: SharedString = if init_linked_key.is_empty() {
            NO_LINKED_KEY_SENTINEL.into()
        } else {
            init_linked_key.into()
        };
        st.set_selected_value(&init_val, window, cx);
        st
    });
    {
        let slk = selected_linked_key.clone();
        window
            .subscribe(&link_select, cx, move |_, ev, window, _| {
                if let SelectEvent::Confirm(Some(val)) = ev {
                    if val.as_str() == NO_LINKED_KEY_SENTINEL {
                        *slk.borrow_mut() = None;
                    } else {
                        *slk.borrow_mut() = Some(val.to_string());
                    }
                    window.refresh();
                }
            })
            .detach();
    }

    let name_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("例如：生产集群统一运维账号");
        if let Some(e) = &editing {
            s.set_value(e.name.clone(), window, cx);
        }
        s
    });
    let user_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("默认登录用户名（如 ubuntu / root）");
        if let Some(e) = &editing {
            s.set_value(e.username.clone(), window, cx);
        }
        s
    });
    let remark_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("备注（选填）");
        if !init_remark.is_empty() {
            s.set_value(init_remark, window, cx);
        }
        s
    });
    let pwd_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx)
            .placeholder("SSH 登录密码（若已绑定密钥则作为回退/次级密码，选填）")
            .masked(true);
        if let Some(p) = existing_secrets.password.clone() {
            s.set_value(p, window, cx);
        }
        s
    });
    let pem_in = cx.new(|cx| {
        let mut s = TextareaState::new(window, cx);
        if let Some(pem) = existing_secrets.private_key_pem.clone() {
            s.set_value(pem, window, cx);
        }
        s
    });
    let pp_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx)
            .placeholder("私钥密码短语（无密码保护则留空）")
            .masked(true);
        if let Some(pp) = existing_secrets.passphrase.clone() {
            s.set_value(pp, window, cx);
        }
        s
    });

    let kind_cell = Rc::new(Cell::new(init_kind));
    let error_msg = Rc::new(RefCell::new(Option::<String>::None));
    let initial_secret = Rc::new(existing_secrets);
    let warned = Rc::new(Cell::new(false));
    let base_entry = editing.unwrap_or_else(|| KeychainEntry::new("", init_kind, "", ""));

    window.open_dialog(cx, move |dialog, _, cx| {
        let k = kind_cell.get();
        let cur_err = error_msg.borrow().clone();

        let ws = workspace.clone();
        let ws_gen = workspace.clone();
        let ws_deploy = workspace.clone();
        let initial_secret = initial_secret.clone();
        let warned = warned.clone();
        let base_entry = base_entry.clone();
        let n_in = name_in.clone();
        let n_import = name_in.clone();
        let u_in = user_in.clone();
        let r_in = remark_in.clone();
        let pw_in = pwd_in.clone();
        let pm_in = pem_in.clone();
        let pm_import = pem_in.clone();
        let ph_in = pp_in.clone();
        let kc_save = kind_cell.clone();
        let linked_save = selected_linked_key.clone();
        let err_save = error_msg.clone();
        let err_import = error_msg.clone();

        let existing_pub = base_entry.public_key_openssh.clone();
        let existing_id = base_entry.id.clone();

        modal_shell(dialog, cx)
            .title(if is_edit {
                "编辑身份与密钥凭据"
            } else {
                "新建身份与密钥凭据"
            })
            .w(px(560.0))
            .child(
                dialog_body()
                    .children(cur_err.map(|e| error_banner_el(e, cx)))
                    .child(form_segments(
                        &kind_cell,
                        [
                            ("kc-kind-pwd", KeychainKind::PasswordIdentity, "登录身份 (Identity)"),
                            ("kc-kind-ssh", KeychainKind::SshKey, "SSH 密钥 (Private Key)"),
                        ],
                        cx,
                    ))
                    .child(
                        h_flex()
                            .gap_3p5()
                            .child(
                                div()
                                    .flex_1()
                                    .child(field_block("凭据名称 *", Input::new(&name_in), cx)),
                            )
                            .child(
                                div()
                                    .w(px(210.0))
                                    .child(field_block("关联用户名", Input::new(&user_in), cx)),
                            ),
                    )
                    .child(match k {
                        KeychainKind::PasswordIdentity => v_flex()
                            .gap_3p5()
                            .child(field_block(
                                "关联 SSH 密钥（支持「用户名 + 密钥 + 密码」组合复用）",
                                Select::new(&link_select).w_full().menu_width(px(480.0)),
                                cx,
                            ))
                            .child(field_block(
                                "登录密码 / 次级认证密码",
                                Input::new(&pwd_in).mask_toggle(),
                                cx,
                            )),
                        KeychainKind::SshKey => v_flex()
                            .gap_3()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(cx.theme().muted_foreground)
                                            .child("私钥内容 (OpenSSH / PEM)"),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .child(
                                                small_button("kc-import-pem-file")
                                                    .secondary()
                                                    .icon(LucideIcon::FolderOpen)
                                                    .label("从文件导入…")
                                                    .on_click(move |_, window, cx| {
                                                        let rx = cx.prompt_for_paths(
                                                            PathPromptOptions {
                                                                files: true,
                                                                directories: false,
                                                                multiple: false,
                                                                prompt: Some(
                                                                    "选择本机 SSH 私钥文件".into(),
                                                                ),
                                                            },
                                                        );
                                                        let pm = pm_import.clone();
                                                        let nm = n_import.clone();
                                                        let err_st = err_import.clone();
                                                        let win_h = window.window_handle();
                                                        window
                                                            .spawn(cx, async move |cx| {
                                                                let Ok(Ok(Some(mut paths))) =
                                                                    rx.await
                                                                else {
                                                                    return;
                                                                };
                                                                let Some(p) = paths.pop() else {
                                                                    return;
                                                                };
                                                                let read_res =
                                                                    tokio::fs::read_to_string(&p)
                                                                        .await;
                                                                let file_stem = p
                                                                    .file_name()
                                                                    .and_then(|s| s.to_str())
                                                                    .unwrap_or("")
                                                                    .to_string();
                                                                let _ = cx.update_window(
                                                                    win_h,
                                                                    |_, window, cx| {
                                                                        match read_res {
                                                                            Ok(content) => {
                                                                                *err_st
                                                                                    .borrow_mut() =
                                                                                    None;
                                                                                pm.update(
                                                                                    cx,
                                                                                    |st, cx| {
                                                                                        st.set_value(
                                                                                            content,
                                                                                            window,
                                                                                            cx,
                                                                                        )
                                                                                    },
                                                                                );
                                                                                if nm
                                                                                    .read(cx)
                                                                                    .value()
                                                                                    .trim()
                                                                                    .is_empty()
                                                                                    && !file_stem
                                                                                        .is_empty()
                                                                                {
                                                                                    nm.update(
                                                                                        cx,
                                                                                        |st, cx| {
                                                                                            st.set_value(
                                                                                                file_stem,
                                                                                                window,
                                                                                                cx,
                                                                                            )
                                                                                        },
                                                                                    );
                                                                                }
                                                                            }
                                                                            Err(e) => {
                                                                                *err_st
                                                                                    .borrow_mut() =
                                                                                    Some(format!(
                                                                                        "读取私钥文件失败：{e}"
                                                                                    ));
                                                                            }
                                                                        }
                                                                        window.refresh();
                                                                    },
                                                                );
                                                            })
                                                            .detach();
                                                    }),
                                            )
                                            .child(
                                                small_button("kc-switch-generate-key")
                                                    .secondary()
                                                    .icon(LucideIcon::Sparkles)
                                                    .label("生成新密钥对…")
                                                    .on_click(move |_, window, cx| {
                                                        window.close_dialog(cx);
                                                        ws_gen.update(cx, |ws, cx| {
                                                            ws.open_generate_ssh_key_dialog(
                                                                window, cx,
                                                            )
                                                        });
                                                    }),
                                            ),
                                    ),
                            )
                            .child(Textarea::new(&pem_in).h(px(124.0)))
                            .child(field_block(
                                "私钥密码短语（选填）",
                                Input::new(&pp_in).mask_toggle(),
                                cx,
                            ))
                            .children(existing_pub.map(|pub_str| {
                                let pub_copy = pub_str.clone();
                                let dep_id = existing_id.clone();
                                v_flex()
                                    .gap_1p5()
                                    .p_2p5()
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(cx.theme().border)
                                    .bg(cx.theme().secondary.opacity(0.5))
                                    .child(
                                        h_flex()
                                            .justify_between()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(cx.theme().foreground)
                                                    .child("已提取 OpenSSH 公钥 (.pub)"),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .child(
                                                        small_button("kc-modal-copy-pub")
                                                            .secondary()
                                                            .icon(LucideIcon::Copy)
                                                            .label("复制公钥")
                                                            .on_click(move |_, _, cx| {
                                                                cx.write_to_clipboard(
                                                                    ClipboardItem::new_string(
                                                                        pub_copy.clone(),
                                                                    ),
                                                                );
                                                            }),
                                                    )
                                                    .child(
                                                        small_button("kc-modal-deploy-pub")
                                                            .secondary()
                                                            .icon(LucideIcon::Send)
                                                            .label("部署到主机…")
                                                            .on_click(move |_, window, cx| {
                                                                window.close_dialog(cx);
                                                                ws_deploy.update(cx, |ws, cx| {
                                                                    ws.open_deploy_public_key_dialog(
                                                                        Some(dep_id.clone()),
                                                                        Vec::new(),
                                                                        window,
                                                                        cx,
                                                                    )
                                                                });
                                                            }),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(pub_str),
                                    )
                            })),
                    })
                    .child(field_block("备注", Input::new(&remark_in), cx)),
            )
            .footer(
                modal_footer(cx)
                    .child(
                        footer_button("kc-cancel")
                            .label("取消")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        footer_button("kc-save")
                            .primary()
                            .label("保存凭据")
                            .on_click(move |_, window, cx| {
                                let name = n_in.read(cx).value().trim().to_string();
                                if name.is_empty() {
                                    *err_save.borrow_mut() = Some("请填写凭据名称".into());
                                    window.refresh();
                                    return;
                                }
                                let chosen_kind = kc_save.get();
                                let password = Some(pw_in.read(cx).value().to_string())
                                    .filter(|s| !s.is_empty());
                                let pem = Some(pm_in.read(cx).value().to_string())
                                    .filter(|s| !s.trim().is_empty());
                                let passphrase = Some(ph_in.read(cx).value().to_string())
                                    .filter(|s| !s.is_empty());

                                let mut entry = KeychainEntry {
                                    name,
                                    kind: chosen_kind,
                                    username: u_in.read(cx).value().trim().to_string(),
                                    remark: r_in.read(cx).value().trim().to_string(),
                                    created_at_unix: base_entry
                                        .created_at_unix
                                        .or_else(|| Some(current_unix_ts())),
                                    ..base_entry.clone()
                                };

                                match chosen_kind {
                                    KeychainKind::PasswordIdentity => {
                                        let linked = linked_save.borrow().clone();
                                        if linked.is_none() && password.is_none() {
                                            *err_save.borrow_mut() = Some(
                                                "登录身份至少需要绑定一把 SSH 密钥或填写登录密码"
                                                    .into(),
                                            );
                                            window.refresh();
                                            return;
                                        }
                                        entry.key_id = linked;
                                        entry.algorithm = None;
                                        entry.public_key_openssh = None;
                                        entry.fingerprint_sha256 = None;
                                    }
                                    KeychainKind::SshKey => {
                                        let Some(ref pem_str) = pem else {
                                            *err_save.borrow_mut() =
                                                Some("请粘贴或导入 SSH 私钥内容".into());
                                            window.refresh();
                                            return;
                                        };
                                        match inspect_private_key(pem_str, passphrase.as_deref()) {
                                            Ok(meta) => {
                                                entry.key_id = None;
                                                entry.algorithm = Some(meta.algorithm);
                                                entry.public_key_openssh =
                                                    Some(meta.public_key_openssh);
                                                entry.fingerprint_sha256 =
                                                    Some(meta.fingerprint_sha256);
                                            }
                                            Err(err) => {
                                                *err_save.borrow_mut() = Some(format!(
                                                    "解析 SSH 私钥失败（请检查格式或密码短语）：{err:#}"
                                                ));
                                                window.refresh();
                                                return;
                                            }
                                        }
                                    }
                                }

                                let payload = SecretPayload {
                                    password: if chosen_kind == KeychainKind::PasswordIdentity {
                                        password
                                    } else {
                                        None
                                    },
                                    private_key_pem: if chosen_kind == KeychainKind::SshKey {
                                        pem
                                    } else {
                                        None
                                    },
                                    passphrase: if chosen_kind == KeychainKind::SshKey {
                                        passphrase
                                    } else {
                                        None
                                    },
                                    proxy_password: None,
                                };

                                if is_edit {
                                    let current = ws.read(cx);
                                    let changed = current.credentials.get_payload(&crate::domain::keychain_secret_key(&base_entry.id))
                                        .map(|secret| current.keychain.iter().find(|k| k.id == base_entry.id) != Some(&base_entry)
                                            || secret.unwrap_or_default() != *initial_secret);
                                    if !confirm_changed_entry(changed, &warned, &err_save, window) { return; }
                                }
                                let saved_ok = ws.update(cx, |ws, cx| {
                                    ws.save_keychain(entry, payload, window, cx)
                                });
                                if !saved_ok {
                                    *err_save.borrow_mut() =
                                        Some("保存凭据到安全存储失败，请检查密钥环权限".into());
                                    window.refresh();
                                    return;
                                }
                                window.close_dialog(cx);
                            }),
                    ),
            )
    });
}

pub fn open_generate_ssh_key_modal(
    workspace: Entity<MicaWorkspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let alg_cell = Rc::new(Cell::new(SshKeyAlgorithm::Ed25519));
    let generating = Rc::new(Cell::new(false));
    let error_msg = Rc::new(RefCell::new(Option::<String>::None));

    let name_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("例如：运维主密钥 Ed25519");
        s.set_value("Ed25519 主密钥".to_string(), window, cx);
        s
    });
    let user_in =
        cx.new(|cx| InputState::new(window, cx).placeholder("选填，默认登录用户名（如 root / ubuntu）"));
    let comment_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("选填，公钥尾部注释");
        s.set_value("mica-term".to_string(), window, cx);
        s
    });
    let pp_in = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("选填，使用密码短语加密保护私钥")
            .masked(true)
    });
    let first_focus = Cell::new(true);

    window.open_dialog(cx, move |dialog, window, cx| {
        if first_focus.replace(false) {
            name_in.focus_handle(cx).focus(window, cx);
        }
        let is_busy = generating.get();
        let cur_err = error_msg.borrow().clone();

        let ws_gen = workspace.clone();
        let alg_save = alg_cell.clone();
        let busy_save = generating.clone();
        let err_save = error_msg.clone();
        let n_in = name_in.clone();
        let u_in = user_in.clone();
        let c_in = comment_in.clone();
        let p_in = pp_in.clone();

        modal_shell(dialog, cx)
            .title("生成 SSH 密钥对")
            .w(px(540.0))
            .child(
                dialog_body()
                    .children(cur_err.map(|e| error_banner_el(e, cx)))
                    .child(field_block(
                        "加密算法",
                        form_segments(
                            &alg_cell,
                            [
                                ("alg-ed25519", SshKeyAlgorithm::Ed25519, "Ed25519 (推荐)"),
                                ("alg-p256", SshKeyAlgorithm::EcdsaP256, "ECDSA P-256"),
                                ("alg-p384", SshKeyAlgorithm::EcdsaP384, "ECDSA P-384"),
                                ("alg-rsa4096", SshKeyAlgorithm::Rsa4096, "RSA 4096"),
                                ("alg-rsa2048", SshKeyAlgorithm::Rsa2048, "RSA 2048"),
                            ],
                            cx,
                        ),
                        cx,
                    ))
                    .child(
                        h_flex()
                            .gap_3p5()
                            .child(
                                div()
                                    .flex_1()
                                    .child(field_block("密钥名称 *", Input::new(&name_in), cx)),
                            )
                            .child(
                                div()
                                    .w(px(196.0))
                                    .child(field_block("默认用户名", Input::new(&user_in), cx)),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_3p5()
                            .child(
                                div().flex_1().child(field_block(
                                    "公钥注释 (Comment)",
                                    Input::new(&comment_in),
                                    cx,
                                )),
                            )
                            .child(
                                div().flex_1().child(field_block(
                                    "私钥密码短语（选填）",
                                    Input::new(&pp_in).mask_toggle(),
                                    cx,
                                )),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("生成的私钥将加密保存在本机安全密钥环中，同时自动复制 .pub 公钥并支持一键部署到服务器。"),
                    ),
            )
            .footer(
                modal_footer(cx)
                    .child(
                        footer_button("gen-key-cancel")
                            .disabled(is_busy)
                            .label("取消")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        footer_button("gen-key-ok")
                            .primary()
                            .disabled(is_busy)
                            .label(if is_busy { "正在生成密钥对…" } else { "生成并保存" })
                            .on_click(move |_, window, cx| {
                                if busy_save.get() {
                                    return;
                                }
                                let name = n_in.read(cx).value().trim().to_string();
                                if name.is_empty() {
                                    *err_save.borrow_mut() = Some("请填写密钥名称".into());
                                    window.refresh();
                                    return;
                                }
                                let username = u_in.read(cx).value().trim().to_string();
                                let comment = c_in.read(cx).value().trim().to_string();
                                let passphrase = Some(p_in.read(cx).value().to_string())
                                    .filter(|s| !s.is_empty());
                                let alg = alg_save.get();
                                let rt = ws_gen.read(cx).tokio_handle();
                                let pass_for_gen = passphrase.clone();

                                busy_save.set(true);
                                *err_save.borrow_mut() = None;
                                window.refresh();

                                let busy_done = busy_save.clone();
                                let err_done = err_save.clone();
                                let ws_done = ws_gen.clone();
                                let gen_task = rt.spawn_blocking(move || {
                                    generate_ssh_keypair(alg, &comment, pass_for_gen.as_deref())
                                });

                                window
                                    .spawn(cx, async move |cx| {
                                        let res = gen_task
                                            .await
                                            .map_err(anyhow::Error::from)
                                            .and_then(|r| r);
                                        let _ = cx.update(|window, cx| {
                                            busy_done.set(false);
                                            match res {
                                                Ok(generated) => {
                                                    let pub_copy =
                                                        generated.meta.public_key_openssh.clone();
                                                    let mut entry = KeychainEntry::new(
                                                        name,
                                                        KeychainKind::SshKey,
                                                        username,
                                                        "",
                                                    );
                                                    entry.algorithm =
                                                        Some(generated.meta.algorithm);
                                                    entry.public_key_openssh =
                                                        Some(generated.meta.public_key_openssh);
                                                    entry.fingerprint_sha256 =
                                                        Some(generated.meta.fingerprint_sha256);
                                                    entry.created_at_unix = Some(current_unix_ts());
                                                    let new_id = entry.id.clone();

                                                    let secrets = SecretPayload {
                                                        password: None,
                                                        private_key_pem: Some(
                                                            generated
                                                                .private_key_openssh
                                                                .to_string(),
                                                        ),
                                                        passphrase,
                                                        proxy_password: None,
                                                    };
                                                    let ok = ws_done.update(cx, |ws, cx| {
                                                        let saved = ws.save_keychain(
                                                            entry, secrets, window, cx,
                                                        );
                                                        if saved {
                                                            ws.selected_vault_identity_id =
                                                                Some(new_id);
                                                        }
                                                        saved
                                                    });
                                                    if ok {
                                                        cx.write_to_clipboard(
                                                            ClipboardItem::new_string(pub_copy),
                                                        );
                                                        window.close_dialog(cx);
                                                        window.push_notification(
                                                            Notification::success(format!(
                                                                "已生成 {} 密钥对，公钥已自动复制到剪贴板",
                                                                alg.label()
                                                            )),
                                                            cx,
                                                        );
                                                    } else {
                                                        *err_done.borrow_mut() = Some(
                                                            "保存新密钥到安全密钥环失败".into(),
                                                        );
                                                        window.refresh();
                                                    }
                                                }
                                                Err(err) => {
                                                    *err_done.borrow_mut() =
                                                        Some(format!("生成密钥失败：{err:#}"));
                                                    window.refresh();
                                                }
                                            }
                                        });
                                    })
                                    .detach();
                            }),
                    ),
            )
    });
}

pub fn open_deploy_public_key_modal(
    workspace: Entity<MicaWorkspace>,
    all_kc: Vec<KeychainEntry>,
    hosts: Vec<HostNode>,
    initial_keychain_id: Option<String>,
    preselected_host_ids: Vec<String>,
    window: &mut Window,
    cx: &mut App,
) {
    let ssh_keys: Vec<KeychainEntry> = all_kc
        .iter()
        .filter(|k| k.kind == KeychainKind::SshKey && k.public_key_openssh.is_some())
        .cloned()
        .collect();

    if ssh_keys.is_empty() {
        window.push_notification(
            Notification::info("暂无带公钥的 SSH 密钥，请先生成或导入一把 SSH 密钥"),
            cx,
        );
        open_generate_ssh_key_modal(workspace, window, cx);
        return;
    }

    let chosen_key_id = initial_keychain_id
        .filter(|id| ssh_keys.iter().any(|k| &k.id == id))
        .unwrap_or_else(|| ssh_keys[0].id.clone());
    let selected_key = Rc::new(RefCell::new(chosen_key_id.clone()));

    let key_opts: Vec<ModalChoice> = ssh_keys
        .iter()
        .map(|k| ModalChoice {
            value: SharedString::from(k.id.clone()),
            label: SharedString::from(format!(
                "{} ({})",
                k.name,
                k.algorithm.as_deref().unwrap_or("SSH 密钥")
            )),
        })
        .collect();
    let key_select = cx.new(|cx| {
        let mut st = SelectState::new(SearchableVec::new(key_opts), None, window, cx);
        let v = SharedString::from(chosen_key_id.clone());
        st.set_selected_value(&v, window, cx);
        st
    });
    {
        let sk = selected_key.clone();
        window
            .subscribe(&key_select, cx, move |_, ev, window, _| {
                if let SelectEvent::Confirm(Some(val)) = ev {
                    *sk.borrow_mut() = val.to_string();
                    window.refresh();
                }
            })
            .detach();
    }

    let selected_hosts = Rc::new(RefCell::new(preselected_host_ids));
    let switch_auth = Rc::new(Cell::new(true));

    window.open_dialog(cx, move |dialog, _, cx| {
        let cur_kid = selected_key.borrow().clone();
        let cur_hosts = selected_hosts.borrow().clone();
        let cur_switch = switch_auth.get();

        let sel_all = selected_hosts.clone();
        let all_ids: Vec<String> = hosts.iter().map(|h| h.id.clone()).collect();
        let sel_none = selected_hosts.clone();
        let sw_toggle = switch_auth.clone();

        let ws_deploy = workspace.clone();
        let kid_ok = cur_kid.clone();
        let hosts_ok = selected_hosts.clone();
        let sw_ok = switch_auth.clone();

        let host_rows: Vec<AnyElement> = hosts
            .iter()
            .enumerate()
            .map(|(ix, h)| {
                let hid = h.id.clone();
                let checked = cur_hosts.contains(&hid);
                let sel_cell = selected_hosts.clone();
                let endpoint = h
                    .as_host()
                    .map(|c| c.effective_endpoint_label(&all_kc))
                    .unwrap_or_default();
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_2p5()
                    .items_center()
                    .justify_between()
                    .when(ix > 0, |el| el.border_t_1().border_color(cx.theme().border))
                    .child(
                        Checkbox::new(("deploy-host-chk", ix))
                            .checked(checked)
                            .label(h.name.clone())
                            .on_change(move |val, window, _| {
                                let mut g = sel_cell.borrow_mut();
                                if *val {
                                    if !g.contains(&hid) {
                                        g.push(hid.clone());
                                    }
                                } else {
                                    g.retain(|x| x != &hid);
                                }
                                window.refresh();
                            }),
                    )
                    .child(
                        div()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(endpoint),
                    )
                    .into_any_element()
            })
            .collect();

        modal_shell(dialog, cx)
            .title("部署 SSH 公钥到服务器 (ssh-copy-id)")
            .w(px(540.0))
            .child(
                dialog_body()
                    .child(field_block(
                        "要部署的 SSH 公钥",
                        Select::new(&key_select).w_full().menu_width(px(460.0)),
                        cx,
                    ))
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("目标主机（已选 {} 台）", cur_hosts.len())),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .child(
                                        small_button("deploy-sel-all")
                                            .secondary()
                                            .label("全选")
                                            .on_click(move |_, window, _| {
                                                *sel_all.borrow_mut() = all_ids.clone();
                                                window.refresh();
                                            }),
                                    )
                                    .child(
                                        small_button("deploy-sel-none")
                                            .secondary()
                                            .label("清空")
                                            .on_click(move |_, window, _| {
                                                sel_none.borrow_mut().clear();
                                                window.refresh();
                                            }),
                                    ),
                            ),
                    )
                    .child(if host_rows.is_empty() {
                        div()
                            .py_6()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("暂无已保存的 SSH 主机，请先添加主机。")
                            .into_any_element()
                    } else {
                        div()
                            .max_h(px(260.0))
                            .overflow_y_scrollbar()
                            .child(macos_inset_group(cx).children(host_rows))
                            .into_any_element()
                    })
                    .child(
                        Switch::new("deploy-switch-auth")
                            .checked(cur_switch)
                            .label("部署成功后自动将主机认证切换为此 SSH 密钥")
                            .on_change(move |val, window, _| {
                                sw_toggle.set(*val);
                                window.refresh();
                            }),
                    ),
            )
            .footer(
                modal_footer(cx)
                    .child(
                        footer_button("deploy-cancel")
                            .label("取消")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        footer_button("deploy-ok")
                            .primary()
                            .disabled(cur_hosts.is_empty())
                            .label("立即部署公钥")
                            .on_click(move |_, window, cx| {
                                let targets = hosts_ok.borrow().clone();
                                if targets.is_empty() {
                                    return;
                                }
                                let switch_after = sw_ok.get();
                                let kid = kid_ok.clone();
                                window.close_dialog(cx);
                                ws_deploy.update(cx, |ws, cx| {
                                    ws.deploy_public_key_to_hosts(
                                        kid,
                                        targets,
                                        switch_after,
                                        window,
                                        cx,
                                    );
                                });
                            }),
                    ),
            )
    });
}

pub fn open_snippet_modal(
    workspace: Entity<MicaWorkspace>,
    editing: Option<SnippetItem>,
    window: &mut Window,
    cx: &mut App,
) {
    let is_edit = editing.is_some();
    let sid = editing
        .as_ref()
        .map(|s| s.id.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let init_auto = editing.as_ref().map(|s| s.auto_enter).unwrap_or(true);

    let title_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("例如：查看 Nginx 错误日志");
        if let Some(it) = &editing {
            s.set_value(it.title.clone(), window, cx);
        }
        s
    });
    let group_in = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("分类（选填，如 运维常用）");
        if let Some(it) = &editing {
            s.set_value(it.group.clone(), window, cx);
        }
        s
    });
    let cmd_in = cx.new(|cx| {
        let mut s = TextareaState::new(window, cx);
        if let Some(it) = &editing {
            s.set_value(it.command.clone(), window, cx);
        }
        s
    });
    let initial = Rc::new(editing);
    let warned = Rc::new(Cell::new(false));
    let auto_enter = Rc::new(Cell::new(init_auto));
    let error_msg = Rc::new(RefCell::new(Option::<String>::None));

    window.open_dialog(cx, move |dialog, _, cx| {
        let checked = auto_enter.get();
        let cur_err = error_msg.borrow().clone();
        let ae_toggle = auto_enter.clone();
        let ae_save = auto_enter.clone();
        let err_save = error_msg.clone();
        let ws = workspace.clone();
        let id_save = sid.clone();
        let initial = initial.clone();
        let warned = warned.clone();
        let t_in = title_in.clone();
        let g_in = group_in.clone();
        let c_in = cmd_in.clone();

        modal_shell(dialog, cx)
            .title(if is_edit {
                "编辑命令片段"
            } else {
                "新建命令片段"
            })
            .w(px(540.0))
            .child(
                dialog_body()
                    .children(cur_err.map(|e| error_banner_el(e, cx)))
                    .child(
                        h_flex()
                            .gap_3p5()
                            .child(
                                div()
                                    .flex_1()
                                    .child(field_block("片段名称 *", Input::new(&title_in), cx)),
                            )
                            .child(
                                div()
                                    .w(px(190.0))
                                    .child(field_block("分组标签", Input::new(&group_in), cx)),
                            ),
                    )
                    .child(field_block(
                        "Shell 命令内容（完整保留多行缩进，投递时按目标终端括号粘贴模式安全编码）",
                        Textarea::new(&cmd_in).h(px(144.0)),
                        cx,
                    ))
                    .child(
                        Switch::new("snippet-auto-enter")
                            .checked(checked)
                            .label("发送后自动附加回车立即执行")
                            .on_change(move |val, window, _| {
                                ae_toggle.set(*val);
                                window.refresh();
                            }),
                    ),
            )
            .footer(
                modal_footer(cx)
                    .child(
                        footer_button("snip-cancel")
                            .label("取消")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        footer_button("snip-save")
                            .primary()
                            .label("保存片段")
                            .on_click(move |_, window, cx| {
                                let title = t_in.read(cx).value().trim().to_string();
                                // Preserve exact leading/trailing script indentation (Python/YAML/Heredoc)
                                let raw_command = c_in.read(cx).value().to_string();
                                if title.is_empty() || raw_command.trim().is_empty() {
                                    *err_save.borrow_mut() =
                                        Some("请填写片段名称和命令内容".into());
                                    window.refresh();
                                    return;
                                }
                                if let Some(original) = initial.as_ref() {
                                    let changed =
                                        ws.read(cx).snippets.iter().find(|s| s.id == id_save)
                                            != Some(original);
                                    if !confirm_changed_entry(
                                        Ok(changed),
                                        &warned,
                                        &err_save,
                                        window,
                                    ) {
                                        return;
                                    }
                                }
                                let item = SnippetItem {
                                    id: id_save.clone(),
                                    title,
                                    group: g_in.read(cx).value().trim().to_string(),
                                    command: raw_command,
                                    auto_enter: ae_save.get(),
                                };
                                window.close_dialog(cx);
                                ws.update(cx, |ws, cx| ws.save_snippet(item, cx));
                            }),
                    ),
            )
    });
}

struct ShortcutRecorder {
    workspace: Entity<MicaWorkspace>,
    recorder_focus: FocusHandle,
    recording_action: Option<ShortcutAction>,
    status: SharedString,
}

fn settings_heading(label: impl Into<SharedString>) -> gpui_kit::Div {
    div()
        .text_sm()
        .font_weight(FontWeight::SEMIBOLD)
        .child(label.into())
}

impl ShortcutRecorder {
    fn assign(
        &mut self,
        action: ShortcutAction,
        chord: Option<ShortcutChord>,
        cx: &mut Context<Self>,
    ) {
        let label = action.label();
        let binding = chord.as_ref().map(format_chord);
        let conflict = self
            .workspace
            .update(cx, |ws, cx| ws.set_shortcut(action, chord, cx));
        self.status = match binding {
            Some(keys) => {
                let mut message = format!("「{label}」已设为 {keys}");
                if let Some(other) = conflict {
                    message.push_str(&format!("，已解除「{}」的绑定", other.label()));
                }
                message
            }
            None => format!("「{label}」已设为未设置"),
        }
        .into();
        self.recording_action = None;
        cx.notify();
    }

    fn handle_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(action) = self.recording_action else {
            return;
        };
        let ks = &ev.keystroke;
        cx.stop_propagation();
        window.prevent_default();
        match ks.key.as_str() {
            "escape" => {
                self.recording_action = None;
                self.status = "已取消录制".into();
            }
            "backspace" | "delete" if !ks.modifiers.modified() => {
                return self.assign(action, None, cx);
            }
            _ => {
                if ShortcutChord::from_keystroke(ks).is_none() {
                    return;
                }
                match ShortcutChord::try_record(ks) {
                    Ok(chord) => return self.assign(action, Some(chord), cx),
                    Err(message) => self.status = message.into(),
                }
            }
        }
        cx.notify();
    }

    fn row(
        &self,
        action: ShortcutAction,
        shortcuts: &ShortcutConfig,
        cx: &Context<Self>,
    ) -> gpui_kit::Div {
        let chord = shortcuts.get(action);
        let recording = self.recording_action == Some(action);
        let badge = if recording {
            "请按下组合键… (Esc 取消)".into()
        } else {
            chord
                .as_ref()
                .map(format_chord)
                .unwrap_or_else(|| "未设置".into())
        };
        h_flex()
            .py_3()
            .gap_2()
            .items_center()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(div().min_w_0().flex_1().text_sm().child(action.label()))
            .child(
                small_button(("record-shortcut", action as usize))
                    .flex_shrink_0()
                    .secondary()
                    .tab_stop(false)
                    .when(recording, |b| b.primary())
                    .when(!recording && chord.is_none(), |b| {
                        b.text_color(cx.theme().muted_foreground)
                    })
                    .label(badge)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.recording_action = Some(action);
                        this.recorder_focus.focus(window, cx);
                        cx.notify();
                    })),
            )
            .when(chord.is_some() && !recording, |row| {
                row.child(
                    Button::new(("clear-shortcut", action as usize))
                        .flex_shrink_0()
                        .ghost()
                        .xsmall()
                        .compact()
                        .tab_stop(false)
                        .icon(LucideIcon::X)
                        .tooltip("设为空（不绑定快捷键）")
                        .on_click(cx.listener(move |this, _, _, cx| this.assign(action, None, cx))),
                )
            })
            .when(shortcuts.is_customized(action), |row| {
                row.child(
                    Button::new(("reset-shortcut", action as usize))
                        .flex_shrink_0()
                        .ghost()
                        .small()
                        .size(px(28.0))
                        .tab_stop(false)
                        .icon(LucideIcon::RotateCcw)
                        .tooltip("恢复默认快捷键")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.workspace
                                .update(cx, |ws, cx| ws.reset_shortcut(action, cx));
                            this.recording_action = None;
                            this.status =
                                format!("已恢复「{}」的默认快捷键", action.label()).into();
                            cx.notify();
                        })),
                )
            })
    }
}

impl Render for ShortcutRecorder {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ws = self.workspace.read(cx);
        let shortcuts = &ws.settings.shortcuts;
        let customized = ShortcutAction::ALL
            .iter()
            .any(|&a| shortcuts.is_customized(a));
        let status = self.status.clone();
        v_flex()
            .gap_6()
            .track_focus(&self.recorder_focus)
            .when(self.recording_action.is_some(), |container| {
                container
                    .key_context("ShortcutRecorder")
                    .capture_key_down(cx.listener(Self::handle_key_down))
            })
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(status),
                    )
                    .child(
                        small_button("reset-all-shortcuts")
                            .flex_shrink_0()
                            .secondary()
                            .tab_stop(false)
                            .label("全部恢复默认")
                            .disabled(!customized)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.workspace
                                    .update(cx, |ws, cx| ws.reset_all_shortcuts(cx));
                                this.recording_action = None;
                                this.status = "已恢复全部默认快捷键".into();
                                cx.notify();
                            })),
                    ),
            )
            .child(v_flex().gap_6().w_full().min_w_0().children(
                ShortcutCategory::ALL.into_iter().map(|category| {
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .child(settings_heading(category.label()).pb_2())
                        .children(
                            ShortcutAction::ALL
                                .iter()
                                .copied()
                                .filter(|a| a.category() == category)
                                .map(|action| self.row(action, shortcuts, cx)),
                        )
                }),
            ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Themes,
    General,
    Shortcuts,
    Sync,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThemeModeFilter {
    All,
    Dark,
    Light,
}

#[inline(never)]
fn render_theme_preview_card(
    spec: &ThemeSpec,
    is_saved: bool,
    workspace: Entity<MicaWorkspace>,
    cx: &App,
) -> AnyElement {
    let id = spec.id.clone();
    let key_id = id.clone();
    let key_ws = workspace.clone();
    let fg = macos_hex(spec.term_fg, 1.0);
    v_flex()
        .id(SharedString::from(format!("theme-card-{id}")))
        .focusable()
        .tab_stop(true)
        .rounded(cx.theme().radius)
        .border_1()
        .border_color(cx.theme().transparent)
        .focus_visible(|style| style.border_color(cx.theme().ring))
        .w(px(130.0))
        .flex_shrink_0()
        .gap_1()
        .cursor_pointer()
        .on_key_down(move |event: &KeyDownEvent, window, cx| {
            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                cx.stop_propagation();
                key_ws.update(cx, |ws, cx| ws.select_theme(&key_id, window, cx));
                window.refresh();
            }
        })
        .on_click(move |_, window, cx| {
            workspace.update(cx, |ws, cx| ws.select_theme(&id, window, cx));
            window.refresh();
        })
        .child(
            v_flex()
                .h(px(68.0))
                .px_2p5()
                .py_2()
                .justify_between()
                .rounded(px(8.0))
                .border_2()
                .border_color(if is_saved {
                    cx.theme().primary
                } else {
                    cx.theme().border
                })
                .bg(macos_hex(spec.term_bg, 1.0))
                .text_color(fg)
                .child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .child(div().flex_1().text_lg().child("Aa"))
                        .child(
                            div()
                                .rounded(px(3.0))
                                .px_1()
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .bg(macos_hex(spec.selection, 0.32))
                                .child("~/"),
                        )
                        .child(div().w(px(6.0)).h(px(14.0)).bg(macos_hex(spec.cursor, 1.0))),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .children(spec.ansi[..7].iter().map(|&color| {
                            div()
                                .size(px(10.0))
                                .rounded_full()
                                .bg(macos_hex(color, 1.0))
                        })),
                ),
        )
        .child(
            div()
                .truncate()
                .text_xs()
                .font_weight(if is_saved {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .child(spec.name.clone()),
        )
        .into_any_element()
}

const ANSI_SLOT_LABELS: [&str; 16] = [
    "0 黑 (Black)",
    "1 红 (Red)",
    "2 绿 (Green)",
    "3 黄 (Yellow)",
    "4 蓝 (Blue)",
    "5 品红 (Magenta)",
    "6 青 (Cyan)",
    "7 白 (White)",
    "8 亮黑 (BrBlack)",
    "9 亮红 (BrRed)",
    "10 亮绿 (BrGreen)",
    "11 亮黄 (BrYellow)",
    "12 亮蓝 (BrBlue)",
    "13 亮品红 (BrMag)",
    "14 亮青 (BrCyan)",
    "15 亮白 (BrWhite)",
];

pub fn open_theme_editor_dialog(
    workspace: Entity<MicaWorkspace>,
    existing_file_name: Option<String>,
    seed_spec: ThemeSpec,
    window: &mut Window,
    cx: &mut App,
) {
    let is_editing = existing_file_name.is_some();
    let init_name = if is_editing {
        seed_spec.name.clone()
    } else {
        format!("{} 自定义", seed_spec.name)
    };
    let init_subtitle = if is_editing {
        seed_spec.subtitle.clone()
    } else {
        "自定义配色方案".to_string()
    };

    let name_in = cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(init_name)
            .placeholder("例如：Noctis Deep Custom")
    });
    let sub_in = cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(init_subtitle)
            .placeholder("简短说明（可选）")
    });

    let (def_side, def_title, _, def_muted) =
        derive_chrome_surfaces(seed_spec.term_bg, seed_spec.term_fg, seed_spec.dark);
    let has_custom_chrome = is_editing
        && (seed_spec.sidebar_bg != def_side
            || seed_spec.titlebar_bg != def_title
            || seed_spec.muted_fg != def_muted);

    let dark_mode_cell = Rc::new(Cell::new(seed_spec.dark));
    let auto_chrome_cell = Rc::new(Cell::new(!has_custom_chrome));
    let error_msg: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

    let make_picker = |rgb: u32, window: &mut Window, cx: &mut App| -> Entity<ColorPickerState> {
        let st =
            cx.new(|cx| ColorPickerState::new(window, cx).default_value(macos_hex(rgb, 1.0)));
        window
            .subscribe(&st, cx, |_, _: &ColorPickerEvent, window, _| {
                window.refresh();
            })
            .detach();
        st
    };

    let p_term_bg = make_picker(seed_spec.term_bg, window, cx);
    let p_term_fg = make_picker(seed_spec.term_fg, window, cx);
    let p_cursor = make_picker(seed_spec.cursor, window, cx);
    let p_selection = make_picker(seed_spec.selection, window, cx);
    let p_accent = make_picker(seed_spec.accent, window, cx);
    let p_titlebar = make_picker(seed_spec.titlebar_bg, window, cx);
    let p_sidebar = make_picker(seed_spec.sidebar_bg, window, cx);
    let p_surface = make_picker(seed_spec.surface_bg, window, cx);
    let p_muted = make_picker(seed_spec.muted_fg, window, cx);
    let p_ansi: [Entity<ColorPickerState>; 16] =
        std::array::from_fn(|idx| make_picker(seed_spec.ansi[idx], window, cx));

    {
        let err_clear = error_msg.clone();
        window
            .subscribe(&name_in, cx, move |_, ev, window, _| {
                if matches!(ev, InputEvent::Change) && err_clear.borrow_mut().take().is_some() {
                    window.refresh();
                }
            })
            .detach();
    }

    let seed_id = seed_spec.id.clone();
    let seed_badge = if is_editing && !seed_spec.badge.is_empty() {
        seed_spec.badge.clone()
    } else {
        "Custom".to_string()
    };
    let seed_cursor_text = seed_spec.cursor_text;

    let build_draft = {
        let name_in = name_in.clone();
        let sub_in = sub_in.clone();
        let dark_cell = dark_mode_cell.clone();
        let auto_chrome = auto_chrome_cell.clone();
        let p_term_bg = p_term_bg.clone();
        let p_term_fg = p_term_fg.clone();
        let p_cursor = p_cursor.clone();
        let p_selection = p_selection.clone();
        let p_accent = p_accent.clone();
        let p_titlebar = p_titlebar.clone();
        let p_sidebar = p_sidebar.clone();
        let p_surface = p_surface.clone();
        let p_muted = p_muted.clone();
        let p_ansi = p_ansi.clone();

        Rc::new(move |use_preview: bool, cx: &App| -> ThemeSpec {
            let pick_hex = |st: &Entity<ColorPickerState>, fallback: u32| -> u32 {
                let s = st.read(cx);
                let col = if use_preview {
                    s.displayed_color().or_else(|| s.value())
                } else {
                    s.value().or_else(|| s.displayed_color())
                };
                col.map_or(fallback, hsla_to_hex)
            };

            let dark = dark_cell.get();
            let term_bg = pick_hex(&p_term_bg, seed_spec.term_bg);
            let term_fg = pick_hex(&p_term_fg, seed_spec.term_fg);
            let cursor = pick_hex(&p_cursor, seed_spec.cursor);
            let selection = pick_hex(&p_selection, seed_spec.selection);
            let raw_accent = pick_hex(&p_accent, seed_spec.accent);
            let accent = ensure_readable_fg(raw_accent, term_bg, dark, if dark { 3.0 } else { 2.8 });

            let (sidebar_bg, titlebar_bg, surface_bg, muted_fg) = if auto_chrome.get() {
                derive_chrome_surfaces(term_bg, term_fg, dark)
            } else {
                (
                    pick_hex(&p_sidebar, seed_spec.sidebar_bg),
                    pick_hex(&p_titlebar, seed_spec.titlebar_bg),
                    pick_hex(&p_surface, seed_spec.surface_bg),
                    pick_hex(&p_muted, seed_spec.muted_fg),
                )
            };

            let ansi = std::array::from_fn(|i| pick_hex(&p_ansi[i], seed_spec.ansi[i]));
            let raw_name = name_in.read(cx).value().trim().to_string();
            let raw_sub = sub_in.read(cx).value().trim().to_string();

            ThemeSpec {
                id: seed_id.clone(),
                name: raw_name,
                subtitle: if raw_sub.is_empty() {
                    "自定义配色方案".to_string()
                } else {
                    raw_sub
                },
                badge: seed_badge.clone(),
                category: ThemeCategory::Custom,
                dark,
                term_bg,
                term_fg,
                ui_bg: term_bg,
                sidebar_bg,
                titlebar_bg,
                surface_bg,
                muted_fg,
                accent,
                cursor,
                cursor_text: seed_cursor_text,
                selection,
                ansi,
            }
        })
    };

    let [export_bounds, cancel_bounds, save_bounds] = dialog_button_slots(
        [
            "theme-editor-export".into(),
            "theme-editor-cancel".into(),
            "theme-editor-save".into(),
        ],
        window,
        cx,
    );

    let dialog_title = if is_editing {
        "编辑自定义主题配色"
    } else {
        "新建自定义主题配色"
    };

    window.open_dialog(cx, move |dialog, window, cx| {
        let view = window.viewport_size();
        let preview = build_draft(true, cx);
        let dark = dark_mode_cell.get();
        let auto_chrome = auto_chrome_cell.get();

        let dark_btn_cell = dark_mode_cell.clone();
        let light_btn_cell = dark_mode_cell.clone();
        let auto_detect_cell = dark_mode_cell.clone();
        let auto_detect_bg = preview.term_bg;
        let auto_sw_cell = auto_chrome_cell.clone();

        let save_ws = workspace.clone();
        let save_build = build_draft.clone();
        let save_existing = existing_file_name.clone();
        let save_err = error_msg.clone();

        let exp_ws = workspace.clone();
        let exp_build = build_draft.clone();

        let color_cell = |label: &'static str, picker: &Entity<ColorPickerState>, cx: &App| {
            v_flex()
                .min_w(px(140.0))
                .flex_1()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(label),
                )
                .child(ColorSelect::new(picker).small())
        };

        let mono = cx.theme().mono_font_family.clone();

        modal_shell(dialog, cx)
            .on_ok(|_, _, _| false)
            .title(dialog_title)
            .w((view.width * 0.86).clamp(px(640.0), px(780.0)))
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .max_h((view.height * 0.68).clamp(px(300.0), px(510.0)))
                    .overflow_y_scrollbar()
                    .id("theme-editor-scroll")
                    .pr_2()
                    .gap_3p5()
                    .children(
                        error_msg
                            .borrow()
                            .as_ref()
                            .map(|msg| error_banner_el(msg.clone(), cx)),
                    )
                    // Live mini workspace + terminal preview
                    .child(
                        v_flex()
                            .w_full()
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(cx.theme().border)
                            .overflow_hidden()
                            .child(
                                h_flex()
                                    .h(px(26.0))
                                    .px_3()
                                    .items_center()
                                    .gap_2()
                                    .bg(macos_hex(preview.titlebar_bg, 1.0))
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .size(px(8.0))
                                                    .rounded_full()
                                                    .bg(macos_hex(0xFF5F57, 1.0)),
                                            )
                                            .child(
                                                div()
                                                    .size(px(8.0))
                                                    .rounded_full()
                                                    .bg(macos_hex(0xFEBC2E, 1.0)),
                                            )
                                            .child(
                                                div()
                                                    .size(px(8.0))
                                                    .rounded_full()
                                                    .bg(macos_hex(0x28C840, 1.0)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(px(5.0))
                                            .bg(macos_hex(preview.term_bg, 1.0))
                                            .text_xs()
                                            .text_color(macos_hex(preview.term_fg, 1.0))
                                            .child(if preview.name.is_empty() {
                                                "预览终端".to_string()
                                            } else {
                                                preview.name.clone()
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(macos_hex(preview.muted_fg, 1.0))
                                            .child("ssh prod-node-01"),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .h(px(82.0))
                                    .child(
                                        v_flex()
                                            .w(px(124.0))
                                            .h_full()
                                            .p_2()
                                            .gap_1()
                                            .bg(macos_hex(preview.sidebar_bg, 1.0))
                                            .child(
                                                div()
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded(px(4.0))
                                                    .bg(macos_hex(preview.accent, 0.22))
                                                    .text_xs()
                                                    .text_color(macos_hex(preview.term_fg, 1.0))
                                                    .child("prod-cluster"),
                                            )
                                            .child(
                                                div()
                                                    .px_2()
                                                    .text_xs()
                                                    .text_color(macos_hex(preview.muted_fg, 1.0))
                                                    .child("staging-db"),
                                            ),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .h_full()
                                            .px_3()
                                            .py_2()
                                            .justify_between()
                                            .bg(macos_hex(preview.term_bg, 1.0))
                                            .font_family(mono)
                                            .text_xs()
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        div()
                                                            .text_color(macos_hex(
                                                                preview.ansi[2],
                                                                1.0,
                                                            ))
                                                            .child("mica@prod"),
                                                    )
                                                    .child(
                                                        div()
                                                            .px_1()
                                                            .rounded(px(3.0))
                                                            .bg(macos_hex(preview.selection, 0.32))
                                                            .text_color(macos_hex(
                                                                preview.term_fg,
                                                                1.0,
                                                            ))
                                                            .child("~/workspace"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_color(macos_hex(
                                                                preview.ansi[4],
                                                                1.0,
                                                            ))
                                                            .child("$ cargo test --release"),
                                                    )
                                                    .child(
                                                        div()
                                                            .w(px(7.0))
                                                            .h(px(14.0))
                                                            .bg(macos_hex(preview.cursor, 1.0)),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .text_color(macos_hex(
                                                                preview.ansi[1],
                                                                1.0,
                                                            ))
                                                            .child("ERR"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_color(macos_hex(
                                                                preview.ansi[2],
                                                                1.0,
                                                            ))
                                                            .child("PASS"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_color(macos_hex(
                                                                preview.ansi[3],
                                                                1.0,
                                                            ))
                                                            .child("WARN"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_color(macos_hex(
                                                                preview.ansi[4],
                                                                1.0,
                                                            ))
                                                            .child("INFO"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_color(macos_hex(
                                                                preview.ansi[5],
                                                                1.0,
                                                            ))
                                                            .child("KEYWORD"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_color(macos_hex(
                                                                preview.ansi[6],
                                                                1.0,
                                                            ))
                                                            .child("https://mica.term"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_color(macos_hex(
                                                                preview.ansi[8],
                                                                1.0,
                                                            ))
                                                            .child("# comment"),
                                                    ),
                                            ),
                                    ),
                            ),
                    )
                    // Metadata + Dark/Light polarity
                    .child(
                        h_flex()
                            .gap_3()
                            .items_end()
                            .child(
                                div()
                                    .flex_1()
                                    .child(field_block("主题名称", Input::new(&name_in), cx)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .child(field_block("副标题说明", Input::new(&sub_in), cx)),
                            )
                            .child(
                                v_flex()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(cx.theme().muted_foreground)
                                            .child("深浅极性"),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .child(
                                                choice_button("te-mode-dark", dark, cx)
                                                    .icon(LucideIcon::Moon)
                                                    .label("深色")
                                                    .on_click(move |_, window, _| {
                                                        dark_btn_cell.set(true);
                                                        window.refresh();
                                                    }),
                                            )
                                            .child(
                                                choice_button("te-mode-light", !dark, cx)
                                                    .icon(LucideIcon::Sun)
                                                    .label("浅色")
                                                    .on_click(move |_, window, _| {
                                                        light_btn_cell.set(false);
                                                        window.refresh();
                                                    }),
                                            )
                                            .child(
                                                small_button("te-mode-auto")
                                                    .ghost()
                                                    .tooltip("根据当前终端背景亮度自动判断深浅色")
                                                    .icon(LucideIcon::Sparkles)
                                                    .on_click(move |_, window, _| {
                                                        auto_detect_cell.set(
                                                            relative_luminance(auto_detect_bg)
                                                                < 0.42,
                                                        );
                                                        window.refresh();
                                                    }),
                                            ),
                                    ),
                            ),
                    )
                    // Core terminal & accent colors
                    .child(
                        v_flex()
                            .gap_2()
                            .child(settings_heading("核心画布与交互高亮"))
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(color_cell("终端背景", &p_term_bg, cx))
                                    .child(color_cell("终端前景", &p_term_fg, cx))
                                    .child(color_cell("光标颜色", &p_cursor, cx))
                                    .child(color_cell("选区高亮", &p_selection, cx))
                                    .child(color_cell("主题强调色", &p_accent, cx)),
                            ),
                    )
                    // Window chrome derivation / manual override
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(settings_heading("窗口外壳配色（顶栏 / 侧栏 / 次要文字）"))
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child("自动从终端背景推导"),
                                            )
                                            .child(
                                                Switch::new("te-auto-chrome")
                                                    .checked(auto_chrome)
                                                    .on_change(move |val, window, _| {
                                                        auto_sw_cell.set(*val);
                                                        window.refresh();
                                                    }),
                                            ),
                                    ),
                            )
                            .children((!auto_chrome).then(|| {
                                h_flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(color_cell("顶栏背景", &p_titlebar, cx))
                                    .child(color_cell("侧边栏背景", &p_sidebar, cx))
                                    .child(color_cell("弹出层表面", &p_surface, cx))
                                    .child(color_cell("次要文字", &p_muted, cx))
                            })),
                    )
                    // ANSI 16-color palette
                    .child(
                        v_flex()
                            .gap_2()
                            .child(settings_heading("终端 ANSI 16 色板（标准 0-7 / 明亮 8-15）"))
                            .children((0..4).map(|row_idx| {
                                let base = row_idx * 4;
                                h_flex().gap_2().children((0..4).map(|col_idx| {
                                    let idx = base + col_idx;
                                    color_cell(ANSI_SLOT_LABELS[idx], &p_ansi[idx], cx)
                                }))
                            })),
                    ),
            )
            .footer(
                modal_footer(cx)
                    .child(bounds_frame(&export_bounds).child(
                        footer_button("theme-editor-export")
                            .secondary()
                            .icon(LucideIcon::Download)
                            .label("导出为文件…")
                            .on_click(move |_, window, cx| {
                                let mut spec = exp_build(false, cx);
                                if spec.name.trim().is_empty() {
                                    spec.name = "自定义主题".to_string();
                                }
                                exp_ws.update(cx, |ws, cx| {
                                    ws.export_theme_spec(spec, window, cx);
                                });
                            }),
                    ))
                    .child(div().flex_1())
                    .child(bounds_frame(&cancel_bounds).child(
                        footer_button("theme-editor-cancel")
                            .label("取消")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ))
                    .child(bounds_frame(&save_bounds).child(
                        footer_button("theme-editor-save")
                            .primary()
                            .label("保存并应用")
                            .on_click(move |_, window, cx| {
                                let spec = save_build(false, cx);
                                if spec.name.trim().is_empty() {
                                    *save_err.borrow_mut() =
                                        Some("请填写自定义主题名称".to_string());
                                    window.refresh();
                                    return;
                                }
                                let saved_name = spec.name.clone();
                                let res = save_ws.update(cx, |ws, cx| {
                                    ws.save_custom_theme_spec(
                                        save_existing.as_deref(),
                                        &spec,
                                        window,
                                        cx,
                                    )
                                });
                                match res {
                                    Ok(_) => {
                                        window.close_dialog(cx);
                                        window.push_notification(
                                            Notification::success(format!(
                                                "已保存并启用主题「{saved_name}」"
                                            )),
                                            cx,
                                        );
                                        window.refresh();
                                    }
                                    Err(err) => {
                                        *save_err.borrow_mut() = Some(format!("{err:#}"));
                                        window.refresh();
                                    }
                                }
                            }),
                    )),
            )
    });
}

pub fn open_vscode_variants_dialog(
    workspace: Entity<MicaWorkspace>,
    fetched: FetchedVsCodeExtension,
    window: &mut Window,
    cx: &mut App,
) {
    let total = fetched.themes.len();
    let dark_total = fetched.themes.iter().filter(|t| t.dark).count();
    let light_total = total.saturating_sub(dark_total);
    let selected: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(vec![true; total]));
    let error_msg: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

    let [cancel_bounds, ok_bounds] = dialog_button_slots(
        ["vscode-variants-cancel".into(), "vscode-variants-ok".into()],
        window,
        cx,
    );

    window.open_dialog(cx, move |dialog, window, cx| {
        let view = window.viewport_size();
        let sel_snapshot = selected.borrow().clone();
        let checked_count = sel_snapshot.iter().filter(|&&b| b).count();

        let sel_all = selected.clone();
        let sel_dark = selected.clone();
        let sel_light = selected.clone();
        let sel_none = selected.clone();
        let themes_for_dark = fetched.themes.clone();
        let themes_for_light = fetched.themes.clone();

        let commit_ws = workspace.clone();
        let commit_sel = selected.clone();
        let commit_themes = fetched.themes.clone();
        let commit_prefix = fetched.slug_prefix.clone();
        let commit_label = fetched.source_label.clone();
        let commit_err = error_msg.clone();

        modal_shell(dialog, cx)
            .on_ok(|_, _, _| false)
            .title(format!("导入 VS Code 插件主题 — {}", fetched.source_label))
            .w((view.width * 0.80).clamp(px(560.0), px(700.0)))
            .child(
                dialog_body()
                    .children(
                        error_msg
                            .borrow()
                            .as_ref()
                            .map(|msg| error_banner_el(msg.clone(), cx)),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!(
                                        "共解析出 {total} 款配色方案（深色 {dark_total} / 浅色 {light_total}），请勾选要导入的主题："
                                    )),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        small_button("vscode-sel-all")
                                            .secondary()
                                            .label("全选")
                                            .on_click(move |_, window, _| {
                                                sel_all.borrow_mut().fill(true);
                                                window.refresh();
                                            }),
                                    )
                                    .child(
                                        small_button("vscode-sel-dark")
                                            .secondary()
                                            .label("仅深色")
                                            .on_click(move |_, window, _| {
                                                let mut flags = sel_dark.borrow_mut();
                                                for (i, t) in themes_for_dark.iter().enumerate() {
                                                    flags[i] = t.dark;
                                                }
                                                window.refresh();
                                            }),
                                    )
                                    .child(
                                        small_button("vscode-sel-light")
                                            .secondary()
                                            .label("仅浅色")
                                            .on_click(move |_, window, _| {
                                                let mut flags = sel_light.borrow_mut();
                                                for (i, t) in themes_for_light.iter().enumerate() {
                                                    flags[i] = !t.dark;
                                                }
                                                window.refresh();
                                            }),
                                    )
                                    .child(
                                        small_button("vscode-sel-none")
                                            .secondary()
                                            .label("清空")
                                            .on_click(move |_, window, _| {
                                                sel_none.borrow_mut().fill(false);
                                                window.refresh();
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .max_h((view.height * 0.54).clamp(px(220.0), px(390.0)))
                            .overflow_y_scrollbar()
                            .id("vscode-variants-scroll")
                            .pr_1()
                            .gap_1p5()
                            .children(fetched.themes.iter().enumerate().map(|(idx, spec)| {
                                let is_checked = sel_snapshot.get(idx).copied().unwrap_or(false);
                                let toggle_row = selected.clone();
                                let toggle_cb = selected.clone();
                                h_flex()
                                    .id(("vscode-variant-row", idx))
                                    .px_3()
                                    .py_2()
                                    .rounded(cx.theme().radius)
                                    .border_1()
                                    .border_color(if is_checked {
                                        cx.theme().primary
                                    } else {
                                        cx.theme().border
                                    })
                                    .bg(cx.theme().background)
                                    .items_center()
                                    .gap_3()
                                    .cursor_pointer()
                                    .on_click(move |_, window, _| {
                                        let mut flags = toggle_row.borrow_mut();
                                        if let Some(slot) = flags.get_mut(idx) {
                                            *slot = !*slot;
                                        }
                                        window.refresh();
                                    })
                                    .child(
                                        Checkbox::new(("vscode-variant-cb", idx))
                                            .checked(is_checked)
                                            .on_click(move |val, window, _| {
                                                if let Some(slot) =
                                                    toggle_cb.borrow_mut().get_mut(idx)
                                                {
                                                    *slot = *val;
                                                }
                                                window.refresh();
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .w(px(108.0))
                                            .h(px(30.0))
                                            .px_2()
                                            .rounded(px(5.0))
                                            .border_1()
                                            .border_color(cx.theme().border)
                                            .bg(macos_hex(spec.term_bg, 1.0))
                                            .items_center()
                                            .justify_between()
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(macos_hex(spec.term_fg, 1.0))
                                                    .child("Aa"),
                                            )
                                            .child(
                                                h_flex().gap_0p5().children(
                                                    spec.ansi[1..7].iter().map(|&c| {
                                                        div()
                                                            .size(px(7.0))
                                                            .rounded_full()
                                                            .bg(macos_hex(c, 1.0))
                                                    }),
                                                ),
                                            ),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(cx.theme().foreground)
                                                    .child(spec.name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(format!(
                                                        "{} · 背景 {}",
                                                        if spec.dark { "深色模式" } else { "浅色模式" },
                                                        format_hex_rgb(spec.term_bg)
                                                    )),
                                            ),
                                    )
                            })),
                    ),
            )
            .footer(
                modal_footer(cx)
                    .child(bounds_frame(&cancel_bounds).child(
                        footer_button("vscode-variants-cancel")
                            .label("取消")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ))
                    .child(bounds_frame(&ok_bounds).child(
                        footer_button("vscode-variants-ok")
                            .primary()
                            .disabled(checked_count == 0)
                            .label(format!("导入所选 ({checked_count})"))
                            .on_click(move |_, window, cx| {
                                let flags = commit_sel.borrow().clone();
                                let chosen: Vec<ThemeSpec> = commit_themes
                                    .iter()
                                    .enumerate()
                                    .filter(|(i, _)| flags.get(*i).copied().unwrap_or(false))
                                    .map(|(_, s)| s.clone())
                                    .collect();
                                if chosen.is_empty() {
                                    return;
                                }
                                let res = commit_ws.update(cx, |ws, cx| {
                                    ws.commit_vscode_themes(&commit_prefix, &chosen, window, cx)
                                });
                                match res {
                                    Ok(count) => {
                                        window.close_dialog(cx);
                                        window.push_notification(
                                            Notification::success(format!(
                                                "已从 {commit_label} 导入 {count} 款主题并自动应用"
                                            )),
                                            cx,
                                        );
                                        window.refresh();
                                    }
                                    Err(err) => {
                                        *commit_err.borrow_mut() = Some(format!("{err:#}"));
                                        window.refresh();
                                    }
                                }
                            }),
                    )),
            )
    });
}

struct SavedProviderSecret {
    config: SyncConfig,
    secret: SyncBackendSecret,
}

impl SavedProviderSecret {
    fn load_for(ws: &MicaWorkspace, provider: SyncProviderKind) -> Result<Option<Self>, SyncError> {
        let Some(profile) = ws.saved_sync_profile(provider) else {
            return Ok(None);
        };
        let secret = engine::cached_backend_secret_for(
            ws.credentials.as_ref(),
            provider,
            provider == ws.sync_config.provider,
        )?;
        Ok(secret.map(|secret| Self {
            config: profile.apply_to_config(&ws.sync_config),
            secret,
        }))
    }

    fn matches(&self, mut draft: SyncConfig) -> bool {
        // Selecting a branch or a vault subdirectory does not change who receives credentials.
        draft.git_branch.clone_from(&self.config.git_branch);
        draft.remote_prefix.clone_from(&self.config.remote_prefix);
        is_same_sync_target(&self.config, &draft)
    }
}

const GIT_PREFIX_PLACEHOLDER: &str = "如 MicaTerm（留空存于仓库根目录）";

pub struct SyncSettingsView {
    workspace: Entity<MicaWorkspace>,
    device: Entity<InputState>,
    endpoint: Entity<InputState>,
    prefix: Entity<InputState>,
    region: Entity<InputState>,
    bucket: Entity<InputState>,
    user: Entity<InputState>,
    secret: Entity<InputState>,
    password: Entity<InputState>,
    branch: Entity<InputState>,
    web_base: Entity<InputState>,
    draft_provider: SyncProviderKind,
    draft_path_style: bool,
    draft_scopes: SyncScopeConfig,
    saved_secret: Option<SavedProviderSecret>,
    secret_edited: bool,
    ssh_key_edited: bool,
    draft_ssh_private_key: Option<Zeroizing<String>>,
    draft_ssh_passphrase: Option<Zeroizing<String>>,
    draft_ssh_key_meta: Option<Result<SshKeyPublicMeta, String>>,
    submitted_password: Option<Zeroizing<String>>,
    observed_clear_seq: u64,
    probe_seq: u64,
    probing: bool,
    probe_feedback: Option<Result<String, String>>,
    probe_bucket_missing: bool,
    last_error_from_save: bool,
    button_bounds: HashMap<ElementId, BoundsSlot>,
}

impl SyncSettingsView {
    fn new(workspace: Entity<MicaWorkspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let ws = workspace.read(cx);
        let config = ws
            .saved_sync_profile(ws.sync_config.provider)
            .map(|profile| profile.apply_to_config(&ws.sync_config))
            .unwrap_or_else(|| ws.sync_config.clone());
        let observed_clear_seq = ws.sync_password_clear_seq;
        let load_timeline = ws.sync_timeline_state == SyncTimelineState::Uninitialized
            && (config.enabled || ws.paths.sync_backups_dir.exists());
        let mut input = |value: &str, placeholder: &'static str, masked: bool| {
            cx.new(|cx| {
                let mut state = InputState::new(window, cx)
                    .placeholder(placeholder)
                    .masked(masked);
                state.set_value(value.to_owned(), window, cx);
                state
            })
        };
        let mut view = Self {
            device: input(&config.device_name, "本机设备名", false),
            endpoint: input(&config.endpoint, "https://…", false),
            prefix: input(
                &config.remote_prefix,
                if config.provider.is_git() {
                    GIT_PREFIX_PLACEHOLDER
                } else {
                    "MicaTerm"
                },
                false,
            ),
            region: input(&config.region, "服务商提供的地域标识", false),
            bucket: input(&config.bucket, "Bucket 名称", false),
            user: input(&config.username_or_access_key, "", false),
            secret: input("", "", true),
            password: input("", "", true),
            branch: input(
                config.git_branch.as_deref().unwrap_or_default(),
                "留空自动跟随默认分支（如 main / master），受保护分支可填 mica-sync",
                false,
            ),
            web_base: input(
                config.git_web_base.as_deref().unwrap_or_default(),
                "https://…",
                false,
            ),
            workspace,
            draft_provider: config.provider,
            draft_path_style: config.path_style,
            draft_scopes: config.scopes,
            saved_secret: None,
            secret_edited: false,
            ssh_key_edited: false,
            draft_ssh_private_key: None,
            draft_ssh_passphrase: None,
            draft_ssh_key_meta: None,
            submitted_password: None,
            observed_clear_seq,
            probe_seq: 0,
            probing: false,
            probe_feedback: None,
            probe_bucket_missing: false,
            last_error_from_save: false,
            button_bounds: HashMap::new(),
        };
        view.reload_saved_secret(view.workspace.read(cx));
        view.refresh_saved_credentials(window, cx);
        view.sync_password_placeholder(window, cx);
        for field in [
            &view.endpoint,
            &view.prefix,
            &view.region,
            &view.bucket,
            &view.user,
            &view.secret,
            &view.branch,
            &view.web_base,
        ] {
            cx.subscribe_in(field, window, |this, field, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.invalidate_probe();
                    if *field == this.secret {
                        this.secret_edited = true;
                    } else if *field != this.prefix && *field != this.branch {
                        this.refresh_saved_credentials(window, cx);
                    }
                    this.sync_password_placeholder(window, cx);
                    cx.notify();
                }
            })
            .detach();
        }
        cx.observe_in(&view.workspace, window, |this, workspace, window, cx| {
            let ws = workspace.read(cx);
            if ws.sync_password_clear_seq != this.observed_clear_seq {
                this.observed_clear_seq = ws.sync_password_clear_seq;
                if ws.saved_sync_profile(this.draft_provider).is_none()
                    && (!ws.sync_config.enabled || this.draft_provider != ws.sync_config.provider)
                {
                    this.select_provider(this.draft_provider, window, cx);
                    return;
                }
                this.invalidate_probe();
                this.reload_saved_secret(ws);
                if this.draft_provider == ws.sync_config.provider {
                    this.draft_scopes.clone_from(&ws.sync_config.scopes);
                    if this.branch.read(cx).value().trim().is_empty()
                        && let Some(branch) = ws.sync_config.git_branch.clone()
                    {
                        this.branch
                            .update(cx, |s, cx| s.set_value(branch, window, cx));
                    }
                }
                if let Some(saved) = &this.saved_secret {
                    if this.secret.read(cx).value().as_ref() == saved.secret.password_or_secret_key
                    {
                        this.secret_edited = false;
                    }
                    if this.draft_ssh_private_key.as_deref()
                        == saved.secret.ssh_private_key_pem.as_ref()
                        && this.draft_ssh_passphrase.as_deref()
                            == saved.secret.ssh_passphrase.as_ref()
                    {
                        this.ssh_key_edited = false;
                    }
                }
                this.refresh_saved_credentials(window, cx);
                if let Some(submitted) = this.submitted_password.take()
                    && this.password.read(cx).value().as_ref() == submitted.as_str()
                {
                    this.password
                        .update(cx, |s, cx| s.set_value("", window, cx));
                }
            }
            this.sync_password_placeholder(window, cx);
            cx.notify();
        })
        .detach();
        if load_timeline {
            view.workspace
                .update(cx, |ws, cx| ws.refresh_sync_timeline(window, cx));
        }
        view
    }

    #[doc(hidden)]
    pub fn input(&self, name: &str) -> Option<&Entity<InputState>> {
        Some(match name {
            "device" => &self.device,
            "endpoint" => &self.endpoint,
            "prefix" => &self.prefix,
            "region" => &self.region,
            "bucket" => &self.bucket,
            "user" => &self.user,
            "secret" => &self.secret,
            "password" => &self.password,
            "branch" => &self.branch,
            "web_base" => &self.web_base,
            _ => return None,
        })
    }

    #[doc(hidden)]
    pub fn draft_provider(&self) -> SyncProviderKind {
        self.draft_provider
    }

    #[doc(hidden)]
    pub fn draft_path_style(&self) -> bool {
        self.draft_path_style
    }

    #[doc(hidden)]
    pub fn draft_scopes(&self) -> &SyncScopeConfig {
        &self.draft_scopes
    }

    #[doc(hidden)]
    pub fn probing(&self) -> bool {
        self.probing
    }

    #[doc(hidden)]
    pub fn probe_feedback(&self) -> Option<&Result<String, String>> {
        self.probe_feedback.as_ref()
    }

    #[doc(hidden)]
    pub fn last_error_from_save(&self) -> bool {
        self.last_error_from_save
    }

    #[doc(hidden)]
    pub fn button_bounds(&self, id: impl Into<ElementId>) -> Option<Bounds<Pixels>> {
        self.button_bounds.get(&id.into())?.get()
    }

    #[doc(hidden)]
    pub fn draft_ssh_public_key(&self) -> Option<&str> {
        self.draft_ssh_key_meta
            .as_ref()?
            .as_ref()
            .ok()
            .map(|meta| meta.public_key_openssh.as_str())
    }

    fn draft_config(&self, ws: &MicaWorkspace, cx: &App) -> SyncConfig {
        let device = self.device.read(cx).value();
        let optional = |input: &Entity<InputState>| {
            let value = input.read(cx).value();
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_owned())
        };
        SyncConfig {
            vault_id: None,
            provider: self.draft_provider,
            path_style: self.draft_path_style,
            scopes: self.draft_scopes.clone(),
            auto_sync: ws.sync_config.auto_sync,
            device_name: if device.trim().is_empty() {
                ws.sync_config.device_name.clone()
            } else {
                device.trim().into()
            },
            endpoint: self.endpoint.read(cx).value().trim().into(),
            remote_prefix: self.prefix.read(cx).value().trim().into(),
            region: self.region.read(cx).value().trim().into(),
            bucket: self.bucket.read(cx).value().trim().into(),
            username_or_access_key: self.user.read(cx).value().trim().into(),
            git_branch: optional(&self.branch),
            git_web_base: optional(&self.web_base),
            ..ws.sync_config.clone()
        }
    }

    fn matching_saved_secret(&self, cx: &App) -> Option<&SyncBackendSecret> {
        self.saved_secret
            .as_ref()
            .filter(|saved| saved.matches(self.draft_config(self.workspace.read(cx), cx)))
            .map(|saved| &saved.secret)
    }

    fn reload_saved_secret(&mut self, ws: &MicaWorkspace) {
        self.saved_secret = match SavedProviderSecret::load_for(ws, self.draft_provider) {
            Ok(saved) => saved,
            Err(err) => {
                self.probe_feedback = Some(Err(err.to_string()));
                None
            }
        };
    }

    fn refresh_saved_credentials(&mut self, window: &mut Window, cx: &mut App) {
        let saved = self.matching_saved_secret(cx);
        let changed_recipient = self.saved_secret.is_some() && saved.is_none();
        if !self.secret_edited || changed_recipient {
            let token = saved.map_or("", |s| s.password_or_secret_key.as_str());
            if self.secret.read(cx).value().as_ref() != token {
                self.secret
                    .update(cx, |s, cx| s.set_value(token.to_owned(), window, cx));
            }
        }
        if !self.ssh_key_edited || changed_recipient {
            let pem = saved.and_then(|s| s.ssh_private_key_pem.as_ref());
            let pass = saved.and_then(|s| s.ssh_passphrase.as_ref());
            if self.draft_ssh_private_key.as_deref() != pem
                || self.draft_ssh_passphrase.as_deref() != pass
            {
                let meta = pem.map(|pem| {
                    inspect_private_key(pem, pass.map(String::as_str)).map_err(|e| format!("{e:#}"))
                });
                let pass = pass.cloned().map(Zeroizing::new);
                self.draft_ssh_private_key = pem.cloned().map(Zeroizing::new);
                self.draft_ssh_passphrase = pass;
                self.draft_ssh_key_meta = meta;
            }
        }
        if changed_recipient {
            self.secret_edited = false;
            self.ssh_key_edited = false;
        }
    }

    fn draft_secret(&self, cx: &App) -> SyncBackendSecret {
        let same = self.saved_secret.is_none() || self.matching_saved_secret(cx).is_some();
        let mut secret = SyncBackendSecret::default();
        if self.secret_edited || same {
            secret.password_or_secret_key = self.secret.read(cx).value().to_string();
        }
        if (self.ssh_key_edited || same)
            && self.draft_provider.is_git()
            && is_ssh_address(&self.endpoint.read(cx).value())
        {
            secret.ssh_private_key_pem = self.draft_ssh_private_key.as_deref().cloned();
            secret.ssh_passphrase = self.draft_ssh_passphrase.as_deref().cloned();
        }
        secret
    }

    fn bound_config_for_draft(ws: &MicaWorkspace, draft: &SyncConfig) -> Option<SyncConfig> {
        ws.saved_sync_profile(draft.provider)
            .filter(|profile| profile.vault_id.is_some())
            .map(|profile| profile.apply_to_config(&ws.sync_config))
            .filter(|saved| is_same_sync_target(saved, draft))
    }

    fn desired_password_placeholder(&self, ws: &MicaWorkspace, cx: &App) -> &'static str {
        let Some(bound) = Self::bound_config_for_draft(ws, &self.draft_config(ws, cx)) else {
            return "首次开启或接入已有金库必填";
        };
        if !engine::has_cached_master_key(&bound, ws.credentials.as_ref())
            || (bound.provider == ws.sync_config.provider && ws.sync_status == SyncUiStatus::Locked)
        {
            "请输入当前同步主密码以解锁"
        } else {
            "本机已解锁，不换绑金库可留空"
        }
    }

    fn sync_password_placeholder(&self, window: &mut Window, cx: &mut App) {
        let desired = self.desired_password_placeholder(self.workspace.read(cx), cx);
        if self.password.read(cx).presentation().placeholder().as_str() != desired {
            self.password
                .update(cx, |s, cx| s.set_placeholder(desired, window, cx));
        }
    }

    fn invalidate_probe(&mut self) {
        self.probe_seq = self.probe_seq.wrapping_add(1);
        self.probing = false;
        self.probe_feedback = None;
        self.probe_bucket_missing = false;
    }

    fn select_provider(
        &mut self,
        kind: SyncProviderKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.draft_provider = kind;
        self.secret_edited = false;
        self.ssh_key_edited = false;
        if self.last_error_from_save && self.workspace.read(cx).last_sync_action_error.is_some() {
            self.workspace.update(cx, |ws, cx| {
                ws.last_sync_action_error = None;
                cx.notify();
            });
        }
        self.last_error_from_save = false;
        self.invalidate_probe();
        self.submitted_password = None;
        self.password
            .update(cx, |s, cx| s.set_value("", window, cx));
        let ws = self.workspace.read(cx);
        self.reload_saved_secret(ws);
        let config = ws
            .saved_sync_profile(kind)
            .map(|profile| profile.apply_to_config(&ws.sync_config))
            .unwrap_or_else(|| ws.sync_config.reset_for_provider(kind));
        self.draft_path_style = config.path_style;
        self.draft_scopes = config.scopes;
        self.prefix.update(cx, |s, cx| {
            s.set_placeholder(
                if kind.is_git() {
                    GIT_PREFIX_PLACEHOLDER
                } else {
                    "MicaTerm"
                },
                window,
                cx,
            )
        });
        for (field, value) in [
            (&self.endpoint, config.endpoint),
            (&self.prefix, config.remote_prefix),
            (&self.region, config.region),
            (&self.bucket, config.bucket),
            (&self.user, config.username_or_access_key),
            (&self.branch, config.git_branch.unwrap_or_default()),
            (&self.web_base, config.git_web_base.unwrap_or_default()),
        ] {
            field.update(cx, |s, cx| s.set_value(value, window, cx));
        }
        self.refresh_saved_credentials(window, cx);
        self.sync_password_placeholder(window, cx);
        cx.notify();
    }

    fn select_git_transport(&mut self, ssh: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.invalidate_probe();
        match git_address_for_transport(self.draft_provider, &self.endpoint.read(cx).value(), ssh) {
            Ok(address) => {
                self.endpoint
                    .update(cx, |s, cx| s.set_value(address, window, cx));
                self.refresh_saved_credentials(window, cx);
                self.sync_password_placeholder(window, cx);
            }
            Err(err) => self.probe_feedback = Some(Err(err.to_string())),
        }
        cx.notify();
    }

    fn set_ssh_key(
        &mut self,
        pem: Zeroizing<String>,
        pass: Option<Zeroizing<String>>,
        meta: SshKeyPublicMeta,
    ) {
        self.invalidate_probe();
        self.ssh_key_edited = true;
        self.draft_ssh_private_key = Some(pem);
        self.draft_ssh_passphrase = pass;
        self.draft_ssh_key_meta = Some(Ok(meta));
    }

    fn generate_ssh_key(&mut self, cx: &mut Context<Self>) {
        match generate_ssh_keypair(SshKeyAlgorithm::Ed25519, "mica-term-git-sync", None) {
            Ok(key) => {
                cx.write_to_clipboard(ClipboardItem::new_string(
                    key.meta.public_key_openssh.clone(),
                ));
                self.set_ssh_key(key.private_key_openssh, None, key.meta);
                self.probe_feedback = Some(Ok("已生成同步专用 Ed25519 密钥，公钥已复制到剪贴板，请添加到目标私有仓库后测试连接。".into()));
            }
            Err(err) => {
                self.invalidate_probe();
                self.probe_feedback = Some(Err(format!("生成同步专用密钥失败：{err:#}")));
            }
        }
        cx.notify();
    }

    fn test_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.invalidate_probe();
        let seq = self.probe_seq;
        self.probing = true;
        cx.notify();

        let ws = self.workspace.read(cx);
        let config = self.draft_config(ws, cx);
        let bound = Self::bound_config_for_draft(ws, &config).is_some();
        let secret = self.draft_secret(cx);
        let http = ws.sync_http.clone();
        let paths = ws.paths.clone();
        let known_hosts = ws.known_hosts.clone();
        let runtime = ws.tokio_handle();
        let ssh_events = spawn_ssh_host_key_prompt_bridge(window.window_handle(), cx);
        let job = runtime.spawn(async move {
            engine::probe_remote_target_with_context(
                &config,
                &secret,
                http,
                Some(&paths),
                Some(known_hosts),
                Some(ssh_events),
            )
            .await
        });
        cx.spawn_in(window, async move |weak, cx| {
            let result = job
                .await
                .map_err(engine::storage_error)
                .and_then(|r| r);
            let _ = weak.update_in(cx, |this, window, cx| {
                if this.probe_seq != seq {
                    return;
                }
                this.probing = false;
                this.probe_feedback = Some(match result {
                    Ok(RemoteProbeOutcome::EmptyReady) => {
                        Ok("连接成功，远端目录为空。保存后将创建加密金库。".into())
                    }
                    Ok(RemoteProbeOutcome::BucketMissing { bucket }) if bound => Err(format!(
                        "远端存储桶「{bucket}」不存在，请检查桶名与地域，或在云端恢复该存储桶。"
                    )),
                    Ok(RemoteProbeOutcome::BucketMissing { bucket }) => {
                        this.probe_bucket_missing = true;
                        Ok(format!("端点返回存储桶「{bucket}」尚不存在：若为首次初始化，直接点击下方保存按钮将自动创建该存储桶；若要接入已有金库，请核对桶名与地域拼写。"))
                    }
                    Ok(RemoteProbeOutcome::ExistingVault { vault_id, head_revision }) => Ok(format!(
                        "连接成功，检测到已有金库 {} · r{head_revision}",
                        vault_id.chars().take(8).collect::<String>()
                    )),
                    Err(err) => Err(err.to_string()),
                });
                window.refresh();
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for SyncSettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use SyncProviderKind::*;
        let ws = self.workspace.read(cx);
        let provider = self.draft_provider;
        let busy = matches!(ws.sync_status, SyncUiStatus::Syncing(_));
        let enabled = ws.sync_config.enabled;
        let active = ws.sync_config.provider;
        let switching_target =
            enabled && !is_same_sync_target(&ws.sync_config, &self.draft_config(ws, cx));
        let bound = ws.sync_config.vault_id.as_deref();
        let (icon, _) = ws.sync_status.caption();
        let description = match &ws.sync_status {
            SyncUiStatus::Disabled => "此设备尚未开启同步".into(),
            SyncUiStatus::Locked => "同步已锁定，请填写当前主密码并保存以解锁".into(),
            SyncUiStatus::Syncing(action) => format!("{action}进行中…"),
            SyncUiStatus::Error(msg) if ws.last_sync_action_error.as_ref() != Some(msg) => {
                msg.clone()
            }
            SyncUiStatus::Error(_) => "同步需要处理".into(),
            SyncUiStatus::PendingPush => "有本地修改待同步".into(),
            SyncUiStatus::Idle {
                revision,
                last_sync_ms,
            } => {
                let time = last_sync_ms
                    .and_then(chrono::DateTime::from_timestamp_millis)
                    .map(|t| {
                        format!(
                            " · {}",
                            t.with_timezone(&chrono::Local).format("%m-%d %H:%M:%S")
                        )
                    })
                    .unwrap_or_default();
                format!("已同步 · r{revision}{time}")
            }
        };
        let description = if enabled {
            format!("当前生效：{} · {description}", active.label())
        } else {
            description
        };
        let row = || h_flex().w_full().min_w_0().flex_wrap().gap_2();
        let card = |name| {
            v_flex()
                .w_full()
                .min_w_0()
                .flex_shrink_0()
                .gap_3()
                .p_3()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().border)
                .child(settings_heading(name))
        };
        let hint = |s: &str| {
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(s.to_owned())
        };

        // The switch and button components put their labels inside the hit target.
        // Measure the outer control, including its padding.
        for slot in self.button_bounds.values() {
            slot.set(None);
        }
        let mut frame = |id: ElementId| bounds_frame(self.button_bounds.entry(id).or_default());

        let status = card("同步状态与快捷操作")
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .items_center()
                    .child(Icon::new(icon).small())
                    .child(div().min_w_0().flex_1().text_sm().child(description))
                    .children(bound.map(|id| {
                        hint(&format!("金库 {}", id.chars().take(8).collect::<String>()))
                    })),
            )
            .child(
                row()
                    .child(
                        frame("sync-now".into()).child(
                            small_button("sync-now")
                                .label("立即同步")
                                .disabled(!enabled || busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.last_error_from_save = false;
                                    this.workspace.update(cx, |ws, cx| {
                                        ws.trigger_sync(true, Some(window), cx)
                                    });
                                    cx.notify();
                                })),
                        ),
                    )
                    .child(
                        frame("sync-history".into()).child(
                            small_button("sync-history")
                                .label(if ws.sync_timeline_state.is_loading() {
                                    "正在读取…"
                                } else {
                                    "刷新历史快照"
                                })
                                .disabled(ws.sync_timeline_state.is_loading())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.last_error_from_save = false;
                                    this.workspace
                                        .update(cx, |ws, cx| ws.refresh_sync_timeline(window, cx));
                                    cx.notify();
                                })),
                        ),
                    )
                    .when(bound.is_some(), |row| {
                        row.child(
                            frame("sync-rotate".into()).child(
                                small_button("sync-rotate")
                                    .label("修改同步主密码…")
                                    .disabled(
                                        busy || !enabled
                                            || matches!(ws.sync_status, SyncUiStatus::Locked),
                                    )
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.last_error_from_save = false;
                                        open_rotate_sync_password(
                                            this.workspace.clone(),
                                            window,
                                            cx,
                                        );
                                        cx.notify();
                                    })),
                            ),
                        )
                    })
                    .when(enabled, |row| {
                        row.child(
                            frame("sync-disable".into()).child(
                                small_button("sync-disable")
                                    .label("在此设备停用同步")
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.last_error_from_save = false;
                                        this.workspace
                                            .update(cx, |ws, cx| ws.disable_sync(window, cx));
                                        cx.notify();
                                    })),
                            ),
                        )
                    }),
            )
            .when(enabled && !self.last_error_from_save, |el| {
                el.children(
                    ws.last_sync_action_error
                        .as_ref()
                        .map(|msg| error_banner_el(msg.clone(), cx)),
                )
            });

        let auto = card("自动同步")
            .child(h_flex().child(frame("sync-auto".into()).child(
                Switch::new("sync-auto").checked(ws.sync_config.auto_sync).label("自动同步")
                    .on_change(cx.listener(|this, v, window, cx| {
                        this.workspace.update(cx, |ws, cx| ws.set_sync_auto(*v, window, cx));
                    })),
            )))
            .child(hint(&format!(
                "即时生效（无需联网）。开启后启动时自动拉取，本地修改 5 秒后自动上传，后台每 {} 秒检查一次。",
                ws.sync_config.poll_interval_secs.max(60)
            )));

        let providers = row().children(SyncProviderKind::ALL.into_iter().enumerate().map(
            |(ix, kind)| {
                let id = ("sync-provider", ix);
                let label = if enabled && active == kind {
                    format!("{} · 生效", kind.label())
                } else if ws.saved_sync_profile(kind).is_some() {
                    format!("{} · 已存", kind.label())
                } else {
                    kind.label().to_owned()
                };
                frame(id.into()).child(
                    choice_button(id, provider == kind, cx)
                        .label(label)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this.draft_provider != kind {
                                this.select_provider(kind, window, cx);
                            }
                        })),
                )
            },
        ));
        let scopes = [
            ("主机与分组（含密码与内联私钥）", self.draft_scopes.hosts),
            ("身份与 SSH 密钥库", self.draft_scopes.keychain),
            ("快捷命令片段", self.draft_scopes.snippets),
            ("外观偏好与自定义主题", self.draft_scopes.settings_themes),
        ];
        let webdav = provider.is_webdav();
        let s3 = provider.is_s3();
        let feedback = match &self.probe_feedback {
            Some(Ok(msg)) => {
                let (banner, color) = if self.probe_bucket_missing {
                    (
                        frame("sync-probe-bucket-warning".into()),
                        cx.theme().warning,
                    )
                } else {
                    (div(), cx.theme().success)
                };
                Some(
                    banner
                        .text_xs()
                        .px_3()
                        .py_1p5()
                        .rounded(cx.theme().radius)
                        .bg(color.opacity(0.14))
                        .text_color(color)
                        .child(msg.clone()),
                )
            }
            Some(Err(msg)) => Some(error_banner_el(msg.clone(), cx)),
            None if !enabled || self.last_error_from_save => ws
                .last_sync_action_error
                .as_ref()
                .map(|msg| error_banner_el(msg.clone(), cx)),
            None => None,
        };
        let service = card("云存储服务与端到端加密配置")
            .child(providers)
            .child(field_block("本机设备名", Input::new(&self.device), cx));
        let service = if provider.is_git() {
            let ssh = is_ssh_address(&self.endpoint.read(cx).value());
            let (username, token, ssh_hint) = match provider {
                GitHub => (
                    "用户名（选填，留空默认 x-access-token）",
                    "Personal Access Token（Contents 读写 + Metadata 只读）",
                    "将公钥添加为 GitHub 仓库的 Deploy Key，并勾选 Allow write access。",
                ),
                GitLab => (
                    "用户名（选填，留空默认 oauth2）",
                    "Access Token（需勾选 read_api 与 write_repository）",
                    "将公钥添加为 GitLab 项目的 Deploy Key，并授予写入权限。",
                ),
                Gitee => (
                    "个人空间地址名 login（必填）",
                    "私人令牌（需勾选 projects 权限）",
                    "Gitee 部署公钥（Deploy Key）只读，推送需将公钥添加到有写权限的个人账户。",
                ),
                GenericGit => (
                    "Git 用户名（必填）",
                    "访问令牌 / 密码",
                    "请为同步专用公钥授予目标私有仓库的读写权限。",
                ),
                _ => unreachable!(),
            };
            let form = service
                .child(field_block(
                    "Git 仓库克隆地址",
                    Input::new(&self.endpoint),
                    cx,
                ))
                .child(
                    row().children(
                        [
                            ("sync-git-https", "HTTPS 令牌地址", false),
                            ("sync-git-ssh", "SSH 密钥地址", true),
                        ]
                        .into_iter()
                        .map(|(id, label, mode)| {
                            frame(id.into()).child(
                                choice_button(id, ssh == mode, cx).label(label).on_click(
                                    cx.listener(move |this, _, window, cx| {
                                        this.select_git_transport(mode, window, cx)
                                    }),
                                ),
                            )
                        }),
                    ),
                )
                .child(field_block(
                    "同步分支（选填）",
                    Input::new(&self.branch),
                    cx,
                ))
                .child(field_block(
                    "仓库内子目录（选填）",
                    Input::new(&self.prefix),
                    cx,
                ));
            let form = if ssh {
                let status = match &self.draft_ssh_key_meta {
                    Some(Ok(meta)) => hint(&format!(
                        "已配置 {} 私钥 · {}",
                        meta.algorithm, meta.fingerprint_sha256
                    )),
                    Some(Err(err)) => error_banner_el(err.clone(), cx),
                    None => hint("未配置同步专用 SSH 私钥"),
                };
                form.child(status)
                    .child(
                        row()
                            .child(
                                frame("sync-ssh-import".into()).child(
                                    small_button("sync-ssh-import")
                                        .label("粘贴 / 导入私钥…")
                                        .on_click(cx.listener(|_, _, window, cx| {
                                            open_sync_ssh_key_modal(cx.entity(), window, cx)
                                        })),
                                ),
                            )
                            .child(
                                frame("sync-ssh-generate".into()).child(
                                    small_button("sync-ssh-generate")
                                        .label("一键生成同步专用密钥")
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.generate_ssh_key(cx)),
                                        ),
                                ),
                            )
                            .child(
                                frame("sync-ssh-copy-pub".into()).child(
                                    small_button("sync-ssh-copy-pub")
                                        .label("复制公钥")
                                        .disabled(!matches!(self.draft_ssh_key_meta, Some(Ok(_))))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(key) = this.draft_ssh_public_key() {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    key.to_owned(),
                                                ));
                                            }
                                        })),
                                ),
                            ),
                    )
                    .child(hint(ssh_hint))
                    .child(field_block(
                        "托管平台只读 API 令牌（选填，企业内网 GitLab 校验私有性可用）",
                        Input::new(&self.secret).mask_toggle(),
                        cx,
                    ))
            } else {
                form.child(field_block(username, Input::new(&self.user), cx))
                    .child(field_block(
                        token,
                        Input::new(&self.secret).mask_toggle(),
                        cx,
                    ))
            };
            form.child(field_block("Git Web / API 根地址（自建子路径或非 22 端口选填）", Input::new(&self.web_base), cx))
                .child(hint("必须使用私有（Private）仓库；测试连接与每次上传前均会自动校验并拦截公开或内部公开仓库。"))
        } else {
            service
                .when(s3, |el| {
                    el.child(field_block("地域 Region", Input::new(&self.region), cx))
                        .child(field_block(
                            "存储桶 Bucket（腾讯 COS 请含 -APPID）",
                            Input::new(&self.bucket),
                            cx,
                        ))
                })
                .child(field_block(
                    if webdav {
                        "WebDAV 服务地址"
                    } else if provider == GenericS3 {
                        "自定义 Endpoint（如 https://s3.stored.cloud，无需附带桶名；留空按地域生成 AWS 地址）"
                    } else {
                        "自定义 Endpoint（选填，留空按地域自动生成）"
                    },
                    Input::new(&self.endpoint),
                    cx,
                ))
                .child(field_block(
                    if webdav {
                        "同步子目录（如 MicaTerm）"
                    } else {
                        "同步目录前缀"
                    },
                    Input::new(&self.prefix),
                    cx,
                ))
                .child(field_block(
                    if webdav {
                        "用户名 / 邮箱"
                    } else {
                        "AccessKey ID"
                    },
                    Input::new(&self.user),
                    cx,
                ))
                .child(field_block(
                    if webdav {
                        "应用密码 / 访问密码"
                    } else {
                        "SecretAccessKey"
                    },
                    Input::new(&self.secret).mask_toggle(),
                    cx,
                ))
        };
        let service = service
            .when(provider == GenericS3, |el| el.child(h_flex().child(frame("sync-path-style".into()).child(
                Switch::new("sync-path-style").label("使用 Path-Style 寻址（MinIO 等自建服务开启）")
                    .checked(self.draft_path_style).on_change(cx.listener(|this, v, window, cx| {
                        this.draft_path_style = *v;
                        this.invalidate_probe();
                        this.refresh_saved_credentials(window, cx);
                        this.sync_password_placeholder(window, cx);
                        cx.notify();
                    })),
            ))))
            .when(provider == JianguoyunWebDav, |el| el.child(hint("坚果云请填写「安全选项 → 第三方应用管理」生成的应用密码，且必须指定子文件夹。").text_color(cx.theme().primary)))
            .child(field_block("同步加密主密码", frame("sync-password-box".into()).w_full().child(Input::new(&self.password).mask_toggle()), cx))
            .child(hint("所有密码与私钥在上传前均在本地经 Argon2id + XChaCha20-Poly1305 加密，云服务商无法解密。多台设备请输入同一主密码。"))
            .child(settings_heading("同步数据范围"))
            .children(scopes.into_iter().enumerate().map(|(ix, (label, checked))| {
                let id = ("sync-scope", ix);
                h_flex().child(frame(id.into()).child(Checkbox::new(id).label(label).checked(checked)
                    .on_change(cx.listener(move |this, v, _, cx| {
                        let scopes = &mut this.draft_scopes;
                        match ix {
                            0 => scopes.hosts = *v,
                            1 => scopes.keychain = *v,
                            2 => scopes.snippets = *v,
                            _ => scopes.settings_themes = *v,
                        }
                        cx.notify();
                    }))))
            }))
            .when(switching_target, |el| {
                let text = if provider != active {
                    format!(
                        "当前生效同步源为「{}」。保存后将切换以「{}」为唯一同步源（原「{}」配置与凭据仍保留在本机，可随时切回）。",
                        active.label(),
                        provider.label(),
                        active.label()
                    )
                } else {
                    format!(
                        "当前生效同步源为「{}」。保存后将更新此预设指向新的远端目标并以新目标为准。",
                        active.label()
                    )
                };
                el.child(hint(&text))
            })
            .child(row()
                .child(frame("sync-probe".into()).child(
                    small_button("sync-probe").label(if self.probing { "测试中…" } else { "测试连接" })
                        .disabled(self.probing || busy).on_click(cx.listener(|this, _, window, cx| {
                            this.test_connection(window, cx);
                        })),
                ))
                .child(frame("sync-save".into()).child(
                    small_button("sync-save").primary()
                        .label(if enabled && provider != active {
                            format!("切换至 {} 并立即同步", provider.label())
                        } else if enabled {
                            "保存配置并立即同步".into()
                        } else {
                            "保存并开启云同步".into()
                        })
                        .disabled(busy).on_click(cx.listener(|this, _, window, cx| {
                            this.invalidate_probe();
                            this.last_error_from_save = true;
                            let config = this.draft_config(this.workspace.read(cx), cx);
                            let secret = this.draft_secret(cx);
                            let password = Zeroizing::new(this.password.read(cx).value().to_string());
                            this.submitted_password = (!password.is_empty()).then(|| password.clone());
                            this.workspace.update(cx, |ws, cx| ws.pair_sync(config, secret, password, window, cx));
                            cx.notify();
                        })),
                ))
                .when(
                    ws.saved_sync_profile(provider).is_some() && !(enabled && active == provider),
                    |row| row.child(frame("sync-reset-profile".into()).child(
                        small_button("sync-reset-profile")
                            .label("清除此预设已存配置")
                            .disabled(busy || self.probing)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.workspace.update(cx, |ws, cx| {
                                    ws.reset_saved_sync_profile(provider, window, cx)
                                });
                            })),
                    )),
                ))
            .children(feedback);

        let history = card("时间节点历史快照")
            .children(match &ws.sync_timeline_state {
                SyncTimelineState::Warning(msg) | SyncTimelineState::Error(msg) => Some(error_banner_el(msg.clone(), cx)),
                _ => None,
            })
            .when(ws.sync_timeline.is_empty(), |el| el.child(hint(match ws.sync_timeline_state {
                SyncTimelineState::Uninitialized => "点击「刷新历史快照」查看云端节点与本机保护点。",
                SyncTimelineState::Loading => "正在读取历史快照…",
                _ => "暂无可显示的历史快照。",
            })))
            .children(ws.sync_timeline.iter().enumerate().map(|(ix, item)| {
                let merge = item.source.clone();
                let rollback = item.source.clone();
                let label = item.label.clone();
                let merge_id = ("sync-find-missing", ix);
                let rollback_id = ("sync-rollback", ix);
                v_flex().w_full().min_w_0().gap_2().border_t_1().border_color(cx.theme().border).pt_2()
                    .child(div().text_xs().child(label.clone()))
                    .when(item.can_restore, |el| {
                        let merge_button = small_button(merge_id).label("合并找回缺失项").disabled(busy)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.last_error_from_save = false;
                                this.workspace.update(cx, |ws, cx| ws.restore_snapshot(merge.clone(), RestoreMode::MergeMissing, window, cx));
                                cx.notify();
                            }));
                        let rollback_button = small_button(rollback_id).label("完整回滚…").disabled(busy)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.last_error_from_save = false;
                                let ws = this.workspace.clone();
                                let source = rollback.clone();
                                open_confirm_dialog("完整回滚到此节点",
                                    format!("将自动备份此设备当前状态，并将已启用的数据范围整体还原至「{label}」。该节点之后新增的条目将被移除。"),
                                    "备份并完整回滚", window, cx,
                                    move |window, cx| ws.update(cx, |ws, cx| ws.restore_snapshot(source.clone(), RestoreMode::FullRollback, window, cx)));
                                cx.notify();
                            }));
                        el.child(if ix == 0 {
                            row().child(frame(merge_id.into()).child(merge_button))
                                .child(frame(rollback_id.into()).child(rollback_button))
                        } else {
                            row().child(merge_button).child(rollback_button)
                        })
                    })
            }));
        v_flex()
            .w_full()
            .min_w_0()
            .gap_4()
            .child(status)
            .child(auto)
            .child(service)
            .child(history)
    }
}

fn open_sync_ssh_key_modal(view: Entity<SyncSettingsView>, window: &mut Window, cx: &mut App) {
    let pem = cx.new(|cx| TextareaState::new(window, cx).placeholder("粘贴 OpenSSH / PEM 私钥"));
    let pass = cx.new(|cx| InputState::new(window, cx).masked(true));
    let error = Rc::new(RefCell::new(None::<String>));
    let [cancel, ok] = dialog_button_slots(
        ["sync-ssh-import-cancel".into(), "sync-ssh-import-ok".into()],
        window,
        cx,
    );
    let focus = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if focus.replace(false) {
            pem.focus_handle(cx).focus(window, cx);
        }
        let (file_input, file_error) = (pem.clone(), error.clone());
        let (pem, pass, save_error, view) =
            (pem.clone(), pass.clone(), error.clone(), view.clone());
        let file_button = small_button("sync-ssh-import-file")
            .label("从文件读取…")
            .on_click(move |_, window, cx| {
                let picker = cx.prompt_for_paths(PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: false,
                    prompt: Some("选择本机 SSH 私钥文件".into()),
                });
                let read = cx.background_executor().spawn(async move {
                    let path = picker.await??.and_then(|paths| paths.into_iter().next());
                    path.map(std::fs::read_to_string)
                        .transpose()
                        .map_err(anyhow::Error::from)
                });
                let input = file_input.clone();
                let error = file_error.clone();
                window
                    .spawn(cx, async move |cx| {
                        let result = read.await;
                        let _ = cx.update(|window, cx| {
                            match result {
                                Ok(Some(contents)) => {
                                    input.update(cx, |s, cx| s.set_value(contents, window, cx));
                                    *error.borrow_mut() = None;
                                }
                                Ok(None) => return,
                                Err(err) => {
                                    *error.borrow_mut() =
                                        Some(format!("读取 SSH 私钥文件失败：{err:#}"))
                                }
                            }
                            window.refresh();
                        });
                    })
                    .detach();
            });
        modal_shell(dialog, cx)
            .on_ok(|_, _, _| false)
            .title("导入同步专用 SSH 私钥")
            .w(px(480.))
            .child(
                dialog_body()
                    .children(
                        error
                            .borrow()
                            .as_ref()
                            .map(|msg| error_banner_el(msg.clone(), cx)),
                    )
                    .child(field_block(
                        "私钥内容（OpenSSH / PEM）",
                        Textarea::new(&pem).h(px(116.)),
                        cx,
                    ))
                    .child(file_button)
                    .child(field_block(
                        "私钥密码短语（选填）",
                        Input::new(&pass).mask_toggle(),
                        cx,
                    )),
            )
            .footer(
                modal_footer(cx)
                    .child(
                        bounds_frame(&cancel).child(
                            footer_button("sync-ssh-import-cancel")
                                .label("取消")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        ),
                    )
                    .child(
                        bounds_frame(&ok).child(
                            footer_button("sync-ssh-import-ok")
                                .primary()
                                .label("确认使用此私钥")
                                .on_click(move |_, window, cx| {
                                    let pem = Zeroizing::new(pem.read(cx).value().to_string());
                                    let pass = pass.read(cx).value();
                                    let pass = (!pass.is_empty())
                                        .then(|| Zeroizing::new(pass.to_string()));
                                    match inspect_private_key(
                                        &pem,
                                        pass.as_ref().map(|p| p.as_str()),
                                    ) {
                                        Ok(meta) => {
                                            view.update(cx, |v, cx| {
                                                v.set_ssh_key(pem, pass, meta);
                                                cx.notify();
                                            });
                                            window.close_dialog(cx);
                                        }
                                        Err(err) => {
                                            *save_error.borrow_mut() =
                                                Some(format!("请检查私钥格式或密码短语：{err:#}"));
                                            window.refresh();
                                        }
                                    }
                                }),
                        ),
                    ),
            )
    });
}

fn open_rotate_sync_password(workspace: Entity<MicaWorkspace>, window: &mut Window, cx: &mut App) {
    let input = cx.new(|cx| {
        InputState::new(window, cx)
            .masked(true)
            .placeholder("请输入新的同步主密码")
    });
    let first_focus = Cell::new(true);
    let submitting = Rc::new(Cell::new(false));
    let error_msg = Rc::new(RefCell::new(Option::<String>::None));
    let submit = {
        let submitting = submitting.clone();
        let error_msg = error_msg.clone();
        Rc::new(
            move |input: &Entity<InputState>, window: &mut Window, cx: &mut App| {
                if submitting.get() {
                    return;
                }
                let value = Zeroizing::new(input.read(cx).value().to_string());
                if value.trim().is_empty() {
                    *error_msg.borrow_mut() = Some("请填写新的同步主密码".into());
                    window.refresh();
                    return;
                }
                submitting.set(true);
                *error_msg.borrow_mut() = None;
                window.refresh();
                let submitting = submitting.clone();
                let error_msg = error_msg.clone();
                workspace.update(cx, |ws, cx| {
                    ws.rotate_sync_password(
                        value,
                        Some(Box::new(move |result, window, cx| {
                            submitting.set(false);
                            match result {
                                Ok(rev) => {
                                    window.close_dialog(cx);
                                    window.push_notification(
                                        Notification::success(format!(
                                            "同步主密码已更新（r{rev}）"
                                        )),
                                        cx,
                                    );
                                }
                                Err(err) => *error_msg.borrow_mut() = Some(err.to_string()),
                            }
                            window.refresh();
                        })),
                        window,
                        cx,
                    );
                });
            },
        )
    };
    {
        let submit = submit.clone();
        let error_msg = error_msg.clone();
        window
            .subscribe(&input, cx, move |input, event, window, cx| match event {
                InputEvent::PressEnter { .. } => submit(&input, window, cx),
                InputEvent::Change if error_msg.borrow_mut().take().is_some() => {
                    window.refresh();
                }
                _ => {}
            })
            .detach();
    }
    let [cancel_bounds, ok_bounds] = dialog_button_slots(
        ["sync-rotate-cancel".into(), "sync-rotate-ok".into()],
        window,
        cx,
    );
    window.open_dialog(cx, move |dialog, window, cx| {
        if first_focus.replace(false) {
            input.focus_handle(cx).focus(window, cx);
        }
        let is_submitting = submitting.get();
        let cancel = submitting.clone();
        let submit = submit.clone();
        let password = input.clone();
        modal_shell(dialog, cx)
            .on_ok(|_, _, _| false)
            .on_cancel(move |_, _, _| !cancel.get())
            .close_button(!is_submitting)
            .title("修改同步主密码")
            .w(px(440.))
            .child(
                dialog_body()
                    .children(
                        error_msg
                            .borrow()
                            .as_ref()
                            .map(|msg| error_banner_el(msg.clone(), cx)),
                    )
                    .child(field_block(
                        "新同步主密码",
                        Input::new(&input).mask_toggle(),
                        cx,
                    ))
                    .child(
                        div()
                            .text_xs()
                            .child("其他设备需要使用新主密码解锁。旧快照仍由旧密钥加密。"),
                    ),
            )
            .footer(
                modal_footer(cx)
                    .child(bounds_frame(&cancel_bounds).child(
                        footer_button("sync-rotate-cancel")
                            .label("取消")
                            .disabled(is_submitting)
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ))
                    .child(bounds_frame(&ok_bounds).child(
                        footer_button("sync-rotate-ok")
                            .primary()
                            .label(if is_submitting {
                                "正在修改…"
                            } else {
                                "修改主密码"
                            })
                            .disabled(is_submitting)
                            .on_click(move |_, window, cx| submit(&password, window, cx)),
                    )),
            )
    });
}

pub fn open_settings_modal(
    workspace: Entity<MicaWorkspace>,
    paths: AppPaths,
    window: &mut Window,
    cx: &mut App,
) {
    open_settings_modal_at(workspace, paths, SettingsTab::Themes, window, cx);
}

pub fn open_settings_modal_at(
    workspace: Entity<MicaWorkspace>,
    paths: AppPaths,
    initial_tab: SettingsTab,
    window: &mut Window,
    cx: &mut App,
) -> Rc<std::cell::OnceCell<Entity<SyncSettingsView>>> {
    let data_dir_display = paths.root_dir.display().to_string();
    let logs_dir_display = paths.logs_dir.display().to_string();
    let init_settings = workspace.read(cx).settings.clone();
    let active_page = Rc::new(Cell::new(initial_tab));
    let mode_filter = Rc::new(Cell::new(ThemeModeFilter::All));
    let category_filter: Rc<Cell<Option<ThemeCategory>>> = Rc::new(Cell::new(None));
    let theme_query = Rc::new(RefCell::new(String::new()));
    let tabs_focus = cx.focus_handle();
    let recorder = cx.new(|cx| ShortcutRecorder {
        workspace: workspace.clone(),
        recorder_focus: cx.focus_handle(),
        recording_action: None,
        status: "点击按键即可录制新组合键；录制中按 Backspace 置空，按 Esc 取消".into(),
    });
    let theme_search_in = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("搜索主题：Mica、Catppuccin、Tokyo Night、Dracula、Noctis...")
    });
    {
        let q_ref = theme_query.clone();
        workspace.update(cx, |_, cx| {
            cx.subscribe_in(&theme_search_in, window, move |_, state, ev, window, cx| {
                if matches!(ev, InputEvent::Change) {
                    *q_ref.borrow_mut() = state.read(cx).value().to_string();
                    window.refresh();
                }
            })
            .detach();
        });
    }
    let vscode_url_in = cx.new(|cx| {
        InputState::new(window, cx).placeholder(
            "粘贴 VS Code 插件地址或 ID，例如 https://marketplace.visualstudio.com/items?itemName=liviuschera.noctis",
        )
    });
    let vscode_fetching = Rc::new(Cell::new(false));
    let vscode_error: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let trigger_vscode_import: Rc<dyn Fn(&mut Window, &mut App)> = {
        let url_in = vscode_url_in.clone();
        let fetching = vscode_fetching.clone();
        let err_slot = vscode_error.clone();
        let ws = workspace.clone();
        Rc::new(move |window: &mut Window, cx: &mut App| {
            if fetching.get() {
                return;
            }
            let raw_input = url_in.read(cx).value().trim().to_string();
            if let Err(err) = parse_vscode_theme_source(&raw_input) {
                *err_slot.borrow_mut() = Some(format!("{err:#}"));
                window.refresh();
                return;
            }
            fetching.set(true);
            *err_slot.borrow_mut() = None;
            window.refresh();

            let fetching_done = fetching.clone();
            let err_done = err_slot.clone();
            let url_in_done = url_in.clone();
            let ws_done = ws.clone();
            ws.update(cx, |ws_ref, cx| {
                ws_ref.fetch_vscode_extension_themes(
                    raw_input,
                    window,
                    cx,
                    move |res, window, cx| {
                        fetching_done.set(false);
                        match res {
                            Ok(fetched) => {
                                url_in_done.update(cx, |st, cx| st.set_value("", window, cx));
                                if fetched.themes.len() == 1 {
                                    let commit_res = ws_done.update(cx, |w, cx| {
                                        w.commit_vscode_themes(
                                            &fetched.slug_prefix,
                                            &fetched.themes,
                                            window,
                                            cx,
                                        )
                                    });
                                    match commit_res {
                                        Ok(_) => {
                                            window.push_notification(
                                                Notification::success(format!(
                                                    "已从 {} 解析并导入主题「{}」",
                                                    fetched.source_label, fetched.themes[0].name
                                                )),
                                                cx,
                                            );
                                        }
                                        Err(e) => {
                                            *err_done.borrow_mut() = Some(format!("{e:#}"));
                                        }
                                    }
                                } else {
                                    open_vscode_variants_dialog(
                                        ws_done.clone(),
                                        fetched,
                                        window,
                                        cx,
                                    );
                                }
                            }
                            Err(err) => {
                                *err_done.borrow_mut() = Some(format!("{err:#}"));
                            }
                        }
                        window.refresh();
                    },
                );
            });
        })
    };
    {
        let submit_enter = trigger_vscode_import.clone();
        let err_clear = vscode_error.clone();
        workspace.update(cx, |_, cx| {
            cx.subscribe_in(&vscode_url_in, window, move |_, _, ev, window, cx| match ev {
                InputEvent::PressEnter { .. } => submit_enter(window, cx),
                InputEvent::Change if err_clear.borrow_mut().take().is_some() => {
                    window.refresh();
                }
                _ => {}
            })
            .detach();
        });
    }
    let selected_family =
        TerminalFont::resolve(&init_settings.font_family, init_settings.dark_mode, || {
            installed_font_names(cx)
        })
        .font
        .family;
    let fonts = font_choices(&selected_family, cx);
    let font_select = cx.new(|cx| {
        let mut state = SelectState::new(fonts, None, window, cx).searchable(true);
        state.set_selected_value(&selected_family, window, cx);
        state
    });
    workspace.update(cx, |_, cx| {
        cx.subscribe_in(&font_select, window, |ws, _, event, window, cx| {
            if let SelectEvent::Confirm(Some(family)) = event {
                ws.set_font_family(family.to_string(), cx);
                window.refresh();
            }
        })
        .detach();
    });

    let sync_view: Rc<std::cell::OnceCell<Entity<SyncSettingsView>>> =
        Rc::new(std::cell::OnceCell::new());
    if initial_tab == SettingsTab::Sync {
        let _ = sync_view
            .get_or_init(|| cx.new(|cx| SyncSettingsView::new(workspace.clone(), window, cx)));
    }
    let sync_view_content = sync_view.clone();
    let tab_bounds: [BoundsSlot; 4] = dialog_button_slots(
        std::array::from_fn(|ix| ("settings-page", ix).into()),
        window,
        cx,
    );
    let settings_content = move |content: DialogContent, window: &mut Window, cx: &mut App| {
        let pages = [
            (SettingsTab::Themes, "外观与主题", LucideIcon::Palette),
            (SettingsTab::General, "通用与终端", LucideIcon::Terminal),
            (SettingsTab::Shortcuts, "快捷键", LucideIcon::Keyboard),
            (SettingsTab::Sync, "数据云同步", LucideIcon::ShieldCheck),
        ];
        let current = active_page.get();
        let nav_style = ButtonCustomVariant::new(cx)
            .hover(cx.theme().list_hover)
            .active(cx.theme().sidebar_accent);
        let tabs = v_flex()
            .w(px(208.))
            .h_full()
            .flex_shrink_0()
            .px_3()
            .py_4()
            .gap_1()
            .bg(cx.theme().sidebar)
            .rounded_l(px(9.0))
            .border_r_1()
            .border_color(cx.theme().border)
            .track_focus(&tabs_focus)
            .child(
                div()
                    .px_3()
                    .pb_2()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(cx.theme().muted_foreground)
                    .child("偏好设置"),
            )
            .children(pages.map(|(tab, label, icon)| {
                let page = active_page.clone();
                let focus = tabs_focus.clone();
                let recorder = recorder.clone();
                let sync_view_nav = sync_view_content.clone();
                let ws_nav = workspace.clone();
                let button = Button::new(("settings-page", tab as usize))
                    .custom(nav_style)
                    .border_1()
                    .h(px(34.0))
                    .px_3()
                    .w_full()
                    .icon(icon)
                    .label(label)
                    .child(div().flex_1())
                    .selected(current == tab)
                    .on_click(move |_, window, cx| {
                        if tab == SettingsTab::Sync {
                            let _ = sync_view_nav.get_or_init(|| {
                                cx.new(|cx| SyncSettingsView::new(ws_nav.clone(), window, cx))
                            });
                        }
                        page.set(tab);
                        recorder.update(cx, |r, cx| {
                            r.recording_action = None;
                            cx.notify();
                        });
                        focus.focus(window, cx);
                        window.refresh();
                    });
                bounds_frame(&tab_bounds[tab as usize]).w_full().child(button)
            }));
        let (title, subtitle) = match current {
            SettingsTab::Themes => (
                "外观与主题",
                "定制深浅双模式终端配色、界面材质联动与外部主题方案",
            ),
            SettingsTab::General => (
                "通用与终端",
                "配置等宽字体度量、输出高亮、缓存行数与运行诊断",
            ),
            SettingsTab::Sync => ("数据云同步", "端到端加密同步主机、密钥、片段与主题配置，支持多端无损合并与时间点回滚"),
            SettingsTab::Shortcuts => ("快捷键", "管理工作区与终端全局快捷键绑定"),
        };
        let inset = if window.viewport_size().width < px(900.) {
            px(24.)
        } else {
            px(44.)
        };
        let right = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(cx.theme().popover)
            .rounded_r(px(9.0))
            .child(
                v_flex()
                    .flex_shrink_0()
                    .pl(inset)
                    .pr(px(52.0))
                    .pt(px(26.0))
                    .pb(px(16.0))
                    .gap_1()
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(subtitle),
                    ),
            );
        let body = v_flex()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .id(("settings-scroll", current as usize))
            .px(inset)
            .pb_6();
        let page = |page: AnyElement| {
            content.size_full().min_h_0().child(
                h_flex()
                    .size_full()
                    .min_h_0()
                    .items_start()
                    .child(tabs)
                    .child(right.child(body.child(page))),
            )
        };
        match current {
            SettingsTab::Sync => {
                let view = sync_view_content
                    .get_or_init(|| cx.new(|cx| SyncSettingsView::new(workspace.clone(), window, cx)));
                return page(view.clone().into_any_element());
            }
            SettingsTab::Shortcuts => return page(recorder.clone().into_any_element()),
            SettingsTab::Themes => {
                let cur = workspace.read(cx).settings.clone();
                let pack = ThemeRegistry::global().current();
                let dark_spec = pack.resolve(&cur.dark_theme, true);
                let light_spec = pack.resolve(&cur.light_theme, false);

                let short_theme_name = |name: &str| match name.char_indices().nth(12) {
                    Some((end, _)) => format!("{}…", &name[..end]),
                    None => name.to_string(),
                };
                let total_cnt = pack.themes.len();
                let dark_cnt = pack.themes.iter().filter(|t| t.dark).count();
                let light_cnt = total_cnt.saturating_sub(dark_cnt);
                let has_custom = pack
                    .themes
                    .iter()
                    .any(|t| t.category == ThemeCategory::Custom);

                let q = theme_query.borrow().trim().to_lowercase();
                let cur_mode_f = mode_filter.get();
                let cur_cat_f = category_filter.get();

                let filtered: Vec<&ThemeSpec> = pack
                    .themes
                    .iter()
                    .filter(|t| match cur_mode_f {
                        ThemeModeFilter::All => true,
                        ThemeModeFilter::Dark => t.dark,
                        ThemeModeFilter::Light => !t.dark,
                    })
                    .filter(|t| cur_cat_f.is_none_or(|cat| t.category == cat))
                    .filter(|t| {
                        if q.is_empty() {
                            return true;
                        }
                        t.name.to_lowercase().contains(&q)
                            || t.id.to_lowercase().contains(&q)
                            || t.subtitle.to_lowercase().contains(&q)
                            || t.badge.to_lowercase().contains(&q)
                            || t.category.label().to_lowercase().contains(&q)
                    })
                    .collect();

                let mut swatches = Vec::new();
                for (dark, label) in [(false, "浅色模式"), (true, "深色模式")] {
                    let cards: Vec<_> = filtered
                        .iter()
                        .filter(|s| s.dark == dark)
                        .map(|spec| {
                            render_theme_preview_card(
                                spec,
                                spec.id == dark_spec.id || spec.id == light_spec.id,
                                workspace.clone(),
                                cx,
                            )
                        })
                        .collect();
                    if !cards.is_empty() {
                        let section_label = if dark == cur.dark_mode {
                            format!("{label} — 当前生效")
                        } else {
                            label.to_string()
                        };
                        swatches.push(
                            v_flex()
                                .w_full()
                                .min_w_0()
                                .gap_2()
                                .child(settings_heading(section_label))
                                .child(
                                    h_flex()
                                        .w_full()
                                        .overflow_x_scrollbar()
                                        .id(("theme-swatches", dark as usize))
                                        .items_start()
                                        .gap_2()
                                        .pb_2()
                                        .children(cards),
                                ),
                        );
                    }
                }

                let ws_mode_dark = workspace.clone();
                let ws_mode_light = workspace.clone();
                let ws_tint = workspace.clone();
                let ws_import_theme = workspace.clone();
                let ws_reload_theme = workspace.clone();
                let themes_dir_open = paths.themes_dir.clone();

                let mut cat_options: Vec<(String, Option<ThemeCategory>, String)> = vec![(
                    "cat-all".to_string(),
                    None,
                    "全部分类".to_string(),
                )];
                for cat in ThemeCategory::BUILTIN_FILTERS {
                    cat_options.push((
                        format!("cat-{:?}", cat),
                        Some(cat),
                        cat.label().to_string(),
                    ));
                }
                if has_custom {
                    cat_options.push((
                        "cat-custom".to_string(),
                        Some(ThemeCategory::Custom),
                        ThemeCategory::Custom.label().to_string(),
                    ));
                }

                return page(
                        v_flex()
                            .gap_6()
                            .w_full()
                            .min_w_0()
                            .child(
                                v_flex().w_full().min_w_0()
                                    .flex_shrink_0()
                                    .child(settings_heading("主题偏好"))
                                    .child(
                                        h_flex()
                                            .py_3()
                                            .justify_between()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                v_flex()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(cx.theme().foreground)
                                                            .child("深浅双模式独立主题预设"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(
                                                                cx.theme().muted_foreground,
                                                            )
                                                            .child(
                                                                "分别记住深色与浅色主题，可在顶栏的工作区菜单中切换",
                                                            ),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        choice_button("slot-dark-btn", cur.dark_mode, cx)
                                                            .icon(LucideIcon::Moon)
                                                            .label(format!(
                                                                "深色 · {}",
                                                                short_theme_name(&dark_spec.name)
                                                            ))
                                                            .on_click(move |_, window, cx| {
                                                                ws_mode_dark.update(
                                                                    cx,
                                                                    |ws, cx| {
                                                                        ws.set_dark_mode(
                                                                            true, window, cx,
                                                                        )
                                                                    },
                                                                );
                                                                window.refresh();
                                                            }),
                                                    )
                                                    .child(
                                                        choice_button("slot-light-btn", !cur.dark_mode, cx)
                                                            .icon(LucideIcon::Sun)
                                                            .label(format!(
                                                                "浅色 · {}",
                                                                short_theme_name(&light_spec.name)
                                                            ))
                                                            .on_click(move |_, window, cx| {
                                                                ws_mode_light.update(
                                                                    cx,
                                                                    |ws, cx| {
                                                                        ws.set_dark_mode(
                                                                            false, window, cx,
                                                                        )
                                                                    },
                                                                );
                                                                window.refresh();
                                                            }),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .py_3()
                                            .border_t_1()
                                            .border_color(cx.theme().border)
                                            .justify_between()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                v_flex()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(cx.theme().foreground)
                                                            .child("界面材质随主题同步染色"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(
                                                                cx.theme().muted_foreground,
                                                            )
                                                            .child(
                                                                "让顶栏与侧边栏使用当前终端主题的配色",
                                                            ),
                                                    ),
                                            )
                                            .child(
                                                Switch::new("settings-tint-ui-theme").flex_shrink_0()
                                                    .checked(cur.tint_ui_with_theme)
                                                    .on_change(move |val, window, cx| {
                                                        ws_tint.update(cx, |ws, cx| {
                                                            ws.set_tint_ui_with_theme(
                                                                *val, window, cx,
                                                            );
                                                        });
                                                        window.refresh();
                                                    }),
                                            ),
                                    )
                                    .child({
                                        let active_spec = if cur.dark_mode {
                                            dark_spec.clone()
                                        } else {
                                            light_spec.clone()
                                        };
                                        let active_custom_file = pack
                                            .find_entry_by_theme_id(&active_spec.id)
                                            .map(|e| e.file_name.clone());
                                        let ws_new_custom = workspace.clone();
                                        let seed_for_new = active_spec.clone();
                                        let ws_export_cur = workspace.clone();

                                        h_flex()
                                            .py_3()
                                            .border_t_1()
                                            .border_color(cx.theme().border)
                                            .justify_between()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                v_flex()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(cx.theme().foreground)
                                                            .child(format!(
                                                                "自定义配色与导出（当前：{}）",
                                                                active_spec.name
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(
                                                                cx.theme().muted_foreground,
                                                            )
                                                            .child(
                                                                "可基于当前主题可视化调整全部画布与 ANSI 16 色，或将主题导出分享",
                                                            ),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .children(active_custom_file.map(|fname| {
                                                        let ws_edit = workspace.clone();
                                                        let edit_seed = active_spec.clone();
                                                        small_button("settings-edit-active-theme")
                                                            .secondary()
                                                            .icon(LucideIcon::Pencil)
                                                            .label("编辑当前配色…")
                                                            .on_click(move |_, window, cx| {
                                                                open_theme_editor_dialog(
                                                                    ws_edit.clone(),
                                                                    Some(fname.clone()),
                                                                    edit_seed.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            })
                                                    }))
                                                    .child(
                                                        small_button("settings-new-custom-theme")
                                                            .secondary()
                                                            .icon(LucideIcon::Palette)
                                                            .label("新建配色…")
                                                            .on_click(move |_, window, cx| {
                                                                open_theme_editor_dialog(
                                                                    ws_new_custom.clone(),
                                                                    None,
                                                                    seed_for_new.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            }),
                                                    )
                                                    .child(
                                                        small_button("settings-export-active-theme")
                                                            .secondary()
                                                            .icon(LucideIcon::Download)
                                                            .label("导出主题…")
                                                            .on_click(move |_, window, cx| {
                                                                ws_export_cur.update(
                                                                    cx,
                                                                    |ws, cx| {
                                                                        ws.export_active_theme(
                                                                            window, cx,
                                                                        );
                                                                    },
                                                                );
                                                            }),
                                                    ),
                                            )
                                    }),
                            )
                            .child(
                                v_flex()
                                    .flex_shrink_0()
                                    .gap_2()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div().min_w_0().flex_1().child(
                                                    Input::new(&theme_search_in)
                                                        .prefix(
                                                            Icon::new(LucideIcon::Search)
                                                                .xsmall()
                                                                .text_color(
                                                                    cx.theme().muted_foreground,
                                                                ),
                                                        )
                                                        .cleanable(true),
                                                ),
                                            )
                                            .child(
                                                h_flex().flex_shrink_0().gap_1().children(
                                                    [
                                                        (
                                                            "tm-all",
                                                            ThemeModeFilter::All,
                                                            format!("全部 ({total_cnt})"),
                                                        ),
                                                        (
                                                            "tm-dark",
                                                            ThemeModeFilter::Dark,
                                                            format!("深色 ({dark_cnt})"),
                                                        ),
                                                        (
                                                            "tm-light",
                                                            ThemeModeFilter::Light,
                                                            format!("浅色 ({light_cnt})"),
                                                        ),
                                                    ]
                                                    .into_iter()
                                                    .map(|(id, mf, lbl)| {
                                                        let mf_cell = mode_filter.clone();
                                                        choice_button(id, cur_mode_f == mf, cx)
                                                            .tab_stop(false)
                                                            .label(lbl)
                                                            .on_click(move |_, window, _| {
                                                                mf_cell.set(mf);
                                                                window.refresh();
                                                            })
                                                    }),
                                                ),
                                            ),
                                    )
                                    .child(
                                        h_flex().flex_wrap().gap_1p5().children(
                                            cat_options.into_iter().map(|(id, cat, lbl)| {
                                                let cat_cell = category_filter.clone();
                                                choice_button(SharedString::from(id), cur_cat_f == cat, cx)
                                                    .tab_stop(false)
                                                    .label(lbl)
                                                    .on_click(move |_, window, _| {
                                                        cat_cell.set(cat);
                                                        window.refresh();
                                                    })
                                            }),
                                        ),
                                    ),
                            )
                            .child(if swatches.is_empty() {
                                v_flex().w_full().min_w_0()
                                    .flex_shrink_0()
                                    .py_8()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("没有找到匹配的主题，请尝试更换搜索词或筛选条件"),
                                    )
                                    .into_any_element()
                            } else {
                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_shrink_0()
                                    .gap_6()
                                    .children(swatches)
                                    .into_any_element()
                            })
                            .child({
                                let is_vscode_loading = vscode_fetching.get();
                                let trigger_vs_btn = trigger_vscode_import.clone();
                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_shrink_0()
                                    .py_3()
                                    .gap_3()
                                    .child(
                                        v_flex()
                                            .w_full()
                                            .min_w_0()
                                            .gap_1p5()
                                            .child(settings_heading(
                                                "从 VS Code 插件解析配色 (Marketplace / Open VSX)",
                                            ))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(
                                                        "直接粘贴 VS Code 插件市场链接（如 marketplace.visualstudio.com/items?itemName=liviuschera.noctis）或 publisher.name 自动下载解析全部配色变体",
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .gap_2()
                                                    .items_center()
                                                    .child(
                                                        div().min_w_0().flex_1().child(
                                                            Input::new(&vscode_url_in)
                                                                .prefix(
                                                                    Icon::new(LucideIcon::Link)
                                                                        .xsmall()
                                                                        .text_color(
                                                                            cx.theme()
                                                                                .muted_foreground,
                                                                        ),
                                                                )
                                                                .cleanable(true),
                                                        ),
                                                    )
                                                    .child(
                                                        small_button("settings-import-vscode-url")
                                                            .primary()
                                                            .disabled(is_vscode_loading)
                                                            .label(if is_vscode_loading {
                                                                "正在解析…"
                                                            } else {
                                                                "解析导入"
                                                            })
                                                            .on_click(move |_, window, cx| {
                                                                trigger_vs_btn(window, cx);
                                                            }),
                                                    ),
                                            )
                                            .children(
                                                vscode_error
                                                    .borrow()
                                                    .as_ref()
                                                    .map(|msg| error_banner_el(msg.clone(), cx)),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .pt_2()
                                            .border_t_1()
                                            .border_color(cx.theme().border)
                                            .justify_between()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                v_flex()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .gap_0p5()
                                                    .child(settings_heading(
                                                        "本地主题文件管理 (Mica JSON / VS Code / Ghostty / iTerm2)",
                                                    ))
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(
                                                                cx.theme().muted_foreground,
                                                            )
                                                            .child(format!(
                                                                "内置 {} 款精选主题 · 已加载 {} 个自定义主题（兼容 .json、.vsix、.ghostty、.itermcolors）",
                                                                pack.builtin_count,
                                                                pack.loaded_custom_count()
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        small_button("settings-import-theme")
                                                            .secondary()
                                                            .icon(LucideIcon::Upload)
                                                            .label("导入文件…")
                                                            .on_click(move |_, window, cx| {
                                                                ws_import_theme.update(
                                                                    cx,
                                                                    |ws, cx| {
                                                                        ws.import_custom_themes(
                                                                            window, cx,
                                                                        )
                                                                    },
                                                                );
                                                            }),
                                                    )
                                                    .child(
                                                        small_button("settings-open-themes-dir")
                                                            .secondary()
                                                            .label("打开目录")
                                                            .on_click(move |_, window, cx| {
                                                                if let Err(err) =
                                                                    open_directory_in_file_manager(
                                                                        &themes_dir_open,
                                                                    )
                                                                {
                                                                    window.push_notification(
                                                                        Notification::error(err),
                                                                        cx,
                                                                    );
                                                                }
                                                            }),
                                                    )
                                                    .child(
                                                        small_button("settings-reload-themes")
                                                            .secondary()
                                                            .label("重载")
                                                            .on_click(move |_, window, cx| {
                                                                ws_reload_theme.update(
                                                                    cx,
                                                                    |ws, cx| {
                                                                        ws.reload_custom_themes(
                                                                            window, cx,
                                                                        )
                                                                    },
                                                                );
                                                            }),
                                                    ),
                                            ),
                                    )
                                    .children((!pack.custom_entries.is_empty()).then(|| {
                                        v_flex()
                                            .pt_1()
                                            .gap_1p5()
                                            .border_t_1()
                                            .border_color(cx.theme().border)
                                            .children(pack.custom_entries.iter().map(|entry| {
                                                let fname = entry.file_name.clone();
                                                let ws_rm = workspace.clone();
                                                let has_err = entry.error.is_some();
                                                let resolved_spec = entry
                                                    .theme_id
                                                    .as_deref()
                                                    .and_then(|tid| pack.get(tid).cloned());
                                                let subtitle = if let Some(ref err) = entry.error {
                                                    err.clone()
                                                } else {
                                                    let tname = entry
                                                        .theme_name
                                                        .as_deref()
                                                        .unwrap_or("自定义主题");
                                                    let mode_lbl = if entry.dark.unwrap_or(true) {
                                                        "深色"
                                                    } else {
                                                        "浅色"
                                                    };
                                                    format!("{tname} ({mode_lbl})")
                                                };
                                                h_flex()
                                                    .justify_between()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        v_flex()
                                                            .min_w_0()
                                                            .flex_1()
                                                            .child(
                                                                div()
                                                                    .truncate()
                                                                    .text_xs()
                                                                    .font_weight(FontWeight::MEDIUM)
                                                                    .text_color(
                                                                        cx.theme().foreground,
                                                                    )
                                                                    .child(
                                                                        entry.file_name.clone(),
                                                                    ),
                                                            )
                                                            .child(
                                                                div()
                                                                    .truncate()
                                                                    .text_xs()
                                                                    .text_color(if has_err {
                                                                        cx.theme().danger
                                                                    } else {
                                                                        cx.theme().muted_foreground
                                                                    })
                                                                    .child(subtitle),
                                                            ),
                                                    )
                                                    .child(
                                                        h_flex()
                                                            .flex_shrink_0()
                                                            .items_center()
                                                            .gap_1()
                                                            .children(resolved_spec.clone().map(
                                                                |spec_edit| {
                                                                    let ws_ed = workspace.clone();
                                                                    let ed_fname =
                                                                        entry.file_name.clone();
                                                                    Button::new(SharedString::from(
                                                                        format!(
                                                                            "edit-theme-{}",
                                                                            entry.file_name
                                                                        ),
                                                                    ))
                                                                    .ghost()
                                                                    .xsmall()
                                                                    .compact()
                                                                    .icon(LucideIcon::Pencil)
                                                                    .tooltip("编辑该主题配色")
                                                                    .on_click(
                                                                        move |_, window, cx| {
                                                                            open_theme_editor_dialog(
                                                                                ws_ed.clone(),
                                                                                Some(
                                                                                    ed_fname
                                                                                        .clone(),
                                                                                ),
                                                                                spec_edit.clone(),
                                                                                window,
                                                                                cx,
                                                                            );
                                                                        },
                                                                    )
                                                                },
                                                            ))
                                                            .children(resolved_spec.map(
                                                                |spec_exp| {
                                                                    let ws_ex = workspace.clone();
                                                                    Button::new(SharedString::from(
                                                                        format!(
                                                                            "export-theme-{}",
                                                                            entry.file_name
                                                                        ),
                                                                    ))
                                                                    .ghost()
                                                                    .xsmall()
                                                                    .compact()
                                                                    .icon(LucideIcon::Download)
                                                                    .tooltip("导出该主题文件")
                                                                    .on_click(
                                                                        move |_, window, cx| {
                                                                            ws_ex.update(
                                                                                cx,
                                                                                |ws, cx| {
                                                                                    ws.export_theme_spec(
                                                                                        spec_exp
                                                                                            .clone(),
                                                                                        window,
                                                                                        cx,
                                                                                    );
                                                                                },
                                                                            );
                                                                        },
                                                                    )
                                                                },
                                                            ))
                                                            .child(
                                                                Button::new(SharedString::from(
                                                                    format!(
                                                                        "rm-theme-{}",
                                                                        entry.file_name
                                                                    ),
                                                                ))
                                                                .ghost()
                                                                .xsmall()
                                                                .compact()
                                                                .icon(LucideIcon::Trash)
                                                                .tooltip("移除该主题文件")
                                                                .on_click(move |_, window, cx| {
                                                                    ws_rm.update(cx, |ws, cx| {
                                                                        ws.remove_custom_theme(
                                                                            &fname, window, cx,
                                                                        );
                                                                    });
                                                                }),
                                                            ),
                                                    )
                                            }))
                                    }))
                            }).into_any_element(),
                );
            }
            SettingsTab::General => {}
        }
        let cur = workspace.read(cx).settings.clone();
        let ws_dark = workspace.clone();
        let ws_fminus = workspace.clone();
        let ws_fplus = workspace.clone();
        let ws_follow = workspace.clone();
        let ws_copy_on_select = workspace.clone();
        let ws_cmd_blocks = workspace.clone();
        let ws_sem_hl = workspace.clone();
        let ws_code_hl = workspace.clone();
        let ws_overview = workspace.clone();
        let ws_syn_import = workspace.clone();
        let ws_syn_reload = workspace.clone();
        let syn_pack = SyntaxRegistry::global().current();
        let palette = TerminalPalette::for_theme_id(cur.active_theme_id(), cur.dark_mode);
        let preview_font =
            TerminalFont::resolve(&cur.font_family, palette.dark, || installed_font_names(cx));
        let preview = terminal_font_preview(&preview_font, cur.font_size, &palette, window, cx);

        page(
            v_flex()
                .w_full().min_w_0().gap_6()
                .child(
                    v_flex().w_full().min_w_0()
                        .flex_shrink_0()
                        .child(settings_heading("外观与字体"))
                        .child(
                                h_flex()
                                    .py_3()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .flex_1()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(cx.theme().foreground)
                                                    .child("深色外观模式"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child("同步切换窗口外观与终端深浅配色"),
                                            ),
                                    )
                                    .child(
                                        Switch::new("settings-dark-mode").flex_shrink_0()
                                            .checked(cur.dark_mode)
                                            .on_change(move |val, window, cx| {
                                                ws_dark.update(cx, |ws, cx| {
                                                    ws.set_dark_mode(*val, window, cx);
                                                });
                                                window.refresh();
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .py_3()
                                    .border_t_1()
                                    .border_color(cx.theme().border)
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(cx.theme().foreground)
                                            .child("默认终端字号"),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_shrink_0()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                small_button("settings-font-dec")
                                                    .secondary()
                                                    .label("-")
                                                    .on_click(move |_, window, cx| {
                                                        ws_fminus.update(cx, |ws, cx| {
                                                            ws.adjust_default_font_size(-1.0, cx)
                                                        });
                                                        window.refresh();
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .w(px(48.0))
                                                    .text_xs()
                                                    .text_color(cx.theme().foreground)
                                                    .child(format!("{} px", cur.font_size as i32)),
                                            )
                                            .child(
                                                small_button("settings-font-inc")
                                                    .secondary()
                                                    .label("+")
                                                    .on_click(move |_, window, cx| {
                                                        ws_fplus.update(cx, |ws, cx| {
                                                            ws.adjust_default_font_size(1.0, cx)
                                                        });
                                                        window.refresh();
                                                    }),
                                            ),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .py_3()
                                    .gap_2()
                                    .border_t_1()
                                    .border_color(cx.theme().border)
                                    .child(h_flex().items_center().justify_between().gap_2()
                                        .child(div().text_sm().font_weight(FontWeight::MEDIUM).child("终端等宽字体"))
                                        .child(Select::new(&font_select).w(px(260.)).menu_width(px(300.))
                                            .accessibility_label("终端等宽字体").search_placeholder("搜索字体")))
                                    .child(preview),
                            )
                            .child(
                                h_flex()
                                    .py_3()
                                    .border_t_1()
                                    .border_color(cx.theme().border)
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(cx.theme().foreground)
                                            .child("回滚缓存行数"),
                                    )
                                    .child(h_flex().flex_shrink_0().gap_1().children(
                                        [1500usize, 5000, 10000, 30000].into_iter().map(|lines| {
                                            let ws_sb = workspace.clone();
                                            choice_button(
                                                SharedString::from(format!("sb-{lines}")),
                                                cur.scrollback_lines == lines,
                                                cx,
                                            )
                                                .label(format!("{lines}"))
                                                .on_click(move |_, window, cx| {
                                                    ws_sb.update(cx, |ws, cx| {
                                                        ws.set_scrollback_lines(lines, cx)
                                                    });
                                                    window.refresh();
                                                })
                                        }),
                                    )),
                            ),
                    )
                    .child(
                        v_flex().w_full().min_w_0()
                            .flex_shrink_0()
                            .child(settings_heading("终端行为"))
                            .child(
                                h_flex()
                                    .py_3()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .flex_1()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(cx.theme().foreground)
                                                    .child("OSC 133 命令块分割"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child("命令间显示极淡分隔细线，报错/执行中在起始行标注状态"),
                                            ),
                                    )
                                    .child(
                                        Switch::new("settings-command-blocks").flex_shrink_0()
                                            .checked(cur.command_blocks)
                                            .on_change(move |val, window, cx| {
                                                ws_cmd_blocks.update(cx, |ws, cx| {
                                                    ws.set_command_blocks(*val, cx)
                                                });
                                                window.refresh();
                                            }),
                                    ),
                            )
                            .child(
                                h_flex().py_3().border_t_1().border_color(cx.theme().border)
                                    .justify_between().items_center().gap_2()
                                    .child(div().min_w_0().flex_1().text_sm().font_weight(FontWeight::MEDIUM).child("终端右键动作"))
                                    .child(h_flex().flex_shrink_0().gap_1().children([
                                        ("right-click-menu", RightClickAction::ContextMenu, "弹出菜单"),
                                        ("right-click-smart", RightClickAction::SmartCopyPaste, "智能复制粘贴"),
                                    ].into_iter().map(|(id, action, label)| {
                                        let ws = workspace.clone();
                                        choice_button(id, cur.right_click_action == action, cx)
                                            .tab_stop(false)
                                            .label(label)
                                            .on_click(move |_, window, cx| {
                                                ws.update(cx, |ws, cx| ws.set_right_click_action(action, cx));
                                                window.refresh();
                                            })
                                    }))),
                            )
                            .child(
                                h_flex().py_3().border_t_1().border_color(cx.theme().border)
                                    .justify_between().items_center().gap_2()
                                    .child(div().min_w_0().flex_1().text_sm().font_weight(FontWeight::MEDIUM).child("选中文本自动复制"))
                                    .child(Switch::new("copy-on-select").flex_shrink_0().checked(cur.copy_on_select)
                                        .on_change(move |enabled, window, cx| {
                                            ws_copy_on_select.update(cx, |ws, cx| ws.set_copy_on_select(*enabled, cx));
                                            window.refresh();
                                        })),
                            )
                            .child(
                                h_flex()
                                    .py_3()
                                    .border_t_1()
                                    .border_color(cx.theme().border)
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .flex_1()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(cx.theme().foreground)
                                                    .child("语义输出与命令行高亮"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child("高亮路径、URL (Ctrl+点击打开) 与命令参数"),
                                            ),
                                    )
                                    .child(
                                        Switch::new("settings-semantic-hl").flex_shrink_0()
                                            .checked(cur.semantic_highlighting)
                                            .on_change(move |val, window, cx| {
                                                ws_sem_hl.update(cx, |ws, cx| {
                                                    ws.set_semantic_highlighting(*val, cx)
                                                });
                                                window.refresh();
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .py_3()
                                    .border_t_1()
                                    .border_color(cx.theme().border)
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .flex_1()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(cx.theme().foreground)
                                                    .child("终端输出代码语法高亮"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child("对 cat / head / tail / diff 等纯文本输出自动多语言着色"),
                                            ),
                                    )
                                    .child(
                                        Switch::new("settings-code-hl").flex_shrink_0()
                                            .checked(cur.code_highlighting)
                                            .on_change(move |val, window, cx| {
                                                ws_code_hl.update(cx, |ws, cx| {
                                                    ws.set_code_highlighting(*val, cx)
                                                });
                                                window.refresh();
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .py_3()
                                    .border_t_1()
                                    .border_color(cx.theme().border)
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(cx.theme().foreground)
                                            .child("滚动条全局概览标记"),
                                    )
                                    .child(
                                        Switch::new("settings-overview-markers").flex_shrink_0()
                                            .checked(cur.overview_markers)
                                            .on_change(move |val, window, cx| {
                                                ws_overview.update(cx, |ws, cx| {
                                                    ws.set_overview_markers(*val, cx)
                                                });
                                                window.refresh();
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .py_3()
                                    .border_t_1()
                                    .border_color(cx.theme().border)
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(cx.theme().foreground)
                                            .child("SFTP 默认跟随终端目录"),
                                    )
                                    .child(
                                        Switch::new("settings-follow-cwd").flex_shrink_0()
                                            .checked(cur.follow_sftp_cwd)
                                            .on_change(move |val, window, cx| {
                                                ws_follow.update(cx, |ws, cx| {
                                                    ws.set_follow_sftp_cwd(*val, Some(window), cx)
                                                });
                                                window.refresh();
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        v_flex().w_full().min_w_0()
                            .flex_shrink_0()
                            .py_3()
                            .gap_2()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .flex_1()
                                            .gap_0p5()
                                            .child(
                                                settings_heading("多语言语法拓展库"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(format!(
                                                        "内置 {} 种语言 · 已生效 {} 个外部拓展（支持 .sublime-syntax / 简版 .tmLanguage.json）",
                                                        syn_pack.builtin_count,
                                                        syn_pack.loaded_custom_count()
                                                    )),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_shrink_0()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                small_button("settings-import-syntax")
                                                    .secondary()
                                                    .label("导入语法…")
                                                    .on_click(move |_, window, cx| {
                                                        ws_syn_import.update(cx, |ws, cx| {
                                                            ws.import_syntax_extensions(window, cx)
                                                        });
                                                    }),
                                            )
                                            .child({
                                                let syn_dir_open = paths.syntaxes_dir.clone();
                                                small_button("settings-open-syntaxes-dir")
                                                    .secondary()
                                                    .label("打开目录")
                                                    .on_click(move |_, window, cx| {
                                                        if let Err(err) = open_directory_in_file_manager(&syn_dir_open) {
                                                            window.push_notification(Notification::error(err), cx);
                                                        }
                                                    })
                                            })
                                            .child(
                                                small_button("settings-reload-syntaxes")
                                                    .secondary()
                                                    .label("重载")
                                                    .on_click(move |_, window, cx| {
                                                        ws_syn_reload.update(cx, |ws, cx| {
                                                            ws.reload_syntax_extensions(window, cx)
                                                        });
                                                    }),
                                            ),
                                    ),
                            )
                            .children(
                                (!syn_pack.custom_entries.is_empty()).then(|| {
                                    v_flex()
                                        .pt_1()
                                        .gap_1p5()
                                        .border_t_1()
                                        .border_color(cx.theme().border)
                                        .children(syn_pack.custom_entries.iter().map(|entry| {
                                            let fname = entry.file_name.clone();
                                            let ws_rm = workspace.clone();
                                            let subtitle = if let Some(ref err) = entry.error {
                                                err.clone()
                                            } else {
                                                let syn_label = entry
                                                    .syntax_name
                                                    .as_deref()
                                                    .unwrap_or("未知语法");
                                                let exts = if entry.extensions.is_empty() {
                                                    "按首行匹配".to_string()
                                                } else {
                                                    entry
                                                        .extensions
                                                        .iter()
                                                        .map(|e| format!(".{e}"))
                                                        .collect::<Vec<_>>()
                                                        .join(", ")
                                                };
                                                format!("{syn_label} ({exts})")
                                            };
                                            let has_err = entry.error.is_some();
                                            h_flex()
                                                .justify_between()
                                                .items_center()
                                                .gap_2()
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
                                                                .child(entry.file_name.clone()),
                                                        )
                                                        .child(
                                                            div()
                                                                .truncate()
                                                                .text_xs()
                                                                .text_color(if has_err {
                                                                    cx.theme().danger
                                                                } else {
                                                                    cx.theme().muted_foreground
                                                                })
                                                                .child(subtitle),
                                                        ),
                                                )
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "rm-syn-{}",
                                                        entry.file_name
                                                    )))
                                                    .flex_shrink_0()
                                                    .ghost()
                                                    .xsmall()
                                                    .compact()
                                                    .icon(LucideIcon::Trash)
                                                    .tooltip("移除该语法文件")
                                                    .on_click(move |_, window, cx| {
                                                        ws_rm.update(cx, |ws, cx| {
                                                            ws.remove_syntax_extension(
                                                                &fname, window, cx,
                                                            );
                                                        });
                                                    }),
                                                )
                                        }))
                                }),
                            ),
                    )
                    .child(
                        v_flex().w_full().min_w_0()
                            .flex_shrink_0()
                            .child(settings_heading("运行诊断"))
                            .child(
                                h_flex()
                                    .py_3()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .flex_1()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(cx.theme().foreground)
                                                    .child("开启调试日志"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child("默认关闭。开启后可在顶栏的工作区菜单中查看运行与诊断日志"),
                                            ),
                                    )
                                    .child({
                                        let ws = workspace.clone();
                                        Switch::new("settings-debug-logging")
                                            .flex_shrink_0()
                                            .accessibility_label("开启调试日志")
                                            .checked(cur.debug_logging)
                                            .on_change(move |enabled, window, cx| {
                                                if let Err(err) = ws.update(cx, |ws, cx| ws.set_debug_logging(*enabled, cx)) {
                                                    window.push_notification(Notification::error(format!("更新调试日志设置失败：{err:#}")), cx);
                                                }
                                                window.refresh();
                                            })
                                    }),
                            )
                            .children(cur.debug_logging.then(|| {
                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .py_3()
                                    .gap_1p5()
                                    .border_t_1()
                                    .border_color(cx.theme().border)
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .min_w_0()
                                            .justify_between()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .truncate()
                                                    .text_xs()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(cx.theme().foreground)
                                                    .child("Mica Term GPUI v0.2.0 · 运行与诊断日志"),
                                            )
                                            .child(
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child({
                                                        let paths_open = paths.clone();
                                                        small_button("settings-open-logs-dir")
                                                            .secondary()
                                                            .label("打开日志目录")
                                                            .on_click(move |_, window, cx| {
                                                                if let Err(err) = open_directory_in_file_manager(&paths_open.logs_dir) {
                                                                    window.push_notification(Notification::error(err), cx);
                                                                }
                                                            })
                                                    })
                                                    .child({
                                                        let paths_view = paths.clone();
                                                        small_button("settings-view-logs")
                                                            .secondary()
                                                            .label("查看运行日志")
                                                            .on_click(move |_, window, cx| {
                                                                window.close_dialog(cx);
                                                                open_logs_modal(
                                                                    paths_view.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            })
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .truncate()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(format!("数据与凭据目录：{data_dir_display}")),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .truncate()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(format!("运行与崩溃日志：{logs_dir_display}")),
                                    )
                            })),
                    ).into_any_element())
    };
    window.open_dialog(cx, move |dialog, window, cx| {
        let view = window.viewport_size();
        modal_shell(dialog, cx)
            .on_ok(|_, _, _| false)
            .centered()
            .w((view.width * 0.88).clamp(px(760.0), px(1080.0)))
            .h((view.height * 0.84).clamp(px(500.0), px(688.0)))
            .p_0()
            .overflow_hidden()
            .content(settings_content.clone())
    });
    sync_view
}

fn terminal_font_preview(
    font: &TerminalFont,
    size: f32,
    palette: &TerminalPalette,
    window: &Window,
    cx: &App,
) -> impl IntoElement {
    let metrics = font.measure(size, window.text_system());
    let height = metrics.cell_h * 3.0;
    let caption = format!(
        "{}  ·  {size:.0} px  ·  单元格 {:.1} × {:.1} px",
        font.font.family,
        f32::from(metrics.cell_w),
        f32::from(metrics.cell_h)
    );
    let regular_font = font.font.clone();
    let mut bold_font = regular_font.clone();
    bold_font.weight = font.tuning.bold_weight;
    let fg = rgb_to_hsla(palette.foreground, 1.0);
    let prompt = rgb_to_hsla(palette.ansi[2], 1.0);
    let path_fg = rgb_to_hsla(palette.ansi[6], 1.0);
    v_flex()
        .gap_1()
        .w_full()
        .min_w_0()
        .px_2p5()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .overflow_hidden()
        .bg(rgb_to_hsla(palette.background, 1.0))
        .child(
            div()
                .w_full()
                .truncate()
                .text_xs()
                .text_color(fg)
                .child(caption),
        )
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, (), window, cx| {
                    for (row, col, sample, wide, bold, color) in [
                        (0, 0, "mica@prod", false, true, prompt),
                        (0, 9, ":~/src", false, false, path_fg),
                        (0, 15, "$ ls -lh", false, false, fg),
                        (1, 0, "0O 1lI {} []", false, false, fg),
                        (1, 12, "│ != -> 1234567890", false, false, fg),
                        (2, 0, "中文等宽对齐", true, false, fg),
                        (2, 12, "│ grid ─┬─┘", false, false, path_fg),
                    ] {
                        let run = TextRun {
                            len: sample.len(),
                            font: if bold {
                                bold_font.clone()
                            } else {
                                regular_font.clone()
                            },
                            color,
                            ..Default::default()
                        };
                        let line = window.text_system().shape_line(
                            sample.into(),
                            metrics.font_size,
                            &[run],
                            Some(metrics.advance(wide)),
                        );
                        let origin = metrics.text_origin(
                            bounds.origin.x + metrics.cell_w * col as f32,
                            bounds.origin.y + metrics.cell_h * row as f32,
                            wide,
                        );
                        let _ =
                            line.paint(origin, metrics.cell_h, TextAlign::Left, None, window, cx);
                    }
                },
            )
            .w_full()
            .h(height),
        )
}

pub fn open_logs_modal(paths: AppPaths, window: &mut Window, cx: &mut App) {
    let initial_text = read_recent_logs(&paths, 48 * 1024);
    let log_area = cx.new(|cx| {
        let mut s = TextareaState::new(window, cx);
        s.set_value(initial_text, window, cx);
        s
    });
    let logs_dir_str = paths.logs_dir.display().to_string();

    window.open_dialog(cx, move |dialog, _, cx| {
        let area_view = log_area.clone();
        let area_refresh = log_area.clone();
        let area_copy = log_area.clone();
        let paths_refresh = paths.clone();
        let paths_dir = paths.clone();

        modal_shell(dialog, cx)
            .title("运行与崩溃诊断日志")
            .w(px(720.0))
            .child(
                dialog_body()
                    .child(
                        macos_inset_group(cx)
                            .px_3()
                            .py_2()
                            .gap_0p5()
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(cx.theme().foreground)
                                    .child(format!("日志文件夹：{logs_dir_str}")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(
                                        "提示：mica-term.log 记录实时运行与 SSH 握手日志；crash.log 记录异常与底层崩溃堆栈。命令行附加 --console 可实时输出。",
                                    ),
                            ),
                    )
                    .child(Textarea::new(&area_view).h(px(340.0))),
            )
            .footer(
                modal_footer(cx)
                    .child(
                        footer_button("logs-refresh-btn")
                            .secondary()
                            .label("刷新")
                            .on_click(move |_, window, cx| {
                                let fresh = read_recent_logs(&paths_refresh, 48 * 1024);
                                area_refresh.update(cx, |st, cx| st.set_value(fresh, window, cx));
                                window.refresh();
                            }),
                    )
                    .child(
                        footer_button("logs-copy-btn")
                            .secondary()
                            .label("复制日志")
                            .on_click(move |_, _, cx| {
                                let content = area_copy.read(cx).value().to_string();
                                cx.write_to_clipboard(ClipboardItem::new_string(content));
                            }),
                    )
                    .child(
                        footer_button("logs-open-dir-btn")
                            .secondary()
                            .label("打开日志目录")
                            .on_click(move |_, window, cx| {
                                if let Err(err) = open_directory_in_file_manager(&paths_dir.logs_dir) {
                                    window.push_notification(Notification::error(err), cx);
                                }
                            }),
                    )
                    .child(
                        footer_button("logs-close-btn")
                            .primary()
                            .label("关闭")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
    });
}
