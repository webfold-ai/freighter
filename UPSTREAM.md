# Upstream take-ins

Hard forks taken INTO this workspace (the house pattern used for Dynamo/uzu in webtrainer): the source is copied at a recorded
upstream commit, crates are renamed with the `freighter-oci-` prefix, the original library name is kept through `[lib] name`
so source files keep their `use summ_core::...` paths, each crate has a standalone `Cargo.toml` with a
`[package.metadata.upstream]` note, and the upstream licence text is kept unchanged at the repository root (`LICENSE.summ`,
`LICENSE.ocync`, `LICENSE.trow`). Every lifted `.rs` file starts with two added comment lines (`SPDX-License-Identifier: Apache-2.0` and `Lifted from <upstream> at <sha>; see UPSTREAM.md`); original copyright notices are untouched. The licence of each crate is also stated in its manifest and in the table below.

What is wired (P1b): only the `/v2` routes of `freighter-oci-summ-server-handlers`, with `summ-registry`, `summ-meta` (RocksDB engine) and `summ-storage` behind them, mounted by `freighter-server` behind the cargo feature `oci` AND `service.oci.enabled` (both default off). Not wired: the ocync crates, the discovery API, the web UI, pull counters, purge and the sweeper, and the `StorageProvider` trait (phase P2). Equivalence with the upstream product is not claimed.

| Our crate | Upstream repo + path | Upstream commit | Changes from upstream |
| --- | --- | --- | --- |
| `freighter-oci-summ-core` (lib `summ_core`) | summcr/summ `summ-core` | `1b1604b943e951e278477294b783d72d5707eec7` | None to `src/` or `tests/`. Standalone manifest (workspace-inherited versions written out). |
| `freighter-oci-summ-meta` (lib `summ_meta`) | summcr/summ `summ-meta` | `1b1604b943e951e278477294b783d72d5707eec7` | The RocksDB engine (`rocks_engine.rs`, `RocksEngine`) is behind a new cargo feature `rocksdb`, **off by default** (`src/lib.rs`: the two `#[cfg(feature = "rocksdb")]` lines on `pub mod rocks_engine;` and `pub use rocks_engine::RocksEngine;`) (`rocksdb` is an optional dependency; upstream has it as a hard dependency). `tests/engine.rs`: the RocksDB cases are gated on the same feature. One doctest in `version.rs` names `RocksEngine` and is changed from `no_run` to `ignore`. The `redb` feature is unchanged; the self dev-dependency trick is dropped (run its tests with `--features redb`). |
| `freighter-oci-summ-registry` (lib `summ_registry`) | summcr/summ `summ-registry` | `1b1604b943e951e278477294b783d72d5707eec7` | None to `src/` or `tests/`. Standalone manifest; its tests use the pure-Rust redb engine through the dev-dependency, so they run without RocksDB. |
| `freighter-oci-summ-storage` (lib `summ_storage`) | summcr/summ `summ-storage` | `1b1604b943e951e278477294b783d72d5707eec7` | None. Used as lifted (P1b): summ's filesystem `BlobStore` is what stores blobs when the OCI surface is on (host-local disk). The seam over the iotaDB S3 face (this `BlobStore` or the `StorageProvider` trait) is decided in phase P2, after item 204. |
| `freighter-oci-summ-server-handlers` (lib `summ_server`) | summcr/summ `summ-server` | `1b1604b943e951e278477294b783d72d5707eec7` | Dropped: `main.rs` (the binary) and `splash.rs` (startup banner). Kept: `/v2` handlers, discovery API, auth modes, pull counters, `ui/` and `ui.rs`, `seam`, `memory`, `config`, and `backend.rs` (the module that names the concrete engine) with `Engine::Rocks` gated on the `rocksdb` feature. Features `redb` / `rocksdb` pass through to `summ-meta`. `tests/purge.rs` and `tests/concurrency.rs` use `TEST_ENGINE` (RocksDB when that feature is on, else redb); `tests/wiring.rs` compares both engines and is gated on both features (not run in P0). |
| `freighter-oci-ocync-distribution` (lib `ocync_distribution`) | clowdhaus/ocync `crates/ocync-distribution` | `37474712c70d1d1e8d21cc0b5359e528496ed068` | Default feature is `non-fips` (upstream: `fips`, whose `aws-lc-fips-sys` needs a Go toolchain); `fips` stays selectable. Reason, recorded: the `fips` feature builds the AWS-LC FIPS module (Go toolchain and a validated-module build), which the build hosts and the nix package do not provide, and no FIPS requirement exists today; revisit if one appears. `rust-version` and `[lints] workspace = true` dropped (the workspace root differs). No source changes. Not taken in: the crate directory's `README.md` and `CLAUDE.md`. |
| `freighter-oci-ocync-sync` (lib `ocync_sync`) | clowdhaus/ocync `crates/ocync-sync` | `37474712c70d1d1e8d21cc0b5359e528496ed068` | Depends on `ocync-distribution` with its default (non-fips) features instead of `default-features = false`; test helper `#[path]` fixed for the renamed directory. No source changes. Not taken in: the crate directory's `README.md` and `CLAUDE.md`. |

Not taken in (P0): ocync's `ocync` binary crate, `bench/`, `xtask/`, `tools/`; summ's Dockerfiles, docs and scripts; Trow (phase P4, pinned for later at
`Trow-Registry/trow` `1647223f78c6efc371b7ff52e301f230482c92c1`, licence kept as `LICENSE.trow`).

`LICENSE.trow` is byte-identical to Trow's `LICENSE`. Its appendix placeholders use braces (`{yyyy}`), which differs from the standard Apache text; `LICENSE.summ` and `LICENSE.ocync` are byte-identical to each other and use the standard brackets (`[yyyy]`).

## RocksDB (summ-meta engine)
RocksDB is a C++ dependency (`librocksdb-sys`, static link). RocksDB itself is dual-licensed Apache-2.0 / GPL-2.0; **we choose Apache-2.0**.
The feature is off by default so the workspace builds without it. It is a take-in interim: durable state belongs in iotaDB (rule R25), so the
native replacement is a `MetaEngine` implementation on iotaDB tables (phase P2); the `MetaEngine` trait is the seam that makes the swap possible.

## P1b changes to lifted code
`freighter-oci-summ-server-handlers`: one function added to `src/app.rs`, `v2_routes(state)` (only the `/v2` routes, with no fallback, UI, discovery API or authentication layer, for embedding in the Freighter router). `router` and everything else are unchanged.
`backend.rs` is used as lifted (`Backend::open(dir, Engine::Rocks, ...)`), so blobs are summ's filesystem `BlobStore` and metadata is RocksDB. Not mounted: the discovery API, UI, pull counters, purge and the sweeper.

## Delta of P3 (`freighter sync`) to the lifted ocync crates
- `freighter-oci-ocync-distribution`: new file `src/wire.rs` and four call sites (`blob_exists`, `blob_pull`, `blob_mount`, `UploadSlot::push_stream`, `manifest_head`, `manifest_pull`, `manifest_push`, `referrers`): a digest or a manifest reference that goes into a request path must be `sha256:<64 lowercase hex>` or a tag, checked in the public method, so a value from a registry response (a descriptor, a tag list) is refused before any request. New `pub fn http_client()` (token-exchange HTTP client with connect and total timeouts and the crypto provider installed); the client itself still sets no timeout on blob and manifest requests, the run-level time limit of `freighter sync` bounds a run.
- `freighter-oci-ocync-sync`: the `OCYNC_TIMING_FILE` environment hook in `SyncEngine::run` (a file created at a path taken from the environment) is removed; nothing in the sync path reads an environment variable.
- Not taken in: the `ocync` binary crate stays out. `crates/freighter-oci-sync` is Freighter's own code (config, credential files, shape checks, the pin check) over the engine.
## Delta of P2 (the `BlobBackend` seam)
- `freighter-oci-summ-storage`: new file `src/backend.rs` (the trait `BlobBackend`, `FsBlobBackend = BlobStore`, and a forwarding `impl BlobBackend for BlobStore`), `async-trait` as a dependency, tests in `tests/backend_trait.rs`. `BlobStore` and every lifted file are unchanged.
- `freighter-oci-summ-server-handlers`: `Backend` holds `Arc<dyn BlobBackend>` instead of `BlobStore`; `Backend::open` builds the filesystem store as before, and the new `Backend::open_with_blobs` takes the backend from the caller.

## Delta of the P3 review fixes (#13)
- `freighter-oci-ocync-distribution`: `json.rs` gets `MAX_MANIFEST` (4 MiB) and `MAX_TAG_PAGE` (16 MiB) and `manifest_body`; a manifest pull, an index child pull and the referrers index are read with the cap (`AnswerTooLarge`), a tag-list page with its own; the unused `NO_LIMIT` is removed. `client.rs` gets `non_public_host` and a redirect policy on the blob and manifest HTTP clients (no redirect from a public registry to a loopback, private, link-local, carrier-grade-NAT or unspecified IP literal or `localhost`, at most 10 hops). `auth/token_exchange.rs` gets Layer 5, the realm bound by port for an IP or loopback registry; THREE upstream test cases that expected a realm on another port of the same address to be allowed are changed (`https://[2001:db8::1]/token` for `:5000` and `https://192.168.1.50:5001/token` for `:5000` now `Rejected("different port")`, and the loopback cases with realm port 9999 for a registry on 5000 now use port 5000).
- `freighter-oci-ocync-sync`: `engine.rs` gets `exact_len` and `size_error`: a source blob must carry exactly the descriptor's bytes (checked in the direct push path and in the staging pull path); nothing else in the engine changed.

## Delta of P4 (proxy cache and admission control)
- `freighter-oci-summ-server-handlers`: `OpsError::Denied { reason }` (seam) and its mapping in `handlers/mod.rs` to `403` with the OCI error code `DENIED`; nothing else in the handlers changed.
- `freighter-oci-sync`: two new public functions, `registry_client` and `read_credential_pair`, so the proxy builds its upstream client and reads credential files with the same checks as `freighter sync` (owner-only regular files, never a symlink).
- New crate `freighter-oci-proxy` (Freighter's own code): the allow-list, the proxy configuration, `guard(inner, cache, config)` and the `Guard` registry decorator.
- `freighter-server`: `OciConfig` gets `proxy_file` and `admission_file`; `oci::open_cache_registry` opens the separate proxy cache store (`<data_dir>/proxy-cache`, reference validation off); `check_oci_startup` refuses either key without `enabled`.
- Review of #15: `freighter-oci-summ-server-handlers` gets `OpsError::Upstream { reason }` (seam) mapped to a `502` with the reason as the message; the proxy crate uses it for every upstream failure of a cache miss (the lifted handlers are otherwise unchanged).
