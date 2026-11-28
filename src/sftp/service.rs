//! Session-bound SFTP service (`russh-sftp` 2.4) with cached SFTP subsystem channel,
//! symlink target resolution, and streaming chunked transfers with live byte progress.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, TimeZone};
use russh::{ChannelMsg, client};
use russh_sftp::client::SftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::fs::File as RemoteFile;
use russh_sftp::protocol::{FileAttributes, FilePermissions, OpenFlags, StatusCode};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex as AsyncMutex, OnceCell};
use tokio::time::timeout;

use crate::ssh::client::{
    KeyDeployOutcome, SSH_EXEC_TIMEOUT, SshClientHandler, deploy_public_key_on_handle,
    exec_ssh_command,
};

const MAX_REMOTE_EDIT_BYTES: u64 = 2 * 1024 * 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const STEP_IO_TIMEOUT: Duration = Duration::from_secs(30);

// SFTP v3 distinguishes a missing path from permission and transport failures.
fn optional_if_missing<T>(result: Result<T, SftpError>) -> Result<Option<T>, SftpError> {
    match result {
        Ok(attrs) => Ok(Some(attrs)),
        Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(None),
        Err(err) => Err(err),
    }
}

fn channel_failed(err: &SftpError) -> bool {
    match err {
        SftpError::IO(_) | SftpError::Timeout => true,
        SftpError::Status(s) => matches!(
            s.status_code,
            StatusCode::NoConnection | StatusCode::ConnectionLost
        ),
        // russh-sftp 2.4 reports closed request channels through UnexpectedBehavior.
        SftpError::UnexpectedBehavior(reason) => {
            matches!(reason.as_str(), "session closed" | "sender dropped")
                || reason.starts_with("SendError: ")
                || reason.starts_with("RecvError: ")
        }
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteEntryKind {
    Directory,
    Symlink,
    File,
    Other,
}

impl RemoteEntryKind {
    fn from_mode(mode: Option<u32>) -> Self {
        match mode.map(|mode| mode & 0o170000) {
            Some(0o040000) => Self::Directory,
            Some(0o120000) => Self::Symlink,
            Some(0o100000) => Self::File,
            _ => Self::Other,
        }
    }

    pub fn is_dir(self) -> bool {
        matches!(self, Self::Directory)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub path: String,
    pub kind: RemoteEntryKind,
    pub points_to_dir: bool,
    pub size_bytes: Option<u64>,
    pub modified_unix: Option<u64>,
    pub permissions: String,
    pub raw_mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub owner: Option<String>,
    pub group: Option<String>,
}

impl RemoteEntry {
    pub fn is_navigable_dir(&self) -> bool {
        self.kind.is_dir() || self.points_to_dir
    }

    pub fn formatted_size(&self) -> String {
        if self.is_navigable_dir() {
            return "--".to_string();
        }
        self.size_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "--".to_string())
    }

    pub fn formatted_mtime(&self) -> String {
        let Some(ts) = self.modified_unix else {
            return "--".to_string();
        };
        let Some(dt_utc) = DateTime::from_timestamp(ts as i64, 0) else {
            return "--".to_string();
        };
        let local: DateTime<Local> = Local.from_utc_datetime(&dt_utc.naive_utc());
        local.format("%Y-%m-%d %H:%M").to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDirection {
    Upload,
    Download,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadConflictPolicy {
    FailIfExists,
    OverwriteSafe,
    SkipExisting,
    AutoRename,
}

#[derive(Debug, PartialEq, Eq)]
pub struct UploadPlanItem {
    pub local_path: PathBuf,
    pub remote_path: String,
    pub size_bytes: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct UploadBatchPlan {
    pub directories: Vec<String>,
    pub files: Vec<UploadPlanItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferStatus {
    Queued,
    Running,
    Completed,
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct TransferRecord {
    pub id: String,
    pub session_label: String,
    pub direction: TransferDirection,
    pub file_name: String,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub status: TransferStatus,
}

impl TransferRecord {
    pub fn progress_ratio(&self) -> Option<f32> {
        let total = self.bytes_total?;
        if total == 0 {
            return Some(1.0);
        }
        Some((self.bytes_done as f32 / total as f32).clamp(0.0, 1.0))
    }
}

#[derive(Clone)]
pub struct SftpService {
    handle: Arc<client::Handle<SshClientHandler>>,
    cached_session: Arc<AsyncMutex<Option<Arc<SftpSession>>>>,
    default_remote_dir: String,
    home_dir: Arc<OnceCell<String>>,
    accounts: Arc<OnceCell<(HashMap<u32, String>, HashMap<u32, String>)>>,
}

impl SftpService {
    /// Share an established SSH transport with the file manager.
    pub fn from_ssh_handle(
        handle: Arc<client::Handle<SshClientHandler>>,
        default_remote_dir: String,
    ) -> Self {
        Self {
            handle,
            cached_session: Arc::new(AsyncMutex::new(None)),
            default_remote_dir,
            home_dir: Arc::default(),
            accounts: Arc::default(),
        }
    }

    async fn create_new_sftp(&self) -> Result<Arc<SftpSession>> {
        let mut channel = self
            .handle
            .channel_open_session()
            .await
            .context("打开 SFTP 子通道失败")?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .context("远程服务器未开启 SFTP 子系统")?;
        let ack = timeout(STEP_IO_TIMEOUT, async {
            loop {
                match channel.wait().await {
                    Some(ChannelMsg::Success) => return Ok(()),
                    Some(ChannelMsg::Failure) => bail!("服务器拒绝启动 SFTP 子系统"),
                    Some(ChannelMsg::Close | ChannelMsg::Eof) | None => {
                        bail!("服务器在确认 SFTP 子系统前关闭了通道")
                    }
                    _ => {}
                }
            }
        })
        .await;
        let stream = channel.into_stream();
        ack.context("等待服务器确认 SFTP 子系统超时")??;
        let session = SftpSession::new(stream)
            .await
            .context("初始化 SFTP 会话失败")?;
        Ok(Arc::new(session))
    }

    async fn get_or_open_sftp(&self) -> Result<Arc<SftpSession>> {
        let mut guard = self.cached_session.lock().await;
        if let Some(existing) = guard.as_ref() {
            return Ok(Arc::clone(existing));
        }
        let fresh = self.create_new_sftp().await?;
        *guard = Some(Arc::clone(&fresh));
        Ok(fresh)
    }

    async fn reopen_sftp(&self, failed: &Arc<SftpSession>) -> Result<Arc<SftpSession>> {
        let mut guard = self.cached_session.lock().await;
        if let Some(session) = guard.as_ref()
            && !Arc::ptr_eq(session, failed)
        {
            return Ok(session.clone());
        }
        *guard = None;
        let fresh = self.create_new_sftp().await?;
        *guard = Some(fresh.clone());
        Ok(fresh)
    }

    pub async fn canonicalize(&self, path: &str) -> Result<String> {
        let sftp = self.get_or_open_sftp().await?;
        let result = match sftp.canonicalize(path).await {
            Err(err) if channel_failed(&err) => {
                self.reopen_sftp(&sftp).await?.canonicalize(path).await
            }
            result => result,
        };
        result.with_context(|| format!("解析远程路径 `{path}` 失败"))
    }

    /// Returns (remote home, initial browsing directory).
    pub async fn resolve_home_and_initial_dir(&self) -> Result<(String, String)> {
        let home = self
            .home_dir
            .get_or_try_init(|| self.canonicalize("."))
            .await?;
        Ok((
            home.clone(),
            self.configured_initial_dir().unwrap_or(home).to_owned(),
        ))
    }

    pub(crate) fn configured_initial_dir(&self) -> Option<&str> {
        (!self.default_remote_dir.is_empty()).then_some(self.default_remote_dir.as_str())
    }

    pub async fn resolve_initial_dir(&self) -> Result<String> {
        if let Some(dir) = self.configured_initial_dir() {
            return Ok(dir.to_owned());
        }
        Ok(self.resolve_home_and_initial_dir().await?.1)
    }

    pub async fn list_dir(&self, dir_path: &str) -> Result<Vec<RemoteEntry>> {
        let mut sftp = self.get_or_open_sftp().await?;
        let read_dir = match sftp.read_dir(dir_path).await {
            Err(err) if channel_failed(&err) => {
                sftp = self.reopen_sftp(&sftp).await?;
                sftp.read_dir(dir_path).await
            }
            result => result,
        }
        .with_context(|| format!("读取远程目录 `{dir_path}` 失败"))?;

        let mut items = Vec::new();
        for entry in read_dir {
            let name = entry.file_name();
            validate_single_remote_name(&name)?;
            let full_path = entry.path();
            let meta = entry.metadata();
            let kind = RemoteEntryKind::from_mode(meta.permissions);

            let mut points_to_dir = false;
            let mut size_bytes = meta.size;
            if kind == RemoteEntryKind::Symlink
                && let Ok(target_meta) = sftp.metadata(&full_path).await
            {
                points_to_dir = RemoteEntryKind::from_mode(target_meta.permissions).is_dir();
                if !points_to_dir {
                    size_bytes = target_meta.size;
                }
            }

            let permissions = meta
                .permissions
                .map(|p| FilePermissions::from(p).to_string())
                .unwrap_or_default();
            let (owner, group) = if meta.uid.is_some() || meta.gid.is_some() {
                let (users, groups) = self
                    .accounts
                    .get_or_init(|| async {
                        tokio::join!(
                            account_names(&sftp, "/etc/passwd"),
                            account_names(&sftp, "/etc/group")
                        )
                    })
                    .await;
                (
                    meta.uid.and_then(|id| users.get(&id).cloned()),
                    meta.gid.and_then(|id| groups.get(&id).cloned()),
                )
            } else {
                (None, None)
            };
            items.push(RemoteEntry {
                path: full_path,
                name,
                kind,
                points_to_dir,
                size_bytes,
                modified_unix: meta.mtime.map(u64::from),
                permissions,
                raw_mode: meta.permissions,
                uid: meta.uid,
                gid: meta.gid,
                owner,
                group,
            });
        }

        items.sort_by(|a, b| {
            b.is_navigable_dir()
                .cmp(&a.is_navigable_dir())
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(items)
    }

    pub async fn mkdir(&self, remote_path: &str) -> Result<()> {
        let sftp = self.get_or_open_sftp().await?;
        sftp.create_dir(remote_path)
            .await
            .with_context(|| format!("创建目录 `{remote_path}` 失败"))
    }

    pub async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let sftp = self.get_or_open_sftp().await?;
        sftp.rename(from, to)
            .await
            .with_context(|| format!("重命名 `{from}` -> `{to}` 失败"))
    }

    pub async fn ensure_remote_dir_all(&self, remote_dir: &str) -> Result<()> {
        if remote_dir.is_empty() {
            bail!("远程目录为空");
        }
        let sftp = self.get_or_open_sftp().await?;
        let mut missing = Vec::new();
        let mut current = remote_dir.to_owned();
        loop {
            match optional_if_missing(sftp.metadata(&current).await)
                .with_context(|| format!("读取远程目录 {current:?} 属性失败"))?
            {
                Some(attrs) if RemoteEntryKind::from_mode(attrs.permissions).is_dir() => break,
                Some(_) => bail!("远程路径 {current:?} 不是目录"),
                None => {
                    let parent = parent_remote_path(&current);
                    missing.push(current);
                    let Some(parent) = parent else { break };
                    current = parent;
                }
            }
        }
        for dir in missing.into_iter().rev() {
            if let Err(err) = sftp.create_dir(&dir).await {
                // SFTP v3 also reports EEXIST as FAILURE when another upload creates the directory.
                if matches!(&err, SftpError::Status(s) if s.status_code == StatusCode::Failure)
                    && sftp
                        .metadata(&dir)
                        .await
                        .is_ok_and(|m| RemoteEntryKind::from_mode(m.permissions).is_dir())
                {
                    continue;
                }
                return Err(err).with_context(|| format!("创建远程目录 {dir:?} 失败"));
            }
        }
        Ok(())
    }

    pub async fn create_empty_file(&self, remote_path: &str) -> Result<()> {
        let sftp = self.get_or_open_sftp().await?;
        let flags = OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::EXCLUDE;
        let file = sftp
            .open_with_flags(remote_path, flags)
            .await
            .with_context(|| format!("排他创建远程文件 {remote_path:?} 失败"))?;
        close_after(file, Ok(()))
            .await
            .with_context(|| format!("关闭远程文件 {remote_path:?} 失败"))
    }

    pub async fn remote_exists(&self, remote_path: &str) -> Result<bool> {
        let sftp = self.get_or_open_sftp().await?;
        let found = optional_if_missing(sftp.symlink_metadata(remote_path).await)
            .with_context(|| format!("检查远程路径 {remote_path:?} 是否存在失败"))?;
        Ok(found.is_some())
    }

    pub async fn remove(&self, remote_path: &str, is_real_dir: bool) -> Result<()> {
        let sftp = self.get_or_open_sftp().await?;
        if is_real_dir {
            sftp.remove_dir(remote_path)
                .await
                .with_context(|| format!("删除远程目录 `{remote_path}` 失败（请确认目录为空）"))
        } else {
            sftp.remove_file(remote_path)
                .await
                .with_context(|| format!("删除远程文件 `{remote_path}` 失败"))
        }
    }

    pub async fn read_text(&self, remote_path: &str) -> Result<String> {
        let sftp = self.get_or_open_sftp().await?;
        let meta = sftp
            .metadata(remote_path)
            .await
            .with_context(|| format!("读取文件属性 `{remote_path}` 失败"))?;
        if let Some(sz) = meta.size
            && sz > MAX_REMOTE_EDIT_BYTES
        {
            bail!(
                "文件大小为 {}，超过 2 MiB 在线编辑限制，请下载到本地编辑",
                format_bytes(sz)
            );
        }
        let bytes = read_file_bounded(&sftp, remote_path, MAX_REMOTE_EDIT_BYTES)
            .await
            .with_context(|| format!("读取远程文件 `{remote_path}` 失败"))?;
        String::from_utf8(bytes).context("该文件不是 UTF-8 文本文件")
    }

    pub async fn write_text(&self, remote_path: &str, content: String) -> Result<()> {
        let sftp = self.get_or_open_sftp().await?;
        write_remote(
            &sftp,
            content.as_bytes(),
            remote_path,
            UploadConflictPolicy::OverwriteSafe,
            |_| {},
        )
        .await?;
        Ok(())
    }

    pub async fn upload_local_file_with_progress<F>(
        &self,
        local_path: &Path,
        remote_path: &str,
        on_progress: F,
    ) -> Result<u64>
    where
        F: FnMut(u64, u64) + Send,
    {
        self.upload_local_file_with_policy(
            local_path,
            remote_path,
            UploadConflictPolicy::OverwriteSafe,
            on_progress,
        )
        .await
    }

    /// Returns the number of bytes uploaded (zero when SkipExisting skips the target).
    pub async fn upload_local_file_with_policy<F>(
        &self,
        local_path: &Path,
        remote_path: &str,
        policy: UploadConflictPolicy,
        mut on_progress: F,
    ) -> Result<u64>
    where
        F: FnMut(u64, u64) + Send,
    {
        let local_file = tokio::fs::File::open(local_path)
            .await
            .with_context(|| format!("打开本地文件 `{}` 失败", local_path.display()))?;

        let total = local_file.metadata().await?.len();
        let sftp = self.get_or_open_sftp().await?;
        write_remote(&sftp, local_file, remote_path, policy, |done| {
            on_progress(done, total)
        })
        .await
    }

    /// Streams a remote file to `local_path` in 64 KiB chunks with live progress callbacks.
    pub async fn download_to_local_with_progress<F>(
        &self,
        remote_path: &str,
        local_path: &Path,
        mut on_progress: F,
    ) -> Result<u64>
    where
        F: FnMut(u64, Option<u64>) + Send,
    {
        let sftp = self.get_or_open_sftp().await?;
        if let Some(parent) = local_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut file = sftp
            .open(remote_path)
            .await
            .with_context(|| format!("打开远程文件 {remote_path:?} 失败"))?;
        let result = async {
            let total = file.metadata().await?.size;
            let mut local = tokio::fs::File::create(local_path)
                .await
                .with_context(|| format!("创建本地文件 {} 失败", local_path.display()))?;
            copy_with_progress(&mut file, &mut local, |done| on_progress(done, total)).await
        }
        .await;
        close_after(file, result)
            .await
            .with_context(|| format!("下载远程文件 {remote_path:?} 失败"))
    }

    pub async fn upload_local_file(&self, local_path: &Path, remote_path: &str) -> Result<u64> {
        self.upload_local_file_with_progress(local_path, remote_path, |_, _| {})
            .await
    }

    pub async fn download_to_local(&self, remote_path: &str, local_path: &Path) -> Result<u64> {
        self.download_to_local_with_progress(remote_path, local_path, |_, _| {})
            .await
    }

    /// Downloads regular files and empty directories without following remote symlinks.
    pub async fn download_directory_to_local(
        &self,
        remote_dir: &str,
        local_dir: &Path,
    ) -> Result<u64> {
        let sftp = self.get_or_open_sftp().await?;
        let mut pending = vec![(remote_dir.to_owned(), local_dir.to_owned())];
        let mut bytes = 0;
        while let Some((remote, local)) = pending.pop() {
            let attrs = sftp
                .symlink_metadata(&remote)
                .await
                .with_context(|| format!("读取 {remote:?} 属性失败"))?;
            let kind = RemoteEntryKind::from_mode(attrs.permissions);
            if matches!(kind, RemoteEntryKind::Other | RemoteEntryKind::Symlink) {
                continue;
            }
            match tokio::fs::symlink_metadata(&local).await {
                Ok(meta) if meta.is_symlink() => {
                    bail!("本地下载目标 {} 是符号链接", local.display())
                }
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
                _ => {}
            }
            if kind.is_dir() {
                tokio::fs::create_dir_all(&local).await?;
                for entry in sftp
                    .read_dir(&remote)
                    .await
                    .with_context(|| format!("读取远程目录 {remote:?} 失败"))?
                {
                    let name = entry.file_name();
                    validate_local_download_name(&name)?;
                    pending.push((entry.path(), local.join(name)));
                }
            } else {
                bytes += self.download_to_local(&remote, &local).await?;
            }
        }
        Ok(bytes)
    }

    pub async fn remove_entries(&self, entries: &[RemoteEntry]) -> Result<usize> {
        let sftp = self.get_or_open_sftp().await?;
        let mut pending: Vec<_> = top_level_entries(entries)
            .into_iter()
            .rev()
            .map(|e| (e.path.clone(), false))
            .collect();
        let mut removed = 0;
        while let Some((path, visited)) = pending.pop() {
            let action = async {
                if visited {
                    sftp.remove_dir(&path).await?;
                } else {
                    let attrs = sftp.symlink_metadata(&path).await?;
                    if RemoteEntryKind::from_mode(attrs.permissions).is_dir() {
                        let children = sftp.read_dir(&path).await?;
                        pending.push((path.clone(), true));
                        for child in children {
                            validate_single_remote_name(&child.file_name())?;
                            pending.push((child.path(), false));
                        }
                        return Ok(());
                    }
                    sftp.remove_file(&path).await?;
                }
                removed += 1;
                Ok::<_, anyhow::Error>(())
            }
            .await;
            action.with_context(|| format!("删除 {path:?} 失败，此前已删除 {removed} 项"))?;
        }
        Ok(removed)
    }

    pub async fn apply_permissions_and_ownership(
        &self,
        paths: &[String],
        mode: Option<u32>,
        owner: Option<&str>,
        group: Option<&str>,
        recursive: bool,
    ) -> Result<()> {
        let owner = owner.filter(|s| !s.is_empty());
        let group = group.filter(|s| !s.is_empty());
        if paths.is_empty() || (mode.is_none() && owner.is_none() && group.is_none()) {
            return Ok(());
        }
        let numeric = [owner, group]
            .into_iter()
            .flatten()
            .all(|id| id.bytes().all(|b| b.is_ascii_digit()));
        if let [path] = paths
            && !recursive
            && numeric
        {
            let sftp = self.get_or_open_sftp().await?;
            let mut uid = owner
                .map(str::parse::<u32>)
                .transpose()
                .context("UID 超出范围")?;
            let mut gid = group
                .map(str::parse::<u32>)
                .transpose()
                .context("GID 超出范围")?;
            if uid.is_some() != gid.is_some() {
                let current = sftp
                    .metadata(path)
                    .await
                    .with_context(|| format!("读取 {path:?} 的 UID/GID 失败"))?;
                uid = Some(
                    uid.or(current.uid)
                        .with_context(|| format!("服务器未提供 {path:?} 的 UID"))?,
                );
                gid = Some(
                    gid.or(current.gid)
                        .with_context(|| format!("服务器未提供 {path:?} 的 GID"))?,
                );
            }
            for attrs in permission_attributes(mode, uid.zip(gid)) {
                sftp.set_metadata(path, attrs)
                    .await
                    .with_context(|| format!("修改 {path:?} 的属性失败"))?;
            }
            return Ok(());
        }
        let command = permissions_command(paths, mode, owner, group, recursive)?;
        exec_ssh_command(&self.handle, &command, None, SSH_EXEC_TIMEOUT).await?;
        Ok(())
    }

    pub async fn deploy_public_key(&self, public_key_line: &str) -> Result<KeyDeployOutcome> {
        deploy_public_key_on_handle(&self.handle, public_key_line).await
    }
}

fn top_level_entries(entries: &[RemoteEntry]) -> Vec<&RemoteEntry> {
    let dirs: HashSet<_> = entries
        .iter()
        .filter(|e| e.kind.is_dir())
        .map(|e| e.path.trim_end_matches('/'))
        .collect();
    let mut seen = HashSet::new();
    entries
        .iter()
        .filter(|e| {
            let path = e.path.trim_end_matches('/');
            seen.insert(path)
                && !path
                    .match_indices('/')
                    .any(|(i, _)| dirs.contains(&path[..i]))
        })
        .collect()
}

pub fn posix_sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn format_mode_octal(mode: u32) -> String {
    format!("{:04o}", mode & 0o7777)
}

pub fn parse_octal_mode(s: &str) -> Result<u32> {
    let s = s.trim();
    if !(3..=4).contains(&s.len()) || !s.bytes().all(|b| matches!(b, b'0'..=b'7')) {
        bail!("权限 {s:?} 必须是 3 到 4 位八进制数 (0000–7777)");
    }
    Ok(u32::from_str_radix(s, 8)?)
}

pub fn validate_single_remote_name(name: &str) -> Result<&str> {
    if matches!(name, "" | "." | "..") || name.contains(['/', '\0']) {
        bail!("无效的远程文件名 {name:?}");
    }
    Ok(name)
}

pub fn validate_local_download_name(name: &str) -> Result<&str> {
    validate_single_remote_name(name)?;
    let mut parts = Path::new(name).components();
    if !matches!((parts.next(), parts.next()), (Some(Component::Normal(n)), None) if n == name) {
        bail!("远程文件名 {name:?} 不能用作本地单个文件名");
    }
    Ok(name)
}

fn permission_attributes(
    mode: Option<u32>,
    ownership: Option<(u32, u32)>,
) -> impl Iterator<Item = FileAttributes> {
    let (uid, gid) = ownership.unzip();
    let mut attrs = FileAttributes {
        uid,
        gid,
        permissions: mode.map(|m| m & 0o7777),
        ..FileAttributes::empty()
    };
    // OpenSSH applies chown after chmod in one SETSTAT, which can clear the set-ID bits.
    let set_id =
        (ownership.is_some() && attrs.permissions.is_some_and(|m| m & 0o6000 != 0)).then(|| {
            FileAttributes {
                permissions: attrs.permissions.take(),
                ..FileAttributes::empty()
            }
        });
    std::iter::once(attrs).chain(set_id)
}

fn permissions_command(
    paths: &[String],
    mode: Option<u32>,
    owner: Option<&str>,
    group: Option<&str>,
    recursive: bool,
) -> Result<String> {
    if paths.iter().any(|s| s.contains('\0'))
        || [owner, group]
            .into_iter()
            .flatten()
            .any(|s| s.contains(['\0', ':']))
    {
        bail!("命令参数不能含 NUL，属主和属组字段不能含分隔符 ':'");
    }
    let flags = if recursive { " -R" } else { "" };
    let paths = paths
        .iter()
        .map(|p| posix_sh_quote(p))
        .collect::<Vec<_>>()
        .join(" ");
    let mut commands = Vec::new();
    let ownership = match (owner, group) {
        (Some(u), Some(g)) => Some(("chown", format!("{u}:{g}"))),
        (Some(u), None) => Some(("chown", u.to_owned())),
        (None, Some(g)) => Some(("chgrp", g.to_owned())),
        (None, None) => None,
    };
    if let Some((cmd, arg)) = ownership {
        commands.push(format!("{cmd}{flags} -- {} {paths}", posix_sh_quote(&arg)));
    }
    if let Some(mode) = mode {
        commands.push(format!(
            "chmod{flags} -- {} {paths}",
            format_mode_octal(mode)
        ));
    }
    Ok(commands.join(" && "))
}

pub async fn plan_local_upload_batch(
    sources: &[PathBuf],
    remote_base_dir: &str,
) -> Result<UploadBatchPlan> {
    if remote_base_dir.is_empty() {
        bail!("未指定远程上传目录");
    }
    let mut plan = UploadBatchPlan::default();
    let mut pending: Vec<_> = sources
        .iter()
        .rev()
        .map(|p| (p.clone(), remote_base_dir.to_owned()))
        .collect();
    while let Some((local_path, remote_parent)) = pending.pop() {
        let meta = tokio::fs::symlink_metadata(&local_path)
            .await
            .with_context(|| format!("读取本地路径 {} 失败", local_path.display()))?;
        if meta.is_symlink() {
            continue;
        }
        let name = local_path
            .file_name()
            .and_then(|n| n.to_str())
            .with_context(|| {
                format!(
                    "本地路径 {} 缺少可表示的 UTF-8 文件名",
                    local_path.display()
                )
            })?;
        let remote_path = join_remote_path(&remote_parent, validate_single_remote_name(name)?);
        if meta.is_dir() {
            let mut children = tokio::fs::read_dir(&local_path).await?;
            let mut paths = Vec::new();
            while let Some(child) = children.next_entry().await? {
                paths.push(child.path());
            }
            paths.sort();
            pending.extend(paths.into_iter().rev().map(|p| (p, remote_path.clone())));
            plan.directories.push(remote_path);
        } else if meta.is_file() {
            plan.files.push(UploadPlanItem {
                local_path,
                remote_path,
                size_bytes: meta.len(),
            });
        } else {
            bail!("无法上传特殊文件 {}", local_path.display());
        }
    }
    Ok(plan)
}

async fn close_after<T>(file: RemoteFile, result: Result<T>) -> Result<T> {
    let close = timeout(STEP_IO_TIMEOUT, file.close())
        .await
        .context("等待 SFTP CLOSE 超时")
        .and_then(|r| r.context("SFTP CLOSE 失败"));
    match (result, close) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(err), Err(close)) => Err(err.context(format!("关闭文件也失败了 ({close:#})"))),
        (Err(err), _) | (_, Err(err)) => Err(err),
    }
}

async fn read_file_bounded(sftp: &SftpSession, path: &str, max_bytes: u64) -> Result<Vec<u8>> {
    let mut file = sftp.open(path).await?;
    let mut bytes = Vec::new();
    let read = (&mut file).take(max_bytes + 1).read_to_end(&mut bytes).await;
    let bytes = close_after(file, read.map(|_| bytes).map_err(Into::into)).await?;
    if bytes.len() as u64 > max_bytes {
        bail!(
            "文件实际内容超过 {} 限制，请下载到本地查看或编辑",
            format_bytes(max_bytes)
        );
    }
    Ok(bytes)
}

async fn account_names(sftp: &SftpSession, path: &str) -> HashMap<u32, String> {
    let Ok(bytes) = read_file_bounded(sftp, path, 4 * 1024 * 1024).await else {
        return HashMap::new();
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(':');
            let name = fields.next()?;
            Some((fields.nth(1)?.parse().ok()?, name.to_owned()))
        })
        .collect()
}

async fn copy_with_progress(
    mut source: impl AsyncRead + Unpin,
    dest: &mut (impl AsyncWrite + Unpin),
    mut on_progress: impl FnMut(u64),
) -> Result<u64> {
    let mut buffer = vec![0; STREAM_CHUNK_BYTES];
    let mut bytes = 0;
    on_progress(0);
    loop {
        let n = source.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        timeout(STEP_IO_TIMEOUT, dest.write_all(&buffer[..n]))
            .await
            .context("等待分块写入超时")??;
        bytes += n as u64;
        on_progress(bytes);
    }
    timeout(STEP_IO_TIMEOUT, dest.flush())
        .await
        .context("等待文件刷新超时")??;
    Ok(bytes)
}

fn sibling_path(path: &str, name: &str) -> String {
    match path.rsplit_once('/') {
        Some((dir, _)) => format!("{dir}/{name}"),
        None => name.to_owned(),
    }
}

fn side_file(path: &str, suffix: &str) -> String {
    let name = path.rsplit('/').next().unwrap();
    let id = uuid::Uuid::new_v4().simple().to_string();
    sibling_path(path, &format!(".{name}.mica-{suffix}-{}", &id[..12]))
}

fn numbered_path(path: &str, n: usize) -> String {
    let name = path.rsplit('/').next().unwrap();
    let split = name.rfind('.').filter(|i| *i > 0).unwrap_or(name.len());
    let (stem, extension) = name.split_at(split);
    sibling_path(path, &format!("{stem} ({n}){extension}"))
}

async fn write_remote(
    sftp: &SftpSession,
    source: impl AsyncRead + Unpin,
    remote_path: &str,
    policy: UploadConflictPolicy,
    on_progress: impl FnMut(u64),
) -> Result<u64> {
    validate_single_remote_name(remote_path.rsplit('/').next().unwrap())?;
    let mut target = remote_path.to_owned();
    let mut number = 0;
    let existing = loop {
        let Some(mut attrs) = optional_if_missing(sftp.symlink_metadata(&target).await)
            .with_context(|| format!("检查上传目标 {target:?} 失败"))?
        else {
            break None;
        };
        match policy {
            UploadConflictPolicy::FailIfExists => bail!("远程路径 {target:?} 已存在"),
            UploadConflictPolicy::SkipExisting => return Ok(0),
            UploadConflictPolicy::AutoRename => {
                number += 1;
                target = numbered_path(remote_path, number);
            }
            UploadConflictPolicy::OverwriteSafe => {
                if RemoteEntryKind::from_mode(attrs.permissions) == RemoteEntryKind::Symlink {
                    target = sftp
                        .canonicalize(&target)
                        .await
                        .with_context(|| format!("解析目标链接 {target:?} 失败"))?;
                    attrs = sftp.metadata(&target).await?;
                }
                if RemoteEntryKind::from_mode(attrs.permissions) != RemoteEntryKind::File {
                    bail!(
                        "不能将 {target:?} 作为普通文件替换 (mode={:?})",
                        attrs.permissions
                    );
                }
                break Some(attrs);
            }
        }
    };
    let staged = side_file(&target, "part");
    let staged_open = sftp
        .open_with_flags_and_attributes(
            &staged,
            OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::EXCLUDE,
            FileAttributes {
                permissions: existing.as_ref().map(|_| 0o600),
                ..FileAttributes::empty()
            },
        )
        .await;
    let mut file = match staged_open {
        Ok(f) => f,
        Err(SftpError::Status(s))
            if s.status_code == StatusCode::PermissionDenied && existing.is_some() =>
        {
            // Directory is not writable by current user (e.g. `0755 root:root /etc/nginx`),
            // while existing file itself may be group/user-writable (`0664 root:deploy`): write in-place.
            let mut direct = sftp
                .open_with_flags(&target, OpenFlags::WRITE | OpenFlags::TRUNCATE)
                .await
                .with_context(|| {
                    format!("目录无权创建临时文件且直接写入目标文件 {target:?} 失败")
                })?;
            let write = copy_with_progress(source, &mut direct, on_progress).await;
            return close_after(direct, write)
                .await
                .with_context(|| format!("写入远程文件 {target:?} 失败"));
        }
        Err(err) => {
            return Err(err).with_context(|| format!("创建上传临时文件 {staged:?} 失败"));
        }
    };
    let write = async {
        let bytes = copy_with_progress(source, &mut file, on_progress).await?;
        if let Some(old) = &existing {
            // Only root (UID 0) holds CAP_CHOWN to assign foreign UIDs on staged temp files;
            // non-root users preserve file mode bits without failing on foreign owner EPERM.
            let ownership = if let Some(old_ids) = old.uid.zip(old.gid) {
                let new = file.metadata().await?;
                (new.uid == Some(0) && new.uid.zip(new.gid) != Some(old_ids)).then_some(old_ids)
            } else {
                None
            };
            for attrs in permission_attributes(old.permissions, ownership) {
                file.set_metadata(attrs)
                    .await
                    .context("保留原文件权限与归属失败")?;
            }
        }
        Ok(bytes)
    }
    .await;
    let result = match close_after(file, write).await {
        Ok(bytes) => commit_upload(sftp, &staged, &target, existing.is_some())
            .await
            .map(|()| bytes),
        Err(err) => Err(err),
    };
    if let Err(err) = result {
        // Only the exclusively created staging name belongs to this transfer.
        if let Err(cleanup) = optional_if_missing(sftp.remove_file(&staged).await) {
            return Err(err.context(format!("清理临时文件 {staged:?} 失败 ({cleanup})")));
        }
        return Err(err).with_context(|| format!("上传到 {target:?} 失败"));
    }
    result
}

async fn commit_upload(
    sftp: &SftpSession,
    staged: &str,
    target: &str,
    replace: bool,
) -> Result<()> {
    if !replace {
        // SSH_FXP_RENAME in v3 requires a nonexistent destination.
        return sftp
            .rename(staged, target)
            .await
            .with_context(|| format!("提交 {staged:?} 到 {target:?} 失败"));
    }
    // russh-sftp 2.4 does not expose posix-rename. Keep the original until both renames succeed.
    let backup = side_file(target, "backup");
    sftp.rename(target, &backup)
        .await
        .with_context(|| format!("备份 {target:?} 到 {backup:?} 失败"))?;
    if let Err(err) = sftp.rename(staged, target).await {
        if matches!(&err, SftpError::Status(_)) && !channel_failed(&err) {
            sftp.rename(&backup, target)
                .await
                .with_context(|| format!("提交失败 ({err})，恢复 {backup:?} 到 {target:?} 失败"))?;
            return Err(err).with_context(|| format!("提交失败，已恢复 {target:?}"));
        }
        return Err(err)
            .with_context(|| format!("提交 {target:?} 的结果未知，原文件备份在 {backup:?}"));
    }
    sftp.remove_file(&backup)
        .await
        .with_context(|| format!("已提交 {target:?}，清理原文件备份 {backup:?} 失败"))
}

pub fn join_remote_path(dir: &str, child: &str) -> String {
    let trimmed_dir = dir.trim_end_matches('/');
    let trimmed_child = child.trim_start_matches('/');
    if trimmed_dir.is_empty() {
        format!("/{trimmed_child}")
    } else {
        format!("{trimmed_dir}/{trimmed_child}")
    }
}

pub fn parent_remote_path(path: &str) -> Option<String> {
    let normalized = path.trim_end_matches('/');
    if normalized.is_empty() || normalized == "/" {
        return None;
    }
    match normalized.rfind('/') {
        Some(0) => Some("/".to_string()),
        Some(idx) => Some(normalized[..idx].to_string()),
        None => None,
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_transport_failures_reopen_the_subchannel() {
        use russh_sftp::protocol::{Status, StatusCode};
        for status_code in [
            StatusCode::NoSuchFile,
            StatusCode::PermissionDenied,
            StatusCode::Failure,
        ] {
            assert!(!channel_failed(&SftpError::Status(Status {
                id: 1,
                status_code,
                error_message: "server rejected request".into(),
                language_tag: String::new(),
            })));
        }
        assert!(!channel_failed(&SftpError::UnexpectedPacket));
        assert!(!channel_failed(&SftpError::Limited("packet limit".into())));
        assert!(!channel_failed(&SftpError::UnexpectedBehavior(
            "no file".into()
        )));
        assert!(channel_failed(&SftpError::IO("broken pipe".into())));
        assert!(channel_failed(&SftpError::Timeout));
        assert!(channel_failed(&SftpError::UnexpectedBehavior(
            "session closed".into()
        )));
    }

    #[test]
    fn remote_path_helpers_work() {
        assert_eq!(join_remote_path("/", "etc"), "/etc");
        assert_eq!(join_remote_path("/var/log/", "nginx"), "/var/log/nginx");
        assert_eq!(parent_remote_path("/var/log"), Some("/var".to_string()));
        assert_eq!(parent_remote_path("/var"), Some("/".to_string()));
        assert_eq!(parent_remote_path("/"), None);
    }

    #[test]
    fn exact_type_bits_and_all_permission_bits_are_preserved() {
        for (mode, kind) in [
            (0o040755, RemoteEntryKind::Directory),
            (0o120777, RemoteEntryKind::Symlink),
            (0o104755, RemoteEntryKind::File),
            (0o060660, RemoteEntryKind::Other),
            (0o140777, RemoteEntryKind::Other),
            (0o010600, RemoteEntryKind::Other),
        ] {
            assert_eq!(RemoteEntryKind::from_mode(Some(mode)), kind);
        }
        assert_eq!(RemoteEntryKind::from_mode(None), RemoteEntryKind::Other);
        for mode in 0..=0o7777 {
            let octal = format_mode_octal(0o100000 | mode);
            assert_eq!(octal.len(), 4);
            assert_eq!(parse_octal_mode(&octal).unwrap(), mode);
        }
        assert_eq!(parse_octal_mode("755").unwrap(), 0o755);
        for bad in ["", "07", "+77", "77777", "0088"] {
            assert!(parse_octal_mode(bad).is_err());
        }
    }

    #[test]
    fn numeric_ownership_is_paired_and_set_id_bits_are_applied_last() {
        let packets = |mode, ids| {
            permission_attributes(Some(mode), ids)
                .map(|a| (a.uid, a.gid, a.permissions))
                .collect::<Vec<_>>()
        };
        let ids = Some((123, 456));
        assert_eq!(packets(0o640, ids), [(Some(123), Some(456), Some(0o640))]);
        assert_eq!(
            packets(0o6750, ids),
            [(Some(123), Some(456), None), (None, None, Some(0o6750))]
        );
        assert_eq!(packets(0o6750, None), [(None, None, Some(0o6750))]);
    }

    #[test]
    fn remote_names_and_quoted_permission_commands_keep_posix_arguments() {
        for name in [" ", "中文", "-rf", "it's\nmine", r"a\b"] {
            assert_eq!(validate_single_remote_name(name).unwrap(), name);
        }
        for bad in ["", ".", "..", "x/y", "x\0y"] {
            assert!(validate_single_remote_name(bad).is_err());
        }
        assert_eq!(posix_sh_quote("-it's\nmine"), "'-it'\\''s\nmine'");
        let paths = ["-a".into(), "x'y z".into()];
        assert_eq!(
            permissions_command(&paths, Some(0o4755), Some("a.b-$"), Some("g_1"), true).unwrap(),
            "chown -R -- 'a.b-$:g_1' '-a' 'x'\\''y z' && chmod -R -- 4755 '-a' 'x'\\''y z'"
        );
        assert_eq!(
            permissions_command(&paths, None, None, Some("group-name"), false).unwrap(),
            "chgrp -- 'group-name' '-a' 'x'\\''y z'"
        );
        assert_eq!(numbered_path("/.profile", 1), "/.profile (1)");
        assert_eq!(
            numbered_path("some.dir/a.tar.gz", 2),
            "some.dir/a.tar (2).gz"
        );
    }

    #[tokio::test]
    async fn local_batch_includes_empty_directories_and_skips_symlinks() {
        let root = std::env::temp_dir().join(format!("mica-plan-{}", uuid::Uuid::new_v4()));
        let source = root.join("tree");
        let leaf = source.join("sub").join("-'文件");
        tokio::fs::create_dir_all(source.join("empty"))
            .await
            .unwrap();
        tokio::fs::create_dir(source.join("sub")).await.unwrap();
        tokio::fs::write(&leaf, b"contents").await.unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&source, source.join("sub/back")).unwrap();
        let plan = plan_local_upload_batch(&[source], "/uploads")
            .await
            .unwrap();
        assert_eq!(
            plan.directories,
            ["/uploads/tree", "/uploads/tree/empty", "/uploads/tree/sub"]
        );
        assert_eq!(
            plan.files,
            [UploadPlanItem {
                local_path: leaf,
                remote_path: "/uploads/tree/sub/-'文件".into(),
                size_bytes: 8
            }]
        );
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[test]
    fn deletion_keeps_top_level_paths_and_does_not_treat_links_as_parents() {
        let entry = |path: &str, kind| RemoteEntry {
            name: path.rsplit('/').next().unwrap().into(),
            path: path.into(),
            kind,
            points_to_dir: kind == RemoteEntryKind::Symlink,
            raw_mode: None,
            size_bytes: None,
            modified_unix: None,
            permissions: String::new(),
            uid: None,
            gid: None,
            owner: None,
            group: None,
        };
        use RemoteEntryKind::{Directory, File, Symlink};
        let entries = [
            entry("/a/b/c", File),
            entry("/a", Directory),
            entry("/a/b", Directory),
            entry("/ab", File),
            entry("/ab", File),
            entry("/link", Symlink),
        ];
        assert_eq!(
            top_level_entries(&entries)
                .iter()
                .map(|e| e.path.as_str())
                .collect::<Vec<_>>(),
            ["/a", "/ab", "/link"]
        );
    }

    #[tokio::test]
    async fn overwrite_preserves_original_on_remote_close_or_commit_failure() {
        use parking_lot::Mutex;
        use russh_sftp::{
            protocol::{Attrs, Handle, Status},
            server,
        };
        struct Peer {
            files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
            fail_at: &'static str,
        }
        fn ok(id: u32) -> Status {
            Status {
                id,
                status_code: StatusCode::Ok,
                error_message: String::new(),
                language_tag: String::new(),
            }
        }
        impl server::Handler for Peer {
            type Error = StatusCode;
            fn unimplemented(&self) -> StatusCode {
                StatusCode::OpUnsupported
            }
            async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
                if !self.files.lock().contains_key(&path) {
                    return Err(StatusCode::NoSuchFile);
                }
                Ok(Attrs {
                    id,
                    attrs: FileAttributes {
                        permissions: Some(0o100640),
                        ..FileAttributes::empty()
                    },
                })
            }
            async fn open(
                &mut self,
                id: u32,
                filename: String,
                flags: OpenFlags,
                _: FileAttributes,
            ) -> Result<Handle, StatusCode> {
                assert!(
                    flags.contains(OpenFlags::EXCLUDE)
                        && filename.starts_with(".target.mica-part-")
                );
                assert!(
                    self.files
                        .lock()
                        .insert(filename.clone(), Vec::new())
                        .is_none()
                );
                Ok(Handle {
                    id,
                    handle: filename,
                })
            }
            async fn write(
                &mut self,
                id: u32,
                handle: String,
                _: u64,
                data: Vec<u8>,
            ) -> Result<Status, StatusCode> {
                self.files.lock().get_mut(&handle).unwrap().extend(data);
                Ok(ok(id))
            }
            async fn fsetstat(
                &mut self,
                id: u32,
                _: String,
                attrs: FileAttributes,
            ) -> Result<Status, StatusCode> {
                assert_eq!(attrs.permissions, Some(0o640));
                Ok(ok(id))
            }
            async fn close(&mut self, id: u32, _: String) -> Result<Status, StatusCode> {
                if self.fail_at == "close" {
                    return Err(StatusCode::PermissionDenied);
                }
                Ok(ok(id))
            }
            async fn rename(
                &mut self,
                id: u32,
                from: String,
                to: String,
            ) -> Result<Status, StatusCode> {
                assert_ne!(self.fail_at, "close", "rename before confirmed CLOSE");
                if self.fail_at == "commit" && from.starts_with(".target.mica-part-") {
                    return Err(StatusCode::PermissionDenied);
                }
                let mut files = self.files.lock();
                let data = files.remove(&from).ok_or(StatusCode::NoSuchFile)?;
                assert!(files.insert(to, data).is_none());
                Ok(ok(id))
            }
            async fn remove(&mut self, id: u32, path: String) -> Result<Status, StatusCode> {
                self.files
                    .lock()
                    .remove(&path)
                    .ok_or(StatusCode::NoSuchFile)?;
                Ok(ok(id))
            }
        }
        for fail_at in ["close", "commit", "success"] {
            let files = Arc::new(Mutex::new(HashMap::from([(
                "target".into(),
                b"original".to_vec(),
            )])));
            let (client, server_stream) = tokio::io::duplex(65536);
            server::run(
                server_stream,
                Peer {
                    files: files.clone(),
                    fail_at,
                },
            )
            .await;
            let session = SftpSession::new(client).await.unwrap();
            let write = write_remote(
                &session,
                b"replacement".as_slice(),
                "target",
                UploadConflictPolicy::OverwriteSafe,
                |_| {},
            )
            .await;
            let expected = if fail_at == "success" {
                assert_eq!(write.unwrap(), 11);
                b"replacement".as_slice()
            } else {
                assert!(format!("{:#}", write.unwrap_err()).contains("Permission denied"));
                b"original".as_slice()
            };
            assert_eq!(
                *files.lock(),
                HashMap::from([("target".into(), expected.to_vec())])
            );
            session.close().await.unwrap();
        }
    }
}
