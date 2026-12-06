#!/bin/bash
# P4: the cargo behaviour with the OCI flag OFF (and with the feature compiled OUT) answers a 51-request matrix identically to main (the dependency graph is identical; the binary is not: it carries the two new config keys).
# Runs on the staging host as root. RECORD OF WHAT RAN (names this host's layout). Self-minted auth only.
#  1. a 51-request route matrix (10 paths x 5 methods + OPTIONS) sent to three binaries, one at a time: merged main (feature oci, flag off), P4 (feature oci, flag off),
#     P4 built WITHOUT the feature; each response is reduced to "status length sha256(body)" and the three lists are compared line by line.
#  2. the item-182 cargo proof (15 checks) with the P4 binaries, flag off and feature off.
export PATH=/opt/rust/cargo/bin:/usr/sbin:/sbin:/usr/bin:/bin RUSTUP_HOME=/opt/rust/rustup
export FREIGHTER_PROOF_SELF_MINTED_AUTH=yes FREIGHTER_PEPPER_STAGING=/etc/freighter/pepper-nix FREIGHTER_TOKEN_STAGING=/etc/freighter/self/tok-nix FREIGHTER_S3_UNIT=freighter-s3 FREIGHTER_CLIENT_DIR=/var/lib/freighter-client
D=/root/deploy
. $D/lib.sh
BASE=/opt/freighter/releases/p1c-merged/freighter
ON=/opt/freighter/releases/p4-proxy/freighter
OFF=/opt/freighter/releases/p4-off/freighter
PREV=/opt/freighter/releases/p1b-oci/freighter
UNIT=webfold-freighter; PROD_UNIT=freighter-production; CRED_UNIT=freighter-credential
CFG_S=$CONF/nix-staging.yaml; CFG_P=$CONF/production.yaml
STATE=/var/lib/webfold-freighter; PEPPER_S=$FREIGHTER_PEPPER_STAGING
C=/root/conf; R=/root/p4-off; mkdir -p $C $R; chmod 700 $C $R
echo "=== host $(hostname): base (merged main, feature oci, flag off) $(sha256sum $BASE | cut -c1-16)...; P4 feature oci, flag off $(sha256sum $ON | cut -c1-16)...; P4 feature compiled out $(sha256sum $OFF | cut -c1-16)..."
promoted "$CONF/PRODUCTION-PROMOTED" && { echo "refusing: promoted marker"; exit 2; }
require_classified "$CFG_S" staging || exit 2; require_classified "$CFG_P" production || exit 2

inst_up() { # binary: the staging instance on 3000/3001 running it, no oci block (flag off), a fresh token in $C/tok-probe
  systemctl stop $UNIT $PROD_UNIT 2>/dev/null
  render_proof_cfg $CFG_S 3000 3001 $STATE $PEPPER_S freighter-staging staging true
  d=/etc/systemd/system/$UNIT.service.d; mkdir -p $d
  printf '[Service]\nExecStart=\nExecStart=%s --private-registry --config %%d/config.yaml\n' "$1" > $d/p4.conf
  systemctl daemon-reload; systemctl restart $CRED_UNIT; systemctl start $UNIT; sleep 6
  c=$(curl -s -o $C/tok-probe -w '%{http_code}' --data username=probe-$(date +%s)-$RANDOM http://127.0.0.1:3000/api/v1/crates/account); chmod 600 $C/tok-probe
  render_proof_cfg $CFG_S 3000 3001 $STATE $PEPPER_S freighter-staging staging false
  systemctl restart $CRED_UNIT; systemctl restart $UNIT; sleep 5
  echo "    up: $(basename $(dirname $1)) mint http=$c pid=$(systemctl show -p MainPID --value $UNIT) exe=$(readlink /proc/$(systemctl show -p MainPID --value $UNIT)/exe) oci_enabled=$(journalctl -u $UNIT -n 40 --no-pager | grep -o 'oci_enabled=[a-z]*' | tail -1)"
}
inst_down() {
  systemctl stop $UNIT; rm -rf /etc/systemd/system/$UNIT.service.d
  render_placeholder_cfg $CFG_S 3000 3001 $STATE freighter-staging staging
  systemctl daemon-reload; systemctl restart $CRED_UNIT; systemctl restart $UNIT; systemctl start $PROD_UNIT; sleep 3
  rm -f $C/tok-probe
  echo "    restored to the module package: $(systemctl is-active $UNIT), production $(systemctl is-active $PROD_UNIT)"
}
matrix() { # out-file
  : > $1
  local paths="/healthcheck /index/config.json /index/3/n/nonexistent /downloads/none/0.0.1 /api/v1/crates/none/owners /api/v1/crates/none/0.0.1/yank /v2/ /v2/_catalog /v2/a/b/manifests/latest /v2/a/blobs/uploads/"
  for p in $paths; do
    for m in GET HEAD POST PUT DELETE; do
      out=$(printf 'header = "Authorization: %s"\n' "$(cat $C/tok-probe)" | curl -s -K - -X $m -o $R/body.tmp -w '%{http_code} %{size_download}' --data-binary '' --max-time 10 "http://127.0.0.1:3000$p" 2>/dev/null)
      if [ "$m" = HEAD ]; then out=$(printf 'header = "Authorization: %s"\n' "$(cat $C/tok-probe)" | curl -s -K - -I -o /dev/null -w '%{http_code} 0' --max-time 10 "http://127.0.0.1:3000$p" 2>/dev/null); : > $R/body.tmp; fi
      echo "$m $p $out $(sha256sum < $R/body.tmp | cut -c1-16)" >> $1
    done
  done
  out=$(printf 'header = "Authorization: %s"\n' "$(cat $C/tok-probe)" | curl -s -K - -X OPTIONS -o $R/body.tmp -w '%{http_code} %{size_download}' --max-time 10 "http://127.0.0.1:3000/" 2>/dev/null)
  echo "OPTIONS / $out $(sha256sum < $R/body.tmp | cut -c1-16)" >> $1
}
for pair in "base:$BASE" "p4-oci-flag-off:$ON" "p4-feature-off:$OFF"; do
  name=${pair%%:*}; bin=${pair#*:}
  echo "=== matrix against $name"
  inst_up $bin
  matrix $R/matrix-$name.txt
  echo "    requests sent: $(wc -l < $R/matrix-$name.txt)"
  inst_down
done
echo "=== comparison (the status code, the byte count and the body hash of every response)"
for n in p4-oci-flag-off p4-feature-off; do
  if diff -q $R/matrix-base.txt $R/matrix-$n.txt > /dev/null; then echo "    base vs $n: IDENTICAL over $(wc -l < $R/matrix-base.txt) requests"; else echo "    base vs $n: DIFFERENT:"; diff $R/matrix-base.txt $R/matrix-$n.txt | head -20; fi
done
echo "    status histogram (base): $(awk '{print $3}' $R/matrix-base.txt | sort | uniq -c | tr '\n' ' ')"
echo "    positive control of the comparison: a one-byte change in a copy is reported: $(sed '5s/ [0-9a-f]*$/ 0000000000000000/' $R/matrix-base.txt > $R/matrix-mut.txt; diff -q $R/matrix-base.txt $R/matrix-mut.txt > /dev/null && echo NOT-DETECTED || echo detected)"

echo "=== item-182 cargo proof with the P4 binaries"
echo "=== proof, feature oci compiled in, service.oci.enabled=false [oci=off storage=fs]"
PROOF_BIN=$ON PLAIN_BIN=$PREV FREIGHTER_PROOF_VERSION=1.$((10 + $(date +%s) % 80000)).0 bash $D/proof-staging.sh 2>&1 | cut -c1-200 | sed 's/^/[oci=off storage=fs] /' | grep -E "PASS|FAIL|passed|failed" | tail -22
echo "=== proof, feature oci compiled OUT [oci=off(feature) storage=fs]"
PROOF_BIN=$OFF PLAIN_BIN=$PREV FREIGHTER_PROOF_VERSION=1.$((90010 + $(date +%s) % 80000)).0 bash $D/proof-staging.sh 2>&1 | cut -c1-200 | sed 's/^/[oci=off(feature) storage=fs] /' | grep -E "PASS|FAIL|passed|failed" | tail -22
echo P4-OFF-DONE
