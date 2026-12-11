# Model-artefact witnesses on the OCI surface

A witness is a detached signature over a manifest's digest, written when the manifest is pushed and checked when it is served. It exists only with the cargo feature `oci` and `service.oci.enabled: true`, like the rest of the OCI surface, and it is off unless a key file is named:

```yaml
service:
  oci:
    enabled: true
    data_dir: <the OCI data directory>
    model_signing_key_file: <a file holding the witness seed>   # optional
```

A key file named without `service.oci.enabled` is refused at startup rather than ignored.

## What it proves, and what it does not

An OCI artefact is content-addressed: a client that pins a digest gets exactly those bytes *if* the bytes it gets are the ones the digest names. Digest checking happens when a manifest is pushed, not when it is served, so a store whose metadata was altered can return a body under a digest it no longer hashes to and nothing in the pull path would notice. A model image is loaded by digest, which makes that the point where a signature buys something.

With a witness policy configured, every read that serves a manifest body does two checks:

1. **the body hashes to the digest it is served under** - recomputed at read time;
2. **the witness verifies** for that digest and that repository name, under this registry's key.

It does not prove that the artefact is the one a client wants: a witness is per digest, so a tag that has been moved points at a different, separately witnessed manifest. Pin digests when the identity matters. It also does not cover blob bytes directly - a manifest names its layers by digest, and the blob store verifies a blob's digest as it is written and read - nor `HEAD` requests, which return metadata and no body, nor the discovery API, which serves records rather than manifest bytes.

## The record

The witness lives under `W <repo> <digest>` in the metadata store, written in the same atomic batch as the manifest, its edges and its tag, so a manifest cannot exist without the witness its push wrote. Its value is JSON:

```json
{"algorithm": "ed25519", "key_id": "1a2b3c4d", "signature": "<128 hex characters>"}
```

`key_id` is the first 8 hex characters of the SHA-256 of the public key. The signed message is `freighter-model-witness-v1\0<repository>\0<digest>`: the repository is in it so a witness cannot be replayed from one repository into another.

Deleting a manifest deletes its witness, and a repository sweep takes the whole `W` range with the rest of the repository.

## The key

The key is never in the repository or in the configuration. The file holds 64 hex characters: a 32-byte Ed25519 seed. On Unix it must be owner-only (`mode & 0o077 == 0`, so 0400 or 0600); a seed a group or another user can read is refused before it is read. The public half is derived at start-up and can be printed with `ModelSigning::public_key_hex` so a client can verify a witness itself.

What turning it on means for an existing registry: every manifest pushed before the policy was enabled has no witness, and pulling one is refused, not served. That is what a fail-closed policy is for, and it is the fact to know before the switch.

## Tests

- `crates/freighter-oci-summ-registry/tests/model_signing.rs` - over a real metadata engine: a signed manifest loads and its witness is stored with it; a manifest body tampered under its digest fails; a witness from another key or with a flipped byte fails; a manifest pushed while signing was off is refused once it is on.
- `crates/freighter-oci-summ-registry/src/model_signing.rs` - the key file's rules (an owner-readable seed is refused, a short seed is refused), and that a witness verifies only for its own digest and repository.
