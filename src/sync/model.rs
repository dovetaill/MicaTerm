use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::{Zeroize, ZeroizeOnDrop};

use super::crypto::KdfParams;
use crate::domain::{
    AppSettings, DoubleClickAction, KeychainEntry, RightClickAction, SecretPayload, ShortcutAction,
    ShortcutChord, ShortcutConfig, SnippetItem, SshHostConfig,
};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum SyncProviderKind {
    JianguoyunWebDav,
    GenericWebDav,
    TencentCos,
    AliyunOss,
    QiniuKodo,
    GenericS3,
    GitHub,
    GitLab,
    Gitee,
    GenericGit,
}

impl SyncProviderKind {
    pub const ALL: [Self; 10] = [
        Self::JianguoyunWebDav,
        Self::GenericWebDav,
        Self::TencentCos,
        Self::AliyunOss,
        Self::QiniuKodo,
        Self::GenericS3,
        Self::GitHub,
        Self::GitLab,
        Self::Gitee,
        Self::GenericGit,
    ];

    pub fn storage_key(self) -> &'static str {
        match self {
            Self::JianguoyunWebDav => "jianguoyun_webdav",
            Self::GenericWebDav => "generic_webdav",
            Self::TencentCos => "tencent_cos",
            Self::AliyunOss => "aliyun_oss",
            Self::QiniuKodo => "qiniu_kodo",
            Self::GenericS3 => "generic_s3",
            Self::GitHub => "github",
            Self::GitLab => "gitlab",
            Self::Gitee => "gitee",
            Self::GenericGit => "generic_git",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::JianguoyunWebDav => "坚果云 WebDAV",
            Self::GenericWebDav => "通用 WebDAV",
            Self::TencentCos => "腾讯云 COS",
            Self::AliyunOss => "阿里云 OSS",
            Self::QiniuKodo => "七牛云 Kodo",
            Self::GenericS3 => "通用 S3",
            Self::GitHub => "GitHub",
            Self::GitLab => "GitLab",
            Self::Gitee => "Gitee 码云",
            Self::GenericGit => "通用 Git",
        }
    }

    pub fn is_webdav(self) -> bool {
        matches!(self, Self::JianguoyunWebDav | Self::GenericWebDav)
    }

    pub fn is_s3(self) -> bool {
        matches!(
            self,
            Self::TencentCos | Self::AliyunOss | Self::QiniuKodo | Self::GenericS3
        )
    }

    pub fn is_git(self) -> bool {
        matches!(
            self,
            Self::GitHub | Self::GitLab | Self::Gitee | Self::GenericGit
        )
    }

    pub fn default_endpoint(self) -> &'static str {
        match self {
            Self::JianguoyunWebDav => "https://dav.jianguoyun.com/dav/",
            _ => "", // User-supplied or derived from the selected S3 region.
        }
    }

    pub fn default_path_style(self) -> bool {
        self == Self::GenericS3
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncScopeConfig {
    pub hosts: bool,
    pub keychain: bool,
    pub snippets: bool,
    pub settings_themes: bool,
}

impl Default for SyncScopeConfig {
    fn default() -> Self {
        Self {
            hosts: true,
            keychain: true,
            snippets: true,
            settings_themes: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncConfig {
    pub enabled: bool,
    pub auto_sync: bool,
    pub poll_interval_secs: u64,
    pub snapshot_retention: usize,
    pub device_id: String,
    pub device_name: String,
    pub vault_id: Option<String>,
    pub provider: SyncProviderKind,
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub remote_prefix: String,
    pub path_style: bool,
    pub username_or_access_key: String,
    pub scopes: SyncScopeConfig,
    #[serde(default)]
    pub git_branch: Option<String>,
    #[serde(default)]
    pub git_web_base: Option<String>,
}

impl Default for SyncConfig {
    fn default() -> Self {
        let provider = SyncProviderKind::JianguoyunWebDav;
        let device_name = std::env::var_os("COMPUTERNAME")
            .or_else(|| std::env::var_os("HOSTNAME"))
            .unwrap_or_else(|| std::env::consts::OS.into());
        Self {
            enabled: false,
            auto_sync: true,
            poll_interval_secs: 600,
            snapshot_retention: 30,
            device_id: Uuid::new_v4().to_string(),
            device_name: device_name.to_string_lossy().into_owned(),
            vault_id: None,
            provider,
            endpoint: provider.default_endpoint().into(),
            region: String::new(),
            bucket: String::new(),
            remote_prefix: "MicaTerm".into(),
            path_style: provider.default_path_style(),
            username_or_access_key: String::new(),
            scopes: SyncScopeConfig::default(),
            git_branch: None,
            git_web_base: None,
        }
    }
}

impl SyncConfig {
    pub fn reset_for_provider(&self, provider: SyncProviderKind) -> Self {
        Self {
            provider,
            endpoint: provider.default_endpoint().into(),
            region: String::new(),
            bucket: String::new(),
            remote_prefix: if provider.is_git() { "" } else { "MicaTerm" }.into(),
            path_style: provider.default_path_style(),
            username_or_access_key: String::new(),
            git_branch: None,
            git_web_base: None,
            vault_id: None,
            ..self.clone()
        }
    }

    pub fn has_configured_target(&self) -> bool {
        self.enabled
            || self.vault_id.is_some()
            || !self.username_or_access_key.trim().is_empty()
            || self.endpoint.trim() != self.provider.default_endpoint()
            || !self.bucket.trim().is_empty()
            || self.git_branch.is_some()
            || self.git_web_base.is_some()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncSavedProfile {
    pub provider: SyncProviderKind,
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub remote_prefix: String,
    pub path_style: bool,
    pub username_or_access_key: String,
    #[serde(default)]
    pub git_branch: Option<String>,
    #[serde(default)]
    pub git_web_base: Option<String>,
    #[serde(default)]
    pub vault_id: Option<String>,
    pub scopes: SyncScopeConfig,
}

impl SyncSavedProfile {
    pub fn from_config(config: &SyncConfig) -> Self {
        Self {
            provider: config.provider,
            endpoint: config.endpoint.clone(),
            region: config.region.clone(),
            bucket: config.bucket.clone(),
            remote_prefix: config.remote_prefix.clone(),
            path_style: config.path_style,
            username_or_access_key: config.username_or_access_key.clone(),
            git_branch: config.git_branch.clone(),
            git_web_base: config.git_web_base.clone(),
            vault_id: config.vault_id.clone(),
            scopes: config.scopes.clone(),
        }
    }

    pub fn apply_to_config(&self, base: &SyncConfig) -> SyncConfig {
        SyncConfig {
            provider: self.provider,
            endpoint: self.endpoint.clone(),
            region: self.region.clone(),
            bucket: self.bucket.clone(),
            remote_prefix: self.remote_prefix.clone(),
            path_style: self.path_style,
            username_or_access_key: self.username_or_access_key.clone(),
            git_branch: self.git_branch.clone(),
            git_web_base: self.git_web_base.clone(),
            vault_id: self.vault_id.clone(),
            scopes: self.scopes.clone(),
            ..base.clone()
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncSavedProfiles {
    #[serde(default)]
    pub by_provider: BTreeMap<String, SyncSavedProfile>,
}

impl SyncSavedProfiles {
    pub fn get(&self, provider: SyncProviderKind) -> Option<&SyncSavedProfile> {
        self.by_provider.get(provider.storage_key())
    }

    pub fn upsert_from_config(&mut self, config: &SyncConfig) {
        self.by_provider.insert(
            config.provider.storage_key().into(),
            SyncSavedProfile::from_config(config),
        );
    }

    pub fn remove(&mut self, provider: SyncProviderKind) -> Option<SyncSavedProfile> {
        self.by_provider.remove(provider.storage_key())
    }
}

#[derive(Default, Clone, Serialize, Deserialize, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct SyncBackendSecret {
    #[serde(default)]
    pub password_or_secret_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_private_key_pem: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_passphrase: Option<String>,
}

impl SyncBackendSecret {
    pub fn password(value: impl Into<String>) -> Self {
        Self {
            password_or_secret_key: value.into(),
            ssh_private_key_pem: None,
            ssh_passphrase: None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SyncError {
    MissingMasterKey,
    InvalidMasterPassword,
    ManifestTampered,
    CorruptedSnapshot(String),
    ResourceLimitExceeded(String),
    VaultMismatch {
        local_vault_id: String,
        remote_vault_id: String,
    },
    AuthFailed(String),
    RepositoryNotPrivate {
        visibility: String,
    },
    UntrustedSshHost {
        host: String,
        port: u16,
        fingerprint: String,
    },
    RateLimited {
        retry_after_secs: Option<u64>,
        message: String,
    },
    PreconditionFailed,
    BucketNotFound(String),
    NotFound(String),
    Network(String),
    Storage(String),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingMasterKey => f.write_str("请输入同步加密主密码以解锁此设备"),
            Self::InvalidMasterPassword => {
                f.write_str("同步主密码不匹配（或远端密钥校验块已损坏）")
            }
            Self::ManifestTampered => {
                f.write_str("远端同步清单完整性校验失败（Manifest MAC 不匹配）")
            }
            Self::CorruptedSnapshot(msg) => write!(f, "加密同步快照损坏或认证失败：{msg}"),
            Self::ResourceLimitExceeded(msg) => write!(f, "远端同步参数超出安全限制：{msg}"),
            Self::VaultMismatch {
                local_vault_id,
                remote_vault_id,
            } => write!(
                f,
                "云端金库标识不匹配（本机 {local_vault_id}，远端 {remote_vault_id}）"
            ),
            Self::AuthFailed(msg) => write!(f, "云存储鉴权失败：{msg}"),
            Self::RepositoryNotPrivate { visibility } => write!(
                f,
                "安全策略拦截：检测到目标 Git 仓库为非私有状态（{visibility}），请先在托管平台将其设为私有（Private）仓库后再同步"
            ),
            Self::UntrustedSshHost {
                host,
                port,
                fingerprint,
            } => write!(
                f,
                "SSH 主机 {host}:{port} 尚未受信任，请前往同步设置确认主机指纹 {fingerprint}"
            ),
            Self::RateLimited {
                retry_after_secs,
                message,
            } => {
                write!(f, "云存储触发频率限制：{message}")?;
                if let Some(seconds) = retry_after_secs {
                    write!(f, "（建议 {seconds} 秒后重试）")?;
                }
                Ok(())
            }
            Self::PreconditionFailed => f.write_str("远端并发写入条件冲突（远端状态已更新）"),
            Self::BucketNotFound(msg) => write!(f, "未找到远端存储桶：{msg}"),
            Self::NotFound(msg) => write!(f, "未找到远端同步对象：{msg}"),
            Self::Network(msg) => write!(f, "云同步网络异常：{msg}"),
            Self::Storage(msg) => write!(f, "云同步存储错误：{msg}"),
        }
    }
}

impl std::error::Error for SyncError {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncedRecord<T> {
    pub id: String,
    pub updated_at_ms: i64,
    pub updated_by: String,
    pub value: T,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum SyncedNodeKind {
    Folder,
    Host(Box<SshHostConfig>),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostRecord {
    pub parent_id: Option<String>,
    pub name: String,
    pub kind: SyncedNodeKind,
    pub secrets: SecretPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeychainRecord {
    pub entry: KeychainEntry,
    pub secrets: SecretPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustomThemeBlob {
    pub file_name: String,
    pub content: String,
}

pub fn canonical_theme_sync_id(file_name: &str) -> anyhow::Result<String> {
    if file_name.is_empty()
        || file_name == "."
        || file_name == ".."
        || file_name.contains(['/', '\\', ':'])
        || file_name.chars().any(char::is_control)
    {
        anyhow::bail!("非法的同步主题文件名 {file_name:?}");
    }
    Ok(file_name.to_ascii_lowercase())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncableSettings {
    pub dark_mode: bool,
    pub dark_theme: String,
    pub light_theme: String,
    pub tint_ui_with_theme: bool,
    pub font_family: String,
    pub scrollback_lines: usize,
    pub follow_sftp_cwd: bool,
    pub command_blocks: bool,
    pub semantic_highlighting: bool,
    pub code_highlighting: bool,
    pub overview_markers: bool,
    pub double_click_action: DoubleClickAction,
    pub right_click_action: RightClickAction,
    pub copy_on_select: bool,
    pub windows_linux_shortcuts: BTreeMap<ShortcutAction, Option<ShortcutChord>>,
    pub macos_shortcuts: BTreeMap<ShortcutAction, Option<ShortcutChord>>,
}

impl SyncableSettings {
    pub fn from_local(
        settings: &AppSettings,
        other_os_shortcuts: &BTreeMap<ShortcutAction, Option<ShortcutChord>>,
    ) -> Self {
        let local = settings.shortcuts.overrides_map();
        let (windows_linux, macos) = if cfg!(target_os = "macos") {
            (other_os_shortcuts, local)
        } else {
            (local, other_os_shortcuts)
        };
        Self {
            dark_mode: settings.dark_mode,
            dark_theme: settings.dark_theme.clone(),
            light_theme: settings.light_theme.clone(),
            tint_ui_with_theme: settings.tint_ui_with_theme,
            font_family: settings.font_family.clone(),
            scrollback_lines: settings.scrollback_lines,
            follow_sftp_cwd: settings.follow_sftp_cwd,
            command_blocks: settings.command_blocks,
            semantic_highlighting: settings.semantic_highlighting,
            code_highlighting: settings.code_highlighting,
            overview_markers: settings.overview_markers,
            double_click_action: settings.double_click_action,
            right_click_action: settings.right_click_action,
            copy_on_select: settings.copy_on_select,
            windows_linux_shortcuts: windows_linux.clone(),
            macos_shortcuts: macos.clone(),
        }
    }

    pub fn apply_to_local(&self, settings: &mut AppSettings) {
        settings.dark_mode = self.dark_mode;
        settings.dark_theme = crate::domain::normalize_legacy_theme_id(&self.dark_theme, true)
            .map_or_else(|| self.dark_theme.clone(), str::to_string);
        settings.light_theme = crate::domain::normalize_legacy_theme_id(&self.light_theme, false)
            .map_or_else(|| self.light_theme.clone(), str::to_string);
        settings.tint_ui_with_theme = self.tint_ui_with_theme;
        settings.font_family.clone_from(&self.font_family);
        settings.scrollback_lines = self.scrollback_lines;
        settings.follow_sftp_cwd = self.follow_sftp_cwd;
        settings.command_blocks = self.command_blocks;
        settings.semantic_highlighting = self.semantic_highlighting;
        settings.code_highlighting = self.code_highlighting;
        settings.overview_markers = self.overview_markers;
        settings.double_click_action = self.double_click_action;
        settings.right_click_action = self.right_click_action;
        settings.copy_on_select = self.copy_on_select;
        let local = if cfg!(target_os = "macos") {
            &self.macos_shortcuts
        } else {
            &self.windows_linux_shortcuts
        };
        settings.shortcuts = ShortcutConfig::from_overrides_map(local.clone());
    }

    pub fn other_os_shortcuts(&self) -> &BTreeMap<ShortcutAction, Option<ShortcutChord>> {
        if cfg!(target_os = "macos") {
            &self.windows_linux_shortcuts
        } else {
            &self.macos_shortcuts
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum EntityKind {
    Host,
    Keychain,
    Snippet,
    CustomTheme,
}

impl EntityKind {
    pub fn key(self, id: &str) -> String {
        let kind = match self {
            Self::Host => "host",
            Self::Keychain => "keychain",
            Self::Snippet => "snippet",
            Self::CustomTheme => "custom_theme",
        };
        format!("{kind}:{id}")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Tombstone {
    pub kind: EntityKind,
    pub id: String,
    pub deleted_at_ms: i64,
    pub deleted_by: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncVaultPayload {
    pub hosts: BTreeMap<String, SyncedRecord<HostRecord>>,
    pub keychain: BTreeMap<String, SyncedRecord<KeychainRecord>>,
    pub snippets: BTreeMap<String, SyncedRecord<SnippetItem>>,
    pub custom_themes: BTreeMap<String, SyncedRecord<CustomThemeBlob>>,
    pub settings: Option<SyncedRecord<SyncableSettings>>,
    pub tombstones: BTreeMap<String, Tombstone>,
}

impl SyncVaultPayload {
    /// A later local edit must sort after the state just received, even from a faster clock.
    pub fn next_edit_time(&self, now_ms: i64) -> i64 {
        self.hosts
            .values()
            .map(|r| r.updated_at_ms)
            .chain(self.keychain.values().map(|r| r.updated_at_ms))
            .chain(self.snippets.values().map(|r| r.updated_at_ms))
            .chain(self.custom_themes.values().map(|r| r.updated_at_ms))
            .chain(self.settings.iter().map(|r| r.updated_at_ms))
            .chain(self.tombstones.values().map(|t| t.deleted_at_ms))
            .max()
            .map_or(now_ms, |latest| now_ms.max(latest.saturating_add(1)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncSnapshotBundle {
    pub schema_version: u32,
    pub vault_id: String,
    pub commit_id: String,
    pub revision: u64,
    pub parent_commit_ids: Vec<String>,
    pub created_at_ms: i64,
    pub device_id: String,
    pub device_name: String,
    pub payload: SyncVaultPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteManifest {
    pub schema_version: u32,
    pub vault_id: String,
    pub kdf: KdfParams,
    pub key_verifier_b64: String,
    pub head_revision: u64,
    pub head_commit_id: String,
    pub head_snapshot_key: String,
    pub head_sha256_hex: String,
    pub recent_commits: Vec<String>,
    pub mac_b64: String,
}
