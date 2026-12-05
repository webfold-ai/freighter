#!/bin/bash
# RECORD OF WHAT RAN (run 3, 2026-12-06), not a reusable tool: it names this staging host layout. It ran against the versions of oci-conformance.sh and oci-bench.sh BEFORE the review changes of #12 (no CONF_* switches, no bench assertions, layer.bin deleted by this driver).
# CHANGED AFTER THE RUN (review of #12): the "GET /v2/ with the key" check of the throw-away baseline key originally passed the Authorization header on the curl COMMAND LINE; this copy passes it on stdin (curl -K -), so no secret is on argv. Nothing else differs from what ran.
# P1c driver, runs on the staging host as root. Transcript = the receipts. Self-minted auth only (not the Cloudflare Access path); everything storage=fs.
export PATH=/opt/rust/cargo/bin:/usr/sbin:/sbin:/usr/bin:/bin RUSTUP_HOME=/opt/rust/rustup
export FREIGHTER_PROOF_SELF_MINTED_AUTH=yes FREIGHTER_PEPPER_STAGING=/etc/freighter/pepper-nix FREIGHTER_TOKEN_STAGING=/etc/freighter/self/tok-nix FREIGHTER_S3_UNIT=freighter-s3 FREIGHTER_CLIENT_DIR=/var/lib/freighter-client
D=/root/deploy
. $D/lib.sh
MERGED=/opt/freighter/releases/p1c-merged/freighter
PREV=/opt/freighter/releases/p1b-oci/freighter
SUMM=/opt/freighter/releases/summ-upstream/summ
UNIT=webfold-freighter; PROD_UNIT=freighter-production; CRED_UNIT=freighter-credential
CFG_S=$CONF/nix-staging.yaml; CFG_P=$CONF/production.yaml
STATE=/var/lib/webfold-freighter; PEPPER_S=$FREIGHTER_PEPPER_STAGING
C=/root/conf; W=/var/lib/freighter-bench
mkdir -p $C $W; chmod 700 $C $W
snap() { echo "    [df -m /: $(df -m / | tail -1 | awk '{print $4}') MB free]"; }
echo "=== host $(hostname): merged main 4935cc4c binary sha256 $(sha256sum $MERGED | cut -c1-16)..., upstream summ 1b1604b9 binary $(sha256sum $SUMM | cut -c1-16)..., conformance runner $(sha256sum /opt/freighter/conformance/conformance.test | cut -c1-16)..."; snap
echo "=== iotadb lake (freighter-s3): $(du -sm /var/lib/freighter-s3/lake | cut -f1) MB incl. ~1.7 GB orphan chunks of the item-204 spike (staging only, untouched)"

# ---------- secret sampling, with a positive control ----------
# positive controls: one decoy on a command line and one in an environment, each held by a process that keeps running (a bash -c with a single command execs it and loses the argv, hence the trailing ": ")
echo "decoy-cmd-$$-value" > $C/decoy-cmd.secret; echo "decoy-env-$$-value" > $C/decoy-env.secret
(bash -c "sleep 8; :" "decoy-cmd-$$-value" &); (DECOY_ENV_VAR="decoy-env-$$-value" bash -c "sleep 8; :" &); sleep 0.3
$D/leak-sample.sh $C/leak-control.out $C/decoy-cmd.secret $C/decoy-env.secret & CP=$!; sleep 4; kill -TERM $CP; wait $CP 2>/dev/null; sleep 0.5
echo "=== sampler positive control (a decoy on a command line AND a decoy in an environment must both be counted; expect hits well above 0): $(cat $C/leak-control.out)"; rm -f $C/decoy-cmd.secret $C/decoy-env.secret $C/leak-control.out
SECRETS="/etc/freighter/self/tok-nix /etc/freighter/self/tok-production /etc/freighter/s3-staging.key /etc/freighter/s3-production.key /etc/freighter/pepper-nix /etc/freighter/pepper-production"
$D/leak-sample.sh $C/leak-real.out $SECRETS & LP=$!

# ---------- 1. first receipts: the proof and the OCI check with the MERGED binary ----------
echo "=== 1a. cargo proof, merged binary, flag service.oci.enabled=false (feature compiled in)"
PROOF_BIN=$MERGED PLAIN_BIN=$PREV FREIGHTER_PROOF_VERSION=1.2.0 bash $D/proof-staging.sh 2>&1 | cut -c1-200 | sed 's/^/[oci=off storage=fs] /'
echo "=== 1b. OCI check (small image by tag and digest, 1 GiB layer, restart durability), flag service.oci.enabled=true"
PROOF_BIN=$MERGED bash $D/oci-staging-check.sh 2>&1 | cut -c1-230
echo "=== 1c. cargo proof, merged binary, flag service.oci.enabled=true on both instances"
FREIGHTER_SERVICE_EXTRA_STAGING="  oci:
    enabled: true
    data_dir: /var/lib/webfold-freighter/oci" FREIGHTER_SERVICE_EXTRA_PRODUCTION="  oci:
    enabled: true
    data_dir: /var/lib/freighter-production/oci" PROOF_BIN=$MERGED PLAIN_BIN=$PREV FREIGHTER_PROOF_VERSION=1.3.0 bash $D/proof-staging.sh 2>&1 | cut -c1-200 | sed 's/^/[oci=on storage=fs] /'

# ---------- 2. ours: conformance + bench ----------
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
  echo "    ours up: mint http=$c pid=$(systemctl show -p MainPID --value $UNIT) exe=$(readlink /proc/$(systemctl show -p MainPID --value $UNIT)/exe) oci_enabled=$(journalctl -u $UNIT -n 40 --no-pager | grep -o 'oci_enabled=[a-z]*' | tail -1)"
}
ours_down() {
  systemctl stop $UNIT; rm -rf /etc/systemd/system/$UNIT.service.d
  render_placeholder_cfg $CFG_S 3000 3001 $STATE freighter-staging staging
  systemctl daemon-reload; systemctl restart $CRED_UNIT; systemctl restart $UNIT
  rm -rf /var/lib/private/webfold-freighter/oci-conf
}
promoted "$CONF/PRODUCTION-PROMOTED" && { echo "refusing: promoted marker"; exit 2; }
require_classified "$CFG_S" staging || exit 2; require_classified "$CFG_P" production || exit 2
echo "=== 2. OURS [oci=on storage=fs]: conformance v1.1.1"
ours_up
$D/oci-conformance.sh "ours oci=on storage=fs" http://127.0.0.1:3000 $C/tok-ours $C/report-ours as-is 2>&1 | cut -c1-260
echo "=== 2b. OURS wrong-credential control"
$D/oci-conformance.sh "ours oci=on storage=fs, WRONG credential" http://127.0.0.1:3000 $C/tok-ours $C/report-ours-wrong wrong 2>&1 | grep -v '^\[profile\]' | cut -c1-260
echo "=== 2c. OURS bench"
$D/oci-bench.sh "ours oci=on storage=fs" http://127.0.0.1:3000 $C/tok-ours $(systemctl show -p MainPID --value $UNIT) 1024 $W 2>&1 | cut -c1-230
echo "    ours data dir: $(du -sm /var/lib/private/webfold-freighter/oci-conf | cut -f1) MB"; snap
ours_down; echo "    ours restored to the module package with placeholder config: $(systemctl is-active $UNIT)"

# ---------- 3. baseline: unmodified upstream summ, same host, same profile ----------
echo "=== 3. BASELINE unmodified upstream summ 1b1604b9 (private mode, one write key, defaults otherwise)"
head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n' > $C/key-baseline; chmod 600 $C/key-baseline
printf 'SUMM_WRITE_APIKEY=%s\n' "$(cat $C/key-baseline)" > $C/baseline.env; chmod 600 $C/baseline.env
systemd-run --quiet --unit=summ-baseline --property=DynamicUser=yes --property=StateDirectory=summ-baseline --property=EnvironmentFile=$C/baseline.env \
  $SUMM serve --listen 127.0.0.1:3500 --data-dir /var/lib/summ-baseline --auth-mode private
sleep 5
BP=$(systemctl show -p MainPID --value summ-baseline)
echo "    baseline up: $(systemctl is-active summ-baseline) pid=$BP exe=$(readlink /proc/$BP/exe) listeners=$(ss -ltnp | grep "pid=$BP," | awk '{print $4}' | tr '\n' ' ')"
echo "    baseline GET /v2/ with the key: $(printf 'header = "Authorization: Basic %s"\n' "$(printf 'ci:%s' "$(cat $C/key-baseline)" | base64 -w0)" | curl -s -o /dev/null -w '%{http_code}' -K - http://127.0.0.1:3500/v2/)  without: $(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:3500/v2/)"
$D/oci-conformance.sh "baseline summ 1b1604b9 (own defaults: UI, discovery API, pull counts, purge on)" http://127.0.0.1:3500 $C/key-baseline $C/report-base as-is 2>&1 | cut -c1-260
echo "=== 3b. BASELINE wrong-credential control"
$D/oci-conformance.sh "baseline WRONG credential" http://127.0.0.1:3500 $C/key-baseline $C/report-base-wrong wrong 2>&1 | grep -v '^\[profile\]' | cut -c1-260
echo "=== 3c. BASELINE bench (same layer file as ours)"
$D/oci-bench.sh "baseline summ" http://127.0.0.1:3500 $C/key-baseline $BP 1024 $W 2>&1 | cut -c1-230
echo "    baseline data dir: $(du -sm /var/lib/private/summ-baseline | cut -f1) MB"; snap
systemctl stop summ-baseline; rm -rf /var/lib/private/summ-baseline $C/baseline.env $C/key-baseline

# ---------- wrap up ----------
rm -f $W/layer.bin
kill -TERM $LP; wait $LP 2>/dev/null; sleep 1
echo "=== secret sampling over the whole run (command lines and environments of every process, journal; the throw-away conformance credentials are NOT among the patterns, they live in the runner's environment by necessity): $(cat $C/leak-real.out)"
echo "=== final: df -m /: $(df -m / | tail -1 | awk '{print $4}') MB free; units: $UNIT $(systemctl is-active $UNIT), production $(systemctl is-active $PROD_UNIT), freighter-s3 $(systemctl is-active freighter-s3)"
tar -C $C -czf /root/p1c-reports.tgz report-ours report-ours-wrong report-base report-base-wrong 2>/dev/null; ls -l /root/p1c-reports.tgz | awk '{print "reports: "$5" bytes"}'
rm -f $C/tok-ours $C/leak-real.out
echo P1C-DONE
