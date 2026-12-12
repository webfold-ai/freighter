# deploy/: host units for running Freighter on a plain systemd host

These units go next to the registry's own unit (the one started with `--private-registry`). They hold no secret. Every network address
is a `<placeholder>` to fill in on the host, but three host-specific values ARE baked in and must match the host (or be overridden with a
drop-in, or in `health.conf`):

- the registry unit's name, `freighter-production.service` (the ingress service orders itself `After=` it);
- the registry's loopback OCI listener, `127.0.0.1:3100` (the forwarder's target);
- the registry data directory, `/var/lib/private/freighter-production` (`FREIGHTER_HEALTH_DATA_DIR` in `health.conf.example`).

Ports: the registry's Cargo surface listens on loopback port 3000 (the probe's first check calls it there) and its OCI surface on loopback
port 3100 (the ingress forwards to it; the probe's OCI checks reach it through the ingress).

## The internal-network ingress: `systemd/freighter-oci-ingress.{socket,service}`

`--private-registry` refuses any non-loopback listener (`crates/freighter/src/main.rs`: "private registry requires loopback registry and
metrics listeners"), by design: an ingress in front owns exposure (`nix/README.md`). On a host where that ingress is just the internal
network, these two units are the ingress:

- the socket listens on the host's internal address, port 3100 (`ListenStream=<internal-address>:3100`);
- the service is systemd's own `systemd-socket-proxyd`, a plain TCP forward to `127.0.0.1:3100`. No package is added.

What this does and does not do:

- The registry still listens on loopback only; authentication and admission control are the registry's, unchanged.
- **Plaintext.** No TLS is added, so Basic credentials cross the internal network in clear. A Docker client needs the registry in
  `insecure-registries` (or a TLS ingress instead of this one).
- The registry sees every client as `127.0.0.1`: its logs lose the client address.
- Only port 3100 (OCI) is forwarded. The Cargo surface (loopback port 3000) is not exposed by this ingress, and its configured download
  and API endpoints name loopback, so Cargo clients on other hosts are not served through it (OCI clients are).
- A registration window (`allow_registration: true`) must never be open while the ingress is up: stop the socket first.
- Turn it off with `systemctl disable --now freighter-oci-ingress.socket freighter-oci-ingress.service`.

### Who may connect: the allow-list

The committed socket admits loopback only (`IPAddressDeny=any`, `IPAddressAllow=localhost`); a client from any other address is refused.
On a socket-activated service only the SOCKET unit's list filters clients: a list on the service does not apply to the sockets it is
handed (`systemd.resource-control(5)`). The service carries the same loopback-only list to bound the forwarder's own outbound connection.

Admit the internal network with a drop-in on the socket, never by editing the committed unit. The range must include the host's own
internal address, because the health probe's OCI checks reach the ingress at that address:

```
# /etc/systemd/system/freighter-oci-ingress.socket.d/allow-internal.conf
[Socket]
IPAddressAllow=<internal-subnet>/<prefix>
```

then `systemctl daemon-reload && systemctl restart freighter-oci-ingress.socket`, and check it with
`systemctl show -p IPAddressAllow freighter-oci-ingress.socket`.

### Limits it does not have

`systemd-socket-proxyd` has **no idle timeout and no per-source limit**. With the committed `--connections-max=256`, any host inside the
allow-list can hold the ingress with 256 idle connections, and every other internal client is then refused until those close. The
registry's own loopback listener is unaffected (local clients and the registry itself keep working). Keepalive or idle limits would need a
different forwarder; this one cannot be configured for them.

## The health probe: `systemd/freighter-health.{service,timer}` and `freighter-health-failed@.service` (INTERIM)

INTERIM: the permanent form is a Rust probe run through caretaker; these units are the stop-gap and contain no script file. Each check is
one `ExecStart` line, run in order; the first failing one fails the unit:

1. the Cargo surface: `GET /` answers 2xx;
2. the OCI surface through the ingress: `GET /v2/` with a probe credential answers 2xx (401: auth broken, 404: OCI off, 000: not listening);
3. the OCI surface without a credential answers exactly 401 (a 2xx would mean authentication was switched off);
4. the data disk: free MB on the filesystem that holds the registry data is at or above a floor.

Settings come from `/etc/freighter/health.conf` (`health.conf.example`; no secret in it). The probe credential is read by curl only, from a
0600 netrc file (`--netrc-file`): never on a command line, in the environment or in the journal. Only status codes and MB figures are logged.

Each command is bounded, and so is the whole run. `TimeoutStartSec=20` applies to EACH command of this `Type=oneshot` unit, not to the run:
a check that hangs (for example `df` on a stale mount) fails the run after 20 s, and `OnFailure` fires as for any other failed check.
`RuntimeMaxSec=` has no effect on a oneshot unit, so the whole run is bounded by arithmetic: 5 commands × 20 s = at most 100 s, inside the
5-minute timer tick (a timer does not start a unit that is still running). Adding a check lowers that headroom: keep commands × 20 s
under 300 s. Without these bounds the oneshot could wait forever and the timer would never fire again.

What the probe does NOT protect, accepted for an interim unit:

- **The probe credential crosses the internal network in clear every 5 minutes** (Basic auth over the plaintext ingress). Mint it for
  this purpose only; the target is a read-only, OCI-scope credential. Passing it with `LoadCredential=` instead of a netrc path is the
  better mechanism for the permanent form.
- When a check cannot connect, curl's own error line (in the host journal, and quoted by the failure line) names the host and port it
  tried. That stays in the host journal; nothing forwards it.
- The probe runs as root; `systemd-analyze security freighter-health.service` rates it about 8.7 EXPOSED. Acceptable for an interim unit
  that reads one file and makes loopback and internal HTTP calls; the permanent Rust probe should run unprivileged.

**Troubleshooting.** `oci credential file <path> -> UNREADABLE` means the netrc file is missing or under `/home` (which
`ProtectHome=true` hides from the unit); keep it under `/etc/freighter/`. Its mode is not the cause: the probe runs as root, which reads
even a mode-000 file. Without that check curl treats a missing file as optional and the run only says `oci GET /v2/ -> 401`.
`start operation timed out` means one check hung past its 20 s bound.

The timer runs the probe every 5 minutes on the wall clock (`OnCalendar`, so a failed run does not stop it) and 2 minutes after boot.

**Where a failure goes today:** `OnFailure` starts `freighter-health-failed@<unit>.service`, which writes one error-priority line to the
host journal (`journalctl -t freighter-health -p err`) quoting the failing check. It quotes only lines from the failed run (matched on
that run's invocation id), never older runs of the unit. Nothing forwards that line to a person yet: wiring it to the
fleet's alerting needs that system's own credential and is a separate step.

Install (as root, after filling in the placeholders):

```
install -m 0644 systemd/freighter-health.service systemd/freighter-health.timer systemd/freighter-health-failed@.service /etc/systemd/system/
install -m 0644 systemd/health.conf.example /etc/freighter/health.conf      # then edit it
# the probe credential: one line "machine <internal-address> login ci password <credential>" in a 0600 file named by FREIGHTER_HEALTH_OCI_NETRC
systemctl daemon-reload && systemctl enable --now freighter-health.timer
```

A check never seen failing is not a check: after installing, make it fail once on purpose (for example stop the ingress socket for one
run), confirm the `freighter-health` error line in the journal, then restore and confirm a green run.
