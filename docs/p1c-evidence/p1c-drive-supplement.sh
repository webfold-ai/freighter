#!/bin/bash
# P1c supplement driver (review dispositions b, c, d), runs on the staging host as root. The transcript is the receipt.
# CHANGED AFTER THE RUN (review of #12): the "GET /v2/ with the key" check of the throw-away baseline key originally passed the Authorization header on the curl COMMAND LINE; this copy passes it on stdin (curl -K -), so no secret is on argv. Nothing else differs from what ran.
# RECORD OF WHAT RAN, not a reusable tool: it names this staging host's layout (/root/deploy, /opt/freighter/releases, systemd units, ports 3000/3500).
# Self-minted authentication only (not the Cloudflare Access path); everything storage=fs. No secret is printed; throw-away credentials live in 0600 files under /root/conf and are removed at the end.
#   b. conformance v1.1.1 with OCI_AUTOMATIC_CROSSMOUNT=1 on Freighter [oci=on storage=fs] and on the unmodified upstream summ, same host and profile as run 3 (only that variable differs)
#   c. wrong-credential probes on the paths the runner falls back to (PUT on the base URL) on both registries
#   d. the 1 GiB measurement again in the REVERSED order (summ first), without the secret sampler running during the timed section, with a sync before each push
export PATH=/opt/rust/cargo/bin:/usr/sbin:/sbin:/usr/bin:/bin RUSTUP_HOME=/opt/rust/rustup
export FREIGHTER_PROOF_SELF_MINTED_AUTH=yes FREIGHTER_PEPPER_STAGING=/etc/freighter/pepper-nix FREIGHTER_TOKEN_STAGING=/etc/freighter/self/tok-nix FREIGHTER_S3_UNIT=freighter-s3 FREIGHTER_CLIENT_DIR=/var/lib/freighter-client
D=/root/deploy
. $D/lib.sh
MERGED=/opt/freighter/releases/p1c-merged/freighter
SUMM=/opt/freighter/releases/summ-upstream/summ
UNIT=webfold-freighter; PROD_UNIT=freighter-production; CRED_UNIT=freighter-credential
CFG_S=$CONF/nix-staging.yaml; CFG_P=$CONF/production.yaml
STATE=/var/lib/webfold-freighter; PEPPER_S=$FREIGHTER_PEPPER_STAGING
C=/root/conf; W=/var/lib/freighter-bench; R=/root/p1c-supp
mkdir -p $C $W $R; chmod 700 $C $W $R
snap() { echo "    [df -m /: $(df -m / | tail -1 | awk '{print $4}') MB free]"; }
SECRETS="/etc/freighter/self/tok-nix /etc/freighter/self/tok-production /etc/freighter/s3-staging.key /etc/freighter/s3-production.key /etc/freighter/pepper-nix /etc/freighter/pepper-production"
samp_start() { $D/leak-sample.sh $C/leak-$1.out $SECRETS & SPID=$!; }
samp_stop() { kill -TERM $SPID 2>/dev/null; wait $SPID 2>/dev/null; sleep 0.5; echo "    secret sampling [$1]: $(cat $C/leak-$1.out)"; rm -f $C/leak-$1.out; }
echo "=== host $(hostname): merged main 4935cc4c binary sha256 $(sha256sum $MERGED | cut -c1-16)..., upstream summ 1b1604b9 binary $(sha256sum $SUMM | cut -c1-16)..., conformance runner $(sha256sum /opt/freighter/conformance/conformance.test | cut -c1-16)..."; snap
echo "=== scripts in use: oci-conformance.sh sha256 $(sha256sum $D/oci-conformance.sh | cut -c1-16)..., oci-bench.sh sha256 $(sha256sum $D/oci-bench.sh | cut -c1-16)..."

# sampler positive control (a decoy on a command line AND one in an environment, each held by a process that keeps running)
echo "decoy-cmd-$$-value" > $C/decoy-cmd.secret; echo "decoy-env-$$-value" > $C/decoy-env.secret
(bash -c "sleep 8; :" "decoy-cmd-$$-value" &); (DECOY_ENV_VAR="decoy-env-$$-value" bash -c "sleep 8; :" &); sleep 0.3
$D/leak-sample.sh $C/leak-control.out $C/decoy-cmd.secret $C/decoy-env.secret & CP=$!; sleep 4; kill -TERM $CP; wait $CP 2>/dev/null; sleep 0.5
echo "=== sampler positive control (expect hits well above 0): $(cat $C/leak-control.out)"; rm -f $C/decoy-cmd.secret $C/decoy-env.secret $C/leak-control.out

ours_up() {
  systemctl stop $UNIT $PROD_UNIT 2>/dev/null; rm -rf /var/lib/private/webfold-freighter/oci-conf
  FREIGHTER_SERVICE_EXTRA_STAGING="  oci:
    enabled: true
    data_dir: $STATE/oci-conf" render_proof_cfg $CFG_S 3000 3001 $STATE $PEPPER_S freighter-staging staging true
  d=/etc/systemd/system/$UNIT.service.d; mkdir -p $d
  printf '[Service]\nExecStart=\nExecStart=%s --private-registry --config %%d/config.yaml\n' "$MERGED" > $d/p1c.conf
  systemctl daemon-reload; systemctl restart $CRED_UNIT; systemctl start $UNIT; sleep 6
  c=$(curl -s -o $C/tok-ours -w '%{http_code}' --data username=conformance-$(date +%s) http://127.0.0.1:3000/api/v1/crates/account); chmod 600 $C/tok-ours
  FREIGHTER_SERVICE_EXTRA_STAGING="  oci:
    enabled: true
    data_dir: $STATE/oci-conf" render_proof_cfg $CFG_S 3000 3001 $STATE $PEPPER_S freighter-staging staging false
  systemctl restart $CRED_UNIT; systemctl restart $UNIT; sleep 5
  echo "    ours up [oci=on storage=fs]: mint http=$c pid=$(systemctl show -p MainPID --value $UNIT) exe=$(readlink /proc/$(systemctl show -p MainPID --value $UNIT)/exe) oci_enabled=$(journalctl -u $UNIT -n 40 --no-pager | grep -o 'oci_enabled=[a-z]*' | tail -1)"
}
ours_down() {
  systemctl stop $UNIT; rm -rf /etc/systemd/system/$UNIT.service.d
  render_placeholder_cfg $CFG_S 3000 3001 $STATE freighter-staging staging
  systemctl daemon-reload; systemctl restart $CRED_UNIT; systemctl restart $UNIT
  rm -rf /var/lib/private/webfold-freighter/oci-conf; rm -f $C/tok-ours
  echo "    ours restored to the module package with placeholder config: $(systemctl is-active $UNIT)"
}
base_up() {
  head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n' > $C/key-baseline; chmod 600 $C/key-baseline
  printf 'SUMM_WRITE_APIKEY=%s\n' "$(cat $C/key-baseline)" > $C/baseline.env; chmod 600 $C/baseline.env
  systemd-run --quiet --unit=summ-baseline --property=DynamicUser=yes --property=StateDirectory=summ-baseline --property=EnvironmentFile=$C/baseline.env \
    $SUMM serve --listen 127.0.0.1:3500 --data-dir /var/lib/summ-baseline --auth-mode private
  sleep 5
  BP=$(systemctl show -p MainPID --value summ-baseline)
  echo "    baseline up: $(systemctl is-active summ-baseline) pid=$BP exe=$(readlink /proc/$BP/exe) GET /v2/ with the key $(printf 'header = "Authorization: Basic %s"\n' "$(printf 'ci:%s' "$(cat $C/key-baseline)" | base64 -w0)" | curl -s -o /dev/null -w '%{http_code}' -K - http://127.0.0.1:3500/v2/), without $(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:3500/v2/)"
}
base_down() { systemctl stop summ-baseline; rm -rf /var/lib/private/summ-baseline $C/baseline.env $C/key-baseline; }
# what each registry answers, with a WRONG credential, to the requests the runner falls back to when a POST gave no Location (a PUT on the base URL) and to a plain upload POST
probes() { # label (URLP = base url)
  lab=$1
  for spec in "PUT /" "PUT /v2/conformance/repo1/blobs/uploads/" "POST /v2/conformance/repo1/blobs/uploads/" "GET /v2/"; do
    set -- $spec; m=$1; p=$2
    echo "    [$lab wrong-credential probe] $m $p -> $(curl -s -o /dev/null -w '%{http_code}' -X $m -u ci:definitely-the-wrong-password "$URLP$p")"
  done
}
promoted "$CONF/PRODUCTION-PROMOTED" && { echo "refusing: promoted marker"; exit 2; }
require_classified "$CFG_S" staging || exit 2; require_classified "$CFG_P" production || exit 2

export CONF_DELETE_MANIFEST_BEFORE_BLOBS=1
echo "=== A. BASELINE unmodified upstream summ 1b1604b9: conformance with OCI_AUTOMATIC_CROSSMOUNT=1 (OCI_DELETE_MANIFEST_BEFORE_BLOBS=1 = the runner default, explicit)"
samp_start base-conf; base_up
CONF_AUTOMATIC_CROSSMOUNT=1 $D/oci-conformance.sh "baseline summ 1b1604b9, AUTOMATIC_CROSSMOUNT=1" http://127.0.0.1:3500 $C/key-baseline $R/report-base-xm1 as-is 2>&1 | cut -c1-300
URLP=http://127.0.0.1:3500 probes baseline
snap; base_down; samp_stop base-conf

echo "=== B. OURS [oci=on storage=fs]: conformance with OCI_AUTOMATIC_CROSSMOUNT=1"
samp_start ours-conf; ours_up
CONF_AUTOMATIC_CROSSMOUNT=1 $D/oci-conformance.sh "ours oci=on storage=fs, AUTOMATIC_CROSSMOUNT=1" http://127.0.0.1:3000 $C/tok-ours $R/report-ours-xm1 as-is 2>&1 | cut -c1-300
URLP=http://127.0.0.1:3000 probes ours
snap; ours_down; samp_stop ours-conf

echo "=== C. 1 GiB layer, REVERSED order (summ first), no sampler during the timed section, sync before each push; same bytes for both"
rm -f $W/layer.bin
samp_start base-bring; base_up; samp_stop base-bring
sync; sleep 2
KEEP_LAYER=1 $D/oci-bench.sh "baseline summ, run 4 (first)" http://127.0.0.1:3500 $C/key-baseline $BP 1024 $W 2>&1 | cut -c1-230; echo "    bench exit=${PIPESTATUS[0]}"
echo "    baseline data dir: $(du -sm /var/lib/private/summ-baseline | cut -f1) MB"; snap; base_down
samp_start ours-bring; ours_up; samp_stop ours-bring
sync; sleep 2
$D/oci-bench.sh "ours oci=on storage=fs, run 4 (second)" http://127.0.0.1:3000 $C/tok-ours $(systemctl show -p MainPID --value $UNIT) 1024 $W 2>&1 | cut -c1-230; echo "    bench exit=${PIPESTATUS[0]}"
echo "    ours data dir: $(du -sm /var/lib/private/webfold-freighter/oci-conf | cut -f1) MB"; snap; ours_down
echo "    layer.bin after the script (must be absent): $(ls $W/layer.bin 2>&1 | tail -1)"

systemctl start $PROD_UNIT; sleep 3   # ours_up stops the production-configuration instance (run 3 left it stopped); start it again so the host is back in the module package state
echo "=== final: df -m /: $(df -m / | tail -1 | awk '{print $4}') MB free; units: $UNIT $(systemctl is-active $UNIT), production $(systemctl is-active $PROD_UNIT), freighter-s3 $(systemctl is-active freighter-s3)"
tar -C $R -czf /root/p1c-supp-reports.tgz report-base-xm1 report-ours-xm1 2>/dev/null; ls -l /root/p1c-supp-reports.tgz | awk '{print "reports: "$5" bytes"}'
rm -rf $R
echo P1C-SUPP-DONE
