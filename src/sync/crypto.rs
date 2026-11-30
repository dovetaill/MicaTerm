use std::io::{Read, Write};

use argon2::{Algorithm, Argon2, Params, Version};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305, XNonce,
    aead::{Aead, Payload},
};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use hkdf::Hkdf;
use hmac::{Hmac, Mac, digest::CtOutput};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use super::model::{RemoteManifest, SCHEMA_VERSION, SyncError, SyncSnapshotBundle};

const MAGIC: &[u8; 9] = b"MICASYNC\x01";
const MAX_JSON_BYTES: usize = 32 * 1024 * 1024;
type ManifestMac = Hmac<Sha256>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KdfParams {
    pub salt_b64: String,
    pub m_cost_kib: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

impl Default for KdfParams {
    fn default() -> Self {
        let mut salt = [0; 32];
        OsRng.fill_bytes(&mut salt);
        Self {
            salt_b64: STANDARD.encode(salt),
            m_cost_kib: 65_536,
            t_cost: 3,
            p_cost: 4,
        }
    }
}

#[cfg(test)]
pub fn fast_for_tests() -> KdfParams {
    KdfParams {
        m_cost_kib: 8_192,
        t_cost: 1,
        p_cost: 1,
        ..KdfParams::default()
    }
}

#[derive(Zeroize, ZeroizeOnDrop)]
pub struct MasterSyncKey([u8; 32]);

impl MasterSyncKey {
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    pub fn from_hex(hex: &str) -> Result<Self, SyncError> {
        let mut key = Self([0; 32]);
        hex::decode_to_slice(hex, &mut key.0)
            .map_err(|err| SyncError::Storage(format!("invalid cached sync key: {err}")))?;
        Ok(key)
    }
}

pub fn derive_from_password(password: &str, kdf: &KdfParams) -> Result<MasterSyncKey, SyncError> {
    if !(8_192..=262_144).contains(&kdf.m_cost_kib)
        || !(1..=10).contains(&kdf.t_cost)
        || !(1..=16).contains(&kdf.p_cost)
    {
        return Err(SyncError::ResourceLimitExceeded(
            "Argon2 cost outside supported range".into(),
        ));
    }
    let mut salt = [0; 64];
    let salt_len = STANDARD
        .decode_slice(&kdf.salt_b64, &mut salt)
        .map_err(|err| match err {
            base64::DecodeSliceError::OutputSliceTooSmall => {
                SyncError::ResourceLimitExceeded("Argon2 salt exceeds 64 bytes".into())
            }
            base64::DecodeSliceError::DecodeError(_) => SyncError::ManifestTampered,
        })?;
    if salt_len < 16 {
        return Err(SyncError::ResourceLimitExceeded(
            "Argon2 salt shorter than 16 bytes".into(),
        ));
    }
    let params = Params::new(kdf.m_cost_kib, kdf.t_cost, kdf.p_cost, Some(32))
        .map_err(|err| SyncError::ResourceLimitExceeded(err.to_string()))?;
    let mut key = MasterSyncKey([0; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), &salt[..salt_len], &mut key.0)
        .map_err(|err| SyncError::ResourceLimitExceeded(err.to_string()))?;
    Ok(key)
}

#[derive(Zeroize, ZeroizeOnDrop)]
pub struct SyncSubkeys {
    pub vault_aead_key: [u8; 32],
    pub manifest_mac_key: [u8; 32],
    pub key_verifier: [u8; 32],
}

impl SyncSubkeys {
    pub fn derive(master: &MasterSyncKey, vault_id: &str) -> Self {
        let hkdf = Hkdf::<Sha256>::new(Some(vault_id.as_bytes()), &master.0);
        let expand = |label: &[u8]| {
            let mut key = [0; 32];
            hkdf.expand(label, &mut key)
                .expect("32 bytes fit in one HKDF-SHA256 block");
            key
        };
        Self {
            vault_aead_key: expand(b"mica-term-sync/v1/vault-aead"),
            manifest_mac_key: expand(b"mica-term-sync/v1/manifest-mac"),
            key_verifier: expand(b"mica-term-sync/v1/key-verifier"),
        }
    }
}

fn aad(vault_id: &str, commit_id: &str) -> String {
    format!("mica-sync/v1/{vault_id}/{commit_id}")
}

fn corrupted(reason: impl std::fmt::Display) -> SyncError {
    SyncError::CorruptedSnapshot(reason.to_string())
}

fn oversized_snapshot() -> SyncError {
    SyncError::ResourceLimitExceeded("snapshot JSON exceeds 32 MiB".into())
}

pub fn seal_snapshot_bundle(
    bundle: &SyncSnapshotBundle,
    keys: &SyncSubkeys,
) -> Result<Vec<u8>, SyncError> {
    let id_len = u8::try_from(bundle.commit_id.len())
        .map_err(|_| SyncError::ResourceLimitExceeded("commit ID exceeds 255 bytes".into()))?;
    let json = Zeroizing::new(serde_json::to_vec(bundle).map_err(corrupted)?);
    if json.len() > MAX_JSON_BYTES {
        return Err(oversized_snapshot());
    }
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(&json).map_err(corrupted)?;
    let compressed = Zeroizing::new(gzip.finish().map_err(corrupted)?);
    let mut nonce = [0; 24];
    OsRng.fill_bytes(&mut nonce);
    let cipher = XChaCha20Poly1305::new((&keys.vault_aead_key).into());
    let ciphertext = cipher
        .encrypt(
            (&nonce).into(),
            Payload {
                msg: &compressed,
                aad: aad(&bundle.vault_id, &bundle.commit_id).as_bytes(),
            },
        )
        .map_err(corrupted)?;
    let mut bytes = Vec::with_capacity(
        MAGIC.len() + 1 + bundle.commit_id.len() + nonce.len() + ciphertext.len(),
    );
    bytes.extend_from_slice(MAGIC);
    bytes.push(id_len);
    bytes.extend_from_slice(bundle.commit_id.as_bytes());
    bytes.extend_from_slice(&nonce);
    bytes.extend_from_slice(&ciphertext);
    Ok(bytes)
}

pub fn open_snapshot_bundle(
    bytes: &[u8],
    keys: &SyncSubkeys,
    expected_vault_id: &str,
    expected_commit_id: Option<&str>,
) -> Result<SyncSnapshotBundle, SyncError> {
    let header = bytes
        .strip_prefix(MAGIC)
        .ok_or_else(|| corrupted("invalid snapshot magic"))?;
    let (&len, rest) = header
        .split_first()
        .ok_or_else(|| corrupted("missing commit ID length"))?;
    let (id, rest) = rest
        .split_at_checked(len.into())
        .ok_or_else(|| corrupted("truncated commit ID"))?;
    let commit_id = std::str::from_utf8(id).map_err(corrupted)?;
    if expected_commit_id.is_some_and(|expected| expected != commit_id) {
        return Err(corrupted("unexpected snapshot commit ID"));
    }
    let (nonce, ciphertext) = rest
        .split_at_checked(24)
        .ok_or_else(|| corrupted("truncated nonce"))?;
    let cipher = XChaCha20Poly1305::new((&keys.vault_aead_key).into());
    let compressed = Zeroizing::new(
        cipher
            .decrypt(
                XNonce::from_slice(nonce),
                Payload {
                    msg: ciphertext,
                    aad: aad(expected_vault_id, commit_id).as_bytes(),
                },
            )
            .map_err(|_| corrupted("snapshot authentication failed"))?,
    );
    let mut json = Zeroizing::new(Vec::new());
    GzDecoder::new(compressed.as_slice())
        .take(MAX_JSON_BYTES as u64 + 1)
        .read_to_end(&mut json)
        .map_err(corrupted)?;
    if json.len() > MAX_JSON_BYTES {
        return Err(oversized_snapshot());
    }
    let bundle: SyncSnapshotBundle = serde_json::from_slice(&json).map_err(corrupted)?;
    check_schema_version(bundle.schema_version)?;
    if bundle.vault_id != expected_vault_id || bundle.commit_id != commit_id {
        return Err(corrupted(
            "bundle identity disagrees with the authenticated header",
        ));
    }
    Ok(bundle)
}

// Sort all JSON object keys, including nested KDF fields. Preserve array order.
fn manifest_mac(manifest: &RemoteManifest, keys: &SyncSubkeys) -> Result<ManifestMac, SyncError> {
    let mut fields = serde_json::to_value(manifest).map_err(|_| SyncError::ManifestTampered)?;
    fields
        .as_object_mut()
        .expect("RemoteManifest serializes as an object")
        .remove("mac_b64");
    fields.sort_all_objects();
    let bytes = serde_json::to_vec(&fields).map_err(|_| SyncError::ManifestTampered)?;
    let mut mac = <ManifestMac as Mac>::new_from_slice(&keys.manifest_mac_key)
        .expect("HMAC-SHA256 accepts a 32-byte key");
    mac.update(&bytes);
    Ok(mac)
}

pub fn sign_manifest(manifest: &mut RemoteManifest, keys: &SyncSubkeys) -> Result<(), SyncError> {
    manifest.key_verifier_b64 = STANDARD.encode(keys.key_verifier);
    manifest.mac_b64 = STANDARD.encode(manifest_mac(manifest, keys)?.finalize().into_bytes());
    Ok(())
}

pub fn verify_manifest(manifest: &RemoteManifest, keys: &SyncSubkeys) -> Result<(), SyncError> {
    let mut verifier = [0; 32];
    let len = STANDARD
        .decode_slice(&manifest.key_verifier_b64, &mut verifier)
        .map_err(|_| SyncError::InvalidMasterPassword)?;
    let expected = CtOutput::<ManifestMac>::new(keys.key_verifier.into());
    if len != verifier.len() || CtOutput::new(verifier.into()) != expected {
        return Err(SyncError::InvalidMasterPassword);
    }
    let tag = STANDARD
        .decode(&manifest.mac_b64)
        .map_err(|_| SyncError::ManifestTampered)?;
    manifest_mac(manifest, keys)?
        .verify_slice(&tag)
        .map_err(|_| SyncError::ManifestTampered)?;
    check_schema_version(manifest.schema_version)
}

fn check_schema_version(version: u32) -> Result<(), SyncError> {
    if version != SCHEMA_VERSION {
        return Err(SyncError::Storage(format!(
            "不支持的云同步数据格式版本 v{version}（当前支持 v{SCHEMA_VERSION}），请升级客户端"
        )));
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::sync::model::{SCHEMA_VERSION, SyncVaultPayload};

    fn bundle() -> SyncSnapshotBundle {
        SyncSnapshotBundle {
            schema_version: SCHEMA_VERSION,
            vault_id: "vault".into(),
            commit_id: "提交-1".into(),
            revision: 1,
            parent_commit_ids: vec![],
            created_at_ms: 42,
            device_id: "a".into(),
            device_name: "Test".into(),
            payload: SyncVaultPayload::default(),
        }
    }

    #[test]
    fn password_manifest_and_snapshot_errors_are_distinct() {
        let kdf = fast_for_tests();
        let master = derive_from_password("right", &kdf).unwrap();
        let hex = master.to_hex();
        assert_eq!(derive_from_password("right", &kdf).unwrap().to_hex(), hex);
        let keys = SyncSubkeys::derive(&MasterSyncKey::from_hex(&hex).unwrap(), "vault");
        let wrong = SyncSubkeys::derive(&derive_from_password("wrong", &kdf).unwrap(), "vault");
        assert_ne!(
            keys.vault_aead_key,
            SyncSubkeys::derive(&master, "other").vault_aead_key
        );
        assert_ne!(keys.vault_aead_key, keys.manifest_mac_key);
        assert_ne!(keys.manifest_mac_key, keys.key_verifier);
        assert!(MasterSyncKey::from_hex("123").is_err());

        let mut manifest = RemoteManifest {
            schema_version: SCHEMA_VERSION,
            vault_id: "vault".into(),
            kdf,
            key_verifier_b64: String::new(),
            head_revision: 1,
            head_commit_id: "提交-1".into(),
            head_snapshot_key: "snapshots/1".into(),
            head_sha256_hex: "hash".into(),
            recent_commits: vec!["提交-1".into()],
            mac_b64: String::new(),
        };
        sign_manifest(&mut manifest, &keys).unwrap();
        let signed = serde_json::to_vec(&manifest).unwrap();
        verify_manifest(&serde_json::from_slice(&signed).unwrap(), &keys).unwrap();
        sign_manifest(&mut manifest, &keys).unwrap();
        assert_eq!(serde_json::to_vec(&manifest).unwrap(), signed);
        manifest.recent_commits.push("forged".into());
        assert_eq!(
            verify_manifest(&manifest, &wrong),
            Err(SyncError::InvalidMasterPassword)
        );
        assert_eq!(
            verify_manifest(&manifest, &keys),
            Err(SyncError::ManifestTampered)
        );
        manifest.schema_version += 1;
        assert_eq!(
            verify_manifest(&manifest, &keys),
            Err(SyncError::ManifestTampered)
        );
        sign_manifest(&mut manifest, &keys).unwrap();
        let version_error = SyncError::Storage(format!(
            "不支持的云同步数据格式版本 v{}（当前支持 v{SCHEMA_VERSION}），请升级客户端",
            manifest.schema_version
        ));
        assert_eq!(verify_manifest(&manifest, &keys), Err(version_error));
        let future = SyncSnapshotBundle {
            schema_version: manifest.schema_version,
            ..bundle()
        };
        let encrypted = seal_snapshot_bundle(&future, &keys).unwrap();
        assert!(
            matches!(open_snapshot_bundle(&encrypted, &keys, "vault", None),
            Err(SyncError::Storage(message)) if message.contains("请升级客户端"))
        );
        manifest.key_verifier_b64 = STANDARD.encode([0; 31]);
        assert_eq!(
            verify_manifest(&manifest, &keys),
            Err(SyncError::InvalidMasterPassword)
        );

        let original = bundle();
        let mut bytes = seal_snapshot_bundle(&original, &keys).unwrap();
        assert_eq!(&bytes[..9], MAGIC);
        assert_eq!(bytes[9] as usize, original.commit_id.len());
        assert_ne!(bytes, seal_snapshot_bundle(&original, &keys).unwrap());
        assert_eq!(
            open_snapshot_bundle(&bytes, &keys, "vault", None).unwrap(),
            original
        );
        assert_eq!(
            open_snapshot_bundle(&bytes, &keys, "vault", Some(&original.commit_id)).unwrap(),
            original
        );
        assert!(matches!(
            open_snapshot_bundle(&bytes, &keys, "vault", Some("other")),
            Err(SyncError::CorruptedSnapshot(_))
        ));
        assert!(matches!(
            open_snapshot_bundle(&bytes, &keys, "other", None),
            Err(SyncError::CorruptedSnapshot(_))
        ));
        for n in [0, 8, 9, 10, 20, bytes.len() - 1] {
            assert!(matches!(
                open_snapshot_bundle(&bytes[..n], &keys, "vault", None),
                Err(SyncError::CorruptedSnapshot(_))
            ));
        }
        *bytes.last_mut().unwrap() ^= 1;
        assert!(matches!(
            open_snapshot_bundle(&bytes, &keys, "vault", None),
            Err(SyncError::CorruptedSnapshot(_))
        ));
    }

    #[test]
    fn kdf_bounds_are_checked_before_allocating_argon_memory() {
        let normal = KdfParams::default();
        assert_eq!(
            (normal.m_cost_kib, normal.t_cost, normal.p_cost),
            (65_536, 3, 4)
        );
        assert_eq!(STANDARD.decode(normal.salt_b64).unwrap().len(), 32);
        let fast = fast_for_tests();
        for kdf in [
            KdfParams {
                m_cost_kib: 8191,
                ..fast.clone()
            },
            KdfParams {
                m_cost_kib: 262145,
                ..fast.clone()
            },
            KdfParams {
                t_cost: 0,
                ..fast.clone()
            },
            KdfParams {
                t_cost: 11,
                ..fast.clone()
            },
            KdfParams {
                p_cost: 0,
                ..fast.clone()
            },
            KdfParams {
                p_cost: 17,
                ..fast.clone()
            },
            KdfParams {
                salt_b64: STANDARD.encode([0; 15]),
                ..fast.clone()
            },
            KdfParams {
                salt_b64: STANDARD.encode([0; 65]),
                ..fast.clone()
            },
        ] {
            assert!(matches!(
                derive_from_password("pw", &kdf),
                Err(SyncError::ResourceLimitExceeded(_))
            ));
        }
        for n in [16, 64] {
            let kdf = KdfParams {
                salt_b64: STANDARD.encode(vec![0; n]),
                ..fast.clone()
            };
            derive_from_password("pw", &kdf).unwrap();
        }
    }

    pub(in crate::sync) fn oversized_bundle_bytes(
        bundle: &SyncSnapshotBundle,
        keys: &SyncSubkeys,
    ) -> Vec<u8> {
        let mut bytes = seal_snapshot_bundle(bundle, keys).unwrap();
        let header_len = 10 + bundle.commit_id.len();
        bytes.truncate(header_len + 24);
        let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
        std::io::copy(
            &mut std::io::repeat(b' ').take(MAX_JSON_BYTES as u64 + 1),
            &mut gzip,
        )
        .unwrap();
        let body = XChaCha20Poly1305::new((&keys.vault_aead_key).into())
            .encrypt(
                XNonce::from_slice(&bytes[header_len..]),
                Payload {
                    msg: &gzip.finish().unwrap(),
                    aad: aad(&bundle.vault_id, &bundle.commit_id).as_bytes(),
                },
            )
            .unwrap();
        bytes.extend(body);
        bytes
    }

    #[test]
    fn authenticated_oversized_gzip_is_rejected_before_json_parsing() {
        let keys = SyncSubkeys::derive(&MasterSyncKey([7; 32]), "vault");
        let bytes = oversized_bundle_bytes(&bundle(), &keys);
        assert!(matches!(
            open_snapshot_bundle(&bytes, &keys, "vault", None),
            Err(SyncError::ResourceLimitExceeded(_))
        ));
    }
}
