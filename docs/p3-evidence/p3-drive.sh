#!/bin/bash
# P3 acceptance driver (freighter sync), runs on the staging host as root. The transcript is the receipt.
# RECORD OF WHAT RAN, not a reusable tool: it names this staging host's layout (/root/deploy, /opt/freighter/releases, systemd units, ports 3000/3001).
# Self-minted authentication only (not the Cloudflare Access path); the destination is Freighter [oci=on storage=fs]; sources are public registries over https.
export PATH=/opt/rust/cargo/bin:/usr/sbin:/sbin:/usr/bin:/bin RUSTUP_HOME=/opt/rust/rustup
export FREIGHTER_PROOF_SELF_MINTED_AUTH=yes FREIGHTER_PEPPER_STAGING=/etc/freighter/pepper-nix FREIGHTER_TOKEN_STAGING=/etc/freighter/self/tok-nix FREIGHTER_S3_UNIT=freighter-s3 FREIGHTER_CLIENT_DIR=/var/lib/freighter-client
D=/root/deploy
. $D/lib.sh
BIN=/opt/freighter/releases/p3-sync/freighter
UNIT=webfold-freighter; PROD_UNIT=freighter-production; CRED_UNIT=freighter-credential
CFG_S=$CONF/nix-staging.yaml; CFG_P=$CONF/production.yaml
STATE=/var/lib/webfold-freighter; PEPPER_S=$FREIGHTER_PEPPER_STAGING
C=/root/conf; R=/root/p3-run
mkdir -p $C $R; chmod 700 $C $R
snap() { echo "    [df -m /: $(df -m / | tail -1 | awk '{print $4}') MB free]"; }
FLAG="oci=on storage=fs"
echo "=== host $(hostname): freighter P3 binary sha256 $(sha256sum $BIN | cut -c1-64)"; snap

SECRETS="/etc/freighter/self/tok-nix /etc/freighter/self/tok-production /etc/freighter/s3-staging.key /etc/freighter/s3-production.key /etc/freighter/pepper-nix /etc/freighter/pepper-production"
echo "decoy-cmd-$$-value" > $C/decoy-cmd.secret; echo "decoy-env-$$-value" > $C/decoy-env.secret
(bash -c "sleep 8; :" "decoy-cmd-$$-value" &); (DECOY_ENV_VAR="decoy-env-$$-value" bash -c "sleep 8; :" &); sleep 0.3
$D/leak-sample.sh $C/leak-control.out $C/decoy-cmd.secret $C/decoy-env.secret & CP=$!; sleep 4; kill -TERM $CP; wait $CP 2>/dev/null; sleep 0.5
echo "=== sampler positive control (expect hits well above 0): $(cat $C/leak-control.out)"; rm -f $C/decoy-cmd.secret $C/decoy-env.secret $C/leak-control.out

ours_up() {
  systemctl stop $UNIT $PROD_UNIT 2>/dev/null; rm -rf /var/lib/private/webfold-freighter/oci-sync
  FREIGHTER_SERVICE_EXTRA_STAGING="  oci:
    enabled: true
    data_dir: $STATE/oci-sync" render_proof_cfg $CFG_S 3000 3001 $STATE $PEPPER_S freighter-staging staging true
  d=/etc/systemd/system/$UNIT.service.d; mkdir -p $d
  printf '[Service]\nExecStart=\nExecStart=%s --private-registry --config %%d/config.yaml\n' "$BIN" > $d/p3.conf
  systemctl daemon-reload; systemctl restart $CRED_UNIT; systemctl start $UNIT; sleep 6
  c=$(curl -s -o $C/tok-sync -w '%{http_code}' --data username=sync-$(date +%s) http://127.0.0.1:3000/api/v1/crates/account); chmod 600 $C/tok-sync
  FREIGHTER_SERVICE_EXTRA_STAGING="  oci:
    enabled: true
    data_dir: $STATE/oci-sync" render_proof_cfg $CFG_S 3000 3001 $STATE $PEPPER_S freighter-staging staging false
  systemctl restart $CRED_UNIT; systemctl restart $UNIT; sleep 5
  echo "    destination up [$FLAG]: mint http=$c pid=$(systemctl show -p MainPID --value $UNIT) exe=$(readlink /proc/$(systemctl show -p MainPID --value $UNIT)/exe) oci_enabled=$(journalctl -u $UNIT -n 40 --no-pager | grep -o 'oci_enabled=[a-z]*' | tail -1)"
}
ours_down() {
  systemctl stop $UNIT; rm -rf /etc/systemd/system/$UNIT.service.d
  render_placeholder_cfg $CFG_S 3000 3001 $STATE freighter-staging staging
  systemctl daemon-reload; systemctl restart $CRED_UNIT; systemctl restart $UNIT; systemctl start $PROD_UNIT; sleep 3
  rm -rf /var/lib/private/webfold-freighter/oci-sync; rm -f $C/tok-sync $C/tok-wrong
  echo "    destination restored to the module package with placeholder config: $(systemctl is-active $UNIT), production $(systemctl is-active $PROD_UNIT)"
}
promoted "$CONF/PRODUCTION-PROMOTED" && { echo "refusing: promoted marker"; exit 2; }
require_classified "$CFG_S" staging || exit 2; require_classified "$CFG_P" production || exit 2

# ---- resolve the pins: the digest each registry reports NOW for the tag, taken as the pin (the run then proves equality) ----
hub_token() { curl -s "https://auth.docker.io/token?service=registry.docker.io&scope=repository:$1:pull" | sed 's/.*"token":"\([^"]*\)".*/\1/'; }
ACCEPT='application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json'
child_digest() { # url bearer: the digest of the linux/amd64 child manifest of an index
  printf 'header = "Authorization: Bearer %s"\n' "$2" | curl -s -K - -H "Accept: $ACCEPT" "$1" | tr '{' '\n' | awk '{ s=$0; last=""; while (match(s, /,"digest":"sha256:[0-9a-f]+"/)) { t=substr(s,RSTART,RLENGTH); sub(/^,"digest":"/,"",t); sub(/"$/,"",t); last=t; s=substr(s,RSTART+RLENGTH) } if (last!="") d=last } /"architecture":"amd64"/ && /"os":"linux"/ {print d; exit}'
}
head_digest() { # url [bearer-token]
  if [ -n "${2:-}" ]; then printf 'header = "Authorization: Bearer %s"\n' "$2" | curl -s -I -L -K - -H "Accept: $ACCEPT" "$1" | tr -d '\r' | awk 'tolower($1)=="docker-content-digest:"{print $2}'
  else curl -s -I -L -H "Accept: $ACCEPT" "$1" | tr -d '\r' | awk 'tolower($1)=="docker-content-digest:"{print $2}'; fi
}
T=$(hub_token library/alpine);   D_ALPINE=$(head_digest https://registry-1.docker.io/v2/library/alpine/manifests/3.20 "$T")
T=$(hub_token library/busybox);  D_BUSY=$(child_digest https://registry-1.docker.io/v2/library/busybox/manifests/1.36 "$T")
T=$(hub_token library/python);   D_PY=$(child_digest https://registry-1.docker.io/v2/library/python/manifests/3.12-slim "$T")
D_PAUSE=$(head_digest https://registry.k8s.io/v2/pause/manifests/3.10)
echo "=== pins resolved today (index digests for alpine:3.20 and pause:3.10, the linux/amd64 child manifest digest for busybox:1.36 and python:3.12-slim): alpine:3.20=$D_ALPINE busybox:1.36=$D_BUSY pause:3.10=$D_PAUSE python:3.12-slim=$D_PY"
for d in "$D_ALPINE" "$D_BUSY" "$D_PAUSE" "$D_PY"; do case $d in sha256:????????????????????????????????????????????????????????????????) ;; *) echo "FAIL: a pin did not resolve ($d)"; exit 3;; esac; done

cfg() { # file target-prefix dest-cred mappings-body
  cat > $1 <<EOF
destination:
  url: http://127.0.0.1:3000
  username: ci
  credential_file: $3
sources:
  hub:
    url: https://registry-1.docker.io
  k8s:
    url: https://registry.k8s.io
options:
  max_concurrent: 4
  timeout_secs: 600
mappings:
$4
EOF
  chmod 600 $1
}
SET3="  - source: hub
    repo: library/alpine
    target: mirror/alpine
    pins:
      - digest: $D_ALPINE
        tag: \"3.20\"
  - source: hub
    repo: library/busybox
    target: mirror/busybox
    pins:
      - digest: $D_BUSY
        tag: \"1.36\"
  - source: hub
    repo: library/alpine
    target: mirror/alpine-b
    pins:
      - digest: $D_ALPINE
        tag: \"3.20\"
  - source: k8s
    repo: pause
    target: mirror/pause
    pins:
      - digest: $D_PAUSE
        tag: \"3.10\""
v2count() { curl -s http://127.0.0.1:3001/metrics | awk '/^freighter_request_duration_seconds_count/ && /endpoint="\/v2/ {s+=$NF} END{print s+0}'; }
mhead() { printf 'user = "ci:%s"\n' "$(cat $C/tok-sync)" | curl -s -o /dev/null -D - -K - -H "Accept: $ACCEPT" "http://127.0.0.1:3000/v2/$1/manifests/$2" | tr -d '\r' | awk 'tolower($1)=="docker-content-digest:"{print $2}'; }

run_sync() { # cfg out err peers-file: run freighter sync, sampling its TCP peers at 20 Hz (no strace on this host)
  : > $4
  $BIN sync --config $1 > $2 2> $3 & local sp=$!
  while kill -0 $sp 2>/dev/null; do ss -tnpH 2>/dev/null | grep "pid=$sp," | awk '{print $5}' >> $4; sleep 0.05; done
  wait $sp
}
samp() { $D/leak-sample.sh $C/leak-$1.out $SECRETS $C/tok-sync & SPID=$!; }
samp_stop() { kill -TERM $SPID 2>/dev/null; wait $SPID 2>/dev/null; sleep 0.5; echo "    secret sampling [$1]: $(cat $C/leak-$1.out)"; rm -f $C/leak-$1.out; }

echo "=== bring-up [$FLAG]"
ours_up
samp all

echo "=== A. config checks: refusals before any request [$FLAG]"
cfg $R/ok.yaml x $C/tok-sync "$SET3"
$BIN sync --config $R/ok.yaml --check; echo "    --check exit=$?"
cp $C/tok-sync $C/tok-loose; chmod 644 $C/tok-loose; cfg $R/loose.yaml x $C/tok-loose "$SET3"
$BIN sync --config $R/loose.yaml --check; echo "    group/world-readable credential file: exit=$? (want 3)"; rm -f $C/tok-loose
sed 's#http://127.0.0.1:3000#http://registry.example.test#' $R/ok.yaml > $R/http.yaml; chmod 600 $R/http.yaml
$BIN sync --config $R/http.yaml --check; echo "    http to a non-loopback host: exit=$? (want 3)"
sed 's#library/alpine#Library/Alpine#' $R/ok.yaml > $R/upper.yaml; chmod 600 $R/upper.yaml
$BIN sync --config $R/upper.yaml --check; echo "    uppercase repository name: exit=$? (want 3)"
echo "    freighter sync with the credential on argv is not a thing: the CLI has no credential flag: $($BIN sync --config $R/ok.yaml --token x 2>&1 | head -1)"

echo "=== B. first sync: pinned images: alpine:3.20 (a multi-arch index) into two repositories, busybox:1.36 (one platform), pause:3.10 (a multi-arch index) [$FLAG]"
m0=$(v2count); t0=$(date +%s.%N)
run_sync $R/ok.yaml $R/sync-1.out $R/sync-1.err $R/peers-1.txt; rc=$?
t1=$(date +%s.%N); m1=$(v2count)
cut -c1-330 $R/sync-1.out; echo "    exit=$rc wall=$(awk -v a=$t0 -v b=$t1 'BEGIN{printf "%.2f", b-a}')s; destination /v2 requests during the run: $((m1-m0))"
for pair in "mirror/alpine:3.20:$D_ALPINE" "mirror/alpine-b:3.20:$D_ALPINE" "mirror/busybox:1.36:$D_BUSY" "mirror/pause:3.10:$D_PAUSE"; do
  repo=${pair%%:*}; rest=${pair#*:}; tag=${rest%%:*}; want=${rest#*:}
  got=$(mhead $repo $tag); gotd=$(mhead $repo $want)
  echo "    $repo:$tag manifest digest at the destination: $got  by pinned digest: $gotd  pinned: $want  => $([ "$got" = "$want" ] && [ "$gotd" = "$want" ] && echo EQUAL || echo MISMATCH)"
done
echo "    egress, run 1: peers of the sync process sampled at 20 Hz via ss (ip:port, samples): $(sort $R/peers-1.txt | uniq -c | sort -rn | head -14 | awk '{printf "%s(%s) ", $2, $1}')"
for h in registry-1.docker.io auth.docker.io production.cloudflare.docker.com registry.k8s.io; do getent ahosts $h | awk '{print $1}' | sort -u | sed "s/$/ $h/"; done > $R/names.txt 2>/dev/null
awk '{print $1}' $R/peers-1.txt | sort -u | while read p; do ip=${p%:*}; n=$(awk -v ip="$ip" '$1==ip{print $2}' $R/names.txt | head -1); echo "      $p => ${n:-unattributed (a CDN or redirect target named by a source)}"; done

echo "=== C. second run: nothing to transfer [$FLAG]"
m0=$(v2count)
run_sync $R/ok.yaml $R/sync-2.out $R/sync-2.err $R/peers-2.txt; rc=$?
m1=$(v2count); cut -c1-330 $R/sync-2.out; echo "    exit=$rc; destination /v2 requests during the run: $((m1-m0))"
echo "    egress, run 2: peers of the sync process (ip:port, samples): $(sort $R/peers-2.txt | uniq -c | sort -rn | head -14 | awk '{printf "%s(%s) ", $2, $1}')"

echo "=== D. kill mid-sync, then re-run (python:3.12-slim, the linux/amd64 manifest pinned; the tag must be absent after the kill) [$FLAG]"
cfg $R/big.yaml x $C/tok-sync "  - source: hub
    repo: library/python
    target: mirror/python
    pins:
      - digest: $D_PY
        tag: \"3.12-slim\""
killed=no; TARGET=none
for ms in 3.0 2.4 1.9 1.5 1.2 0.8 0.5; do
  TARGET=mirror/py-$(date +%s)
  sed "s#mirror/python#$TARGET#" $R/big.yaml > $R/big-k.yaml; chmod 600 $R/big-k.yaml
  $BIN sync --config $R/big-k.yaml > /dev/null 2>&1 & SP=$!; sleep $ms; kill -KILL $SP 2>/dev/null; wait $SP 2>/dev/null
  after=$(mhead $TARGET 3.12-slim)
  if [ -z "$after" ]; then killed="yes (SIGKILL after ${ms}s)"; break; fi
  echo "    (the sync had finished before ${ms}s: tag present at $TARGET; trying an earlier kill on a fresh repository)"
done
echo "    killed mid-sync: $killed; $TARGET manifest tag after the kill: '${after:-<absent>}'"
m0=$(v2count)
$BIN sync --config $R/big-k.yaml > $R/sync-3.out 2>$R/sync-3.err; rc=$?
m1=$(v2count); cut -c1-330 $R/sync-3.out; echo "    re-run exit=$rc; destination /v2 requests: $((m1-m0))"
echo "    python:3.12-slim at the destination: $(mhead $TARGET 3.12-slim) pinned: $D_PY => $([ "$(mhead $TARGET 3.12-slim)" = "$D_PY" ] && echo EQUAL || echo MISMATCH)"

echo "=== E. wrong destination credential control [$FLAG]"
printf 'fr1_definitely-not-the-token-0000\n' > $C/tok-wrong; chmod 600 $C/tok-wrong
cfg $R/wrong.yaml x $C/tok-wrong "  - source: hub
    repo: library/alpine
    target: mirror/never
    pins:
      - digest: $D_ALPINE
        tag: \"3.20\""
$BIN sync --config $R/wrong.yaml > $R/sync-wrong.out 2>$R/sync-wrong.err; rc=$?
cut -c1-300 $R/sync-wrong.out; echo "    exit=$rc (want 1 or 2); mirror/never tag at the destination: '$(mhead mirror/never 3.20)' (want empty)"

echo "=== F. restart durability of the destination [$FLAG]"
samp_stop all
systemctl restart $UNIT; sleep 6
for pair in "mirror/alpine:3.20:$D_ALPINE" "mirror/busybox:1.36:$D_BUSY" "mirror/pause:3.10:$D_PAUSE" "$TARGET:3.12-slim:$D_PY"; do
  repo=${pair%%:*}; rest=${pair#*:}; tag=${rest%%:*}; want=${rest#*:}
  echo "    after restart $repo:$tag => $(mhead $repo $tag) (want $want)"
done
echo "    sync after the restart (should skip everything): $($BIN sync --config $R/ok.yaml | tail -1 | cut -c1-200)"

echo "=== G. conformance (P1c profile, as-is credential) on the destination AFTER the sync [$FLAG]"
$D/oci-conformance.sh "p3 destination $FLAG, after sync" http://127.0.0.1:3000 $C/tok-sync $R/report-after as-is 2>&1 | grep -v '^\[profile\]' | cut -c1-260
snap
ours_down
tar -C $R -czf /root/p3-reports.tgz report-after sync-1.out sync-2.out sync-3.out sync-wrong.out peers-1.txt peers-2.txt 2>/dev/null; ls -l /root/p3-reports.tgz | awk '{print "reports: "$5" bytes"}'
rm -rf $R/report-after
echo P3-DONE
