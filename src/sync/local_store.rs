use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::crypto::{SyncSubkeys, seal_snapshot_bundle};
use super::engine::{cached_backend_secret, cached_backend_secret_for, save_backend_secret_for};
use super::merge::MergeOutcome;
use super::model::*;
use crate::domain::{
    AppSettings, CredentialStore, HostFolder, HostNode, HostNodeKind, HostTree, KeychainEntry,
    ShortcutAction, ShortcutChord, SnippetItem, host_secret_key, keychain_secret_key,
};
use crate::storage::store::{
    KEY_HOSTS, KEY_KEYCHAIN, KEY_SETTINGS, KEY_SNIPPETS, KEY_SYNC_CONFIG, KEY_SYNC_META,
    KEY_SYNC_PROFILES, canonicalize_legacy_starter_snippets, default_starter_snippets,
};
use crate::storage::{AppPaths, WorkspaceSnapshot, WorkspaceStore};

/// Prepare the profiles for the next config commit. A retry can reuse the copied legacy secret.
pub fn load_or_migrate_sync_profiles(
    store: &WorkspaceStore,
    credentials: &dyn CredentialStore,
    active_config: &SyncConfig,
) -> Result<SyncSavedProfiles> {
    let provider = active_config.provider;
    if let Some(mut profiles) = store.read_kv_json::<SyncSavedProfiles>(KEY_SYNC_PROFILES)? {
        if active_config.has_configured_target() && profiles.get(provider).is_none() {
            profiles.upsert_from_config(active_config);
        }
        return Ok(profiles);
    }

    let mut profiles = SyncSavedProfiles::default();
    let legacy = cached_backend_secret(credentials)?;
    if active_config.has_configured_target() || legacy.is_some() {
        profiles.upsert_from_config(active_config);
    }
    if let Some(secret) = legacy
        && cached_backend_secret_for(credentials, provider, false)?.is_none()
    {
        save_backend_secret_for(credentials, provider, &secret)?;
    }
    Ok(profiles)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ItemSyncStamp {
    pub updated_at_ms: i64,
    pub updated_by: String,
    pub digest_hex: String,
}

impl ItemSyncStamp {
    fn for_value(
        value: &impl Serialize,
        actor: &str,
        time: i64,
        previous: Option<&Self>,
    ) -> Result<Self> {
        // All maps inside sync values are ordered. Only the digest is persisted.
        let json = Zeroizing::new(serde_json::to_vec(value)?);
        let digest_hex = hex::encode(Sha256::digest(&*json));
        if let Some(stamp) = previous
            && stamp.digest_hex == digest_hex
        {
            return Ok(stamp.clone());
        }
        Ok(Self {
            updated_at_ms: time,
            updated_by: actor.into(),
            digest_hex,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalSyncMeta {
    pub vault_id: Option<String>,
    pub last_commit_id: Option<String>,
    pub last_revision: u64,
    pub item_stamps: BTreeMap<EntityKind, BTreeMap<String, ItemSyncStamp>>,
    pub settings_stamp: Option<ItemSyncStamp>,
    pub tombstones: BTreeMap<String, Tombstone>,
    pub preserved_other_os_shortcuts: BTreeMap<ShortcutAction, Option<ShortcutChord>>,
}

#[derive(Debug)]
pub struct LocalSyncState {
    pub payload: SyncVaultPayload,
    pub is_clean_install: bool,
}

fn extract_records<T: Serialize>(
    items: impl IntoIterator<Item = Result<(String, T)>>,
    kind: EntityKind,
    meta: &mut LocalSyncMeta,
    device_id: &str,
    now_ms: i64,
) -> Result<BTreeMap<String, SyncedRecord<T>>> {
    let stamps = meta.item_stamps.entry(kind).or_default();
    let mut records = BTreeMap::new();
    for item in items {
        let (id, value) = item?;
        if records.contains_key(&id) {
            bail!("duplicate sync entity {}", kind.key(&id));
        }
        let stamp = ItemSyncStamp::for_value(&value, device_id, now_ms, stamps.get(&id))?;
        records.insert(
            id.clone(),
            SyncedRecord {
                id: id.clone(),
                updated_at_ms: stamp.updated_at_ms,
                updated_by: stamp.updated_by.clone(),
                value,
            },
        );
        meta.tombstones.remove(&kind.key(&id));
        stamps.insert(id, stamp);
    }
    stamps.retain(|id, _| {
        if records.contains_key(id) {
            return true;
        }
        meta.tombstones
            .entry(kind.key(id))
            .or_insert_with(|| Tombstone {
                kind,
                id: id.clone(),
                deleted_at_ms: now_ms,
                deleted_by: device_id.into(),
            });
        false
    });
    Ok(records)
}

fn read_themes(dir: &Path) -> Result<Vec<(String, CustomThemeBlob)>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut themes = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let file_name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("non-UTF-8 theme file name"))?;
        if file_name.starts_with('.') {
            continue;
        } // The local theme catalog excludes hidden files.
        let id = canonical_theme_sync_id(&file_name)?;
        let content = fs::read_to_string(entry.path())
            .with_context(|| format!("reading theme {file_name}"))?;
        themes.push((id, CustomThemeBlob { file_name, content }));
    }
    Ok(themes)
}

#[allow(clippy::too_many_arguments)]
pub fn extract_local_sync_state(
    hosts: &HostTree,
    keychain: &[KeychainEntry],
    snippets: &[SnippetItem],
    settings: &AppSettings,
    snippets_initialized: bool,
    credentials: &dyn CredentialStore,
    paths: &AppPaths,
    meta: &mut LocalSyncMeta,
    device_id: &str,
    now_ms: i64,
) -> Result<LocalSyncState> {
    // Publish the new stamps only once every credential and theme has been read successfully.
    let mut next = meta.clone();
    let host_records = extract_records(
        hosts.nodes.iter().map(|node| {
            let (kind, secrets) = match &node.kind {
                HostNodeKind::Folder(_) => (SyncedNodeKind::Folder, Default::default()),
                HostNodeKind::Host(config) => (
                    SyncedNodeKind::Host(config.clone()),
                    credentials
                        .get_payload(&host_secret_key(&node.id))?
                        .unwrap_or_default(),
                ),
            };
            Ok((
                node.id.clone(),
                HostRecord {
                    parent_id: node.parent_id.clone(),
                    name: node.name.clone(),
                    kind,
                    secrets,
                },
            ))
        }),
        EntityKind::Host,
        &mut next,
        device_id,
        now_ms,
    )?;
    let key_records = extract_records(
        keychain.iter().map(|entry| {
            let secrets = credentials
                .get_payload(&keychain_secret_key(&entry.id))?
                .unwrap_or_default();
            Ok((
                entry.id.clone(),
                KeychainRecord {
                    entry: entry.clone(),
                    secrets,
                },
            ))
        }),
        EntityKind::Keychain,
        &mut next,
        device_id,
        now_ms,
    )?;
    let mut snippets = snippets.to_vec();
    canonicalize_legacy_starter_snippets(&mut snippets);
    let starters = default_starter_snippets();
    let untouched =
        snippets.len() == starters.len() && starters.iter().all(|s| snippets.contains(s));
    let snippets = extract_records(
        snippets.into_iter().map(|s| Ok((s.id.clone(), s))),
        EntityKind::Snippet,
        &mut next,
        device_id,
        now_ms,
    )?;
    let custom_themes = extract_records(
        read_themes(&paths.themes_dir)?.into_iter().map(Ok),
        EntityKind::CustomTheme,
        &mut next,
        device_id,
        now_ms,
    )?;

    let syncable = SyncableSettings::from_local(settings, &next.preserved_other_os_shortcuts);
    let default_settings = SyncableSettings::from_local(&AppSettings::default(), &BTreeMap::new());
    let is_clean_install = hosts.nodes.is_empty()
        && keychain.is_empty()
        && custom_themes.is_empty()
        && syncable == default_settings
        && (!snippets_initialized || untouched);
    // Preserve an absent settings record in a confirmed base until a local preference changes.
    let settings = if next.last_commit_id.is_some()
        && next.settings_stamp.is_none()
        && syncable == default_settings
    {
        None
    } else {
        let stamp =
            ItemSyncStamp::for_value(&syncable, device_id, now_ms, next.settings_stamp.as_ref())?;
        let record = SyncedRecord {
            id: "settings".into(),
            updated_at_ms: stamp.updated_at_ms,
            updated_by: stamp.updated_by.clone(),
            value: syncable,
        };
        next.settings_stamp = Some(stamp);
        Some(record)
    };
    let payload = SyncVaultPayload {
        hosts: host_records,
        keychain: key_records,
        snippets,
        custom_themes,
        settings,
        tombstones: next.tombstones.clone(),
    };
    *meta = next;
    Ok(LocalSyncState {
        payload,
        is_clean_install,
    })
}

pub(super) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("missing destination directory")?;
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".mica-sync-tmp-{}", Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = written.and_then(|()| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("writing {}", path.display()));
    }
    Ok(())
}

fn prune_backups(dir: &Path) -> Result<()> {
    let mut backups = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && entry.file_name().to_string_lossy().ends_with(".mica.enc")
        {
            backups.push((entry.metadata()?.modified()?, entry.path()));
        }
    }
    backups.sort_unstable();
    for (_, path) in &backups[..backups.len().saturating_sub(20)] {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn stamps<T: Serialize>(
    records: &BTreeMap<String, SyncedRecord<T>>,
) -> Result<BTreeMap<String, ItemSyncStamp>> {
    records
        .iter()
        .map(|(id, r)| {
            Ok((
                id.clone(),
                ItemSyncStamp::for_value(&r.value, &r.updated_by, r.updated_at_ms, None)?,
            ))
        })
        .collect()
}

fn in_local_order<'r, 's, T>(
    records: &'r BTreeMap<String, SyncedRecord<T>>,
    original: impl Iterator<Item = &'s str>,
) -> Vec<&'r SyncedRecord<T>> {
    let mut remaining: BTreeMap<_, _> = records.iter().map(|(id, r)| (id.as_str(), r)).collect();
    let mut ordered: Vec<_> = original.filter_map(|id| remaining.remove(id)).collect();
    ordered.extend(remaining.into_values());
    ordered
}

fn remove_theme(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Apply a merge against the same pre-merge workspace used for extraction. A confirmed base
/// may differ from the local result (disabled scopes or edits still waiting for a push).
#[allow(clippy::too_many_arguments)]
pub fn apply_merged_payload_to_local(
    store: &WorkspaceStore,
    paths: &AppPaths,
    credentials: &dyn CredentialStore,
    workspace: &WorkspaceSnapshot,
    before: &LocalSyncState,
    outcome: &MergeOutcome,
    config: &SyncConfig,
    profiles: Option<&SyncSavedProfiles>,
    meta: &mut LocalSyncMeta,
    keys: &SyncSubkeys,
    confirmed_base: Option<&SyncSnapshotBundle>,
    full_rollback: bool,
    now_ms: i64,
) -> Result<(WorkspaceSnapshot, Option<anyhow::Error>)> {
    let old = &before.payload;
    let merged = &outcome.local_merged;
    let vault_id = meta
        .vault_id
        .as_deref()
        .or(config.vault_id.as_deref())
        .or(confirmed_base.map(|b| b.vault_id.as_str()))
        .context("missing sync vault ID")?;
    for other in config
        .vault_id
        .as_deref()
        .into_iter()
        .chain(confirmed_base.map(|b| b.vault_id.as_str()))
    {
        if vault_id != other {
            return Err(SyncError::VaultMismatch {
                local_vault_id: vault_id.into(),
                remote_vault_id: other.into(),
            }
            .into());
        }
    }
    // Validate incoming filenames and dictionary collisions before writing any external files.
    for (id, theme) in &merged.custom_themes {
        if canonical_theme_sync_id(&theme.value.file_name)? != *id {
            bail!("theme sync ID disagrees with file name: {id}");
        }
    }
    let tag = if full_rollback {
        Some("pre-rollback")
    } else if meta.last_commit_id.is_none() && !before.is_clean_install {
        Some("pre-first-sync")
    } else if outcome.overwrote_unpushed_local {
        Some("conflict-guard")
    } else {
        None
    };
    if let Some(tag) = tag {
        let commit_id = Uuid::new_v4().simple().to_string();
        let path = paths
            .sync_backups_dir
            .join(format!("{tag}-{now_ms}-{}.mica.enc", &commit_id[..8]));
        let backup = SyncSnapshotBundle {
            schema_version: SCHEMA_VERSION,
            vault_id: vault_id.into(),
            commit_id,
            revision: meta.last_revision,
            parent_commit_ids: meta.last_commit_id.iter().cloned().collect(),
            created_at_ms: now_ms,
            device_id: config.device_id.clone(),
            device_name: config.device_name.clone(),
            payload: old.clone(),
        };
        atomic_write(&path, &seal_snapshot_bundle(&backup, keys)?)?;
        prune_backups(&paths.sync_backups_dir)?;
    }
    let base_bytes = confirmed_base
        .map(|base| seal_snapshot_bundle(base, keys))
        .transpose()?;
    for (id, r) in &merged.custom_themes {
        if old.custom_themes.get(id).map(|r| &r.value) != Some(&r.value) {
            atomic_write(
                &paths.themes_dir.join(&r.value.file_name),
                r.value.content.as_bytes(),
            )?;
        }
    }
    for (id, r) in &merged.hosts {
        if matches!(r.value.kind, SyncedNodeKind::Host(_))
            && old.hosts.get(id).map(|r| &r.value.secrets) != Some(&r.value.secrets)
        {
            credentials.put_payload(&host_secret_key(id), &r.value.secrets)?;
        }
    }
    for (id, r) in &merged.keychain {
        if old.keychain.get(id).map(|r| &r.value.secrets) != Some(&r.value.secrets) {
            credentials.put_payload(&keychain_secret_key(id), &r.value.secrets)?;
        }
    }

    let expanded: BTreeMap<_, _> = workspace
        .hosts
        .nodes
        .iter()
        .filter_map(|node| match &node.kind {
            HostNodeKind::Folder(f) => Some((&node.id, f.expanded)),
            _ => None,
        })
        .collect();
    let hosts = HostTree {
        nodes: in_local_order(
            &merged.hosts,
            workspace.hosts.nodes.iter().map(|n| n.id.as_str()),
        )
        .into_iter()
        .map(|r| HostNode {
            id: r.id.clone(),
            parent_id: r.value.parent_id.clone(),
            name: r.value.name.clone(),
            kind: match &r.value.kind {
                SyncedNodeKind::Folder => HostNodeKind::Folder(HostFolder {
                    expanded: expanded.get(&r.id).copied().unwrap_or(true),
                }),
                SyncedNodeKind::Host(cfg) => HostNodeKind::Host(cfg.clone()),
            },
        })
        .collect(),
    };
    let keychain = in_local_order(
        &merged.keychain,
        workspace.keychain.iter().map(|k| k.id.as_str()),
    )
    .into_iter()
    .map(|r| r.value.entry.clone())
    .collect();
    let mut snippets = workspace.snippets.clone();
    // A restore can explicitly select snippets even when routine sync excludes them.
    let apply_snippets = config.scopes.snippets || merged.snippets != old.snippets;
    if apply_snippets {
        canonicalize_legacy_starter_snippets(&mut snippets);
        snippets = in_local_order(&merged.snippets, snippets.iter().map(|s| s.id.as_str()))
            .into_iter()
            .map(|r| r.value.clone())
            .collect();
    }
    let mut settings = workspace.settings.clone();
    let mut next = LocalSyncMeta {
        vault_id: Some(vault_id.into()),
        last_commit_id: confirmed_base
            .map(|b| b.commit_id.clone())
            .or_else(|| meta.last_commit_id.clone()),
        last_revision: confirmed_base.map_or(meta.last_revision, |b| b.revision),
        item_stamps: BTreeMap::from([
            (EntityKind::Host, stamps(&merged.hosts)?),
            (EntityKind::Keychain, stamps(&merged.keychain)?),
            (EntityKind::Snippet, stamps(&merged.snippets)?),
            (EntityKind::CustomTheme, stamps(&merged.custom_themes)?),
        ]),
        tombstones: merged.tombstones.clone(),
        ..Default::default()
    };
    if let Some(r) = &merged.settings {
        if config.scopes.settings_themes || merged.settings != old.settings {
            r.value.apply_to_local(&mut settings);
        }
        next.preserved_other_os_shortcuts
            .clone_from(r.value.other_os_shortcuts());
        next.settings_stamp = Some(ItemSyncStamp::for_value(
            &r.value,
            &r.updated_by,
            r.updated_at_ms,
            None,
        )?);
    } else if full_rollback || old.settings.is_some() {
        SyncableSettings::from_local(&AppSettings::default(), &BTreeMap::new())
            .apply_to_local(&mut settings);
    }
    let snapshot = WorkspaceSnapshot {
        hosts,
        keychain,
        snippets,
        snippets_initialized: workspace.snippets_initialized || apply_snippets,
        settings,
        recent_host_ids: workspace.recent_host_ids.clone(),
    };
    let mut bound_config = config.clone();
    bound_config.vault_id.clone_from(&next.vault_id);
    let mut batch = vec![
        (KEY_HOSTS, serde_json::to_vec(&snapshot.hosts)?),
        (KEY_KEYCHAIN, serde_json::to_vec(&snapshot.keychain)?),
        (KEY_SNIPPETS, serde_json::to_vec(&snapshot.snippets)?),
        (KEY_SETTINGS, serde_json::to_vec(&snapshot.settings)?),
        (KEY_SYNC_CONFIG, serde_json::to_vec(&bound_config)?),
        (KEY_SYNC_META, serde_json::to_vec(&next)?),
    ];
    if let Some(profiles) = profiles {
        batch.push((KEY_SYNC_PROFILES, serde_json::to_vec(profiles)?));
    }
    // Install the confirmed envelope before publishing its commit ID in redb.
    if let Some(bytes) = base_bytes {
        atomic_write(&paths.sync_dir.join("base_snapshot.mica.enc"), &bytes)?;
    }
    let ops: Vec<_> = batch
        .iter()
        .map(|(k, v)| {
            (
                *k,
                (*k != KEY_SNIPPETS || snapshot.snippets_initialized).then_some(v.as_slice()),
            )
        })
        .collect();
    store.commit_kv_batch(&ops)?;
    *meta = next;

    let cleanup_err = remove_obsolete_assets(old, merged, credentials, &paths.themes_dir)
        .context("工作区数据已提交，但清理已移除的本地凭据或旧主题文件失败")
        .err();
    Ok((snapshot, cleanup_err))
}

fn remove_obsolete_assets(
    old: &SyncVaultPayload,
    merged: &SyncVaultPayload,
    credentials: &dyn CredentialStore,
    themes_dir: &Path,
) -> Result<()> {
    for (id, r) in &old.hosts {
        if matches!(r.value.kind, SyncedNodeKind::Host(_))
            && !merged
                .hosts
                .get(id)
                .is_some_and(|r| matches!(r.value.kind, SyncedNodeKind::Host(_)))
        {
            credentials
                .delete(&host_secret_key(id))
                .with_context(|| format!("removing host credential {id}"))?;
        }
    }
    for id in old
        .keychain
        .keys()
        .filter(|id| !merged.keychain.contains_key(*id))
    {
        credentials
            .delete(&keychain_secret_key(id))
            .with_context(|| format!("removing keychain credential {id}"))?;
    }
    for (id, previous) in &old.custom_themes {
        let old_name = &previous.value.file_name;
        if let Some(replacement) = merged.custom_themes.get(id) {
            if replacement.value.file_name == *old_name {
                continue;
            }
            // Only a case-sensitive directory can contain both spellings after rename.
            let names = fs::read_dir(themes_dir)?
                .map(|e| e.map(|e| e.file_name()))
                .collect::<std::io::Result<BTreeSet<_>>>()?;
            if !names.contains(std::ffi::OsStr::new(old_name))
                || !names.contains(std::ffi::OsStr::new(&replacement.value.file_name))
            {
                continue;
            }
        }
        remove_theme(&themes_dir.join(old_name))
            .with_context(|| format!("removing theme {old_name}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        EncryptedFileCredentialStore, KeychainKind, MemoryCredentialStore, SecretPayload,
        SshHostConfig,
    };
    use crate::sync::crypto::{MasterSyncKey, open_snapshot_bundle};
    use crate::sync::merge::merge_vault_payloads;

    struct TestDir(AppPaths);
    impl TestDir {
        fn new() -> Self {
            Self(
                AppPaths::from_root(
                    std::env::temp_dir().join(format!("mica-sync-test-{}", Uuid::new_v4())),
                )
                .unwrap(),
            )
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0.root_dir).unwrap();
        }
    }

    #[test]
    fn profile_migration_preserves_existing_slots_and_reports_unreadable_storage() {
        use crate::domain::{sync_backend_secret_key, sync_backend_secret_key_for};
        use crate::sync::engine::delete_backend_secret_for;

        let dir = TestDir::new();
        let store = WorkspaceStore::open(&dir.0.db_path).unwrap();
        let credentials = MemoryCredentialStore::default();
        let config = SyncConfig::default();
        let load = |active| load_or_migrate_sync_profiles(&store, &credentials, active);
        assert!(load(&config).unwrap().by_provider.is_empty());

        let legacy = SyncBackendSecret::password("legacy");
        credentials
            .put_raw(
                sync_backend_secret_key(),
                &serde_json::to_string(&legacy).unwrap(),
            )
            .unwrap();
        let current = SyncBackendSecret::password("updated");
        save_backend_secret_for(&credentials, config.provider, &current).unwrap();
        let mut profiles = load(&config).unwrap();
        assert_eq!(
            profiles
                .get(config.provider)
                .unwrap()
                .apply_to_config(&config),
            config
        );
        assert!(
            cached_backend_secret_for(&credentials, config.provider, true).unwrap()
                == Some(current)
        );

        let other = SyncConfig {
            bucket: "bucket".into(),
            ..config.reset_for_provider(SyncProviderKind::GenericS3)
        };
        profiles.upsert_from_config(&other);
        profiles.remove(config.provider);
        store.write_kv_json(KEY_SYNC_PROFILES, &profiles).unwrap();
        let bound = SyncConfig {
            enabled: true,
            ..config.clone()
        };
        assert_eq!(load(&bound).unwrap().by_provider.len(), 2);

        delete_backend_secret_for(&credentials, config.provider, false).unwrap();
        assert!(
            cached_backend_secret_for(&credentials, config.provider, false)
                .unwrap()
                .is_none()
        );
        assert!(
            cached_backend_secret_for(&credentials, config.provider, true).unwrap() == Some(legacy)
        );
        let slot = sync_backend_secret_key_for(config.provider.storage_key());
        credentials.put_raw(&slot, "invalid JSON").unwrap();
        assert!(cached_backend_secret_for(&credentials, config.provider, true).is_err());
        delete_backend_secret_for(&credentials, config.provider, true).unwrap();
        assert!(
            cached_backend_secret_for(&credentials, config.provider, true)
                .unwrap()
                .is_none()
        );
        store
            .commit_kv_batch(&[(KEY_SYNC_PROFILES, Some(b"invalid JSON"))])
            .unwrap();
        assert!(load(&config).is_err());
    }

    fn extract(
        ws: &WorkspaceSnapshot,
        credentials: &dyn CredentialStore,
        paths: &AppPaths,
        meta: &mut LocalSyncMeta,
        time: i64,
    ) -> Result<LocalSyncState> {
        extract_local_sync_state(
            &ws.hosts,
            &ws.keychain,
            &ws.snippets,
            &ws.settings,
            ws.snippets_initialized,
            credentials,
            paths,
            meta,
            "local",
            time,
        )
    }

    fn bundle(id: &str, revision: u64, payload: SyncVaultPayload) -> SyncSnapshotBundle {
        SyncSnapshotBundle {
            schema_version: SCHEMA_VERSION,
            vault_id: "v".into(),
            commit_id: id.into(),
            revision,
            parent_commit_ids: vec![],
            created_at_ms: 30,
            device_id: "remote".into(),
            device_name: "remote".into(),
            payload,
        }
    }

    fn backup(paths: &AppPaths, keys: &SyncSubkeys, tag: &str) -> SyncSnapshotBundle {
        let entries: Vec<_> = fs::read_dir(&paths.sync_backups_dir)
            .unwrap()
            .map(Result::unwrap)
            .filter(|e| e.file_name().to_str().unwrap().starts_with(tag))
            .collect();
        assert_eq!(entries.len(), 1);
        let bytes = fs::read(entries[0].path()).unwrap();
        open_snapshot_bundle(&bytes, keys, "v", None).unwrap()
    }

    fn password(value: &str) -> SecretPayload {
        SecretPayload {
            password: Some(value.into()),
            private_key_pem: None,
            passphrase: None,
            proxy_password: None,
        }
    }

    #[test]
    fn extraction_tracks_deletion_revival_and_ignores_local_ui_state() {
        let dir = TestDir::new();
        let credentials = MemoryCredentialStore::default();
        let mut ws = WorkspaceSnapshot {
            snippets: default_starter_snippets(),
            ..Default::default()
        };
        let mut meta = LocalSyncMeta::default();
        assert!(
            extract(&ws, &credentials, &dir.0, &mut meta, 1)
                .unwrap()
                .is_clean_install
        );
        ws.snippets_initialized = true;
        for s in &mut ws.snippets {
            s.id = Uuid::new_v4().to_string();
        }
        assert!(
            extract(&ws, &credentials, &dir.0, &mut meta, 2)
                .unwrap()
                .is_clean_install
        );
        ws.snippets.clear();
        assert!(
            !extract(&ws, &credentials, &dir.0, &mut meta, 3)
                .unwrap()
                .is_clean_install
        );
        let mut folder = HostNode::new_folder("group", None);
        folder.id = "folder".into();
        ws.hosts.upsert(folder);
        let first = extract(&ws, &credentials, &dir.0, &mut meta, 4).unwrap();
        ws.hosts.toggle_folder_expanded("folder");
        ws.settings.font_size = 31.;
        ws.settings.debug_logging = true;
        let toggled = extract(&ws, &credentials, &dir.0, &mut meta, 5).unwrap();
        assert_eq!(first.payload, toggled.payload);
        let folder = ws.hosts.nodes.pop().unwrap();
        extract(&ws, &credentials, &dir.0, &mut meta, 6).unwrap();
        let deleted = extract(&ws, &credentials, &dir.0, &mut meta, 7).unwrap();
        assert_eq!(deleted.payload.tombstones["host:folder"].deleted_at_ms, 6);
        ws.hosts.upsert(folder);
        let revived = extract(&ws, &credentials, &dir.0, &mut meta, 8).unwrap();
        assert_eq!(revived.payload.hosts["folder"].updated_at_ms, 8);
        assert!(!revived.payload.tombstones.contains_key("host:folder"));
        let mut host = HostNode::new_host("new", None, Default::default());
        host.id = "bad".into();
        credentials
            .put_raw(&host_secret_key("bad"), "invalid JSON")
            .unwrap();
        ws.hosts.upsert(host);
        let old = meta.clone();
        assert!(extract(&ws, &credentials, &dir.0, &mut meta, 9).is_err());
        assert_eq!(meta, old);
    }

    #[test]
    fn theme_names_and_shortcut_slots_survive_cross_platform_projection() {
        assert_eq!(canonical_theme_sync_id("Foo.配色").unwrap(), "foo.配色");
        assert_eq!(canonical_theme_sync_id("foo..conf").unwrap(), "foo..conf");
        for name in ["", ".", "..", "../foo", "foo\\bar", "a\0b", "C:foo"] {
            assert!(canonical_theme_sync_id(name).is_err(), "{name:?}");
        }
        let mut local = AppSettings {
            font_size: 28.,
            debug_logging: true,
            ..Default::default()
        };
        local.shortcuts.set(ShortcutAction::Copy, None);
        let other = BTreeMap::from([(ShortcutAction::Paste, None)]);
        let synced = SyncableSettings::from_local(&local, &other);
        assert_eq!(synced.other_os_shortcuts(), &other);
        let mut target = AppSettings {
            font_size: 22.,
            ..Default::default()
        };
        synced.apply_to_local(&mut target);
        assert_eq!(target.shortcuts, local.shortcuts);
        assert_eq!(target.font_size, 22.);
        assert!(!target.debug_logging);
        assert_eq!(
            SyncableSettings::from_local(&target, synced.other_os_shortcuts()),
            synced
        );
    }

    #[test]
    fn case_colliding_themes_report_both_as_one_conflicting_sync_id() {
        let themes = ["Foo.conf", "foo.conf"].map(|name| {
            Ok((
                canonical_theme_sync_id(name)?,
                CustomThemeBlob {
                    file_name: name.into(),
                    content: name.into(),
                },
            ))
        });
        let err = extract_records(
            themes,
            EntityKind::CustomTheme,
            &mut LocalSyncMeta::default(),
            "D",
            1,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("duplicate sync entity custom_theme:foo.conf")
        );
    }

    #[test]
    fn offline_password_conflict_backs_up_before_commit_and_reopens_without_plaintext() {
        let dir = TestDir::new();
        let paths = &dir.0;
        let store = WorkspaceStore::open(&paths.db_path).unwrap();
        let credentials = EncryptedFileCredentialStore::new(&paths.secrets_dir);
        let keys = SyncSubkeys::derive(&MasterSyncKey::from_hex(&"42".repeat(32)).unwrap(), "v");
        let mut cfg = SyncConfig {
            device_id: "local".into(),
            vault_id: Some("v".into()),
            ..Default::default()
        };
        cfg.scopes.snippets = false;
        let mut ws = store.load_snapshot().unwrap();
        let mut folder = HostNode::new_folder("folder", None);
        folder.id = "folder".into();
        ws.hosts.upsert(folder);
        ws.hosts.toggle_folder_expanded("folder");
        let mut host =
            HostNode::new_host("server", Some("folder".into()), SshHostConfig::default());
        host.id = "H".into();
        ws.hosts.upsert(host);
        let mut key = KeychainEntry::new("K", KeychainKind::SshKey, "", "");
        key.id = "K".into();
        ws.keychain.push(key);
        ws.settings.font_size = 27.;
        store.save_hosts(&ws.hosts).unwrap();
        store.save_keychain(&ws.keychain).unwrap();
        store.save_settings(&ws.settings).unwrap();
        store.save_recent_hosts(&["H".into()]).unwrap();
        fs::create_dir(&paths.themes_dir).unwrap();
        fs::write(paths.themes_dir.join("Foo.conf"), "original").unwrap();
        fs::write(paths.themes_dir.join("gone.conf"), "gone").unwrap();
        let (original, local_pw, remote_pw, pem) = (
            "base-secret-552",
            "local-offline-secret-915",
            "remote-offline-secret-218",
            "PRIVATE-KEY-DATA-936",
        );
        credentials
            .put_payload(&host_secret_key("H"), &password(original))
            .unwrap();
        credentials
            .put_payload(
                &keychain_secret_key("K"),
                &SecretPayload {
                    private_key_pem: Some(pem.into()),
                    password: None,
                    passphrase: None,
                    proxy_password: None,
                },
            )
            .unwrap();
        let mut meta = LocalSyncMeta {
            preserved_other_os_shortcuts: BTreeMap::from([(ShortcutAction::Paste, None)]),
            ..Default::default()
        };
        let first = extract(&ws, &credentials, paths, &mut meta, 10).unwrap();
        let base = bundle("base", 1, first.payload.clone());
        let paired = merge_vault_payloads(
            None,
            &first.payload,
            &base.payload,
            &cfg.scopes,
            first.is_clean_install,
            11,
        );
        let (ws, cleanup_err) = apply_merged_payload_to_local(
            &store,
            paths,
            &credentials,
            &ws,
            &first,
            &paired,
            &cfg,
            None,
            &mut meta,
            &keys,
            Some(&base),
            false,
            11,
        )
        .unwrap();
        assert!(cleanup_err.is_none());
        assert_eq!(
            backup(paths, &keys, "pre-first-sync").payload,
            first.payload
        );
        credentials
            .put_payload(&host_secret_key("H"), &password(local_pw))
            .unwrap();
        let local = extract(&ws, &credentials, paths, &mut meta, 20).unwrap();
        let mut remote = base.payload.clone();
        let h = remote.hosts.get_mut("H").unwrap();
        h.updated_at_ms = 30;
        h.updated_by = "remote".into();
        h.value.secrets = password(remote_pw);
        let mut new_folder = remote.hosts["folder"].clone();
        new_folder.id = "new-folder".into();
        remote.hosts.insert(new_folder.id.clone(), new_folder);
        remote.keychain.remove("K");
        remote.custom_themes.remove("gone.conf");
        for (kind, id) in [
            (EntityKind::Keychain, "K"),
            (EntityKind::CustomTheme, "gone.conf"),
        ] {
            remote.tombstones.insert(
                kind.key(id),
                Tombstone {
                    kind,
                    id: id.into(),
                    deleted_at_ms: 30,
                    deleted_by: "remote".into(),
                },
            );
        }
        let theme = &mut remote.custom_themes.get_mut("foo.conf").unwrap().value;
        theme.file_name = "foo.conf".into();
        theme.content = "new theme".into();
        // This category is remote-only on this device.
        remote.snippets.clear();
        let remote = bundle("head", 2, remote);
        let merged = merge_vault_payloads(
            Some(&base.payload),
            &local.payload,
            &remote.payload,
            &cfg.scopes,
            false,
            31,
        );
        assert!(merged.overwrote_unpushed_local && !merged.needs_push);
        let (_, cleanup_err) = apply_merged_payload_to_local(
            &store,
            paths,
            &credentials,
            &ws,
            &local,
            &merged,
            &cfg,
            None,
            &mut meta,
            &keys,
            Some(&remote),
            false,
            31,
        )
        .unwrap();
        assert!(cleanup_err.is_none());
        drop(store);
        drop(credentials);
        let persisted = fs::read(&paths.db_path).unwrap();
        for secret in [original, local_pw, remote_pw, pem] {
            assert!(
                !persisted
                    .windows(secret.len())
                    .any(|w| w == secret.as_bytes())
            );
        }
        let guard = backup(paths, &keys, "conflict-guard");
        assert_eq!(guard.payload, local.payload);
        assert_eq!(
            guard.payload.hosts["H"].value.secrets.password.as_deref(),
            Some(local_pw)
        );
        let encrypted = fs::read(paths.sync_dir.join("base_snapshot.mica.enc")).unwrap();
        assert_eq!(
            open_snapshot_bundle(&encrypted, &keys, "v", Some("head")).unwrap(),
            remote
        );
        let store = WorkspaceStore::open(&paths.db_path).unwrap();
        assert_eq!(
            store
                .read_kv_json::<SyncConfig>(KEY_SYNC_CONFIG)
                .unwrap()
                .unwrap(),
            cfg
        );
        assert_eq!(
            store
                .read_kv_json::<LocalSyncMeta>(KEY_SYNC_META)
                .unwrap()
                .unwrap(),
            meta
        );
        assert_eq!(meta.last_revision, 2);
        assert_eq!(meta.last_commit_id.as_deref(), Some("head"));
        let ws = store.load_snapshot().unwrap();
        assert_eq!(ws.recent_host_ids, ["H"]);
        assert_eq!(ws.settings.font_size, 27.);
        assert!(!ws.snippets_initialized);
        assert_eq!(
            ws.hosts.get("folder").unwrap().kind,
            HostNodeKind::Folder(HostFolder { expanded: false })
        );
        assert_eq!(
            ws.hosts.get("new-folder").unwrap().kind,
            HostNodeKind::Folder(HostFolder { expanded: true })
        );
        let credentials = EncryptedFileCredentialStore::new(&paths.secrets_dir);
        assert_eq!(
            credentials.get_payload(&host_secret_key("H")).unwrap(),
            Some(password(remote_pw))
        );
        assert!(
            credentials
                .get_raw(&keychain_secret_key("K"))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            fs::read_to_string(paths.themes_dir.join("foo.conf")).unwrap(),
            "new theme"
        );
        assert_eq!(fs::read_dir(&paths.themes_dir).unwrap().count(), 1);
        assert_eq!(
            extract(&ws, &credentials, paths, &mut meta, 100)
                .unwrap()
                .payload,
            merged.local_merged
        );
    }

    #[test]
    fn failed_protection_backup_leaves_workspace_and_credentials_intact() {
        let dir = TestDir::new();
        let paths = &dir.0;
        let store = WorkspaceStore::open(&paths.db_path).unwrap();
        let credentials = MemoryCredentialStore::default();
        let keys = SyncSubkeys::derive(&MasterSyncKey::from_hex(&"10".repeat(32)).unwrap(), "v");
        let cfg = SyncConfig {
            vault_id: Some("v".into()),
            scopes: SyncScopeConfig {
                snippets: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ws = store.load_snapshot().unwrap();
        ws.hosts
            .upsert(HostNode::new_host("keep", None, Default::default()));
        store.save_hosts(&ws.hosts).unwrap();
        let key = host_secret_key(&ws.hosts.nodes[0].id);
        let secret = password("preserved-secret");
        credentials.put_payload(&key, &secret).unwrap();
        let mut meta = LocalSyncMeta::default();
        let local = extract(&ws, &credentials, paths, &mut meta, 1).unwrap();
        let base = bundle("reset", 2, SyncVaultPayload::default());
        let reset = merge_vault_payloads(
            Some(&local.payload),
            &local.payload,
            &base.payload,
            &SyncScopeConfig::default(),
            false,
            2,
        );
        fs::write(&paths.sync_backups_dir, b"occupied").unwrap();
        assert!(
            apply_merged_payload_to_local(
                &store,
                paths,
                &credentials,
                &ws,
                &local,
                &reset,
                &cfg,
                None,
                &mut meta,
                &keys,
                Some(&base),
                true,
                2
            )
            .is_err()
        );
        assert_eq!(credentials.get_payload(&key).unwrap(), Some(secret));
        assert_eq!(store.load_snapshot().unwrap().hosts, ws.hosts);
        assert!(
            store
                .read_kv_json::<LocalSyncMeta>(KEY_SYNC_META)
                .unwrap()
                .is_none()
        );
        assert!(meta.last_commit_id.is_none());
        fs::remove_file(&paths.sync_backups_dir).unwrap();
        let (_, cleanup_err) = apply_merged_payload_to_local(
            &store,
            paths,
            &credentials,
            &ws,
            &local,
            &reset,
            &cfg,
            None,
            &mut meta,
            &keys,
            Some(&base),
            true,
            3,
        )
        .unwrap();
        assert!(cleanup_err.is_none());
        assert_eq!(backup(paths, &keys, "pre-rollback").payload, local.payload);
        assert!(credentials.get_raw(&key).unwrap().is_none());
        let restored = store.load_snapshot().unwrap();
        assert!(restored.hosts.nodes.is_empty());
        assert!(restored.snippets_initialized && restored.snippets.is_empty());
    }

    #[test]
    fn cleanup_error_identifies_the_committed_workspace_and_allows_retry() {
        let dir = TestDir::new();
        let paths = &dir.0;
        let store = WorkspaceStore::open(&paths.db_path).unwrap();
        let ws = store.load_snapshot().unwrap();
        let credentials = MemoryCredentialStore::default();
        let keys = SyncSubkeys::derive(&MasterSyncKey::from_hex(&"18".repeat(32)).unwrap(), "v");
        let cfg = SyncConfig {
            vault_id: Some("v".into()),
            ..Default::default()
        };
        let mut meta = LocalSyncMeta {
            last_commit_id: Some("previous".into()),
            ..Default::default()
        };
        fs::create_dir(&paths.themes_dir).unwrap();
        let name = paths.themes_dir.join("removed.conf");
        fs::write(&name, "old").unwrap();
        let local = extract(&ws, &credentials, paths, &mut meta, 1).unwrap();
        let mut next = local.payload.clone();
        next.custom_themes.clear();
        next.snippets.clear();
        let head = bundle("confirmed", 2, next);
        let outcome = merge_vault_payloads(
            Some(&local.payload),
            &local.payload,
            &head.payload,
            &cfg.scopes,
            false,
            2,
        );
        fs::remove_file(&name).unwrap();
        fs::create_dir(&name).unwrap();
        let apply = |meta: &mut LocalSyncMeta| {
            apply_merged_payload_to_local(
                &store,
                paths,
                &credentials,
                &ws,
                &local,
                &outcome,
                &cfg,
                None,
                meta,
                &keys,
                Some(&head),
                false,
                2,
            )
        };
        let (committed, cleanup_err) = apply(&mut meta).unwrap();
        assert!(
            cleanup_err
                .unwrap()
                .to_string()
                .contains("工作区数据已提交")
        );
        assert!(!ws.snippets.is_empty() && committed.snippets.is_empty());
        assert_eq!(store.load_snapshot().unwrap().snippets, committed.snippets);
        assert_eq!(
            store.read_kv_json::<LocalSyncMeta>(KEY_SYNC_META).unwrap(),
            Some(meta.clone())
        );
        assert_eq!(meta.last_commit_id.as_deref(), Some("confirmed"));
        fs::remove_dir(&name).unwrap();
        fs::write(&name, "old").unwrap();
        assert!(apply(&mut meta).unwrap().1.is_none());
        assert!(!name.exists());
    }

    #[test]
    fn retention_uses_modification_time_and_only_removes_snapshots() {
        let dir = TestDir::new();
        let backups = &dir.0.sync_backups_dir;
        fs::create_dir(backups).unwrap();
        fs::write(backups.join("notes.txt"), b"keep").unwrap();
        for age in 1..=22 {
            let file = fs::File::create(backups.join(format!("guard-{age}.mica.enc"))).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(age))
                .unwrap();
        }
        prune_backups(backups).unwrap();
        assert_eq!(fs::read_dir(backups).unwrap().count(), 21);
        assert!(backups.join("notes.txt").is_file() && backups.join("guard-3.mica.enc").is_file());
        assert!(
            !backups.join("guard-1.mica.enc").exists()
                && !backups.join("guard-2.mica.enc").exists()
        );
    }
}
