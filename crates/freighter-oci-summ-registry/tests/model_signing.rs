// SPDX-License-Identifier: Apache-2.0
//! The model-artefact witness, end to end over a real metadata engine: a signed
//! manifest loads, and a tampered one does not.
//!
//! Run with `cargo test -p freighter-oci-summ-registry --test model_signing`.

use std::sync::Arc;

use summ_core::{keys, Digest, Timestamp};
use summ_meta::engine::{MetaEngine, WriteBatch};
use summ_meta::RedbEngine;
use summ_registry::model_signing::{ModelSigning, Witness};
use summ_registry::{ManifestPut, Reference, Registry, RegistryError, RegistryOptions};

const REPO: &str = "models/qwen";
const SEED: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

fn body(title: &str) -> Vec<u8> {
    format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json",
"config":{{"mediaType":"application/vnd.webfold.model.config.v1+json","digest":"sha256:{}","size":7}},
"layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar","digest":"sha256:{}","size":100}}],
"annotations":{{"org.opencontainers.image.title":"{title}"}}}}"#,
        "11".repeat(32),
        "22".repeat(32)
    )
    .into_bytes()
}

fn open(dir: &std::path::Path, signing: Option<ModelSigning>) -> (Arc<RedbEngine>, Registry) {
    let engine = Arc::new(RedbEngine::open(dir.join("meta.redb")).expect("open engine"));
    let options = RegistryOptions {
        // The test manifests name blobs this registry does not hold; the gate
        // under test is the witness, not reference validation.
        validate_references: false,
        model_signing: signing,
        ..RegistryOptions::default()
    };
    let registry = Registry::with_options(engine.clone() as Arc<dyn MetaEngine>, options);
    (engine, registry)
}

fn push(registry: &Registry, tag: &str, body: &[u8]) -> Digest {
    let reference = Reference::Tag(tag.to_owned());
    registry
        .put_manifest(&ManifestPut {
            repo: REPO,
            reference: &reference,
            body,
            content_type: Some("application/vnd.oci.image.manifest.v1+json"),
            now: Timestamp::from_secs(1_700_000_000),
        })
        .expect("push")
        .digest
}

#[test]
fn a_signed_manifest_loads_and_its_witness_is_stored_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let signing = ModelSigning::from_seed_hex(SEED).unwrap();
    let (engine, registry) = open(dir.path(), Some(signing.clone()));
    let pushed = body("signed");
    let digest = push(&registry, "v1", &pushed);

    let repo_id = registry.lookup_repo(REPO).unwrap().expect("repo interned");
    let raw = engine
        .get(&keys::manifest_witness(repo_id, &digest))
        .unwrap()
        .expect("the witness is written in the push's batch");
    let witness = Witness::decode(&raw).unwrap();
    assert_eq!(witness.key_id, signing.key_id());
    signing.verify(REPO, &digest, &witness).unwrap();

    let got = registry.get_manifest_by_tag(REPO, "v1").unwrap().expect("loads");
    assert_eq!(got.body, pushed);
    assert_eq!(got.digest, digest);
}

#[test]
fn a_manifest_body_tampered_under_its_digest_fails_verification() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, registry) = open(dir.path(), Some(ModelSigning::from_seed_hex(SEED).unwrap()));
    let pushed = body("model");
    let digest = push(&registry, "v1", &pushed);
    let repo_id = registry.lookup_repo(REPO).unwrap().unwrap();

    // A valid, differently-hashing body stored under the same digest: exactly
    // what an altered store returns, and what nothing used to check on a pull.
    let altered = body("modem");
    let mut batch = WriteBatch::new();
    batch.put(
        keys::manifest_body(repo_id, &digest),
        zstd::encode_all(&altered[..], 0).unwrap(),
    );
    engine.apply(&batch).unwrap();

    match registry.get_manifest_by_digest(REPO, &digest) {
        Err(RegistryError::WitnessInvalid { reason, .. }) => {
            assert!(reason.contains("does not hash"), "{reason}");
        }
        other => panic!("expected a witness refusal, got {other:?}"),
    }
}

#[test]
fn a_witness_from_another_key_or_flipped_fails_verification() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, registry) = open(dir.path(), Some(ModelSigning::from_seed_hex(SEED).unwrap()));
    let digest = push(&registry, "v1", &body("model"));
    let repo_id = registry.lookup_repo(REPO).unwrap().unwrap();

    let other = ModelSigning::from_seed_hex(&"11".repeat(32)).unwrap();
    let mut witness = other.witness(REPO, &digest);
    let mut batch = WriteBatch::new();
    batch.put(
        keys::manifest_witness(repo_id, &digest),
        witness.encode().unwrap(),
    );
    engine.apply(&batch).unwrap();
    match registry.get_manifest_by_digest(REPO, &digest) {
        Err(RegistryError::WitnessInvalid { reason, .. }) => {
            assert!(reason.contains(other.key_id()), "{reason}");
        }
        other => panic!("expected a witness refusal, got {other:?}"),
    }

    // Same key, one flipped signature byte.
    let signing = ModelSigning::from_seed_hex(SEED).unwrap();
    witness = signing.witness(REPO, &digest);
    let mut bytes = hex::decode(&witness.signature).unwrap();
    bytes[0] ^= 1;
    witness.signature = hex::encode(bytes);
    let mut batch = WriteBatch::new();
    batch.put(
        keys::manifest_witness(repo_id, &digest),
        witness.encode().unwrap(),
    );
    engine.apply(&batch).unwrap();
    assert!(matches!(
        registry.get_manifest_by_digest(REPO, &digest),
        Err(RegistryError::WitnessInvalid { .. })
    ));
}

#[test]
fn a_manifest_pushed_while_signing_was_off_is_refused_once_it_is_on() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, unsigned) = open(dir.path(), None);
    let digest = push(&unsigned, "v1", &body("legacy"));

    // The same store, now with the policy on: an unsigned manifest is refused,
    // never served on trust.
    let signed = Registry::with_options(
        engine as Arc<dyn MetaEngine>,
        RegistryOptions {
            validate_references: false,
            model_signing: Some(ModelSigning::from_seed_hex(SEED).unwrap()),
            ..RegistryOptions::default()
        },
    );
    assert!(matches!(
        signed.get_manifest_by_digest(REPO, &digest),
        Err(RegistryError::WitnessMissing { .. })
    ));
}
