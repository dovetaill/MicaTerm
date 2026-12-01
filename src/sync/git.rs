use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use bytes::{Bytes, BytesMut};
use http::{HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use russh::{Channel, ChannelMsg, client};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use url::{Host, Url};
use zeroize::Zeroizing;

use super::{
    backend::{MANIFEST, SNAPSHOTS, is_snapshot},
    engine::storage_error,
    git_pack::{
        GitObjKind, GitObjects, GitOid, GitTreeEntry, MAX_PACK_BYTES, PKT_FLUSH, PktLine,
        TREE_MODE, apply_tree_mutations, demux_sideband, encode_commit, encode_pack_v2,
        encode_pkt_line, parse_commit_tree, parse_tree, take_pkt_line, unpack_v2,
    },
    http_client::{
        DEFAULT_TIMEOUT, HttpResponse, SyncHttpClient, basic_authorization, check_relative_path,
        decode_component, encode_component, encode_uri_path_segments,
    },
    local_store::atomic_write,
    model::{SyncBackendSecret, SyncConfig, SyncError, SyncProviderKind},
};
use crate::{
    domain::models::{ResolvedAuthMaterial, ResolvedSshConfig},
    sftp::posix_sh_quote,
    ssh::{
        KnownHostsStore, SshSessionEvent,
        client::{
            SSH_EXEC_TIMEOUT, SshClientHandler, UntrustedHostKeyError,
            connect_authenticated_ssh_handle,
        },
        inspect_private_key,
    },
};

const UPLOAD: &str = "git-upload-pack";
const RECEIVE: &str = "git-receive-pack";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitRemote {
    Https {
        clone_url: Url,
    },
    Ssh {
        user: String,
        host: String,
        port: u16,
        repo_path: String,
    },
}

#[derive(Debug, Clone, Eq)]
pub struct NormalizedGitTarget {
    pub provider: SyncProviderKind,
    pub remote: GitRemote,
    pub repo_full_path: String,
    pub web_base: Option<Url>,
    pub branch: Option<String>,
    pub key_prefix: String,
}

impl GitRemote {
    // Keep clone spelling for transport, but use the same identity for comparison and caching.
    fn identity(&self) -> (&str, Option<(&str, &str, u16)>) {
        match self {
            Self::Https { clone_url } => (without_git_suffix(clone_url.as_str()), None),
            Self::Ssh {
                user,
                host,
                port,
                repo_path,
            } => (without_git_suffix(repo_path), Some((user, host, *port))),
        }
    }
}

impl PartialEq for NormalizedGitTarget {
    fn eq(&self, other: &Self) -> bool {
        self.remote.identity() == other.remote.identity()
            && self.provider == other.provider
            && self.repo_full_path == other.repo_full_path
            && self.web_base == other.web_base
            && self.branch == other.branch
            && self.key_prefix == other.key_prefix
    }
}

impl NormalizedGitTarget {
    pub fn parse(config: &SyncConfig) -> Result<Self, SyncError> {
        let provider = config.provider;
        if !provider.is_git() {
            return Err(storage_error("请选择 Git 仓库同步服务"));
        }
        let (mut url, path) = parse_address(config.endpoint.trim())?;
        let clone_rel = without_git_suffix(path.trim_start_matches('/')).to_owned();
        if clone_rel.is_empty() || clone_rel.ends_with('/') {
            return Err(storage_error("Git 仓库地址缺少仓库名"));
        }
        let remote = match url.scheme() {
            "http" | "https" => {
                if provider != SyncProviderKind::GenericGit {
                    let canonical = format!("{clone_rel}.git");
                    url.path_segments_mut()
                        .map_err(|()| storage_error("Git HTTP 地址缺少仓库路径"))?
                        .clear()
                        .extend(canonical.split('/'));
                }
                GitRemote::Https { clone_url: url }
            }
            "ssh" => {
                let user = if url.username().is_empty() {
                    "git".into()
                } else {
                    decode_component(url.username())?.into_owned()
                };
                let host = match url.host().ok_or_else(|| storage_error("缺少 SSH 主机名"))? {
                    Host::Ipv6(ip) => ip.to_string(),
                    Host::Ipv4(ip) => ip.to_string(),
                    // For non-special schemes Url retains an opaque domain, including percent escapes.
                    Host::Domain(domain) => Host::parse(domain).map_err(storage_error)?.to_string(),
                };
                GitRemote::Ssh {
                    user,
                    host,
                    port: url.port().unwrap_or(22),
                    repo_path: path,
                }
            }
            _ => return Err(storage_error("Git 仓库地址须使用 HTTP、HTTPS 或 SSH")),
        };

        let web_base = match config
            .git_web_base
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(value) => {
                let (mut wb, wb_path) = parse_address(value)?;
                if !matches!(wb.scheme(), "http" | "https") {
                    return Err(storage_error("Git Web 根地址须使用 HTTP 或 HTTPS"));
                }
                let trimmed = wb_path.trim_matches('/');
                if trimmed.is_empty() {
                    wb.set_path("/");
                } else {
                    wb.path_segments_mut()
                        .map_err(|()| storage_error("Git Web 根地址无效"))?
                        .clear()
                        .extend(trimmed.split('/').chain(std::iter::once("")));
                }
                Some(wb)
            }
            None => match &remote {
                GitRemote::Https { clone_url } => Some(clone_url.join("/").map_err(storage_error)?),
                GitRemote::Ssh { host, port: 22, .. }
                    if matches!(host.as_str(), "github.com" | "gitlab.com" | "gitee.com") =>
                {
                    Some(Url::parse(&format!("https://{host}/")).map_err(storage_error)?)
                }
                GitRemote::Ssh { .. } => None,
            },
        };
        let repo_full_path = match &web_base {
            Some(wb) => {
                let decoded_mount = decode_component(wb.path())?;
                let mount = decoded_mount.trim_matches('/');
                if mount.is_empty() {
                    clone_rel
                } else {
                    let prefix = format!("{mount}/");
                    clone_rel
                        .strip_prefix(&prefix)
                        .unwrap_or(&clone_rel)
                        .to_owned()
                }
            }
            None => clone_rel,
        };
        if repo_full_path.is_empty() || repo_full_path.ends_with('/') {
            return Err(storage_error("Git 仓库地址缺少相对于 Web 根路径的仓库名"));
        }
        let branch = config.git_branch.as_deref().filter(|s| !s.is_empty());
        if let Some(name) = branch {
            check_branch(name)?;
        }
        let prefix = config.remote_prefix.trim().trim_matches('/');
        let key_prefix = if prefix.is_empty() {
            String::new()
        } else {
            super::git_pack::check_tree_path(prefix)?;
            format!("{prefix}/")
        };
        Ok(Self {
            provider,
            remote,
            repo_full_path,
            web_base,
            branch: branch.map(str::to_owned),
            key_prefix,
        })
    }

    pub fn https_username<'a>(&self, configured: &'a str) -> Option<&'a str> {
        if let GitRemote::Ssh { .. } = self.remote {
            return None;
        }
        Some(match (configured.trim(), self.provider) {
            ("", SyncProviderKind::GitHub) => "x-access-token",
            ("", SyncProviderKind::GitLab) => "oauth2",
            (username, _) => username,
        })
    }
}

fn check_branch(name: &str) -> Result<(), SyncError> {
    if name == "HEAD"
        || name.starts_with('-')
        || name.ends_with('.')
        || name.contains("..")
        || name.contains("@{")
        || name
            .bytes()
            .any(|b| b.is_ascii_control() || b" ~^:?*[\\".contains(&b))
        || name
            .split('/')
            .any(|part| part.is_empty() || part.starts_with('.') || part.ends_with(".lock"))
    {
        return Err(storage_error("Git 同步分支名无效"));
    }
    Ok(())
}

fn without_git_suffix(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    path.strip_suffix(".git").unwrap_or(path)
}

fn scp_address(value: &str) -> Option<(&str, &str)> {
    value
        .split_once('@')
        .filter(|(user, _)| !user.contains(['/', ':']))
}

pub(crate) fn is_ssh_address(value: &str) -> bool {
    let value = value.trim();
    value
        .split_once("://")
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("ssh"))
        || scp_address(value).is_some_and(|(user, rest)| !user.is_empty() && rest.contains(':'))
}

pub(crate) fn git_address_for_transport(
    provider: SyncProviderKind,
    value: &str,
    ssh: bool,
) -> Result<String, SyncError> {
    let value = value.trim();
    let (host, path) = if value.is_empty() {
        let host = match provider {
            SyncProviderKind::GitHub => "github.com",
            SyncProviderKind::GitLab => "gitlab.com",
            SyncProviderKind::Gitee => "gitee.com",
            SyncProviderKind::GenericGit => "git.example.com",
            _ => unreachable!("Git address helpers are only rendered for Git providers"),
        };
        (host.to_owned(), "owner/mica-vault".to_owned())
    } else {
        let (url, path) = parse_address(value)?;
        if !matches!(url.scheme(), "http" | "https" | "ssh") {
            return Err(storage_error("Git 仓库地址须使用 HTTP、HTTPS 或 SSH"));
        }
        let path = without_git_suffix(path.trim_start_matches('/'));
        if path.is_empty() {
            return Err(storage_error("Git 仓库地址缺少仓库名"));
        }
        if (ssh && url.scheme() == "ssh") || (!ssh && url.scheme() == "https") {
            return Ok(value.to_owned());
        }
        (
            url.host_str()
                .ok_or_else(|| storage_error("Git URL 缺少主机名"))?
                .to_owned(),
            path.to_owned(),
        )
    };
    if ssh && !contains_url_delimiter_or_control(&path) {
        Ok(format!("git@{host}:{path}.git"))
    } else {
        let encoded = encode_uri_path_segments(&path.split('/').collect::<Vec<_>>());
        let scheme = if ssh { "ssh://git@" } else { "https://" };
        Ok(format!("{scheme}{host}/{encoded}.git"))
    }
}

fn contains_url_delimiter_or_control(value: &str) -> bool {
    value.contains(['?', '#']) || value.bytes().any(|b| b.is_ascii_control())
}

fn parse_address(value: &str) -> Result<(Url, String), SyncError> {
    if contains_url_delimiter_or_control(value) {
        return Err(storage_error("Git 地址不能包含控制字符、查询参数或片段"));
    }
    let (url, path) = if let Some((user, address)) = scp_address(value) {
        let separator = if address.starts_with('[') {
            address.find("]:").map(|i| i + 1)
        } else {
            address.find(':')
        }
        .ok_or_else(|| storage_error("Git SSH 地址须为 user@host:path"))?;
        let (host, path) = address.split_at(separator);
        if user.is_empty() || host.contains(['/', '@']) {
            return Err(storage_error("无效的 Git SSH 地址"));
        }
        (
            Url::parse(&format!("ssh://{user}@{host}")).map_err(storage_error)?,
            path[1..].into(),
        )
    } else {
        let (_, rest) = value
            .split_once("://")
            .ok_or_else(|| storage_error("Git URL 缺少协议"))?;
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        if authority.is_empty() {
            return Err(storage_error("Git URL 缺少主机名"));
        }
        let url = Url::parse(value).map_err(storage_error)?;
        if url.password().is_some()
            || (matches!(url.scheme(), "http" | "https")
                && (authority.contains('@') || value.contains('\\')))
        {
            return Err(storage_error("Git URL 不能内嵌凭据或包含无效路径"));
        }
        // Url resolves dot components. Validate each segment before collapsing escapes.
        let mut decoded = Vec::new();
        for seg in path.split('/') {
            let part = decode_component(seg)?;
            if part.contains('/') {
                return Err(storage_error("Git URL 路径段不能包含编码斜杠"));
            }
            decoded.push(part);
        }
        (url, decoded.join("/"))
    };
    check_relative_path(&path)?;
    if path.contains('\0') {
        return Err(storage_error("Git 路径不能包含 NUL"));
    }
    Ok((url, path))
}

pub struct GitBackend {
    target: NormalizedGitTarget,
    http: SyncHttpClient,
    https_auth: Option<HeaderValue>,
    api_token: Zeroizing<String>,
    ssh_key: Option<(Zeroizing<String>, Option<Zeroizing<String>>)>,
    cache_dir: Option<PathBuf>,
    known_hosts: Option<KnownHostsStore>,
    ssh_events: Option<mpsc::UnboundedSender<SshSessionEvent>>,
}

impl GitBackend {
    pub fn new(
        config: &SyncConfig,
        secret: &SyncBackendSecret,
        http: SyncHttpClient,
        cache_dir: Option<&Path>,
        known_hosts: Option<KnownHostsStore>,
        ssh_events: Option<mpsc::UnboundedSender<SshSessionEvent>>,
    ) -> Result<Self, SyncError> {
        let target = NormalizedGitTarget::parse(config)?;
        let token = &secret.password_or_secret_key;
        let (https_auth, ssh_key) = match target.https_username(&config.username_or_access_key) {
            Some(user) => {
                if user.is_empty() {
                    return Err(SyncError::AuthFailed(
                        if target.provider == SyncProviderKind::Gitee {
                            "请填写 Gitee 个人空间地址名（login）与私人令牌"
                        } else {
                            "请填写 Git 用户名与访问令牌/密码"
                        }
                        .into(),
                    ));
                }
                if token.trim().is_empty() {
                    return Err(SyncError::AuthFailed("请填写 Git 访问令牌或密码".into()));
                }
                (Some(basic_authorization(user, token)), None)
            }
            None => {
                let pem = secret
                    .ssh_private_key_pem
                    .as_ref()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| SyncError::AuthFailed("请填写同步专用 SSH 私钥".into()))?;
                let passphrase = secret.ssh_passphrase.as_ref().filter(|s| !s.is_empty());
                inspect_private_key(pem, passphrase.map(String::as_str)).map_err(|e| {
                    SyncError::AuthFailed(format!("同步 SSH 私钥或密码短语无效：{e:#}"))
                })?;
                (
                    None,
                    Some((
                        Zeroizing::new(pem.clone()),
                        passphrase.cloned().map(Zeroizing::new),
                    )),
                )
            }
        };
        Ok(Self {
            target,
            http,
            https_auth,
            api_token: Zeroizing::new(token.clone()),
            ssh_key,
            cache_dir: cache_dir.map(Path::to_owned),
            known_hosts,
            ssh_events,
        })
    }

    fn encoded_repo(&self) -> String {
        encode_uri_path_segments(&self.target.repo_full_path.split('/').collect::<Vec<_>>())
    }

    fn smart_uri(&self, service: &str, discovery: bool) -> Result<Uri, SyncError> {
        let base = match &self.target.remote {
            GitRemote::Https { clone_url } => clone_url.as_str().trim_end_matches('/').to_owned(),
            GitRemote::Ssh { .. } => {
                let web = self
                    .target
                    .web_base
                    .as_ref()
                    .ok_or_else(|| storage_error("缺少 Git Web 根地址"))?;
                format!("{web}{}.git", self.encoded_repo())
            }
        };
        let address = if discovery {
            format!("{base}/info/refs?service={service}")
        } else {
            format!("{base}/{service}")
        };
        address.parse().map_err(storage_error)
    }

    fn forge_uri(&self, web: &Url) -> Result<Uri, SyncError> {
        use SyncProviderKind::*;
        let address = match self.target.provider {
            GitHub
                if web.host_str() == Some("github.com")
                    && web.port().is_none()
                    && web.path() == "/" =>
            {
                format!("https://api.github.com/repos/{}", self.encoded_repo())
            }
            GitHub => format!("{web}api/v3/repos/{}", self.encoded_repo()),
            GitLab => format!(
                "{web}api/v4/projects/{}",
                encode_component(&self.target.repo_full_path)
            ),
            Gitee => format!("{web}api/v5/repos/{}", self.encoded_repo()),
            _ => return Err(storage_error("此 Git 服务没有托管平台 API")),
        };
        address.parse().map_err(storage_error)
    }

    async fn request(
        &self,
        method: Method,
        uri: Uri,
        mut headers: Vec<(HeaderName, HeaderValue)>,
        body: Bytes,
    ) -> Result<HttpResponse, SyncError> {
        headers.push((
            header::USER_AGENT,
            HeaderValue::from_static("mica-term-gpui/0.2"),
        ));
        let res = self
            .http
            .send(method, uri, headers, body, DEFAULT_TIMEOUT)
            .await?;
        if res.status.is_redirection() {
            return Err(storage_error(format!(
                "Git 服务器返回重定向 {}，请填写最终地址",
                res.status
            )));
        }
        Ok(res)
    }

    fn http_error(&self, res: &HttpResponse) -> SyncError {
        let detail = String::from_utf8_lossy(&res.body);
        let message = format!(
            "Git 服务器返回 HTTP {}：{}",
            res.status,
            detail.chars().take(512).collect::<String>()
        );
        match res.status.as_u16() {
            401 | 403
                if self.target.provider == SyncProviderKind::GitLab
                    && (detail.contains("insufficient_scope") || detail.contains("read_api")) =>
            {
                SyncError::AuthFailed(
                    "GitLab 访问令牌缺少 read_api 权限，请同时勾选 read_api 与 write_repository"
                        .into(),
                )
            }
            401 | 403 => SyncError::AuthFailed(message),
            404 => SyncError::NotFound(message),
            429 | 503 => res.rate_limited(message),
            _ => storage_error(message),
        }
    }

    pub async fn require_private(&self) -> Result<(), SyncError> {
        let hosted = self.target.provider != SyncProviderKind::GenericGit;
        let authenticated = hosted && !self.api_token.trim().is_empty();
        if hosted && let Some(web) = &self.target.web_base {
            let mut headers = Vec::new();
            if self.target.provider == SyncProviderKind::GitHub {
                headers.push((
                    header::ACCEPT,
                    HeaderValue::from_static("application/vnd.github+json"),
                ));
            }
            if authenticated {
                let (name, value) = if self.target.provider == SyncProviderKind::GitLab {
                    (
                        HeaderName::from_static("private-token"),
                        HeaderValue::from_str(&self.api_token),
                    )
                } else {
                    (
                        header::AUTHORIZATION,
                        HeaderValue::from_str(&format!("Bearer {}", self.api_token.as_str())),
                    )
                };
                let mut value = value.map_err(|_| {
                    SyncError::AuthFailed("Git API 令牌包含无效的请求头字符".into())
                })?;
                value.set_sensitive(true);
                headers.push((name, value));
            }
            let res = self
                .request(Method::GET, self.forge_uri(web)?, headers, Bytes::new())
                .await?;
            match res.status.as_u16() {
                200 => {
                    let info: RepoVisibility = serde_json::from_slice(&res.body)
                        .map_err(|e| storage_error(format!("解析 Git 仓库可见性失败：{e}")))?;
                    info.require_private(self.target.provider)?;
                }
                401 | 403 | 404 if !authenticated => {}
                _ => return Err(self.http_error(&res)),
            }
            if authenticated {
                return Ok(());
            }
        } else if authenticated {
            return Err(storage_error(
                "使用托管平台 API 令牌校验私有性时须填写 Git Web 根地址",
            ));
        }
        if self.target.web_base.is_none() && matches!(self.target.remote, GitRemote::Ssh { .. }) {
            return Ok(());
        }
        let res = self
            .request(
                Method::GET,
                self.smart_uri(UPLOAD, true)?,
                vec![],
                Bytes::new(),
            )
            .await?;
        match res.status.as_u16() {
            401 | 403 | 404 => Ok(()),
            200 => {
                let public = res.headers.get(header::CONTENT_TYPE).is_some_and(|v| {
                    v.as_bytes()
                        .windows(UPLOAD.len())
                        .any(|s| s.eq_ignore_ascii_case(UPLOAD.as_bytes()))
                }) || {
                    let mut body = res.body.into();
                    let mut first = take_pkt_line(&mut body)?;
                    if matches!(&first, Some(PktLine::Data(p)) if p.trim_ascii_end() == b"version 1")
                    {
                        first = take_pkt_line(&mut body)?;
                    }
                    matches!(first, Some(PktLine::Data(line)) if line.trim_ascii_end() == b"# service=git-upload-pack"
                            || (line.get(40) == Some(&b' ') && line[..40].iter().all(u8::is_ascii_hexdigit)))
                };
                if public {
                    Err(SyncError::RepositoryNotPrivate {
                        visibility: "public".into(),
                    })
                } else {
                    Err(storage_error(
                        "Git 匿名探针返回 HTTP 200，无法确认仓库拒绝匿名读取",
                    ))
                }
            }
            _ => Err(self.http_error(&res)),
        }
    }

    pub async fn ensure_ready(&self) -> Result<PinnedGitTree, SyncError> {
        self.require_private().await?;
        self.fetch_pinned_tree().await
    }
}

#[derive(Deserialize)]
struct RepoVisibility {
    private: Option<bool>,
    visibility: Option<String>,
    public: Option<bool>,
    internal: Option<bool>,
}

impl RepoVisibility {
    fn require_private(&self, provider: SyncProviderKind) -> Result<(), SyncError> {
        let visibility = self.visibility.as_deref();
        let private = match provider {
            SyncProviderKind::GitHub => {
                self.private == Some(true) && visibility.is_none_or(|v| v == "private")
            }
            SyncProviderKind::GitLab => visibility == Some("private"),
            SyncProviderKind::Gitee => {
                self.private == Some(true)
                    && self.public != Some(true)
                    && self.internal != Some(true)
            }
            _ => return Err(storage_error("此 Git 服务没有托管平台可见性信息")),
        };
        if private {
            return Ok(());
        }
        let visibility = if self.internal == Some(true) {
            "internal"
        } else if let Some(v) = visibility.filter(|v| *v != "private") {
            v
        } else if self.public == Some(true) || self.private == Some(false) {
            "public"
        } else {
            "unknown"
        };
        Err(SyncError::RepositoryNotPrivate {
            visibility: visibility.into(),
        })
    }
}

pub(super) struct RefAdvertisement {
    heads: BTreeMap<Vec<u8>, GitOid>,
    capabilities: BTreeSet<String>,
    ssh: Option<SshGitChannel>,
}

impl RefAdvertisement {
    fn branch(&self, configured: Option<&str>) -> Result<String, SyncError> {
        if let Some(branch) = configured {
            return Ok(branch.into());
        }
        if let Some(branch) = self
            .capabilities
            .iter()
            .find_map(|c| c.strip_prefix("symref=HEAD:refs/heads/"))
        {
            check_branch(branch)?;
            return Ok(branch.into());
        }
        for branch in ["main", "master"] {
            if self.heads.contains_key(branch.as_bytes()) {
                return Ok(branch.into());
            }
        }
        if self.heads.is_empty() {
            return Ok("main".into());
        }
        Err(storage_error(
            "无法自动识别远端默认分支，请在同步设置中明确填写分支名",
        ))
    }

    async fn finish(self) -> Result<(), SyncError> {
        if let Some(ssh) = self.ssh {
            ssh.exchange(Bytes::from_static(PKT_FLUSH)).await?;
        }
        Ok(())
    }
}

struct SshGitChannel {
    _handle: client::Handle<SshClientHandler>,
    channel: Channel<client::Msg>,
    service: &'static str,
    gitee_ssh: bool,
    stderr: Vec<u8>,
    ended: bool,
    received: usize,
}

fn ssh_network(e: impl std::fmt::Display) -> SyncError {
    SyncError::Network(format!("Git SSH 传输失败：{e}"))
}

async fn ssh_timeout<T>(
    operation: impl Future<Output = Result<T, SyncError>>,
) -> Result<T, SyncError> {
    tokio::time::timeout(SSH_EXEC_TIMEOUT, operation)
        .await
        .map_err(|_| ssh_network("操作超时"))?
}

// Receive-pack emits these reasons through report-status, ERR, sideband or SSH stderr.
fn remote_rejection(service: &str, gitee_ssh: bool, reason: &str) -> SyncError {
    let lower = reason.to_ascii_lowercase();
    let mentions = |terms: &[&str]| terms.iter().any(|s| lower.contains(s));
    if service == RECEIVE {
        if mentions(&[
            "protected branch",
            "protected-branch",
            "gh006",
            "gh013",
            "hook declined",
        ]) {
            return storage_error(format!(
                "Git 分支保护或钩子拒绝推送，请配置未受保护的同步分支（如 mica-sync）：{reason}"
            ));
        }
        if mentions(&["non-fast-forward", "fetch first", "stale info", "stale ref"])
            || (lower.contains("cannot lock ref")
                && mentions(&["but expected", "reference already exists"]))
        {
            return SyncError::PreconditionFailed;
        }
    }
    let hint = if gitee_ssh && service == RECEIVE {
        "Gitee 部署公钥（Deploy Key）仅可读取，请使用具有写权限的个人 SSH 公钥。"
    } else {
        ""
    };
    if mentions(&[
        "permission",
        "denied",
        "read-only",
        "read only",
        "readonly",
        "not permitted",
        "not allowed",
        "not authorized",
        "unauthorized",
        "authentication",
        "write access",
        "deploy key",
        "deploykey",
        "只读",
    ]) {
        SyncError::AuthFailed(format!("{hint}{reason}"))
    } else {
        storage_error(format!("Git 远端拒绝操作：{reason}。{hint}"))
    }
}

impl SshGitChannel {
    async fn next_data(&mut self) -> Result<Option<Bytes>, SyncError> {
        while let Some(msg) = self.channel.wait().await {
            if let ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } = &msg {
                self.received += data.len();
                if self.received > MAX_PACK_BYTES {
                    return Err(SyncError::ResourceLimitExceeded(
                        "Git SSH 响应超过 64 MiB".into(),
                    ));
                }
            }
            match msg {
                ChannelMsg::Data { data } => return Ok(Some(data)),
                ChannelMsg::ExtendedData { data, ext: 1 } => {
                    // Keep the diagnostic for command failures; progress is not part of the pack.
                    self.stderr.extend_from_slice(&data);
                }
                ChannelMsg::ExitStatus { exit_status: 0 } | ChannelMsg::Eof => self.ended = true,
                ChannelMsg::ExitStatus { exit_status } => {
                    return Err(remote_rejection(
                        self.service,
                        self.gitee_ssh,
                        &format!(
                            "{} 退出码 {exit_status}：{}",
                            self.service,
                            String::from_utf8_lossy(&self.stderr)
                        ),
                    ));
                }
                ChannelMsg::ExitSignal {
                    signal_name,
                    error_message,
                    ..
                } => {
                    return Err(remote_rejection(
                        self.service,
                        self.gitee_ssh,
                        &format!("{signal_name:?} {error_message}"),
                    ));
                }
                ChannelMsg::Failure => {
                    return Err(remote_rejection(
                        self.service,
                        self.gitee_ssh,
                        &format!(
                            "SSH 服务器拒绝执行 {}：{}",
                            self.service,
                            String::from_utf8_lossy(&self.stderr)
                        ),
                    ));
                }
                ChannelMsg::Close => return Ok(None),
                _ => {}
            }
        }
        if !self.ended {
            return Err(ssh_network("远端关闭通道，未收到命令结果"));
        }
        Ok(None)
    }

    async fn exchange(mut self, request: Bytes) -> Result<(Bytes, Vec<u8>), SyncError> {
        ssh_timeout(async {
            self.received = 0;
            let idle = request.as_ref() == PKT_FLUSH;
            self.channel
                .data_bytes(request)
                .await
                .map_err(ssh_network)?;
            self.channel.eof().await.map_err(ssh_network)?;
            let mut body = BytesMut::new();
            while let Some(data) = self.next_data().await? {
                body.extend_from_slice(&data);
            }
            if !idle && body.is_empty() {
                if !self.ended {
                    return Err(ssh_network("SSH 通道已关闭，未收到 Git 响应"));
                }
                if !self.stderr.is_empty() {
                    return Err(remote_rejection(
                        self.service,
                        self.gitee_ssh,
                        &String::from_utf8_lossy(&self.stderr),
                    ));
                }
            }
            Ok((body.freeze(), self.stderr))
        })
        .await
    }
}

fn next_packet(input: &mut BytesMut) -> Result<PktLine, SyncError> {
    take_pkt_line(input)?.ok_or_else(|| storage_error("Git pkt-line 数据截断"))
}

impl GitBackend {
    fn gitee_ssh(&self) -> bool {
        self.target.provider == SyncProviderKind::Gitee
            && matches!(self.target.remote, GitRemote::Ssh { .. })
    }

    async fn smart_http(&self, service: &str, body: Option<Bytes>) -> Result<Bytes, SyncError> {
        let discovery = body.is_none();
        let authentication = self
            .https_auth
            .as_ref()
            .ok_or_else(|| storage_error("Git HTTPS 认证头缺失"))?;
        let mut headers = vec![(header::AUTHORIZATION, authentication.clone())];
        let (method, body, response_type) = match body {
            None => (Method::GET, Bytes::new(), "advertisement"),
            Some(body) => {
                headers.push((
                    header::CONTENT_TYPE,
                    HeaderValue::from_str(&format!("application/x-{service}-request"))
                        .map_err(storage_error)?,
                ));
                (Method::POST, body, "result")
            }
        };
        let res = self
            .request(method, self.smart_uri(service, discovery)?, headers, body)
            .await?;
        if res.status != StatusCode::OK {
            return Err(self.http_error(&res));
        }
        let expected = format!("application/x-{service}-{response_type}");
        if !res
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.split(';').next())
            .is_some_and(|h| h.trim().eq_ignore_ascii_case(&expected))
        {
            return Err(storage_error(format!(
                "Git Smart HTTP 响应类型应为 {expected}"
            )));
        }
        Ok(res.body)
    }

    pub(super) async fn discover_refs(
        &self,
        service: &'static str,
    ) -> Result<RefAdvertisement, SyncError> {
        let mut buffer = BytesMut::new();
        let ssh = match &self.target.remote {
            GitRemote::Https { .. } => {
                buffer = self.smart_http(service, None).await?.into();
                let banner = format!("# service={service}");
                if !matches!(next_packet(&mut buffer)?, PktLine::Data(line) if line.trim_ascii_end() == banner.as_bytes())
                    || next_packet(&mut buffer)? != PktLine::Flush
                {
                    return Err(storage_error("Git Smart HTTP 引用广告缺少服务头或 flush"));
                }
                None
            }
            GitRemote::Ssh {
                user,
                host,
                port,
                repo_path,
            } => {
                let store = self
                    .known_hosts
                    .clone()
                    .ok_or_else(|| storage_error("Git SSH 缺少 known_hosts 存储"))?;
                let (pem, passphrase) = self
                    .ssh_key
                    .as_ref()
                    .ok_or_else(|| storage_error("Git SSH 认证材料缺失"))?;
                let config = ResolvedSshConfig {
                    host_id: None,
                    name: host.clone(),
                    host: host.clone(),
                    port: *port,
                    user: user.clone(),
                    auth: ResolvedAuthMaterial::PrivateKeyInline {
                        private_key_pem: pem.to_string(),
                        passphrase: passphrase.as_ref().map(|p| p.to_string()),
                        fallback_password: None,
                    },
                    proxy_hops: Vec::new(),
                    default_remote_dir: String::new(),
                };
                let events = self
                    .ssh_events
                    .clone()
                    .unwrap_or_else(|| mpsc::unbounded_channel().0);
                let command = format!("{service} {}", posix_sh_quote(repo_path));
                Some(
                    ssh_timeout(async {
                        let (handle, _) = connect_authenticated_ssh_handle(&config, store, &events)
                            .await
                            .map_err(|e| {
                                if let Some(untrusted) = e.downcast_ref::<UntrustedHostKeyError>() {
                                    SyncError::UntrustedSshHost {
                                        host: untrusted.host.clone(),
                                        port: untrusted.port,
                                        fingerprint: untrusted.fingerprint.clone(),
                                    }
                                } else if e.downcast_ref::<std::io::Error>().is_some()
                                    || matches!(
                                        e.downcast_ref::<russh::Error>(),
                                        Some(russh::Error::Disconnect | russh::Error::IO(_))
                                    )
                                {
                                    ssh_network(format!("{e:#}"))
                                } else {
                                    SyncError::AuthFailed(format!("{e:#}"))
                                }
                            })?;
                        let channel = handle.channel_open_session().await.map_err(ssh_network)?;
                        channel.exec(true, command).await.map_err(ssh_network)?;
                        Ok(SshGitChannel {
                            _handle: handle,
                            channel,
                            service,
                            gitee_ssh: self.gitee_ssh(),
                            stderr: Vec::new(),
                            ended: false,
                            received: 0,
                        })
                    })
                    .await?,
                )
            }
        };
        let mut refs = RefAdvertisement {
            heads: BTreeMap::new(),
            capabilities: BTreeSet::new(),
            ssh,
        };
        let parse = async {
            let mut first_ref = true;
            loop {
                match take_pkt_line(&mut buffer)? {
                    Some(PktLine::Flush) => return Ok(refs),
                    Some(PktLine::Data(line)) => {
                        let line = line.strip_suffix(b"\n").unwrap_or(&line);
                        if first_ref && line == b"version 1" {
                            continue;
                        }
                        if let Some(reason) = line.strip_prefix(b"ERR ") {
                            return Err(remote_rejection(
                                service,
                                self.gitee_ssh(),
                                &String::from_utf8_lossy(reason),
                            ));
                        }
                        if let Some(oid) = line.strip_prefix(b"shallow ") {
                            GitOid::from_hex(oid)?;
                            continue;
                        }
                        let mut fields = line.splitn(2, |&b| b == 0);
                        let pair = fields.next().expect("split always yields a field");
                        if let Some(caps) = fields.next() {
                            if !first_ref {
                                return Err(storage_error("Git 能力须位于首个引用"));
                            }
                            refs.capabilities = std::str::from_utf8(caps)
                                .map_err(storage_error)?
                                .split_ascii_whitespace()
                                .map(str::to_owned)
                                .collect();
                            if refs.capabilities.contains("object-format=sha256") {
                                return Err(storage_error(
                                    "暂不支持 SHA-256 对象格式的 Git 仓库，请使用标准 SHA-1 仓库",
                                ));
                            }
                        }
                        first_ref = false;
                        let split = pair
                            .iter()
                            .position(|&b| b == b' ')
                            .ok_or_else(|| storage_error("Git 引用缺少名称"))?;
                        let oid = GitOid::from_hex(&pair[..split])?;
                        let name = &pair[split + 1..];
                        if oid == GitOid::ZERO && name != b"capabilities^{}" {
                            return Err(storage_error("Git 引用包含空对象 ID"));
                        }
                        if let Some(head) = name.strip_prefix(b"refs/heads/") {
                            refs.heads.insert(head.to_vec(), oid);
                        }
                    }
                    Some(_) => return Err(storage_error("无效的 Git 引用广告分隔符")),
                    None => {
                        let Some(channel) = &mut refs.ssh else {
                            return Err(storage_error("Git 引用广告截断"));
                        };
                        let data = channel.next_data().await?.ok_or_else(|| {
                            if channel.stderr.is_empty() {
                                storage_error("Git SSH 引用广告截断")
                            } else {
                                remote_rejection(
                                    service,
                                    channel.gitee_ssh,
                                    &String::from_utf8_lossy(&channel.stderr),
                                )
                            }
                        })?;
                        buffer.extend_from_slice(&data);
                    }
                }
            }
        };
        ssh_timeout(parse).await
    }

    async fn exchange(
        &self,
        service: &'static str,
        refs: RefAdvertisement,
        request: Vec<u8>,
    ) -> Result<(Bytes, Vec<u8>), SyncError> {
        match refs.ssh {
            Some(ssh) => ssh.exchange(request.into()).await,
            None => Ok((
                self.smart_http(service, Some(request.into())).await?,
                Vec::new(),
            )),
        }
    }
}

#[derive(Debug)]
pub struct PinnedGitTree {
    pub branch: String,
    pub tip_oid: Option<GitOid>,
    pub root_tree_oid: Option<GitOid>,
    pub objects: GitObjects,
    pub managed_files: BTreeMap<String, (Bytes, GitOid)>,
    shallow: bool,
}

impl PinnedGitTree {
    fn empty(branch: String) -> Self {
        Self {
            branch,
            tip_oid: None,
            root_tree_oid: None,
            objects: GitObjects::new(),
            managed_files: BTreeMap::new(),
            shallow: false,
        }
    }

    fn retain_object(
        &mut self,
        objects: &GitObjects,
        oid: GitOid,
        kind: GitObjKind,
    ) -> Result<Bytes, SyncError> {
        let (actual, body) = objects
            .get(&oid)
            .filter(|(actual, _)| *actual == kind)
            .ok_or_else(|| {
                storage_error(format!("Git {kind:?} 对象 {} 缺失或类型不符", oid.to_hex()))
            })?;
        self.objects.insert(oid, (*actual, body.clone()));
        Ok(body.clone())
    }

    fn retain_file(
        &mut self,
        objects: &GitObjects,
        path: String,
        entry: &GitTreeEntry,
    ) -> Result<(), SyncError> {
        if !matches!(entry.mode.as_slice(), b"100644" | b"100755") {
            return Err(storage_error(format!(
                "Git 同步文件 {path} 被非普通文件占用"
            )));
        }
        let body = self.retain_object(objects, entry.oid, GitObjKind::Blob)?;
        self.managed_files.insert(path, (body, entry.oid));
        Ok(())
    }

    fn from_objects(
        branch: String,
        tip: GitOid,
        objects: &GitObjects,
        prefix: &str,
        shallow: bool,
    ) -> Result<Self, SyncError> {
        let mut pinned = Self::empty(branch);
        let commit = pinned.retain_object(objects, tip, GitObjKind::Commit)?;
        let mut dir = parse_commit_tree(&commit)?;
        pinned.tip_oid = Some(tip);
        pinned.root_tree_oid = Some(dir);
        // Pruning also makes a tip with parents a local shallow boundary after a full/incremental fetch.
        pinned.shallow = shallow
            || commit
                .split(|&b| b == b'\n')
                .take_while(|line| !line.is_empty())
                .any(|line| line.starts_with(b"parent "));
        let mut prefix = prefix.split_terminator('/');
        // Keep only trees needed to reach managed files. Their other entries still carry the
        // original raw names, modes and OIDs needed to reproduce every untouched subtree.
        loop {
            let entries = parse_tree(&pinned.retain_object(objects, dir, GitObjKind::Tree)?)?;
            if let Some(name) = prefix.next() {
                let Some(child) = entries.iter().find(|e| e.name == name.as_bytes()) else {
                    break;
                };
                if child.mode != TREE_MODE {
                    return Err(storage_error(format!("Git 路径 {name} 被非目录条目占用")));
                }
                dir = child.oid;
                continue;
            }
            for entry in entries {
                if entry.name == MANIFEST.as_bytes() {
                    pinned.retain_file(objects, MANIFEST.into(), &entry)?;
                } else if entry.name == SNAPSHOTS.trim_end_matches('/').as_bytes() {
                    if entry.mode != TREE_MODE {
                        return Err(storage_error("Git snapshots 路径被非目录条目占用"));
                    }
                    let snapshots = pinned.retain_object(objects, entry.oid, GitObjKind::Tree)?;
                    for file in parse_tree(&snapshots)? {
                        if let Ok(name) = std::str::from_utf8(&file.name) {
                            let path = format!("{SNAPSHOTS}{name}");
                            if is_snapshot(&path) {
                                pinned.retain_file(objects, path, &file)?;
                            }
                        }
                    }
                }
            }
            break;
        }
        Ok(pinned)
    }
}

#[derive(Serialize, Deserialize)]
struct CacheHeader {
    branch: String,
    tip_oid: GitOid,
    shallow: bool,
}

impl GitBackend {
    // Use the resolved ref so pairing and the first poll address the same cached tree.
    fn cache_path(&self, branch: &str) -> Result<Option<PathBuf>, SyncError> {
        let Some(dir) = &self.cache_dir else {
            return Ok(None);
        };
        let id = serde_json::to_vec(&(
            self.target.provider,
            self.target.remote.identity(),
            self.target.web_base.as_ref().map(Url::as_str),
            branch,
            &self.target.key_prefix,
        ))
        .map_err(storage_error)?;
        Ok(Some(
            dir.join(format!("{}.bin", hex::encode(Sha256::digest(id)))),
        ))
    }

    fn load_cache(&self, path: &Path) -> Result<Option<PinnedGitTree>, SyncError> {
        let raw = match std::fs::read(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(storage_error(format!(
                    "读取 Git 缓存 {} 失败：{e}",
                    path.display()
                )));
            }
        };
        let decode = || {
            let end = raw
                .iter()
                .position(|&b| b == b'\n')
                .ok_or_else(|| storage_error("缺少缓存头"))?;
            let header: CacheHeader = serde_json::from_slice(&raw[..end]).map_err(storage_error)?;
            // unpack_v2 verifies the pack checksum and derives each OID with GitOid::hash_object.
            let objects = unpack_v2(&raw[end + 1..])?;
            PinnedGitTree::from_objects(
                header.branch,
                header.tip_oid,
                &objects,
                &self.target.key_prefix,
                header.shallow,
            )
        };
        decode().map(Some).map_err(|e| {
            storage_error(format!(
                "Git 缓存 {} 损坏，可删除此文件重新拉取：{e}",
                path.display()
            ))
        })
    }

    fn save_cache(&self, pinned: &PinnedGitTree, tip: GitOid) -> Result<(), SyncError> {
        let Some(path) = self.cache_path(&pinned.branch)? else {
            return Ok(());
        };
        let mut file = serde_json::to_vec(&CacheHeader {
            branch: pinned.branch.clone(),
            tip_oid: tip,
            shallow: pinned.shallow,
        })
        .map_err(storage_error)?;
        file.push(b'\n');
        let objects: Vec<_> = pinned
            .objects
            .values()
            .map(|(kind, body)| (*kind, body.as_ref()))
            .collect();
        file.extend(encode_pack_v2(&objects)?);
        atomic_write(&path, &file).map_err(storage_error)
    }

    fn sideband(
        &self,
        service: &str,
        mut bytes: BytesMut,
        diagnostics: &mut Vec<u8>,
    ) -> Result<BytesMut, SyncError> {
        let mut data = BytesMut::new();
        loop {
            match next_packet(&mut bytes)? {
                PktLine::Flush if bytes.is_empty() => return Ok(data),
                PktLine::Data(packet) => {
                    if let Some(error) = packet.strip_prefix(&[3]) {
                        return Err(remote_rejection(
                            service,
                            self.gitee_ssh(),
                            &String::from_utf8_lossy(error),
                        ));
                    }
                    if let Some(chunk) = demux_sideband(&packet)? {
                        data.extend_from_slice(chunk);
                    } else if service == RECEIVE {
                        diagnostics.extend_from_slice(&packet[1..]);
                    }
                }
                _ => return Err(storage_error("无效的 Git sideband 响应")),
            }
        }
    }

    pub async fn fetch_pinned_tree(&self) -> Result<PinnedGitTree, SyncError> {
        self.fetch_branch(self.target.branch.as_deref()).await
    }

    pub(super) async fn fetch_branch(
        &self,
        configured: Option<&str>,
    ) -> Result<PinnedGitTree, SyncError> {
        let refs = self.discover_refs(UPLOAD).await?;
        let branch = refs.branch(configured)?;
        let cache_path = self.cache_path(&branch)?;
        let Some(&tip) = refs.heads.get(branch.as_bytes()) else {
            refs.finish().await?;
            if let Some(path) = cache_path {
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(storage_error(format!(
                            "清理过期的空分支 Git 缓存 {} 失败：{e}",
                            path.display()
                        )));
                    }
                }
            }
            return Ok(PinnedGitTree::empty(branch));
        };
        let cached = match cache_path {
            Some(path) => self.load_cache(&path)?,
            None => None,
        };
        let cached = match cached.filter(|p| p.branch == branch) {
            Some(pinned) if pinned.tip_oid == Some(tip) => {
                refs.finish().await?;
                return Ok(pinned);
            }
            other => other,
        };
        let previous = cached
            .as_ref()
            .and_then(|p| p.tip_oid.map(|oid| (oid, p.shallow)));
        let shallow = refs.capabilities.contains("shallow");
        let deepen = shallow && previous.is_none();
        let sideband = refs.capabilities.contains("side-band-64k");
        let mut want = format!("want {}", tip.to_hex());
        for cap in ["side-band-64k", "ofs-delta", "shallow", "no-progress"] {
            if refs.capabilities.contains(cap) {
                want.push(' ');
                want.push_str(cap);
            }
        }
        want.push('\n');
        let mut request = encode_pkt_line(want.as_bytes())?;
        if deepen {
            request.extend(encode_pkt_line(b"deepen 1\n")?);
        } else if shallow && let Some((oid, true)) = previous {
            request.extend(encode_pkt_line(
                format!("shallow {}\n", oid.to_hex()).as_bytes(),
            )?);
        }
        request.extend_from_slice(PKT_FLUSH);
        if let Some((oid, _)) = previous {
            request.extend(encode_pkt_line(
                format!("have {}\n", oid.to_hex()).as_bytes(),
            )?);
        }
        request.extend(encode_pkt_line(b"done\n")?);
        let (response, mut diagnostics) = self.exchange(UPLOAD, refs, request).await?;
        let mut body: BytesMut = response.into();
        let mut shallow_tip = false;
        if deepen {
            loop {
                match next_packet(&mut body)? {
                    PktLine::Flush => break,
                    PktLine::Data(line) => {
                        let line = line.trim_ascii_end();
                        let mark = if let Some(oid) = line.strip_prefix(b"shallow ") {
                            (true, oid)
                        } else if let Some(oid) = line.strip_prefix(b"unshallow ") {
                            (false, oid)
                        } else {
                            return Err(storage_error("Git 浅拉取响应无效"));
                        };
                        if GitOid::from_hex(mark.1)? == tip {
                            shallow_tip = mark.0;
                        }
                    }
                    _ => return Err(storage_error("Git 浅拉取响应缺少 flush")),
                }
            }
        }
        // We negotiate single_ack. Some peers acknowledge the have and the final done separately.
        loop {
            let PktLine::Data(line) = next_packet(&mut body)? else {
                return Err(storage_error("Git 拉取缺少 ACK/NAK"));
            };
            let line = line.trim_ascii_end();
            if let Some(rest) = line.strip_prefix(b"ACK ") {
                let oid = rest.split(|&b| b == b' ').next().unwrap_or(rest);
                GitOid::from_hex(oid)?;
            } else if let Some(reason) = line.strip_prefix(b"ERR ") {
                return Err(remote_rejection(
                    UPLOAD,
                    self.gitee_ssh(),
                    &String::from_utf8_lossy(reason),
                ));
            } else if line != b"NAK" {
                return Err(storage_error("Git 拉取缺少 ACK/NAK"));
            }
            if !body
                .get(4..)
                .is_some_and(|p| p.starts_with(b"ACK ") || p.starts_with(b"NAK"))
            {
                break;
            }
        }
        let pack = if sideband {
            self.sideband(UPLOAD, body, &mut diagnostics)?
        } else {
            body
        };
        let mut objects = unpack_v2(&pack)?;
        if let Some(cached) = cached {
            objects.extend(cached.objects);
        }
        let pinned = PinnedGitTree::from_objects(
            branch,
            tip,
            &objects,
            &self.target.key_prefix,
            shallow_tip,
        )?;
        self.save_cache(&pinned, tip)?;
        Ok(pinned)
    }

    fn report_status(
        &self,
        raw: Bytes,
        mut diagnostics: Vec<u8>,
        sideband: bool,
        branch_ref: &str,
    ) -> Result<(), SyncError> {
        let mut body = if sideband {
            self.sideband(RECEIVE, raw.into(), &mut diagnostics)?
        } else {
            raw.into()
        };
        let rejection = |reason: &str| {
            remote_rejection(
                RECEIVE,
                self.gitee_ssh(),
                &format!("{reason}\n{}", String::from_utf8_lossy(&diagnostics)),
            )
        };
        let mut unpack_ok = false;
        let mut ref_ok = false;
        loop {
            match next_packet(&mut body)? {
                PktLine::Data(line) => {
                    let line = std::str::from_utf8(line.trim_ascii_end()).map_err(storage_error)?;
                    if let Some(status) = line.strip_prefix("unpack ") {
                        if status != "ok" {
                            return Err(rejection(status));
                        }
                        unpack_ok = true;
                    } else if let Some(name) = line.strip_prefix("ok ")
                        && name == branch_ref
                    {
                        ref_ok = true;
                    } else if let Some((name, reason)) =
                        line.strip_prefix("ng ").and_then(|s| s.split_once(' '))
                        && name == branch_ref
                    {
                        return Err(rejection(reason));
                    } else if let Some(reason) = line.strip_prefix("ERR ") {
                        return Err(rejection(reason));
                    } else {
                        return Err(storage_error(format!("意外的 Git 推送状态：{line}")));
                    }
                }
                PktLine::Flush if body.is_empty() && unpack_ok && ref_ok => return Ok(()),
                _ => {
                    return Err(storage_error(format!(
                        "Git 推送缺少完整的 unpack ok 和 ok {branch_ref} 确认"
                    )));
                }
            }
        }
    }

    pub async fn push_atomic_commit(
        &self,
        pinned: &PinnedGitTree,
        upserts: &BTreeMap<String, Bytes>,
        deletes: &[String],
        message: &str,
    ) -> Result<PinnedGitTree, SyncError> {
        self.require_private().await?;
        let prefixed = |path: &str| format!("{}{path}", self.target.key_prefix);
        let upserts = upserts
            .iter()
            .map(|(path, body)| (prefixed(path), body.clone()))
            .collect();
        let deletes: Vec<_> = deletes.iter().map(|p| prefixed(p)).collect();
        let (root, mut added) =
            apply_tree_mutations(&pinned.objects, pinned.root_tree_oid, &upserts, &deletes)?;
        let commit = encode_commit(
            root,
            pinned.tip_oid,
            chrono::Utc::now().timestamp(),
            message,
        );
        let tip = GitOid::hash_object(GitObjKind::Commit, &commit);
        added.push((GitObjKind::Commit, commit));
        let refs = self.discover_refs(RECEIVE).await?;
        if refs.heads.get(pinned.branch.as_bytes()).copied() != pinned.tip_oid {
            refs.finish().await?;
            return Err(SyncError::PreconditionFailed);
        }
        if !refs.capabilities.contains("report-status") {
            refs.finish().await?;
            return Err(storage_error(
                "Git 服务器缺少 report-status，无法确认原子推送",
            ));
        }
        let branch_ref = format!("refs/heads/{}", pinned.branch);
        let sideband = refs.capabilities.contains("side-band-64k");
        let mut command = format!(
            "{} {} {branch_ref}\0report-status",
            pinned.tip_oid.unwrap_or(GitOid::ZERO).to_hex(),
            tip.to_hex()
        );
        if sideband {
            command.push_str(" side-band-64k");
        }
        if refs.capabilities.contains("quiet") {
            command.push_str(" quiet");
        }
        command.push('\n');
        let mut request = encode_pkt_line(command.as_bytes())?;
        request.extend_from_slice(PKT_FLUSH);
        let pack_objects: Vec<_> = added
            .iter()
            .map(|(kind, body)| (*kind, body.as_slice()))
            .collect();
        request.extend(encode_pack_v2(&pack_objects)?);
        let mut objects = pinned.objects.clone();
        for (kind, body) in added {
            objects.insert(GitOid::hash_object(kind, &body), (kind, body.into()));
        }
        let next = PinnedGitTree::from_objects(
            pinned.branch.clone(),
            tip,
            &objects,
            &self.target.key_prefix,
            pinned.tip_oid.is_some(),
        )?;
        match self.exchange(RECEIVE, refs, request).await {
            Ok((body, diagnostics)) => {
                self.report_status(body, diagnostics, sideband, &branch_ref)?
            }
            Err(e @ SyncError::Network(_)) => {
                tracing::warn!(error = %e, branch = %branch_ref, "Git 推送响应丢失，正在重新查询远端引用");
                let refs = self.discover_refs(UPLOAD).await?;
                let applied = refs.heads.get(pinned.branch.as_bytes()) == Some(&tip);
                refs.finish().await?;
                if !applied {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
        self.save_cache(&next, tip).map_err(|e| {
            storage_error(format!(
                "Git 已推送 {}，写入本地缓存失败：{e}",
                tip.to_hex()
            ))
        })?;
        Ok(next)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::sync::{
        backend::build_sync_client,
        git_pack::test_git::BareRepo,
        http_client::{
            SyncHttpClient, is_same_sync_target,
            test_http::{DropResponse, Server, reply},
        },
        model::SyncBackendSecret,
    };
    use SyncProviderKind::*;
    use http::{Request, Response};
    use parking_lot::Mutex;
    use russh::{ChannelId, keys, server};
    use std::{
        fs,
        io::{Read, Write},
        sync::Arc,
    };
    use tokio::sync::oneshot;

    fn config(provider: SyncProviderKind, endpoint: &str) -> SyncConfig {
        SyncConfig {
            provider,
            endpoint: endpoint.into(),
            ..SyncConfig::default()
        }
    }

    fn backend(
        cfg: &SyncConfig,
        secret: &SyncBackendSecret,
        http: SyncHttpClient,
    ) -> Result<GitBackend, SyncError> {
        GitBackend::new(cfg, secret, http, None, None, None)
    }

    fn key() -> keys::PrivateKey {
        keys::PrivateKey::random(&mut keys::key::safe_rng(), keys::Algorithm::Ed25519).unwrap()
    }

    fn ssh_secret(key: &keys::PrivateKey) -> SyncBackendSecret {
        SyncBackendSecret {
            ssh_private_key_pem: Some(
                key.to_openssh(keys::ssh_key::LineEnding::LF)
                    .unwrap()
                    .to_string(),
            ),
            password_or_secret_key: String::new(),
            ssh_passphrase: None,
        }
    }

    #[test]
    fn transport_helpers_preserve_repository_paths_and_use_the_selected_provider_host() {
        for (provider, host) in [
            (GitHub, "github.com"),
            (GitLab, "gitlab.com"),
            (Gitee, "gitee.com"),
            (GenericGit, "git.example.com"),
        ] {
            assert_eq!(
                git_address_for_transport(provider, "", true).unwrap(),
                format!("git@{host}:owner/mica-vault.git")
            );
            assert_eq!(
                git_address_for_transport(provider, "", false).unwrap(),
                format!("https://{host}/owner/mica-vault.git")
            );
        }
        for address in [
            "ssh://git@local:2222/Org/It's%20Mine.git",
            "git@[::1]:group/sub/repo.git",
            "https://forge.test/group/a%23b%3Fc.git",
        ] {
            let repo = |s: &str| {
                NormalizedGitTarget::parse(&config(GenericGit, s))
                    .unwrap()
                    .repo_full_path
            };
            let https = git_address_for_transport(GenericGit, address, false).unwrap();
            let ssh = git_address_for_transport(GenericGit, &https, true).unwrap();
            assert!(!is_ssh_address(&https) && is_ssh_address(&ssh));
            assert_eq!(repo(address), repo(&https));
            assert_eq!(repo(address), repo(&ssh));
        }
        assert!(git_address_for_transport(GitLab, "not a clone URL", true).is_err());
    }

    #[test]
    fn credentials_are_checked_before_opening_either_transport() {
        let http = SyncHttpClient::default();
        for provider in [GitHub, GitLab, Gitee, GenericGit] {
            let mut cfg = config(provider, "https://forge.test/org/repo");
            assert!(matches!(
                backend(&cfg, &SyncBackendSecret::default(), http.clone()),
                Err(SyncError::AuthFailed(_))
            ));
            let token = SyncBackendSecret::password("secret");
            let with_token = backend(&cfg, &token, http.clone());
            match provider {
                GitHub | GitLab => assert!(with_token.is_ok()),
                Gitee => assert!(
                    matches!(with_token, Err(SyncError::AuthFailed(s)) if s.contains("login"))
                ),
                _ => assert!(
                    matches!(with_token, Err(SyncError::AuthFailed(s)) if s.contains("用户名"))
                ),
            }
            cfg.username_or_access_key = "user".into();
            assert!(backend(&cfg, &token, http.clone()).is_ok());
        }
        let cfg = config(GenericGit, "git@host:repo");
        for pem in [None, Some(" ".into()), Some("invalid key".into())] {
            let secret = SyncBackendSecret {
                ssh_private_key_pem: pem,
                password_or_secret_key: String::new(),
                ssh_passphrase: None,
            };
            assert!(matches!(
                backend(&cfg, &secret, http.clone()),
                Err(SyncError::AuthFailed(_))
            ));
        }
        let encrypted = key().encrypt(&mut keys::key::safe_rng(), "pass").unwrap();
        let mut secret = ssh_secret(&encrypted);
        assert!(matches!(
            backend(&cfg, &secret, http.clone()),
            Err(SyncError::AuthFailed(_))
        ));
        secret.ssh_passphrase = Some("pass".into());
        assert!(backend(&cfg, &secret, http).is_ok());
    }

    #[tokio::test]
    async fn forge_privacy_checks_use_provider_endpoints_credentials_and_visibility() {
        for (provider, endpoint, mount, uri, response, expected) in [
            (
                GitHub,
                "https://github.com/o/r",
                None,
                "/repos/o/r",
                r#"{"private":true}"#,
                None,
            ),
            (
                GitHub,
                "https://forge.test/gh%20mount/o/a%20b",
                Some("https://forge.test/gh%20mount"),
                "/gh%20mount/api/v3/repos/o/a%20b",
                r#"{"private":true,"visibility":"internal"}"#,
                Some("internal"),
            ),
            (
                GitHub,
                "https://forge.test/o/r",
                None,
                "/api/v3/repos/o/r",
                r#"{"private":false}"#,
                Some("public"),
            ),
            (
                GitHub,
                "https://forge.test/o/r",
                None,
                "/api/v3/repos/o/r",
                "{}",
                Some("unknown"),
            ),
            (
                GitLab,
                "https://gl.test/g/sub/r",
                None,
                "/api/v4/projects/g%2Fsub%2Fr",
                r#"{"visibility":"public"}"#,
                Some("public"),
            ),
            (
                GitLab,
                "https://gl.test/g/sub/r",
                None,
                "/api/v4/projects/g%2Fsub%2Fr",
                r#"{"visibility":"internal"}"#,
                Some("internal"),
            ),
            (
                GitLab,
                "https://gl.test/g/sub/r",
                None,
                "/api/v4/projects/g%2Fsub%2Fr",
                r#"{"visibility":"private"}"#,
                None,
            ),
            (
                Gitee,
                "https://gitee.com/g/r",
                None,
                "/api/v5/repos/g/r",
                r#"{"private":true,"internal":true}"#,
                Some("internal"),
            ),
            (
                Gitee,
                "https://gitee.com/g/r",
                None,
                "/api/v5/repos/g/r",
                r#"{"private":true,"public":true}"#,
                Some("public"),
            ),
            (
                Gitee,
                "https://gitee.com/g/r",
                None,
                "/api/v5/repos/g/r",
                r#"{"private":true}"#,
                None,
            ),
        ] {
            let server = Server::start(false, move |req| async move {
                assert_eq!(req.method(), Method::GET);
                assert_eq!(req.uri(), uri);
                assert_eq!(req.headers()[header::USER_AGENT], "mica-term-gpui/0.2");
                if endpoint.contains("github.com") {
                    assert_eq!(req.headers()[header::HOST], "api.github.com");
                }
                if provider == GitHub {
                    assert_eq!(req.headers()[header::ACCEPT], "application/vnd.github+json");
                }
                if provider == GitLab {
                    assert_eq!(req.headers()["private-token"], "token");
                } else {
                    assert_eq!(req.headers()[header::AUTHORIZATION], "Bearer token");
                }
                reply(200, response)
            })
            .await;
            let mut cfg = config(provider, endpoint);
            cfg.username_or_access_key = "user".into();
            cfg.git_web_base = mount.map(str::to_owned);
            let b = backend(
                &cfg,
                &SyncBackendSecret::password("token"),
                server.http.clone(),
            )
            .unwrap();
            assert_eq!(
                b.require_private().await,
                match expected {
                    Some(v) => Err(SyncError::RepositoryNotPrivate {
                        visibility: v.into()
                    }),
                    None => Ok(()),
                }
            );
        }
        for (code, detail) in [
            (401, "bad token"),
            (403, "insufficient_scope: read_api"),
            (404, "missing"),
            (429, "limit"),
            (503, "busy"),
            (302, "redirect"),
            (200, "broken JSON"),
        ] {
            let server = Server::start(false, move |_| async move { reply(code, detail) }).await;
            let b = backend(
                &config(GitLab, "https://forge.test/g/r"),
                &SyncBackendSecret::password("token"),
                server.http.clone(),
            )
            .unwrap();
            match (code, b.require_private().await.unwrap_err()) {
                (401, SyncError::AuthFailed(_))
                | (404, SyncError::NotFound(_))
                | (429 | 503, SyncError::RateLimited { .. })
                | (200, SyncError::Storage(_)) => {}
                (403, SyncError::AuthFailed(s)) => {
                    assert!(s.contains("read_api") && s.contains("write_repository"))
                }
                (302, SyncError::Storage(s)) => assert!(s.contains("重定向")),
                other => panic!("{other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn anonymous_probes_require_evidence_and_never_send_credentials() {
        let ssh = ssh_secret(&key());
        let mut versioned = encode_pkt_line(b"version 1\n").unwrap();
        versioned.extend(
            encode_pkt_line(format!("{} refs/heads/main\n", "a".repeat(40)).as_bytes()).unwrap(),
        );
        for (provider, endpoint, api, code, kind, body, expected) in [
            (GitLab, "git@lab:g/sub/r", 200, 404, "", vec![], "internal"),
            (
                GitHub,
                "git@gh:g/sub/r",
                404,
                200,
                "application/x-git-upload-pack-advertisement",
                vec![],
                "public",
            ),
            (
                Gitee,
                "git@ge:g/sub/r",
                403,
                200,
                "",
                encode_pkt_line(b"# service=git-upload-pack\n").unwrap(),
                "public",
            ),
            (GitHub, "git@gh:g/sub/r", 200, 404, "", vec![], "ok"),
            (
                GenericGit,
                "ssh://git@local:2222/g/sub/r",
                0,
                401,
                "",
                vec![],
                "ok",
            ),
            (
                GenericGit,
                "https://example.test/g/sub/r",
                0,
                403,
                "",
                vec![],
                "ok",
            ),
            (
                GenericGit,
                "https://example.test/g/sub/r",
                0,
                200,
                "",
                encode_pkt_line(format!("{} HEAD\n", "a".repeat(40)).as_bytes()).unwrap(),
                "public",
            ),
            (
                GenericGit,
                "https://example.test/g/sub/r",
                0,
                200,
                "",
                versioned,
                "public",
            ),
            (
                GenericGit,
                "https://example.test/g/sub/r",
                0,
                200,
                "text/html",
                b"<html>".to_vec(),
                "error",
            ),
            (
                GenericGit,
                "https://example.test/g/sub/r",
                0,
                307,
                "",
                vec![],
                "error",
            ),
            (
                GenericGit,
                "ssh://git@local:2222/g/sub/r",
                0,
                502,
                "",
                vec![],
                "error",
            ),
        ] {
            let paths = Arc::new(Mutex::new(Vec::new()));
            let server = Server::start(false, {
                let paths = paths.clone();
                move |req| {
                    let body = body.clone();
                    let paths = paths.clone();
                    async move {
                        assert!(!req.headers().contains_key(header::AUTHORIZATION));
                        assert!(!req.headers().contains_key("private-token"));
                        assert_eq!(req.headers()[header::USER_AGENT], "mica-term-gpui/0.2");
                        paths.lock().push(req.uri().to_string());
                        if req.uri().path().contains("/api/") {
                            reply(
                                api,
                                if provider == GitLab {
                                    r#"{"visibility":"internal"}"#
                                } else {
                                    r#"{"private":true}"#
                                },
                            )
                        } else {
                            Response::builder()
                                .status(code)
                                .header(header::CONTENT_TYPE, kind)
                                .body(body.into())
                                .unwrap()
                        }
                    }
                }
            })
            .await;
            let mut cfg = config(provider, endpoint);
            cfg.git_web_base = Some("https://forge.test/mount".into());
            cfg.username_or_access_key = "user".into();
            let token = SyncBackendSecret::password("token");
            let is_https = endpoint.starts_with("https:");
            let b = backend(
                &cfg,
                if is_https { &token } else { &ssh },
                server.http.clone(),
            )
            .unwrap();
            let result = b.require_private().await;
            match expected {
                "ok" => result.unwrap(),
                "error" => assert!(matches!(result, Err(SyncError::Storage(_)))),
                v => assert_eq!(
                    result,
                    Err(SyncError::RepositoryNotPrivate {
                        visibility: v.into()
                    })
                ),
            }
            let paths = paths.lock();
            assert_eq!(
                paths.len(),
                if api == 0 || expected == "internal" {
                    1
                } else {
                    2
                }
            );
            if expected != "internal" {
                assert_eq!(
                    paths.last().unwrap(),
                    if is_https {
                        "/g/sub/r/info/refs?service=git-upload-pack"
                    } else {
                        "/mount/g/sub/r.git/info/refs?service=git-upload-pack"
                    }
                );
            }
        }
        let cfg = config(GitLab, "ssh://git@local:2222/g/r.git");
        let mut ssh = ssh;
        backend(&cfg, &ssh, SyncHttpClient::default())
            .unwrap()
            .require_private()
            .await
            .unwrap();
        ssh.password_or_secret_key = "optional-token".into();
        assert!(
            matches!(backend(&cfg, &ssh, SyncHttpClient::default()).unwrap().require_private().await, Err(SyncError::Storage(s)) if s.contains("Web"))
        );
    }

    enum PushFault {
        LostReply,
        IncompleteReport,
        ConcurrentUpdate,
    }

    #[derive(Default)]
    struct Traffic {
        connections: usize,
        advertisements: Vec<&'static str>,
        rpc: Vec<(&'static str, Vec<u8>, usize)>,
        public: bool,
        push_fault: Option<PushFault>,
        advertised_caps: Option<&'static str>,
        pause_push: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
        corrupt_fetch: bool,
    }

    pub(in crate::sync) struct GitFixture {
        pub repo: Arc<BareRepo>,
        pub server: Server,
        traffic: Arc<Mutex<Traffic>>,
    }

    impl GitFixture {
        pub async fn new() -> Self {
            let repo = Arc::new(BareRepo::new());
            let traffic = Arc::new(Mutex::new(Traffic::default()));
            let server = git_http(repo.clone(), traffic.clone()).await;
            Self {
                repo,
                server,
                traffic,
            }
        }

        pub fn config(&self) -> SyncConfig {
            config(GitHub, &format!("{}/org/repo", self.server.endpoint))
        }

        pub fn seed_files(&self) {
            seed_commit(&self.repo, None, None);
        }

        pub fn upload_counts(&self) -> (usize, usize) {
            let traffic = self.traffic.lock();
            (
                traffic
                    .advertisements
                    .iter()
                    .filter(|&&s| s == UPLOAD)
                    .count(),
                traffic.rpc.iter().filter(|(s, _, _)| *s == UPLOAD).count(),
            )
        }

        pub fn pause_push(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (arrived, blocked) = oneshot::channel();
            let (resume, resumed) = oneshot::channel();
            self.traffic.lock().pause_push = Some((arrived, resumed));
            (blocked, resume)
        }

        pub fn corrupt_next_fetch(&self) {
            self.traffic.lock().corrupt_fetch = true;
        }
    }

    fn git_reply(body: Vec<u8>, service: &str, kind: &str) -> Response<Bytes> {
        Response::builder()
            .status(200)
            .header(
                header::CONTENT_TYPE,
                format!("application/x-{service}-{kind}"),
            )
            .body(body.into())
            .unwrap()
    }

    async fn git_http(repo: Arc<BareRepo>, traffic: Arc<Mutex<Traffic>>) -> Server {
        Server::start(false, move |req: Request<Bytes>| {
            let (repo, traffic) = (repo.clone(), traffic.clone());
            async move {
                assert_eq!(req.headers()[header::USER_AGENT], "mica-term-gpui/0.2");
                if req.uri().path().starts_with("/api/v3/repos/") {
                    assert_eq!(req.headers()[header::AUTHORIZATION], "Bearer token");
                    return reply(
                        200,
                        if traffic.lock().public {
                            r#"{"private":false}"#
                        } else {
                            r#"{"private":true}"#
                        },
                    );
                }
                assert_eq!(
                    req.headers()[header::AUTHORIZATION],
                    basic_authorization("x-access-token", "token")
                );
                let discovery = req.method() == Method::GET;
                let service = match (req.uri().path(), req.uri().query()) {
                    ("/org/repo.git/info/refs", Some("service=git-upload-pack"))
                    | ("/org/repo.git/git-upload-pack", None) => UPLOAD,
                    ("/org/repo.git/info/refs", Some("service=git-receive-pack"))
                    | ("/org/repo.git/git-receive-pack", None) => RECEIVE,
                    other => panic!("{other:?}"),
                };
                let cmd = service.strip_prefix("git-").unwrap();
                if discovery {
                    traffic.lock().advertisements.push(service);
                    let mut body =
                        encode_pkt_line(format!("# service={service}\n").as_bytes()).unwrap();
                    body.extend_from_slice(PKT_FLUSH);
                    let mut ad: BytesMut = repo
                        .git(&[cmd, "--stateless-rpc", "--advertise-refs", "."], b"")
                        .as_slice()
                        .into();
                    if let Some(caps) = traffic.lock().advertised_caps {
                        let PktLine::Data(first) = next_packet(&mut ad).unwrap() else {
                            panic!("expected refs");
                        };
                        let name = first.split(|&b| b == 0).next().unwrap();
                        body.extend(
                            encode_pkt_line(&[name, b"\0", caps.as_bytes(), b"\n"].concat())
                                .unwrap(),
                        );
                    }
                    body.extend_from_slice(&ad);
                    git_reply(body, service, "advertisement")
                } else {
                    assert_eq!(req.method(), Method::POST);
                    assert_eq!(
                        req.headers()[header::CONTENT_TYPE],
                        format!("application/x-{service}-request")
                    );
                    let fault = if service == RECEIVE {
                        let pause = traffic.lock().pause_push.take();
                        if let Some((arrived, resumed)) = pause {
                            arrived.send(()).unwrap();
                            resumed.await.unwrap();
                        }
                        traffic.lock().push_fault.take()
                    } else {
                        None
                    };
                    if matches!(fault, Some(PushFault::ConcurrentUpdate)) {
                        let parent = repo.line(&["rev-parse", "HEAD"], b"");
                        seed_commit(&repo, Some(b"winner"), Some(&parent));
                    }
                    let output = repo.run(&[cmd, "--stateless-rpc", "."], req.body());
                    // CGI serves stdout; Git progress without sideband is written to the server log.
                    if !output.stderr.is_empty() {
                        eprint!("{}", String::from_utf8_lossy(&output.stderr));
                    }
                    let mut body = output.stdout;
                    let mut log = traffic.lock();
                    if service == UPLOAD && std::mem::take(&mut log.corrupt_fetch) {
                        let offset = body.windows(4).position(|w| w == b"PACK").unwrap();
                        body[offset] ^= 1;
                    }
                    log.rpc.push((service, req.body().to_vec(), body.len()));
                    let mut res = git_reply(body, service, "result");
                    match fault {
                        Some(PushFault::LostReply) => {
                            res.extensions_mut().insert(DropResponse);
                        }
                        Some(PushFault::IncompleteReport) => {
                            *res.body_mut() = Bytes::from_static(PKT_FLUSH);
                        }
                        _ => {}
                    }
                    res
                }
            }
        })
        .await
    }

    fn seed_commit(repo: &BareRepo, manifest: Option<&[u8]>, parent: Option<&str>) -> String {
        let blob = |bytes: &[u8]| repo.line(&["hash-object", "-w", "--stdin"], bytes);
        // Incompressible unmanaged content makes a full refetch observably larger than a delta.
        let readme: Vec<u8> = (0..1024u32)
            .flat_map(|i| Sha256::digest(i.to_be_bytes()))
            .collect();
        let readme = blob(&readme);
        let tree = |entries: String| repo.line(&["mktree"], entries.as_bytes());
        let unrelated = tree(format!("100644 blob {readme}\tinside\n"));
        let mut entries = format!(
            "100644 blob {readme}\tREADME.md\n100755 blob {}\trun\n120000 blob {}\tlink\n040000 tree {unrelated}\tsubdir\n",
            blob(b"#!/bin/sh\n"),
            blob(b"README.md")
        );
        if let Some(manifest) = manifest {
            let snapshots = tree(format!(
                "100644 blob {}\told.mica.enc\n",
                blob(b"old snapshot")
            ));
            let managed = tree(format!(
                "100644 blob {}\tmanifest.json\n040000 tree {snapshots}\tsnapshots\n",
                blob(manifest)
            ));
            entries.push_str(&format!("040000 tree {managed}\tMicaTerm\n"));
        }
        let root = tree(entries);
        let mut args = vec!["commit-tree", &root];
        if let Some(parent) = parent {
            args.extend(["-p", parent]);
        }
        let tip = repo.line(&args, b"fixture\n");
        repo.git(&["update-ref", "refs/heads/main", &tip], b"");
        tip
    }

    fn contains_bytes(bytes: &[u8], needle: &[u8]) -> bool {
        bytes.windows(needle.len()).any(|w| w == needle)
    }

    async fn exercise_wire(b: &GitBackend, repo: &BareRepo, traffic: &Mutex<Traffic>) {
        let history = seed_commit(repo, Some(b"historical"), None);
        let first = seed_commit(repo, Some(b"first"), Some(&history));
        let cold = b.ensure_ready().await.unwrap();
        assert_eq!(cold.branch, "main");
        assert_eq!(cold.tip_oid.unwrap().to_hex(), first);
        assert_eq!(cold.managed_files.len(), 2);
        assert_eq!(cold.managed_files[MANIFEST].0.as_ref(), b"first");
        let readme = GitOid::from_hex(repo.line(&["rev-parse", "HEAD:README.md"], b"")).unwrap();
        let unrelated = GitOid::from_hex(repo.line(&["rev-parse", "HEAD:subdir"], b"")).unwrap();
        assert!(!cold.objects.contains_key(&readme) && !cold.objects.contains_key(&unrelated));
        assert!(
            !cold
                .objects
                .contains_key(&GitOid::from_hex(&history).unwrap())
        );
        assert!(
            fs::metadata(b.cache_path(&cold.branch).unwrap().unwrap())
                .unwrap()
                .len()
                < 4096
        );
        let cold_bytes = {
            let log = traffic.lock();
            assert_eq!(log.advertisements, [UPLOAD]);
            let (service, request, bytes) = &log.rpc[0];
            assert_eq!(*service, UPLOAD);
            assert!(contains_bytes(request, b"deepen 1\n"));
            assert!(contains_bytes(request, format!("want {first}").as_bytes()));
            assert!(*bytes > 32_000);
            *bytes
        };
        let idle = b.fetch_pinned_tree().await.unwrap();
        assert_eq!(idle.objects, cold.objects);
        {
            let log = traffic.lock();
            assert_eq!(log.advertisements, [UPLOAD, UPLOAD]);
            if matches!(b.target.remote, GitRemote::Ssh { .. }) {
                assert_eq!(log.connections, 2);
                assert_eq!(log.rpc.len(), 2);
                assert_eq!(log.rpc[1], (UPLOAD, PKT_FLUSH.to_vec(), 0));
            } else {
                assert_eq!(log.rpc.len(), 1);
            }
        }
        let second = seed_commit(repo, Some(b"second"), Some(&first));
        let incremental = b.fetch_pinned_tree().await.unwrap();
        assert_eq!(incremental.tip_oid.unwrap().to_hex(), second);
        assert_eq!(incremental.managed_files[MANIFEST].0.as_ref(), b"second");
        {
            let log = traffic.lock();
            let (_, request, bytes) = log.rpc.last().unwrap();
            assert!(contains_bytes(
                request,
                format!("shallow {first}\n").as_bytes()
            ));
            assert!(contains_bytes(
                request,
                format!("have {first}\n").as_bytes()
            ));
            assert!(!contains_bytes(request, b"deepen"));
            assert!(*bytes < cold_bytes / 8);
            if matches!(b.target.remote, GitRemote::Ssh { .. }) {
                assert_eq!(log.connections, 3);
            }
        }
        let preserved = ["README.md", "run", "link", "subdir"];
        let listing = |rev| {
            repo.git(
                &[&["ls-tree", "-z", rev, "--"][..], &preserved].concat(),
                b"",
            )
        };
        let before = listing("HEAD");
        let upserts = BTreeMap::from([
            (MANIFEST.into(), Bytes::from_static(b"third")),
            (
                "snapshots/new.mica.enc".into(),
                Bytes::from_static(b"new snapshot"),
            ),
        ]);
        let next = b
            .push_atomic_commit(
                &incremental,
                &upserts,
                &["snapshots/old.mica.enc".into()],
                "publish",
            )
            .await
            .unwrap();
        assert_eq!(next.managed_files.len(), 2);
        assert!(!next.managed_files.contains_key("snapshots/old.mica.enc"));
        assert_eq!(
            repo.line(&["rev-parse", "HEAD"], b""),
            next.tip_oid.unwrap().to_hex()
        );
        assert_eq!(repo.line(&["rev-parse", "HEAD^"], b""), second);
        assert_eq!(repo.line(&["rev-list", "--count", "HEAD"], b""), "4");
        assert_eq!(
            repo.git(
                &["cat-file", "blob", "HEAD:MicaTerm/snapshots/new.mica.enc"],
                b""
            ),
            b"new snapshot"
        );
        assert_eq!(listing("HEAD"), before);
        assert!(repo.git(&["fsck", "--full"], b"").is_empty());
        assert_eq!(b.fetch_pinned_tree().await.unwrap().tip_oid, next.tip_oid);
        assert_eq!(
            b.push_atomic_commit(&incremental, &upserts, &[], "stale")
                .await
                .unwrap_err(),
            SyncError::PreconditionFailed
        );
        let log = traffic.lock();
        assert_eq!(
            log.rpc
                .iter()
                .filter(|(s, data, _)| *s == RECEIVE && data != PKT_FLUSH)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn real_smart_http_shallow_idle_incremental_atomic_push_and_cache_integrity() {
        let repo = Arc::new(BareRepo::new());
        let traffic = Arc::new(Mutex::new(Traffic::default()));
        let server = git_http(repo.clone(), traffic.clone()).await;
        let b = GitBackend::new(
            &config(GitHub, &format!("{}/org/repo", server.endpoint)),
            &SyncBackendSecret::password("token"),
            server.http.clone(),
            Some(&repo.0.join("cache")),
            None,
            None,
        )
        .unwrap();
        exercise_wire(&b, &repo, &traffic).await;
        let cache = &b.cache_path("main").unwrap().unwrap();
        let mut bad = fs::read(cache).unwrap();
        *bad.last_mut().unwrap() ^= 1;
        fs::write(cache, &bad).unwrap();
        let before = traffic.lock().rpc.len();
        assert!(
            matches!(b.fetch_pinned_tree().await, Err(SyncError::Storage(s)) if s.contains("缓存") && s.contains("损坏"))
        );
        assert_eq!(fs::read(cache).unwrap(), bad);
        assert_eq!(traffic.lock().rpc.len(), before);
    }

    #[tokio::test]
    async fn empty_repo_privacy_flip_and_lost_push_reconciliation() {
        let repo = Arc::new(BareRepo::new());
        let traffic = Arc::new(Mutex::new(Traffic::default()));
        let server = git_http(repo.clone(), traffic.clone()).await;
        let mut cfg = config(GitHub, &format!("{}/org/repo", server.endpoint));
        cfg.remote_prefix.clear();
        let b = GitBackend::new(
            &cfg,
            &SyncBackendSecret::password("token"),
            server.http.clone(),
            Some(&repo.0.join("cache")),
            None,
            None,
        )
        .unwrap();
        let pinned = b.ensure_ready().await.unwrap();
        assert_eq!((pinned.branch.as_str(), pinned.tip_oid), ("main", None));
        let edits = BTreeMap::from([(MANIFEST.into(), Bytes::from_static(b"init"))]);
        traffic.lock().public = true;
        assert!(matches!(
            b.push_atomic_commit(&pinned, &edits, &[], "init").await,
            Err(SyncError::RepositoryNotPrivate { .. })
        ));
        {
            let mut log = traffic.lock();
            assert_eq!(log.advertisements, [UPLOAD]);
            assert!(log.rpc.is_empty());
            log.public = false;
            log.push_fault = Some(PushFault::LostReply);
        }
        let next = b
            .push_atomic_commit(&pinned, &edits, &[], "init")
            .await
            .unwrap();
        assert_eq!(repo.line(&["rev-list", "--count", "HEAD"], b""), "1");
        assert_eq!(
            repo.git(&["cat-file", "blob", "HEAD:manifest.json"], b""),
            b"init"
        );
        assert_eq!(next.managed_files[MANIFEST].0.as_ref(), b"init");
        assert_eq!(
            b.load_cache(&b.cache_path(&next.branch).unwrap().unwrap())
                .unwrap()
                .unwrap()
                .tip_oid,
            next.tip_oid
        );
        let log = traffic.lock();
        assert_eq!(log.advertisements, [UPLOAD, RECEIVE, UPLOAD]);
        assert_eq!(log.rpc.len(), 1);
    }

    #[tokio::test]
    async fn receive_pack_race_and_incomplete_report_have_distinct_outcomes() {
        let repo = Arc::new(BareRepo::new());
        seed_commit(&repo, Some(b"first"), None);
        let traffic = Arc::new(Mutex::new(Traffic::default()));
        let server = git_http(repo.clone(), traffic.clone()).await;
        let b = backend(
            &config(GitHub, &format!("{}/org/repo", server.endpoint)),
            &SyncBackendSecret::password("token"),
            server.http.clone(),
        )
        .unwrap();
        let pinned = b.fetch_pinned_tree().await.unwrap();
        let edits = BTreeMap::from([(MANIFEST.into(), Bytes::from_static(b"candidate"))]);
        traffic.lock().push_fault = Some(PushFault::ConcurrentUpdate);
        assert_eq!(
            b.push_atomic_commit(&pinned, &edits, &[], "race")
                .await
                .unwrap_err(),
            SyncError::PreconditionFailed
        );
        assert_eq!(
            repo.git(&["cat-file", "blob", "HEAD:MicaTerm/manifest.json"], b""),
            b"winner"
        );
        let winner = b.fetch_pinned_tree().await.unwrap();
        traffic.lock().push_fault = Some(PushFault::IncompleteReport);
        assert!(matches!(
            b.push_atomic_commit(&winner, &edits, &[], "publish").await,
            Err(SyncError::Storage(_))
        ));
        assert_eq!(
            repo.git(&["cat-file", "blob", "HEAD:MicaTerm/manifest.json"], b""),
            b"candidate"
        );
        // A complete HTTP response with a malformed report is a protocol failure.
        assert_eq!(
            traffic.lock().advertisements,
            [UPLOAD, RECEIVE, UPLOAD, RECEIVE]
        );
    }

    #[tokio::test]
    async fn peers_without_shallow_or_sideband_and_missing_report_status() {
        let repo = Arc::new(BareRepo::new());
        let traffic = Arc::new(Mutex::new(Traffic::default()));
        let server = git_http(repo.clone(), traffic.clone()).await;
        seed_commit(&repo, Some(b"base"), None);
        let b = backend(
            &config(GitHub, &format!("{}/org/repo", server.endpoint)),
            &SyncBackendSecret::password("token"),
            server.http.clone(),
        )
        .unwrap();
        traffic.lock().advertised_caps = Some("");
        let base = b.fetch_pinned_tree().await.unwrap();
        assert_eq!(base.managed_files[MANIFEST].0.as_ref(), b"base");
        assert!(
            matches!(b.push_atomic_commit(&base, &BTreeMap::new(), &[], "unsupported").await,
            Err(SyncError::Storage(s)) if s.contains("report-status"))
        );
        {
            let mut log = traffic.lock();
            assert_eq!(log.rpc.len(), 1);
            let mut sent = BytesMut::from(log.rpc[0].1.as_slice());
            assert_eq!(
                next_packet(&mut sent).unwrap(),
                PktLine::Data(format!("want {}\n", base.tip_oid.unwrap().to_hex()).into())
            );
            assert_eq!(next_packet(&mut sent).unwrap(), PktLine::Flush);
            log.advertised_caps = Some("report-status");
        }
        let next = b
            .push_atomic_commit(&base, &BTreeMap::new(), &[], "raw report")
            .await
            .unwrap();
        assert_eq!(
            repo.line(&["rev-parse", "HEAD"], b""),
            next.tip_oid.unwrap().to_hex()
        );
        assert!(!contains_bytes(
            &traffic.lock().rpc.last().unwrap().1,
            b"side-band-64k"
        ));
    }

    #[tokio::test]
    async fn advertisement_preamble_v1_object_format_and_default_branch_order() {
        let wire = Arc::new(Mutex::new((Vec::new(), "advertisement")));
        let server = Server::start(false, {
            let wire = wire.clone();
            move |_| {
                let (data, kind) = wire.lock().clone();
                async move { git_reply(data, UPLOAD, kind) }
            }
        })
        .await;
        let b = backend(
            &config(GitHub, "https://example.test/org/repo"),
            &SyncBackendSecret::password("t"),
            server.http.clone(),
        )
        .unwrap();
        let mut banner = encode_pkt_line(b"# service=git-upload-pack\n").unwrap();
        banner.extend_from_slice(PKT_FLUSH);
        let ad = |refs: &[&str], caps: &str, oid: &str| {
            let mut data = banner.clone();
            data.extend(encode_pkt_line(b"version 1\n").unwrap());
            for (i, r) in refs.iter().enumerate() {
                let mut line = format!("{oid} {r}");
                if i == 0 {
                    line.push('\0');
                    line.push_str(caps);
                }
                line.push('\n');
                data.extend(encode_pkt_line(line.as_bytes()).unwrap());
            }
            data.extend_from_slice(PKT_FLUSH);
            data
        };
        let oid = "a".repeat(40);
        let heads = ["refs/heads/master", "refs/heads/main", "refs/heads/topic"];
        for (names, caps, expected) in [
            (&heads[..], "symref=HEAD:refs/heads/topic", Some("topic")),
            (&heads[..], "", Some("main")),
            (&heads[..1], "", Some("master")),
            (&heads[2..], "", None),
            (&["refs/tags/release"][..], "", Some("main")),
        ] {
            wire.lock().0 = ad(names, caps, &oid);
            let refs = b.discover_refs(UPLOAD).await.unwrap();
            assert_eq!(refs.branch(Some("configured")).unwrap(), "configured");
            match expected {
                Some(branch) => assert_eq!(refs.branch(None).unwrap(), branch),
                None => assert!(
                    matches!(refs.branch(None), Err(SyncError::Storage(s)) if s.contains("明确填写分支名"))
                ),
            }
        }
        wire.lock().0 = ad(&["capabilities^{}"], "report-status", &"0".repeat(40));
        assert!(b.discover_refs(UPLOAD).await.unwrap().heads.is_empty());
        wire.lock().0 = ad(&heads, "object-format=sha256", &"a".repeat(64));
        assert!(
            matches!(b.discover_refs(UPLOAD).await, Err(SyncError::Storage(s)) if s.contains("SHA-256"))
        );
        for bad in [
            encode_pkt_line(b"# service=git-receive-pack\n").unwrap(),
            encode_pkt_line(b"# service=git-upload-pack\n").unwrap(),
            Vec::from(PKT_FLUSH),
        ] {
            wire.lock().0 = bad;
            assert!(matches!(
                b.discover_refs(UPLOAD).await,
                Err(SyncError::Storage(_))
            ));
        }
        *wire.lock() = (ad(&heads, "", &oid), "result");
        assert!(
            matches!(b.discover_refs(UPLOAD).await, Err(SyncError::Storage(s)) if s.contains("响应类型"))
        );
    }

    // One stateful Git child per SSH exec. Its stdout advertises refs before stdin receives
    // wants or update commands, so reconnecting halfway through cannot pass these tests.
    struct SshPeer {
        repo: Arc<BareRepo>,
        traffic: Arc<Mutex<Traffic>>,
        login_key: keys::PublicKey,
        child: Option<std::process::Child>,
        request: Vec<u8>,
        service: &'static str,
    }

    impl Drop for SshPeer {
        fn drop(&mut self) {
            if let Some(child) = &mut self.child {
                if child.try_wait().unwrap().is_none() {
                    child.kill().unwrap();
                }
                child.wait().unwrap();
            }
        }
    }

    impl server::Handler for SshPeer {
        type Error = anyhow::Error;
        async fn auth_publickey(
            &mut self,
            user: &str,
            key: server::VerifiedPublicKey<'_>,
        ) -> anyhow::Result<server::Auth> {
            Ok(
                if user == "git" && key.public_key.key_data() == self.login_key.key_data() {
                    server::Auth::Accept
                } else {
                    server::Auth::reject()
                },
            )
        }

        async fn channel_open_session(
            &mut self,
            _: Channel<server::Msg>,
            reply: server::ChannelOpenHandle,
            _: &mut server::Session,
        ) -> anyhow::Result<()> {
            reply.accept().await;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            id: ChannelId,
            cmd: &[u8],
            session: &mut server::Session,
        ) -> anyhow::Result<()> {
            let service = match cmd {
                b"git-upload-pack '/Org/It'\\''s Mine.git'" => UPLOAD,
                b"git-receive-pack '/Org/It'\\''s Mine.git'" => RECEIVE,
                _ => anyhow::bail!("unexpected exec command {}", String::from_utf8_lossy(cmd)),
            };
            self.service = service;
            session.channel_success(id)?;
            let child = self.child.insert(
                self.repo
                    .command(&[service.strip_prefix("git-").unwrap(), "."])
                    .spawn()?,
            );
            let mut buf = [0; 8192];
            let mut lines = BytesMut::new();
            loop {
                let n = child.stdout.as_mut().unwrap().read(&mut buf)?;
                anyhow::ensure!(n != 0, "Git child ended during advertisement");
                // Fragment even the four-byte packet lengths across SSH data messages.
                for chunk in buf[..n].chunks(11) {
                    session.data(id, chunk.to_vec())?;
                }
                lines.extend_from_slice(&buf[..n]);
                while let Some(line) = take_pkt_line(&mut lines)? {
                    if line == PktLine::Flush {
                        self.traffic.lock().advertisements.push(service);
                        return Ok(());
                    }
                }
            }
        }

        async fn data(
            &mut self,
            _: ChannelId,
            data: &[u8],
            _: &mut server::Session,
        ) -> anyhow::Result<()> {
            self.child
                .as_mut()
                .unwrap()
                .stdin
                .as_mut()
                .unwrap()
                .write_all(data)?;
            self.request.extend_from_slice(data);
            Ok(())
        }

        async fn channel_eof(
            &mut self,
            id: ChannelId,
            session: &mut server::Session,
        ) -> anyhow::Result<()> {
            let child = self.child.take().unwrap();
            let output = child.wait_with_output()?;
            let mut log = self.traffic.lock();
            log.rpc.push((
                self.service,
                std::mem::take(&mut self.request),
                output.stdout.len(),
            ));
            if self.service == RECEIVE
                && matches!(log.push_fault.take(), Some(PushFault::LostReply))
            {
                session.close(id)?;
                return Ok(());
            }
            for chunk in output.stdout.chunks(8192) {
                session.data(id, chunk.to_vec())?;
            }
            if !output.stderr.is_empty() {
                session.extended_data(id, 1, output.stderr)?;
            }
            // A clean SSH channel close can complete the upload without optional exit-status or EOF.
            if self.service != UPLOAD || !output.status.success() {
                session.eof(id)?;
                session.exit_status_request(id, output.status.code().unwrap() as u32)?;
            }
            session.close(id)?;
            Ok(())
        }
    }

    #[tokio::test]
    async fn real_ssh_single_connection_negotiation_host_trust_and_changed_key() {
        let repo = Arc::new(BareRepo::new());
        let traffic = Arc::new(Mutex::new(Traffic::default()));
        let server_key = Arc::new(Mutex::new(key()));
        let fingerprint = server_key
            .lock()
            .public_key()
            .fingerprint(keys::HashAlg::Sha256)
            .to_string();
        let login_key = key();
        let secret = ssh_secret(&login_key);
        let sessions = Arc::new(Mutex::new(Vec::new()));
        let dial = {
            let (repo, traffic, server_key, sessions) = (
                repo.clone(),
                traffic.clone(),
                server_key.clone(),
                sessions.clone(),
            );
            move || {
                traffic.lock().connections += 1;
                let (local, peer) = tokio::io::duplex(65536);
                let config = server::Config {
                    keys: vec![server_key.lock().clone()],
                    auth_rejection_time: std::time::Duration::ZERO,
                    ..Default::default()
                };
                let handler = SshPeer {
                    repo: repo.clone(),
                    traffic: traffic.clone(),
                    login_key: login_key.public_key().clone(),
                    child: None,
                    request: vec![],
                    service: "",
                };
                sessions.lock().push(tokio::spawn(async move {
                    server::run_stream(Arc::new(config), peer, handler)
                        .await?
                        .await
                }));
                local
            }
        };
        let cfg = config(GenericGit, "ssh://git@local:2222/Org/It's%20Mine.git");
        let store = KnownHostsStore::new(repo.0.join("known_hosts"));
        let mut b = GitBackend::new(
            &cfg,
            &secret,
            SyncHttpClient::default(),
            Some(&repo.0.join("cache")),
            Some(store),
            None,
        )
        .unwrap();
        crate::ssh::client::TEST_SSH_STREAM.scope(Box::new(dial), async {
            assert_eq!(b.fetch_pinned_tree().await.unwrap_err(), SyncError::UntrustedSshHost {
                host: "local".into(), port: 2222, fingerprint: fingerprint.clone(),
            });
            let (tx, mut rx) = mpsc::unbounded_channel();
            b.ssh_events = Some(tx);
            let prompt = |mut rx: mpsc::UnboundedReceiver<SshSessionEvent>, accept: bool| {
                let fingerprint = fingerprint.clone();
                async move {
                    while let Some(event) = rx.recv().await {
                        if let SshSessionEvent::HostKeyPrompt(prompt) = event {
                            assert_eq!((prompt.host.as_str(), prompt.port, prompt.fingerprint), ("local", 2222, fingerprint));
                            prompt.decision_tx.send(accept).unwrap();
                            return rx;
                        }
                    }
                    panic!("missing SSH trust prompt");
                }
            };
            let (result, events) = tokio::join!(b.fetch_pinned_tree(), prompt(rx, false));
            assert!(matches!(result, Err(SyncError::AuthFailed(s)) if s.contains("拒绝")));
            traffic.lock().connections = 0;
            (_, rx) = tokio::join!(exercise_wire(&b, &repo, &traffic), prompt(events, true));
            let before = b.fetch_pinned_tree().await.unwrap();
            traffic.lock().push_fault = Some(PushFault::LostReply);
            let after = b.push_atomic_commit(&before, &BTreeMap::new(), &[], "lost SSH reply").await.unwrap();
            assert_eq!(after.tip_oid.unwrap().to_hex(), repo.line(&["rev-parse", "HEAD"], b""));
            assert!(traffic.lock().advertisements.ends_with(&[RECEIVE, UPLOAD]));
            *server_key.lock() = key();
            let changed = server_key.lock().public_key().fingerprint(keys::HashAlg::Sha256).to_string();
            assert!(matches!(b.fetch_pinned_tree().await, Err(SyncError::AuthFailed(s)) if s.contains(&fingerprint) && s.contains(&changed)));
            while let Ok(event) = rx.try_recv() { assert!(!matches!(event, SshSessionEvent::HostKeyPrompt(_))); }
        }).await;
        let tasks = std::mem::take(&mut *sessions.lock());
        for task in tasks {
            // Refused handshakes close the duplex stream before authentication.
            if let Err(e) = tokio::time::timeout(SSH_EXEC_TIMEOUT, task)
                .await
                .unwrap()
                .unwrap()
            {
                assert!(
                    matches!(
                        e.downcast_ref::<russh::Error>(),
                        Some(russh::Error::Disconnect | russh::Error::IO(_))
                    ) || e.downcast_ref::<std::io::Error>().is_some(),
                    "{e:#}"
                );
            }
        }
    }

    #[test]
    fn report_status_requires_unpack_and_the_requested_ref_and_classifies_rejections() {
        let b = backend(
            &config(Gitee, "git@gitee.com:g/r"),
            &ssh_secret(&key()),
            SyncHttpClient::default(),
        )
        .unwrap();
        let name = "refs/heads/main";
        for sideband in [false, true] {
            for (status, expected) in [
                ("unpack ok\nok refs/heads/main", "ok"),
                ("unpack ok", "incomplete"),
                ("ok refs/heads/main", "incomplete"),
                ("unpack ok\nok refs/heads/elsewhere", "incomplete"),
                ("unpack bad object\nok refs/heads/main", "incomplete"),
                ("unpack ok\nng refs/heads/main non-fast-forward", "stale"),
                ("unpack ok\nng refs/heads/main fetch first", "stale"),
                ("unpack ok\nng refs/heads/main stale info", "stale"),
                (
                    "unpack ok\nng refs/heads/main protected branch hook declined",
                    "protected",
                ),
                ("unpack ok\nng refs/heads/main permission denied", "auth"),
            ] {
                let mut body = Vec::new();
                for line in status.lines() {
                    body.extend(encode_pkt_line(format!("{line}\n").as_bytes()).unwrap());
                }
                body.extend_from_slice(PKT_FLUSH);
                if sideband {
                    let mut outer = encode_pkt_line(b"\x02progress").unwrap();
                    for piece in body.chunks(9) {
                        outer.extend(encode_pkt_line(&[b"\x01", piece].concat()).unwrap());
                    }
                    outer.extend_from_slice(PKT_FLUSH);
                    body = outer;
                }
                let result = b.report_status(body.into(), Vec::new(), sideband, name);
                match expected {
                    "ok" => result.unwrap(),
                    "incomplete" => assert!(matches!(result, Err(SyncError::Storage(_)))),
                    "stale" => assert_eq!(result, Err(SyncError::PreconditionFailed)),
                    "protected" => assert!(
                        matches!(result, Err(SyncError::Storage(s)) if s.contains("mica-sync"))
                    ),
                    "auth" => assert!(
                        matches!(result, Err(SyncError::AuthFailed(s)) if s.contains("Gitee") && s.contains("Deploy Key"))
                    ),
                    _ => unreachable!(),
                }
            }
        }
        assert!(matches!(
            b.report_status(Bytes::from_static(b"0015unpack"), Vec::new(), false, name),
            Err(SyncError::Storage(_))
        ));
    }

    #[test]
    fn http_paths_preserve_repository_names_and_hosted_clone_suffixes() {
        for provider in [GitHub, GitLab, Gitee] {
            let mut cfg = config(
                provider,
                "https://Example.Org:8443/Team/Sub/More/My%20Repo+V.git/",
            );
            cfg.remote_prefix = " /Cloud/同步/ ".into();
            cfg.git_branch = Some("release/同步-v1".into());
            let target = NormalizedGitTarget::parse(&cfg).unwrap();
            assert_eq!(target.repo_full_path, "Team/Sub/More/My Repo+V");
            assert_eq!(target.key_prefix, "Cloud/同步/");
            assert_eq!(target.branch.as_deref(), Some("release/同步-v1"));
            assert_eq!(
                target.web_base.unwrap().as_str(),
                "https://example.org:8443/"
            );
            let GitRemote::Https { clone_url } = target.remote else {
                panic!("expected HTTP")
            };
            assert_eq!(
                clone_url.as_str(),
                "https://example.org:8443/Team/Sub/More/My%20Repo+V.git"
            );
            cfg.endpoint = "http://example.org/Team/Name.git.git".into();
            let target = NormalizedGitTarget::parse(&cfg).unwrap();
            assert_eq!(target.repo_full_path, "Team/Name.git");
            let GitRemote::Https { clone_url } = target.remote else {
                panic!("expected HTTP")
            };
            assert_eq!(clone_url.path(), "/Team/Name.git.git");
            cfg.endpoint = "http://example.org/Team/Name/".into();
            let GitRemote::Https { clone_url } = NormalizedGitTarget::parse(&cfg).unwrap().remote
            else {
                panic!("expected HTTP")
            };
            assert_eq!(clone_url.path(), "/Team/Name.git");
        }
        for path in [
            "Repo",
            "with%20space",
            "user's+repo",
            "repo%23v",
            "Git/Repo.git/",
        ] {
            let endpoint = format!("http://forge.test/{path}");
            let target = NormalizedGitTarget::parse(&config(GenericGit, &endpoint)).unwrap();
            let GitRemote::Https { clone_url } = target.remote else {
                panic!("expected HTTP")
            };
            assert_eq!(clone_url.as_str(), endpoint);
        }
    }

    #[test]
    fn ssh_addresses_preserve_the_transport_path_and_derive_only_known_web_origins() {
        for (endpoint, user, host, port, path, web) in [
            (
                "git@host:Team/archive://Repo.git",
                "git",
                "host",
                22,
                "Team/archive://Repo.git",
                None,
            ),
            (
                "git@[::1]:2222/Org/Repo.git",
                "git",
                "::1",
                22,
                "2222/Org/Repo.git",
                None,
            ),
            (
                "ssh://build@[2001:db8::1]:2222/Srv/My%20Repo",
                "build",
                "2001:db8::1",
                2222,
                "/Srv/My Repo",
                None,
            ),
            (
                "ssh://GITLAB.com/Group/Sub/Repo.git",
                "git",
                "gitlab.com",
                22,
                "/Group/Sub/Repo.git",
                Some("https://gitlab.com/"),
            ),
            (
                "git@GITHUB.com:Team/Repo",
                "git",
                "github.com",
                22,
                "Team/Repo",
                Some("https://github.com/"),
            ),
            (
                "git@gitee.com:1234/Repo",
                "git",
                "gitee.com",
                22,
                "1234/Repo",
                Some("https://gitee.com/"),
            ),
            (
                "ssh://git@github.com:2222/Team/Repo",
                "git",
                "github.com",
                2222,
                "/Team/Repo",
                None,
            ),
            (
                "deploy@home:/srv/裸库+v2.git",
                "deploy",
                "home",
                22,
                "/srv/裸库+v2.git",
                None,
            ),
        ] {
            let target = NormalizedGitTarget::parse(&config(GenericGit, endpoint)).unwrap();
            assert_eq!(
                target.remote,
                GitRemote::Ssh {
                    user: user.into(),
                    host: host.into(),
                    port,
                    repo_path: path.into()
                }
            );
            assert_eq!(target.web_base.as_ref().map(Url::as_str), web);
            let relative = path.trim_start_matches('/');
            assert_eq!(
                target.repo_full_path,
                relative.strip_suffix(".git").unwrap_or(relative)
            );
        }
        let mut cfg = config(GenericGit, "git@intranet:Solo.git");
        cfg.git_web_base = Some("http://web.test:8080/forge".into());
        assert_eq!(
            NormalizedGitTarget::parse(&cfg)
                .unwrap()
                .web_base
                .unwrap()
                .as_str(),
            "http://web.test:8080/forge/"
        );
        let mut mounted = config(GitLab, "https://dev.test/gitlab/Team/Sub/Repo");
        mounted.git_web_base = Some("https://dev.test/gitlab".into());
        let parsed = NormalizedGitTarget::parse(&mounted).unwrap();
        assert_eq!(parsed.repo_full_path, "Team/Sub/Repo");
        assert_eq!(
            parsed.web_base.unwrap().as_str(),
            "https://dev.test/gitlab/"
        );
        let GitRemote::Https { clone_url } = parsed.remote else {
            panic!("expected HTTP");
        };
        assert_eq!(
            clone_url.as_str(),
            "https://dev.test/gitlab/Team/Sub/Repo.git"
        );
    }

    #[test]
    fn invalid_inputs_never_compare_as_a_saved_target() {
        for endpoint in [
            "",
            "file:///repo",
            "https://host",
            "https:///no-host",
            "https://user@host/repo",
            "https://user:secret@host/repo",
            "https://host/./repo",
            "https://host/x/../repo",
            "https://host/x/%2e%2E/repo",
            "https://host/x\\..\\repo",
            "https://host/repo?q",
            "https://host/repo#frag",
            "ssh://user:password@host/repo",
            "ssh://host:99999/repo",
            "ssh://host/../repo",
            "git@[::1]repo",
            "git@host:../repo",
            "git@host:",
            "git@host:repo?q",
            "git@host:repo#frag",
        ] {
            let cfg = config(GenericGit, endpoint);
            assert!(
                matches!(NormalizedGitTarget::parse(&cfg), Err(SyncError::Storage(_))),
                "{endpoint}"
            );
            assert!(!is_same_sync_target(&cfg, &cfg));
        }
        let mut cfg = config(GitLab, "https://gitlab.com/Group/Repo");
        for base in [
            "ssh://host/web",
            "https://token@host",
            "http://host/?q",
            "https://host/web#part",
            "http://host/../web",
        ] {
            cfg.git_web_base = Some(base.into());
            assert!(NormalizedGitTarget::parse(&cfg).is_err(), "{base}");
        }
        cfg.git_web_base = None;
        for prefix in ["prefix/../folder", "./folder", "x//y", "a\0b"] {
            cfg.remote_prefix = prefix.into();
            assert!(NormalizedGitTarget::parse(&cfg).is_err(), "{prefix}");
        }
        cfg.remote_prefix = "/".into();
        assert_eq!(NormalizedGitTarget::parse(&cfg).unwrap().key_prefix, "");
    }

    #[test]
    fn branch_names_obey_git_branch_ref_rules() {
        let mut cfg = config(GitHub, "https://github.com/a/b");
        for name in [
            "HEAD", "-a", ".hidden", "x/.y", "x.lock/a", "a..b", "a.", "/x", "x/", "x//y", "a@{b",
            "a b", "a~", "a^", "a:", "a?", "a*", "a[", "a\\", "a\x7f", "a\nb",
        ] {
            cfg.git_branch = Some(name.into());
            assert!(NormalizedGitTarget::parse(&cfg).is_err(), "{name:?}");
        }
        for name in ["main", "v1.2/fix", "Feature/-v", "x./y", "同步+v2", "@"] {
            cfg.git_branch = Some(name.into());
            assert_eq!(
                NormalizedGitTarget::parse(&cfg).unwrap().branch.as_deref(),
                Some(name)
            );
        }
        cfg.git_branch = Some(String::new());
        assert!(NormalizedGitTarget::parse(&cfg).unwrap().branch.is_none());
    }

    #[test]
    fn equality_uses_the_normalized_target_and_effective_principal() {
        for (provider, username) in [
            (GitHub, "x-access-token"),
            (GitLab, "oauth2"),
            (Gitee, ""),
            (GenericGit, ""),
        ] {
            let a = config(provider, "https://FORGE.test/Team/Repo");
            let mut b = a.clone();
            b.endpoint = "https://forge.test/Team/Repo.git/".into();
            b.username_or_access_key = username.into();
            b.remote_prefix = "/MicaTerm/".into();
            b.vault_id = Some("saved".into());
            assert!(is_same_sync_target(&a, &b));
            b.username_or_access_key = "someone".into();
            assert!(!is_same_sync_target(&a, &b));
            b.username_or_access_key = username.into();
            b.endpoint = "https://forge.test/team/Repo".into();
            assert!(!is_same_sync_target(&a, &b));
        }
        assert!(!is_same_sync_target(
            &config(GenericGit, "https://forge.test/Team%2FSub/Repo"),
            &config(GenericGit, "https://forge.test/Team/Sub/Repo"),
        ));
        let a = config(GenericGit, "git@host:Team/Repo");
        let mut b = a.clone();
        b.username_or_access_key = "ignored for SSH".into();
        b.endpoint = "git@host:Team/Repo.git".into();
        assert!(is_same_sync_target(&a, &b));
        for endpoint in [
            "other@host:Team/Repo",
            "git@host:/Team/Repo",
            "git@other:Team/Repo",
            "https://host/Team/Repo",
        ] {
            b.endpoint = endpoint.into();
            assert!(!is_same_sync_target(&a, &b));
        }
        for b in [
            SyncConfig {
                git_branch: Some("other".into()),
                ..a.clone()
            },
            SyncConfig {
                git_web_base: Some("https://web.test".into()),
                ..a.clone()
            },
            SyncConfig {
                provider: GitLab,
                ..a.clone()
            },
            SyncConfig {
                provider: GenericWebDav,
                ..a.clone()
            },
        ] {
            assert!(!is_same_sync_target(&a, &b));
        }
    }

    #[test]
    fn old_settings_and_password_credentials_remain_readable() {
        let old = SyncConfig::default();
        let mut json = serde_json::to_value(&old).unwrap();
        let fields = json.as_object_mut().unwrap();
        fields.remove("git_branch");
        fields.remove("git_web_base");
        assert_eq!(serde_json::from_value::<SyncConfig>(json).unwrap(), old);
        let json = serde_json::json!({"password_or_secret_key": "old"});
        let secret: SyncBackendSecret = serde_json::from_value(json.clone()).unwrap();
        assert!(secret == SyncBackendSecret::password("old"));
        assert_eq!(serde_json::to_value(&secret).unwrap(), json);
        let ssh: SyncBackendSecret = serde_json::from_value(
            serde_json::json!({"ssh_private_key_pem": "key", "ssh_passphrase":"phrase"}),
        )
        .unwrap();
        assert!(ssh.password_or_secret_key.is_empty());
        assert_eq!(ssh.ssh_private_key_pem.as_deref(), Some("key"));
        assert_eq!(ssh.ssh_passphrase.as_deref(), Some("phrase"));
        for kind in [GitHub, GitLab, Gitee, GenericGit] {
            assert!(kind.is_git() && !kind.is_s3() && !kind.is_webdav());
            let mut cfg = config(kind, "https://host/team/repo");
            cfg.username_or_access_key = "login".into();
            assert!(matches!(
                build_sync_client(&cfg, &secret, SyncHttpClient::default()),
                Ok(crate::sync::backend::SyncRemoteClient::Git(_))
            ));
        }
    }
}
