//! OpenSSH-compatible `known_hosts` store with SHA-256 fingerprint verification.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use russh::keys::{HashAlg, PublicKey};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnownHostStatus {
    Trusted,
    Unknown {
        fingerprint: String,
        openssh_key: String,
    },
    Changed {
        expected_fingerprint: String,
        actual_fingerprint: String,
    },
}

#[derive(Debug, Clone)]
pub struct KnownHostsStore {
    path: PathBuf,
    write_lock: Arc<Mutex<()>>,
}

impl KnownHostsStore {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            write_lock: Arc::default(),
        }
    }

    pub fn verify(&self, host: &str, port: u16, key: &PublicKey) -> Result<KnownHostStatus> {
        let pattern = host_pattern(host, port);
        let actual_fp = key.fingerprint(HashAlg::Sha256).to_string();

        let saved_key = {
            let _guard = self.write_lock.lock();
            saved_key(&self.read_all()?, &pattern)?
        };
        let Some(saved_key) = saved_key else {
            return Ok(KnownHostStatus::Unknown {
                fingerprint: actual_fp,
                openssh_key: key.to_openssh().context("编码服务端 SSH 公钥失败")?,
            });
        };

        if saved_key.key_data() == key.key_data() {
            Ok(KnownHostStatus::Trusted)
        } else {
            Ok(KnownHostStatus::Changed {
                expected_fingerprint: saved_key.fingerprint(HashAlg::Sha256).to_string(),
                actual_fingerprint: actual_fp,
            })
        }
    }

    pub fn trust_openssh_key(&self, host: &str, port: u16, openssh_key: &str) -> Result<()> {
        let parsed = PublicKey::from_openssh(openssh_key).context("解析待信任的 SSH 公钥失败")?;
        let pattern = host_pattern(host, port);
        let _guard = self.write_lock.lock();
        let mut body = Vec::new();
        for line in self.read_all()?.split_inclusive(|&b| b == b'\n') {
            if let Some((hosts, key)) = matching_entry(line, &pattern) {
                let others: Vec<_> = hosts
                    .split(|&b| b == b',')
                    .filter(|&h| h != pattern.as_bytes())
                    .collect();
                if !others.is_empty() {
                    body.extend(others.join(&b','));
                    body.extend_from_slice(key);
                }
            } else {
                body.extend_from_slice(line);
            }
        }
        self.write_all(body, &pattern, &parsed)
    }

    pub fn trust_if_absent_or_same(&self, host: &str, port: u16, openssh_key: &str) -> Result<()> {
        let key = PublicKey::from_openssh(openssh_key).context("解析待信任的 SSH 公钥失败")?;
        let pattern = host_pattern(host, port);
        let _guard = self.write_lock.lock();
        let body = self.read_all()?;
        if let Some(saved) = saved_key(&body, &pattern)? {
            if saved.key_data() != key.key_data() {
                bail!("{pattern} 已信任另一个 SSH 公钥，拒绝覆盖");
            }
            return Ok(());
        }
        self.write_all(body, &pattern, &key)
    }

    fn read_all(&self) -> Result<Vec<u8>> {
        match fs::read(&self.path) {
            Ok(raw) => Ok(raw),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(err).context("读取 SSH known_hosts 失败"),
        }
    }

    fn write_all(&self, mut body: Vec<u8>, pattern: &str, key: &PublicKey) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        if !body.is_empty() && !body.ends_with(b"\n") {
            body.push(b'\n');
        }
        body.extend_from_slice(format!("{pattern} {}\n", key.to_openssh()?).as_bytes());
        fs::write(&self.path, body)?;
        Ok(())
    }
}

fn matching_entry<'a>(line: &'a [u8], pattern: &str) -> Option<(&'a [u8], &'a [u8])> {
    let line = line.trim_ascii_start();
    if line.starts_with(b"#") {
        return None;
    }
    let (hosts, key) = line.split_at(
        line.iter()
            .position(u8::is_ascii_whitespace)
            .unwrap_or(line.len()),
    );
    hosts
        .split(|&b| b == b',')
        .any(|host| host == pattern.as_bytes())
        .then_some((hosts, key))
}

fn saved_key(body: &[u8], pattern: &str) -> Result<Option<PublicKey>> {
    let mut saved: Option<PublicKey> = None;
    for (_, raw) in body
        .split(|&b| b == b'\n')
        .filter_map(|line| matching_entry(line, pattern))
    {
        // OpenSSH comments are opaque; only the algorithm and base64 data encode the key.
        let fields = raw
            .split(u8::is_ascii_whitespace)
            .filter(|s| !s.is_empty())
            .take(2)
            .collect::<Vec<_>>()
            .join(&b' ');
        let key = std::str::from_utf8(&fields)
            .context("SSH 公钥编码无效")
            .and_then(|s| Ok(PublicKey::from_openssh(s)?))
            .with_context(|| format!("known_hosts 中 {pattern} 的公钥损坏"))?;
        if saved
            .as_ref()
            .is_some_and(|other| other.key_data() != key.key_data())
        {
            bail!("known_hosts 中 {pattern} 的公钥互相冲突");
        }
        saved = Some(key);
    }
    Ok(saved)
}

fn host_pattern(host: &str, port: u16) -> String {
    format!("[{}]:{}", host.trim(), port)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XFSqti";
    const KEY_B: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIK0wmN/Cr3JXab+7u8vH/A+pb43c/325+b3n2kP7xY8a";

    #[test]
    fn concurrent_first_trust_has_one_winner_for_the_same_host() {
        let path = std::env::temp_dir().join(format!("mica-kh-{}", uuid::Uuid::new_v4()));
        let store = KnownHostsStore::new(&path);
        let start = std::sync::Barrier::new(2);
        let winner = std::thread::scope(|scope| {
            let (store, start) = (&store, &start);
            let handles = [KEY_A, KEY_B].map(|key| {
                scope.spawn(move || {
                    start.wait();
                    store.trust_if_absent_or_same("host", 22, key)
                })
            });
            let [a, b] = handles.map(|h| h.join().unwrap());
            match (a, b) {
                (Ok(()), Err(e)) if e.to_string().contains("拒绝覆盖") => KEY_A,
                (Err(e), Ok(())) if e.to_string().contains("拒绝覆盖") => KEY_B,
                other => panic!("expected one conflicting key: {other:?}"),
            }
        });
        let saved = fs::read(&path).unwrap();
        store
            .trust_if_absent_or_same("host", 22, &format!("{winner} new comment"))
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), saved);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn only_malformed_target_entries_fail_and_other_hosts_survive_writes() {
        let path = std::env::temp_dir().join(format!("mica-kh-{}", uuid::Uuid::new_v4()));
        let store = KnownHostsStore::new(&path);
        let key = PublicKey::from_openssh(KEY_A).unwrap();
        let unrelated = b"# old keys\n[legacy]:22 unsupported \xff\n[host]:2200 broken\n";
        fs::write(&path, unrelated).unwrap();
        assert!(matches!(
            store.verify("host", 22, &key).unwrap(),
            KnownHostStatus::Unknown { .. }
        ));
        store.trust_if_absent_or_same("host", 22, KEY_A).unwrap();
        let valid = fs::read(&path).unwrap();
        assert!(valid.starts_with(unrelated));
        for bad in ["[host]:22", "[alias]:22,[host]:22 invalid"] {
            let mut with_bad = valid.clone();
            with_bad.extend_from_slice(bad.as_bytes());
            fs::write(&path, &with_bad).unwrap();
            assert!(
                store
                    .verify("host", 22, &key)
                    .unwrap_err()
                    .to_string()
                    .contains("[host]:22")
            );
            assert!(store.trust_if_absent_or_same("host", 22, KEY_A).is_err());
            assert_eq!(fs::read(&path).unwrap(), with_bad);
        }
        let mut aliases = format!("[alias]:22,[host]:22 {KEY_A} ").into_bytes();
        aliases.extend_from_slice(b"legacy comment \xff\n");
        fs::write(&path, aliases).unwrap();
        assert_eq!(
            store.verify("host", 22, &key).unwrap(),
            KnownHostStatus::Trusted
        );
        store.trust_openssh_key("host", 22, KEY_B).unwrap();
        assert_eq!(
            store.verify("alias", 22, &key).unwrap(),
            KnownHostStatus::Trusted
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn concurrent_first_trust_preserves_every_port() {
        let path = std::env::temp_dir().join(format!("mica-kh-{}", uuid::Uuid::new_v4()));
        let store = KnownHostsStore::new(&path);
        let key =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XFSqti";
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for port in 2200..2208 {
                let (store, start) = (store.clone(), &start);
                scope.spawn(move || {
                    start.wait();
                    store.trust_openssh_key("host", port, key).unwrap();
                });
            }
        });
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 8);
        let key = PublicKey::from_openssh(key).unwrap();
        for port in 2200..2208 {
            assert_eq!(
                store.verify("host", port, &key).unwrap(),
                KnownHostStatus::Trusted
            );
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn known_hosts_tofu_and_mismatch_detection() {
        let path = std::env::temp_dir().join(format!("mica-kh-{}", uuid::Uuid::new_v4()));
        let store = KnownHostsStore::new(&path);

        let pub1 = PublicKey::from_openssh(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XFSqti test1",
        )
        .unwrap();

        let status = store.verify("example.com", 22, &pub1).unwrap();
        let openssh = match status {
            KnownHostStatus::Unknown { openssh_key, .. } => openssh_key,
            other => panic!("expected unknown, got {other:?}"),
        };

        store
            .trust_openssh_key("example.com", 22, &openssh)
            .unwrap();
        assert_eq!(
            store.verify("example.com", 22, &pub1).unwrap(),
            KnownHostStatus::Trusted
        );

        let pub2 = PublicKey::from_openssh(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIK0wmN/Cr3JXab+7u8vH/A+pb43c/325+b3n2kP7xY8a test2",
        )
        .unwrap();
        assert!(matches!(
            store.verify("example.com", 22, &pub2).unwrap(),
            KnownHostStatus::Changed { .. }
        ));

        fs::remove_file(path).unwrap();
    }
}
