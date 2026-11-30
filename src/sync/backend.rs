use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

use bytes::Bytes;
use chrono::{NaiveDateTime, Utc};
use http::{HeaderName, HeaderValue, header};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};

use super::{
    crypto::{
        KdfParams, SyncSubkeys, open_snapshot_bundle, seal_snapshot_bundle, sign_manifest,
        verify_manifest,
    },
    http_client::{HttpFailure, NormalizedSyncTarget, SyncHttpClient},
    merge::merge_vault_payloads,
    model::{
        RemoteManifest, SCHEMA_VERSION, SyncBackendSecret, SyncConfig, SyncError, SyncProviderKind,
        SyncScopeConfig, SyncSnapshotBundle, SyncVaultPayload,
    },
    s3::S3Backend,
    webdav::WebDavBackend,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutCondition {
    Any,
    IfNoneMatchStar,
    IfMatch(String),
}

impl PutCondition {
    pub(super) fn header(&self) -> Result<Option<(HeaderName, HeaderValue)>, SyncError> {
        Ok(match self {
            Self::Any => None,
            Self::IfNoneMatchStar => Some((header::IF_NONE_MATCH, HeaderValue::from_static("*"))),
            Self::IfMatch(tag) => Some((
                header::IF_MATCH,
                HeaderValue::from_str(tag)
                    .map_err(|e| SyncError::Storage(format!("ETag 无法用于条件请求：{e}")))?,
            )),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteObjectMeta {
    pub rel_path: String,
    pub size: u64,
    pub etag: Option<String>,
}

pub enum SyncRemoteClient {
    WebDav(WebDavBackend),
    S3(S3Backend),
}

pub fn build_sync_client(
    config: &SyncConfig,
    secret: &SyncBackendSecret,
    http: SyncHttpClient,
) -> Result<SyncRemoteClient, SyncError> {
    let target = NormalizedSyncTarget::new(config)?;
    let user = &config.username_or_access_key;
    let password = &secret.password_or_secret_key;
    match config.provider {
        SyncProviderKind::JianguoyunWebDav if user.trim().is_empty() || password.is_empty() => {
            return Err(SyncError::AuthFailed(
                "请填写坚果云账号邮箱与第三方应用密码".into(),
            ));
        }
        SyncProviderKind::GenericWebDav if user.trim().is_empty() && !password.is_empty() => {
            return Err(SyncError::AuthFailed(
                "填写 WebDAV 访问密码时请一并填写用户名".into(),
            ));
        }
        provider if !provider.is_webdav() && (user.trim().is_empty() || password.is_empty()) => {
            return Err(SyncError::AuthFailed(
                "请填写对象存储 AccessKey ID 与 SecretAccessKey".into(),
            ));
        }
        _ => {}
    }
    Ok(if config.provider.is_webdav() {
        SyncRemoteClient::WebDav(WebDavBackend::new(target, http, user, password))
    } else {
        SyncRemoteClient::S3(S3Backend::new(target, http, user, password))
    })
}

impl SyncRemoteClient {
    pub async fn ensure_ready(&self) -> Result<(), SyncError> {
        match self {
            Self::WebDav(b) => b.ensure_ready().await,
            Self::S3(b) => b.ensure_ready().await,
        }
    }

    pub async fn get_object(
        &self,
        path: &str,
    ) -> Result<Option<(Bytes, Option<String>)>, SyncError> {
        match self {
            Self::WebDav(b) => b.get_object(path).await,
            Self::S3(b) => b.get_object(path).await,
        }
    }

    async fn try_put(
        &self,
        path: &str,
        body: Bytes,
        cond: &PutCondition,
    ) -> Result<Option<String>, HttpFailure> {
        match self {
            Self::WebDav(b) => b.try_put(path, body, cond).await,
            Self::S3(b) => b.try_put(path, body, cond).await,
        }
    }

    pub async fn put_object(
        &self,
        path: &str,
        body: Bytes,
        cond: PutCondition,
    ) -> Result<Option<String>, SyncError> {
        Ok(self.try_put(path, body, &cond).await?)
    }

    pub async fn list_objects(&self, prefix: &str) -> Result<Vec<RemoteObjectMeta>, SyncError> {
        match self {
            Self::WebDav(b) => b.list_objects(prefix).await,
            Self::S3(b) => b.list_objects(prefix).await,
        }
    }

    pub async fn delete_object(&self, path: &str) -> Result<(), SyncError> {
        match self {
            Self::WebDav(b) => b.delete_object(path).await,
            Self::S3(b) => b.delete_object(path).await,
        }
    }

    async fn put_manifest(
        &self,
        manifest: &RemoteManifest,
        condition: &PutCondition,
    ) -> Result<(), SyncError> {
        let body = Bytes::from(
            serde_json::to_vec(manifest)
                .map_err(|e| SyncError::Storage(format!("序列化同步清单失败：{e}")))?,
        );
        match self.try_put(MANIFEST, body.clone(), condition).await {
            Ok(_) => Ok(()),
            Err(HttpFailure::UnsupportedCondition(_)) if *condition != PutCondition::Any => {
                self.put_object(MANIFEST, body, PutCondition::Any).await?;
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }
}

const MANIFEST: &str = "manifest.json";
const SNAPSHOTS: &str = "snapshots/";
const RECENT_LIMIT: usize = 128;
const MAX_RETRIES: usize = 3;

#[derive(Debug, Clone)]
pub struct RemoteHeadState {
    pub manifest: RemoteManifest,
    pub manifest_etag: Option<String>,
    pub head_bundle: SyncSnapshotBundle,
    pub raw_head_bytes: Bytes,
}

#[derive(Debug)]
pub struct PublishedCommit {
    pub head: RemoteHeadState,
    /// The commit is confirmed even when subsequent retention cleanup fails.
    pub prune_error: Option<SyncError>,
}

pub async fn fetch_unverified_manifest(
    backend: &SyncRemoteClient,
) -> Result<Option<(RemoteManifest, Option<String>)>, SyncError> {
    let Some((bytes, etag)) = backend.get_object(MANIFEST).await? else {
        return Ok(None);
    };
    let manifest: RemoteManifest =
        serde_json::from_slice(&bytes).map_err(|_| SyncError::ManifestTampered)?;
    Ok(Some((manifest, etag)))
}

pub async fn fetch_verified_manifest(
    backend: &SyncRemoteClient,
    keys: &SyncSubkeys,
    expected: Option<&str>,
) -> Result<Option<(RemoteManifest, Option<String>)>, SyncError> {
    let Some((manifest, etag)) = fetch_unverified_manifest(backend).await? else {
        return Ok(None);
    };
    if let Some(local) = expected
        && manifest.vault_id != local
    {
        return Err(SyncError::VaultMismatch {
            local_vault_id: local.into(),
            remote_vault_id: manifest.vault_id,
        });
    }
    verify_manifest(&manifest, keys)?;
    Ok(Some((manifest, etag)))
}

async fn object_bytes(backend: &SyncRemoteClient, path: &str) -> Result<Bytes, SyncError> {
    backend
        .get_object(path)
        .await?
        .map(|(bytes, _)| bytes)
        .ok_or_else(|| SyncError::NotFound(format!("快照 {path}")))
}

pub async fn open_verified_head(
    backend: &SyncRemoteClient,
    keys: &SyncSubkeys,
    manifest: RemoteManifest,
    manifest_etag: Option<String>,
) -> Result<RemoteHeadState, SyncError> {
    let raw_head_bytes = object_bytes(backend, &manifest.head_snapshot_key).await?;
    if !hex::encode(Sha256::digest(&raw_head_bytes)).eq_ignore_ascii_case(&manifest.head_sha256_hex)
    {
        return Err(SyncError::CorruptedSnapshot(
            "快照 SHA-256 与已签名的清单不一致".into(),
        ));
    }
    let head_bundle = open_snapshot_bundle(
        &raw_head_bytes,
        keys,
        &manifest.vault_id,
        Some(&manifest.head_commit_id),
    )?;
    Ok(RemoteHeadState {
        manifest,
        manifest_etag,
        head_bundle,
        raw_head_bytes,
    })
}

pub async fn fetch_remote_head(
    backend: &SyncRemoteClient,
    subkeys: &SyncSubkeys,
    expected_vault_id: Option<&str>,
) -> Result<Option<RemoteHeadState>, SyncError> {
    let Some((manifest, etag)) =
        fetch_verified_manifest(backend, subkeys, expected_vault_id).await?
    else {
        return Ok(None);
    };
    Ok(Some(
        open_verified_head(backend, subkeys, manifest, etag).await?,
    ))
}

struct Snapshot {
    path: String,
    bundle: SyncSnapshotBundle,
    bytes: Bytes,
}

impl Snapshot {
    fn seal(keys: &SyncSubkeys, mut bundle: SyncSnapshotBundle) -> Result<Self, SyncError> {
        let now = Utc::now();
        let mut random = [0; 16];
        OsRng.fill_bytes(&mut random);
        bundle.commit_id = hex::encode(random);
        bundle.created_at_ms = now.timestamp_millis();
        let path = format!(
            "{SNAPSHOTS}{}-r{:06}-{}.mica.enc",
            now.format("%Y%m%dT%H%M%SZ"),
            bundle.revision,
            &bundle.commit_id
        );
        let bytes = Bytes::from(seal_snapshot_bundle(&bundle, keys)?);
        Ok(Self {
            path,
            bundle,
            bytes,
        })
    }

    async fn upload(&self, backend: &SyncRemoteClient) -> Result<(), SyncError> {
        backend
            .put_object(&self.path, self.bytes.clone(), PutCondition::Any)
            .await?;
        Ok(())
    }

    async fn read(
        backend: &SyncRemoteClient,
        keys: &SyncSubkeys,
        vault: &str,
        path: &str,
    ) -> Result<Self, SyncError> {
        let bytes = object_bytes(backend, path).await?;
        let bundle = open_snapshot_bundle(&bytes, keys, vault, None)?;
        Ok(Self {
            path: path.into(),
            bundle,
            bytes,
        })
    }
}

fn snapshot_name(path: &str) -> Option<(i64, u64, &str)> {
    let (date, rest) = path
        .strip_prefix(SNAPSHOTS)?
        .strip_suffix(".mica.enc")?
        .split_once("-r")?;
    let (revision, short) = rest.split_once('-')?;
    if !(8..=32).contains(&short.len()) || !short.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((
        NaiveDateTime::parse_from_str(date, "%Y%m%dT%H%M%SZ")
            .ok()?
            .and_utc()
            .timestamp_millis(),
        revision.parse().ok()?,
        short,
    ))
}

fn is_snapshot(path: &str) -> bool {
    path.strip_prefix(SNAPSHOTS)
        .is_some_and(|s| !s.contains('/') && s.ends_with(".mica.enc"))
}

struct CommitNode {
    path: String,
    parents: Vec<String>,
    revision: u64,
}

/// Keep identities and edges, not a decrypted copy of the whole remote history.
#[derive(Default)]
struct CommitGraph {
    nodes: BTreeMap<String, CommitNode>,
    paths: HashMap<String, String>,
    foreign_or_corrupted: HashSet<String>,
}

impl CommitGraph {
    fn insert(&mut self, path: &str, bundle: &SyncSnapshotBundle) {
        self.paths.insert(path.into(), bundle.commit_id.clone());
        self.nodes.insert(
            bundle.commit_id.clone(),
            CommitNode {
                path: path.into(),
                parents: bundle.parent_commit_ids.clone(),
                revision: bundle.revision,
            },
        );
    }

    fn ancestors(&self, seeds: &[String]) -> HashSet<String> {
        let mut pending = seeds.to_vec();
        let mut known = HashSet::new();
        while let Some(id) = pending.pop() {
            if known.insert(id.clone())
                && let Some(node) = self.nodes.get(&id)
            {
                pending.extend_from_slice(&node.parents);
            }
        }
        known
    }

    fn unmerged_paths<'a>(
        &self,
        files: &'a [RemoteObjectMeta],
        known: &HashSet<String>,
    ) -> Vec<&'a str> {
        let mut shorts = HashSet::new();
        let mut ambiguous = HashSet::new();
        for f in files {
            if let Some((_, _, short)) = snapshot_name(&f.rel_path)
                && !shorts.insert(short)
            {
                ambiguous.insert(short);
            }
        }
        files
            .iter()
            .map(|f| f.rel_path.as_str())
            .filter(|path| {
                if self.foreign_or_corrupted.contains(*path) {
                    return false;
                }
                if let Some(id) = self.paths.get(*path) {
                    return !known.contains(id);
                }
                match snapshot_name(path) {
                    Some((_, _, short)) => {
                        ambiguous.contains(short) || !known.iter().any(|id| id.starts_with(short))
                    }
                    None => is_snapshot(path),
                }
            })
            .collect()
    }

    async fn index<'a>(
        &mut self,
        backend: &SyncRemoteClient,
        keys: &SyncSubkeys,
        vault: &str,
        paths: impl Iterator<Item = &'a str>,
    ) -> Result<Option<Snapshot>, SyncError> {
        let mut last = None;
        for path in paths {
            if !self.paths.contains_key(path) && !self.foreign_or_corrupted.contains(path) {
                match Snapshot::read(backend, keys, vault, path).await {
                    Ok(snapshot) => {
                        self.insert(&snapshot.path, &snapshot.bundle);
                        last = Some(snapshot);
                    }
                    // Snapshots sealed under a rotated key, a replaced vault, or an aborted
                    // upload cannot authenticate under `(vault, keys)` and are not sibling commits.
                    Err(SyncError::CorruptedSnapshot(reason)) => {
                        tracing::warn!(
                            path,
                            error = %reason,
                            "跳过无法用当前金库密钥验签的远端快照文件"
                        );
                        self.foreign_or_corrupted.insert(path.into());
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        Ok(last)
    }

    fn remember_branch(
        &self,
        recent: &mut Vec<String>,
        merged: &mut HashSet<String>,
        ancestors: HashSet<String>,
    ) {
        let mut new: Vec<_> = ancestors
            .into_iter()
            .filter(|id| merged.insert(id.clone()))
            .collect();
        new.sort_unstable_by(|a, b| {
            let revision = |id: &String| self.nodes.get(id).map(|n| n.revision);
            (revision(a), a).cmp(&(revision(b), b))
        });
        recent.extend(new);
    }
}

fn remember(recent: &mut Vec<String>, id: &str) {
    recent.retain(|old| old != id);
    recent.push(id.to_owned());
}

fn next_revision(revision: u64) -> Result<u64, SyncError> {
    revision
        .checked_add(1)
        .ok_or_else(|| SyncError::ResourceLimitExceeded("快照修订号已达上限".into()))
}

// An old retained ancestor can be outside recent_commits. Follow authenticated edges before
// choosing branch tips or a three-way base, so old snapshots cannot resurrect deleted records.
#[allow(clippy::too_many_arguments)]
async fn merge_branches(
    backend: &SyncRemoteClient,
    keys: &SyncSubkeys,
    graph: &mut CommitGraph,
    recent: &mut Vec<String>,
    mut current: Snapshot,
    files: &[RemoteObjectMeta],
    base: Option<&RemoteHeadState>,
    latest: Option<&RemoteHeadState>,
) -> Result<Snapshot, SyncError> {
    let vault = current.bundle.vault_id.clone();
    let mut merged = graph.ancestors(recent);
    let paths = graph.unmerged_paths(files, &merged);
    if paths.is_empty() && latest.is_none_or(|h| merged.contains(&h.manifest.head_commit_id)) {
        return Ok(current);
    }
    let mut cached = graph
        .index(backend, keys, &vault, paths.iter().copied())
        .await?;
    // Same-base siblings need only their own bytes. For an older fork, trace the
    // retained history to distinguish an evicted ancestor from an independent branch.
    if let Some(h) = base {
        let unknown = paths
            .iter()
            .filter_map(|path| graph.paths.get(*path))
            .chain(latest.map(|s| &s.manifest.head_commit_id));
        if unknown.filter(|id| !merged.contains(*id)).any(|id| {
            !graph
                .ancestors(std::slice::from_ref(id))
                .contains(&h.manifest.head_commit_id)
        }) {
            graph
                .index(
                    backend,
                    keys,
                    &vault,
                    files
                        .iter()
                        .map(|f| f.rel_path.as_str())
                        .filter(|p| is_snapshot(p)),
                )
                .await?;
        }
    }
    merged = graph.ancestors(recent);
    let parents: HashSet<_> = graph
        .nodes
        .values()
        .flat_map(|node| &node.parents)
        .collect();
    let tips: Vec<_> = graph
        .nodes
        .keys()
        .filter(|id| !merged.contains(*id) && !parents.contains(*id))
        .cloned()
        .collect();
    let mut direct_parents = vec![current.bundle.commit_id.clone()];
    let mut max_revision = current.bundle.revision;
    for id in &tips {
        let node = &graph.nodes[id];
        let sibling = match cached.take_if(|s| s.bundle.commit_id == *id) {
            Some(s) => s,
            None => Snapshot::read(backend, keys, &vault, &node.path).await?,
        };
        let ancestors = graph.ancestors(std::slice::from_ref(id));
        // A writer may already have published a descendant of our entire candidate.
        if tips.len() == 1 && ancestors.contains(&current.bundle.commit_id) {
            graph.remember_branch(recent, &mut merged, ancestors);
            remember(recent, id);
            return Ok(sibling);
        }
        let common = ancestors
            .intersection(&merged)
            .filter_map(|id| graph.nodes.get(id).map(|n| (n.revision, id, n)))
            .max_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        let loaded;
        let base_payload = match common {
            Some((_, id, _)) if base.is_some_and(|h| h.head_bundle.commit_id == *id) => {
                base.map(|h| &h.head_bundle.payload)
            }
            Some((_, _, n)) => {
                loaded = Snapshot::read(backend, keys, &vault, &n.path).await?;
                Some(&loaded.bundle.payload)
            }
            None => None,
        };
        current.bundle.payload = merge_vault_payloads(
            base_payload,
            &current.bundle.payload,
            &sibling.bundle.payload,
            &SyncScopeConfig::default(),
            false,
            Utc::now().timestamp_millis(),
        )
        .remote_next;
        max_revision = max_revision.max(sibling.bundle.revision);
        graph.remember_branch(recent, &mut merged, ancestors);
        direct_parents.push(id.clone());
    }
    if tips.is_empty() {
        return Ok(current);
    }
    for id in &direct_parents {
        remember(recent, id);
    }
    direct_parents.sort_unstable();
    current.bundle.parent_commit_ids = direct_parents;
    current.bundle.revision = next_revision(max_revision)?;
    let snapshot = Snapshot::seal(keys, current.bundle)?;
    snapshot.upload(backend).await?;
    graph.insert(&snapshot.path, &snapshot.bundle);
    remember(recent, &snapshot.bundle.commit_id);
    Ok(snapshot)
}

/// `payload` is Stage 2's remote_next against `base`. For a new vault pass its freshly derived KDF.
pub async fn publish_merged_snapshot(
    backend: &SyncRemoteClient,
    subkeys: &SyncSubkeys,
    config: &SyncConfig,
    vault_id: &str,
    kdf: &KdfParams,
    base: Option<&RemoteHeadState>,
    payload: SyncVaultPayload,
) -> Result<PublishedCommit, SyncError> {
    let kdf = base.map_or(kdf, |head| &head.manifest.kdf);
    publish_with_kdf(backend, subkeys, config, vault_id, kdf, base, payload).await
}

/// Rotation supplies a new KDF while retaining the verified parent, its revision and its ETag.
pub(super) async fn publish_with_kdf(
    backend: &SyncRemoteClient,
    subkeys: &SyncSubkeys,
    config: &SyncConfig,
    vault_id: &str,
    kdf: &KdfParams,
    base: Option<&RemoteHeadState>,
    payload: SyncVaultPayload,
) -> Result<PublishedCommit, SyncError> {
    let mut graph = CommitGraph::default();
    let mut recent = Vec::new();
    let mut parents = Vec::new();
    let mut revision = 0;
    let mut condition = PutCondition::IfNoneMatchStar;
    let match_etag = |tag: Option<&String>| {
        tag.filter(|s| !s.starts_with("W/"))
            .cloned()
            .map_or(PutCondition::Any, PutCondition::IfMatch)
    };
    if let Some(h) = base {
        if vault_id != h.manifest.vault_id {
            return Err(SyncError::VaultMismatch {
                local_vault_id: vault_id.into(),
                remote_vault_id: h.manifest.vault_id.clone(),
            });
        }
        graph.insert(&h.manifest.head_snapshot_key, &h.head_bundle);
        recent.clone_from(&h.manifest.recent_commits);
        remember(&mut recent, &h.manifest.head_commit_id);
        parents.push(h.manifest.head_commit_id.clone());
        revision = h.manifest.head_revision;
        condition = match_etag(h.manifest_etag.as_ref());
    }
    let mut current = Snapshot::seal(
        subkeys,
        SyncSnapshotBundle {
            schema_version: SCHEMA_VERSION,
            vault_id: vault_id.into(),
            commit_id: String::new(),
            revision: next_revision(revision)?,
            parent_commit_ids: parents,
            created_at_ms: 0,
            device_id: config.device_id.clone(),
            device_name: config.device_name.clone(),
            payload,
        },
    )?;
    // A candidate sealed with a fresh key cannot be reconciled by a later old-key writer.
    // Remove only our own candidate when no manifest write could have committed it.
    let mut unpublished = base
        .is_none_or(|h| &h.manifest.kdf != kdf)
        .then(|| current.path.clone());
    let result = async {
        current.upload(backend).await?;
        graph.insert(&current.path, &current.bundle);
        remember(&mut recent, &current.bundle.commit_id);
        let mut files = backend.list_objects(SNAPSHOTS).await?;
        let mut latest: Option<RemoteHeadState> = None;
        for attempt in 0..=MAX_RETRIES {
            current = merge_branches(
                backend,
                subkeys,
                &mut graph,
                &mut recent,
                current,
                &files,
                base,
                latest.as_ref(),
            )
            .await?;
            if let Some(h) = &latest {
                // Incorporate the observed head's history only after incorporating its payload.
                let mut history = h.manifest.recent_commits.clone();
                for id in &recent {
                    remember(&mut history, id);
                }
                recent = history;
            }
            remember(&mut recent, &current.bundle.commit_id);
            let mut manifest = RemoteManifest {
                schema_version: SCHEMA_VERSION,
                vault_id: vault_id.into(),
                kdf: kdf.clone(),
                key_verifier_b64: String::new(),
                head_revision: current.bundle.revision,
                head_commit_id: current.bundle.commit_id.clone(),
                head_snapshot_key: current.path.clone(),
                head_sha256_hex: hex::encode(Sha256::digest(&current.bytes)),
                recent_commits: recent[recent.len().saturating_sub(RECENT_LIMIT)..].to_vec(),
                mac_b64: String::new(),
            };
            sign_manifest(&mut manifest, subkeys)?;
            let mut readback = None;
            let written = match backend.put_manifest(&manifest, &condition).await {
                Ok(()) => {
                    unpublished = None;
                    true
                }
                Err(
                    e @ (SyncError::PreconditionFailed
                    | SyncError::AuthFailed(_)
                    | SyncError::NotFound(_)),
                ) if unpublished.is_some() => return Err(e),
                // A lost response may follow a successful write. Keep the candidate and
                // check its signed commit ID before reporting the outcome of the transition.
                Err(e) if unpublished.take().is_some() => {
                    match fetch_verified_manifest(backend, subkeys, Some(vault_id)).await {
                        Ok(Some(pair)) if pair.0.head_commit_id == current.bundle.commit_id => {
                            readback = Some(pair);
                            true
                        }
                        _ => return Err(e),
                    }
                }
                Err(SyncError::PreconditionFailed) if attempt < MAX_RETRIES => false,
                Err(e) => return Err(e),
            };
            let (observed, etag) = match readback {
                Some(pair) => pair,
                None => fetch_verified_manifest(backend, subkeys, Some(vault_id))
                    .await?
                    .ok_or(SyncError::PreconditionFailed)?,
            };
            files = backend.list_objects(SNAPSHOTS).await?;
            let known = graph.ancestors(&recent);
            if written
                && observed.head_commit_id == current.bundle.commit_id
                && graph.unmerged_paths(&files, &known).is_empty()
            {
                let prune_error = prune_snapshots(
                    backend,
                    subkeys,
                    &observed,
                    &files,
                    &known,
                    config.snapshot_retention,
                )
                .await
                .err();
                return Ok(PublishedCommit {
                    head: RemoteHeadState {
                        manifest: observed,
                        manifest_etag: etag,
                        head_bundle: current.bundle,
                        raw_head_bytes: current.bytes,
                    },
                    prune_error,
                });
            }
            condition = match_etag(etag.as_ref());
            let refreshed = open_verified_head(backend, subkeys, observed, etag).await?;
            graph.insert(
                &refreshed.manifest.head_snapshot_key,
                &refreshed.head_bundle,
            );
            if refreshed.head_bundle.commit_id != current.bundle.commit_id {
                let mut covered = graph.ancestors(&refreshed.manifest.recent_commits);
                // Both writers can merge the same two proposals before either writes the manifest.
                // A verified winner with the identical parents and payload already contains both edits.
                let same_merge = current.bundle.parent_commit_ids.len() > 1
                    && current.bundle.parent_commit_ids == refreshed.head_bundle.parent_commit_ids
                    && current.bundle.payload == refreshed.head_bundle.payload;
                if same_merge {
                    covered.insert(current.bundle.commit_id.clone());
                }
                if covered.contains(&current.bundle.commit_id)
                    && graph.unmerged_paths(&files, &covered).is_empty()
                {
                    // Leave pruning to the writer of the observed head. An equivalent, unreferenced
                    // merge remains available until a later commit explicitly includes it as a parent.
                    return Ok(PublishedCommit {
                        head: refreshed,
                        prune_error: None,
                    });
                }
            }
            if attempt == MAX_RETRIES {
                return Err(SyncError::PreconditionFailed);
            }
            latest = Some(refreshed);
        }
        unreachable!("the final attempt returns a result")
    }
    .await;
    if let (Err(error), Some(path)) = (&result, unpublished)
        && let Err(cleanup) = backend.delete_object(&path).await
    {
        return Err(SyncError::Storage(format!(
            "{error}；清理未提交的快照 {path} 失败：{cleanup}"
        )));
    }
    result
}

async fn prune_snapshots(
    backend: &SyncRemoteClient,
    keys: &SyncSubkeys,
    manifest: &RemoteManifest,
    files: &[RemoteObjectMeta],
    known: &HashSet<String>,
    retention: usize,
) -> Result<(), SyncError> {
    let mut history: Vec<_> = files
        .iter()
        .filter_map(|f| {
            let (time, revision, short) = snapshot_name(&f.rel_path)?;
            (f.rel_path != manifest.head_snapshot_key
                && known.iter().any(|id| id.starts_with(short)))
            .then_some((time, revision, short, &f.rel_path))
        })
        .collect();
    history.sort_unstable_by(|a, b| b.cmp(a));
    for (_, _, cid, path) in history.into_iter().skip(retention.max(5) - 1) {
        if cid.len() < 32 {
            let Some((bytes, _)) = backend.get_object(path).await? else {
                continue;
            };
            let bundle = open_snapshot_bundle(&bytes, keys, &manifest.vault_id, None)?;
            if !known.contains(&bundle.commit_id) {
                continue;
            }
        } else if !known.contains(cid) {
            continue;
        }
        backend.delete_object(path).await?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotLocation {
    Remote(String),
    Local(PathBuf),
}

#[derive(Debug, Clone)]
pub struct AvailableSnapshot {
    pub location: SnapshotLocation,
    pub created_at_ms: Option<i64>,
    pub revision: Option<u64>,
    pub size: u64,
}

pub struct SnapshotHistory<'a> {
    pub snapshots: Vec<AvailableSnapshot>,
    backend: &'a SyncRemoteClient,
    keys: &'a SyncSubkeys,
    vault_id: &'a str,
}

impl SnapshotHistory<'_> {
    pub async fn open(&self, item: &AvailableSnapshot) -> Result<SyncSnapshotBundle, SyncError> {
        item.location
            .open(Some(self.backend), self.keys, self.vault_id)
            .await
    }
}

impl SnapshotLocation {
    pub(super) async fn open(
        &self,
        backend: Option<&SyncRemoteClient>,
        keys: &SyncSubkeys,
        vault_id: &str,
    ) -> Result<SyncSnapshotBundle, SyncError> {
        let bytes = match self {
            Self::Remote(path) => {
                let backend =
                    backend.ok_or_else(|| SyncError::Network("此设备未开启云同步".into()))?;
                object_bytes(backend, path).await?
            }
            Self::Local(path) => Bytes::from(tokio::fs::read(path).await.map_err(backup_error)?),
        };
        open_snapshot_bundle(&bytes, keys, vault_id, None)
    }
}

fn backup_error(e: std::io::Error) -> SyncError {
    SyncError::Storage(format!("读取本机同步备份失败：{e}"))
}

pub async fn list_available_snapshots<'a>(
    backend: &'a SyncRemoteClient,
    local_backups_dir: &Path,
    subkeys: &'a SyncSubkeys,
    vault_id: &'a str,
) -> Result<SnapshotHistory<'a>, SyncError> {
    let mut snapshots: Vec<_> = backend
        .list_objects(SNAPSHOTS)
        .await?
        .into_iter()
        .filter(|f| is_snapshot(&f.rel_path))
        .map(|f| {
            let name = snapshot_name(&f.rel_path);
            AvailableSnapshot {
                created_at_ms: name.map(|v| v.0),
                revision: name.map(|v| v.1),
                size: f.size,
                location: SnapshotLocation::Remote(f.rel_path),
            }
        })
        .collect();
    snapshots.extend(list_local_snapshots(local_backups_dir).await?);
    snapshots.sort_by_key(|s| std::cmp::Reverse((s.created_at_ms, s.revision)));
    Ok(SnapshotHistory {
        snapshots,
        backend,
        keys: subkeys,
        vault_id,
    })
}

pub(super) async fn list_local_snapshots(
    local_backups_dir: &Path,
) -> Result<Vec<AvailableSnapshot>, SyncError> {
    let mut snapshots = Vec::new();
    match tokio::fs::read_dir(local_backups_dir).await {
        Ok(mut entries) => {
            while let Some(entry) = entries.next_entry().await.map_err(backup_error)? {
                if !entry.file_name().to_string_lossy().ends_with(".mica.enc")
                    || !entry.file_type().await.map_err(backup_error)?.is_file()
                {
                    continue;
                }
                let metadata = entry.metadata().await.map_err(backup_error)?;
                let modified =
                    chrono::DateTime::<Utc>::from(metadata.modified().map_err(backup_error)?);
                let name = entry.file_name();
                let created = name.to_str().and_then(|n| {
                    n.strip_suffix(".mica.enc")?
                        .rsplit('-')
                        .nth(1)?
                        .parse()
                        .ok()
                });
                snapshots.push(AvailableSnapshot {
                    created_at_ms: Some(created.unwrap_or(modified.timestamp_millis())),
                    revision: None,
                    size: metadata.len(),
                    location: SnapshotLocation::Local(entry.path()),
                });
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(backup_error(e)),
    }
    Ok(snapshots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{
        crypto::{MasterSyncKey, fast_for_tests},
        http_client::test_http::Server,
        model::{HostRecord, SyncedNodeKind, SyncedRecord},
        webdav::tests::{Dav, config, password},
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    use tokio::sync::Notify;

    #[test]
    fn client_checks_credentials_for_the_selected_provider() {
        use SyncProviderKind::*;
        for (provider, user, secret, valid) in [
            (JianguoyunWebDav, "  ", "pass", false),
            (JianguoyunWebDav, "user", "", false),
            (GenericWebDav, "", "pass", false),
            (GenericWebDav, "", "", true),
            (GenericWebDav, "user", "", true),
            (GenericS3, "  ", "secret", false),
            (GenericS3, "key", "", false),
            (GenericS3, "key", "secret", true),
        ] {
            let cfg = SyncConfig {
                provider,
                endpoint: "https://example.com".into(),
                bucket: "bucket".into(),
                username_or_access_key: user.into(),
                ..Default::default()
            };
            let secret = SyncBackendSecret {
                password_or_secret_key: secret.into(),
            };
            let client = build_sync_client(&cfg, &secret, SyncHttpClient::default());
            if valid {
                assert!(client.is_ok(), "{provider:?}");
            } else {
                assert!(
                    matches!(client, Err(SyncError::AuthFailed(_))),
                    "{provider:?}"
                );
            }
        }
    }

    fn keys() -> SyncSubkeys {
        SyncSubkeys::derive(&MasterSyncKey::from_hex(&"11".repeat(32)).unwrap(), "vault")
    }

    fn host(payload: &mut SyncVaultPayload, id: &str) {
        let value = HostRecord {
            parent_id: None,
            name: id.into(),
            kind: SyncedNodeKind::Host(Box::new(Default::default())),
            secrets: Default::default(),
        };
        payload.hosts.insert(
            id.into(),
            SyncedRecord {
                id: id.into(),
                updated_at_ms: 5,
                updated_by: id.into(),
                value,
            },
        );
    }

    async fn concurrent(tcp: bool, honor_conditions: bool) {
        let state = Arc::new(Mutex::new(Dav {
            honor_conditions,
            ..Default::default()
        }));
        let arm = Arc::new(AtomicBool::new(false));
        let arrived = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let server = {
            let (state, arm, arrived, resume) =
                (state.clone(), arm.clone(), arrived.clone(), resume.clone());
            Server::start(tcp, move |request| {
                let (state, arrived, resume) = (state.clone(), arrived.clone(), resume.clone());
                let pause = request.method() == http::Method::PUT
                    && request.uri().path().ends_with("/manifest.json")
                    && arm.swap(false, Ordering::SeqCst);
                async move {
                    if pause {
                        arrived.notify_one();
                        resume.notified().await;
                    }
                    state.lock().unwrap().respond(request)
                }
            })
            .await
        };
        let cfg = config(&server.endpoint);
        let a = build_sync_client(&cfg, &password(), server.http.clone()).unwrap();
        let b = build_sync_client(&cfg, &password(), server.http.clone()).unwrap();
        let keys = keys();
        let kdf = fast_for_tests();
        assert!(
            fetch_remote_head(&a, &keys, Some("vault"))
                .await
                .unwrap()
                .is_none()
        );
        let r1 = publish_merged_snapshot(&a, &keys, &cfg, "vault", &kdf, None, Default::default())
            .await
            .unwrap()
            .head;
        assert!(matches!(
            fetch_remote_head(&b, &keys, Some("other")).await,
            Err(SyncError::VaultMismatch { .. })
        ));
        let mut pa = r1.head_bundle.payload.clone();
        host(&mut pa, "A");
        let mut pb = r1.head_bundle.payload.clone();
        host(&mut pb, "B");
        arm.store(true, Ordering::SeqCst);
        let cfg_b = SyncConfig {
            device_id: "device-B".into(),
            ..cfg.clone()
        };
        let (a_result, b_result) =
            tokio::time::timeout(std::time::Duration::from_secs(15), async {
                tokio::join!(
                    publish_merged_snapshot(&a, &keys, &cfg, "vault", &kdf, Some(&r1), pa),
                    async {
                        arrived.notified().await;
                        let result = publish_merged_snapshot(
                            &b,
                            &keys,
                            &cfg_b,
                            "vault",
                            &kdf,
                            Some(&r1),
                            pb,
                        )
                        .await;
                        resume.notify_one();
                        result
                    }
                )
            })
            .await
            .unwrap();
        for result in [a_result, b_result] {
            let committed = result.unwrap();
            assert!(committed.prune_error.is_none());
            assert_eq!(
                committed
                    .head
                    .head_bundle
                    .payload
                    .hosts
                    .keys()
                    .collect::<Vec<_>>(),
                ["A", "B"]
            );
        }
        let head = fetch_remote_head(&a, &keys, Some("vault"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            head.head_bundle.payload.hosts.keys().collect::<Vec<_>>(),
            ["A", "B"]
        );
        assert_eq!(head.head_bundle.parent_commit_ids.len(), 2);
        for id in &head.head_bundle.parent_commit_ids {
            assert!(head.manifest.recent_commits.contains(id));
        }
        let mut state = state.lock().unwrap();
        let writes: Vec<_> = state
            .requests
            .iter()
            .filter(|(m, p, _)| m == "PUT" && p.ends_with("/manifest.json"))
            .collect();
        assert_eq!(writes[0].2.as_deref(), Some("*"));
        assert!(writes.iter().skip(1).any(|w| w.2 == r1.manifest_etag));
        let (_, head_bytes) = state
            .files
            .iter_mut()
            .find(|(k, _)| k.ends_with(&head.manifest.head_snapshot_key))
            .unwrap();
        *head_bytes = Bytes::from_static(b"tampered");
        drop(state);
        assert!(matches!(
            fetch_remote_head(&a, &keys, None).await,
            Err(SyncError::CorruptedSnapshot(_))
        ));
    }

    #[tokio::test]
    async fn ignored_if_match_loopback_converges_after_stale_last_writer() {
        concurrent(true, false).await;
    }
    #[tokio::test]
    async fn ignored_if_match_in_memory_converges_after_stale_last_writer() {
        concurrent(false, false).await;
    }
    #[tokio::test]
    async fn a_real_412_reloads_the_signed_winning_head() {
        concurrent(false, true).await;
    }

    #[tokio::test]
    async fn simultaneous_scans_and_blind_writes_converge_without_chasing_equivalent_merges() {
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::Barrier;
        let dav = Arc::new(Mutex::new(Dav::default()));
        let armed = Arc::new(AtomicBool::new(false));
        let enabled = armed.clone();
        let scans = AtomicUsize::new(0);
        let writes = AtomicUsize::new(0);
        let barrier = Arc::new(Barrier::new(2));
        let server = Server::start(false, move |r| {
            let armed = enabled.load(Ordering::SeqCst);
            let scan = armed
                && r.method().as_str() == "PROPFIND"
                && scans.fetch_add(1, Ordering::SeqCst) < 2;
            let write = armed
                && r.method() == http::Method::PUT
                && r.uri().path().ends_with("/manifest.json")
                && writes.fetch_add(1, Ordering::SeqCst) < 2;
            let (barrier, dav) = (barrier.clone(), dav.clone());
            async move {
                if scan {
                    barrier.wait().await;
                }
                let response = dav.lock().unwrap().respond(r);
                if scan || write {
                    barrier.wait().await;
                }
                response
            }
        })
        .await;
        let cfg = config(&server.endpoint);
        let a = build_sync_client(&cfg, &password(), server.http.clone()).unwrap();
        let b = build_sync_client(&cfg, &password(), server.http.clone()).unwrap();
        let keys = keys();
        let kdf = fast_for_tests();
        let r1 = publish_merged_snapshot(&a, &keys, &cfg, "vault", &kdf, None, Default::default())
            .await
            .unwrap()
            .head;
        let mut pa = SyncVaultPayload::default();
        let mut pb = SyncVaultPayload::default();
        host(&mut pa, "A");
        host(&mut pb, "B");
        armed.store(true, Ordering::SeqCst);
        let (pa, pb) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(
                publish_merged_snapshot(&a, &keys, &cfg, "vault", &kdf, Some(&r1), pa),
                publish_merged_snapshot(&b, &keys, &cfg, "vault", &kdf, Some(&r1), pb)
            )
        })
        .await
        .unwrap();
        for h in [
            pa.unwrap().head,
            pb.unwrap().head,
            fetch_remote_head(&a, &keys, None).await.unwrap().unwrap(),
        ] {
            assert_eq!(
                h.head_bundle.payload.hosts.keys().collect::<Vec<_>>(),
                ["A", "B"]
            );
        }
    }

    async fn dav(state: Arc<Mutex<Dav>>, tcp: bool) -> (Server, SyncRemoteClient, SyncConfig) {
        let server = Server::start(tcp, move |r| {
            std::future::ready(state.lock().unwrap().respond(r))
        })
        .await;
        let cfg = config(&server.endpoint);
        let backend = build_sync_client(&cfg, &password(), server.http.clone()).unwrap();
        (server, backend, cfg)
    }

    #[tokio::test]
    async fn conditional_fallback_only_for_explicitly_unsupported_headers_and_bounded_conflicts() {
        let keys = keys();
        let kdf = fast_for_tests();
        for (status, text, success) in [
            (400, "If-None-Match is not supported", true),
            (501, "", true),
            (400, "invalid payload", false),
            (403, "access denied", false),
            (429, "slow", false),
        ] {
            let state = Arc::new(Mutex::new(Dav {
                reject_condition: Some((status, text)),
                ..Default::default()
            }));
            let (_server, b, cfg) = dav(state.clone(), false).await;
            let result =
                publish_merged_snapshot(&b, &keys, &cfg, "vault", &kdf, None, Default::default())
                    .await;
            assert_eq!(result.is_ok(), success, "{result:?}");
            let st = state.lock().unwrap();
            let writes: Vec<_> = st
                .requests
                .iter()
                .filter(|(m, p, _)| m == "PUT" && p.ends_with("/manifest.json"))
                .map(|r| r.2.as_deref())
                .collect();
            if success {
                assert_eq!(writes, [Some("*"), None]);
            } else {
                assert_eq!(writes, [Some("*")]);
            }
        }
        let state = Arc::new(Mutex::new(Dav::default()));
        let (_server, b, cfg) = dav(state.clone(), false).await;
        let r1 = publish_merged_snapshot(&b, &keys, &cfg, "vault", &kdf, None, Default::default())
            .await
            .unwrap()
            .head;
        state.lock().unwrap().reject_condition = Some((412, "precondition failed"));
        let result = publish_merged_snapshot(
            &b,
            &keys,
            &cfg,
            "vault",
            &kdf,
            Some(&r1),
            Default::default(),
        )
        .await;
        assert_eq!(result.unwrap_err(), SyncError::PreconditionFailed);
        assert_eq!(
            state
                .lock()
                .unwrap()
                .requests
                .iter()
                .filter(|(m, p, _)| m == "PUT" && p.ends_with("/manifest.json"))
                .count(),
            1 + 1 + MAX_RETRIES
        );
        assert_eq!(
            fetch_remote_head(&b, &keys, None)
                .await
                .unwrap()
                .unwrap()
                .manifest
                .head_commit_id,
            r1.manifest.head_commit_id
        );
    }

    async fn retention_and_history(tcp: bool) {
        let state = Arc::new(Mutex::new(Dav::default()));
        let (_server, b, mut cfg) = dav(state.clone(), tcp).await;
        let keys = keys();
        let kdf = fast_for_tests();
        cfg.snapshot_retention = 1;
        let mut head = None;
        let mut paths = Vec::new();
        for _ in 0..8 {
            let published = publish_merged_snapshot(
                &b,
                &keys,
                &cfg,
                "vault",
                &kdf,
                head.as_ref(),
                Default::default(),
            )
            .await
            .unwrap();
            assert!(published.prune_error.is_none());
            paths.push(published.head.manifest.head_snapshot_key.clone());
            head = Some(published.head);
        }
        let head = head.unwrap();
        let mut files = b.list_objects(SNAPSHOTS).await.unwrap();
        assert_eq!(files.len(), 5);
        for path in &paths[3..] {
            assert!(files.iter().any(|f| &f.rel_path == path));
        }

        // An old head (clock skew) and an old, unpublished branch are both pinned.
        let mut manifest = head.manifest.clone();
        let moved = format!(
            "{SNAPSHOTS}20000101T000000Z-r000008-{}.mica.enc",
            &head.head_bundle.commit_id[..16]
        );
        b.put_object(&moved, head.raw_head_bytes.clone(), PutCondition::Any)
            .await
            .unwrap();
        b.delete_object(&manifest.head_snapshot_key).await.unwrap();
        manifest.head_snapshot_key = moved.clone();
        sign_manifest(&mut manifest, &keys).unwrap();
        b.put_manifest(&manifest, &PutCondition::Any).await.unwrap();
        let mut orphan = head.head_bundle.clone();
        orphan.commit_id = "deadbeef".repeat(4);
        let key = "snapshots/19990101T000000Z-r000001-deadbeefdeadbeef.mica.enc";
        b.put_object(
            key,
            seal_snapshot_bundle(&orphan, &keys).unwrap().into(),
            PutCondition::Any,
        )
        .await
        .unwrap();
        // Restore one confirmed ancestor to actually put the history over its retention budget.
        let mut old = head.head_bundle.clone();
        old.commit_id.clone_from(&manifest.recent_commits[0]);
        let old_path = format!(
            "{SNAPSHOTS}20010101T000000Z-r000001-{}.mica.enc",
            &old.commit_id[..16]
        );
        b.put_object(
            &old_path,
            seal_snapshot_bundle(&old, &keys).unwrap().into(),
            PutCondition::Any,
        )
        .await
        .unwrap();
        files = b.list_objects(SNAPSHOTS).await.unwrap();
        prune_snapshots(
            &b,
            &keys,
            &manifest,
            &files,
            &manifest.recent_commits.iter().cloned().collect(),
            5,
        )
        .await
        .unwrap();
        assert!(b.get_object(&old_path).await.unwrap().is_none());
        assert!(b.get_object(&key).await.unwrap().is_some());
        assert!(b.get_object(&moved).await.unwrap().is_some());
        let temp =
            std::env::temp_dir().join(format!("mica-stage3-history-{}", uuid::Uuid::new_v4()));
        struct Temp(PathBuf);
        impl Drop for Temp {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).unwrap();
            }
        }
        assert_eq!(
            list_available_snapshots(&b, &temp, &keys, "vault")
                .await
                .unwrap()
                .snapshots
                .len(),
            6
        );
        std::fs::create_dir(&temp).unwrap();
        let _temp = Temp(temp.clone());
        std::fs::write(
            temp.join("pre-first-sync-4242-abcd1234.mica.enc"),
            &head.raw_head_bytes,
        )
        .unwrap();
        std::fs::write(temp.join("note.txt"), b"ignore").unwrap();
        state.lock().unwrap().requests.clear();
        let history = list_available_snapshots(&b, &temp, &keys, "vault")
            .await
            .unwrap();
        assert_eq!(history.snapshots.len(), 7);
        assert!(
            state
                .lock()
                .unwrap()
                .requests
                .iter()
                .all(|r| r.0 == "PROPFIND")
        );
        for item in history.snapshots.iter().filter(|i| match &i.location {
            SnapshotLocation::Local(_) => true,
            SnapshotLocation::Remote(p) => p == &moved,
        }) {
            assert_eq!(history.open(item).await.unwrap(), head.head_bundle);
        }
    }

    #[tokio::test]
    async fn retention_loopback() {
        retention_and_history(true).await;
    }
    #[tokio::test]
    async fn retention_and_lazy_restore_in_memory() {
        retention_and_history(false).await;
    }

    #[tokio::test]
    async fn a_retained_ancestor_outside_recent_is_not_replayed_as_a_branch() {
        let (_server, b, mut cfg) = dav(Arc::new(Mutex::new(Dav::default())), false).await;
        let keys = keys();
        let kdf = fast_for_tests();
        cfg.snapshot_retention = 140;
        let mut first_payload = SyncVaultPayload::default();
        host(&mut first_payload, "已删除");
        let mut snapshot = SyncSnapshotBundle {
            schema_version: SCHEMA_VERSION,
            vault_id: "vault".into(),
            commit_id: String::new(),
            revision: 0,
            parent_commit_ids: vec![],
            created_at_ms: 0,
            device_id: "old".into(),
            device_name: "old".into(),
            payload: first_payload.clone(),
        };
        let mut manifest = RemoteManifest {
            schema_version: SCHEMA_VERSION,
            vault_id: "vault".into(),
            kdf: kdf.clone(),
            key_verifier_b64: String::new(),
            head_revision: 0,
            head_commit_id: String::new(),
            head_snapshot_key: String::new(),
            head_sha256_hex: String::new(),
            recent_commits: vec![],
            mac_b64: String::new(),
        };
        for rev in 1u64..=130 {
            if rev > 1 {
                snapshot.parent_commit_ids = vec![snapshot.commit_id.clone()];
                snapshot.payload.hosts.clear();
            }
            snapshot.revision = rev;
            snapshot.commit_id = format!("{rev:016x}{rev:016x}");
            let path = format!(
                "snapshots/20260101T000000Z-r{rev:06}-{}.mica.enc",
                &snapshot.commit_id[..16]
            );
            let bytes = seal_snapshot_bundle(&snapshot, &keys).unwrap();
            manifest.head_sha256_hex = hex::encode(Sha256::digest(&bytes));
            b.put_object(&path, bytes.into(), PutCondition::Any)
                .await
                .unwrap();
            manifest.head_snapshot_key = path;
            manifest.head_commit_id.clone_from(&snapshot.commit_id);
            manifest.head_revision = rev;
            manifest.recent_commits.push(snapshot.commit_id.clone());
        }
        manifest.recent_commits.drain(..2);
        sign_manifest(&mut manifest, &keys).unwrap();
        b.put_manifest(&manifest, &PutCondition::Any).await.unwrap();
        let old_head = fetch_remote_head(&b, &keys, Some("vault"))
            .await
            .unwrap()
            .unwrap();

        // A late r2 fork still contains the host from r1, and also has a genuinely new host.
        host(&mut first_payload, "晚到的主机");
        snapshot.payload = first_payload;
        snapshot.parent_commit_ids = vec![format!("{:016x}{:016x}", 1, 1)];
        snapshot.revision = 2;
        let late = Snapshot::seal(&keys, snapshot).unwrap();
        late.upload(&b).await.unwrap();
        let published = publish_merged_snapshot(
            &b,
            &keys,
            &cfg,
            "vault",
            &kdf,
            Some(&old_head),
            Default::default(),
        )
        .await
        .unwrap();
        assert!(published.prune_error.is_none());
        assert_eq!(
            published
                .head
                .head_bundle
                .payload
                .hosts
                .keys()
                .collect::<Vec<_>>(),
            ["晚到的主机"]
        );
        assert_eq!(published.head.head_bundle.parent_commit_ids.len(), 2);
        assert!(
            published
                .head
                .head_bundle
                .parent_commit_ids
                .contains(&late.bundle.commit_id)
        );
        assert_eq!(published.head.manifest.recent_commits.len(), RECENT_LIMIT);
        assert_eq!(
            published.head.manifest.recent_commits.last(),
            Some(&published.head.head_bundle.commit_id)
        );
    }
}
