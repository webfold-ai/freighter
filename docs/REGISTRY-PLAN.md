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

Remaining difference, stated precisely: no deployment has an OCI surface today. The `/v2` routes exist in the code since P1b but are off unless the `oci` feature is compiled in and `service.oci.enabled` is true; the conformance run (P1c) has not been done, and the other OCI rows above (discovery API, UI, pull stats, purge, proxy, admission control, sync) are absent.

## Phases (one PR each; independent review before the next phase starts)
- **P0** licence hygiene + take-in of the summ and ocync crates (this change): the crates compile in the workspace, their own tests run, nothing is wired, behaviour is unchanged.
- **P1** the OCI `/v2` surface in `freighter-server`, in three parts. **P1a** (#10): `freighter-server` on axum 0.8. **P1b** (#11): the `/v2` routes mounted behind the cargo feature `oci` AND `service.oci.enabled` (both default off), one resource-based `authorize` method on the existing auth trait, RocksDB as the metadata engine, and summ's own filesystem blob store for blobs, both host-local (NOT `StorageProvider`; that seam is P2). **P1c**: run the OCI distribution-spec conformance suite (v1.1.1, four categories, wrong-credential control, the unmodified upstream summ binary as the same-host baseline) and record the counts; push and pull an image **by digest**; re-run the staging proof with the current binary; deploy next to the cargo registry.
- **P2** the storage seam: blobs on the iotaDB S3 face instead of host-local disk, once item 204 (the face's request-body limit, multipart memory and `Complete` cost) is fixed. The seam is decided in P2, after 204: summ's own `BlobStore` is already a seam, and implementing it over the S3 face may be cheaper than stretching `StorageProvider`, which has no ranged or streaming read. The metadata engine (RocksDB, host-local today) moves to an iotaDB-table `MetaEngine` in P2 or the phase after it; production promotion of the OCI surface waits for both.
- **P3** `freighter sync` on `ocync-sync`: mirror digest-pinned base images, with counts.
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
the proof and receipt scripts. Not done and not claimed: the conformance suite (P1c), the discovery API and UI, pull counters, purge and the sweeper, any production deployment.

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
Conformance, OCI distribution-spec runner v1.1.1 (runner binary sha256 `9cb1c04d17bd78fb3b20cb7f67bc3830567e28a7a560cf46f0d415dbe5e663d4`, image id `sha256:609201aab090...`), four categories on, same host, same profile, same credential style (Basic):

| Registry | Specs run | Passed | Failed | Skipped |
| --- | --- | --- | --- | --- |
| Freighter (merged main 4935cc4c, `oci=on storage=fs`) | 74 of 79 | 74 | 0 | 5 |
| unmodified upstream summ 1b1604b9 (private mode, defaults otherwise) | 74 of 79 | 74 | 0 | 5 |
| negative control, wrong credential: Freighter / summ | 75 of 79 | 1 / 1 | 74 / 74 | 4 / 4 |

The five skips are the same in both and follow from the profile (runner v1.1.1 source): `Get tag name from environment` (needs `OCI_TAG_NAME`), `Populate registry with test tags (no push)` (needs `OCI_TAG_LIST`), the two automatic-cross-mount specs (need `OCI_AUTOMATIC_CROSSMOUNT`, left unset on purpose), and `Cross-mounting of nonexistent blob should yield session id` (runs only if the preceding mount answered 202; both registries answered 201). summ's README claims "1032 checks pass at the suite's `dev` profile, with nothing skipped": that figure is NOT reproduced here, and cannot be compared with this run: the v1.1.1 runner has 79 specs. Whether the `dev` profile (a newer suite) gives 1032 on summ, and what it gives on Freighter, was not run.

Large layer (1024 MiB random bytes, identical file for both, one request, same host, run 3): push 8.5 s (120.5 MiB/s) on Freighter against 5.0 s (203.6 MiB/s) on summ; pull by digest 0.68 s against 0.67 s (page cache); ranged read equal on both; peak server RSS 32 MiB against 29 MiB; data directory 1170 MB on both. Run 1 of the same sequence: push 107.0 vs 204.1 MiB/s, RSS 35 vs 29 MiB. Freighter's push is about 1.7-1.9x slower than the baseline in both runs; the cause was not investigated (candidates, untested: per-chunk cost of the extra layers in the Freighter router: trace, metrics, panic catch, authorization).
