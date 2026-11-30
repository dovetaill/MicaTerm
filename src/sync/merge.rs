use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::Serialize;
use sha2::{Digest, Sha256};

use super::model::*;
use crate::domain::KeychainKind;

#[derive(Debug, PartialEq, Eq)]
pub struct MergeOutcome {
    pub local_merged: SyncVaultPayload,
    pub remote_next: SyncVaultPayload,
    pub needs_push: bool,
    pub overwrote_unpushed_local: bool,
}

#[derive(PartialEq, Eq)]
enum State<'a, T> {
    Absent,
    Alive(&'a SyncedRecord<T>),
    Deleted(&'a Tombstone),
}

impl<'a, T: Eq + Serialize> State<'a, T> {
    fn new(record: Option<&'a SyncedRecord<T>>, tomb: Option<&'a Tombstone>) -> Self {
        match (record, tomb) {
            (Some(r), Some(t))
                if (t.deleted_at_ms, &t.deleted_by) >= (r.updated_at_ms, &r.updated_by) =>
            {
                Self::Deleted(t)
            }
            (Some(r), _) => Self::Alive(r),
            (None, Some(t)) => Self::Deleted(t),
            (None, None) => Self::Absent,
        }
    }

    fn stamp(&self) -> Option<(i64, &str)> {
        match self {
            Self::Alive(r) => Some((r.updated_at_ms, &r.updated_by)),
            Self::Deleted(t) => Some((t.deleted_at_ms, &t.deleted_by)),
            Self::Absent => None,
        }
    }

    fn cmp(&self, other: &Self) -> Ordering {
        self.stamp()
            .cmp(&other.stamp())
            .then_with(|| match (self, other) {
                // A device can write two different values within one millisecond.
                // Give both peers the same tie break, regardless of which is local.
                (Self::Alive(a), Self::Alive(b)) => {
                    let bytes = |r: &SyncedRecord<T>| {
                        serde_json::to_vec(&r.value).expect("sync values serialize to JSON")
                    };
                    bytes(a).cmp(&bytes(b))
                }
                (Self::Deleted(_), Self::Alive(_)) => Ordering::Greater,
                (Self::Alive(_), Self::Deleted(_)) => Ordering::Less,
                _ => Ordering::Equal,
            })
    }
}

fn choose<'s, 'a, T: Eq + Serialize>(
    base: &State<'a, T>,
    local: &'s State<'a, T>,
    remote: &'s State<'a, T>,
    overwrote: &mut bool,
) -> &'s State<'a, T> {
    if local == remote || remote == base {
        local
    } else if local == base {
        remote
    } else if local.cmp(remote).is_lt() {
        *overwrote = true;
        remote
    } else {
        local
    }
}

fn conflict_copy<T: Clone + Serialize>(
    kind: EntityKind,
    loser: &SyncedRecord<T>,
    now_ms: i64,
) -> SyncedRecord<T> {
    // Give the same losing revision one UUIDv4-shaped ID on every peer and retry.
    let mut digest = Sha256::new();
    digest.update(b"mica-term-sync/v1/conflict-copy");
    serde_json::to_writer(&mut digest, &(kind, loser)).expect("sync records serialize to JSON");
    let bytes = digest.finalize()[..16]
        .try_into()
        .expect("SHA-256 contains 16 bytes");
    let id = uuid::Builder::from_random_bytes(bytes).into_uuid();
    SyncedRecord {
        id: id.to_string(),
        updated_at_ms: now_ms,
        ..loser.clone()
    }
}

// The same three input payloads and conflict flags serve every entity collection.
struct Merge<'a> {
    sides: [Option<&'a SyncVaultPayload>; 3], // base, local, remote
    tombstones: BTreeMap<String, Tombstone>,
    overwrote: bool,
}

impl Merge<'_> {
    fn records<T: Clone + Eq + Serialize>(
        &mut self,
        kind: EntityKind,
        records: fn(&SyncVaultPayload) -> &BTreeMap<String, SyncedRecord<T>>,
        copy_loser: impl Fn(&SyncedRecord<T>) -> Option<SyncedRecord<T>>,
    ) -> BTreeMap<String, SyncedRecord<T>> {
        let mut ids = BTreeSet::new();
        for side in self.sides.into_iter().flatten() {
            ids.extend(records(side).keys());
            ids.extend(
                side.tombstones
                    .values()
                    .filter(|t| t.kind == kind)
                    .map(|t| &t.id),
            );
        }
        let mut merged = BTreeMap::new();
        for &id in &ids {
            let key = kind.key(id);
            let [base, local, remote] = self.sides.map(|side| {
                State::new(
                    side.and_then(|p| records(p).get(id)),
                    side.and_then(|p| p.tombstones.get(&key)),
                )
            });
            let mut lost = false;
            let winner = choose(&base, &local, &remote, &mut lost);
            if self.sides[0].is_none()
                && let (State::Alive(a), State::Alive(b)) = (&local, &remote)
            {
                if a.value == b.value {
                    lost = false; // Only metadata differed.
                } else {
                    let loser = if winner == &local { b } else { a };
                    if let Some(copy) = copy_loser(loser) {
                        // A previous merge may already have materialized, edited or deleted
                        // this copy. Its own three-way state takes precedence.
                        if !ids.contains(&copy.id) {
                            merged.insert(copy.id.clone(), copy);
                        }
                        lost = true;
                    }
                }
            }
            self.overwrote |= lost;
            match winner {
                State::Alive(r) => {
                    merged.insert(id.clone(), (*r).clone());
                }
                State::Deleted(t) => {
                    self.tombstones.insert(key, (*t).clone());
                }
                State::Absent => {}
            }
        }
        merged
    }
}

pub(super) fn keep_disabled_scopes(
    mut merged: SyncVaultPayload,
    original: &SyncVaultPayload,
    scopes: &SyncScopeConfig,
) -> SyncVaultPayload {
    if !scopes.hosts {
        merged.hosts.clone_from(&original.hosts);
    }
    if !scopes.keychain {
        merged.keychain.clone_from(&original.keychain);
    }
    if !scopes.snippets {
        merged.snippets.clone_from(&original.snippets);
    }
    if !scopes.settings_themes {
        merged.settings.clone_from(&original.settings);
        merged.custom_themes.clone_from(&original.custom_themes);
    }
    let enabled = |t: &Tombstone| match t.kind {
        EntityKind::Host => scopes.hosts,
        EntityKind::Keychain => scopes.keychain,
        EntityKind::Snippet => scopes.snippets,
        EntityKind::CustomTheme => scopes.settings_themes,
    };
    merged.tombstones.retain(|_, t| enabled(t));
    merged.tombstones.extend(
        original
            .tombstones
            .iter()
            .filter(|(_, t)| !enabled(t))
            .map(|(k, t)| (k.clone(), t.clone())),
    );
    merged
}

pub fn merge_vault_payloads(
    base: Option<&SyncVaultPayload>,
    local: &SyncVaultPayload,
    remote: &SyncVaultPayload,
    scopes: &SyncScopeConfig,
    local_is_clean_install: bool,
    now_ms: i64,
) -> MergeOutcome {
    if base.is_none() && local_is_clean_install {
        let mut pulled = remote.clone();
        heal_vault_payload(&mut pulled);
        return MergeOutcome {
            local_merged: keep_disabled_scopes(pulled, local, scopes),
            remote_next: remote.clone(),
            needs_push: false,
            overwrote_unpushed_local: false,
        };
    }
    let mut merge = Merge {
        sides: [base, Some(local), Some(remote)],
        overwrote: false,
        tombstones: BTreeMap::new(),
    };
    let mut merged = SyncVaultPayload::default();
    if scopes.hosts {
        merged.hosts = merge.records(
            EntityKind::Host,
            |p| &p.hosts,
            |loser| {
                if matches!(loser.value.kind, SyncedNodeKind::Folder) {
                    return None;
                }
                let mut copy = conflict_copy(EntityKind::Host, loser, now_ms);
                copy.value.name.push_str(" (同步副本)");
                Some(copy)
            },
        );
    }
    if scopes.keychain {
        merged.keychain = merge.records(EntityKind::Keychain, |p| &p.keychain, |_| None);
    }
    if scopes.snippets {
        merged.snippets = merge.records(
            EntityKind::Snippet,
            |p| &p.snippets,
            |loser| {
                let mut copy = conflict_copy(EntityKind::Snippet, loser, now_ms);
                copy.value.id.clone_from(&copy.id);
                copy.value.title.push_str(" (同步副本)");
                Some(copy)
            },
        );
    }
    if scopes.settings_themes {
        merged.custom_themes =
            merge.records(EntityKind::CustomTheme, |p| &p.custom_themes, |_| None);
        let [b, l, r] = merge
            .sides
            .map(|p| State::new(p.and_then(|p| p.settings.as_ref()), None));
        let mut lost = false;
        if let State::Alive(settings) = choose(&b, &l, &r, &mut lost) {
            merged.settings = Some((*settings).clone());
        }
        if base.is_none()
            && let (State::Alive(a), State::Alive(b)) = (l, r)
            && a.value == b.value
        {
            lost = false;
        }
        merge.overwrote |= lost;
    }
    merged.tombstones = merge.tombstones;
    heal_vault_payload(&mut merged);
    let local_merged = keep_disabled_scopes(merged.clone(), local, scopes);
    let remote_next = keep_disabled_scopes(merged, remote, scopes);
    MergeOutcome {
        needs_push: remote_next != *remote,
        local_merged,
        remote_next,
        overwrote_unpushed_local: merge.overwrote,
    }
}

pub fn heal_vault_payload(payload: &mut SyncVaultPayload) {
    let folders: BTreeSet<_> = payload
        .hosts
        .iter()
        .filter(|(_, r)| matches!(r.value.kind, SyncedNodeKind::Folder))
        .map(|(id, _)| id.clone())
        .collect();
    for record in payload.hosts.values_mut() {
        if record
            .value
            .parent_id
            .as_ref()
            .is_some_and(|p| !folders.contains(p))
        {
            record.value.parent_id = None;
        }
    }
    let mut visited = HashSet::new();
    let mut cuts = Vec::new();
    for start in &folders {
        let mut path: Vec<&str> = Vec::new();
        let mut next = Some(start.as_str());
        while let Some(id) = next {
            if !visited.insert(id) {
                if let Some(i) = path.iter().position(|node| *node == id) {
                    cuts.push((*path[i..].iter().min().expect("cycle contains id")).to_owned());
                }
                break;
            }
            path.push(id);
            next = payload.hosts[id].value.parent_id.as_deref();
        }
    }
    for id in cuts {
        payload
            .hosts
            .get_mut(&id)
            .expect("cycle member")
            .value
            .parent_id = None;
    }
    let ssh_keys: BTreeSet<_> = payload
        .keychain
        .iter()
        .filter(|(_, r)| r.value.entry.kind == KeychainKind::SshKey)
        .map(|(id, _)| id.clone())
        .collect();
    for record in payload.keychain.values_mut() {
        if record
            .value
            .entry
            .key_id
            .as_ref()
            .is_some_and(|id| !ssh_keys.contains(id))
        {
            record.value.entry.key_id = None;
        }
    }
}

fn restore_records<T: Clone>(
    current: &mut BTreeMap<String, SyncedRecord<T>>,
    snapshot: &BTreeMap<String, SyncedRecord<T>>,
    tombstones: &mut BTreeMap<String, Tombstone>,
    kind: EntityKind,
    actor: &str,
    now_ms: i64,
) -> usize {
    let mut count = 0;
    for (id, record) in snapshot {
        if let std::collections::btree_map::Entry::Vacant(entry) = current.entry(id.clone()) {
            let mut restored = record.clone();
            restored.updated_at_ms = now_ms;
            restored.updated_by = actor.into();
            entry.insert(restored);
            tombstones.remove(&kind.key(id));
            count += 1;
        }
    }
    count
}

pub fn merge_restore_missing_items(
    current: &SyncVaultPayload,
    snapshot: &SyncVaultPayload,
    scopes: &SyncScopeConfig,
    actor_device_id: &str,
    now_ms: i64,
) -> (SyncVaultPayload, usize) {
    let mut restored = current.clone();
    let mut count = 0;
    let tombs = &mut restored.tombstones;
    if scopes.hosts {
        count += restore_records(
            &mut restored.hosts,
            &snapshot.hosts,
            tombs,
            EntityKind::Host,
            actor_device_id,
            now_ms,
        );
    }
    if scopes.keychain {
        count += restore_records(
            &mut restored.keychain,
            &snapshot.keychain,
            tombs,
            EntityKind::Keychain,
            actor_device_id,
            now_ms,
        );
    }
    if scopes.snippets {
        count += restore_records(
            &mut restored.snippets,
            &snapshot.snippets,
            tombs,
            EntityKind::Snippet,
            actor_device_id,
            now_ms,
        );
    }
    if scopes.settings_themes {
        count += restore_records(
            &mut restored.custom_themes,
            &snapshot.custom_themes,
            tombs,
            EntityKind::CustomTheme,
            actor_device_id,
            now_ms,
        );
        if restored.settings.is_none()
            && let Some(mut settings) = snapshot.settings.clone()
        {
            settings.updated_at_ms = now_ms;
            settings.updated_by = actor_device_id.into();
            restored.settings = Some(settings);
            count += 1;
        }
    }
    heal_vault_payload(&mut restored);
    (keep_disabled_scopes(restored, current, scopes), count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{KeychainEntry, SecretPayload, SnippetItem, SshHostConfig};
    use crate::storage::store::default_starter_snippets;

    fn record<T>(id: &str, time: i64, actor: &str, value: T) -> SyncedRecord<T> {
        SyncedRecord {
            id: id.into(),
            updated_at_ms: time,
            updated_by: actor.into(),
            value,
        }
    }

    fn node(p: &mut SyncVaultPayload, id: &str, parent: Option<&str>, folder: bool) {
        let kind = if folder {
            SyncedNodeKind::Folder
        } else {
            SyncedNodeKind::Host(Box::new(SshHostConfig::default()))
        };
        p.hosts.insert(
            id.into(),
            record(
                id,
                10,
                "A",
                HostRecord {
                    kind,
                    parent_id: parent.map(str::to_owned),
                    name: id.into(),
                    secrets: SecretPayload::default(),
                },
            ),
        );
    }

    fn key(p: &mut SyncVaultPayload, id: &str, kind: KeychainKind, key_id: Option<&str>) {
        let mut entry = KeychainEntry::new(id, kind, "", "");
        entry.id = id.into();
        entry.key_id = key_id.map(str::to_owned);
        p.keychain.insert(
            id.into(),
            record(
                id,
                10,
                "A",
                KeychainRecord {
                    entry,
                    secrets: Default::default(),
                },
            ),
        );
    }

    fn tomb(p: &mut SyncVaultPayload, kind: EntityKind, id: &str, time: i64) {
        p.tombstones.insert(
            kind.key(id),
            Tombstone {
                kind,
                id: id.into(),
                deleted_at_ms: time,
                deleted_by: "T".into(),
            },
        );
    }

    #[test]
    fn fresh_install_only_pulls_and_two_established_devices_take_the_union() {
        let mut local = SyncVaultPayload::default();
        for item in default_starter_snippets() {
            local.snippets.insert(
                item.id.clone(),
                record(&item.id.clone(), 100, "fresh", item),
            );
        }
        let mut remote = local.clone();
        node(&mut remote, "B", None, false);
        key(&mut remote, "K", KeychainKind::SshKey, None);
        let pull = merge_vault_payloads(None, &local, &remote, &Default::default(), true, 200);
        assert_eq!(pull.local_merged, remote);
        assert_eq!(pull.local_merged.snippets.len(), 3);
        assert!(!pull.needs_push && !pull.overwrote_unpushed_local);

        node(&mut local, "P", None, true);
        node(&mut local, "A", Some("P"), false);
        let union = merge_vault_payloads(None, &local, &remote, &Default::default(), false, 200);
        assert_eq!(union.remote_next, union.local_merged);
        assert_eq!(
            union
                .remote_next
                .hosts
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["A", "B", "P"]
        );
        assert_eq!(union.remote_next.keychain, remote.keychain);
        assert!(union.needs_push && !union.overwrote_unpushed_local);
    }

    #[test]
    fn first_conflicts_keep_both_host_secrets_and_snippet_commands() {
        let mut local = SyncVaultPayload::default();
        node(&mut local, "H", None, false);
        node(&mut local, "F", None, true);
        local.hosts.get_mut("H").unwrap().value.secrets.password = Some("first".into());
        let snippet = SnippetItem {
            id: "S".into(),
            title: "Run".into(),
            group: "cmd".into(),
            command: "one".into(),
            auto_enter: true,
        };
        local
            .snippets
            .insert("S".into(), record("S", 10, "A", snippet));
        let mut remote = local.clone();
        for r in remote.hosts.values_mut() {
            r.updated_by = "B".into();
            r.value.name.push('2');
        }
        remote.hosts.get_mut("H").unwrap().value.secrets.password = Some("second".into());
        let s = remote.snippets.get_mut("S").unwrap();
        s.updated_by = "B".into();
        s.value.command = "two".into();
        let outcome = merge_vault_payloads(None, &local, &remote, &Default::default(), false, 20);
        let p = &outcome.local_merged;
        assert!(outcome.needs_push && outcome.overwrote_unpushed_local);
        assert_eq!(p.hosts.len(), 3);
        assert_eq!(p.hosts["H"], remote.hosts["H"]);
        let copy = p
            .hosts
            .values()
            .find(|r| r.value.name == "H (同步副本)")
            .unwrap();
        assert_eq!(
            uuid::Uuid::parse_str(&copy.id).unwrap().get_version_num(),
            4
        );
        assert_eq!(copy.value.secrets.password.as_deref(), Some("first"));
        assert_eq!(p.snippets.len(), 2);
        assert_eq!(p.snippets["S"], remote.snippets["S"]);
        let copy = p.snippets.values().find(|r| r.id != "S").unwrap();
        assert_eq!(copy.id, copy.value.id);
        assert_eq!(copy.value.title, "Run (同步副本)");
        assert_eq!(copy.value.command, "one");
        assert_eq!(
            merge_vault_payloads(None, &local, &remote, &Default::default(), false, 20),
            outcome
        );
        assert_eq!(
            merge_vault_payloads(None, &remote, &local, &Default::default(), false, 20)
                .local_merged,
            *p
        );
        let retry = merge_vault_payloads(None, &local, p, &Default::default(), false, 30);
        assert_eq!(retry.local_merged, *p);
        assert!(!retry.needs_push);
    }

    #[test]
    fn daily_merge_obeys_ancestry_before_clocks_and_converges_on_concurrent_writes() {
        let mut base = SyncVaultPayload::default();
        node(&mut base, "H", None, false);
        let mut slow = base.clone();
        let edit = slow.hosts.get_mut("H").unwrap();
        edit.updated_at_ms = -600_000;
        edit.updated_by = "B".into();
        if let SyncedNodeKind::Host(cfg) = &mut edit.value.kind {
            cfg.host = "10.0.0.2".into();
        }
        let scopes = SyncScopeConfig::default();
        let pull = merge_vault_payloads(Some(&base), &base, &slow, &scopes, false, 50);
        assert_eq!(pull.local_merged, slow);
        assert!(!pull.needs_push && !pull.overwrote_unpushed_local);
        let push = merge_vault_payloads(Some(&base), &slow, &base, &scopes, false, 50);
        assert_eq!(push.remote_next, slow);
        assert!(push.needs_push && !push.overwrote_unpushed_local);
        let mut fast = base.clone();
        fast.hosts.get_mut("H").unwrap().value.secrets.password = Some("changed".into());
        let a = merge_vault_payloads(Some(&base), &slow, &fast, &scopes, false, 50);
        let b = merge_vault_payloads(Some(&base), &fast, &slow, &scopes, false, 50);
        assert_eq!(a.local_merged, fast);
        assert_eq!(a.local_merged, b.local_merged);
        assert!(a.overwrote_unpushed_local && !b.overwrote_unpushed_local);
    }

    #[test]
    fn deleted_parents_concurrent_moves_and_invalid_key_references_are_healed() {
        let mut base = SyncVaultPayload::default();
        for id in ["deleted", "F1", "F2"] {
            node(&mut base, id, None, true);
        }
        let mut local = base.clone();
        local.hosts.remove("deleted");
        tomb(&mut local, EntityKind::Host, "deleted", 1);
        local.hosts.get_mut("F1").unwrap().value.parent_id = Some("F2".into());
        let mut remote = base.clone();
        node(&mut remote, "child", Some("deleted"), false);
        node(&mut remote, "bad", Some("child"), true);
        remote.hosts.get_mut("F2").unwrap().value.parent_id = Some("F1".into());
        key(&mut remote, "key", KeychainKind::SshKey, None);
        key(
            &mut remote,
            "valid",
            KeychainKind::PasswordIdentity,
            Some("key"),
        );
        key(
            &mut remote,
            "dangling",
            KeychainKind::PasswordIdentity,
            Some("gone"),
        );
        key(
            &mut remote,
            "wrong-kind",
            KeychainKind::PasswordIdentity,
            Some("valid"),
        );
        let p = merge_vault_payloads(
            Some(&base),
            &local,
            &remote,
            &Default::default(),
            false,
            100,
        )
        .local_merged;
        for id in ["child", "bad", "F1"] {
            assert!(p.hosts[id].value.parent_id.is_none());
        }
        assert_eq!(p.hosts["F2"].value.parent_id.as_deref(), Some("F1"));
        assert_eq!(
            p.keychain["valid"].value.entry.key_id.as_deref(),
            Some("key")
        );
        assert!(p.keychain["dangling"].value.entry.key_id.is_none());
        assert!(p.keychain["wrong-kind"].value.entry.key_id.is_none());
    }

    #[test]
    fn disabled_scopes_preserve_each_side_including_tombstones() {
        let mut local = SyncVaultPayload::default();
        node(&mut local, "local", None, false);
        tomb(&mut local, EntityKind::Host, "removed-here", 10);
        let mut remote = SyncVaultPayload::default();
        node(&mut remote, "remote", None, false);
        tomb(&mut remote, EntityKind::Host, "removed-there", 20);
        let scopes = SyncScopeConfig {
            hosts: false,
            ..Default::default()
        };
        for (base, clean) in [(None, true), (None, false), (Some(&remote), false)] {
            let out = merge_vault_payloads(base, &local, &remote, &scopes, clean, 100);
            assert_eq!(out.local_merged, local);
            assert_eq!(out.remote_next, remote);
            assert!(!out.needs_push && !out.overwrote_unpushed_local);
        }
        key(&mut local, "K", KeychainKind::SshKey, None);
        let pushed = merge_vault_payloads(Some(&remote), &local, &remote, &scopes, false, 100);
        assert!(pushed.needs_push && pushed.remote_next.keychain.contains_key("K"));
        assert_eq!(pushed.remote_next.hosts, remote.hosts);
        assert_eq!(pushed.remote_next.tombstones, remote.tombstones);
    }

    #[test]
    fn first_pairing_compares_deletions_and_restore_only_revives_missing_records() {
        let mut history = SyncVaultPayload::default();
        node(&mut history, "keep", None, false);
        node(&mut history, "revive", Some("gone"), false);
        key(&mut history, "K", KeychainKind::SshKey, None);
        let mut deletes = SyncVaultPayload::default();
        tomb(&mut deletes, EntityKind::Host, "keep", 9);
        tomb(&mut deletes, EntityKind::Host, "revive", 11);
        let mut current =
            merge_vault_payloads(None, &history, &deletes, &Default::default(), false, 20)
                .local_merged;
        assert!(current.hosts.contains_key("keep") && !current.hosts.contains_key("revive"));
        assert!(!current.tombstones.contains_key("host:keep"));
        current.hosts.get_mut("keep").unwrap().value.name = "current".into();
        current.keychain.clear();
        let scopes = SyncScopeConfig {
            keychain: false,
            ..Default::default()
        };
        let (restored, n) =
            merge_restore_missing_items(&current, &history, &scopes, "restorer", 99);
        assert_eq!(n, 1);
        assert_eq!(restored.hosts["keep"], current.hosts["keep"]);
        assert!(restored.hosts["revive"].value.parent_id.is_none());
        assert_eq!(restored.hosts["revive"].updated_by, "restorer");
        assert_eq!(restored.hosts["revive"].updated_at_ms, 99);
        assert!(restored.tombstones.is_empty() && restored.keychain.is_empty());
        assert_eq!(
            merge_restore_missing_items(&restored, &history, &scopes, "restorer", 100),
            (restored, 0)
        );
    }
}
