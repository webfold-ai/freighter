# Webfold registry plan: one server for crates and OCI images

Owner directive (2026-12-06): lift summ, Trow and ocync into Freighter so that Webfold has ONE registry for crates and OCI images.
Freighter (this repository) stays the home; there is no new repository. This file records the plan, the feature inventory, the phases and
the rule for claiming equivalence. Source of the inventory: the upstream READMEs/docs and this repository at the time of writing (read, not run).

## Decisions
1. Home: this repository. The OCI API becomes a second API surface in the same server: one server, one auth, one storage trait (`StorageProvider`, backed by the iotaDB S3 face) and one index trait.
2. From **summ**: types/digests/key schema, the Distribution operations as atomic writes, the `/v2` handlers, discovery API, auth modes, pull counters, UI, tag history. Its storage crate is replaced by `StorageProvider`; its `MetaEngine` trait is kept. RocksDB is an interim engine behind a feature; the native engine is an iotaDB-table `MetaEngine` (durable state is iotaDB).
3. From **Trow**: the proxy-any-registry cache and the admission control, as separate crates behind traits, only after the OCI core passes conformance.
4. **ocync** is adopted by take-in (`ocync-distribution`, `ocync-sync`) for a `freighter sync` command; the glue is ours (credentials, transfer-state cache on iotaDB).
5. Licence hygiene comes first: `LICENSE-MIT`, `LICENSE-APACHE`, `NOTICE`, one `LICENSE.<name>` per take-in, `UPSTREAM.md`, a third-party table in the README.
6. caretaker is unchanged (forge adapters, credential brokering for upstream registries during sync); it does not become a registry.
7. Our-basis rule: native hashing/codecs on wirefold/apeiron where we touch them; no third-party C library is added, with RocksDB the single recorded and scheduled exception.

## Feature rows: upstream vs ours today
| Row | summ (Apache-2.0) | Trow (Apache-2.0) | ocync (Apache-2.0) | Ours today (freighter, fork of cloudflare/freighter) |
| --- | --- | --- | --- | --- |
| OCI Distribution API (push/pull/manifests/blobs) | yes; claims the OCI conformance suite incl. referrers | yes | client side only (copies between registries) | no: crates only |
| Blob/metadata storage | embedded RocksDB metadata + content-addressed file tree, no DB process | filesystem | n/a | `StorageProvider` trait (iotaDB S3 face); fs/pg index traits |
| Tag history ("what names a manifest had") | yes (every tag change, cursor-paged) | no | no | no |
| Pull stats (per day/hour grids) | yes | no | no | no |
| Web UI | yes | no | no | no |
| Auth | open / public-pull / private with API keys | basic + approve/deny | per-registry credentials (ECR, GAR, ACR, ...) | Cloudflare Access / filesystem-auth backends |
| GC / purge | yes (grace period, dry-run, purge untagged) | partial | additive only | no |
| Discovery API (repos/tags/manifests, cursor-paged) | yes `/api/v1` | list via curl | n/a | crate index API only |
| Proxy/cache any upstream registry | no | yes | n/a (it copies) | no |
| Admission control (approve/deny, k8s validating webhook) | no | yes | no | no |
| Sync/mirror between registries | no | no | yes (blob dedup, cross-repo mount, streaming, AIMD concurrency, transfer-state cache, tag/platform filters, reports, watch mode, FIPS option) | no |
| Single binary, no external DB | yes | yes (in-cluster) | yes | pg index optional; fs index exists |

Remaining difference, stated precisely: no deployment has an OCI surface today. The `/v2` routes exist in the code since P1b but are off unless the `oci` feature is compiled in and `service.oci.enabled` is true; the conformance run (P1c, below) is a measurement record, and the other OCI rows above (discovery API, UI, pull stats, purge, proxy, admission control, sync) are absent.

## Phases (one PR each; independent review before the next phase starts)
- **P0** licence hygiene + take-in of the summ and ocync crates (this change): the crates compile in the workspace, their own tests run, nothing is wired, behaviour is unchanged.
- **P1** the OCI `/v2` surface in `freighter-server`, in three parts. **P1a** (#10): `freighter-server` on axum 0.8. **P1b** (#11): the `/v2` routes mounted behind the cargo feature `oci` AND `service.oci.enabled` (both default off), one resource-based `authorize` method on the existing auth trait, RocksDB as the metadata engine, and summ's own filesystem blob store for blobs, both host-local (NOT `StorageProvider`; that seam is P2). **P1c**: run the OCI distribution-spec conformance suite (v1.1.1, four categories, wrong-credential control, the unmodified upstream summ binary as the same-host baseline) and record the counts; push and pull an image **by digest**; re-run the staging proof with the current binary; deploy next to the cargo registry.
- **P2** the storage seam: blobs on the iotaDB S3 face instead of host-local disk, once item 204 (the face's request-body limit, multipart memory and `Complete` cost) is fixed. The seam is decided in P2, after 204: summ's own `BlobStore` is already a seam, and implementing it over the S3 face may be cheaper than stretching `StorageProvider`, which has no ranged or streaming read. The metadata engine (RocksDB, host-local today) moves to an iotaDB-table `MetaEngine` in P2 or the phase after it; production promotion of the OCI surface waits for both.
- **P3** `freighter sync` on `ocync-sync`: mirror digest-pinned base images, with counts. Done: see "P3 status" below (behind the cargo feature `oci`; `freighter sync` is a client of a Freighter OCI registry).
- **P4** Trow proxy cache and admission control.
- **P5** compose-stack deployment under the zero-drift parity rule; pull by registry digest in place of save/load delivery.

## Follow-ups (not part of a phase)
- Configure the remaining `cargo deny` checks (advisories, bans, sources) in `deny.toml`; today only `[licenses]` is set up.
- Replace the generic copyright holder in `LICENSE-MIT` ("The Freighter authors") with the exact legal entity (owner decision).

## Rule
**Equivalence with an upstream product is claimed only with an acceptance receipt per capability**: the same user action, authority boundary and outcome through
OUR managed entry point (for example: an OCI conformance run, a pull-by-digest through our registry, a sync run with counts). A vendored crate, a compiling workspace or a unit test supports
only its own narrower claim, and the PR that lifts a capability says which receipt it has and which it lacks.

## P1b status (this change)
Done in P1b: the resource-based authorization method, the `/v2` routes mounted behind `oci` (cargo feature, default off) and `service.oci.enabled` (default false), RocksDB as the metadata engine,
the proof and receipt scripts. Not done and not claimed: the discovery API and UI, pull counters, purge and the sweeper, any production deployment.

**Recorded interim exceptions (both to "durable state = iotaDB"), with the production consequence:**
1. Metadata is a RocksDB directory on the host's disk (`service.oci.data_dir`).
2. Blobs and staged uploads are summ's filesystem blob store in the same directory, NOT the `StorageProvider` trait. The design called for `StorageProvider` over the iotaDB S3 face; a measurement on the staging
   host showed that the face rejects a request body over 8 MiB, holds multipart parts in RAM, and did not finish completing a 256 MiB multipart upload in 12 minutes (RSS 1.37 GB, about 6x write amplification): a 1 GiB layer
   cannot be stored there today. That is an iotaDB finding (item 204), not worked around here. The trait also lacks ranged and streaming reads, which summ's blob store has; the trait work belongs with the S3-face fix.
Promotion of the OCI surface to production stays owner-gated and blocked while blobs and metadata are host-local, unless the owner accepts that explicitly.

### OCI authorization: what it does and does not do (restated after review)
The OCI surface is **not multi-tenant** and must not be described as such until read isolation exists. With the filesystem authentication backend:
- Pull, tag list, catalog and the source of a cross-repository mount need only **any valid credential**. There is no per-repository read isolation: repositories cannot be private.
- Push and delete are per repository (the owner), but every registered user can push to a NEW repository name: the first push registers the pusher as its owner.
- An anonymous mount (`?mount=<digest>` without `from`, or with an invalid `from`) lets a push credential for any repository pull any blob whose digest it knows into its own repository.
- The `read-only credential` test (`a_read_only_credential_can_pull_but_not_push_or_delete`) uses a test backend whose pull rule differs from the real backends; it demonstrates the verb mapping (push and delete are separate from pull), not read isolation.
- `service.oci.enabled` is refused at startup with the `yes` authentication backend (it accepts any `Authorization` header, so `auth_required` would protect nothing).

Known, untested gaps (recorded, not fixed here): the Cloudflare backend extracts its credential through `token_from_headers` for Cargo, but the OCI layer parses `Authorization` itself (Basic password, Bearer, bare token), so the
Cloudflare path is untested for OCI; and the `/v2` routes run with `DefaultBodyLimit::disable()`, so manifest `PUT` size handling is untested (a bounded manifest limit is a P1c item).

## P1c status (measured, 2026-12-06; flag `service.oci.enabled`, storage = host-local disk)
This section is a MEASUREMENT RECORD: what was run, what it returned, and what each number can and cannot show. Freighter is `oci=on storage=fs` on every line below; authentication is self-minted (not the Cloudflare Access path). Evidence (junit and run logs of every run, driver transcripts) is attached to Orca item 202; the drivers are in `docs/p1c-evidence/`.

### Conformance, OCI distribution-spec runner v1.1.1
Runner binary sha256 `9cb1c04d17bd78fb3b20cb7f67bc3830567e28a7a560cf46f0d415dbe5e663d4` (image id `sha256:609201aab090...`), four categories on, same host, same profile, Basic credentials. The runner has 79 specs; the junit file lists 80 test cases because it also counts its own "html custom reporter" entry.

| Registry | `OCI_AUTOMATIC_CROSSMOUNT` | Specs run | Passed | Failed | Skipped |
| --- | --- | --- | --- | --- | --- |
| Freighter (merged main 4935cc4c, `oci=on storage=fs`) | unset (run 3) | 74 of 79 | 74 | 0 | 5 |
| unmodified upstream summ 1b1604b9 (private mode, defaults otherwise) | unset (run 3) | 74 of 79 | 74 | 0 | 5 |
| Freighter `oci=on storage=fs` | **1** (run 4) | 75 of 79 | 75 | 0 | 4 |
| unmodified upstream summ 1b1604b9 | **1** (run 4) | 75 of 79 | 75 | 0 | 4 |
| negative control, wrong credential: Freighter / summ (run 3) | unset | 75 of 79 | 1 / 1 | 74 / 74 | 4 / 4 |

**How much the 74 passes can tell.** The wrong-credential control shows that the suite does fail when access is refused, but also that part of it cannot tell a working registry from one that denies everything. With a wrong password both registries pass exactly ONE real spec, "Registry should accept a manifest upload with no layers", which only warns (and passes) when the answer is not 201. The other 74 fail or panic: in the failed assertions the first status seen is 401 in 50 (Freighter) / 58 (summ) and **405 in 8 (Freighter only)**; 8 further specs panic on the empty response that follows. The 405 comes from the runner's setup, not from a hole in `/v2`: when the upload POST is refused there is no `Location`, and the runner then sends a PUT to the base URL. A probe with a wrong credential answers `PUT /` with 405 on Freighter and 401 on summ (both refuse; nothing is stored), while `PUT` and `POST` on `/v2/.../blobs/uploads/` and `GET /v2/` answer 401 on both. Separately, the reviewer's deny-all-401 stub (a server that answers 401 to everything) scored 21 passed / 54 failed / 4 skipped on this suite, so about 21 of the 74 passes are deny-tolerant (nonexistent blob and manifest 404 checks, the 400-body check, setup and teardown deletes, DELETE then GET) and **only about 53 of the 74 passes are discriminating** (the stub count is the reviewer's measurement, not repeated here).

**The five skips of run 3** are the same in both and follow from the profile (runner v1.1.1 source): `Get tag name from environment` (needs `OCI_TAG_NAME`), `Populate registry with test tags (no push)` (needs `OCI_TAG_LIST`), the two automatic-cross-mount specs (need `OCI_AUTOMATIC_CROSSMOUNT`), and `Cross-mounting of nonexistent blob should yield session id` (runs only if the preceding explicit mount answered 202; both registries answered 201). Run 4 sets `OCI_AUTOMATIC_CROSSMOUNT=1`: the spec "Cross-mounting without from, and automatic content discovery enabled should return a 201" then runs and **passes on both**. This is the behaviour our recorded authorization gap makes unusual (an anonymous mount, with no `from=` source, is honoured and answers 201): it is what the `=1` spec requires, so the suite counts it as conformant, and unmodified summ behaves the same. The gap itself (a credential with push rights can mount, and so read, any blob whose digest it knows) is unchanged and still recorded above; the suite passing does not close it. `OCI_AUTOMATIC_CROSSMOUNT=0` was NOT run. What it would do, read from the runner source: it runs the spec "... automatic content discovery disabled should return a 202", which sends the identical request and demands 202; since both registries answered that request with 201 in run 4, `=0` is expected to FAIL that one spec on each, by design of the setting (it asserts that automatic mounting is off), not by a defect.

**`OCI_DELETE_MANIFEST_BEFORE_BLOBS=1` is set explicitly but is the runner's own default** (`conformance/setup.go` v1.1.1: `deleteManifestBeforeBlobs = true` before the environment is read; the runner README's prose says the opposite, the code is what runs). It changes only the TEARDOWN order (manifests deleted before blobs), so it is not a deviation from the default and needs no separate run; it is printed so the profile is complete. Whether either registry would also pass with `=0` (blobs first) was not run.

**summ's own claim, reported not explained away:** summ's README claims "1032 checks pass at the suite's `dev` profile, with nothing skipped". That figure is NOT reproduced here and cannot be compared with this run: the v1.1.1 runner has 79 specs. The `dev` profile (a newer suite) was not run on summ or on Freighter. "Same profile" means the same conformance profile, not the same feature set: summ ran with its UI, discovery API, pull counters and purge on (its defaults); Freighter mounts none of those.

### Large layer, 1024 MiB: INDICATIVE only
One request per run, one host, three runs, cause of any difference unknown; no number below is a benchmark result. Each run used one random file for both registries (byte-identical within the run). `oci-bench.sh` now asserts 201 / 200 with an equal digest / 206; runs 1 and 3 pre-date the assertions but printed `http=201`, equal digests and equal ranges.

| Run | Order | Registry | Push | Pull by digest | Peak RSS |
| --- | --- | --- | --- | --- | --- |
| 3 | first | Freighter `oci=on storage=fs` | 8.5 s, 120.5 MiB/s | 0.68 s | 32 MiB |
| 3 | second | unmodified summ | 5.0 s, 203.6 MiB/s | 0.67 s | 29 MiB |
| 1 | first | Freighter | 9.6 s, 107.0 MiB/s | 0.78 s | 35 MiB |
| 1 | second | unmodified summ | 5.0 s, 204.1 MiB/s | 0.70 s | 29 MiB |
| 4 | **first** | unmodified summ | 8.7 s, 117.5 MiB/s | 1.45 s | 26 MiB |
| 4 | second | Freighter | **4.9 s, 208.7 MiB/s** | 0.67 s | 32 MiB |

The gap seen in runs 3 and 1 (Freighter 1.7-1.9x slower) did **not** survive reversing the order: in run 4 the registry that ran FIRST took 8.7 s and the one that ran second 4.9 s, and the second one was Freighter. In all three runs the first push took 8.5-9.6 s and the second about 5 s, so the difference tracks run order, not the registry. Confounders, recorded: (1) **run order**: the first registry also meets a freshly written 1 GiB `layer.bin` still being written back from the page cache, and a colder disk; writeback is the likely cause but was not isolated (for example by writing and syncing `layer.bin` before either run); (2) the **secret sampler** (it samples every process's command line and environment) ran during the timed sections of runs 1 and 3 and did NOT run during the timed section of run 4 (it covered each bring-up only); (3) a `sync` was issued before each push only in run 4; (4) summ ran with its extra defaults (UI, discovery API, pull counters, purge) against Freighter's bare `/v2` surface, which if anything burdens summ, so it does not explain the first-run result. What this supports: no evidence that Freighter's push is slower than summ's on this host. What it does not support: any claim that it is as fast or faster (three runs, order-confounded). The earlier note "cause not investigated" is moot, because there is no gap left to investigate.

### Secret sampling, and the runs that do not count
`leak-sample.sh` (command lines and environments of every process, plus the journal) over run 3: samples=643 hits=0 journal_hits=0, patterns = the self-minted tokens, the S3 key files and the peppers (6); positive control (a decoy on a command line AND one in an environment): samples=17 hits=68. Run 4: the same control gave hits=68, and every bring-up was sampled (hits=0 in the four windows of 39, 68, 22 and 49 samples); the timed sections of the large-layer part were not sampled. The throw-away conformance credentials are not among the patterns (the runner reads `OCI_PASSWORD` from its environment). Run 1 and run 2 of the first sequence do not count for the conformance and sampler numbers: run 1's sampler control was invalid (a `bash -c` with one command execs it and loses its argv, so the control counted 0) and run 2 was a harness error (reused cargo versions and conformance username); run 3 is authoritative for them.

## P3 status (`freighter sync`, measured 2026-12-06; the destination is Freighter `oci=on storage=fs`, self-minted auth, sources are public registries over https)
`freighter sync --config <file>` (cargo feature `oci` only) mirrors digest-pinned or tag-selected images from upstream registries into a Freighter OCI registry, over the lifted ocync sync engine. Freighter's own code is `crates/freighter-oci-sync` (config, credential files, shape checks, a post-run check that each pinned manifest at the destination has exactly the pinned digest); the transfer, blob-exists dedup, cross-repository mount, AIMD concurrency and retry with `Retry-After` are the engine's. Credentials come only from owner-only files (mode 0600, regular file) or standard input, never argv or the environment; no environment variable relaxes a check. Evidence (driver transcripts, mutation run, test logs) is attached to Orca item 202; the drivers are in `docs/p3-evidence/` (a record of what ran, naming this host's layout).

| Receipt (every line `oci=on storage=fs` unless stated) | Result |
| --- | --- |
| Pinned images, first run: `alpine:3.20` (multi-arch index, 39 blobs) into TWO repositories, `busybox:1.36` (linux/amd64 manifest), `pause:3.10` (multi-arch index, 28 blobs) | 4 images synced, 0 failed, 610,126,462 bytes in 15.3 s, 297 destination `/v2` requests; 69 blobs transferred, **39 mounted** (the second alpine repository is a reference add: 0 bytes, 0 blobs transferred) |
| Digests equal | the manifest digest at the destination, by tag and by digest, equals the pinned digest for all 4 repositories; the layers are verified by the destination on PUT (a mismatch is refused, see the test rows) |
| Second run | 4 images skipped (digest match), **0 bytes, 0 blobs, `pin_skips=4`, 0 source manifest pulls (the source was not contacted)**; 8 destination requests (HEADs only); no connection to anything (the run lasts 10 ms, so the 20 Hz peer sampler saw none: the count is the engine's, not a packet capture) |
| Kill mid-sync (`SIGKILL` after 3.0 s of a ~3.5 s sync of `python:3.12-slim`, linux/amd64 manifest pinned) | the tag was absent after the kill; the re-run completed: 1 blob reused (`skipped=1`), 4 transferred, digest equal to the pin |
| Wrong destination credential | exit 2, `authentication failed`, no tag created |
| Restart durability of the destination | after `systemctl restart`, all 4 tags still resolve to the pinned digests; a sync after the restart skips all 4 |
| P1c conformance profile on the destination after the sync | **74 passed / 0 failed / 5 skipped** of 79 (as before) |
| Secret sampling over the whole run | samples=114 hits=0 journal_hits=0 (7 patterns: tokens, S3 keys, peppers, the sync credential); positive control samples=17 hits=68 |
| Egress | the destination (127.0.0.1:3000), `registry-1.docker.io`, `auth.docker.io`, `registry.k8s.io`, and the hosts those registries redirect to (registry.k8s.io answers 307 to a Google Artifact Registry host, Docker Hub to its CDN); 16 distinct peers were sampled: loopback, 7 attributed by name (auth.docker.io 2, registry-1.docker.io 4, registry.k8s.io 1) and 8 unattributed (CloudFront, Fastly and Google addresses, the redirect targets). Nothing else was contacted; this is a 20 Hz peer sample, not a packet capture. |
| OFF is byte-identical | a 51-request matrix (10 paths x 5 methods + OPTIONS) sent to merged main (feature on, flag off), P3 (feature on, flag off) and P3 built WITHOUT the feature: **identical over 51 requests** (status, byte count, body hash), with a positive control (a one-byte change in a copy is detected); the item-182 cargo proof passes **15/15** with the P3 binary flag-off `[oci=off storage=fs]` and with the feature compiled out `[oci=off(feature) storage=fs]` |

Not in the receipts above, measured in the test suite against the real Freighter router (`crates/freighter-server/tests/oci_sync.rs`, 10 tests; mock upstream, flag `oci` ON): a tampered blob is refused by the destination's digest check and the tag never moves; a tampered manifest (bytes that do not hash to the pinned digest) is refused before any write (0 destination mutations); six classes of hostile digest in a source manifest (path traversal in the algorithm, sha512, short hex, a path after the hex, a slash in the algorithm, a query) are refused with 0 destination mutations and no hostile value in any request path at either registry; hostile tag names in a source listing are dropped and counted; a wrong source credential fails without touching the destination and no credential appears in any output; a 429 with `Retry-After: 1` is waited out (run took 1.96 s); a source that never answers stops at `timeout_secs` (1.1 s with `timeout_secs: 1`). Tag-based mirroring (`tags`, `filter`) is covered by the hostile-tag test and the filter pipeline's own tests; **it was not run against a public registry in these receipts** (the public runs were pins only).
Shape checks (`crates/freighter-oci-sync`, 6 unit tests, plus 621 passing lifted `ocync-distribution` tests with the new `wire.rs` guard): repository names `[a-z0-9]+([._-][a-z0-9]+)*` per component, digests exactly `sha256:<64 lowercase hex>`, tags `[a-zA-Z0-9_][a-zA-Z0-9._-]{0,127}`, usernames, https-or-loopback URLs without userinfo or path, credential files owner-only and of a valid shape, a platform filter refused together with pinned digests (a filter rewrites the index, so the pinned digest could not be kept).
Mutation run (12 mutants of the checks; a mutant that does not apply fails the run): 11 RED as required (wire digest and reference guards off, sha256-only off, repository-name check off, weak digest check, credential mode check off, https rule off, pin check off, source tag filter off, destination credential wrong, time limit off); 1 GREEN and explained: `credential-symlink-off` is an equivalent mutant, because a symlink's own mode is always 0777 so the mode check refuses it first and a directory fails the read; the check stays as defence in depth.
Limits, stated: referrers (signatures, SBOMs) are not mirrored (the destination has no referrers API, `artifacts` is off); the transfer state is not persisted between runs (a second run finds its work done by HEAD, not by a local cache); the lifted client sets no timeout on blob and manifest requests, the run-level `timeout_secs` bounds a run; redirect targets named by a source are followed by the client (the token realm is bound to the registry's domain by the lifted client); the pinned runs used anonymous source access only, source credentials are covered by the mock-registry test (Basic) and the lifted token-exchange tests; this is self-minted auth, not the Cloudflare Access path, and nothing here is promoted to production.
## P2 status (the `BlobBackend` seam, measured 2026-12-06; feature `oci`, destination Freighter `oci=on storage=fs`, self-minted auth)
`summ_storage::BlobStore` (the host-local, content-addressed blob store) is now one implementation of a trait, `summ_storage::BlobBackend`, and the registry layer (`summ-server-handlers`' `Backend`) holds an `Arc<dyn BlobBackend>`. `BlobStore` is unchanged (`FsBlobBackend` is another name for it; the trait impl only forwards to its inherent methods) and `Backend::open` still builds it, so every existing caller and the whole fs-on behaviour are as they were. `Backend::open_with_blobs` takes the backend from the caller: that is the seam the iotaDB-native blob backend will plug into. Nothing about the OCI-off path changes (the change is in crates that are compiled only with the cargo feature `oci`).

What the seam does NOT yet abstract: `Blob` and `Upload` are still the filesystem types (an open descriptor; a local staging file with a running hash), so a backend whose reads come from elsewhere needs `Blob` to hold a byte source instead of a file. That change belongs with the backend that needs it, where it can be tested against a real one. Uploads stay local staging by design (an OCI chunked upload is a sequence of PATCH requests with a running digest); only `commit_upload` moves the finished bytes to their home. HEAD on a blob is answered from the registry's metadata and never touches the backend (measured by the seam test).

| Receipt (every line `oci=on storage=fs`) | base (merged main ef5d80d) | P2 |
| --- | --- | --- |
| tests: `summ-storage` / `summ-server-handlers` (redb) / `freighter-server` (oci-test-engine) | 36 / 206 / 23 passed, 0 failed | 38 / 206 / 24 passed, 0 failed (+2 trait tests, +1 seam test through the real router) |
| OCI check (19 checks: push and pull by tag and digest, 1 GiB layer, restart durability) | passed | passed |
| conformance v1.1.1, P1c profile, 4 runs in the order warm-up(base) base p2 p2 base | 74 / 0 / 5 (twice) | 74 / 0 / 5 (twice) |
| 1 GiB layer, push, same bytes, same order (MiB/s) | 206.4 and 203.1 | 203.2 and 209.2 |
| 1 GiB layer, pull by digest, page cache (s) | 0.66 and 1.19 | 1.49 and 0.73 |
| peak server RSS (MiB) | 34 and 35 | 33 and 34 |
| OFF is byte-identical (flag off) | 51-request matrix **identical** to base (status, byte count, body hash), with a positive control; the item-182 proof passes 15/15 for the P2 binary | |
| secret sampling, whole staging run | samples=545 hits=0 journal_hits=0 | (positive control samples=17 hits=68) |

The throughput numbers are INDICATIVE (one request per run, one host). The warm-up run, discarded, took 117.8 MiB/s: the first push of a sequence is slower whichever binary runs it (P1c), which is why the order is warm-up then base p2 p2 base. Pull times vary 0.66 to 1.49 s between runs of the same binary (page cache). No difference between base and P2 is claimed or seen beyond that noise. The binary without the `oci` feature was not rebuilt for P2: `cargo tree -i freighter-oci-summ-storage` on that feature set reports that the crate is not in its graph, so the change cannot reach it.
Mutation run (5 mutants of the seam; a mutant that does not apply fails the run): all 5 RED: `stat` not forwarded, `delete_blob` not forwarded, `commit_upload` ignoring the expected digest, the trait's default `contains` always true, and `open_with_blobs` ignoring the backend it was given (the seam test then sees no backend call).

### P3 review fixes (after the first review of #13 at b0b40a5)
- **A manifest answer is read with a cap** (`MAX_MANIFEST` = 4 MiB, the OCI spec's recommended limit), for manifest pulls (index children included) and for the referrers index: a declared `Content-Length` over it is refused before a byte is read, a body without a length stops at the cap, both with the named error `AnswerTooLarge`; nothing is written and the tag never moves. Measured in the test suite (a source offering 512 MiB with no `Content-Length`): the process peak RSS moved by 0.2 MiB (81788 to 81980 KiB), and rows for exactly the cap (read and synced), one byte over, and a declared 5 MiB. A tag-list page is capped at 16 MiB. Blobs stream and are unaffected.
- **A blob must carry the bytes its descriptor declares**: a source that sends more than the declared size is cut at one chunk past it, one that sends fewer fails at its end; both are refused (`the descriptor declares N bytes, the source sent M`), nothing is stored. Because a transfer now succeeds only with exactly the declared bytes, `bytes=` in the summary is the bytes actually transferred. The destination's staging disk therefore no longer grows with an endless blob until `timeout_secs`.
- **Redirects**: the lifted client follows redirects (registry.k8s.io answers 307 to a CDN and Docker Hub redirects blobs); `Authorization` is not forwarded across origins (reviewer measured). A redirect from a public registry to a loopback, private (RFC 1918, unique-local), link-local, carrier-grade-NAT or unspecified IP literal, or to `localhost`, is now refused; a registry that is itself on such an address may redirect within it. NOT covered: a public name that resolves to a private address (the check is on the URL, not on DNS).
- **A token realm is bound by port as well as host** when the registry is named by an address or is on loopback (a realm on another port of the same address is another service). Three upstream test cases that encoded the opposite (a realm on another port of the same address allowed) are changed; they are listed in `UPSTREAM.md`.
- **Pin verification and the engine's own checks have rows of their own**: a lax destination that accepts everything is added to the test suite. With it a pin the destination does not confirm (it reports another digest) is a failure (`pin_failures`, exit 1) even though the engine says "synced", and after a blob failure (a blob PUT answers 500) the ENGINE itself never pushes the manifest (0 manifest PUTs at a destination that would have accepted it). Before these rows the pin-verification mutant survived and the blob-failure row rested on the destination router refusing the manifest.
