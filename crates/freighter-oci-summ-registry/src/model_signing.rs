// SPDX-License-Identifier: Apache-2.0
//! The model-artefact witness: a manifest's push is signed, and a pull checks it.
//!
//! An OCI artefact is content-addressed, so a client that pins a digest gets
//! exactly those bytes *if* the bytes it gets are the ones the digest names.
//! Digest checking happens when a manifest is pushed, not when it is served:
//! a store whose metadata was altered can return a body under a digest it no
//! longer hashes to, and nothing in the pull path would notice. A model image
//! is loaded by digest, so that is the point where a signature buys something.
//!
//! The witness is detached: `W <repo> <digest>` holds a JSON record
//! `{algorithm, key_id, signature}`, where the signature is Ed25519 over
//! `freighter-model-witness-v1\0<repo>\0<digest>`. It is written in the same
//! atomic batch as the manifest and checked on every read that serves a
//! manifest body. Verification also re-hashes the body against the digest it is
//! served under, because a signature over a digest is only a statement about
//! the body if the digest is.
//!
//! The key is never in this crate or in the repository: the seed is read at
//! start-up from a file the deployment names (`FREIGHTER_MODEL_SIGNING_KEY_FILE`
//! or `service.oci.model_signing_key_file`), owner-only, holding 64 hex
//! characters of a 32-byte Ed25519 seed. The public half is derived and the
//! first 8 hex characters of its SHA-256 are the `key_id` a witness names, so a
//! reader can tell which key signed without trusting the record.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use summ_core::Digest;

/// The environment variable naming the key file, read only by
/// [`ModelSigning::from_runtime`].
pub const KEY_FILE_ENV: &str = "FREIGHTER_MODEL_SIGNING_KEY_FILE";

const DOMAIN: &[u8] = b"freighter-model-witness-v1\0";
const ALGORITHM: &str = "ed25519";

/// The DER prefix of a PKCS#8 document holding one Ed25519 seed: the fixed
/// header `aws-lc-rs` expects in front of the 32 seed bytes. It is a format
/// constant, not key material.
const PKCS8_ED25519_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

/// A key file that cannot be read, or is not a key.
#[derive(Debug)]
pub enum SigningError {
    /// The file could not be read.
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// The file is readable but does not hold 64 hex characters.
    Format { path: PathBuf, reason: String },
    /// The file is accessible by a group or another user.
    Mode { path: PathBuf, mode: u32 },
    /// A witness record is malformed, or does not verify.
    Witness(String),
}

impl fmt::Display for SigningError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SigningError::Io { path, source } => {
                write!(
                    f,
                    "reading the signing key file {}: {source}",
                    path.display()
                )
            }
            SigningError::Format { path, reason } => {
                write!(f, "the signing key file {} {reason}", path.display())
            }
            SigningError::Mode { path, mode } => write!(
                f,
                "the signing key file {} is mode {mode:o}: it must be owner-only (0400 or 0600)",
                path.display()
            ),
            SigningError::Witness(reason) => write!(f, "model witness: {reason}"),
        }
    }
}

impl std::error::Error for SigningError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SigningError::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// The detached witness stored beside one manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Witness {
    /// The signature algorithm. Only [`ALGORITHM`] verifies today; a record
    /// naming anything else is refused rather than guessed at.
    pub algorithm: String,
    /// The first 8 hex characters of the SHA-256 of the signer's public key.
    pub key_id: String,
    /// The signature, hex.
    pub signature: String,
}

impl Witness {
    /// Encode for the `W` key.
    ///
    /// # Errors
    /// A [`SigningError::Witness`] if the record cannot be serialised, which
    /// with these three string fields it always can.
    pub fn encode(&self) -> Result<Vec<u8>, SigningError> {
        serde_json::to_vec(self).map_err(|e| SigningError::Witness(e.to_string()))
    }

    /// Decode a `W` value.
    ///
    /// # Errors
    /// A [`SigningError::Witness`] naming the record as malformed.
    pub fn decode(raw: &[u8]) -> Result<Self, SigningError> {
        serde_json::from_slice(raw)
            .map_err(|e| SigningError::Witness(format!("malformed witness record: {e}")))
    }
}

/// The model-artefact signing key, and the checks made with it.
///
/// Cloning is cheap (the key pair is shared); a [`Debug`] rendering never
/// prints key material, only the key id.
#[derive(Clone)]
pub struct ModelSigning {
    pair: Arc<Ed25519KeyPair>,
    public: Arc<[u8]>,
    key_id: Arc<str>,
}

impl fmt::Debug for ModelSigning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelSigning")
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

impl ModelSigning {
    /// A signing key from 64 hex characters (a 32-byte Ed25519 seed).
    ///
    /// # Errors
    /// [`SigningError::Format`] when the text is not 64 hex characters, or
    /// [`SigningError::Witness`] when the seed does not make a key pair.
    pub fn from_seed_hex(seed: &str) -> Result<Self, SigningError> {
        let path = PathBuf::from("<seed>");
        let seed = hex::decode(seed.trim()).map_err(|e| SigningError::Format {
            path: path.clone(),
            reason: format!("is not hex: {e}"),
        })?;
        let len = seed.len();
        let seed: [u8; 32] = seed.try_into().map_err(|_| SigningError::Format {
            path,
            reason: format!("holds {len} bytes, not the 32 of an Ed25519 seed"),
        })?;
        let mut der = PKCS8_ED25519_PREFIX.to_vec();
        der.extend_from_slice(&seed);
        let pair = Ed25519KeyPair::from_pkcs8(&der)
            .map_err(|e| SigningError::Witness(format!("the seed makes no Ed25519 key: {e}")))?;
        let public = pair.public_key().as_ref().to_vec();
        let key_id = key_id_of(&public);
        Ok(Self {
            pair: Arc::new(pair),
            public: public.into(),
            key_id: key_id.into(),
        })
    }

    /// A signing key from a file holding 64 hex characters.
    ///
    /// On Unix the file must be owner-only (`mode & 0o077 == 0`), the same rule
    /// the fleet's other key files follow: a seed any group or other user can
    /// read is a seed that has leaked, and it is refused before it is read.
    ///
    /// # Errors
    /// [`SigningError::Io`], [`SigningError::Mode`] or
    /// [`SigningError::Format`].
    pub fn from_key_file(path: &Path) -> Result<Self, SigningError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(path)
                .map_err(|source| SigningError::Io {
                    path: path.to_path_buf(),
                    source,
                })?
                .permissions()
                .mode();
            if mode & 0o077 != 0 {
                return Err(SigningError::Mode {
                    path: path.to_path_buf(),
                    mode: mode & 0o777,
                });
            }
        }
        let text = std::fs::read_to_string(path).map_err(|source| SigningError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_seed_hex(&text).map_err(|e| match e {
            SigningError::Format { reason, .. } => SigningError::Format {
                path: path.to_path_buf(),
                reason,
            },
            other => other,
        })
    }

    /// The key the runtime names, if any: reads [`KEY_FILE_ENV`] and, when it is
    /// set, loads the file it points at.
    ///
    /// # Errors
    /// Whatever [`ModelSigning::from_key_file`] refuses: a named file that is
    /// missing, loose or malformed is a startup failure, never a silent
    /// fall-back to unsigned pushes.
    pub fn from_runtime() -> Result<Option<Self>, SigningError> {
        match std::env::var_os(KEY_FILE_ENV) {
            None => Ok(None),
            Some(path) => Self::from_key_file(Path::new(&path)).map(Some),
        }
    }

    /// The identifier a witness names.
    #[must_use]
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    /// The public half, hex. Publish it so a client can verify a witness.
    #[must_use]
    pub fn public_key_hex(&self) -> String {
        hex::encode(&*self.public)
    }

    /// The witness for one manifest.
    #[must_use]
    pub fn witness(&self, repo: &str, digest: &Digest) -> Witness {
        let signature = self.pair.sign(&message(repo, digest));
        Witness {
            algorithm: ALGORITHM.to_owned(),
            key_id: self.key_id.to_string(),
            signature: hex::encode(signature.as_ref()),
        }
    }

    /// Check one witness against the manifest it names.
    ///
    /// # Errors
    /// [`SigningError::Witness`] naming the reason: an unknown algorithm, a
    /// witness from another key, or a signature that does not verify.
    pub fn verify(
        &self,
        repo: &str,
        digest: &Digest,
        witness: &Witness,
    ) -> Result<(), SigningError> {
        if witness.algorithm != ALGORITHM {
            return Err(SigningError::Witness(format!(
                "algorithm {:?} is not one this build verifies ({ALGORITHM})",
                witness.algorithm
            )));
        }
        if witness.key_id != *self.key_id {
            return Err(SigningError::Witness(format!(
                "signed by key {}, and this registry verifies with {}",
                witness.key_id, self.key_id
            )));
        }
        let signature = hex::decode(&witness.signature)
            .map_err(|e| SigningError::Witness(format!("the signature is not hex: {e}")))?;
        UnparsedPublicKey::new(&ED25519, &*self.public)
            .verify(&message(repo, digest), &signature)
            .map_err(|_| {
                SigningError::Witness(format!("the signature does not verify for {repo}@{digest}"))
            })
    }
}

/// The signed message: a domain separator, the repository, and the manifest
/// digest. The repository is in it so a witness cannot be replayed from one
/// repository into another.
fn message(repo: &str, digest: &Digest) -> Vec<u8> {
    let mut m = Vec::with_capacity(DOMAIN.len() + repo.len() + 1 + 71);
    m.extend_from_slice(DOMAIN);
    m.extend_from_slice(repo.as_bytes());
    m.push(0);
    m.extend_from_slice(digest.to_string().as_bytes());
    m
}

fn key_id_of(public: &[u8]) -> String {
    let hash = Sha256::digest(public);
    hex::encode(&hash[..4])
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

    fn digest(n: u8) -> Digest {
        Digest::Sha256([n; 32])
    }

    #[test]
    fn a_witness_verifies_for_the_manifest_it_signs() {
        let signing = ModelSigning::from_seed_hex(SEED).unwrap();
        let w = signing.witness("models/qwen", &digest(1));
        signing.verify("models/qwen", &digest(1), &w).unwrap();
        assert_eq!(w.key_id, signing.key_id());
        assert_eq!(w.algorithm, "ed25519");
    }

    #[test]
    fn a_witness_does_not_verify_for_another_digest_or_another_repository() {
        let signing = ModelSigning::from_seed_hex(SEED).unwrap();
        let w = signing.witness("models/qwen", &digest(1));
        assert!(signing.verify("models/qwen", &digest(2), &w).is_err());
        assert!(signing.verify("models/llama", &digest(1), &w).is_err());
    }

    #[test]
    fn a_witness_from_another_key_is_refused_by_name() {
        let mine = ModelSigning::from_seed_hex(SEED).unwrap();
        let other = ModelSigning::from_seed_hex(&"11".repeat(32)).unwrap();
        assert_ne!(mine.key_id(), other.key_id());
        let w = other.witness("models/qwen", &digest(1));
        let err = mine.verify("models/qwen", &digest(1), &w).unwrap_err();
        assert!(err.to_string().contains(other.key_id()), "{err}");
    }

    #[test]
    fn a_flipped_signature_byte_is_refused() {
        let signing = ModelSigning::from_seed_hex(SEED).unwrap();
        let mut w = signing.witness("models/qwen", &digest(1));
        let mut bytes = hex::decode(&w.signature).unwrap();
        bytes[0] ^= 1;
        w.signature = hex::encode(bytes);
        assert!(signing.verify("models/qwen", &digest(1), &w).is_err());
    }

    #[test]
    fn a_seed_file_that_others_can_read_is_refused_before_it_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("witness.key");
        std::fs::write(&path, SEED).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let err = ModelSigning::from_key_file(&path).unwrap_err();
            assert!(matches!(err, SigningError::Mode { .. }), "{err}");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        }
        ModelSigning::from_key_file(&path).unwrap();
    }

    #[test]
    fn a_short_seed_is_refused() {
        assert!(matches!(
            ModelSigning::from_seed_hex("00"),
            Err(SigningError::Format { .. })
        ));
        assert!(matches!(
            ModelSigning::from_seed_hex(&"zz".repeat(32)),
            Err(SigningError::Format { .. })
        ));
    }

    #[test]
    fn the_key_id_is_the_public_half_not_the_seed() {
        let a = ModelSigning::from_seed_hex(SEED).unwrap();
        let b = ModelSigning::from_seed_hex(&"22".repeat(32)).unwrap();
        assert_ne!(a.public_key_hex(), b.public_key_hex());
        assert_eq!(
            a.key_id(),
            key_id_of(&hex::decode(a.public_key_hex()).unwrap())
        );
    }
}
