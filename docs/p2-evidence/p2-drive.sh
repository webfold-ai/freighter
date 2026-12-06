#!/bin/bash
# P2 (BlobBackend trait seam) acceptance driver: the OCI surface with the fs backend behaves as before. Runs on the staging host as root.
# RECORD OF WHAT RAN, not a reusable tool: it names this host's layout. Self-minted auth only. Every receipt line says oci=on storage=fs
# (backend: the filesystem BlobStore, behind the trait for P2 and directly for the base).
#  - base = merged main ef5d80d binary (P1c), P2 = the same plus the trait seam.
#  - OCI check (19 checks: push/pull by tag and digest, 1 GiB layer, restart durability) for each binary
#  - conformance v1.1.1 (P1c profile) and a 1 GiB push/pull on each binary in the order WARM-UP(base) base p2 p2 base, so run order cannot
#    explain a difference (P1c: the first push of a sequence is slower whichever registry it is)
export PATH=/opt/rust/cargo/bin:/usr/sbin:/sbin:/usr/bin:/bin RUSTUP_HOME=/opt/rust/rustup
export FREIGHTER_PROOF_SELF_MINTED_AUTH=yes FREIGHTER_PEPPER_STAGING=/etc/freighter/pepper-nix FREIGHTER_TOKEN_STAGING=/etc/freighter/self/tok-nix FREIGHTER_S3_UNIT=freighter-s3 FREIGHTER_CLIENT_DIR=/var/lib/freighter-client
D=/root/deploy
. $D/lib.sh
BASE=/opt/freighter/releases/p1c-merged/freighter
P2=/opt/freighter/releases/p2-trait/freighter
UNIT=webfold-freighter; PROD_UNIT=freighter-production; CRED_UNIT=freighter-credential
CFG_S=$CONF/nix-staging.yaml; CFG_P=$CONF/production.yaml
STATE=/var/lib/webfold-freighter; PEPPER_S=$FREIGHTER_PEPPER_STAGING
C=/root/conf; R=/root/p2-run; W=/var/lib/freighter-bench
mkdir -p $C $R $W; chmod 700 $C $R $W
snap() { echo "    [df -m /: $(df -m / | tail -1 | awk '{print $4}') MB free]"; }
echo "=== host $(hostname): base (merged main) $(sha256sum $BASE | cut -c1-16)...; P2 $(sha256sum $P2 | cut -c1-16)..."; snap
promoted "$CONF/PRODUCTION-PROMOTED" && { echo "refusing: promoted marker"; exit 2; }
require_classified "$CFG_S" staging || exit 2; require_classified "$CFG_P" production || exit 2

echo "=== 1. OCI check (19 checks incl. 1 GiB layer and restart durability) [oci=on storage=fs]"
for pair in "base:$BASE" "p2:$P2"; do
  n=${pair%%:*}; b=${pair#*:}
  echo "--- $n"
  PROOF_BIN=$b bash $D/oci-staging-check.sh 2>&1 | cut -c1-200 | grep -E "PASS|FAIL|passed|failed" | sed "s/^/[$n oci=on storage=fs] /" | tail -24
done

ours_up() { # binary label
  systemctl stop $UNIT $PROD_UNIT 2>/dev/null; rm -rf /var/lib/private/webfold-freighter/oci-p2
  FREIGHTER_SERVICE_EXTRA_STAGING="  oci:
    enabled: true
    data_dir: $STATE/oci-p2" render_proof_cfg $CFG_S 3000 3001 $STATE $PEPPER_S freighter-staging staging true
  d=/etc/systemd/system/$UNIT.service.d; mkdir -p $d
  printf '[Service]\nExecStart=\nExecStart=%s --private-registry --config %%d/config.yaml\n' "$1" > $d/p2.conf
  systemctl daemon-reload; systemctl restart $CRED_UNIT; systemctl start $UNIT; sleep 6
  c=$(curl -s -o $C/tok-p2 -w '%{http_code}' --data username=p2-$(date +%s)-$RANDOM http://127.0.0.1:3000/api/v1/crates/account); chmod 600 $C/tok-p2
  FREIGHTER_SERVICE_EXTRA_STAGING="  oci:
    enabled: true
    data_dir: $STATE/oci-p2" render_proof_cfg $CFG_S 3000 3001 $STATE $PEPPER_S freighter-staging staging false
  systemctl restart $CRED_UNIT; systemctl restart $UNIT; sleep 5
  echo "    up [$2 oci=on storage=fs]: mint http=$c pid=$(systemctl show -p MainPID --value $UNIT) exe=$(readlink /proc/$(systemctl show -p MainPID --value $UNIT)/exe) oci_enabled=$(journalctl -u $UNIT -n 40 --no-pager | grep -o 'oci_enabled=[a-z]*' | tail -1)"
}
ours_down() {
  systemctl stop $UNIT; rm -rf /etc/systemd/system/$UNIT.service.d
  render_placeholder_cfg $CFG_S 3000 3001 $STATE freighter-staging staging
  systemctl daemon-reload; systemctl restart $CRED_UNIT; systemctl restart $UNIT; systemctl start $PROD_UNIT; sleep 3
  rm -rf /var/lib/private/webfold-freighter/oci-p2; rm -f $C/tok-p2
}
SECRETS="/etc/freighter/self/tok-nix /etc/freighter/self/tok-production /etc/freighter/s3-staging.key /etc/freighter/s3-production.key /etc/freighter/pepper-nix /etc/freighter/pepper-production"
echo "decoy-cmd-$$-value" > $C/decoy-cmd.secret; echo "decoy-env-$$-value" > $C/decoy-env.secret
(bash -c "sleep 8; :" "decoy-cmd-$$-value" &); (DECOY_ENV_VAR="decoy-env-$$-value" bash -c "sleep 8; :" &); sleep 0.3
$D/leak-sample.sh $C/leak-control.out $C/decoy-cmd.secret $C/decoy-env.secret & CP=$!; sleep 4; kill -TERM $CP; wait $CP 2>/dev/null; sleep 0.5
echo "=== sampler positive control (expect hits well above 0): $(cat $C/leak-control.out)"; rm -f $C/decoy-cmd.secret $C/decoy-env.secret $C/leak-control.out
$D/leak-sample.sh $C/leak-p2.out $SECRETS & LP=$!

echo "=== 2. conformance (P1c profile, as-is credential, unset OCI_AUTOMATIC_CROSSMOUNT) and 1 GiB push/pull, order: WARM-UP(base) base p2 p2 base"
rm -f $W/layer.bin
i=0
for pair in "warmup:$BASE" "base-1:$BASE" "p2-1:$P2" "p2-2:$P2" "base-2:$BASE"; do
  n=${pair%%:*}; b=${pair#*:}; i=$((i+1))
  ours_up $b $n
  pid=$(systemctl show -p MainPID --value $UNIT)
  if [ $n != warmup ]; then
    $D/oci-conformance.sh "$n oci=on storage=fs" http://127.0.0.1:3000 $C/tok-p2 $R/report-$n as-is 2>&1 | grep -v '^\[profile\]' | grep -E "runner exit|Ran |SUCCESS|FAIL|junit" | cut -c1-220
  fi
  if [ $n = base-2 ]; then unset KEEP_LAYER; else export KEEP_LAYER=1; fi
  sync; sleep 2
  $D/oci-bench.sh "$n oci=on storage=fs${n/warmup/ (warm-up, discarded)}" http://127.0.0.1:3000 $C/tok-p2 $pid 1024 $W 2>&1 | cut -c1-200
  ours_down
done
unset KEEP_LAYER
echo "    layer.bin after the last run (must be absent): $(ls $W/layer.bin 2>&1 | tail -1)"
kill -TERM $LP; wait $LP 2>/dev/null; sleep 1
echo "=== secret sampling over the whole run: $(cat $C/leak-p2.out)"
tar -C $R -czf /root/p2-reports.tgz $(cd $R && ls -d report-*) 2>/dev/null; ls -l /root/p2-reports.tgz | awk '{print "reports: "$5" bytes"}'
rm -rf $R/report-* $C/leak-p2.out
snap
echo "units: $UNIT $(systemctl is-active $UNIT), production $(systemctl is-active $PROD_UNIT), freighter-s3 $(systemctl is-active freighter-s3)"
echo P2-DONE
