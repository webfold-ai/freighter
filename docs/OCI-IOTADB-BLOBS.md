# OCI blob bytes in iotaDB (`service.oci.blob_backend: iotadb`)

The OCI surface keeps its blob BYTES on the local disk by default (`blob_backend: fs`, the behaviour of every earlier phase). With `blob_backend: iotadb` the bytes
of committed blobs live in iotaDB's native content-addressed blob face instead. Everything else is unchanged: the registry metadata (repositories, tags, manifests,
upload sessions) is still RocksDB under `service.oci.data_dir`, and the proxy cache of `proxy_file` (P4) keeps its own store on the local disk whatever this key says.

```yaml
service:
  oci:
    enabled: true
    data_dir: <registry data directory>
    blob_backend: iotadb                       # default: fs
    iotadb_blob_url: http://127.0.0.1:9000     # the blob face listener; https, or http on a loopback address only
    iotadb_blob_key_file: <key file>   # a kleis key, scope iotadb:access; an owner-only (0600) regular file owned by the service user
```

A named key without `enabled`, `iotadb_blob_url` or `iotadb_blob_key_file` with the default backend, and `blob_backend: iotadb` without both, stop startup with a named
reason. A key file that is not an owner-only regular file (a symlink, group- or world-readable) stops startup; the message never contains the key.

## What the face side needs

An `iotadb-server` of iotaDB main 33ca3fa9 or later (the contract is `docs/BLOB.md` there) with `IOTADB_BLOB_PORT` set, `IOTADB_DATA_DIR`, and the kleis credential store
(`IOTADB_KLEIS_DIR`, `IOTADB_AUTH_TENANT`). The key is minted with that build's `iotadb-mint-key <kleis-dir> <tenant> <name> <out-file>` while the server is stopped, and goes to
Freighter as a file, never as a command-line argument or an environment variable. **A systemd `LoadCredential=` file is not accepted as it is**: systemd shows it as a root-owned `0440` file with an ACL for the
service user, and the backend refuses any key file with group or other permission bits (found on the first staging attempt: the registry refused to start with `must not be readable by group or other`). Copy it into a 0600 file the
service user owns before the service starts, for example `LoadCredential=iotadb-blob-key:<key file>` plus
`ExecStartPre=/bin/sh -c 'umask 077; cat $CREDENTIALS_DIRECTORY/iotadb-blob-key > %S/freighter/iotadb-blob.key'` and `iotadb_blob_key_file: <key file>` (this is what the staging driver does).

## How a blob maps onto the face

- Name `oci/blobs/sha256-<64 hex>`. The face names blobs by SHA-256; a **sha512 blob has no home** there: a push that closes with a `sha512:` digest is refused with `400 DIGEST_INVALID`
  (on `fs` it is stored). Nothing else in the registry's behaviour differs between the two backends (`crates/freighter-server/tests/oci_blob_backends.rs` runs one scenario over both).
- **Uploads are staged on the local disk** under `<data_dir>/blob-staging` (an OCI chunked upload is a sequence of PATCH requests with a running digest; the face takes a blob in one request).
  **Commit** verifies the staged bytes against the client's digest locally (a wrong digest never leaves the machine), then makes ONE streaming `PUT` with `Content-Length` and
  `X-Content-Sha256`; the face verifies the digest again while it stores. The staged file is removed only after the face answered `201`.
- Reads are a `HEAD` (an absent blob is `404 BLOB_UNKNOWN` at once) and ranged `GET`s read as the client consumes them; memory is a network buffer, not the blob.
  A body the face cuts short fails the client's transfer; it is never a short `200`.
- A cross-repository mount is registry metadata and needs nothing from the face.

## Failure behaviour (what a client sees)

- **The face is down, or refuses the key, or fails a PUT**: a `5xx` with no body (what the face said, its address and the key stay in the server log, which carries the status and error code, never the
  key). Never a `401`/`403` (the client's credential was fine) and never "unknown blob". A `401`/`403` from the face is also logged as a warning naming the status.
- **Startup does not contact the face.** The address and the key file are validated, no request is made, so Freighter and the face can start in either order. The cost: a wrong key or a wrong
  address is found by the first request that needs a blob, not at startup; watch the warning.
- **After a failed finish the upload survives**, as it does after a digest mismatch: the staged bytes stay and the same session can be finished again once the face is back, without sending the bytes twice.
- **Disk bound of the staging directory.** Staged bytes are removed on a successful commit and on `DELETE` of the upload. An upload a client starts and never finishes (or whose finish failed and
  is never retried) keeps its staged bytes until the client deletes the session or an operator removes the file: Freighter mounts no purge task or endpoint (the lifted purge exists, with a
  24 h upload expiry in its default options, but nothing runs it), so nothing expires them. This is the same as on the `fs` backend today. Bound it by the bytes of the uploads clients leave open.
- **A staged upload cut shorter than the offset the registry acknowledged** (a lost or truncated staging file) is a `500` that names the disagreement in the log, not a `416`: the registry lost bytes it
  had acknowledged, which is its failure and not the client's. The upload never becomes a blob.

## Deleting, and getting the disk back

**Freighter never deletes blob bytes, on either backend.** A registry `DELETE` of a blob drops the repository's membership and keeps the bytes (they may be shared with another repository); the lifted purge that would delete unreferenced blobs
is not mounted. So a `DELETE` through the registry changes nothing at the face (measured: the face still answered `200` for the blob after the registry's `202`, and the collector's dry run found nothing to remove). The disk comes back
only when an operator deletes the NAME at the face (`DELETE /blob/<name>` there, with the key) and then runs the face's offline collector with the server STOPPED: `iotadb-blob-gc <IOTADB_DATA_DIR> --dry-run`, then again with
`--expect-removed N` from the dry run (`docs/BLOB.md` in iotaDB lists what it refuses: for example a store whose journal names no blob at all). Measured on staging: after the operator's delete at the face the data directory was still 266 MB;
the collector removed 209 files (208 chunks, 268,435,456 bytes) and left 9 MB. Freighter has no part in it.

## Limits, stated

One face listener per iotaDB data directory, no replication; no TLS between Freighter and a loopback face (use `https://` for anything else); the face has no resumable sessions, so a transfer that fails
mid-PUT is pushed again from the staged file; a blob deleted between the registry opening it and the body's GET fails that transfer; the metadata (RocksDB) stays on the local disk, so a lost
`data_dir` loses the repositories and tags while the face still holds the bytes; the face's `iotadb:access` scope is not per-repository.
