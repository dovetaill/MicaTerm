use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result};
use russh::keys::{self, Algorithm, EcdsaCurve, HashAlg, PrivateKey, PublicKey, ssh_key};
use ssh_key::{LineEnding, private::RsaKeypair};
use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshKeyAlgorithm {
    Ed25519,
    EcdsaP256,
    EcdsaP384,
    Rsa4096,
    Rsa2048,
}

impl SshKeyAlgorithm {
    pub const ALL: [Self; 5] = [
        Self::Ed25519,
        Self::EcdsaP256,
        Self::EcdsaP384,
        Self::Rsa4096,
        Self::Rsa2048,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Ed25519 => "Ed25519",
            Self::EcdsaP256 => "ECDSA P-256",
            Self::EcdsaP384 => "ECDSA P-384",
            Self::Rsa4096 => "RSA 4096",
            Self::Rsa2048 => "RSA 2048",
        }
    }

    pub fn short_badge(self) -> &'static str {
        match self {
            Self::Ed25519 => "Ed25519",
            Self::EcdsaP256 | Self::EcdsaP384 => "ECDSA",
            Self::Rsa4096 | Self::Rsa2048 => "RSA",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshKeyPublicMeta {
    pub algorithm: String,
    pub public_key_openssh: String,
    pub fingerprint_sha256: String,
}

impl SshKeyPublicMeta {
    fn from_public_key(key: &PublicKey) -> Result<Self> {
        Ok(Self {
            algorithm: key.algorithm().to_string(),
            public_key_openssh: key.to_openssh()?,
            fingerprint_sha256: key.fingerprint(HashAlg::Sha256).to_string(),
        })
    }
}

pub struct GeneratedSshKey {
    pub private_key_openssh: Zeroizing<String>,
    pub meta: SshKeyPublicMeta,
}

pub fn generate_ssh_keypair(
    algorithm: SshKeyAlgorithm,
    comment: &str,
    passphrase: Option<&str>,
) -> Result<GeneratedSshKey> {
    let mut rng = keys::key::safe_rng();
    let mut key = match algorithm {
        SshKeyAlgorithm::Ed25519 => PrivateKey::random(&mut rng, Algorithm::Ed25519)?,
        SshKeyAlgorithm::EcdsaP256 => PrivateKey::random(
            &mut rng,
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP256,
            },
        )?,
        SshKeyAlgorithm::EcdsaP384 => PrivateKey::random(
            &mut rng,
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP384,
            },
        )?,
        SshKeyAlgorithm::Rsa4096 => PrivateKey::from(RsaKeypair::random(&mut rng, 4096)?),
        SshKeyAlgorithm::Rsa2048 => PrivateKey::from(RsaKeypair::random(&mut rng, 2048)?),
    };
    if !comment.trim().is_empty() {
        key.set_comment(comment.trim());
    }
    let meta = SshKeyPublicMeta::from_public_key(key.public_key())?;
    if let Some(pass) = passphrase.filter(|s| !s.is_empty()) {
        key = key.encrypt(&mut rng, pass)?;
    }
    Ok(GeneratedSshKey {
        private_key_openssh: key.to_openssh(LineEnding::LF)?,
        meta,
    })
}

pub fn inspect_private_key(
    private_key_pem: &str,
    passphrase: Option<&str>,
) -> Result<SshKeyPublicMeta> {
    let key = keys::decode_secret_key(private_key_pem, passphrase.filter(|s| !s.is_empty()))
        .context("解析 SSH 私钥失败")?;
    SshKeyPublicMeta::from_public_key(key.public_key())
}

pub fn write_private_key_file_secure(path: &Path, content: &str) -> Result<()> {
    // Stage privately even when replacing a file that other users can already read.
    let temp = path.with_file_name(format!(".mica-key-{}", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&temp)?;
    let result = (|| {
        file.write_all(content.as_bytes())?;
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if let Err(err) = result {
        fs::remove_file(&temp)
            .with_context(|| format!("写入私钥失败 ({err})，清理 {} 失败", temp.display()))?;
        return Err(err).with_context(|| format!("导出私钥到 {} 失败", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_keys_round_trip_public_metadata() {
        for (algorithm, expected) in [
            (SshKeyAlgorithm::Ed25519, "ssh-ed25519"),
            (SshKeyAlgorithm::EcdsaP256, "ecdsa-sha2-nistp256"),
            (SshKeyAlgorithm::EcdsaP384, "ecdsa-sha2-nistp384"),
            (SshKeyAlgorithm::Rsa2048, "ssh-rsa"),
        ] {
            let generated = generate_ssh_keypair(algorithm, "  test key  ", None).unwrap();
            assert_eq!(generated.meta.algorithm, expected);
            let public = PublicKey::from_openssh(&generated.meta.public_key_openssh).unwrap();
            assert!(generated.meta.public_key_openssh.ends_with(" test key"));
            assert_eq!(
                generated.meta.fingerprint_sha256,
                public.fingerprint(HashAlg::Sha256).to_string()
            );
            assert_eq!(
                inspect_private_key(&generated.private_key_openssh, None).unwrap(),
                generated.meta
            );
        }
    }

    #[test]
    fn encrypted_key_requires_the_exact_passphrase() {
        let pass = Some(" spaces matter ");
        let key = generate_ssh_keypair(SshKeyAlgorithm::Ed25519, "protected", pass).unwrap();
        let pem = key.private_key_openssh.as_str();
        assert!(PrivateKey::from_openssh(pem).unwrap().is_encrypted());
        assert_eq!(inspect_private_key(pem, pass).unwrap(), key.meta);
        assert!(inspect_private_key(pem, Some("spaces matter")).is_err());
        assert!(inspect_private_key(pem, None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn private_export_creates_and_replaces_with_mode_0600() {
        let path = std::env::temp_dir().join(format!("mica-key-{}", uuid::Uuid::new_v4()));
        for value in ["first", "second"] {
            write_private_key_file_secure(&path, value).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), value);
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
                0o600
            );
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        fs::remove_file(path).unwrap();
    }
}
