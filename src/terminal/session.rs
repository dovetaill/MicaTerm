//! GPUI Entity managing a single terminal session (Local PTY or Remote SSH).

use std::sync::Arc;
use std::time::Duration;

use alacritty_terminal::grid::Scroll;
use alacritty_terminal::index::Side;
use alacritty_terminal::term::TermMode;
use gpui_kit::{ClipboardItem, Context, EventEmitter};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};

use crate::domain::ResolvedSshConfig;
use crate::sftp::SftpService;
use crate::ssh::{KnownHostsStore, SshClientSession, SshSessionEvent};
use crate::terminal::{
    AlacrittyTerminalEngine, EngineSideEffect, LocalPtyBackend, LocalPtyEvent, MouseReportKind,
    SemanticOptions, TerminalPalette, TerminalRenderSnapshot, encode_keystroke,
    encode_mouse_report, encode_paste,
};

#[derive(Clone)]
pub enum SessionKind {
    LocalShell,
    Ssh {
        config: Box<ResolvedSshConfig>,
        known_hosts: KnownHostsStore,
    },
}

pub struct HostKeyPrompt {
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    pub openssh_key: String,
    pub decision_tx: Option<oneshot::Sender<bool>>,
}

pub enum SessionPhase {
    Connecting(String),
    AwaitingHostKey(HostKeyPrompt),
    Connected,
    Disconnected(Option<String>),
    Error(String),
}

#[derive(Clone)]
pub enum SessionEntityEvent {
    TitleChanged(String),
    RemoteCwdChanged,
    PhaseChanged,
}

enum ActiveBackend {
    None,
    Local(LocalPtyBackend),
    Ssh(SshClientSession),
}

pub struct TerminalSessionEntity {
    pub id: String,
    pub title: String,
    pub kind: SessionKind,
    pub phase: SessionPhase,
    pub font_size: f32,
    pub search_open: bool,
    pub search_query: String,
    engine: AlacrittyTerminalEngine,
    backend: ActiveBackend,
    sftp: Option<SftpService>,
    pub conn_epoch: u64,
    local_shell_name: String,
    local_cwd: Option<String>,
    local_home_dir: Option<String>,
    local_windows_style: bool,
    remote_cwd: Option<String>,
    sftp_cwd: Option<String>,
    remote_cwd_seq: u64,
    sftp_synced_cwd_seq: u64,
    tokio_handle: tokio::runtime::Handle,
}

const LOCAL_TAB_PATH_MAX_CHARS: usize = 12;

fn encode_command_snippet(command: &str, auto_enter: bool, mode: TermMode) -> Vec<u8> {
    let mut bytes = encode_paste(command, mode);
    if auto_enter && !bytes.ends_with(b"\r") {
        bytes.push(b'\r');
    }
    bytes
}

fn strip_non_root_separator(path: &str, windows_style: bool) -> String {
    let trimmed = path.trim();
    if windows_style {
        crate::terminal::semantic::normalize_windows_display_path(trimmed)
            .unwrap_or_else(|| trimmed.to_owned())
    } else if trimmed.len() > 1 {
        trimmed.trim_end_matches('/').to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn paths_match_home(cwd: &str, home: &str, windows_style: bool) -> bool {
    let a = strip_non_root_separator(cwd, windows_style);
    let b = strip_non_root_separator(home, windows_style);
    if windows_style {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

/// Formats `(pane_title, tab_title)` for a local shell session from a single source of truth:
/// - Home directory -> `<shell> ~` in both pane header and tab pill.
/// - Other directories -> `<shell> <full_path>` in pane header; `<shell> <first_12_chars>...` in tab pill when `> 12` chars.
pub fn format_local_shell_titles(
    shell_name: &str,
    cwd: Option<&str>,
    home_dir: Option<&str>,
    windows_style: bool,
) -> (String, String) {
    let shell = match shell_name.trim() {
        "" => "shell",
        s => s,
    };
    let Some(raw_cwd) = cwd.map(str::trim).filter(|s| !s.is_empty()) else {
        return (shell.to_owned(), shell.to_owned());
    };
    let clean_cwd = strip_non_root_separator(raw_cwd, windows_style);
    if home_dir
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .is_some_and(|home| paths_match_home(&clean_cwd, home, windows_style))
    {
        let home_label = format!("{shell} ~");
        return (home_label.clone(), home_label);
    }

    let pane_title = format!("{shell} {clean_cwd}");
    let mut chars = clean_cwd.chars();
    let head: String = chars.by_ref().take(LOCAL_TAB_PATH_MAX_CHARS).collect();
    let tab_path = if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    };
    let tab_title = format!("{shell} {tab_path}");
    (pane_title, tab_title)
}

impl EventEmitter<SessionEntityEvent> for TerminalSessionEntity {}

impl TerminalSessionEntity {
    pub fn new_local(
        title: impl Into<String>,
        font_size: f32,
        scrollback_lines: usize,
        tokio_handle: tokio::runtime::Handle,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            id: uuid::Uuid::new_v4().to_string(),
            title: title.into(),
            kind: SessionKind::LocalShell,
            phase: SessionPhase::Connecting("正在启动本地终端...".into()),
            font_size,
            search_open: false,
            search_query: String::new(),
            engine: AlacrittyTerminalEngine::new(28, 100, scrollback_lines),
            backend: ActiveBackend::None,
            sftp: None,
            conn_epoch: 0,
            local_shell_name: "shell".to_string(),
            local_cwd: None,
            local_home_dir: None,
            local_windows_style: cfg!(target_os = "windows"),
            remote_cwd: None,
            sftp_cwd: None,
            remote_cwd_seq: 0,
            sftp_synced_cwd_seq: 0,
            tokio_handle,
        };
        this.engine.is_windows_local_pty = cfg!(target_os = "windows");
        this.engine.windows_paths = cfg!(target_os = "windows");
        this.start_backend(cx);
        this
    }

    pub fn new_ssh(
        config: ResolvedSshConfig,
        known_hosts: KnownHostsStore,
        font_size: f32,
        scrollback_lines: usize,
        tokio_handle: tokio::runtime::Handle,
        cx: &mut Context<Self>,
    ) -> Self {
        let title = config.name.clone();
        let mut this = Self {
            id: uuid::Uuid::new_v4().to_string(),
            title,
            kind: SessionKind::Ssh {
                config: Box::new(config),
                known_hosts,
            },
            phase: SessionPhase::Connecting("正在初始化 SSH 会话...".into()),
            font_size,
            search_open: false,
            search_query: String::new(),
            engine: AlacrittyTerminalEngine::new(28, 100, scrollback_lines),
            backend: ActiveBackend::None,
            sftp: None,
            conn_epoch: 0,
            local_shell_name: String::new(),
            local_cwd: None,
            local_home_dir: None,
            local_windows_style: false,
            remote_cwd: None,
            sftp_cwd: None,
            remote_cwd_seq: 0,
            sftp_synced_cwd_seq: 0,
            tokio_handle,
        };
        this.start_backend(cx);
        this
    }

    pub fn pane_title(&self) -> String {
        match &self.kind {
            SessionKind::LocalShell => {
                format_local_shell_titles(
                    &self.local_shell_name,
                    self.local_cwd.as_deref(),
                    self.local_home_dir.as_deref(),
                    self.local_windows_style,
                )
                .0
            }
            SessionKind::Ssh { config, .. } => config.name.clone(),
        }
    }

    pub fn tab_title(&self) -> String {
        match &self.kind {
            SessionKind::LocalShell => {
                format_local_shell_titles(
                    &self.local_shell_name,
                    self.local_cwd.as_deref(),
                    self.local_home_dir.as_deref(),
                    self.local_windows_style,
                )
                .1
            }
            SessionKind::Ssh { config, .. } => config.name.clone(),
        }
    }

    pub fn is_ssh(&self) -> bool {
        matches!(self.kind, SessionKind::Ssh { .. })
    }

    pub fn viewport_rows(&self) -> usize {
        self.engine.dimensions().0
    }

    pub fn sftp_service(&self) -> Option<SftpService> {
        self.sftp.clone()
    }

    pub fn remote_cwd(&self) -> Option<&str> {
        self.remote_cwd.as_deref()
    }

    pub fn sftp_directory(&self, follow: bool) -> Option<&str> {
        if follow && self.remote_cwd_seq != self.sftp_synced_cwd_seq {
            self.remote_cwd()
        } else {
            self.sftp_cwd.as_deref().or(self.remote_cwd())
        }
    }

    pub fn remember_sftp_directory(&mut self, path: String) {
        self.sftp_cwd = Some(path);
        self.sftp_synced_cwd_seq = self.remote_cwd_seq;
    }

    pub fn endpoint_subtitle(&self) -> String {
        match &self.kind {
            SessionKind::LocalShell => "本地 Shell".to_string(),
            SessionKind::Ssh { config, .. } => {
                format!("{}@{}:{}", config.user, config.host, config.port)
            }
        }
    }

    pub fn ssh_host_id(&self) -> Option<&str> {
        match &self.kind {
            SessionKind::Ssh { config, .. } => config.host_id.as_deref(),
            SessionKind::LocalShell => None,
        }
    }

    pub fn replace_ssh_config(&mut self, config: ResolvedSshConfig) {
        if let SessionKind::Ssh { config: previous, .. } = &mut self.kind {
            self.title.clone_from(&config.name);
            **previous = config;
        }
    }

    pub fn reconnect(&mut self, scrollback_lines: usize, cx: &mut Context<Self>) {
        let (rows, cols) = self.engine.dimensions();
        self.engine = AlacrittyTerminalEngine::new(rows, cols, scrollback_lines);
        self.engine.is_windows_local_pty = cfg!(target_os = "windows") && !self.is_ssh();
        self.engine.windows_paths = cfg!(target_os = "windows") && !self.is_ssh();
        self.sftp = None;
        self.local_cwd = None;
        self.remote_cwd = None;
        self.sftp_cwd = None;
        self.remote_cwd_seq = 0;
        self.sftp_synced_cwd_seq = 0;
        self.start_backend(cx);
        cx.emit(SessionEntityEvent::TitleChanged(self.tab_title()));
        cx.emit(SessionEntityEvent::PhaseChanged);
        cx.notify();
    }

    pub fn respond_host_key(&mut self, trust: bool, cx: &mut Context<Self>) {
        if let SessionPhase::AwaitingHostKey(prompt) = &mut self.phase
            && let Some(tx) = prompt.decision_tx.take()
        {
            let _ = tx.send(trust);
            if trust {
                self.phase = SessionPhase::Connecting("已信任主机密钥，继续认证中...".into());
            } else {
                self.phase =
                    SessionPhase::Disconnected(Some("已取消连接（拒绝未知主机密钥）".into()));
            }
            cx.emit(SessionEntityEvent::PhaseChanged);
            cx.notify();
        }
    }

    fn start_backend(&mut self, cx: &mut Context<Self>) {
        self.conn_epoch += 1;
        let (rows, cols) = self.engine.dimensions();
        match self.kind.clone() {
            SessionKind::LocalShell => {
                let (tx, rx) = mpsc::unbounded_channel::<LocalPtyEvent>();
                match LocalPtyBackend::spawn(rows as u16, cols as u16, None, tx) {
                    Ok(spawned) => {
                        self.local_shell_name = spawned.shell_name;
                        self.local_home_dir = spawned
                            .home_dir
                            .map(|p| p.to_string_lossy().into_owned());
                        self.local_cwd = spawned
                            .initial_cwd
                            .map(|p| p.to_string_lossy().into_owned());
                        if !self.local_windows_style {
                            self.engine
                                .set_remote_home_dir(self.local_home_dir.clone());
                        }
                        self.title = self.tab_title();
                        self.backend = ActiveBackend::Local(spawned.backend);
                        self.phase = SessionPhase::Connected;
                        self.spawn_local_pump(rx, cx);
                    }
                    Err(err) => {
                        self.phase = SessionPhase::Error(format!("{err:#}"));
                    }
                }
            }
            SessionKind::Ssh {
                config,
                known_hosts,
            } => {
                let (tx, rx) = mpsc::unbounded_channel::<SshSessionEvent>();
                let ssh = SshClientSession::connect_in_runtime(
                    &self.tokio_handle,
                    *config,
                    known_hosts,
                    rows as u16,
                    cols as u16,
                    tx,
                );
                self.backend = ActiveBackend::Ssh(ssh);
                self.phase = SessionPhase::Connecting("正在准备建立连接...".into());
                self.spawn_ssh_pump(rx, cx);
            }
        }
    }

    fn spawn_local_pump(
        &self,
        mut rx: mpsc::UnboundedReceiver<LocalPtyEvent>,
        cx: &mut Context<Self>,
    ) {
        let shared_rx = Arc::new(Mutex::new(Vec::<LocalPtyEvent>::new()));
        let epoch = self.conn_epoch;
        let collector = Arc::clone(&shared_rx);
        let (wake_tx, mut wake_rx) = smol_wakeup_channel();

        self.tokio_handle.spawn(async move {
            while let Some(ev) = rx.recv().await {
                collector.lock().push(ev);
                let _ = wake_tx.try_send(());
            }
            let _ = wake_tx.try_send(());
        });

        cx.spawn(async move |weak, cx| {
            while wake_rx.recv().await.is_ok() {
                cx.background_executor()
                    .timer(Duration::from_millis(4))
                    .await;
                let batch = std::mem::take(&mut *shared_rx.lock());
                if batch.is_empty() {
                    continue;
                }
                let alive = weak.update(cx, |this, cx| {
                    if this.conn_epoch != epoch {
                        return false;
                    }
                    for ev in batch {
                        match ev {
                            LocalPtyEvent::Output(bytes) => {
                                this.apply_output_bytes(&bytes, cx);
                            }
                            LocalPtyEvent::Exited(code) => {
                                let msg = code.map(|c| format!("本地进程已退出 (code {c})"));
                                this.phase = SessionPhase::Disconnected(msg);
                                cx.emit(SessionEntityEvent::PhaseChanged);
                            }
                            LocalPtyEvent::Error(err) => {
                                this.phase = SessionPhase::Error(err);
                                cx.emit(SessionEntityEvent::PhaseChanged);
                            }
                        }
                    }
                    cx.notify();
                    true
                });
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn spawn_ssh_pump(
        &self,
        mut rx: mpsc::UnboundedReceiver<SshSessionEvent>,
        cx: &mut Context<Self>,
    ) {
        let shared_rx = Arc::new(Mutex::new(Vec::<SshSessionEvent>::new()));
        let epoch = self.conn_epoch;
        let collector = Arc::clone(&shared_rx);
        let (wake_tx, mut wake_rx) = smol_wakeup_channel();

        self.tokio_handle.spawn(async move {
            while let Some(ev) = rx.recv().await {
                collector.lock().push(ev);
                let _ = wake_tx.try_send(());
            }
            let _ = wake_tx.try_send(());
        });

        cx.spawn(async move |weak, cx| {
            while wake_rx.recv().await.is_ok() {
                cx.background_executor()
                    .timer(Duration::from_millis(4))
                    .await;
                let batch = std::mem::take(&mut *shared_rx.lock());
                if batch.is_empty() {
                    continue;
                }
                let alive = weak.update(cx, |this, cx| {
                    if this.conn_epoch != epoch {
                        return false;
                    }
                    for ev in batch {
                        match ev {
                            SshSessionEvent::Step(step) => {
                                this.phase = SessionPhase::Connecting(step);
                                cx.emit(SessionEntityEvent::PhaseChanged);
                            }
                            SshSessionEvent::HostKeyPrompt(prompt) => {
                                this.phase = SessionPhase::AwaitingHostKey(HostKeyPrompt {
                                    host: prompt.host,
                                    port: prompt.port,
                                    fingerprint: prompt.fingerprint,
                                    openssh_key: prompt.openssh_key,
                                    decision_tx: Some(prompt.decision_tx),
                                });
                                cx.emit(SessionEntityEvent::PhaseChanged);
                            }
                            SshSessionEvent::Connected {
                                sftp,
                                initial_dir,
                            } => {
                                tracing::info!(session_id = %this.id, ?initial_dir, "SSH 终端会话已进入 Connected 状态");
                                this.phase = SessionPhase::Connected;
                                this.sftp = Some(sftp);
                                this.remote_cwd = initial_dir;
                                if this.remote_cwd.is_some() {
                                    this.remote_cwd_seq += 1;
                                }
                                cx.emit(SessionEntityEvent::PhaseChanged);
                            }
                            SshSessionEvent::RemoteHomeResolved { initial_dir, home_dir } => {
                                this.engine.set_remote_home_dir(Some(home_dir));
                                if this.remote_cwd.is_none() {
                                    this.remote_cwd = Some(initial_dir);
                                    this.remote_cwd_seq += 1;
                                    cx.emit(SessionEntityEvent::RemoteCwdChanged);
                                }
                                cx.emit(SessionEntityEvent::PhaseChanged);
                            }
                            SshSessionEvent::Output(bytes) => {
                                this.apply_output_bytes(&bytes, cx);
                            }
                            SshSessionEvent::Disconnected(reason) => {
                                tracing::info!(session_id = %this.id, ?reason, "SSH 终端会话已断开");
                                this.sftp = None;
                                this.phase = SessionPhase::Disconnected(reason);
                                cx.emit(SessionEntityEvent::PhaseChanged);
                            }
                            SshSessionEvent::Error(err) => {
                                tracing::warn!(session_id = %this.id, error = %err, "SSH 终端会话错误");
                                this.sftp = None;
                                this.phase = SessionPhase::Error(err);
                                cx.emit(SessionEntityEvent::PhaseChanged);
                            }
                        }
                    }
                    cx.notify();
                    true
                });
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn apply_output_bytes(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        let effects = self.engine.feed_bytes(bytes);
        for effect in effects {
            match effect {
                EngineSideEffect::PtyReply(reply) => self.write_raw(reply),
                EngineSideEffect::TitleChanged(_) => {
                    // Local shell titles are derived deterministically from (shell_name, local_cwd)
                    // rather than raw ConPTY `.exe` or arbitrary window title strings.
                }
                EngineSideEffect::ClipboardStore(text) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                EngineSideEffect::CurrentDirChanged(dir) => match self.kind {
                    SessionKind::LocalShell => {
                        if self.local_cwd.as_ref() != Some(&dir) {
                            self.local_cwd = Some(dir);
                            self.title = self.tab_title();
                            cx.emit(SessionEntityEvent::TitleChanged(self.title.clone()));
                        }
                    }
                    SessionKind::Ssh { .. } => {
                        if self.remote_cwd.as_ref() != Some(&dir) {
                            self.remote_cwd = Some(dir);
                            self.remote_cwd_seq += 1;
                            cx.emit(SessionEntityEvent::RemoteCwdChanged);
                        }
                    }
                },
                EngineSideEffect::Bell => {}
            }
        }
    }

    pub fn write_raw(&self, bytes: Vec<u8>) {
        match &self.backend {
            ActiveBackend::Local(pty) => pty.write(bytes),
            ActiveBackend::Ssh(ssh) => ssh.write(bytes),
            ActiveBackend::None => {}
        }
    }

    pub fn send_ime_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if text.is_empty() || !matches!(self.phase, SessionPhase::Connected) {
            return;
        }
        if self.engine.display_offset() > 0 {
            self.engine.scroll(Scroll::Bottom);
        }
        self.engine.clear_selection();
        self.write_raw(text.as_bytes().to_vec());
        cx.notify();
    }

    pub fn handle_keystroke(&mut self, ks: &gpui_kit::Keystroke, cx: &mut Context<Self>) -> bool {
        if !matches!(self.phase, SessionPhase::Connected) {
            return false;
        }
        let mode = self.engine.mode();
        if let Some(bytes) = encode_keystroke(ks, mode) {
            if self.engine.display_offset() > 0 {
                self.engine.scroll(Scroll::Bottom);
            }
            self.engine.clear_selection();
            self.write_raw(bytes);
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn send_paste(&mut self, text: &str, cx: &mut Context<Self>) {
        if text.is_empty() || !matches!(self.phase, SessionPhase::Connected) {
            return;
        }
        let bytes = encode_paste(text, self.engine.mode());
        if self.engine.display_offset() > 0 {
            self.engine.scroll(Scroll::Bottom);
        }
        self.write_raw(bytes);
        cx.notify();
    }

    pub fn send_command_snippet(
        &mut self,
        command: &str,
        auto_enter: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if command.is_empty() || !matches!(self.phase, SessionPhase::Connected) {
            return false;
        }
        self.write_raw(encode_command_snippet(
            command,
            auto_enter,
            self.engine.mode(),
        ));
        cx.notify();
        true
    }

    pub fn clear_screen(&mut self, cx: &mut Context<Self>) {
        if self.engine.display_offset() > 0 {
            self.engine.scroll(Scroll::Bottom);
        }
        self.write_raw(vec![0x0c]);
        cx.notify();
    }

    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.engine.clear_selection();
        cx.notify();
    }

    pub fn resize_grid(&mut self, rows: usize, cols: usize, cx: &mut Context<Self>) {
        if self.engine.resize(rows, cols) {
            match &self.backend {
                ActiveBackend::Local(pty) => pty.resize(rows as u16, cols as u16),
                ActiveBackend::Ssh(ssh) => ssh.resize(rows as u16, cols as u16),
                ActiveBackend::None => {}
            }
            cx.notify();
        }
    }

    pub fn scroll_lines(&mut self, delta: i32, cx: &mut Context<Self>) {
        let mode = self.engine.mode();
        if mode.contains(alacritty_terminal::term::TermMode::ALT_SCREEN)
            && mode.contains(alacritty_terminal::term::TermMode::ALTERNATE_SCROLL)
            && !mode.intersects(alacritty_terminal::term::TermMode::MOUSE_MODE)
        {
            let seq: &[u8] = if delta > 0 {
                if mode.contains(alacritty_terminal::term::TermMode::APP_CURSOR) {
                    b"\x1bOA"
                } else {
                    b"\x1b[A"
                }
            } else if mode.contains(alacritty_terminal::term::TermMode::APP_CURSOR) {
                b"\x1bOB"
            } else {
                b"\x1b[B"
            };
            let count = delta.unsigned_abs().clamp(1, 5);
            let mut out = Vec::with_capacity(seq.len() * count as usize);
            for _ in 0..count {
                out.extend_from_slice(seq);
            }
            self.write_raw(out);
            return;
        }
        self.engine.scroll(Scroll::Delta(delta));
        cx.notify();
    }

    pub fn scroll_to_ratio(&mut self, ratio: f32, cx: &mut Context<Self>) {
        self.engine.scroll_to_ratio(ratio);
        cx.notify();
    }

    pub fn jump_command_block(&mut self, previous: bool, cx: &mut Context<Self>) -> bool {
        let jumped = self.engine.jump_command_block(previous);
        if jumped {
            cx.notify();
        }
        jumped
    }

    pub fn mode(&self) -> alacritty_terminal::term::TermMode {
        self.engine.mode()
    }

    pub fn dimensions(&self) -> (usize, usize) {
        self.engine.dimensions()
    }

    pub fn scroll_selection(&mut self, delta: i32) -> bool {
        let offset = self.engine.display_offset();
        self.engine.scroll(Scroll::Delta(delta));
        self.engine.display_offset() != offset
    }

    pub fn link_at(&self, row: usize, col: usize) -> Option<super::engine::HoveredLinkMatch> {
        self.engine.link_at(row, col)
    }

    pub fn try_report_mouse(
        &self,
        kind: MouseReportKind,
        col: usize,
        row: usize,
        mods: gpui_kit::Modifiers,
    ) -> bool {
        if mods.shift {
            return false;
        }
        if let Some(bytes) = encode_mouse_report(kind, col, row, mods, self.engine.mode()) {
            self.write_raw(bytes);
            true
        } else {
            false
        }
    }

    pub fn begin_selection(
        &mut self,
        row: usize,
        col: usize,
        click_count: usize,
        cx: &mut Context<Self>,
    ) {
        self.engine.start_selection(row, col, click_count);
        cx.notify();
    }

    pub fn update_selection(
        &mut self,
        row: usize,
        col: usize,
        right_side: bool,
        cx: &mut Context<Self>,
    ) {
        let side = if right_side { Side::Right } else { Side::Left };
        self.engine.update_selection(row, col, side);
        cx.notify();
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.engine.select_all();
        cx.notify();
    }

    pub fn selected_text(&self) -> Option<String> {
        self.engine.selected_text()
    }

    pub fn set_search_query(&mut self, query: String, cx: &mut Context<Self>) {
        self.engine.set_search_query(&query);
        self.search_query = query;
        cx.notify();
    }

    pub fn jump_search(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.engine.jump_search(forward);
        cx.notify();
    }

    pub fn zoom_font(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.font_size = (self.font_size + delta).clamp(9.0, 36.0);
        cx.notify();
    }

    pub fn reset_font(&mut self, default_size: f32, cx: &mut Context<Self>) {
        self.font_size = default_size.clamp(9.0, 36.0);
        cx.notify();
    }

    pub fn render_snapshot(
        &mut self,
        palette: &TerminalPalette,
        focused: bool,
        semantic_opts: SemanticOptions,
    ) -> TerminalRenderSnapshot {
        self.engine.snapshot(palette, focused, semantic_opts)
    }
}

fn smol_wakeup_channel() -> (tokio::sync::mpsc::Sender<()>, WakeupReceiver) {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    (tx, WakeupReceiver { rx })
}

struct WakeupReceiver {
    rx: tokio::sync::mpsc::Receiver<()>,
}

impl WakeupReceiver {
    async fn recv(&mut self) -> Result<(), ()> {
        self.rx.recv().await.ok_or(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippets_encode_enter_after_the_paste_for_each_session_mode() {
        let command = "  one\r\ntwo\n";
        assert_eq!(
            encode_command_snippet(command, false, TermMode::BRACKETED_PASTE),
            b"\x1b[200~  one\r\ntwo\n\x1b[201~"
        );
        assert_eq!(
            encode_command_snippet(command, true, TermMode::BRACKETED_PASTE),
            b"\x1b[200~  one\r\ntwo\n\x1b[201~\r"
        );
        assert_eq!(
            encode_command_snippet(command, true, TermMode::empty()),
            b"  one\rtwo\r"
        );
        assert_eq!(
            encode_command_snippet("  one\ntwo", false, TermMode::empty()),
            b"  one\rtwo"
        );
        assert_eq!(
            encode_command_snippet("two", true, TermMode::empty()),
            b"two\r"
        );
    }

    #[tokio::test]
    async fn returning_to_a_session_keeps_manual_browsing_until_its_shell_moves() {
        let session = |id: &str| TerminalSessionEntity {
            id: id.into(),
            title: "同名 SSH".into(),
            kind: SessionKind::LocalShell,
            phase: SessionPhase::Disconnected(None),
            font_size: 14.,
            search_open: false,
            search_query: String::new(),
            engine: AlacrittyTerminalEngine::new(4, 30, 100),
            backend: ActiveBackend::None,
            sftp: None,
            conn_epoch: 1,
            local_shell_name: "bash".into(),
            local_cwd: None,
            local_home_dir: None,
            local_windows_style: false,
            remote_cwd: Some("/home".into()),
            remote_cwd_seq: 1,
            sftp_cwd: None,
            sftp_synced_cwd_seq: 0,
            tokio_handle: tokio::runtime::Handle::current(),
        };
        let mut a = session("A");
        let mut b = session("B");
        assert_eq!(a.sftp_directory(true), Some("/home"));
        a.remember_sftp_directory("/manual/a".into());
        b.remember_sftp_directory("/manual/b".into());
        assert_eq!(b.sftp_directory(true), Some("/manual/b"));
        assert_eq!(a.sftp_directory(true), Some("/manual/a"));
        a.remote_cwd = Some("/latest".into());
        a.remote_cwd_seq += 1;
        assert_eq!(a.sftp_directory(false), Some("/manual/a"));
        assert_eq!(a.sftp_directory(true), Some("/latest"));
        assert_eq!(b.sftp_directory(true), Some("/manual/b"));
    }

    #[test]
    fn formats_rex_powershell_and_local_shell_titles_accurately() {
        let home = Some(r"C:\Users\L");
        // Home directory (including case/trailing-slash variants) -> `powershell ~`
        for variant in [r"C:\Users\L", r"c:\users\l\", r"C:/Users/L/"] {
            assert_eq!(
                format_local_shell_titles("powershell", Some(variant), home, true),
                ("powershell ~".to_string(), "powershell ~".to_string()),
                "{variant}"
            );
        }

        // <= 12 chars (`C:\Users` = 8 chars; `C:\123456789` = 12 chars) -> no ellipsis
        assert_eq!(
            format_local_shell_titles("powershell", Some(r"C:\Users"), home, true),
            (
                r"powershell C:\Users".to_string(),
                r"powershell C:\Users".to_string()
            )
        );
        assert_eq!(
            format_local_shell_titles("powershell", Some(r"C:\123456789"), home, true),
            (
                r"powershell C:\123456789".to_string(),
                r"powershell C:\123456789".to_string()
            )
        );

        // 13 chars -> 12 chars + `...`
        assert_eq!(
            format_local_shell_titles("powershell", Some(r"C:\1234567890"), home, true),
            (
                r"powershell C:\1234567890".to_string(),
                r"powershell C:\123456789...".to_string()
            )
        );

        // Exact screenshot case (`xlwapm.png`): `C:\Users\Administrator` -> `powershell C:\Users\Adm...`
        assert_eq!(
            format_local_shell_titles("powershell", Some(r"C:\Users\Administrator"), home, true),
            (
                r"powershell C:\Users\Administrator".to_string(),
                r"powershell C:\Users\Adm...".to_string()
            )
        );

        // CJK multi-byte characters truncate on Unicode `char` boundary (12 chars + `...`)
        assert_eq!(
            format_local_shell_titles(
                "powershell",
                Some(r"D:\项目源码\云母终端工作区测试"),
                home,
                true,
            ),
            (
                r"powershell D:\项目源码\云母终端工作区测试".to_string(),
                r"powershell D:\项目源码\云母终端...".to_string()
            )
        );
    }
}
