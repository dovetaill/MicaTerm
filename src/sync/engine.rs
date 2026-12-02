//! One sync round operates on a captured local state. Only the workspace commits its result.
use std::{collections::BTreeMap, path::PathBuf};

use bytes::Bytes;
use chrono::{DateTime, Local, Utc};
use tokio::sync::mpsc;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{
    backend::{
        RemoteHeadState, SnapshotLocation, SyncRemoteClient, build_sync_client_with_context,
        fetch_remote_head, list_available_snapshots, list_local_snapshots, publish_merged_snapshot,
        publish_with_kdf,
    },
    crypto::{
        KdfParams, MasterSyncKey, SyncSubkeys, derive_from_password, open_snapshot_bundle,
        verify_manifest,
    },
    http_client::SyncHttpClient,
    local_store::{LocalSyncState, atomic_write},
    merge::{merge_restore_missing_items, merge_vault_payloads},
    model::*,
};
use crate::{
    domain::{
        CredentialStore, sync_backend_secret_key, sync_backend_secret_key_for, sync_vault_key_id,
    },
    ssh::{KnownHostsStore, SshSessionEvent},
    storage::AppPaths,
};

#[derive(Debug, PartialEq, Eq)]
pub enum RemoteProbeOutcome {
    EmptyReady,
    BucketMissing {
        bucket: String,
    },
    ExistingVault {
        vault_id: String,
        head_revision: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotSource {
    Remote { rel_path: String },
    LocalBackup { file_name: String, path: PathBuf },
}

#[derive(Debug, Clone)]
pub struct SnapshotListItem {
    pub source: SnapshotSource,
    pub label: String,
    pub commit_id: Option<String>,
    pub revision: Option<u64>,
    pub created_at_ms: Option<i64>,
    pub size_bytes: u64,
    pub can_restore: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreMode {
    MergeMissing,
    FullRollback,
}

#[derive(Clone)]
pub struct SyncRound<'a> {
    pub config: &'a SyncConfig,
    pub credentials: &'a dyn CredentialStore,
    pub paths: &'a AppPaths,
    pub local: &'a LocalSyncState,
    pub last_commit_id: Option<&'a str>,
    pub http: SyncHttpClient,
    pub known_hosts: Option<KnownHostsStore>,
    pub ssh_events: Option<mpsc::UnboundedSender<SshSessionEvent>>,
}

pub struct ConfirmedSync {
    pub bundle: SyncSnapshotBundle,
    pub keys: SyncSubkeys,
    pub overwrote_unpushed_local: bool,
    pub prune_error: Option<SyncError>,
}

pub enum SyncRoundOutcome {
    UpToDate { revision: u64 },
    Confirmed(ConfirmedSync),
}

pub(crate) fn storage_error(err: impl std::fmt::Display) -> SyncError {
    SyncError::Storage(err.to_string())
}

fn vault_id(config: &SyncConfig) -> Result<&str, SyncError> {
    config
        .vault_id
        .as_deref()
        .ok_or(SyncError::MissingMasterKey)
}

fn read_backend_secret(
    credentials: &dyn CredentialStore,
    key: &str,
) -> Result<Option<SyncBackendSecret>, SyncError> {
    credentials
        .get_raw(key)
        .map_err(storage_error)?
        .map(|raw| serde_json::from_str(&Zeroizing::new(raw)).map_err(storage_error))
        .transpose()
}

pub fn cached_backend_secret(
    credentials: &dyn CredentialStore,
) -> Result<Option<SyncBackendSecret>, SyncError> {
    read_backend_secret(credentials, sync_backend_secret_key())
}

pub fn cached_backend_secret_for(
    credentials: &dyn CredentialStore,
    provider: SyncProviderKind,
    allow_legacy_fallback: bool,
) -> Result<Option<SyncBackendSecret>, SyncError> {
    let secret = read_backend_secret(
        credentials,
        &sync_backend_secret_key_for(provider.storage_key()),
    )?;
    if secret.is_none() && allow_legacy_fallback {
        return cached_backend_secret(credentials);
    }
    Ok(secret)
}

pub fn save_backend_secret_for(
    credentials: &dyn CredentialStore,
    provider: SyncProviderKind,
    secret: &SyncBackendSecret,
) -> Result<(), SyncError> {
    let raw = Zeroizing::new(serde_json::to_string(secret).map_err(storage_error)?);
    credentials
        .put_raw(&sync_backend_secret_key_for(provider.storage_key()), &raw)
        .map_err(storage_error)
}

pub fn delete_backend_secret_for(
    credentials: &dyn CredentialStore,
    provider: SyncProviderKind,
    clear_legacy: bool,
) -> Result<(), SyncError> {
    if clear_legacy {
        credentials
            .delete(sync_backend_secret_key())
            .map_err(storage_error)?;
    }
    credentials
        .delete(&sync_backend_secret_key_for(provider.storage_key()))
        .map_err(storage_error)
}

fn cached_client(
    config: &SyncConfig,
    credentials: &dyn CredentialStore,
    http: SyncHttpClient,
    paths: Option<&AppPaths>,
    known_hosts: Option<KnownHostsStore>,
    ssh_events: Option<mpsc::UnboundedSender<SshSessionEvent>>,
) -> Result<SyncRemoteClient, SyncError> {
    let secret = cached_backend_secret_for(credentials, config.provider, true)?
        .ok_or_else(|| SyncError::AuthFailed("请在同步设置中填写云存储访问密码".into()))?;
    build_sync_client_with_context(config, &secret, http, paths, known_hosts, ssh_events)
}

fn cached_master(
    credentials: &dyn CredentialStore,
    id: &str,
) -> Result<Option<MasterSyncKey>, SyncError> {
    credentials
        .get_raw(&sync_vault_key_id(id))
        .map_err(storage_error)?
        .map(|s| MasterSyncKey::from_hex(&Zeroizing::new(s)))
        .transpose()
}

pub fn has_cached_master_key(config: &SyncConfig, credentials: &dyn CredentialStore) -> bool {
    config
        .vault_id
        .as_deref()
        .is_some_and(|id| matches!(cached_master(credentials, id), Ok(Some(_))))
}

fn cache_master(
    credentials: &dyn CredentialStore,
    id: &str,
    master: &MasterSyncKey,
) -> Result<(), SyncError> {
    credentials
        .put_raw(&sync_vault_key_id(id), &Zeroizing::new(master.to_hex()))
        .map_err(storage_error)
}

pub fn cached_subkeys(
    config: &SyncConfig,
    credentials: &dyn CredentialStore,
) -> Result<SyncSubkeys, SyncError> {
    let id = vault_id(config)?;
    let master = cached_master(credentials, id)?.ok_or(SyncError::MissingMasterKey)?;
    Ok(SyncSubkeys::derive(&master, id))
}

async fn password_key(password: &str, kdf: &KdfParams) -> Result<MasterSyncKey, SyncError> {
    if password.trim().is_empty() {
        return Err(SyncError::MissingMasterKey);
    }
    let password = Zeroizing::new(password.to_owned());
    let kdf = kdf.clone();
    tokio::task::spawn_blocking(move || derive_from_password(&password, &kdf))
        .await
        .map_err(storage_error)?
}

pub async fn probe_remote_target(
    config: &SyncConfig,
    secret: &SyncBackendSecret,
    http: SyncHttpClient,
) -> Result<RemoteProbeOutcome, SyncError> {
    probe_remote_target_with_context(config, secret, http, None, None, None).await
}

pub async fn probe_remote_target_with_context(
    config: &SyncConfig,
    secret: &SyncBackendSecret,
    http: SyncHttpClient,
    paths: Option<&AppPaths>,
    known_hosts: Option<KnownHostsStore>,
    ssh_events: Option<mpsc::UnboundedSender<SshSessionEvent>>,
) -> Result<RemoteProbeOutcome, SyncError> {
    let client =
        build_sync_client_with_context(config, secret, http, paths, known_hosts, ssh_events)?;
    let view = match client.ready_view().await {
        Ok(view) => view,
        Err(SyncError::BucketNotFound(_)) if config.provider.is_s3() => {
            return Ok(RemoteProbeOutcome::BucketMissing {
                bucket: config.bucket.trim().to_owned(),
            });
        }
        Err(err) => return Err(err),
    };
    Ok(match view.manifest().await? {
        None => RemoteProbeOutcome::EmptyReady,
        Some((manifest, _)) => RemoteProbeOutcome::ExistingVault {
            vault_id: manifest.vault_id,
            head_revision: manifest.head_revision,
        },
    })
}

impl SyncRound<'_> {
    fn cached_client(&self) -> Result<SyncRemoteClient, SyncError> {
        cached_client(
            self.config,
            self.credentials,
            self.http.clone(),
            Some(self.paths),
            self.known_hosts.clone(),
            self.ssh_events.clone(),
        )
    }

    async fn base(
        &self,
        keys: &SyncSubkeys,
        expected_vault_id: &str,
    ) -> Result<Option<(SyncSnapshotBundle, Bytes)>, SyncError> {
        let Some(commit) = self.last_commit_id else {
            return Ok(None);
        };
        let raw = match tokio::fs::read(self.paths.sync_dir.join("base_snapshot.mica.enc")).await {
            Ok(bytes) => Bytes::from(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(storage_error(e)),
        };
        let bundle = open_snapshot_bundle(&raw, keys, expected_vault_id, None)?;
        // The file is installed before the database commit. A crash can leave it one head ahead.
        Ok((bundle.commit_id == commit).then_some((bundle, raw)))
    }

    fn merge(
        &self,
        base: Option<&SyncSnapshotBundle>,
        head: &SyncVaultPayload,
    ) -> super::merge::MergeOutcome {
        merge_vault_payloads(
            base.map(|b| &b.payload),
            &self.local.payload,
            head,
            &self.config.scopes,
            self.last_commit_id.is_none() && self.local.is_clean_install,
            Utc::now().timestamp_millis(),
        )
    }

    async fn confirm_merge(
        &self,
        client: &SyncRemoteClient,
        keys: SyncSubkeys,
        head: RemoteHeadState,
        merged: super::merge::MergeOutcome,
    ) -> Result<ConfirmedSync, SyncError> {
        let mut conflict = merged.overwrote_unpushed_local;
        let (bundle, prune_error) = if merged.needs_push {
            let published = publish_merged_snapshot(
                client,
                &keys,
                self.config,
                &head.manifest.vault_id,
                &head.manifest.kdf,
                Some(&head),
                merged.remote_next,
            )
            .await?;
            if published.head.head_bundle.revision > head.manifest.head_revision.saturating_add(1) {
                // A competing writer merged another branch after our initial reconciliation.
                conflict |= merge_vault_payloads(
                    Some(&head.head_bundle.payload),
                    &merged.local_merged,
                    &published.head.head_bundle.payload,
                    &self.config.scopes,
                    false,
                    Utc::now().timestamp_millis(),
                )
                .overwrote_unpushed_local;
            }
            (published.head.head_bundle, published.prune_error)
        } else {
            (head.head_bundle, None)
        };
        Ok(ConfirmedSync {
            bundle,
            keys,
            overwrote_unpushed_local: conflict,
            prune_error,
        })
    }
}

pub async fn setup_or_pair_vault(
    round: &SyncRound<'_>,
    secret: &SyncBackendSecret,
    password: &str,
    previous_scopes: &SyncScopeConfig,
    meta_vault_id: Option<&str>,
    clean_local_if_new_vault: Option<&LocalSyncState>,
    require_existing_manifest: bool,
) -> Result<(SyncConfig, ConfirmedSync), SyncError> {
    let config = round.config;
    let client = build_sync_client_with_context(
        config,
        secret,
        round.http.clone(),
        Some(round.paths),
        round.known_hosts.clone(),
        round.ssh_events.clone(),
    )?;
    let view = match client.ready_view().await {
        Ok(view) => view,
        Err(SyncError::BucketNotFound(_))
            if !require_existing_manifest && config.provider.is_s3() =>
        {
            if password.trim().is_empty() {
                return Err(SyncError::MissingMasterKey);
            }
            client.create_s3_bucket().await?;
            client.ready_view().await?
        }
        Err(err) => return Err(err),
    };
    let mut bound = config.clone();
    if bound.git_branch.is_none()
        && let Some(pinned) = view.git_pinned()
    {
        bound.git_branch = Some(pinned.branch.clone());
    }
    let manifest = view.manifest().await?;
    let id = match &manifest {
        Some((manifest, _)) => {
            if require_existing_manifest || (config.enabled && config.vault_id.is_some()) {
                let expected = vault_id(config)?;
                if expected != manifest.vault_id {
                    return Err(SyncError::VaultMismatch {
                        local_vault_id: expected.to_owned(),
                        remote_vault_id: manifest.vault_id.clone(),
                    });
                }
            }
            manifest.vault_id.clone()
        }
        None if require_existing_manifest => {
            return Err(SyncError::NotFound(
                "远端同步清单 manifest.json 不存在；若需在空目录重新初始化金库，请先点击「在此设备停用同步」后再开启".into(),
            ));
        }
        None => Uuid::new_v4().to_string(),
    };
    let switching_vault = meta_vault_id.is_some_and(|old| old != id);
    let cleaned;
    let round = if switching_vault {
        let local = match clean_local_if_new_vault {
            Some(local) => local,
            None if !round.local.payload.tombstones.is_empty() => {
                let mut payload = round.local.payload.clone();
                payload.tombstones.clear();
                cleaned = LocalSyncState {
                    payload,
                    is_clean_install: round.local.is_clean_install,
                };
                &cleaned
            }
            None => round.local,
        };
        &SyncRound {
            local,
            last_commit_id: None,
            ..round.clone()
        }
    } else {
        round
    };
    let confirmed = if let Some((manifest, etag)) = manifest {
        let cached = cached_master(round.credentials, &id)?;
        let master = if password.is_empty() {
            cached.as_ref().ok_or(SyncError::MissingMasterKey)?
        } else {
            &password_key(password, &manifest.kdf).await?
        };
        let keys = SyncSubkeys::derive(master, &id);
        verify_manifest(&manifest, &keys)?;
        let head = view.open_verified_head(&keys, manifest, etag).await?;
        // When another device rotated the password, our base still uses our previous cached key.
        let base = if round.last_commit_id.is_none() {
            None
        } else if round.last_commit_id == Some(head.head_bundle.commit_id.as_str()) {
            Some(head.head_bundle.clone())
        } else if let Some(old) = &cached {
            round
                .base(&SyncSubkeys::derive(old, &id), &id)
                .await?
                .map(|(b, _)| b)
        } else {
            None
        };
        let base = base.map(|mut b| {
            // A scope enabled for the first time has never shared a local base. Its absent
            // local entries are not deletions of records from the remote-only history.
            b.payload = super::merge::keep_disabled_scopes(
                b.payload,
                &SyncVaultPayload::default(),
                previous_scopes,
            );
            b
        });
        let merged = round.merge(base.as_ref(), &head.head_bundle.payload);
        let result = round.confirm_merge(&client, keys, head, merged).await?;
        cache_master(round.credentials, &id, master)?;
        result
    } else {
        let kdf = KdfParams::default();
        let master = password_key(password, &kdf).await?;
        let keys = SyncSubkeys::derive(&master, &id);
        let payload = merge_vault_payloads(
            None,
            &round.local.payload,
            &Default::default(),
            &config.scopes,
            false,
            Utc::now().timestamp_millis(),
        )
        .remote_next;
        let published = publish_with_kdf(view, &keys, config, &id, &kdf, None, payload).await?;
        cache_master(round.credentials, &id, &master)?;
        ConfirmedSync {
            bundle: published.head.head_bundle,
            keys,
            overwrote_unpushed_local: false,
            prune_error: published.prune_error,
        }
    };
    bound.enabled = true;
    bound.vault_id = Some(id);
    save_backend_secret_for(round.credentials, bound.provider, secret)?;
    Ok((bound, confirmed))
}

pub async fn execute_sync_round(round: &SyncRound<'_>) -> Result<SyncRoundOutcome, SyncError> {
    let config = round.config;
    let id = vault_id(config)?;
    let keys = cached_subkeys(config, round.credentials)?;
    let client = round.cached_client()?;
    let view = client.view(None).await?;
    let (manifest, etag) = view
        .verified_manifest(&keys, Some(id))
        .await?
        .ok_or_else(|| SyncError::NotFound("manifest.json".into()))?;
    let base = round.base(&keys, id).await;
    let (head, merged) = match base {
        Ok(Some((bundle, raw))) if bundle.commit_id == manifest.head_commit_id => {
            let merged = round.merge(Some(&bundle), &bundle.payload);
            if !merged.needs_push && merged.local_merged == round.local.payload {
                return Ok(SyncRoundOutcome::UpToDate {
                    revision: manifest.head_revision,
                });
            }
            (
                RemoteHeadState {
                    manifest,
                    manifest_etag: etag,
                    head_bundle: bundle,
                    raw_head_bytes: raw,
                    git_pinned: view.git_pinned().cloned(),
                },
                merged,
            )
        }
        other => {
            let matches_base = round.last_commit_id == Some(manifest.head_commit_id.as_str());
            let base = match other {
                Ok(base) => base,
                Err(err @ SyncError::CorruptedSnapshot(_)) if matches_base => {
                    tracing::warn!(error = %err, "将从已验签的同一远端提交重建本机基线");
                    None
                }
                Err(err) => return Err(err),
            };
            let head = view.open_verified_head(&keys, manifest, etag).await?;
            let ancestor = if matches_base {
                Some(&head.head_bundle)
            } else {
                base.as_ref().map(|(b, _)| b)
            };
            let merged = round.merge(ancestor, &head.head_bundle.payload);
            (head, merged)
        }
    };
    Ok(SyncRoundOutcome::Confirmed(
        round.confirm_merge(&client, keys, head, merged).await?,
    ))
}

pub async fn rotate_vault_master_password(
    round: &SyncRound<'_>,
    password: &str,
) -> Result<ConfirmedSync, SyncError> {
    let config = round.config;
    let id = vault_id(config)?;
    let kdf = KdfParams::default();
    let master = password_key(password, &kdf).await?;
    let old = cached_subkeys(config, round.credentials)?;
    let client = round.cached_client()?;
    let view = client.view(None).await?;
    let head = view
        .remote_head(&old, Some(id))
        .await?
        .ok_or_else(|| SyncError::NotFound("manifest.json".into()))?;
    let base = round.base(&old, id).await?;
    let merged = round.merge(base.as_ref().map(|(b, _)| b), &head.head_bundle.payload);
    let keys = SyncSubkeys::derive(&master, id);
    let published = publish_with_kdf(
        view,
        &keys,
        config,
        id,
        &kdf,
        Some(&head),
        merged.remote_next,
    )
    .await?;
    atomic_write(
        &round.paths.sync_dir.join("base_snapshot.mica.enc"),
        &published.head.raw_head_bytes,
    )
    .map_err(storage_error)?;
    cache_master(round.credentials, id, &master)?;
    Ok(ConfirmedSync {
        bundle: published.head.head_bundle,
        keys,
        overwrote_unpushed_local: merged.overwrote_unpushed_local,
        prune_error: published.prune_error,
    })
}

impl SnapshotSource {
    fn location(&self) -> SnapshotLocation {
        match self {
            Self::Remote { rel_path } => SnapshotLocation::Remote(rel_path.clone()),
            Self::LocalBackup { path, .. } => SnapshotLocation::Local(path.clone()),
        }
    }
}

pub async fn load_snapshot_timeline(
    config: &SyncConfig,
    credentials: &dyn CredentialStore,
    paths: &AppPaths,
    http: SyncHttpClient,
    known_hosts: Option<KnownHostsStore>,
) -> Result<Vec<SnapshotListItem>, SyncError> {
    let unlocked = match config.vault_id.as_deref() {
        Some(id) => cached_master(credentials, id)?.map(|k| (id, SyncSubkeys::derive(&k, id))),
        None => None,
    };
    let client = if config.enabled {
        Some(cached_client(
            config,
            credentials,
            http,
            Some(paths),
            known_hosts,
            None,
        )?)
    } else {
        None
    };
    let (files, view) = if let Some(client) = &client {
        let (vault, keys) = unlocked.as_ref().ok_or(SyncError::MissingMasterKey)?;
        let history =
            list_available_snapshots(client, &paths.sync_backups_dir, keys, vault).await?;
        (history.snapshots, Some(history.view))
    } else {
        (list_local_snapshots(&paths.sync_backups_dir).await?, None)
    };
    let mut items = Vec::with_capacity(files.len());
    for file in files {
        let preview = if let Some((vault, keys)) = &unlocked {
            match file.location.open(view.as_ref(), keys, vault).await {
                Ok(b) => Some(b),
                Err(
                    SyncError::CorruptedSnapshot(_)
                    | SyncError::ResourceLimitExceeded(_)
                    | SyncError::Storage(_),
                ) => None,
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        let (name, source) = match file.location {
            SnapshotLocation::Remote(rel_path) => {
                (rel_path.clone(), SnapshotSource::Remote { rel_path })
            }
            SnapshotLocation::Local(path) => {
                let file_name = path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned();
                (
                    file_name.clone(),
                    SnapshotSource::LocalBackup { file_name, path },
                )
            }
        };
        let label = match &preview {
            Some(b) => {
                let time = DateTime::from_timestamp_millis(b.created_at_ms)
                    .map(|t| {
                        t.with_timezone(&Local)
                            .format("%Y-%m-%d %H:%M:%S")
                            .to_string()
                    })
                    .unwrap_or_else(|| b.created_at_ms.to_string());
                let origin = match &source {
                    SnapshotSource::Remote { .. } => "云端",
                    SnapshotSource::LocalBackup { file_name, .. } => file_name
                        .split_once(|c: char| c.is_ascii_digit())
                        .map_or(file_name.as_str(), |(s, _)| s.trim_end_matches('-')),
                };
                let hosts = b
                    .payload
                    .hosts
                    .values()
                    .filter(|h| matches!(h.value.kind, SyncedNodeKind::Host(_)))
                    .count();
                format!(
                    "{origin} · {time} · {} · r{} · {hosts} 主机 / {} 密钥 / {} 片段",
                    b.device_name,
                    b.revision,
                    b.payload.keychain.len(),
                    b.payload.snippets.len()
                )
            }
            None => format!("{name} · {} B (旧密钥或无法预览)", file.size),
        };
        items.push(SnapshotListItem {
            source,
            label,
            commit_id: preview.as_ref().map(|b| b.commit_id.clone()),
            revision: preview.as_ref().map(|b| b.revision).or(file.revision),
            created_at_ms: preview
                .as_ref()
                .map(|b| b.created_at_ms)
                .or(file.created_at_ms),
            size_bytes: file.size,
            can_restore: preview.is_some(),
        });
    }
    items.sort_by_key(|i| std::cmp::Reverse((i.created_at_ms, i.revision)));
    Ok(items)
}

fn rollback_records<T: Clone + Eq>(
    current: &mut BTreeMap<String, SyncedRecord<T>>,
    target: &BTreeMap<String, SyncedRecord<T>>,
    tombstones: &mut BTreeMap<String, Tombstone>,
    kind: EntityKind,
    actor: &str,
    now: i64,
) {
    current.retain(|id, _| {
        if target.contains_key(id) {
            return true;
        }
        tombstones.insert(
            kind.key(id),
            Tombstone {
                kind,
                id: id.clone(),
                deleted_at_ms: now,
                deleted_by: actor.into(),
            },
        );
        false
    });
    for (id, record) in target {
        tombstones.remove(&kind.key(id));
        if current.get(id).is_none_or(|r| r.value != record.value) {
            let mut restored = record.clone();
            restored.updated_at_ms = now;
            restored.updated_by = actor.into();
            current.insert(id.clone(), restored);
        }
    }
}

pub fn restore_payload(
    current: &SyncVaultPayload,
    target: &SyncVaultPayload,
    mode: RestoreMode,
    config: &SyncConfig,
    now: i64,
) -> SyncVaultPayload {
    let actor = &config.device_id;
    let scopes = &config.scopes;
    if mode == RestoreMode::MergeMissing {
        return merge_restore_missing_items(current, target, scopes, actor, now).0;
    }
    let mut p = current.clone();
    if scopes.hosts {
        rollback_records(
            &mut p.hosts,
            &target.hosts,
            &mut p.tombstones,
            EntityKind::Host,
            actor,
            now,
        );
    }
    if scopes.keychain {
        rollback_records(
            &mut p.keychain,
            &target.keychain,
            &mut p.tombstones,
            EntityKind::Keychain,
            actor,
            now,
        );
    }
    if scopes.snippets {
        rollback_records(
            &mut p.snippets,
            &target.snippets,
            &mut p.tombstones,
            EntityKind::Snippet,
            actor,
            now,
        );
    }
    if scopes.settings_themes {
        rollback_records(
            &mut p.custom_themes,
            &target.custom_themes,
            &mut p.tombstones,
            EntityKind::CustomTheme,
            actor,
            now,
        );
        if p.settings.as_ref().map(|s| &s.value) != target.settings.as_ref().map(|s| &s.value) {
            p.settings = target.settings.clone().map(|mut s| {
                s.updated_at_ms = now;
                s.updated_by = actor.clone();
                s
            });
        }
    }
    super::merge::heal_vault_payload(&mut p);
    p
}

pub struct PreparedRestore {
    pub payload: SyncVaultPayload,
    pub head: Option<SyncSnapshotBundle>,
    pub keys: SyncSubkeys,
    pub cloud_error: Option<SyncError>,
    pub overwrote_unpushed_local: bool,
}

pub async fn prepare_restore(
    round: &SyncRound<'_>,
    source: &SnapshotSource,
    mode: RestoreMode,
) -> Result<PreparedRestore, SyncError> {
    let config = round.config;
    let keys = cached_subkeys(config, round.credentials)?;
    let id = vault_id(config)?;
    let location = source.location();
    let client;
    let view = if config.enabled && matches!(location, SnapshotLocation::Remote(_)) {
        client = round.cached_client()?;
        Some(client.view(None).await?)
    } else {
        None
    };
    let target = location.open(view.as_ref(), &keys, id).await?;
    let (head, cloud_error) = if config.enabled {
        let observed = match view {
            Some(view) => view.remote_head(&keys, Some(id)).await,
            None => fetch_remote_head(&round.cached_client()?, &keys, Some(id)).await,
        };
        match observed {
            Ok(Some(head)) => (Some(head.head_bundle), None),
            Ok(None) => return Err(SyncError::NotFound("manifest.json".into())),
            Err(e @ SyncError::Network(_))
                if matches!(source, SnapshotSource::LocalBackup { .. }) =>
            {
                (None, Some(e))
            }
            Err(e) => return Err(e),
        }
    } else {
        (None, None)
    };
    let merged;
    let (current, overwrote_unpushed_local) = if let Some(head) = &head {
        let base = round.base(&keys, id).await?;
        merged = round.merge(base.as_ref().map(|(b, _)| b), &head.payload);
        (&merged.local_merged, merged.overwrote_unpushed_local)
    } else {
        (&round.local.payload, false)
    };
    Ok(PreparedRestore {
        payload: restore_payload(
            current,
            &target.payload,
            mode,
            config,
            current.next_edit_time(Utc::now().timestamp_millis()),
        ),
        head,
        keys,
        overwrote_unpushed_local,
        cloud_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{
            EncryptedFileCredentialStore, HostNode, MemoryCredentialStore, SecretPayload,
            SshHostConfig, host_secret_key,
        },
        storage::{
            WorkspaceSnapshot, WorkspaceStore,
            store::{KEY_SYNC_CONFIG, KEY_SYNC_META, KEY_SYNC_PROFILES},
        },
        sync::{
            backend::build_sync_client,
            git::tests::GitFixture,
            http_client::test_http::{Server, reply},
            local_store::{
                LocalSyncMeta, apply_merged_payload_to_local, extract_local_sync_state,
                load_or_migrate_sync_profiles,
            },
            webdav::tests::{Dav, config, password},
        },
    };
    use std::sync::{Arc, Mutex};

    struct Directory(PathBuf);
    impl Drop for Directory {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    struct Device<C = MemoryCredentialStore> {
        config: SyncConfig,
        paths: AppPaths,
        store: WorkspaceStore,
        credentials: C,
        meta: LocalSyncMeta,
        snapshot: WorkspaceSnapshot,
        _directory: Directory,
    }

    impl Device {
        fn git(fixture: &GitFixture, name: &str) -> Self {
            let mut device = Self::new(&fixture.server.endpoint, name);
            device.config = SyncConfig {
                device_name: name.into(),
                device_id: name.into(),
                ..fixture.config()
            };
            device
        }

        fn new(endpoint: &str, name: &str) -> Self {
            Self::with_credentials(endpoint, name, |_| MemoryCredentialStore::default())
        }
    }

    impl<C: CredentialStore> Device<C> {
        fn with_credentials(
            endpoint: &str,
            name: &str,
            credentials: impl FnOnce(&AppPaths) -> C,
        ) -> Self {
            let dir =
                Directory(std::env::temp_dir().join(format!("mica-engine-{}", Uuid::new_v4())));
            let paths = AppPaths::from_root(&dir.0).unwrap();
            let store = WorkspaceStore::open(&paths.db_path).unwrap();
            let mut snapshot = store.load_snapshot().unwrap();
            let mut host = HostNode::new_host(name, None, SshHostConfig::default());
            host.id = name.into();
            snapshot.hosts.nodes.push(host);
            let credentials = credentials(&paths);
            let mut secrets = SecretPayload::default();
            secrets.password = Some(format!("password-{name}"));
            credentials
                .put_payload(&host_secret_key(name), &secrets)
                .unwrap();
            Self {
                config: SyncConfig {
                    device_name: name.into(),
                    ..config(endpoint)
                },
                paths,
                store,
                credentials,
                meta: LocalSyncMeta::default(),
                snapshot,
                _directory: dir,
            }
        }

        fn capture(&mut self) -> LocalSyncState {
            let s = &self.snapshot;
            extract_local_sync_state(
                &s.hosts,
                &s.keychain,
                &s.snippets,
                &s.settings,
                s.snippets_initialized,
                &self.credentials,
                &self.paths,
                &mut self.meta,
                &self.config.device_id,
                Utc::now().timestamp_millis(),
            )
            .unwrap()
        }

        fn round<'a>(&'a self, local: &'a LocalSyncState, server: &Server) -> SyncRound<'a> {
            SyncRound {
                config: &self.config,
                credentials: &self.credentials,
                paths: &self.paths,
                local,
                last_commit_id: self.meta.last_commit_id.as_deref(),
                http: server.http.clone(),
                known_hosts: None,
                ssh_events: None,
            }
        }

        fn apply(
            &mut self,
            before: &LocalSyncState,
            desired: &SyncVaultPayload,
            keys: &SyncSubkeys,
            confirmed: Option<&SyncSnapshotBundle>,
            rollback: bool,
            conflict: bool,
            profiles: Option<&SyncSavedProfiles>,
        ) {
            let now = Utc::now().timestamp_millis();
            let mut merged = merge_vault_payloads(
                Some(&before.payload),
                &before.payload,
                desired,
                &self.config.scopes,
                false,
                now,
            );
            merged.overwrote_unpushed_local |= conflict;
            let (snapshot, cleanup_err) = apply_merged_payload_to_local(
                &self.store,
                &self.paths,
                &self.credentials,
                &self.snapshot,
                before,
                &merged,
                &self.config,
                profiles,
                &mut self.meta,
                keys,
                confirmed,
                rollback,
                now,
            )
            .unwrap();
            assert!(cleanup_err.is_none());
            self.snapshot = snapshot;
        }

        async fn pair(&mut self, server: &Server, pass: &str) -> Result<(), SyncError> {
            let before = self.capture();
            let secret = if self.config.provider.is_git() {
                SyncBackendSecret::password("token")
            } else {
                password()
            };
            let (config, c) = setup_or_pair_vault(
                &self.round(&before, server),
                &secret,
                pass,
                &self.config.scopes,
                self.meta.vault_id.as_deref(),
                None,
                self.config.enabled && self.config.vault_id.is_some(),
            )
            .await?;
            self.config = config;
            self.apply(
                &before,
                &c.bundle.payload,
                &c.keys,
                Some(&c.bundle),
                false,
                c.overwrote_unpushed_local,
                None,
            );
            Ok(())
        }

        async fn sync(&mut self, server: &Server) -> Result<(), SyncError> {
            let before = self.capture();
            if let SyncRoundOutcome::Confirmed(c) =
                execute_sync_round(&self.round(&before, server)).await?
            {
                self.apply(
                    &before,
                    &c.bundle.payload,
                    &c.keys,
                    Some(&c.bundle),
                    false,
                    c.overwrote_unpushed_local,
                    None,
                );
            }
            Ok(())
        }

        async fn restore(&mut self, server: &Server, source: &SnapshotSource, mode: RestoreMode) {
            let before = self.capture();
            let r = prepare_restore(&self.round(&before, server), source, mode)
                .await
                .unwrap();
            self.apply(
                &before,
                &r.payload,
                &r.keys,
                r.head.as_ref(),
                mode == RestoreMode::FullRollback,
                r.overwrote_unpushed_local,
                None,
            );
            self.sync(server).await.unwrap();
        }
    }

    #[derive(Default)]
    struct Bucket {
        objects: Option<BTreeMap<String, Bytes>>,
        puts: usize,
        delete_on_manifest_put: bool,
        requests_while_missing: Vec<http::Method>,
    }

    async fn missing_bucket_server() -> (Server, Arc<Mutex<Bucket>>) {
        use http::Method;
        let bucket = Arc::new(Mutex::new(Bucket::default()));
        let state = bucket.clone();
        let server = Server::start(false, move |r| {
            let mut bucket = state.lock().unwrap();
            let path = r.uri().path();
            if bucket.delete_on_manifest_put
                && r.method() == Method::PUT
                && path == "/my-first-bucket/vault/manifest.json"
            {
                bucket.objects = None;
            }
            let response = if r.method() == Method::PUT && path == "/my-first-bucket" {
                assert!(r.uri().query().is_none());
                bucket.puts += 1;
                bucket.objects.get_or_insert_with(BTreeMap::new);
                reply(200, "")
            } else if let Some(objects) = &mut bucket.objects {
                if path == "/my-first-bucket" {
                    assert_eq!(r.method(), Method::GET);
                    let prefix = url::form_urlencoded::parse(r.uri().query().unwrap().as_bytes())
                        .find(|(key, _)| key == "prefix")
                        .unwrap()
                        .1;
                    let mut list =
                        String::from("<ListBucketResult><IsTruncated>false</IsTruncated>");
                    for (key, body) in objects
                        .iter()
                        .filter(|(key, _)| key.starts_with(prefix.as_ref()))
                    {
                        list.push_str(&format!(
                            "<Contents><Key>{key}</Key><Size>{}</Size></Contents>",
                            body.len()
                        ));
                    }
                    list.push_str("</ListBucketResult>");
                    reply(200, list)
                } else {
                    let key = path.strip_prefix("/my-first-bucket/").unwrap();
                    match *r.method() {
                        Method::PUT => {
                            objects.insert(key.into(), r.body().clone());
                            reply(200, "")
                        }
                        Method::GET => match objects.get(key) {
                            Some(body) => reply(200, body.clone()),
                            None => reply(404, "<Error><Code>NoSuchKey</Code></Error>"),
                        },
                        _ => panic!("unexpected object request: {} {path}", r.method()),
                    }
                }
            } else {
                bucket.requests_while_missing.push(r.method().clone());
                reply(404, "<Error><Code>NoSuchBucket</Code></Error>")
            };
            std::future::ready(response)
        })
        .await;
        (server, bucket)
    }

    #[tokio::test]
    async fn missing_s3_bucket_is_created_only_during_initial_pairing() {
        use http::Method;

        let (server, bucket) = missing_bucket_server().await;
        let mut device = Device::new(&server.endpoint, "device");
        device.config = SyncConfig {
            provider: SyncProviderKind::GenericS3,
            endpoint: server.endpoint.clone(),
            bucket: " my-first-bucket ".into(),
            path_style: true,
            remote_prefix: "vault".into(),
            ..device.config
        };
        assert_eq!(
            probe_remote_target(&device.config, &password(), server.http.clone())
                .await
                .unwrap(),
            RemoteProbeOutcome::BucketMissing {
                bucket: "my-first-bucket".into()
            }
        );
        assert_eq!(bucket.lock().unwrap().puts, 0);
        assert_eq!(
            device.pair(&server, " \t").await,
            Err(SyncError::MissingMasterKey)
        );
        assert_eq!(bucket.lock().unwrap().puts, 0);

        device.pair(&server, "master").await.unwrap();
        {
            let mut bucket = bucket.lock().unwrap();
            assert_eq!(bucket.puts, 1);
            let objects = bucket.objects.take().unwrap(); // The bound bucket was deleted.
            let manifest: RemoteManifest =
                serde_json::from_slice(&objects["vault/manifest.json"]).unwrap();
            assert_eq!(manifest.head_revision, 1);
            assert_eq!(
                device.meta.last_commit_id.as_deref(),
                Some(manifest.head_commit_id.as_str())
            );
            assert!(objects.contains_key(&format!("vault/{}", manifest.head_snapshot_key)));
            bucket.puts = 0;
        }
        let local = device.capture();
        let round = device.round(&local, &server);
        assert!(matches!(
            execute_sync_round(&round).await,
            Err(SyncError::BucketNotFound(_))
        ));
        assert!(matches!(
            rotate_vault_master_password(&round, "new master").await,
            Err(SyncError::BucketNotFound(_))
        ));
        assert!(matches!(
            load_snapshot_timeline(
                &device.config,
                &device.credentials,
                &device.paths,
                server.http.clone(),
                None
            )
            .await,
            Err(SyncError::BucketNotFound(_))
        ));
        assert!(matches!(
            setup_or_pair_vault(
                &round,
                &password(),
                "master",
                &device.config.scopes,
                device.meta.vault_id.as_deref(),
                None,
                true
            )
            .await,
            Err(SyncError::BucketNotFound(_))
        ));
        assert_eq!(bucket.lock().unwrap().puts, 0);

        device.config.enabled = false;
        {
            let mut bucket = bucket.lock().unwrap();
            bucket.objects = Some(BTreeMap::new());
            bucket.delete_on_manifest_put = true;
            bucket.requests_while_missing.clear();
        }
        assert!(matches!(
            device.pair(&server, "master").await,
            Err(SyncError::BucketNotFound(_))
        ));
        let bucket = bucket.lock().unwrap();
        assert_eq!(bucket.requests_while_missing, [Method::PUT]);
        assert_eq!(bucket.puts, 0);
    }

    impl Device<EncryptedFileCredentialStore> {
        async fn legacy_jianguoyun() -> (Self, Server) {
            let dav = Mutex::new(Dav::default());
            let server = Server::start(false, move |r| {
                std::future::ready(dav.lock().unwrap().respond(r))
            })
            .await;
            let mut peer = Device::new(&server.endpoint, "dav-host");
            peer.config.provider = SyncProviderKind::JianguoyunWebDav;
            peer.config.endpoint = peer.config.provider.default_endpoint().into();
            peer.config.scopes.snippets = false;
            peer.pair(&server, "dav master").await.unwrap();

            // Seed the upgrading device with only the old sync config and credential layout.
            let mut device = Self::with_credentials(&server.endpoint, "local-host", |paths| {
                EncryptedFileCredentialStore::new(&paths.secrets_dir)
            });
            device.config = SyncConfig {
                device_id: device.config.device_id,
                device_name: device.config.device_name,
                ..peer.config
            };
            device
                .store
                .write_kv_json(KEY_SYNC_CONFIG, &device.config)
                .unwrap();
            device
                .credentials
                .put_raw(
                    sync_backend_secret_key(),
                    &serde_json::to_string(&password()).unwrap(),
                )
                .unwrap();
            let id = device.config.vault_id.as_deref().unwrap();
            let master = cached_master(&peer.credentials, id).unwrap().unwrap();
            cache_master(&device.credentials, id, &master).unwrap();
            (device, server)
        }

        fn reopen(mut self) -> Self {
            drop(self.store);
            self.store = WorkspaceStore::open(&self.paths.db_path).unwrap();
            self.credentials = EncryptedFileCredentialStore::new(&self.paths.secrets_dir);
            self.config = self.store.read_kv_json(KEY_SYNC_CONFIG).unwrap().unwrap();
            self.meta = self.store.read_kv_json(KEY_SYNC_META).unwrap().unwrap();
            self.snapshot = self.store.load_snapshot().unwrap();
            self
        }

        async fn pair_s3(
            &self,
            local: &LocalSyncState,
            server: &Server,
        ) -> (SyncConfig, ConfirmedSync) {
            let candidate = SyncConfig {
                endpoint: server.endpoint.clone(),
                region: "eu-west-1".into(),
                bucket: "my-first-bucket".into(),
                username_or_access_key: "s3-account".into(),
                remote_prefix: "vault".into(),
                scopes: SyncScopeConfig {
                    keychain: false,
                    ..Default::default()
                },
                ..self.config.reset_for_provider(SyncProviderKind::GenericS3)
            };
            setup_or_pair_vault(
                &SyncRound {
                    config: &candidate,
                    ..self.round(local, server)
                },
                &SyncBackendSecret::password("s3-secret"),
                "s3 master",
                &self.config.scopes,
                self.meta.vault_id.as_deref(),
                None,
                false,
            )
            .await
            .unwrap()
        }

        fn commit_switch(
            &mut self,
            local: &LocalSyncState,
            profiles: &mut SyncSavedProfiles,
            config: SyncConfig,
            confirmed: &ConfirmedSync,
        ) {
            profiles.upsert_from_config(&config);
            self.config = config;
            self.meta = LocalSyncMeta::default();
            self.apply(
                local,
                &confirmed.bundle.payload,
                &confirmed.keys,
                Some(&confirmed.bundle),
                false,
                confirmed.overwrote_unpushed_local,
                Some(profiles),
            );
        }
    }

    #[tokio::test]
    async fn legacy_jianguoyun_profile_reconnects_after_s3_pair_and_restart() {
        use SyncProviderKind::{GenericS3, JianguoyunWebDav};

        let (mut device, dav) = Device::legacy_jianguoyun().await;
        let original = device.config.clone();
        let master_key = sync_vault_key_id(original.vault_id.as_deref().unwrap());
        let original_master = device.credentials.get_raw(&master_key).unwrap().unwrap();
        assert!(
            cached_backend_secret_for(&device.credentials, JianguoyunWebDav, false)
                .unwrap()
                .is_none()
        );
        let mut profiles =
            load_or_migrate_sync_profiles(&device.store, &device.credentials, &device.config)
                .unwrap();
        assert_eq!(profiles.by_provider.len(), 1);
        assert!(
            cached_backend_secret_for(&device.credentials, JianguoyunWebDav, false).unwrap()
                == Some(password())
        );

        let (s3, bucket) = missing_bucket_server().await;
        let local = device.capture();
        let (bound, first) = device.pair_s3(&local, &s3).await;
        assert_ne!(bound.vault_id, original.vault_id);
        assert_eq!(first.bundle.revision, 1);
        assert_eq!(bucket.lock().unwrap().puts, 1);
        device.commit_switch(&local, &mut profiles, bound.clone(), &first);

        let mut device = device.reopen();
        assert_eq!(device.config, bound);
        assert_eq!(
            device.meta.last_commit_id.as_deref(),
            Some(first.bundle.commit_id.as_str())
        );
        let mut profiles: SyncSavedProfiles = device
            .store
            .read_kv_json(KEY_SYNC_PROFILES)
            .unwrap()
            .unwrap();
        assert_eq!(profiles.by_provider.len(), 2);
        assert_eq!(
            profiles.get(GenericS3).unwrap().apply_to_config(&bound),
            bound
        );
        let saved_dav = profiles
            .get(JianguoyunWebDav)
            .unwrap()
            .apply_to_config(&device.config);
        assert_eq!(saved_dav, original);
        assert_ne!(saved_dav.scopes, bound.scopes);
        let dav_secret = cached_backend_secret_for(&device.credentials, JianguoyunWebDav, false)
            .unwrap()
            .unwrap();
        assert!(dav_secret == password());
        assert!(
            cached_backend_secret_for(&device.credentials, GenericS3, false).unwrap()
                == Some(SyncBackendSecret::password("s3-secret"))
        );
        assert!(cached_backend_secret(&device.credentials).unwrap() == Some(password()));
        assert!(
            device.credentials.get_raw(&master_key).unwrap().as_ref() == Some(&original_master)
        );

        let added = HostNode::new_host("added on S3", None, Default::default());
        let added_id = added.id.clone();
        device.snapshot.hosts.upsert(added);
        device.sync(&s3).await.unwrap();
        let local = device.capture();
        let (reconnected, merged) = setup_or_pair_vault(
            &SyncRound {
                config: &saved_dav,
                ..device.round(&local, &dav)
            },
            &dav_secret,
            "",
            &bound.scopes,
            device.meta.vault_id.as_deref(),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(reconnected, original);
        device.commit_switch(&local, &mut profiles, reconnected, &merged);
        let client = build_sync_client(&device.config, &dav_secret, dav.http.clone()).unwrap();
        let head = fetch_remote_head(&client, &merged.keys, original.vault_id.as_deref())
            .await
            .unwrap()
            .unwrap();
        for id in ["dav-host", "local-host", &added_id] {
            assert!(head.head_bundle.payload.hosts.contains_key(id));
            assert!(device.snapshot.hosts.get(id).is_some());
        }
        assert_eq!(device.meta.last_commit_id, Some(head.head_bundle.commit_id));
    }

    #[tokio::test]
    async fn uncommitted_s3_switch_leaves_legacy_jianguoyun_sync_operational() {
        let (mut device, dav) = Device::legacy_jianguoyun().await;
        device.sync(&dav).await.unwrap();
        let original = device.config.clone();
        let original_meta = device.meta.clone();
        let local = device.capture();
        let profiles =
            load_or_migrate_sync_profiles(&device.store, &device.credentials, &original).unwrap();
        assert!(profiles.get(original.provider).is_some());
        let (s3, _) = missing_bucket_server().await;
        let (candidate, confirmed) = device.pair_s3(&local, &s3).await;
        assert_ne!(candidate.vault_id, original.vault_id);
        // Interrupt after the candidate envelope is installed, just before the redb batch.
        atomic_write(
            &device.paths.sync_dir.join("base_snapshot.mica.enc"),
            &crate::sync::crypto::seal_snapshot_bundle(&confirmed.bundle, &confirmed.keys).unwrap(),
        )
        .unwrap();

        let mut device = device.reopen();
        assert_eq!(device.config, original);
        assert_eq!(device.meta, original_meta);
        assert!(
            device
                .store
                .read_kv_json::<SyncSavedProfiles>(KEY_SYNC_PROFILES)
                .unwrap()
                .is_none()
        );
        assert!(
            cached_backend_secret_for(&device.credentials, original.provider, false).unwrap()
                == Some(password())
        );
        let added = HostNode::new_host("after interruption", None, Default::default());
        let added_id = added.id.clone();
        device.snapshot.hosts.upsert(added);
        let local = device.capture();
        let SyncRoundOutcome::Confirmed(synced) = execute_sync_round(&device.round(&local, &dav))
            .await
            .unwrap()
        else {
            panic!("expected the new host to be published to Jianguoyun")
        };
        assert_eq!(Some(synced.bundle.vault_id), original.vault_id);
        assert!(synced.bundle.revision > original_meta.last_revision);
        assert!(synced.bundle.payload.hosts.contains_key(&added_id));
    }

    #[tokio::test]
    async fn draft_without_vault_id_uses_the_confirmed_vault_for_three_way_merge() {
        let dav = Mutex::new(Dav::default());
        let server = Server::start(false, move |r| {
            std::future::ready(dav.lock().unwrap().respond(r))
        })
        .await;
        let mut a = Device::new(&server.endpoint, "A");
        let mut b = Device::new(&server.endpoint, "B");
        a.pair(&server, "master").await.unwrap();
        b.pair(&server, "master").await.unwrap();
        b.snapshot.hosts.get_mut("A").unwrap().name = "renamed on B".into();
        b.sync(&server).await.unwrap();
        assert!(b.meta.last_revision > a.meta.last_revision);

        let folder = HostNode::new_folder("added on A", None);
        let folder_id = folder.id.clone();
        a.snapshot.hosts.upsert(folder);
        a.config.vault_id = None;
        let local = a.capture();
        let (bound, merged) = setup_or_pair_vault(
            &a.round(&local, &server),
            &password(),
            "",
            &a.config.scopes,
            a.meta.vault_id.as_deref(),
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(bound.vault_id, b.config.vault_id);
        assert_eq!(
            merged.bundle.parent_commit_ids,
            [b.meta.last_commit_id.unwrap()]
        );
        let hosts = &merged.bundle.payload.hosts;
        assert_eq!(hosts["A"].value.name, "renamed on B");
        assert!(hosts.contains_key("B") && hosts.contains_key(&folder_id));
        assert_eq!(hosts.len(), 3);
        assert!(!merged.overwrote_unpushed_local);
    }

    #[tokio::test]
    async fn git_retention_pinned_timeline_restore_and_deleted_bound_branch() {
        let fixture = GitFixture::new().await;
        fixture.seed_files();
        let repo = &fixture.repo;
        repo.git(&["branch", "-m", "master"], b"");
        let unmanaged = || {
            repo.git(
                &["ls-tree", "HEAD", "README.md", "run", "link", "subdir"],
                b"",
            )
        };
        let original_files = unmanaged();
        let mut a = Device::git(&fixture, "A");
        a.config.snapshot_retention = 5;
        let server = &fixture.server;
        let token = SyncBackendSecret::password("token");
        assert_eq!(
            probe_remote_target(&a.config, &token, server.http.clone())
                .await
                .unwrap(),
            RemoteProbeOutcome::EmptyReady
        );
        let (ads, packs) = fixture.upload_counts();
        a.pair(server, "master").await.unwrap();
        assert_eq!(fixture.upload_counts(), (ads + 1, packs + 1));
        assert_eq!(a.config.git_branch.as_deref(), Some("master"));
        assert_eq!(repo.line(&["rev-list", "--count", "HEAD"], b""), "2");
        let local = a.capture();
        let (ads, packs) = fixture.upload_counts();
        assert!(matches!(
            execute_sync_round(&a.round(&local, server)).await.unwrap(),
            SyncRoundOutcome::UpToDate { revision: 1 }
        ));
        assert_eq!(fixture.upload_counts(), (ads + 1, packs));
        for revision in 2..=9 {
            let parent = repo.line(&["rev-parse", "HEAD"], b"");
            a.snapshot.hosts.get_mut("A").unwrap().name = format!("host r{revision}");
            a.sync(server).await.unwrap();
            assert_eq!(a.meta.last_revision, revision);
            assert_eq!(repo.line(&["rev-parse", "HEAD^"], b""), parent);
            assert_eq!(
                repo.line(&["log", "-1", "--format=%s"], b""),
                format!("mica-sync r{revision}")
            );
            assert_eq!(unmanaged(), original_files);
        }
        assert_eq!(repo.line(&["rev-list", "--count", "HEAD"], b""), "10");
        assert!(repo.git(&["fsck", "--full"], b"").is_empty());
        let files = repo.line(&["ls-tree", "-r", "--name-only", "HEAD:MicaTerm"], b"");
        assert_eq!(files.lines().count(), 6);
        assert!(files.lines().any(|p| p == "manifest.json"));
        let timeline = || {
            load_snapshot_timeline(
                &a.config,
                &a.credentials,
                &a.paths,
                server.http.clone(),
                None,
            )
        };
        let (ads, packs) = fixture.upload_counts();
        let warm = timeline().await.unwrap();
        assert_eq!(fixture.upload_counts(), (ads + 1, packs));
        std::fs::remove_dir_all(a.paths.sync_dir.join("git_cache")).unwrap();
        fixture.corrupt_next_fetch();
        assert!(matches!(timeline().await, Err(SyncError::Storage(_))));
        let (ads, packs) = fixture.upload_counts();
        let cold = timeline().await.unwrap();
        assert_eq!(fixture.upload_counts(), (ads + 1, packs + 1));
        let remote = |items: &[SnapshotListItem]| {
            items
                .iter()
                .filter(|i| matches!(i.source, SnapshotSource::Remote { .. }))
                .map(|i| {
                    assert!(i.can_restore);
                    (i.revision.unwrap(), i.commit_id.clone().unwrap())
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(remote(&warm), remote(&cold));
        assert_eq!(
            remote(&cold).iter().map(|(r, _)| *r).collect::<Vec<_>>(),
            [9, 8, 7, 6, 5]
        );
        let source = &cold.iter().find(|i| i.revision == Some(5)).unwrap().source;
        let local = a.capture();
        std::fs::remove_dir_all(a.paths.sync_dir.join("git_cache")).unwrap();
        let (ads, packs) = fixture.upload_counts();
        let restore = prepare_restore(&a.round(&local, server), source, RestoreMode::FullRollback)
            .await
            .unwrap();
        assert_eq!(fixture.upload_counts(), (ads + 1, packs + 1));
        assert_eq!(restore.head.unwrap().revision, 9);
        assert_eq!(restore.payload.hosts["A"].value.name, "host r5");

        repo.git(&["update-ref", "refs/heads/main", "HEAD"], b"");
        repo.git(&["symbolic-ref", "HEAD", "refs/heads/main"], b"");
        repo.git(&["update-ref", "-d", "refs/heads/master"], b"");
        assert!(matches!(
            execute_sync_round(&a.round(&local, server)).await,
            Err(SyncError::NotFound(_))
        ));
        assert!(matches!(
            a.pair(server, "").await,
            Err(SyncError::NotFound(_))
        ));
        assert_eq!(
            repo.line(&["for-each-ref", "--format=%(refname)"], b""),
            "refs/heads/main"
        );
    }

    #[tokio::test]
    async fn git_first_pair_conflict_backup_and_stale_password_rotation() {
        let fixture = GitFixture::new().await;
        let server = &fixture.server;
        let (mut a, mut b) = (Device::git(&fixture, "A"), Device::git(&fixture, "B"));
        let (blocked, resume) = fixture.pause_push();
        let (first, winner) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(a.pair(server, "losing key"), async {
                blocked.await.unwrap();
                let result = b.pair(server, "master").await;
                resume.send(()).unwrap();
                result
            })
        })
        .await
        .unwrap();
        assert_eq!(first.unwrap_err(), SyncError::PreconditionFailed);
        winner.unwrap();
        assert!(
            cached_backend_secret_for(&a.credentials, a.config.provider, true)
                .unwrap()
                .is_none()
        );
        assert_eq!(b.config.git_branch.as_deref(), Some("main"));
        let repo = &fixture.repo;
        assert_eq!(repo.line(&["rev-list", "--count", "HEAD"], b""), "1");
        assert_eq!(
            repo.line(&["ls-tree", "--name-only", "HEAD:MicaTerm/snapshots"], b"")
                .lines()
                .count(),
            1
        );
        let (ads, packs) = fixture.upload_counts();
        a.pair(server, "master").await.unwrap();
        assert_eq!(fixture.upload_counts(), (ads + 1, packs + 1));
        assert_eq!(a.meta.last_revision, 2);
        let (ads, packs) = fixture.upload_counts();
        b.sync(server).await.unwrap();
        assert_eq!(fixture.upload_counts(), (ads + 1, packs + 1));
        assert_eq!(b.meta.last_commit_id, a.meta.last_commit_id);
        assert!(b.snapshot.hosts.get("A").is_some());

        a.snapshot.hosts.get_mut("A").unwrap().name = "older local edit".into();
        b.snapshot.hosts.get_mut("A").unwrap().name = "winning edit".into();
        let (blocked, resume) = fixture.pause_push();
        let (loser, winner) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            tokio::join!(a.sync(server), async {
                blocked.await.unwrap();
                let result = b.sync(server).await;
                resume.send(()).unwrap();
                result
            })
        })
        .await
        .unwrap();
        winner.unwrap();
        loser.unwrap();
        assert_eq!(a.meta.last_revision, 4);
        assert_eq!(
            a.store
                .load_snapshot()
                .unwrap()
                .hosts
                .get("A")
                .unwrap()
                .name,
            "winning edit"
        );
        let keys = cached_subkeys(&a.config, &a.credentials).unwrap();
        let backups = list_local_snapshots(&a.paths.sync_backups_dir)
            .await
            .unwrap();
        let guards: Vec<_> = backups.iter().filter(|s| matches!(&s.location, SnapshotLocation::Local(p) if p.file_name().unwrap().to_string_lossy().starts_with("conflict-guard-"))).collect();
        assert_eq!(guards.len(), 1);
        let backup = guards[0]
            .location
            .open(None, &keys, vault_id(&a.config).unwrap())
            .await
            .unwrap();
        assert_eq!(backup.payload.hosts["A"].value.name, "older local edit");
        assert_eq!(backup.revision, 2);

        b.sync(server).await.unwrap();
        let before = a.capture();
        let round = a.round(&before, server);
        let base_path = a.paths.sync_dir.join("base_snapshot.mica.enc");
        let base = std::fs::read(&base_path).unwrap();
        b.snapshot.hosts.get_mut("B").unwrap().name = "old-key update".into();
        let (blocked, resume) = fixture.pause_push();
        let (rotation, writer) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(rotate_vault_master_password(&round, "new master"), async {
                blocked.await.unwrap();
                let result = b.sync(server).await;
                resume.send(()).unwrap();
                result
            })
        })
        .await
        .unwrap();
        assert!(matches!(rotation, Err(SyncError::PreconditionFailed)));
        writer.unwrap();
        assert_eq!(std::fs::read(&base_path).unwrap(), base);
        assert_eq!(repo.line(&["rev-list", "--count", "HEAD"], b""), "5");
        a.sync(server).await.unwrap();
        assert_eq!(a.snapshot.hosts.get("B").unwrap().name, "old-key update");
        let before = a.capture();
        let rotated = rotate_vault_master_password(&a.round(&before, server), "new master")
            .await
            .unwrap();
        assert_eq!(rotated.bundle.revision, 6);
        assert_eq!(repo.line(&["rev-list", "--count", "HEAD"], b""), "6");
        assert_eq!(
            b.sync(server).await.unwrap_err(),
            SyncError::InvalidMasterPassword
        );
        b.pair(server, "new master").await.unwrap();
        assert_eq!(
            b.meta.last_commit_id.as_deref(),
            Some(rotated.bundle.commit_id.as_str())
        );
    }

    #[tokio::test]
    async fn enabling_a_previously_excluded_scope_preserves_both_devices() {
        let dav = Mutex::new(Dav::default());
        let server = Server::start(false, move |req| {
            let response = dav.lock().unwrap().respond(req);
            async move { response }
        })
        .await;
        let mut a = Device::new(&server.endpoint, "A");
        let mut b = Device::new(&server.endpoint, "B");
        a.pair(&server, "master").await.unwrap();
        b.config.scopes.hosts = false;
        b.pair(&server, "master").await.unwrap();
        assert!(b.snapshot.hosts.get("A").is_none());
        let previous_scopes = b.config.scopes.clone();
        b.config.scopes.hosts = true;
        let local = b.capture();
        let invalid = SyncBackendSecret::password("bad access password");
        let round = b.round(&local, &server);
        assert!(matches!(
            setup_or_pair_vault(
                &round,
                &invalid,
                "",
                &previous_scopes,
                b.meta.vault_id.as_deref(),
                None,
                true
            )
            .await,
            Err(SyncError::AuthFailed(_))
        ));
        assert_eq!(
            cached_backend_secret_for(&b.credentials, b.config.provider, true)
                .unwrap()
                .unwrap()
                .password_or_secret_key,
            "pass"
        );
        let mut wrong = b.config.clone();
        wrong.vault_id = Some("another-vault".into());
        let wrong_round = SyncRound {
            config: &wrong,
            ..b.round(&local, &server)
        };
        assert!(matches!(
            setup_or_pair_vault(
                &wrong_round,
                &password(),
                "master",
                &previous_scopes,
                b.meta.vault_id.as_deref(),
                None,
                true
            )
            .await,
            Err(SyncError::VaultMismatch { .. })
        ));
        let (config, confirmed) = setup_or_pair_vault(
            &round,
            &password(),
            "",
            &previous_scopes,
            b.meta.vault_id.as_deref(),
            None,
            true,
        )
        .await
        .unwrap();
        b.config = config;
        b.apply(
            &local,
            &confirmed.bundle.payload,
            &confirmed.keys,
            Some(&confirmed.bundle),
            false,
            confirmed.overwrote_unpushed_local,
            None,
        );
        assert!(b.snapshot.hosts.get("A").is_some() && b.snapshot.hosts.get("B").is_some());
        a.sync(&server).await.unwrap();
        assert!(a.snapshot.hosts.get("A").is_some() && a.snapshot.hosts.get("B").is_some());
    }

    #[tokio::test]
    async fn pairing_another_vault_drops_old_tombstones_and_ancestry() {
        let dav = Mutex::new(Dav::default());
        let server = Server::start(false, move |r| {
            std::future::ready(dav.lock().unwrap().respond(r))
        })
        .await;
        let mut device = Device::new(&server.endpoint, "shared");
        device.pair(&server, "old master").await.unwrap();
        let original = device.capture();
        let next_config = SyncConfig {
            remote_prefix: "another-vault".into(),
            vault_id: None,
            ..device.config.clone()
        };
        let client = build_sync_client(&next_config, &password(), server.http.clone()).unwrap();
        let kdf = crate::sync::crypto::fast_for_tests();
        let master = derive_from_password("next master", &kdf).unwrap();
        let keys = SyncSubkeys::derive(&master, "next");
        let remote = publish_merged_snapshot(
            &client,
            &keys,
            &next_config,
            "next",
            &kdf,
            None,
            original.payload,
        )
        .await
        .unwrap();
        // The new vault has a cached key, but the on-disk base belongs to the old vault.
        cache_master(&device.credentials, "next", &master).unwrap();
        device.snapshot.hosts.remove_cascade("shared");
        device
            .snapshot
            .hosts
            .upsert(HostNode::new_folder("local folder", None));
        let local = device.capture();
        assert!(local.payload.tombstones.contains_key("host:shared"));
        let old_meta = std::mem::take(&mut device.meta);
        let clean = device.capture();
        device.meta = old_meta;
        let round = SyncRound {
            config: &next_config,
            ..device.round(&local, &server)
        };
        let (bound, confirmed) = setup_or_pair_vault(
            &round,
            &password(),
            "",
            &device.config.scopes,
            device.meta.vault_id.as_deref(),
            Some(&clean),
            false,
        )
        .await
        .unwrap();
        assert_eq!(bound.vault_id.as_deref(), Some("next"));
        assert_eq!(
            confirmed.bundle.parent_commit_ids,
            [remote.head.head_bundle.commit_id]
        );
        assert!(confirmed.bundle.payload.tombstones.is_empty());
        assert!(confirmed.bundle.payload.hosts.contains_key("shared"));
        assert_eq!(confirmed.bundle.payload.hosts.len(), 2);
    }

    #[tokio::test]
    async fn disabled_peers_rebuild_and_join_without_old_tombstones() {
        let dav = Arc::new(Mutex::new(Dav::default()));
        let store = dav.clone();
        let server = Server::start(false, move |r| {
            std::future::ready(store.lock().unwrap().respond(r))
        })
        .await;
        let mut a = Device::new(&server.endpoint, "A");
        let mut b = Device::new(&server.endpoint, "B");
        a.pair(&server, "old master").await.unwrap();
        b.pair(&server, "old master").await.unwrap();
        a.sync(&server).await.unwrap();
        dav.lock().unwrap().files.clear();

        a.config.enabled = false;
        a.snapshot.hosts.remove_cascade("B");
        let local = a.capture();
        assert!(local.payload.tombstones.contains_key("host:B"));
        let (rebuilt, first) = setup_or_pair_vault(
            &a.round(&local, &server),
            &password(),
            "new master",
            &a.config.scopes,
            a.meta.vault_id.as_deref(),
            None,
            false,
        )
        .await
        .unwrap();
        assert_ne!(rebuilt.vault_id, a.config.vault_id);
        assert_eq!(first.bundle.revision, 1);
        assert!(first.bundle.payload.tombstones.is_empty());

        b.snapshot.hosts.remove_cascade("A");
        let local = b.capture();
        assert!(local.payload.tombstones.contains_key("host:A"));
        assert!(matches!(
            setup_or_pair_vault(
                &b.round(&local, &server),
                &password(),
                "new master",
                &b.config.scopes,
                b.meta.vault_id.as_deref(),
                None,
                false
            )
            .await,
            Err(SyncError::VaultMismatch { .. })
        ));
        b.config.enabled = false;
        let round = b.round(&local, &server);
        assert!(matches!(
            setup_or_pair_vault(
                &round,
                &password(),
                "old master",
                &b.config.scopes,
                b.meta.vault_id.as_deref(),
                None,
                false
            )
            .await,
            Err(SyncError::InvalidMasterPassword)
        ));
        let (joined, merged) = setup_or_pair_vault(
            &round,
            &password(),
            "new master",
            &b.config.scopes,
            b.meta.vault_id.as_deref(),
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(joined.vault_id, rebuilt.vault_id);
        assert_eq!(merged.bundle.parent_commit_ids, [first.bundle.commit_id]);
        assert!(merged.bundle.payload.tombstones.is_empty());
        assert!(
            merged.bundle.payload.hosts.contains_key("A")
                && merged.bundle.payload.hosts.contains_key("B")
        );
    }

    #[tokio::test]
    async fn missing_manifest_requires_explicit_reinitialization_with_a_clean_payload() {
        let dav = Mutex::new(Dav::default());
        let server = Server::start(false, move |r| {
            std::future::ready(dav.lock().unwrap().respond(r))
        })
        .await;
        let mut device = Device::new(&server.endpoint, "old");
        device.pair(&server, "master").await.unwrap();
        let client = cached_client(
            &device.config,
            &device.credentials,
            server.http.clone(),
            Some(&device.paths),
            None,
            None,
        )
        .unwrap();
        client.delete_object("manifest.json").await.unwrap();
        device.snapshot.hosts.remove_cascade("old");
        let local = device.capture();
        assert!(local.payload.tombstones.contains_key("host:old"));
        let old_meta = std::mem::take(&mut device.meta);
        let clean = device.capture();
        device.meta = old_meta;
        let args = device.meta.vault_id.as_deref();
        assert!(matches!(
            setup_or_pair_vault(&device.round(&local, &server), &password(), "master", &device.config.scopes, args, Some(&clean), true).await,
            Err(SyncError::NotFound(message)) if message.contains("在此设备停用同步")
        ));
        assert!(client.get_object("manifest.json").await.unwrap().is_none());
        device.config.enabled = false;
        let (bound, first) = setup_or_pair_vault(
            &device.round(&local, &server),
            &password(),
            "master",
            &device.config.scopes,
            args,
            Some(&clean),
            false,
        )
        .await
        .unwrap();
        assert_ne!(bound.vault_id, device.meta.vault_id);
        assert!(first.bundle.parent_commit_ids.is_empty());
        assert!(first.bundle.payload.tombstones.is_empty());
    }

    #[tokio::test]
    async fn reenabling_hosts_applies_a_local_only_merge_without_publishing() {
        let dav = Arc::new(Mutex::new(Dav::default()));
        let wire = dav.clone();
        let server = Server::start(false, move |r| {
            std::future::ready(wire.lock().unwrap().respond(r))
        })
        .await;
        let mut device = Device::new(&server.endpoint, "host");
        device.snapshot.hosts.nodes[0].parent_id = Some("removed-folder".into());
        let before = device.capture();
        let (mut config, first) = setup_or_pair_vault(
            &device.round(&before, &server),
            &password(),
            "master",
            &device.config.scopes,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        // The cloud head has repaired the dangling parent. While hosts are excluded the
        // device keeps its own tree, even though it has already recorded that same head.
        config.scopes.hosts = false;
        device.config = config;
        device.apply(
            &before,
            &first.bundle.payload,
            &first.keys,
            Some(&first.bundle),
            false,
            first.overwrote_unpushed_local,
            None,
        );
        assert_eq!(
            device.snapshot.hosts.nodes[0].parent_id.as_deref(),
            Some("removed-folder")
        );
        device.config.scopes.hosts = true;
        let local = device.capture();
        dav.lock().unwrap().requests.clear();
        let SyncRoundOutcome::Confirmed(pull) = execute_sync_round(&device.round(&local, &server))
            .await
            .unwrap()
        else {
            panic!("a local-only merge still needs applying");
        };
        assert_eq!(pull.bundle.commit_id, first.bundle.commit_id);
        device.apply(
            &local,
            &pull.bundle.payload,
            &pull.keys,
            Some(&pull.bundle),
            false,
            pull.overwrote_unpushed_local,
            None,
        );
        assert!(
            device.store.load_snapshot().unwrap().hosts.nodes[0]
                .parent_id
                .is_none()
        );
        assert!(
            dav.lock()
                .unwrap()
                .requests
                .iter()
                .all(|(method, _, _)| method == "GET")
        );
    }

    #[tokio::test]
    async fn timeline_keeps_valid_previews_alongside_unsupported_and_oversized_backups() {
        use crate::sync::crypto::{seal_snapshot_bundle, tests::oversized_bundle_bytes};
        let mut device = Device::new("https://example.com", "local");
        device.config.vault_id = Some("v".into());
        let master = MasterSyncKey::from_hex(&"ab".repeat(32)).unwrap();
        cache_master(&device.credentials, "v", &master).unwrap();
        let keys = cached_subkeys(&device.config, &device.credentials).unwrap();
        let mut bundle = SyncSnapshotBundle {
            schema_version: SCHEMA_VERSION,
            vault_id: "v".into(),
            commit_id: "head".into(),
            revision: 1,
            parent_commit_ids: vec![],
            created_at_ms: 1,
            device_id: "d".into(),
            device_name: "local".into(),
            payload: SyncVaultPayload::default(),
        };
        let dir = &device.paths.sync_backups_dir;
        std::fs::create_dir(dir).unwrap();
        std::fs::write(
            dir.join("valid.mica.enc"),
            seal_snapshot_bundle(&bundle, &keys).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.join("large.mica.enc"),
            oversized_bundle_bytes(&bundle, &keys),
        )
        .unwrap();
        bundle.schema_version += 1;
        std::fs::write(
            dir.join("future.mica.enc"),
            seal_snapshot_bundle(&bundle, &keys).unwrap(),
        )
        .unwrap();
        let items = load_snapshot_timeline(
            &device.config,
            &device.credentials,
            &device.paths,
            SyncHttpClient::default(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(items.len(), 3);
        for item in items {
            let SnapshotSource::LocalBackup { file_name, .. } = item.source else {
                panic!("expected local backup")
            };
            assert_eq!(item.can_restore, file_name == "valid.mica.enc");
            assert_eq!(item.label.contains("旧密钥或无法预览"), !item.can_restore);
        }
    }

    #[tokio::test]
    async fn two_devices_pair_poll_restore_and_rotate() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dav = Arc::new(Mutex::new(Dav {
            honor_conditions: true,
            ..Default::default()
        }));
        let remote = dav.clone();
        let lose_manifest_response = Arc::new(AtomicBool::new(false));
        let lose_response = lose_manifest_response.clone();
        let server = Server::start(false, move |req| {
            let committing =
                req.method() == http::Method::PUT && req.uri().path().ends_with("/manifest.json");
            let mut response = remote.lock().unwrap().respond(req);
            if committing && lose_response.swap(false, Ordering::SeqCst) {
                response =
                    crate::sync::http_client::test_http::reply(502, "lost upstream response");
            }
            async move { response }
        })
        .await;
        let (mut a, mut b) = (
            Device::new(&server.endpoint, "A"),
            Device::new(&server.endpoint, "B"),
        );
        // Probe accesses the same DAV paths and credentials that will subsequently be saved.
        assert_eq!(
            probe_remote_target(&a.config, &password(), server.http.clone())
                .await
                .unwrap(),
            RemoteProbeOutcome::EmptyReady
        );
        dav.lock().unwrap().reject_condition = Some((403, "manifest write denied"));
        assert!(matches!(
            a.pair(&server, "master").await,
            Err(SyncError::AuthFailed(_))
        ));
        assert!(dav.lock().unwrap().files.is_empty());
        dav.lock().unwrap().reject_condition = None;
        a.pair(&server, "master").await.unwrap();
        assert_eq!(a.meta.last_revision, 1);
        assert!(matches!(
            probe_remote_target(&b.config, &password(), server.http.clone())
                .await
                .unwrap(),
            RemoteProbeOutcome::ExistingVault {
                head_revision: 1,
                ..
            }
        ));
        let before = a.capture();
        dav.lock().unwrap().requests.clear();
        assert!(matches!(
            execute_sync_round(&a.round(&before, &server))
                .await
                .unwrap(),
            SyncRoundOutcome::UpToDate { revision: 1 }
        ));
        {
            let dav = dav.lock().unwrap();
            assert_eq!(dav.requests.len(), 1);
            assert_eq!(dav.requests[0].0, "GET");
            assert!(dav.requests[0].1.ends_with("/manifest.json"));
        }
        assert_eq!(
            b.pair(&server, "wrong").await.unwrap_err(),
            SyncError::InvalidMasterPassword
        );
        b.pair(&server, "master").await.unwrap();
        assert_eq!(b.meta.last_revision, 2);
        assert_eq!(
            b.capture()
                .payload
                .hosts
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["A", "B"]
        );
        let history = load_snapshot_timeline(
            &b.config,
            &b.credentials,
            &b.paths,
            server.http.clone(),
            None,
        )
        .await
        .unwrap();
        assert!(
            history
                .windows(2)
                .all(|p| p[0].created_at_ms >= p[1].created_at_ms)
        );
        assert!(
            history
                .iter()
                .any(|i| i.label.contains("pre-first-sync") && i.can_restore)
        );
        let r1 = history.iter().find(|i| i.revision == Some(1)).unwrap();
        assert!(r1.can_restore && r1.label.contains("1 主机") && r1.label.contains("A · r1"));
        assert!(r1.commit_id.is_some() && r1.size_bytes > 0);
        let r2 = &history
            .iter()
            .find(|i| i.revision == Some(2))
            .unwrap()
            .source;
        b.snapshot.hosts.remove_cascade("A");
        b.sync(&server).await.unwrap();
        assert!(b.meta.tombstones.contains_key("host:A"));
        b.restore(&server, r2, RestoreMode::MergeMissing).await;
        assert!(b.snapshot.hosts.get("A").is_some() && b.snapshot.hosts.get("B").is_some());
        assert!(!b.meta.tombstones.contains_key("host:A"));
        assert_eq!(
            b.credentials
                .get_payload(&host_secret_key("A"))
                .unwrap()
                .unwrap()
                .password
                .as_deref(),
            Some("password-A")
        );
        a.sync(&server).await.unwrap();
        assert!(a.snapshot.hosts.get("B").is_some());
        b.restore(&server, &r1.source, RestoreMode::FullRollback)
            .await;
        assert!(b.meta.tombstones.contains_key("host:B"));
        a.sync(&server).await.unwrap();
        assert!(a.snapshot.hosts.get("B").is_none());
        let before = b.capture();
        let old_revision = b.meta.last_revision;
        let old_files = dav.lock().unwrap().files.clone();
        dav.lock().unwrap().reject_condition = Some((412, "manifest changed"));
        assert!(matches!(
            rotate_vault_master_password(&b.round(&before, &server), "new master").await,
            Err(SyncError::PreconditionFailed)
        ));
        assert_eq!(dav.lock().unwrap().files, old_files);
        dav.lock().unwrap().reject_condition = None;
        lose_manifest_response.store(true, Ordering::SeqCst);
        let rotated = rotate_vault_master_password(&b.round(&before, &server), "new master")
            .await
            .unwrap();
        assert_eq!(rotated.bundle.revision, old_revision + 1);
        let cached = cached_subkeys(&b.config, &b.credentials).unwrap();
        open_snapshot_bundle(
            &std::fs::read(b.paths.sync_dir.join("base_snapshot.mica.enc")).unwrap(),
            &cached,
            b.config.vault_id.as_deref().unwrap(),
            Some(&rotated.bundle.commit_id),
        )
        .unwrap();
        b.apply(
            &before,
            &rotated.bundle.payload,
            &rotated.keys,
            Some(&rotated.bundle),
            false,
            rotated.overwrote_unpushed_local,
            None,
        );
        assert_eq!(
            a.sync(&server).await.unwrap_err(),
            SyncError::InvalidMasterPassword
        );
        a.pair(&server, "new master").await.unwrap();
        let history = load_snapshot_timeline(
            &b.config,
            &b.credentials,
            &b.paths,
            server.http.clone(),
            None,
        )
        .await
        .unwrap();
        assert!(
            history
                .iter()
                .any(|i| i.can_restore && i.revision == Some(old_revision + 1))
        );
        assert!(history.iter().any(|i| !i.can_restore
            && i.label.contains("pre-rollback")
            && i.label.contains("旧密钥或无法预览")));
        a.credentials
            .delete(&sync_vault_key_id(vault_id(&a.config).unwrap()))
            .unwrap();
        assert_eq!(
            a.sync(&server).await.unwrap_err(),
            SyncError::MissingMasterKey
        );
    }
}
