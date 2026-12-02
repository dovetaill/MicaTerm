//! Embedded Redb persistence store for hosts, keychain metadata, snippets, and settings.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use directories::ProjectDirs;
use redb::{Database, TableDefinition};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::domain::{
    AppSettings, BUNDLED_SARASA_FONT_FAMILY, HostTree, KeychainEntry, SnippetItem,
    default_terminal_font_size, is_legacy_system_default_font, normalize_legacy_theme_id,
};

const KV_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("mica_workspace_kv");

pub const KEY_HOSTS: &str = "hosts_tree_v1";
pub const KEY_KEYCHAIN: &str = "keychain_entries_v1";
pub const KEY_SNIPPETS: &str = "snippets_v1";
const KEY_RECENT_HOSTS: &str = "recent_host_ids_v1";
pub const KEY_SETTINGS: &str = "app_settings_v1";
pub const KEY_SYNC_CONFIG: &str = "sync_config_v1";
pub const KEY_SYNC_PROFILES: &str = "sync_profiles_v1";
pub const KEY_SYNC_META: &str = "sync_meta_v1";

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub root_dir: PathBuf,
    pub db_path: PathBuf,
    pub secrets_dir: PathBuf,
    pub sync_dir: PathBuf,
    pub sync_backups_dir: PathBuf,
    pub syntaxes_dir: PathBuf,
    pub themes_dir: PathBuf,
    pub known_hosts_path: PathBuf,
    pub downloads_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub runtime_log_path: PathBuf,
    pub crash_log_path: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> Result<Self> {
        let root_dir = if let Some(override_dir) = env::var_os("MICA_TERM_DATA_DIR") {
            PathBuf::from(override_dir)
        } else if let Some(portable_dir) = detect_portable_dir() {
            portable_dir
        } else {
            let proj = ProjectDirs::from("dev", "MicaTerm", "MicaTermGpui")
                .context("无法解析系统应用数据目录")?;
            proj.data_local_dir().to_path_buf()
        };

        Self::from_root(root_dir)
    }

    pub fn from_root(root_dir: impl AsRef<Path>) -> Result<Self> {
        let root_dir = root_dir.as_ref().to_path_buf();
        let secrets_dir = root_dir.join("secrets");
        let syntaxes_dir = root_dir.join("syntaxes");
        let themes_dir = root_dir.join("themes");
        let logs_dir = root_dir.join("logs");
        let downloads_dir = directories::UserDirs::new()
            .and_then(|u| u.download_dir().map(Path::to_path_buf))
            .unwrap_or_else(|| root_dir.join("downloads"));
        fs::create_dir_all(&root_dir)
            .with_context(|| format!("创建数据目录失败 `{}`", root_dir.display()))?;
        fs::create_dir_all(&secrets_dir)?;
        fs::create_dir_all(&logs_dir)?;

        Ok(Self {
            db_path: root_dir.join("workspace.redb"),
            sync_dir: root_dir.join("sync"),
            sync_backups_dir: root_dir.join("sync_backups"),
            known_hosts_path: root_dir.join("known_hosts"),
            runtime_log_path: logs_dir.join("mica-term.log"),
            crash_log_path: logs_dir.join("crash.log"),
            root_dir,
            secrets_dir,
            syntaxes_dir,
            themes_dir,
            downloads_dir,
            logs_dir,
        })
    }
}

fn detect_portable_dir() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    let parent = exe.parent()?;
    if parent.join(".mica-term-portable").exists() {
        Some(parent.join("mica-term-data"))
    } else {
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WorkspaceSnapshot {
    pub hosts: HostTree,
    pub keychain: Vec<KeychainEntry>,
    pub snippets: Vec<SnippetItem>,
    #[serde(default)]
    pub snippets_initialized: bool,
    pub recent_host_ids: Vec<String>,
    pub settings: AppSettings,
}

pub struct WorkspaceStore {
    db: Database,
}

impl WorkspaceStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let db = Database::create(path)
            .with_context(|| format!("打开本地数据库失败 `{}`", path.display()))?;
        let write_txn = db.begin_write()?;
        {
            let _ = write_txn.open_table(KV_TABLE)?;
        }
        write_txn.commit()?;
        Ok(Self { db })
    }

    pub fn load_snapshot(&self) -> Result<WorkspaceSnapshot> {
        let table = self.db.begin_read()?.open_table(KV_TABLE)?;
        let hosts = read_json(&table, KEY_HOSTS)?.unwrap_or_default();
        let keychain = read_json(&table, KEY_KEYCHAIN)?.unwrap_or_default();
        let stored_snippets = read_json(&table, KEY_SNIPPETS)?;
        let snippets_initialized = stored_snippets.is_some();
        let snippets = stored_snippets.unwrap_or_else(default_starter_snippets);
        let recent_host_ids = read_json(&table, KEY_RECENT_HOSTS)?.unwrap_or_default();
        let raw = read_json::<serde_json::Value>(&table, KEY_SETTINGS)?;
        let explicit_right_click = raw
            .as_ref()
            .is_some_and(|v| v.get("right_click_action").is_some());
        let mut settings: AppSettings = raw
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        let mut migrated = false;
        if !settings.mouse_v2_migrated {
            if !explicit_right_click
                && settings.double_click_action == crate::domain::DoubleClickAction::Paste
            {
                settings.right_click_action = crate::domain::RightClickAction::SmartCopyPaste;
                settings.double_click_action = crate::domain::DoubleClickAction::SelectWord;
            }
            settings.mouse_v2_migrated = true;
            migrated = true;
        }
        if !settings.font_migrated_sarasa {
            if is_legacy_system_default_font(&settings.font_family) {
                settings.font_family = BUNDLED_SARASA_FONT_FAMILY.to_string();
            }
            settings.font_migrated_sarasa = true;
            migrated = true;
        }
        if !settings.typography_v2_migrated {
            if cfg!(target_os = "windows") && (settings.font_size - 14.0).abs() < f32::EPSILON {
                settings.font_size = default_terminal_font_size();
            }
            settings.typography_v2_migrated = true;
            migrated = true;
        }
        if let Some(next_dark) = normalize_legacy_theme_id(&settings.dark_theme, true)
            && settings.dark_theme != next_dark
        {
            settings.dark_theme = next_dark.to_string();
            migrated = true;
        }
        if let Some(next_light) = normalize_legacy_theme_id(&settings.light_theme, false)
            && settings.light_theme != next_light
        {
            settings.light_theme = next_light.to_string();
            migrated = true;
        }
        if migrated {
            self.save_settings(&settings)
                .context("保存工作区设置迁移失败")?;
        }

        Ok(WorkspaceSnapshot {
            hosts,
            keychain,
            snippets,
            snippets_initialized,
            recent_host_ids,
            settings,
        })
    }

    pub fn save_hosts(&self, hosts: &HostTree) -> Result<()> {
        self.write_kv_json(KEY_HOSTS, hosts)
    }

    pub fn save_keychain(&self, keychain: &[KeychainEntry]) -> Result<()> {
        self.write_kv_json(KEY_KEYCHAIN, keychain)
    }

    pub fn save_snippets(&self, snippets: &[SnippetItem]) -> Result<()> {
        self.write_kv_json(KEY_SNIPPETS, snippets)
    }

    pub fn save_recent_hosts(&self, ids: &[String]) -> Result<()> {
        self.write_kv_json(KEY_RECENT_HOSTS, ids)
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<()> {
        self.write_kv_json(KEY_SETTINGS, settings)
    }

    pub fn read_kv_json<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        read_json(&self.db.begin_read()?.open_table(KV_TABLE)?, key)
    }

    pub fn write_kv_json<T: Serialize + ?Sized>(&self, key: &str, value: &T) -> Result<()> {
        let bytes = serde_json::to_vec(value)?;
        self.commit_kv_batch(&[(key, Some(&bytes))])
    }

    pub fn commit_kv_batch(&self, ops: &[(&str, Option<&[u8]>)]) -> Result<()> {
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(KV_TABLE)?;
            for &(key, value) in ops {
                match value {
                    Some(bytes) => {
                        table.insert(key, bytes)?;
                    }
                    None => {
                        table.remove(key)?;
                    }
                }
            }
        }
        write_txn.commit()?;
        Ok(())
    }
}

fn read_json<T: DeserializeOwned>(
    table: &redb::ReadOnlyTable<&str, &[u8]>,
    key: &str,
) -> Result<Option<T>> {
    let Some(guard) = table.get(key)? else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_slice(guard.value())?))
}

pub(crate) fn default_starter_snippets() -> Vec<SnippetItem> {
    [
        (
            "builtin-snippet-sys-overview",
            "系统资源概览",
            "常用诊断",
            "uname -a && uptime && df -h",
            true,
        ),
        (
            "builtin-snippet-listen-ports",
            "查看监听端口",
            "网络排查",
            "ss -tulnp",
            true,
        ),
        (
            "builtin-snippet-docker-ps",
            "Docker 容器状态",
            "容器运维",
            "docker ps --format 'table {{.Names}}\t{{.Status}}\t{{.Ports}}'",
            true,
        ),
    ]
    .into_iter()
    .map(|(id, title, group, command, auto_enter)| SnippetItem {
        id: id.into(),
        title: title.into(),
        group: group.into(),
        command: command.into(),
        auto_enter,
    })
    .collect()
}

pub fn canonicalize_legacy_starter_snippets(snippets: &mut [SnippetItem]) -> bool {
    let starters = default_starter_snippets();
    let mut changed = false;
    for starter in &starters {
        if snippets.iter().any(|s| s.id == starter.id) {
            continue;
        }
        if let Some(item) = snippets.iter_mut().find(|s| {
            !starters.iter().any(|builtin| builtin.id == s.id)
                && s.title == starter.title
                && s.group == starter.group
                && s.command == starter.command
                && s.auto_enter == starter.auto_enter
        }) {
            item.id.clone_from(&starter.id);
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{DoubleClickAction, HostNode, ShortcutAction, ShortcutChord, ShortcutConfig};
    use gpui_kit::Keystroke;

    #[test]
    fn batch_distinguishes_uninitialized_and_explicitly_empty_snippets() {
        let dir = std::env::temp_dir().join(format!("mica-kv-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_root(&dir).unwrap();
        let store = WorkspaceStore::open(&paths.db_path).unwrap();
        let fresh = store.load_snapshot().unwrap();
        assert!(!fresh.snippets_initialized);
        assert_eq!(fresh.snippets, default_starter_snippets());
        store
            .commit_kv_batch(&[(KEY_SNIPPETS, Some(b"[]")), (KEY_SYNC_META, Some(b"7"))])
            .unwrap();
        let cleared = store.load_snapshot().unwrap();
        assert!(cleared.snippets_initialized && cleared.snippets.is_empty());
        store
            .commit_kv_batch(&[(KEY_SNIPPETS, None), (KEY_SYNC_META, Some(b"bad json"))])
            .unwrap();
        assert!(!store.load_snapshot().unwrap().snippets_initialized);
        assert!(store.read_kv_json::<u64>(KEY_SYNC_META).is_err());
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn canonicalization_requires_all_four_fields_and_an_unused_builtin_id() {
        let originals = default_starter_snippets();
        let mut legacy = originals.clone();
        for s in &mut legacy {
            s.id = uuid::Uuid::new_v4().to_string();
        }
        let duplicate = legacy[0].clone();
        legacy.push(duplicate.clone());
        legacy[1].auto_enter = false;
        legacy[2].command.push(' ');
        let untouched = legacy[1..].to_vec();
        assert!(canonicalize_legacy_starter_snippets(&mut legacy));
        assert_eq!(legacy[0], originals[0]);
        assert_eq!(legacy[1..], untouched);
        assert!(!canonicalize_legacy_starter_snippets(&mut legacy));
    }

    #[test]
    fn legacy_font_size_migration_only_updates_the_old_default_once() {
        let dir = std::env::temp_dir().join(format!("mica-gpui-store-{}", uuid::Uuid::new_v4()));
        let store = WorkspaceStore::open(dir.join("workspace.redb")).unwrap();
        for (size, expected) in [(14.0, default_terminal_font_size()), (18.0, 18.0)] {
            let mut legacy = serde_json::to_value(AppSettings::default()).unwrap();
            legacy
                .as_object_mut()
                .unwrap()
                .remove("typography_v2_migrated");
            legacy["font_size"] = size.into();
            legacy.as_object_mut().unwrap().remove("double_click_action");
            legacy.as_object_mut().unwrap().remove("shortcuts");
            legacy.as_object_mut().unwrap().remove("debug_logging");
            store.write_kv_json(KEY_SETTINGS, &legacy).unwrap();

            let settings = store.load_snapshot().unwrap().settings;
            assert_eq!(settings.font_size, expected);
            assert!(settings.typography_v2_migrated);
            assert_eq!(settings.double_click_action, DoubleClickAction::SelectWord);
            assert_eq!(settings.shortcuts, ShortcutConfig::default());
            assert!(!settings.debug_logging);
            assert_eq!(store.read_kv_json(KEY_SETTINGS).unwrap(), Some(settings));
        }
        let settings = AppSettings {
            font_size: 14.0,
            ..Default::default()
        };
        store.save_settings(&settings).unwrap();
        assert_eq!(store.load_snapshot().unwrap().settings, settings);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_paste_migrates_once_and_respects_explicit_right_click() {
        use crate::domain::RightClickAction::{ContextMenu, SmartCopyPaste};
        let dir = std::env::temp_dir().join(format!("mica-gpui-store-{}", uuid::Uuid::new_v4()));
        let store = WorkspaceStore::open(dir.join("workspace.redb")).unwrap();
        for (explicit, legacy, expected) in [
            (None, DoubleClickAction::Paste, SmartCopyPaste),
            (Some(ContextMenu), DoubleClickAction::Paste, ContextMenu),
            (None, DoubleClickAction::SelectWord, ContextMenu),
        ] {
            let mut raw = serde_json::to_value(AppSettings::default()).unwrap();
            let fields = raw.as_object_mut().unwrap();
            fields.remove("mouse_v2_migrated");
            fields.remove("copy_on_select");
            fields.remove("right_click_action");
            if let Some(action) = explicit {
                fields.insert("right_click_action".into(), serde_json::json!(action));
            }
            fields.insert("double_click_action".into(), serde_json::json!(legacy));
            store.write_kv_json(KEY_SETTINGS, &raw).unwrap();
            let mut settings = store.load_snapshot().unwrap().settings;
            assert_eq!(settings.right_click_action, expected);
            assert!(settings.mouse_v2_migrated);
            assert!(!settings.copy_on_select);
            assert_eq!(
                store.read_kv_json(KEY_SETTINGS).unwrap(),
                Some(settings.clone())
            );
            settings.right_click_action = ContextMenu;
            store.save_settings(&settings).unwrap();
            assert_eq!(store.load_snapshot().unwrap().settings, settings);
        }
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn store_persists_and_reloads_snapshot() {
        let dir = std::env::temp_dir().join(format!("mica-gpui-store-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_root(&dir).unwrap();
        let store = WorkspaceStore::open(&paths.db_path).unwrap();
        assert!(!store.load_snapshot().unwrap().settings.debug_logging);

        let mut tree = HostTree::default();
        tree.upsert(HostNode::new_folder("Dev", None));
        store.save_hosts(&tree).unwrap();

        let mut settings = AppSettings {
            font_size: 16.0,
            double_click_action: DoubleClickAction::Paste,
            right_click_action: crate::domain::RightClickAction::SmartCopyPaste,
            copy_on_select: true,
            debug_logging: true,
            ..Default::default()
        };
        let custom = ShortcutChord::try_record(&Keystroke::parse("alt-n").unwrap()).unwrap();
        settings.shortcuts.set(ShortcutAction::NewLocalTab, Some(custom.clone()));
        settings.shortcuts.set(ShortcutAction::Copy, None);
        store.save_settings(&settings).unwrap();

        drop(store);

        let reopened = WorkspaceStore::open(&paths.db_path).unwrap();
        let snap = reopened.load_snapshot().unwrap();
        assert_eq!(snap.hosts.nodes.len(), 1);
        assert_eq!(snap.settings.font_size, 16.0);
        assert_eq!(snap.settings.font_family, BUNDLED_SARASA_FONT_FAMILY);
        assert_eq!(
            snap.settings.right_click_action,
            crate::domain::RightClickAction::SmartCopyPaste
        );
        assert!(snap.settings.copy_on_select);
        assert!(snap.settings.debug_logging);
        assert_eq!(snap.settings.double_click_action, DoubleClickAction::Paste);
        assert_eq!(
            snap.settings.shortcuts.get(ShortcutAction::NewLocalTab),
            Some(custom)
        );
        assert!(snap.settings.shortcuts.is_customized(ShortcutAction::Copy));
        assert_eq!(snap.settings.shortcuts.get(ShortcutAction::Copy), None);
        assert_eq!(snap.snippets.len(), 3);

        drop(reopened);
        fs::remove_dir_all(&dir).unwrap();
    }
}
