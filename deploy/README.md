# deploy/: host units for running Freighter on a plain systemd host

These units go next to the registry's own unit (the one started with `--private-registry`). They hold no secret and no host-specific value;
every address is a `<placeholder>` to fill in on the host.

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
- Port 3100 also carries the registry's Cargo surface; its configured download and API endpoints still name loopback, so Cargo clients on
  other hosts are not served correctly through this ingress (OCI clients are).
- A registration window (`allow_registration: true`) must never be open while the ingress is up: stop the socket first.
- Turn it off with `systemctl disable --now freighter-oci-ingress.socket freighter-oci-ingress.service`.

## The health probe: `systemd/freighter-health.{service,timer}` and `freighter-health-failed@.service` (INTERIM)

INTERIM: the permanent form is a Rust probe run through caretaker; these units are the stop-gap and contain no script file. Each check is
one `ExecStart` line, run in order; the first failing one fails the unit:

1. the Cargo surface: `GET /` answers 2xx;
2. the OCI surface through the ingress: `GET /v2/` with a probe credential answers 2xx (401: auth broken, 404: OCI off, 000: not listening);
3. the OCI surface without a credential answers exactly 401 (a 2xx would mean authentication was switched off);
4. the data disk: free MB on the filesystem that holds the registry data is at or above a floor.

Settings come from `/etc/freighter/health.conf` (`health.conf.example`; no secret in it). The probe credential is read by curl only, from a
0600 netrc file (`--netrc-file`): never on a command line, in the environment or in the journal. Only status codes and MB figures are logged.

The timer runs the probe every 5 minutes on the wall clock (`OnCalendar`, so a failed run does not stop it) and 2 minutes after boot.

**Where a failure goes today:** `OnFailure` starts `freighter-health-failed@<unit>.service`, which writes one error-priority line to the
host journal (`journalctl -t freighter-health -p err`) quoting the failing check. Nothing forwards that line to a person yet: wiring it to the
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
