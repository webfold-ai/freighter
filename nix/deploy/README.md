# Managed Freighter deployment: build, copy, run, prove

This directory builds the repo's own `nix/package.nix` with Crane on pinned nixpkgs / crane / rust-overlay, renders and runs the
unit that `nix/module.nix` defines on a host that is **not** NixOS, and records a staging proof with self-minted authentication.
Host names, paths and credentials are parameters (environment variables with generic defaults); nothing here names a deployment.

## Files
| File | Purpose |
| --- | --- |
| `flake.nix`, `flake.lock` | Packages `freighter` (the module's features: `filesystem-index-backend` + `cloudflare-auth-backend`) and `freighter-proof` (same source, `filesystem-auth-backend`, **self-minted proof only**); `lib.unitDefinition` (the module evaluated alone); `lib.cargoLockSha`. |
| `vendor.sh` | Makes the vendor directory (see below) and records the `Cargo.lock` hash in it. |
| `build.sh` | Builds a package and prints a build receipt (store path, binary sha256, `Cargo.lock` sha256, `nix hash path` of the vendor directory). |
| `copy-closure.sh` | Copies a package's runtime closure into a host without Nix as a tar pipe. |
| `unit-from-module.sh` | Renders the module's systemd unit from `nix eval`; fails on any non-scalar value or unrendered attribute. |
| `credential-unit.service` | Stand-in for the managed "credential unit" the module requires. |
| `proof-staging.sh`, `lib.sh`, `classify-cfg.awk`, `test-guard.sh` | The staging proof, its configuration classifier (the guard) and the guard's tests. |

## Pins and the private dependency
`flake.lock` pins only public inputs: nixpkgs `nixos-26.05` (c56a87d8), crane `v0.24.0` (32daa78a), rust-overlay (51c6dc40); rustc 1.99.0.
It was made with `nix flake lock` on a host with no GitHub credentials and resolves there.

`Cargo.lock` records a private git dependency that the Nix daemon cannot fetch. It is supplied as a vendor directory:
```sh
nix/deploy/vendor.sh <repo-root> <new-vendor-dir>      # on a host with access to every Cargo.lock source; download only
# pipe/copy the directory to the Nix host; then build with FREIGHTER_VENDOR_DIR=<dir> (impure)
```
`flake.nix` reads `FREIGHTER_VENDOR_DIR`, generates the git source-replacement config **from `Cargo.lock`** (url and rev are not written a second time),
and checks the directory against the checkout it is building: it must carry `.cargo-lock.sha256` equal to the sha256 of this `Cargo.lock`, and must contain a
directory for every locked package, otherwise evaluation fails. `build.sh` prints `nix hash path` of the vendor directory in the receipt. The check binds the
directory to the `Cargo.lock` (and therefore the locked rev) as recorded by `vendor.sh`; it does not re-derive the git revision from the directory contents.
`.cargo-lock.sha256` is written by whoever runs `vendor.sh`, so it is **self-attested**: anyone who can write the directory can write a matching record. The only handle on the vendor contents themselves is the `nix hash path` value in the build receipt; compare it with the value you expect before trusting a build.

## Commands
```sh
# build (on the Nix host); FREIGHTER_NIX_WRAPPER = command taking nix's arguments (default `nix`), FLAKE_REF overrides the checkout reference
FREIGHTER_VENDOR_DIR=<dir> nix/deploy/build.sh freighter          # module package
FREIGHTER_VENDOR_DIR=<dir> nix/deploy/build.sh freighter-proof    # proof package, never for a promoted environment

# copy the closure into a host without Nix (plain tree; see copy-closure.sh)
nix/deploy/copy-closure.sh /nix/store/<hash>-freighter-2.0.1 ssh root@<host> tar -C / -x

# on the registry host: render the module's unit, install the credential unit, render the YAML (0600, never printed), start
nix/deploy/unit-from-module.sh > /etc/systemd/system/webfold-freighter.service        # needs nix + jq where it runs
install -m 0644 nix/deploy/credential-unit.service /etc/systemd/system/freighter-credential.service
systemctl daemon-reload && systemctl enable --now freighter-credential webfold-freighter

# staging proof, self-minted auth (NOT Cloudflare Access); see the header of proof-staging.sh for the layout and every variable
FREIGHTER_PROOF_SELF_MINTED_AUTH=yes PROOF_BIN=<proof package>/bin/freighter PLAIN_BIN=<previous binary> nix/deploy/proof-staging.sh
bash nix/deploy/test-guard.sh                                       # the guard's tests
```

## The proof script's guards
`proof-staging.sh` changes nothing unless: `FREIGHTER_PROOF_SELF_MINTED_AUTH=yes`; the production-promoted marker (`$FREIGHTER_CONF_DIR/PRODUCTION-PROMOTED`) is absent
(file **or** symlink, dangling included); and each configuration file it would rewrite is absent or **positively** classified by `classify-cfg.awk` as the exact
placeholder configuration for its environment or as a proof configuration it wrote itself. Anything else is refused, including: a real or look-alike team URL
(a prefix match is not accepted), a quoted key, a space before the colon, an indented or duplicated key, audience/publisher keys without a team URL, the
open-access key, an unparsable value, CRLF endings, a symlink. Past the guards it runs with `set -e`, asserts each expected result and exits non-zero on any failure.
Limits: the classifier understands top-level `key: value` lines; flow-style documents, anchors or multi-line scalars for the watched keys are refused, not interpreted.

## Results, by artefact (source: freighter main e1b9383 plus this directory)
Store paths and binary hashes identify what each result belongs to.

**This flake** (the artefact in this pull request):
- Module package `4a1wjkki3280d3nc77lblam2997bspjw-freighter-2.0.1`, binary sha256 `af6cd296eb0b7769ccd046538b65041477f7412026088314d109a35fe6bf7871`;
  proof package `8zbfd16cq1n2iq2ypw21rlqjv1721vha-freighter-2.0.1`, sha256 `4e98bd4dd8bb56c79c4b32d7c6ff20fe14bb2db21f8d06a467ea1c8e6102ceb4`.
  Both built by `build.sh` (Crane's check phase ran), receipt: `Cargo.lock` sha256 `25ad7de5…ec2`, vendor directory `nix hash path` `sha256-7Dik7Ye3hoJ9wowiGnpZ243Wi3Up98UwzdG0LFkaR+E=`, Nix 2.35.6.
- Vendor checks, negative controls: no marker, wrong marker and a directory lacking locked packages each fail evaluation; no `FREIGHTER_VENDOR_DIR` fails; the real directory evaluates.
- `copy-closure.sh` copied both closures to a host without Nix; the binaries' hashes there match.
- `unit-from-module.sh` rendered the unit from this flake's `lib.unitDefinition` (ExecStart is the module package's store path). Negative controls: an array-valued option, an unrendered attribute and a null each make it fail.
- The unit ran from the store path with `LoadCredential`: active, listening on loopback, unauthenticated index/download refused (401), `/healthcheck` 500 with placeholder Cloudflare values (expected).
- `test-guard.sh`: all variants pass; `proof-staging.sh` refused a dangling-symlink marker, a look-alike team URL (file untouched), keys without a team URL, and a missing opt-in.
- `proof-staging.sh` run once on the proof package: healthcheck 200 on both environments; publish, `cargo fetch` resolve + download, direct download 200; the other environment's token refused for publish (401), index and download; no token 401; downloads still 200 after a registry restart and after a backend + registry restart; rollback to the previous plain binary and forward again each read back by process, executable path and listeners; configurations restored to the placeholder classification.

**Earlier build from the precursor flake** (inline scripts, not in this repository; module `53hmvsmr6si4mp0xd2wxmadifzdp5fy6-freighter-2.0.1` sha256 `973bfa00…e056`, proof `sn794ssgsgivj3kikx3c5d12j9dp3jgs-freighter-2.0.1` sha256 `d61bd084…a7f9`): the first run of the same steps by hand. Superseded by the results above.

## Not proven
- **The module was evaluated with a stub `systemd.services` option, not activated on a NixOS host.** Crane builds and systemd semantics ran on a non-NixOS build host and a Debian systemd host.
- **The production Cloudflare Access path.** With placeholder `auth_team_base_url`, `auth_audience`, `auth_publish_access_ids` the service starts and refuses unauthenticated requests, but `/healthcheck` fails (the team's keys cannot be fetched). Per environment these four owner-held values are needed: `auth_team_base_url`, `auth_audience`, `auth_publish_access_ids` and the publisher's Access JWT. Promotion, a real-token publish/resolve/download and a rollback rehearsal with real values are not done. The self-minted proof says nothing about production authentication.
- `vendor.sh` was not run in this form: the vendor directory used had been made earlier with the same `cargo vendor --locked` command and its `.cargo-lock.sha256` was written with `sha256sum Cargo.lock`, which is what `vendor.sh` does.
- The default `git+file` flake reference of `build.sh` was not exercised (the checkout was built through a tarball flake reference).
- `copy-closure.sh` produces a plain directory tree under `/nix/store` (store modes 0444/0555, nothing registered or verified), not a read-only Nix store.
- Freighter's own unit tests ran only inside Crane's check phase; no CI covers this directory.

## OCI receipts and secret sampling (P1b)
- `oci-staging-check.sh`: with `service.oci.enabled=true` and local-disk storage, checks authentication (401 with the Basic challenge, a wrong credential refused), a small image pushed and pulled by tag and by digest
  (digests equal), `tags/list`, `_catalog`, a large layer (default 1024 MiB, refused with under 6 GiB free) pushed in one request, pulled by digest and by range with peak RSS of the server, restart durability, then removes its data
  and restores the module configuration. Every result line starts with `[oci=on storage=fs]`. Same guards as `proof-staging.sh`.
- `proof-staging.sh` now keeps secrets out of command lines and process environments: HTTP requests read a 0600 header file and cargo's token is stored by `cargo login` (token on stdin); the registry is defined in the client's own cargo config.
  `lib.sh` accepts `FREIGHTER_SERVICE_EXTRA_STAGING` / `FREIGHTER_SERVICE_EXTRA_PRODUCTION` (extra lines under `service:`, used to switch the OCI surface on for a run).
- `leak-sample.sh <out> <secret-file>...`: samples every process's command line and environment and, at the end, the journal for the VALUE of each secret and writes counts only (`samples=N hits=H journal_hits=J ...`).
  Run it around a bring-up and give it a decoy first: a decoy value on a command line must be counted, or the sampler proves nothing. Limit: an environment that a process makes unreadable even to root is not sampled (the count of unreadable ones is reported).

## Conformance and benchmark scripts (P1c)
- `oci-conformance.sh <label> <base-url> <credential-file> <report-dir> [as-is|wrong]`: runs the OCI distribution-spec conformance runner (v1.1.1, taken from `ghcr.io/opencontainers/distribution-spec/conformance:v1.1.1`; path in `OCI_CONFORMANCE_BIN`) against one registry with an explicit profile (all four categories on; every `OCI_*` variable is either set in the script or listed there as deliberately unset; the caller's own `OCI_*` variables are cleared first) and prints the counts from the runner's own summary and `junit.xml`, the skipped specs and any failed ones. With `wrong` it uses a wrong password: the negative control. `CONF_AUTOMATIC_CROSSMOUNT=0|1` and `CONF_DELETE_MANIFEST_BEFORE_BLOBS=0|1` set the two switches whose use has to be justified per run (default: both unset). **It is a measuring tool, not a gate: it exits 0 whatever the runner returned** (2 only if the runner is missing); read the printed counts. The password reaches the runner through its environment (the runner has no other way), so use a throw-away credential and keep it out of any `leak-sample.sh` pattern list.
- `oci-bench.sh <label> <base-url> <credential-file> <server-pid> <size-mib> <work-dir>`: pushes, pulls by digest and range-reads one large layer through `/v2` with `curl` and prints time, throughput, digest equality and the peak RSS of the server process. It asserts the protocol steps (upload POST 202, push 201, pull 200 with an equal digest, range 206 with equal bytes) and exits non-zero with a `FAIL` line otherwise. It works against any registry that takes Basic credentials, so two registries can be measured the same way on the same host, with byte-identical content (`<work-dir>/layer.bin` is reused; the script deletes it at the end unless `KEEP_LAYER=1`, which the caller sets for the first of two registries).
- `docs/p1c-evidence/`: the drivers that produced the P1c numbers, as a record (`p1c-drive-run3.sh`, `p1c-drive-supplement.sh`). They name this staging host's layout and are not reusable tools; they hold no secret (credentials are generated on the host into 0600 files).
