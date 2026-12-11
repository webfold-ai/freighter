# Changes that operators and clients can observe

## Model-artefact witnesses on the OCI surface (optional, off by default)
`service.oci.model_signing_key_file` turns on signed manifests: every OCI manifest push writes an Ed25519 witness over its digest in the same atomic batch, and every read that serves a manifest body verifies the witness and re-hashes the body against the digest it is served under. A manifest with no witness, or one that does not verify, answers 500 with a body naming it - never 404 and never the bytes. A key file named without `service.oci.enabled` refuses startup.
Enabling it on an existing registry makes every manifest pushed before the switch unreadable: a pull of an unsigned manifest is refused, not served. The key file is owner-only and holds 64 hex characters of a seed; the public half can be published so clients verify witnesses themselves.
Details, limits and the record format: [OCI-SIGNING.md](OCI-SIGNING.md).

## axum 0.8 (P1a, #10)
The server moved from axum 0.7.9 to 0.8. Cargo behaviour is unchanged (same status codes on a 28-request matrix, the staging proof passes before and after),
but these observable details differ. They are listed here so that a dashboard, alert rule or client expectation can be checked against them.

### Metrics: the `endpoint` label of `freighter_request_duration_seconds`
The label is the router's matched path, and axum 0.8 spells path parameters differently. Series are recorded under the new strings; existing series under the old strings stop receiving samples.

| Old `endpoint` value (axum 0.7) | New `endpoint` value (axum 0.8) |
| --- | --- |
| `/index/*crate_index_path` | `/index/{*crate_index_path}` |
| `/downloads/:name/:version` | `/downloads/{name}/{version}` |
| `/api/v1/crates/:crate_name/:version/yank` | `/api/v1/crates/{crate_name}/{version}/yank` |
| `/api/v1/crates/:crate_name/:version/unyank` | `/api/v1/crates/{crate_name}/{version}/unyank` |
| `/api/v1/crates/:crate_name/owners` | `/api/v1/crates/{crate_name}/owners` |

Unchanged: `/`, `/me`, `/all`, `/healthcheck`, `/api/v1/crates`, `/api/v1/crates/new`, `/api/v1/crates/account`. Any query or alert that selects the old values by
equality or regex needs the new spelling (or a regex covering both during a transition). No compatibility relabelling is added: no consumer of these strings was found in the
webfold-ai and Ptyktos repositories (see the PR for what was searched).

### Responses
- `GET /index/config.json/` (trailing slash) is now answered by the index handler: 404 with a 27-byte body, where axum 0.7 answered 404 with a 51-byte body. Status unchanged.
- A malformed version in a path parameter (for example in a download URL) still answers 400, but the rejection body text is longer (72 -> 121 bytes).
- The `server` response header is now `axum/0.8` (it was the literal `axum/0.7`, which was already stale for axum 0.7.9).

## OCI Distribution surface (P1b): new, OFF by default
A second API surface, `/v2/...`, can be mounted by the Freighter server. It exists only when BOTH of these hold, so a deployment cannot expose it by accident:
the binary was built with the cargo feature `oci`, and `service.oci.enabled: true` (with `service.oci.data_dir`) is in the configuration. A binary built without the feature that is
configured with `enabled: true`, or `enabled: true` with `auth_required: false`, refuses to start. With the surface off, every cargo route answers as before.

- Authentication and authorization use the same `AuthProvider` as the Cargo API through a new resource-based method, `authorize(token, Resource, Verb)`, whose default maps onto the
  existing crate methods (pull and list need a valid credential, push is `publish`, delete is `auth_yank`). An OCI repository is recorded under the key `oci:<name>`, which no crate name can have.
  Credentials: HTTP Basic (the password is the token, as docker/containerd/skopeo/crane send), Bearer, or a bare token.
- Not mounted in P1b: the discovery API, the web UI, pull counters, purge and the repository sweeper (blobs of deleted manifests stay on disk).
- Storage is local: blobs and staged uploads are summ's own filesystem blob store and the metadata is RocksDB, both under `service.oci.data_dir`. These are recorded interim exceptions to
  "durable state is iotaDB" (docs/REGISTRY-PLAN.md); the iotaDB S3 face cannot store a large layer today (item 204).
- A rollback to a binary that does not know the `oci` key silently serves without the surface (unknown configuration keys are ignored); the cargo routes are unaffected.

### OCI authorization: what it does and does not do (restated after review)
The OCI surface is **not multi-tenant** and must not be described as such until read isolation exists. With the filesystem authentication backend:
- Pull, tag list, catalog and the source of a cross-repository mount need only **any valid credential**. There is no per-repository read isolation: repositories cannot be private.
- Push and delete are per repository (the owner), but every registered user can push to a NEW repository name: the first push registers the pusher as its owner.
- An anonymous mount (`?mount=<digest>` without `from`, or with an invalid `from`) lets a push credential for any repository pull any blob whose digest it knows into its own repository.
- The `read-only credential` test (`a_read_only_credential_can_pull_but_not_push_or_delete`) uses a test backend whose pull rule differs from the real backends; it demonstrates the verb mapping (push and delete are separate from pull), not read isolation.
- `service.oci.enabled` is refused at startup with the `yes` authentication backend (it accepts any `Authorization` header, so `auth_required` would protect nothing).

Known, untested gaps (recorded, not fixed here): the Cloudflare backend extracts its credential through `token_from_headers` for Cargo, but the OCI layer parses `Authorization` itself (Basic password, Bearer, bare token), so the
Cloudflare path is untested for OCI; and the `/v2` routes run with `DefaultBodyLimit::disable()`, so manifest `PUT` size handling is untested (a bounded manifest limit is a P1c item).

## `freighter sync` (P3; only with the cargo feature `oci`)
With the `oci` feature compiled in, the binary gains one subcommand, `freighter sync --config <file>` (and `--check`, which validates the config and its credential files and makes no request). Without the feature the command line is exactly the one it was: `--config` stays required and there is no subcommand. The server path (`freighter --config ...`) is not touched by the feature, and nothing in it changes with it ON or OFF.
`sync` is a client of a Freighter OCI registry (`service.oci.enabled: true` there). It reads credentials only from owner-only files or standard input, never from argv or the environment, and it makes requests only to the registries named in its config (and the token realm a source names, which the lifted client binds to the registry's domain). Exit codes: 0 clean, 1 some image failed or a pinned digest did not verify at the destination, 2 every image failed, 3 the config was refused before any request.

`freighter sync` reads a manifest with a 4 MiB cap and refuses a blob that does not carry exactly the bytes its descriptor declares (both before anything is written at the destination); it refuses a redirect from a public registry to a loopback or private address and binds a token realm on an address or loopback registry by port as well as host.

## OCI proxy cache and admission control (P4)
New optional keys `service.oci.proxy_file` and `service.oci.admission_file` (feature `oci` only). Setting either without `service.oci.enabled: true`, or in a binary built without `oci`, now stops startup with a named error. Behaviour with neither key set is unchanged: the dependency graph of the feature-OFF build is identical to main's and a 51-request matrix answers identically with the flag off and with the feature compiled out, but the OFF BINARY is not byte-identical to main's (it carries the two config keys and their startup refusal, about +4.4 KB). With a policy file: a denied pull answers `403` with the OCI error code `DENIED`, and the proxy namespace is read-only. See `docs/OCI-POLICY.md`.

New optional `limits:` section in `service.oci.proxy_file` (`max_blob_bytes` default 16 GiB, `idle_timeout_secs` default 60, `blob_deadline_secs` default 3600). A proxied fetch that an upstream fails, stalls, drips or over-sends is now a `502` naming the reason (it was a bare `500`, and unbounded in size and time). With no proxy file nothing changes. See `docs/OCI-POLICY.md`.

## OCI blob bytes in iotaDB (`service.oci.blob_backend`)
New optional keys under `service.oci` (feature `oci` only): `blob_backend` (`fs`, the default and the behaviour of every earlier phase, or `iotadb`), `iotadb_blob_url` and `iotadb_blob_key_file`. With `iotadb` the committed blob bytes live in iotaDB's blob face; uploads are staged on the local disk under `<data_dir>/blob-staging`. A storage key without `enabled`, the iotadb keys with the default backend, or `iotadb` without both keys, stops startup with a named reason; so does a key file that is not an owner-only regular file. Startup makes no request to the face. A push closed with a `sha512:` digest is refused on `iotadb` (stored on `fs`). With the defaults nothing changes (the dependency graph of the feature-OFF build is identical to main's; the OFF binary is not byte-identical: it carries the new keys). See `docs/OCI-IOTADB-BLOBS.md`.
