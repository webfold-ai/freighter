# Cryptography: inventory and migration plan (Orca item 202, owner order e12760)

Status: DESIGN ONLY. No code is changed by this document. Inventory taken at `main` = `63722f0`.

**Owner requirement.** Use aws-lc-rs, ML-KEM / hybrid key exchange, BLAKE3 and SHAKE256 wherever we have the choice. Where a spec,
a peer or a persisted format removes that choice, the use stays, its reason is written down, and the computation goes through
aws-lc-rs whenever aws-lc-rs offers the algorithm.

**Answer first.**
- **aws-lc-rs is already the provider for most uses.** It is pinned at 1.18.0 (aws-lc-sys 0.44.0) and covers rustls 0.23,
  SigV4, Google RS256, the JWT verification in the Ory/CF backends and the Ed25519 model witness.
- **Hybrid key exchange.** rustls **0.23.36** is the pinned version, read from `Cargo.lock` and its source.
  - It ships `X25519MLKEM768` in the aws-lc-rs provider.
  - With the `prefer-post-quantum` feature (on in our graph) the group is offered **first**: `DEFAULT_KX_GROUPS` =
    `[X25519MLKEM768, X25519, secp256r1, secp384r1]`.
  - A loopback handshake on the build box negotiated `X25519MLKEM768` over TLS 1.3 (section 5).
- **The gaps that matter are:**
  - G1: outbound TLS from the auth path (JWKS from `auth.webfold.ai`) goes through **OpenSSL** (`reqwest` 0.12 `default-tls` → `native-tls`), not rustls. It is not hybrid.
  - G2: `ring` is in the shipped graph through `aws-sdk-s3`'s default `rustls` feature (rustls **0.21**, ring-only). The S3 client does not use that code path: `crates/freighter-storage/src/s3_client.rs:52-61` sets no HTTP client, so aws-smithy-runtime 1.12.0 `default_https_client` (`src/client/http.rs:85-95`) builds rustls with `CryptoMode::AwsLc`. The ring code is compiled in but unused.
  - G3: `sha2`, `hmac` 0.12 and `rand` are used directly for hashing, token MACs and key generation where aws-lc-rs, BLAKE3 or SHAKE256 can take over.
  - G4: inbound TLS is not freighter's. The binary serves plain HTTP behind an ingress, so whether clients get a hybrid group depends on the ingress (owner item O3).
- **What must stay sha256:**
  - OCI content digests (spec and clients).
  - The crates.io index `cksum` (cargo checks it).
  - SigV4 (AWS).
  - RS256 / ES256 for JWTs that our issuer and Cloudflare sign.
  - SHA-1 for the AWS SSO cache file name (AWS CLI layout).

  Each is computed through aws-lc-rs except one: the **resumable upload hasher**. It persists `sha2`'s serialisable state, and aws-lc-rs has no state export. That is owner item O1.

## 1. Inventory

Crate versions are from `Cargo.lock` at `63722f0`. "Shipped" is the graph of `-p freighter --no-default-features --features
filesystem-index-backend,ory-auth-backend` (`nix/package.nix:18`), with and without `oci`, read with `cargo tree --locked` on
the build box. Tests and dev-only code are excluded unless stated.

### 1.1 Crypto crates in the lock file

| Crate | Version(s) | Who pulls it in the shipped graph |
| --- | --- | --- |
| aws-lc-rs / aws-lc-sys | 1.18.0 / 0.44.0 | jsonwebtoken 10.3.0 (`aws_lc_rs`), rustls 0.23.36, rustls-webpki 0.103.15; with `oci`: ocync-distribution, summ-registry |
| rustls | 0.23.36 (features `aws_lc_rs`, `prefer-post-quantum`, `tls12`, `std`) | aws-smithy-http-client 1.2.0 (`rustls-aws-lc`), hyper-rustls 0.27.7, tokio-rustls 0.26.4; with `oci`: ocync-distribution, reqwest 0.13.5 |
| rustls (legacy) | 0.21.12 (ring only) + rustls-webpki 0.101.7, sct 0.7.1, hyper-rustls 0.24.2, tokio-rustls 0.24.1 | aws-smithy-http-client `legacy-rustls-ring`, enabled by aws-sdk-s3's default feature `rustls` (= aws-smithy-runtime `tls-rustls`) |
| ring | 0.17.14 | **shipped**: only via rustls 0.21.12 / rustls-webpki 0.101.7 / sct (above). `--all-features` adds jsonwebtoken 9.3.1, quinn-proto 0.11.13 and rcgen 0.14.10, all through the optional `lore` storage feature (`Tasmanian-Cloud/lore` @ `4bffa76b`) |
| openssl / openssl-sys / native-tls | 0.10.81 / 0.9.117 / 0.2.14 | reqwest 0.12.28 `default-tls` (freighter-auth `Cargo.toml:37`), via hyper-tls 0.6.0 / tokio-native-tls 0.3.1 |
| sha2 | 0.10.9 | freighter-auth, freighter-server (direct); p256 0.13.2 ← aws-sigv4 1.5.1 (`sigv4a`) |
| sha2 | 0.11.0 | aws-sdk-s3 1.138.0, aws-sigv4, aws-smithy-checksums 0.65.0 (forced); summ-registry, summ-storage, summ-server-handlers, iotadb-blobs (direct, `oci`) |
| hmac | 0.12.1 / 0.13.0 | 0.12.1: freighter-auth `fs-backend` (direct), rfc6979 ← ecdsa ← p256 ← aws-sigv4. 0.13.0: aws-sdk-s3, aws-sigv4, postgres-protocol 0.6.12 (forced) |
| sha1 / md-5 | 0.11.0 / 0.11.0 | aws-smithy-checksums (S3 checksum modes); md-5 also postgres-protocol (MD5 auth) |
| p256 / ecdsa | 0.13.2 / 0.16.9 | aws-sigv4 `sigv4a` (aws-sdk-s3 default feature) |
| jsonwebtoken | 10.3.0 (`aws_lc_rs`) shipped; 9.3.1 (ring) only via `lore` | freighter-auth `ory-backend` / `cf-backend` |
| blake3 | 1.8.8 | only via `lore` today (lore-base, lore-storage) |
| rand / getrandom | rand 0.9.5, 0.10.2; getrandom 0.2.17, 0.3.4, 0.4.3 | rand 0.9 direct in freighter-auth, freighter-server (test_e2e), summ-registry |
| uuid | 1.19.0 (v4, v7) | summ-server-handlers (v4: upload ids, API key), ocync-sync (v7: run ids) |
| crc32fast | 1.5.0 | ocync-sync cache file integrity (not cryptographic) |

### 1.2 Every cryptographic use in our code

`P` = path (shipped default / `oci` / test-only / unshipped carry-over). Provider = the crate that computes it today.

| # | Use | file:line | Kind | Provider today | P |
| --- | --- | --- | --- | --- | --- |
| U1 | crate tarball checksum written to the index (`cksum`) | `crates/freighter-server/src/api.rs:18,100` | hash SHA-256 | sha2 0.10.9 | shipped |
| U2 | internal error id (6 hex of SHA-256 of the message) | `crates/freighter-auth/src/error.rs:3,93` | hash SHA-256 (non-security fingerprint) | sha2 0.10.9 | shipped |
| U3 | fs-backend token: 21 random bytes | `crates/freighter-auth/src/fs_backend.rs:46-50` | RNG | rand 0.9 `rng()` (ChaCha12 seeded from getrandom) | `fs-backend`: only the `freighter-proof` package (`nix/deploy/flake.nix:91-95`, "self-minted auth proof variant only"); the deployed `freighter` package is `nix/package.nix:18` (ory) |
| U4 | fs-backend token at rest: HMAC-SHA224(pepper, token), stored in `owners.json` | `crates/freighter-auth/src/fs_backend.rs:10,69-75` | MAC | hmac 0.12.1 + sha2 0.10.9 | `fs-backend` |
| U5 | yes-backend token (32 alphanumerics) | `crates/freighter-auth/src/yes_backend.rs:8,38` | RNG | rand 0.9 | `yes-backend` (test only, never shipped) |
| U6 | Ory JWT verification, RS256 / ES256 against the JWKS of auth.webfold.ai | `crates/freighter-auth/src/ory_backend.rs:27-29,39,285,311` | signature verify | jsonwebtoken 10.3.0 → aws-lc-rs | shipped |
| U7 | JWKS fetch from auth.webfold.ai over HTTPS | `crates/freighter-auth/src/ory_backend.rs:187` (`reqwest::Client::builder()`), `crates/freighter-auth/Cargo.toml:37` (`default-tls`) | TLS client (key exchange, cert verify) | **native-tls → OpenSSL 0.10.81 / system libssl** | shipped |
| U8 | Cloudflare Access JWT verification, RS256 | `crates/freighter-auth/src/cf_access.rs:3-4,56,117,140` | signature verify | jsonwebtoken 10.3.0 → aws-lc-rs; JWKS fetch over the same native-tls reqwest | unshipped upstream carry-over |
| U9 | OCI registry API key: 2 × UUIDv4 = 244 random bits, hex | `crates/freighter-oci-summ-server-handlers/src/auth.rs:147-158` | RNG / token minting | uuid v4 → getrandom (OS CSPRNG) | `oci` |
| U10 | API key comparison | `crates/freighter-oci-summ-server-handlers/src/auth.rs:175-` | constant-time compare (hand-written fold) | own code | `oci` |
| U11 | upload session ids | `crates/freighter-oci-summ-server-handlers/src/handlers/uploads.rs:64`, `backend.rs:1121,2077` | RNG (unguessable id) | uuid v4 | `oci` |
| U12 | OCI blob / manifest digest of a pushed body (sha256, or sha512 when the push names it) | `crates/freighter-oci-summ-registry/src/registry.rs:7,711-724` | hash SHA-256/512 (content address, spec) | sha2 0.11 | `oci` |
| U13 | in-memory backend digests | `crates/freighter-oci-summ-server-handlers/src/memory.rs:32,242-266` | hash SHA-256/512 | sha2 0.11 | `oci` (test engine) |
| U14 | **resumable streaming upload hasher**, state persisted in `UploadSession.hasher_state` | `crates/freighter-oci-summ-storage/src/hasher.rs:31-32,38-120`; used at `upload.rs:136`, `store.rs:177` | hash SHA-256/512 with serialisable mid-state | sha2 0.11 (`crypto_common::hazmat::SerializableState`) | `oci` |
| U15 | digest type (sha256 / sha512 variants, wire encoding) | `crates/freighter-oci-summ-core/src/digest.rs:25-26` | format only, no computation | none | `oci` |
| U16 | blob-name mapping onto iotaDB (`oci/blobs/sha256-<hex>`) | `crates/freighter-oci-iotadb-blobs/src/lib.rs:158` | format only | none | `oci` |
| U17 | Ed25519 model-artefact witness: sign at push, verify at load | `crates/freighter-oci-summ-registry/src/model_signing.rs:30,135,167` | signature Ed25519 | aws-lc-rs | `oci` |
| U18 | witness key id = first 4 bytes of SHA-256(public key) | `crates/freighter-oci-summ-registry/src/model_signing.rs:32,300-303` | hash SHA-256 (identifier, persisted in witnesses) | sha2 0.11 | `oci` |
| U19 | ocync sha256 helper (sync engine digests and checks) | `crates/freighter-oci-ocync-distribution/src/sha256.rs:12`; callers `blob.rs:238,310`, `manifest.rs:123,155,273`, `ocync-sync/src/engine.rs:2001` | hash SHA-256 (OCI digest verify) | aws-lc-rs `digest::SHA256` | `oci` |
| U20 | rustls provider install (process-wide default) | `crates/freighter-oci-ocync-distribution/src/lib.rs:64-66`; callers `iotadb-blobs/src/lib.rs:134`, `ocync-distribution/src/google/mod.rs:90`, `aws/host.rs:137`, `auth/acr.rs` | TLS provider | rustls 0.23.36 + aws-lc-rs (hybrid first) | `oci` |
| U21 | outbound TLS: sync / proxy to upstream registries, iotaDB blob face | `ocync-distribution/src/client.rs:63-72`, `iotadb-blobs/src/lib.rs:135` (reqwest 0.13 `rustls-no-provider`) | TLS client | rustls 0.23.36 + aws-lc-rs | `oci` |
| U22 | AWS SigV4 for ECR (HMAC-SHA256 key chain, SHA-256 payload hash) | `crates/freighter-oci-ocync-distribution/src/aws/sigv4.rs:13,231-243` | MAC + hash (AWS protocol) | aws-lc-rs | `oci` |
| U23 | Google service-account JWT, RS256 sign | `crates/freighter-oci-ocync-distribution/src/google/service_account.rs:9-10,137` | signature RSA-PKCS1-SHA256 + RNG | aws-lc-rs (`SystemRandom`) | `oci` |
| U24 | AWS SSO token cache file name = hex(SHA-1(start URL)) | `crates/freighter-oci-ocync-distribution/src/aws/credentials/sso_token.rs:18,292` | hash SHA-1 (file-name compatibility with the AWS CLI) | aws-lc-rs `SHA1_FOR_LEGACY_USE_ONLY` | `oci` |
| U25 | S3 storage client: TLS, SigV4 / SigV4a, request checksums (CRC/SHA-1/SHA-256/MD5) | `crates/freighter-storage/Cargo.toml:24` (aws-sdk-s3 with default features) | TLS + MAC + hash + ECDSA P-256 (SigV4a) | aws-smithy-http-client rustls 0.23 + aws-lc-rs (used); rustls 0.21 + ring (compiled, legacy); sha2/hmac/sha1/md-5/p256 RustCrypto (aws-sigv4, aws-smithy-checksums) | shipped |
| U26 | Postgres index connection | `crates/freighter-pg-index/src/lib.rs:3,32` (`NoTls`) | none (plaintext); SCRAM/MD5 auth inside postgres-protocol (hmac 0.13, sha2 0.11, md-5) | postgres-protocol | `postgresql-index-backend` (not in the nix package) |
| U27 | inbound TLS | `crates/freighter/src/main.rs:161-162` (plain `TcpListener`), `deploy/systemd/freighter-oci-ingress.socket:1-6` | none in freighter: plaintext behind a TCP forward; TLS is the "managed private ingress" | outside this repo | — |
| U28 | ocync cache integrity | `crates/freighter-oci-ocync-sync/src/cache.rs:395,514` | CRC32 (not cryptographic, corruption check) | crc32fast | `oci` |
| U29 | sync run / image ids | `crates/freighter-oci-ocync-sync/src/lib.rs:266,279`, `engine.rs:410,899` | UUIDv7 (ordering ids, not secrets) | uuid | `oci` |
| U30 | test keys and test JWKS | `crates/freighter-auth/src/ory_testkit.rs`, `model_signing.rs:311` (`rand::random` seed in tests) | RNG + signatures (test only) | aws-lc-rs, rand | test only |

No password hashing exists: freighter stores no passwords. Login is through the issuer (Ory) or a random token (fs-backend, U3/U4).

## 2. Replacement, or the constraint that keeps it

What aws-lc-rs 1.18.0 offers, read from its source on the build box:
- **Digests**: SHA-1 (legacy), SHA-224/256/384/512/512_256 and **SHA3-256/384/512** (`src/digest/sha.rs`).
- **KEM**: `ML_KEM_512/768/1024` (`src/kem.rs`, stable).
- **Signatures**: ML-DSA-44/65/87, behind the `unstable` feature (`src/unstable/signature.rs`).

It has **no public SHAKE256 and no BLAKE3**. SHAKE256 appears only inside its ML-DSA code. So:
- BLAKE3 comes from the `blake3` crate. Version 1.8.8 is already in the lock; its licence `CC0-1.0 OR Apache-2.0 OR Apache-2.0 WITH LLVM-exception` is in the `deny.toml` allow-list.
- SHAKE256 comes from RustCrypto `sha3`. It is `MIT OR Apache-2.0` and already in the box's cargo cache (0.10.8 to 0.12.0) but not in our lock. The alternative is unsafe FFI into `aws-lc-sys`.

| # | Decision | Replacement / reason it stays |
| --- | --- | --- |
| U1 | **STAYS SHA-256, computed through aws-lc-rs** | cargo verifies the `.crate` against the index `cksum` (SHA-256); the crates.io index format fixes it. `sha2::Sha256::digest` → `aws_lc_rs::digest::digest(&SHA256, ..)`. |
| U2 | **REPLACE → BLAKE3** | Internal, not persisted, not interoperable: `blake3::hash(msg)` first 3 bytes in hex (the same 6 hex chars). Error ids change format once; nothing stores them. |
| U3 | **REPLACE → aws-lc-rs RNG** | `aws_lc_rs::rand::SystemRandom::fill`, so one CSPRNG for the whole process (the AWS-LC DRBG). |
| U4 | **REPLACE → keyed BLAKE3, versioned** (owner O2) | The token MAC is internal. New tokens: `blake3::keyed_hash(KDF(pepper), token)`, with the key derived by `blake3::derive_key("freighter fs-backend token v2", pepper)` because the pepper is 18 bytes and the key must be 32. **Persisted format**: `owners.json` holds HMAC-SHA224 values. Plan: a `v2` tag on stored hashes; verification accepts v1 (HMAC-SHA224 through `aws_lc_rs::hmac::HMAC_SHA224`, no RustCrypto) and v2; new tokens are v2; v1 entries expire when re-issued. Removes direct hmac 0.12 / sha2 0.10. |
| U5 | **REPLACE → aws-lc-rs RNG** | Same as U3 (test-only backend, but keeps one RNG). |
| U6 | **STAYS RS256 / ES256, already aws-lc-rs** | The issuer (Ory Hydra at auth.webfold.ai) chooses the signing algorithm; `ALLOWED = [RS256, ES256]` must match what it publishes. jsonwebtoken 10.3.0's `Algorithm` enum (read on the box) is HS256/384/512, ES256/384, RS256/384/512, PS256/384/512 and EdDSA: there is no ML-DSA, so a PQ JWT signature cannot be verified with this crate even if the issuer published one. Revisit when both the issuer and the crate support it. |
| U7 | **REPLACE → rustls 0.23 + aws-lc-rs, hybrid first** | freighter-auth: `reqwest` without `default-tls`, with `rustls-tls-native-roots-no-provider` (0.12) or move to the workspace's reqwest 0.13 `rustls-no-provider`, plus an explicit provider install at startup. Removes OpenSSL/native-tls from the shipped graph. The JWKS channel then offers X25519MLKEM768 first; whether it is *negotiated* depends on auth.webfold.ai's TLS terminator (owner O4). |
| U8 | **STAYS RS256** (Cloudflare signs it); TLS as U7 | Unshipped carry-over; inherits the U7 reqwest change for free. |
| U9 | **REPLACE → aws-lc-rs RNG, 256 bits** | `SystemRandom::fill(&mut [u8; 32])`, hex. Fixes the 244-bit shortfall noted in its own comment; keeps the hex format and length (64 chars), so existing keys stay valid. Lifted summ file: UPSTREAM.md delta entry required. |
| U10 | **KEEP the lifted fold** | aws-lc-rs 1.18.0 has `constant_time::verify_slices_are_equal` (`src/constant_time.rs:20`), but it returns early on unequal *length*. The key length is not public: `ApiKey::new(key)` (`auth.rs:132`) accepts an operator-configured key of any length, and the lifted fold deliberately hides both the position of the first difference and the length (`auth.rs:170-190`). Swapping it would weaken that. It is a compare, not a primitive, so no provider question arises. |
| U11 | **KEEP uuid v4** (not a secret: ids are unguessable but authorise nothing alone; the upload is scoped to the authenticated repo) | Optional: draw from `SystemRandom` for one RNG. Low priority. |
| U12, U13 | **STAYS SHA-256 / SHA-512, computed through aws-lc-rs** | OCI image-spec and distribution-spec: content digests are `sha256` (required) and `sha512` (registered); every client verifies them. `aws_lc_rs::digest::{SHA256, SHA512}`. |
| U14 | **STAYS SHA-256 / SHA-512 — provider is owner O1** | Same spec constraint. aws-lc-rs `digest::Context` is `Clone` but has **no state export**, and this hasher's whole design is that its mid-state is persisted in the upload session so a chunked upload resumes on any process (`hasher.rs:12-20`). Switching to aws-lc-rs loses cross-process resume or needs unsafe access to `SHA256_CTX` through aws-lc-sys. `sha2` 0.11 is forced anyway by aws-sdk-s3 / aws-sigv4 / aws-smithy-checksums, so keeping it here adds no crate. |
| U15, U16 | **STAYS** (format; follows U12) | No computation. |
| U17 | **STAYS Ed25519 on aws-lc-rs**; ML-DSA as a second witness is owner O5 | Ed25519 is the witness algorithm already recorded in pushed witnesses and in `docs/OCI-SIGNING.md`. aws-lc-rs 1.18 has ML-DSA-65 only under `unstable`; a hybrid witness (Ed25519 + ML-DSA-65) is possible but changes the witness format. |
| U18 | **STAYS SHA-256 through aws-lc-rs** (persisted) or **BLAKE3 with a version bump** | The key id is written into witnesses already stored; changing it breaks lookup of existing witnesses. Recommend: compute through aws-lc-rs (`digest::SHA256`), keep the format. |
| U19 | **STAYS, already aws-lc-rs** | OCI digests. Nothing to do. |
| U20, U21 | **STAYS, already aws-lc-rs, already hybrid-first** | rustls 0.23.36 `aws_lc_rs::default_provider()` with `prefer-post-quantum` → `X25519MLKEM768` first. Move the install from a lazily-called helper in a lifted crate to **one call at the top of `main`** so every TLS client in the process (including U7, U25) gets the same provider. |
| U22 | **STAYS HMAC-SHA256 / SHA-256, already aws-lc-rs** | AWS SigV4 protocol. |
| U23 | **STAYS RS256, already aws-lc-rs** | Google OAuth service-account assertion protocol. |
| U24 | **STAYS SHA-1, already aws-lc-rs** | The file name must equal the AWS CLI's cache file name; it is not a security use. |
| U25 | **REPLACE the feature set** (predicted, to be measured in PR-2) | `aws-sdk-s3 = { default-features = false, features = ["default-https-client", "rt-tokio", "http-1x"] }`. Dropping `rustls` removes `legacy-rustls-ring` → rustls 0.21 / ring / sct / webpki 0.101. Dropping `sigv4a` removes p256 / ecdsa / rfc6979 / hmac 0.12 / sha2 0.10 *if* nothing else needs them. The S3 client then uses aws-smithy-http-client `rustls-aws-lc` (which sets `rustls/prefer-post-quantum`). **Stays inside the SDK**: aws-sigv4 / aws-smithy-checksums use RustCrypto sha2 0.11, hmac 0.13, sha1, md-5. They are AWS protocol (SigV4, S3 checksum modes) and not configurable: a forced transitive, listed in §3. |
| U26 | **No change in this plan; noted** | Plaintext Postgres (`NoTls`). The pg backend is not in the shipped package. If it is ever shipped off-host, use `tokio-postgres-rustls` with the aws-lc-rs provider. postgres-protocol's SCRAM-SHA-256 (hmac 0.13 / sha2 0.11) / MD5 is the Postgres wire protocol: a forced transitive. |
| U27 | **Owner O3** | Freighter does not terminate TLS. Hybrid key exchange for clients depends on the ingress. |
| U28, U29 | **Not cryptographic, unchanged** | CRC32 detects corruption of a local cache file; UUIDv7 ids are ordering ids. |
| U30 | **Test only**: rand in tests may stay; use `SystemRandom` where a test mints a key | — |

## 3. Migration: small PRs, in order

Every PR is gated on the box (box-run, `df -m /` first, own target dir removed after). Every PR must:
- keep the workspace tests green;
- keep the **P1c conformance profile at 74 passed / 0 failed / 5 skipped** (`docs/REGISTRY-PLAN.md`, the `fs` and `iotadb` backends);
- keep the shipped feature-OFF dependency graph at or below the previous PR's.

Each PR that edits a lifted file (summ, ocync, or Cloudflare-origin code) adds a delta entry to `UPSTREAM.md`, and the file keeps its upstream header and copyright lines (section 6).

| PR | Change | Uses | Acceptance test (new, in the PR) |
| --- | --- | --- | --- |
| **PR-1** One process-wide provider | `freighter` `main.rs`: install `rustls::crypto::aws_lc_rs::default_provider()` once, before any client is built; the lazy `install_crypto_provider()` calls stay as no-ops. Add `crates/freighter/tests/tls_hybrid.rs`: an in-memory rustls client and server built from the process default provider, handshake, assert `negotiated_key_exchange_group().name() == NamedGroup::X25519MLKEM768` and TLS 1.3. | U20 | The handshake test (the same shape as the box probe in §5). Negative control: the same test with the provider's kx groups restricted to `X25519` must report `X25519`, so a test that passes on anything is ruled out. |
| **PR-2** S3 SDK features | `freighter-storage`: `aws-sdk-s3` with `default-features = false`, `["default-https-client", "rt-tokio", "http-1x"]` (no `rustls`, no `sigv4a`). | U25 | `cargo tree -i ring` on the shipped feature sets is empty (the `deny` bans of PR-7 make it a gate). The storage crate's tests pass, plus the S3 path of the staging proof (if `sigv4a` turns out to be needed by a backend we use, keep it and list p256 as a forced transitive). |
| **PR-3** Auth TLS off OpenSSL | `freighter-auth`: reqwest without `default-tls`; rustls through the process provider. `freighter-client`: the same where it builds a client. | U7, U8 | `cargo tree -i openssl-sys` and `-i native-tls` on the shipped feature sets are empty. An ory-testkit test fetches a JWKS over **TLS** from a loopback rustls server and asserts the server saw `X25519MLKEM768`. Today's testkit serves HTTP, so the PR extends it with a TLS listener (test-only feature). |
| **PR-4** Hashes and RNG through aws-lc-rs | U1 `api.rs` → `aws_lc_rs::digest::SHA256`; U3/U5/U9 → `SystemRandom`; U9 → 32 random bytes; U12/U13 → `aws_lc_rs::digest` (sha256, sha512); U18 → aws-lc-rs SHA-256 (format unchanged). U10 is not touched. | U1, U3, U5, U9, U12, U13, U18 | Known-answer tests: the empty string and `"abc"` for SHA-256 / SHA-512 equal the FIPS 180-4 vectors. A crate published before and after the change has the same index `cksum`. An existing witness still verifies (U18 unchanged). API key length = 64 hex. Conformance 74/0/5. |
| **PR-5** BLAKE3 for internal digests | `blake3` 1.8.8 as a direct dependency; U2 error id → BLAKE3. | U2 | Unit test: error id is 6 lowercase hex chars and stable for the same message. |
| **PR-6** fs-backend token MAC v2 | Keyed BLAKE3 with a derived key (U4); stored hashes carry a version; v1 verified through `aws_lc_rs::hmac::HMAC_SHA224`. Removes direct `hmac` and `sha2` from freighter-auth. Needs O2. | U4 | An `owners.json` written by the current release (fixture) still authenticates its tokens. A newly minted token is stored as v2 and authenticates. A v1 hash with one bit flipped is refused. The proof run of `nix/deploy` (`freighter-proof`, fs-backend) passes. |
| **PR-7** The tree gate | `deny.toml`: add `[bans]`. Deny `ring`, `openssl`, `openssl-sys`, `native-tls`, `sha2`, `hmac`, `sha1`, `md-5`, `p256`, each with `wrappers = [...]` naming only the forced parents below. Run `cargo deny check bans` once per shipped feature set (the deployed ory package, the same with `oci`, and the `freighter-proof` fs-auth package), not `--all-features`. Set `exclude-dev = true`, because test-only uses stay: `sha2` 0.11 is a dev-dependency of `freighter-oci-iotadb-blobs` (`Cargo.toml:23-25`, used in `tests/common/face.rs:17`), and `rand` is a dev-dependency of `freighter-oci-summ-registry` (`Cargo.toml:24-27`). | all | The `cargo deny` run is the test: red if any banned crate is reachable outside its listed wrapper. Negative control: re-adding `sha2` as a direct dependency of freighter-server makes it red. |
| **PR-8** (only after O1) the upload hasher | Per O1's answer: keep `sha2` 0.11 in `summ-storage` (listed as an allowed wrapper in PR-7), **or** move to aws-lc-rs and give up cross-process resume. | U14 | The resumable-upload tests in `freighter-oci-summ-storage` (resume after a process restart) and conformance 74/0/5. |
| **PR-9** (only after O5) PQ witness | Ed25519 + ML-DSA-65 dual witness, `aws-lc-rs/unstable`. | U17 | Existing Ed25519 witnesses verify. New dual witnesses verify, and either half alone with a flipped bit is refused. |

**Forced transitives that remain after PR-1 to PR-7** (the `wrappers` of PR-7). Each is predicted until PR-2 and PR-7 measure it:
- `sha2` 0.11 / `hmac` 0.13 / `sha1` / `md-5` from **aws-sigv4** and **aws-smithy-checksums**: the AWS SigV4 protocol and the S3 checksum modes, computed by the SDK.
- `hmac` 0.13 / `sha2` 0.11 / `md-5` from **postgres-protocol**: SCRAM-SHA-256 and MD5 auth, only with `postgresql-index-backend`.
- `sha2` 0.11 in **freighter-oci-summ-storage** (U14), if O1 keeps it.
- `ring` and jsonwebtoken 9 only through the optional **`lore`** feature (lore-credential, quinn-proto, rcgen in Tasmanian-Cloud/lore @ `4bffa76b`). This is not a shipped feature set. It is fixed upstream in lore, not here (rule R6).

## 4. Owner decisions (each with a recommendation)

- **O1, the resumable upload hasher (U14).** Keep `sha2` 0.11 there (recommended), or move it to aws-lc-rs and accept that a chunked upload resumes only on the process that started it.
  - Recommendation: **keep `sha2` 0.11** as the one listed exception.
  - It is already forced by the AWS SDK, so the exception adds no crate.
  - The alternative turns chunked uploads into a sticky-session/HA constraint. The design of `hasher.rs` exists to avoid that.
- **O2, the fs-backend token MAC (U4).** Rotate to keyed BLAKE3 with dual verification (recommended), or keep HMAC-SHA224 computed through aws-lc-rs.
  - Recommendation: **keyed BLAKE3 v2 with v1 still accepted**. The owner's rule says BLAKE3 for internal tokens.
  - Cost: one versioned format in `owners.json`.
  - Weight: low. fs-backend ships only in the `freighter-proof` package (self-minted proof), not in the deployed one, so v1 entries exist only in proof data directories.
- **O3, inbound TLS (U27).** Freighter serves plaintext behind a TCP forward, and TLS belongs to a "managed private ingress" outside this repo.
  - Option A (recommended): freighter terminates TLS itself with tokio-rustls 0.26 + the aws-lc-rs provider. The hybrid group is then ours and is tested by PR-1's test against the real listener.
  - Option B: require the ingress to offer X25519MLKEM768 first, and verify it with a handshake probe in the health unit.
  - Recommendation: **A** for any listener that leaves the host. The loopback listener can stay plain.
- **O4, prefer or require hybrid.** rustls offers X25519MLKEM768 first and falls back to X25519 when the peer lacks it. Requiring it means restricting `kx_groups` to `[X25519MLKEM768]`, which breaks any peer without ML-KEM support: upstream registries in `freighter sync` and the proxy, S3, and possibly the issuer's terminator.
  - Recommendation: **prefer** on every outbound client.
  - **Require** only on our own listener (O3-A) and on the JWKS channel to auth.webfold.ai, once a probe shows its terminator negotiates X25519MLKEM768.
  - Record the negotiated group in a startup log line, so the choice can be checked from the running system.
- **O5, a PQ signature for the model witness (U17).** Add ML-DSA-65 next to Ed25519 (aws-lc-rs `unstable` feature, API not yet stable), or wait.
  - Recommendation: **wait** for ML-DSA to leave `unstable` in aws-lc-rs.
  - Ed25519 forgery needs a quantum computer at signing-key scale, and the witness has no long-lived confidentiality to harvest. Hybrid key exchange (harvest-now-decrypt-later) is the urgent part, and PR-1 to PR-3 cover it.
- **O6, SHAKE256.** Nothing in freighter needs an extendable-output function today. BLAKE3 covers internal digests and keyed MACs, and SHA-256/512 are fixed by specs.
  - If SHAKE256 is wanted for a specific use (for example a domain-separated KDF), it comes from RustCrypto `sha3` (MIT OR Apache-2.0), because aws-lc-rs 1.18 does not expose SHAKE.
  - Recommendation: **do not add `sha3` until a concrete use exists**. A crate with no caller is a dependency without a consumer.
- **O7, FIPS.** Out of scope; it stays as recorded in `UPSTREAM.md`: the `non-fips` default, because `fips` needs Go and the box has no Go. Noted only so nobody reads "aws-lc-rs" as "FIPS".

## 5. Measurements (build box 10.0.63.10, 2026-12-12)

- **Disk.** Workstation `df -m /`: 24650 MB free (95 % used); no cargo was run on the workstation. Box `df -m /` was 47707 MB free at the first run. Other lanes then took it to 7855 MB, which is below the 8000 MB build floor, so nothing was built at that point. It recovered to 13047 MB before the probe and was 10220 MB after it.
- **Licences.**
  - aws-lc-rs 1.18.0: `ISC AND (Apache-2.0 OR ISC)`.
  - aws-lc-sys 0.44.0: `ISC AND (Apache-2.0 OR ISC) AND Apache-2.0 AND MIT AND BSD-3-Clause AND (Apache-2.0 OR ISC OR MIT) AND (Apache-2.0 OR ISC OR MIT-0)`. Its LICENSE text covers the AWS-LC, BoringSSL and OpenSSL lineage.
  - blake3 1.8.8: `CC0-1.0 OR Apache-2.0 OR Apache-2.0 WITH LLVM-exception`.
  - sha3: `MIT OR Apache-2.0`.

  Every term is in the `deny.toml` allow-list except **`MIT-0`**. It occurs only inside an `OR` with Apache-2.0 / ISC / MIT, so cargo-deny's `OR` evaluation passes it; this was not run here, and PR-7 runs `cargo deny check licenses`. aws-lc-rs and aws-lc-sys are already in the lock and already pass the current licence check.
- **Toolchain on the box.** cargo / rustc 1.96.0, cmake 3.28.3, gcc 13.3.0, clang, perl. No Go: the `fips` feature cannot build there, which matches O7.
- **Build and handshake probe.** A throw-away crate pinned to the lock's versions: `rustls =0.23.36` (`aws_lc_rs`, `prefer-post-quantum`, `std`, `tls12`), `aws-lc-rs =1.18.0`, `aws-lc-sys =0.44.0`, `rcgen =0.14.10`, offline, own target dir. Result:
  - It built aws-lc-sys from source and ran a loopback handshake. The probe's own lock file confirmed the three versions; wall time was 3 min 30 s; the target dir was 131 MB.
  - Output:
    ```
    provider kx order: ["X25519MLKEM768", "X25519", "secp256r1", "secp384r1"]
    client negotiated: Some(X25519MLKEM768) Some(TLSv1_3)
    server negotiated: Some(X25519MLKEM768)
    ```
  - The probe and its target were deleted in the same command, and the box-run target dir `.target/corbina` was removed after.
  - Scope: this proves **our** rustls configuration negotiates the hybrid group between two of our endpoints. It says nothing about external peers (O4).
  - Baseline: the same probe with `X25519` only was not run; PR-1's negative control does that.
- **Not measured here:**
  - The graph after PR-2's feature change (predicted in §2 U25, measured in PR-2).
  - `cargo deny` itself.
  - The conformance suite: no code changed, so 74/0/5 at `main` stands as recorded in `docs/REGISTRY-PLAN.md`.
  - Whether auth.webfold.ai's terminator negotiates X25519MLKEM768 (O4).

## 6. Attribution (owner addition)

Rule for every PR above: lifted upstream code keeps its upstream attribution.
- A changed file from summ or ocync keeps its `SPDX-License-Identifier` and `Lifted from <upstream> at <sha>` header lines and its original copyright notices.
- Each change gets a delta entry in `UPSTREAM.md`, in the style of the existing "Delta of ..." sections.
- Cloudflare-origin files keep their history and are listed as changed from cloudflare/freighter.

Files this plan touches, by origin:
- **summ**: `registry.rs`, `memory.rs`, `auth.rs`, `uploads.rs`, `backend.rs`, `hasher.rs`.
- **ocync**: only the provider-install call site.
- **Cloudflare-origin**: `fs_backend.rs`, `error.rs`, `api.rs`, `yes_backend.rs`, `cf_access.rs`.
- **Our own**: `ory_backend.rs`, `model_signing.rs`, `main.rs`, `freighter-storage/Cargo.toml`.

Check of `NOTICE` / `UPSTREAM.md` / `README.md` at `63722f0`. These gaps are reported here; the full table belongs to the consolidation lane:
1. **`UPSTREAM.md` does not mention cloudflare/freighter at all.**
   - Its table covers summ and ocync only.
   - There is no recorded upstream commit for the fork point. This checkout is a shallow clone (`git rev-parse --is-shallow-repository` = true), so its 46 visible commits say nothing about whether the full history holds the Cloudflare commits. The fork point has to be read from a full clone and written into `UPSTREAM.md`.
   - There is no "changes from upstream" list for the Cloudflare-origin crates: freighter, freighter-server, freighter-auth, freighter-client, freighter-api-types, freighter-storage, freighter-fs-index, freighter-pg-index.
2. **`NOTICE`** names cloudflare/freighter as the fork origin, which is correct. It carries no Cloudflare copyright line: the upstream had no licence file or NOTICE (stated in NOTICE itself), so there is no notice text to reproduce. `[workspace.package] authors` still names the two Cloudflare authors, which is consistent.
3. **The `freighter-oci-summ-registry` row says "None to `src/` or `tests/`"**, but `src/model_signing.rs` (#26) is our own file in that lifted crate. It has an SPDX line, correctly without "Lifted from", and no delta entry.
4. **`README.md:123` and `README.md:129` are stale.** They say "Neither this fork nor upstream ships a LICENSE file" and "There is no SECURITY.md", but `LICENSE-MIT`, `LICENSE-APACHE` and `SECURITY.md` exist.
5. **Cloudflare-origin `.rs` files carry no per-file header.** Upstream had none, so this is consistent, but our changes to them are recorded nowhere except git (see 1).
6. **`nix/deploy/README.md:10` and the comment at `nix/deploy/flake.nix:91` are stale.** They say the deployed `freighter` package uses `cloudflare-auth-backend`, but it is built from `nix/package.nix:18` with `ory-auth-backend`.
