//! Async SSH client (`russh` 0.65) with SOCKS5, HTTP CONNECT, recursive Jump Hosts,
//! interactive TOFU host-key confirmation, PTY shell pump, and SFTP channel sharing.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use russh::client::{self, AuthResult};
use russh::keys::{self, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{ChannelMsg, Disconnect};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};

use crate::domain::expand_tilde_path;
use crate::domain::models::{ResolvedAuthMaterial, ResolvedProxyHop, ResolvedSshConfig};
use crate::sftp::{SftpService, posix_sh_quote};
use crate::ssh::known_hosts::{KnownHostStatus, KnownHostsStore};

const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
pub(crate) const SSH_EXEC_TIMEOUT: Duration = Duration::from_secs(30);

trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}
type BoxedStream = Box<dyn AsyncStream>;

#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_SSH_STREAM: Box<dyn Fn() -> tokio::io::DuplexStream + Send + Sync>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UntrustedHostKeyError {
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
}

impl std::fmt::Display for UntrustedHostKeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "尚未信任 SSH 主机 {}:{} 的指纹 {}",
            self.host, self.port, self.fingerprint
        )
    }
}

impl std::error::Error for UntrustedHostKeyError {}

#[derive(Debug)]
pub struct SshHostKeyPrompt {
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    pub openssh_key: String,
    pub decision_tx: oneshot::Sender<bool>,
}

pub enum SshSessionEvent {
    Step(String),
    HostKeyPrompt(SshHostKeyPrompt),
    Connected {
        sftp: SftpService,
        initial_dir: Option<String>,
    },
    RemoteHomeResolved {
        initial_dir: String,
        home_dir: String,
    },
    Output(Vec<u8>),
    Disconnected(Option<String>),
    Error(String),
}

pub enum SshClientCommand {
    Write(Vec<u8>),
    Resize { rows: u16, cols: u16 },
    Disconnect,
}

pub struct SshClientHandler {
    host: String,
    port: u16,
    known_hosts: KnownHostsStore,
    event_tx: mpsc::UnboundedSender<SshSessionEvent>,
}

impl SshClientHandler {
    pub fn new(
        host: String,
        port: u16,
        known_hosts: KnownHostsStore,
        event_tx: mpsc::UnboundedSender<SshSessionEvent>,
    ) -> Self {
        Self {
            host,
            port,
            known_hosts,
            event_tx,
        }
    }
}

impl client::Handler for SshClientHandler {
    type Error = anyhow::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let pk = match server_public_key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            PublicKeyOrCertificate::Certificate(cert) => {
                russh::keys::PublicKey::from(cert.public_key().clone())
            }
        };

        match self.known_hosts.verify(&self.host, self.port, &pk)? {
            KnownHostStatus::Trusted => Ok(true),
            KnownHostStatus::Unknown {
                fingerprint,
                openssh_key,
            } => {
                let (tx, rx) = oneshot::channel();
                if self
                    .event_tx
                    .send(SshSessionEvent::HostKeyPrompt(SshHostKeyPrompt {
                        host: self.host.clone(),
                        port: self.port,
                        fingerprint: fingerprint.clone(),
                        openssh_key: openssh_key.clone(),
                        decision_tx: tx,
                    }))
                    .is_err()
                {
                    return Err(UntrustedHostKeyError {
                        host: self.host.clone(),
                        port: self.port,
                        fingerprint,
                    }
                    .into());
                }
                if rx.await.context("SSH 主机指纹确认已中断")? {
                    self.known_hosts.trust_if_absent_or_same(
                        &self.host,
                        self.port,
                        &openssh_key,
                    )?;
                    Ok(true)
                } else {
                    bail!("已拒绝未知主机指纹 `{}:{}`", self.host, self.port)
                }
            }
            KnownHostStatus::Changed {
                expected_fingerprint,
                actual_fingerprint,
            } => bail!(
                "警告：远程主机 `{}:{}` 的指纹发生变化！\n预期：{}\n实际：{}\n连接已中止以防中间人攻击。",
                self.host,
                self.port,
                expected_fingerprint,
                actual_fingerprint
            ),
        }
    }
}

pub struct SshClientSession {
    cmd_tx: mpsc::UnboundedSender<SshClientCommand>,
}

impl SshClientSession {
    pub fn connect_in_runtime(
        rt: &tokio::runtime::Handle,
        config: ResolvedSshConfig,
        known_hosts: KnownHostsStore,
        rows: u16,
        cols: u16,
        event_tx: mpsc::UnboundedSender<SshSessionEvent>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let tx_err = event_tx.clone();
        rt.spawn(async move {
            tracing::info!(
                host = %config.host,
                port = config.port,
                user = %config.user,
                proxy_hops = config.proxy_hops.len(),
                "后台任务开始建立 SSH 会话"
            );
            if let Err(err) =
                run_ssh_session(config, known_hosts, rows, cols, event_tx, cmd_rx).await
            {
                tracing::error!(error = ?err, "SSH 会话建立或运行失败");
                let _ = tx_err.send(SshSessionEvent::Error(format!("{err:#}")));
            }
        });
        Self { cmd_tx }
    }

    pub fn write(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            let _ = self.cmd_tx.send(SshClientCommand::Write(bytes));
        }
    }

    pub fn resize(&self, rows: u16, cols: u16) {
        let _ = self.cmd_tx.send(SshClientCommand::Resize {
            rows: rows.max(2),
            cols: cols.max(4),
        });
    }

    pub fn disconnect(&self) {
        let _ = self.cmd_tx.send(SshClientCommand::Disconnect);
    }
}

impl Drop for SshClientSession {
    fn drop(&mut self) {
        self.disconnect();
    }
}

async fn direct_ssh_stream(host: &str, port: u16) -> Result<BoxedStream> {
    #[cfg(test)]
    if let Ok(stream) = TEST_SSH_STREAM.try_with(|connect| connect()) {
        return Ok(Box::new(stream));
    }
    let tcp = TcpStream::connect((host, port)).await?;
    if let Err(e) = tcp.set_nodelay(true) {
        tracing::debug!(error = %e, "无法设置 SSH TCP_NODELAY");
    }
    Ok(Box::new(tcp))
}

pub(crate) async fn connect_authenticated_ssh_handle(
    config: &ResolvedSshConfig,
    known_hosts: KnownHostsStore,
    event_tx: &mpsc::UnboundedSender<SshSessionEvent>,
) -> Result<(
    client::Handle<SshClientHandler>,
    Vec<client::Handle<SshClientHandler>>,
)> {
    let client_cfg = Arc::new(client::Config {
        inactivity_timeout: None,
        keepalive_interval: Some(KEEPALIVE_INTERVAL),
        keepalive_max: 3,
        nodelay: true,
        ..Default::default()
    });

    let mut upstream_handles: Vec<client::Handle<SshClientHandler>> = Vec::new();
    let first_target = next_hop_endpoint(config, 0);

    let mut stream: BoxedStream = match config.proxy_hops.first() {
        Some(ResolvedProxyHop::Socks5 {
            host,
            port,
            username,
            password,
        }) => {
            let _ = event_tx.send(SshSessionEvent::Step(format!(
                "正在连接 SOCKS5 代理 {host}:{port}..."
            )));
            let mut tcp = TcpStream::connect((host.as_str(), *port))
                .await
                .with_context(|| format!("连接 SOCKS5 代理 `{host}:{port}` 失败"))?;
            let _ = tcp.set_nodelay(true);
            negotiate_socks5(
                &mut tcp,
                username.as_deref(),
                password.as_deref(),
                first_target.0,
                first_target.1,
            )
            .await?;
            Box::new(tcp)
        }
        Some(ResolvedProxyHop::Http {
            host,
            port,
            username,
            password,
        }) => {
            let _ = event_tx.send(SshSessionEvent::Step(format!(
                "正在连接 HTTP 代理 {host}:{port}..."
            )));
            let mut tcp = TcpStream::connect((host.as_str(), *port))
                .await
                .with_context(|| format!("连接 HTTP 代理 `{host}:{port}` 失败"))?;
            let _ = tcp.set_nodelay(true);
            negotiate_http_connect(
                &mut tcp,
                username.as_deref(),
                password.as_deref(),
                first_target.0,
                first_target.1,
            )
            .await?;
            Box::new(tcp)
        }
        Some(ResolvedProxyHop::JumpHost(jump)) => {
            let _ = event_tx.send(SshSessionEvent::Step(format!(
                "正在连接跳板机 {}:{}...",
                jump.host, jump.port
            )));
            let tcp = TcpStream::connect((jump.host.as_str(), jump.port))
                .await
                .with_context(|| format!("连接跳板机 `{}:{}` 失败", jump.host, jump.port))?;
            let _ = tcp.set_nodelay(true);
            Box::new(tcp)
        }
        None => {
            let _ = event_tx.send(SshSessionEvent::Step(format!(
                "正在建立 TCP 连接 {}:{}...",
                config.host, config.port
            )));
            direct_ssh_stream(&config.host, config.port)
                .await
                .with_context(|| format!("无法连接到 `{}:{}`", config.host, config.port))?
        }
    };

    for (idx, hop) in config.proxy_hops.iter().enumerate() {
        if let ResolvedProxyHop::JumpHost(jump) = hop {
            let _ = event_tx.send(SshSessionEvent::Step(format!(
                "正在认证跳板机 {}@{}...",
                jump.user, jump.host
            )));
            let handler = SshClientHandler::new(
                jump.host.clone(),
                jump.port,
                known_hosts.clone(),
                event_tx.clone(),
            );
            let mut jump_handle = client::connect_stream(Arc::clone(&client_cfg), stream, handler)
                .await
                .with_context(|| format!("跳板机 `{}` SSH 握手失败", jump.host))?;
            authenticate_ssh(&mut jump_handle, jump).await?;

            let (next_host, next_port) = next_hop_endpoint(config, idx + 1);
            let _ = event_tx.send(SshSessionEvent::Step(format!(
                "正在通过跳板机转发至 {next_host}:{next_port}..."
            )));
            let tunnel = jump_handle
                .channel_open_direct_tcpip(next_host, u32::from(next_port), "127.0.0.1", 0)
                .await
                .with_context(|| format!("跳板机 `{}` 拒绝端口转发", jump.name))?;
            stream = Box::new(tunnel.into_stream());
            upstream_handles.push(jump_handle);
        }
    }

    let _ = event_tx.send(SshSessionEvent::Step(format!(
        "正在进行 SSH 握手与认证 {}@{}...",
        config.user, config.host
    )));
    tracing::debug!(host = %config.host, port = config.port, "TCP 流就绪，开始 russh 协议握手");
    let handler = SshClientHandler::new(
        config.host.clone(),
        config.port,
        known_hosts,
        event_tx.clone(),
    );
    let mut handle = client::connect_stream(client_cfg, stream, handler)
        .await
        .with_context(|| format!("SSH 握手失败 `{}:{}`", config.host, config.port))?;
    tracing::debug!(host = %config.host, user = %config.user, "SSH 密钥交换完成，开始用户身份认证");
    authenticate_ssh(&mut handle, config).await?;
    Ok((handle, upstream_handles))
}

async fn run_ssh_session(
    config: ResolvedSshConfig,
    known_hosts: KnownHostsStore,
    rows: u16,
    cols: u16,
    event_tx: mpsc::UnboundedSender<SshSessionEvent>,
    mut cmd_rx: mpsc::UnboundedReceiver<SshClientCommand>,
) -> Result<()> {
    let (handle, upstream_handles) =
        connect_authenticated_ssh_handle(&config, known_hosts, &event_tx).await?;
    let handle = Arc::new(handle);
    let channel = handle
        .channel_open_session()
        .await
        .context("打开 SSH 会话通道失败")?;
    channel
        .request_pty(
            false,
            "xterm-256color",
            u32::from(cols.max(4)),
            u32::from(rows.max(2)),
            0,
            0,
            &[],
        )
        .await
        .context("请求远程 PTY 失败")?;
    let _ = channel.set_env(false, "COLORTERM", "truecolor").await;
    let _ = channel.set_env(false, "TERM_PROGRAM", "mica-term").await;
    channel
        .request_shell(true)
        .await
        .context("启动远程 Shell 失败")?;

    let sftp = SftpService::from_ssh_handle(Arc::clone(&handle), config.default_remote_dir);
    let _ = event_tx.send(SshSessionEvent::Connected {
        sftp: sftp.clone(),
        initial_dir: sftp.configured_initial_dir().map(str::to_owned),
    });
    let home_tx = event_tx.clone();
    let probe = tokio::spawn(async move {
        match sftp.resolve_home_and_initial_dir().await {
            Ok((home_dir, initial_dir)) => {
                let _ = home_tx.send(SshSessionEvent::RemoteHomeResolved {
                    initial_dir,
                    home_dir,
                });
            }
            Err(err) => {
                tracing::warn!(host = %config.host, error = %format!("{err:#}"), "无法获取 SFTP 主目录")
            }
        }
    });

    let (mut read_half, write_half) = channel.split();
    let mut disconnect_reason: Option<String> = None;

    loop {
        tokio::select! {
            biased;
            msg = read_half.wait() => {
                match msg {
                    Some(ChannelMsg::Data { data }) => {
                        let _ = event_tx.send(SshSessionEvent::Output(data.to_vec()));
                    }
                    Some(ChannelMsg::ExtendedData { data, .. }) => {
                        let _ = event_tx.send(SshSessionEvent::Output(data.to_vec()));
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        disconnect_reason = Some(format!("远程进程已退出 (code {exit_status})"));
                    }
                    Some(ChannelMsg::Failure) => {
                        disconnect_reason = Some("服务器拒绝启动远程 Shell".into());
                        break;
                    }
                    Some(ChannelMsg::Eof | ChannelMsg::Close) | None => {
                        break;
                    }
                    _ => {}
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(SshClientCommand::Write(bytes)) => {
                        if write_half.data(&bytes[..]).await.is_err() {
                            disconnect_reason = Some("SSH 写入通道已关闭".to_string());
                            break;
                        }
                    }
                    Some(SshClientCommand::Resize { rows, cols }) => {
                        let _ = write_half
                            .window_change(u32::from(cols), u32::from(rows), 0, 0)
                            .await;
                    }
                    Some(SshClientCommand::Disconnect) | None => {
                        let _ = write_half.eof().await;
                        let _ = handle.disconnect(Disconnect::ByApplication, "closed by user", "en").await;
                        break;
                    }
                }
            }
        }
    }

    probe.abort();
    if let Err(err) = probe.await
        && !err.is_cancelled()
    {
        tracing::warn!(error = %err, "SFTP 主目录探测任务异常退出");
    }
    drop(upstream_handles);
    let _ = event_tx.send(SshSessionEvent::Disconnected(disconnect_reason));
    Ok(())
}

fn next_hop_endpoint(config: &ResolvedSshConfig, from_hop_index: usize) -> (&str, u16) {
    for hop in config.proxy_hops.iter().skip(from_hop_index) {
        if let ResolvedProxyHop::JumpHost(jump) = hop {
            return (jump.host.as_str(), jump.port);
        }
    }
    (config.host.as_str(), config.port)
}

async fn authenticate_ssh(
    handle: &mut client::Handle<SshClientHandler>,
    cfg: &ResolvedSshConfig,
) -> Result<()> {
    let result: AuthResult = match &cfg.auth {
        ResolvedAuthMaterial::Password(password) => handle
            .authenticate_password(cfg.user.clone(), password.clone())
            .await
            .context("SSH 密码认证请求失败")?,
        ResolvedAuthMaterial::PrivateKeyPath { path, passphrase } => {
            let expanded = expand_tilde_path(path);
            let key = keys::load_secret_key(&expanded, passphrase.as_deref())
                .with_context(|| format!("读取私钥文件 `{expanded}` 失败"))?;
            let rsa_hash = handle.best_supported_rsa_hash().await?.flatten();
            handle
                .authenticate_publickey(
                    cfg.user.clone(),
                    PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash),
                )
                .await
                .context("SSH 私钥文件认证失败")?
        }
        ResolvedAuthMaterial::PrivateKeyInline {
            private_key_pem,
            passphrase,
            fallback_password,
        } => {
            let key = keys::decode_secret_key(private_key_pem, passphrase.as_deref())
                .context("解析内联 SSH 私钥失败（请检查密钥格式或密码短语）")?;
            let rsa_hash = handle.best_supported_rsa_hash().await?.flatten();
            let result = handle
                .authenticate_publickey(
                    cfg.user.clone(),
                    PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash),
                )
                .await
                .context("SSH 内联私钥认证失败")?;
            if let AuthResult::Failure {
                remaining_methods, ..
            } = &result
                && remaining_methods.contains(&russh::MethodKind::Password)
                && let Some(password) = fallback_password
            {
                handle
                    .authenticate_password(cfg.user.as_str(), password.as_str())
                    .await
                    .context("SSH 次级密码认证请求失败")?
            } else {
                result
            }
        }
    };

    if let AuthResult::Failure {
        remaining_methods,
        partial_success,
    } = result
    {
        bail!(
            "服务器拒绝了用户 `{}` 的认证凭据 (remaining_methods={remaining_methods:?}, partial_success={partial_success})",
            cfg.user
        );
    }
    Ok(())
}

#[derive(Debug)]
pub struct SshExecOutput {
    pub exit_status: Option<u32>,
    pub exit_signal: Option<String>,
    pub stdout: String,
    pub stderr: String,
}

const MAX_EXEC_CAPTURE_BYTES: usize = 256 * 1024;

fn append_bounded(buf: &mut Vec<u8>, chunk: &[u8], truncated: &mut bool) {
    let remaining = MAX_EXEC_CAPTURE_BYTES.saturating_sub(buf.len());
    if chunk.len() <= remaining {
        buf.extend_from_slice(chunk);
    } else {
        buf.extend_from_slice(&chunk[..remaining]);
        *truncated = true;
    }
}

pub(crate) async fn exec_ssh_command(
    handle: &client::Handle<SshClientHandler>,
    command: &str,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> Result<SshExecOutput> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut channel = tokio::time::timeout_at(deadline, handle.channel_open_session())
        .await
        .context("打开 SSH exec 通道超时")?
        .context("打开 SSH exec 通道失败")?;
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let (mut stdout_truncated, mut stderr_truncated) = (false, false);
    let (mut exit_status, mut exit_signal) = (None, None);
    let run = async {
        channel
            .exec(true, command)
            .await
            .context("发送 SSH exec 请求失败")?;
        if let Some(input) = stdin_bytes {
            channel
                .data(input)
                .await
                .context("写入远端命令标准输入失败")?;
        }
        channel.eof().await.context("关闭远端命令标准输入失败")?;
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } => {
                    append_bounded(&mut stdout, &data, &mut stdout_truncated)
                }
                ChannelMsg::ExtendedData { data, ext: 1 } => {
                    append_bounded(&mut stderr, &data, &mut stderr_truncated)
                }
                ChannelMsg::ExitStatus { exit_status: code } => exit_status = Some(code),
                ChannelMsg::ExitSignal {
                    signal_name,
                    error_message,
                    ..
                } => {
                    exit_signal = Some(format!("{signal_name:?} {error_message}"));
                }
                ChannelMsg::Failure => bail!("服务器拒绝 SSH exec 请求"),
                ChannelMsg::Close => break,
                _ => {}
            }
        }
        Ok(())
    };
    let result = tokio::time::timeout_at(deadline, run).await;
    if !matches!(result, Ok(Ok(()))) {
        // ChannelStream sends CLOSE on drop, including when the remote command times out.
        drop(channel.into_stream());
    }
    let mut stderr = String::from_utf8_lossy(&stderr).into_owned();
    if stderr_truncated {
        stderr.push_str("\n... (输出过长已截断)");
    }
    let run = result.with_context(|| format!("远端命令超时 ({timeout:?}) {}", stderr.trim()))?;
    if let Err(err) = run {
        return Err(if stderr.trim().is_empty() {
            err
        } else {
            err.context(stderr.trim().to_owned())
        });
    }
    if exit_status != Some(0) || exit_signal.is_some() {
        bail!(
            "远端命令失败 (exit_status={exit_status:?}, exit_signal={exit_signal:?}) {}",
            stderr.trim()
        );
    }
    let mut stdout = String::from_utf8_lossy(&stdout).into_owned();
    if stdout_truncated {
        stdout.push_str("\n... (输出过长已截断)");
    }
    Ok(SshExecOutput {
        stdout,
        stderr,
        exit_status,
        exit_signal,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyDeployOutcome {
    Installed,
    AlreadyPresent,
}

const INSTALL_PUBLIC_KEY: &str = r#"
umask 077
dir="$HOME/.ssh"
auth="$dir/authorized_keys"
IFS= read -r line
alg=${line%% *}
rest=${line#* }
blob=${rest%% *}
mkdir -p -m 700 "$dir"
if [ ! -e "$auth" ]; then
    (set -C; : > "$auth")
    chmod 600 "$auth"
fi
present=$(LC_ALL=C awk -v alg="$alg" -v blob="$blob" '
    /^[[:blank:]]*#/ { next }
    {
        sub(/^[[:blank:]]*/, "")
        sub(/\r$/, "")
        if ($1 != alg) {
            # OpenSSH ends options at the first unquoted blank and skips each backslash-quote pair.
            quoted=0
            for (i=1; i<=length($0); i++) {
                c=substr($0, i, 1)
                if (c == "\\" && substr($0, i+1, 1) == "\"") i++
                else if (c == "\"") quoted=!quoted
                else if (!quoted && c ~ /[[:blank:]]/) break
            }
            $0=substr($0, i)
        }
        if ($1 == alg && $2 == blob) { found=1; exit }
    }
    END { print found+0 }
' "$auth")
if [ "$present" = 1 ]; then
    printf '%s\n' ALREADY_PRESENT
else
    if [ -s "$auth" ]; then
        last=$(tail -c 1 "$auth" && printf .)
        if [ "$last" != "$(printf '\n.')" ]; then printf '\n' >> "$auth"; fi
    fi
    printf '%s\n' "$line" >> "$auth"
    printf '%s\n' INSTALLED
fi
"#;

fn deployment_input(public_key_line: &str) -> Result<String> {
    let line = public_key_line.trim();
    let public = keys::PublicKey::from_openssh(line).context("解析待部署的 SSH 公钥失败")?;
    // ssh-key accepts arbitrary comments; authorized_keys requires exactly one record.
    if line.contains(['\r', '\n', '\0']) {
        bail!("待部署的公钥必须是单行 OpenSSH 记录");
    }
    Ok(format!("{}\n", public.to_openssh()?))
}

async fn install_public_key(
    handle: &client::Handle<SshClientHandler>,
    input: &str,
) -> Result<KeyDeployOutcome> {
    let command = format!("sh -eu -c {}", posix_sh_quote(INSTALL_PUBLIC_KEY));
    let output =
        exec_ssh_command(handle, &command, Some(input.as_bytes()), SSH_EXEC_TIMEOUT).await?;
    match output.stdout.trim() {
        "INSTALLED" => Ok(KeyDeployOutcome::Installed),
        "ALREADY_PRESENT" => Ok(KeyDeployOutcome::AlreadyPresent),
        other => bail!("公钥部署返回未知结果 {other:?} {}", output.stderr.trim()),
    }
}

pub async fn deploy_public_key_on_handle(
    handle: &client::Handle<SshClientHandler>,
    public_key_line: &str,
) -> Result<KeyDeployOutcome> {
    install_public_key(handle, &deployment_input(public_key_line)?).await
}

pub async fn deploy_public_key_to_host(
    config: ResolvedSshConfig,
    known_hosts: KnownHostsStore,
    public_key_line: String,
    event_tx: mpsc::UnboundedSender<SshSessionEvent>,
) -> Result<KeyDeployOutcome> {
    let input = deployment_input(&public_key_line)?;
    let (handle, upstream_handles) =
        connect_authenticated_ssh_handle(&config, known_hosts, &event_tx).await?;
    let result = install_public_key(&handle, &input).await;
    if let Err(err) = handle
        .disconnect(Disconnect::ByApplication, "deployment finished", "en")
        .await
    {
        tracing::warn!(error = %err, "结束公钥部署连接失败");
    }
    drop(upstream_handles);
    result
}

async fn negotiate_socks5(
    stream: &mut TcpStream,
    username: Option<&str>,
    password: Option<&str>,
    target_host: &str,
    target_port: u16,
) -> Result<()> {
    let has_auth = username.is_some();
    if has_auth {
        stream.write_all(&[0x05, 0x02, 0x00, 0x02]).await?;
    } else {
        stream.write_all(&[0x05, 0x01, 0x00]).await?;
    }
    let ver = stream.read_u8().await?;
    let method = stream.read_u8().await?;
    if ver != 0x05 {
        bail!("无效的 SOCKS5 协议响应版本: {ver:#x}");
    }
    match method {
        0x00 => {}
        0x02 => {
            let u = username.unwrap_or_default().as_bytes();
            let p = password.unwrap_or_default().as_bytes();
            let mut pkt = Vec::with_capacity(3 + u.len() + p.len());
            pkt.push(0x01);
            pkt.push(u8::try_from(u.len()).context("SOCKS5 用户名过长")?);
            pkt.extend_from_slice(u);
            pkt.push(u8::try_from(p.len()).context("SOCKS5 密码过长")?);
            pkt.extend_from_slice(p);
            stream.write_all(&pkt).await?;
            let _ = stream.read_u8().await?;
            let status = stream.read_u8().await?;
            if status != 0x00 {
                bail!("SOCKS5 代理认证被拒绝");
            }
        }
        _ => bail!("SOCKS5 代理不支持请求的认证方式"),
    }

    let mut req = vec![0x05, 0x01, 0x00];
    if let Ok(ipv4) = target_host.parse::<std::net::Ipv4Addr>() {
        req.push(0x01);
        req.extend_from_slice(&ipv4.octets());
    } else if let Ok(ipv6) = target_host.parse::<std::net::Ipv6Addr>() {
        req.push(0x04);
        req.extend_from_slice(&ipv6.octets());
    } else {
        let hb = target_host.as_bytes();
        req.push(0x03);
        req.push(u8::try_from(hb.len()).context("目标主机域名过长")?);
        req.extend_from_slice(hb);
    }
    req.extend_from_slice(&target_port.to_be_bytes());
    stream.write_all(&req).await?;

    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await?;
    if head[1] != 0x00 {
        bail!("SOCKS5 代理连接目标失败 (code {:#x})", head[1]);
    }
    match head[3] {
        0x01 => {
            let mut skip = [0u8; 6];
            stream.read_exact(&mut skip).await?;
        }
        0x03 => {
            let len = stream.read_u8().await? as usize;
            let mut skip = vec![0u8; len + 2];
            stream.read_exact(&mut skip).await?;
        }
        0x04 => {
            let mut skip = [0u8; 18];
            stream.read_exact(&mut skip).await?;
        }
        other => bail!("未知的 SOCKS5 地址类型: {other:#x}"),
    }
    Ok(())
}

async fn negotiate_http_connect(
    stream: &mut TcpStream,
    username: Option<&str>,
    password: Option<&str>,
    target_host: &str,
    target_port: u16,
) -> Result<()> {
    let authority = if target_host.contains(':') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(u) = username {
        let p = password.unwrap_or_default();
        let auth = base64_encode(format!("{u}:{p}").as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;

    let mut buf = Vec::new();
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() > 16 * 1024 {
            bail!("HTTP CONNECT 响应头过大");
        }
        buf.push(stream.read_u8().await?);
    }
    let text = String::from_utf8_lossy(&buf);
    let line = text
        .lines()
        .next()
        .ok_or_else(|| anyhow!("空的 HTTP 代理响应"))?;
    let code: u16 = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("无效的 HTTP 代理状态行: {line}"))?;
    if !(200..300).contains(&code) {
        bail!("HTTP 代理拒绝隧道请求: {line}");
    }
    Ok(())
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XFSqti";

    #[test]
    fn deployment_accepts_exactly_one_valid_record() {
        assert!(deployment_input("bad key").is_err());
        assert!(deployment_input(&format!("{KEY} first\n{KEY} second")).is_err());
        assert_eq!(
            deployment_input(&format!("  {KEY} test \n")).unwrap(),
            format!("{KEY} test\n")
        );
    }

    #[tokio::test]
    async fn negotiated_password_and_exec_results_follow_the_wire() {
        use russh::{Channel, ChannelId, MethodKind, MethodSet, server};
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Peer {
            password_calls: Arc<AtomicUsize>,
            command: Vec<u8>,
        }
        impl server::Handler for Peer {
            type Error = anyhow::Error;
            async fn auth_publickey(
                &mut self,
                _: &str,
                _: server::VerifiedPublicKey<'_>,
            ) -> Result<server::Auth> {
                Ok(server::Auth::Reject {
                    proceed_with_methods: Some(MethodSet::from(&[MethodKind::Password][..])),
                    partial_success: true,
                })
            }
            async fn auth_password(&mut self, _: &str, password: &str) -> Result<server::Auth> {
                self.password_calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(password, "secondary");
                Ok(server::Auth::Accept)
            }
            async fn channel_open_session(
                &mut self,
                _: Channel<server::Msg>,
                reply: server::ChannelOpenHandle,
                _: &mut server::Session,
            ) -> Result<()> {
                reply.accept().await;
                Ok(())
            }
            async fn exec_request(
                &mut self,
                id: ChannelId,
                cmd: &[u8],
                session: &mut server::Session,
            ) -> Result<()> {
                self.command = cmd.to_vec();
                session.channel_success(id)?;
                Ok(())
            }
            async fn data(
                &mut self,
                id: ChannelId,
                data: &[u8],
                session: &mut server::Session,
            ) -> Result<()> {
                session.data(id, data.to_vec())?;
                Ok(())
            }
            async fn channel_eof(
                &mut self,
                id: ChannelId,
                session: &mut server::Session,
            ) -> Result<()> {
                session.extended_data(id, 1, b"peer diagnostic\n".as_slice())?;
                session.eof(id)?;
                match self.command.as_slice() {
                    b"ok" => session.exit_status_request(id, 0)?,
                    b"fail" => session.exit_status_request(id, 9)?,
                    b"signal" => {
                        session.exit_status_request(id, 0)?;
                        session.exit_signal_request(
                            id,
                            russh::Sig::TERM,
                            false,
                            "terminated",
                            "en",
                        )?;
                    }
                    b"timeout" => return Ok(()),
                    _ => {}
                }
                session.close(id)?;
                Ok(())
            }
        }
        let path = std::env::temp_dir().join(format!("mica-exec-{}", uuid::Uuid::new_v4()));
        let known_hosts = KnownHostsStore::new(&path);
        let key =
            keys::PrivateKey::random(&mut keys::key::safe_rng(), keys::Algorithm::Ed25519).unwrap();
        known_hosts
            .trust_openssh_key("test", 22, &key.public_key().to_openssh().unwrap())
            .unwrap();
        let pem = key.to_openssh(keys::ssh_key::LineEnding::LF).unwrap();
        let server_config = server::Config {
            keys: vec![key],
            auth_rejection_time: Duration::ZERO,
            ..Default::default()
        };
        let (client_stream, server_stream) = tokio::io::duplex(65536);
        let calls = Arc::new(AtomicUsize::new(0));
        let peer = Peer {
            password_calls: calls.clone(),
            command: Vec::new(),
        };
        let server = tokio::spawn(async move {
            server::run_stream(Arc::new(server_config), server_stream, peer)
                .await?
                .await
        });
        let handler = SshClientHandler {
            host: "test".into(),
            port: 22,
            known_hosts,
            event_tx: mpsc::unbounded_channel().0,
        };
        let mut handle = client::connect_stream(Arc::default(), client_stream, handler)
            .await
            .unwrap();
        let auth = |pem: &str| ResolvedAuthMaterial::PrivateKeyInline {
            private_key_pem: pem.into(),
            passphrase: None,
            fallback_password: Some("secondary".into()),
        };
        let mut cfg = ResolvedSshConfig {
            host_id: None,
            name: "test".into(),
            host: "test".into(),
            port: 22,
            user: "user".into(),
            auth: auth("bad key"),
            proxy_hops: vec![],
            default_remote_dir: String::new(),
        };
        assert!(authenticate_ssh(&mut handle, &cfg).await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        cfg.auth = auth(&pem);
        authenticate_ssh(&mut handle, &cfg).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let result = exec_ssh_command(&handle, "ok", Some("输入".as_bytes()), SSH_EXEC_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(result.stdout, "输入");
        assert_eq!(result.stderr.trim(), "peer diagnostic");
        for cmd in ["fail", "missing status", "signal", "timeout"] {
            let limit = if cmd == "timeout" {
                Duration::from_millis(300)
            } else {
                SSH_EXEC_TIMEOUT
            };
            let error = exec_ssh_command(&handle, cmd, None, limit)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("peer diagnostic"), "{cmd}: {error}");
        }
        handle
            .disconnect(Disconnect::ByApplication, "done", "en")
            .await
            .unwrap();
        drop(handle);
        server.await.unwrap().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn deploy_script_matches_key_fields_and_preserves_existing_modes() {
        use std::fs;
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};
        let home = std::env::temp_dir().join(format!("mica-deploy-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&home).unwrap();
        let ssh = home.join(".ssh");
        let auth = ssh.join("authorized_keys");
        let input = deployment_input(&format!("{KEY} a 'quoted' $comment")).unwrap();
        let deploy = || {
            let command = format!("sh -eu -c {}", posix_sh_quote(INSTALL_PUBLIC_KEY));
            let mut child = Command::new("sh")
                .args(["-c", &command])
                .env("HOME", &home)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        assert_eq!(deploy(), "INSTALLED\n");
        assert_eq!(
            fs::metadata(&ssh).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&auth).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(deploy(), "ALREADY_PRESENT\n");
        assert_eq!(fs::read_to_string(&auth).unwrap(), input);
        let restricted = format!(r#"  command="printf \\"quoted text\"",no-pty {KEY}"#) + "\r\n";
        fs::write(&auth, &restricted).unwrap();
        fs::set_permissions(&auth, fs::Permissions::from_mode(0o640)).unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o750)).unwrap();
        assert_eq!(deploy(), "ALREADY_PRESENT\n");
        assert_eq!(fs::read_to_string(&auth).unwrap(), restricted);
        let other = format!("# {KEY}\nssh-ed25519 other-blob {KEY}");
        fs::write(&auth, &other).unwrap();
        assert_eq!(deploy(), "INSTALLED\n");
        assert_eq!(
            fs::read_to_string(&auth).unwrap(),
            format!("{other}\n{input}")
        );
        assert_eq!(
            fs::metadata(&auth).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(
            fs::metadata(&ssh).unwrap().permissions().mode() & 0o777,
            0o750
        );
        fs::remove_dir_all(home).unwrap();
    }
}
