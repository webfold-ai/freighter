#!/bin/bash
# P4 acceptance driver (proxy cache + admission control), runs on the staging host as root. The transcript is the receipt.
# RECORD OF WHAT RAN, not a reusable tool: it names this host's layout (/root/deploy, /opt/freighter/releases, systemd units, ports 3000/3001).
# Self-minted authentication only (not the Cloudflare Access path); the registry is Freighter [oci=on storage=fs] with service.oci.proxy_file and
# service.oci.admission_file set; the upstreams are public registries over https. Outbound connections of the registry process are sampled at 20 Hz
# with ss (no strace on this host): a sample, not a packet capture.
export PATH=/opt/rust/cargo/bin:/usr/sbin:/sbin:/usr/bin:/bin RUSTUP_HOME=/opt/rust/rustup
export FREIGHTER_PROOF_SELF_MINTED_AUTH=yes FREIGHTER_PEPPER_STAGING=/etc/freighter/pepper-nix FREIGHTER_TOKEN_STAGING=/etc/freighter/self/tok-nix FREIGHTER_S3_UNIT=freighter-s3 FREIGHTER_CLIENT_DIR=/var/lib/freighter-client
D=/root/deploy
. $D/lib.sh
BIN=/opt/freighter/releases/p4-proxy/freighter
UNIT=webfold-freighter; PROD_UNIT=freighter-production; CRED_UNIT=freighter-credential
CFG_S=$CONF/nix-staging.yaml; CFG_P=$CONF/production.yaml
STATE=/var/lib/webfold-freighter; PEPPER_S=$FREIGHTER_PEPPER_STAGING
C=/root/conf; R=/root/p4-run; POL=/etc/freighter/p4
mkdir -p $C $R $POL; chmod 700 $C $R; chmod 755 $POL
snap() { echo "    [df -m /: $(df -m / | tail -1 | awk '{print $4}') MB free]"; }
FLAG="oci=on storage=fs"
echo "=== host $(hostname): P4 binary sha256 $(sha256sum $BIN | cut -c1-64)"; snap
promoted "$CONF/PRODUCTION-PROMOTED" && { echo "refusing: promoted marker"; exit 2; }
require_classified "$CFG_S" staging || exit 2; require_classified "$CFG_P" production || exit 2

cat > $POL/proxy.yaml <<'EOF'
upstreams:
  - prefix: proxy/hub
    url: https://registry-1.docker.io
    library_namespace: true
  - prefix: proxy/k8s
    url: https://registry.k8s.io
EOF
cat > $POL/admission.yaml <<'EOF'
rules:
  - name: cache-hub
    repos: ["proxy/hub/alpine", "proxy/hub/busybox"]
  - name: cache-k8s
    repos: ["proxy/k8s/pause"]
  - name: conformance
    repos: ["conformance/*"]
EOF
chmod 644 $POL/proxy.yaml $POL/admission.yaml

SECRETS="/etc/freighter/self/tok-nix /etc/freighter/self/tok-production /etc/freighter/s3-staging.key /etc/freighter/s3-production.key /etc/freighter/pepper-nix /etc/freighter/pepper-production"
echo "decoy-cmd-$$-value" > $C/decoy-cmd.secret; echo "decoy-env-$$-value" > $C/decoy-env.secret
(bash -c "sleep 8; :" "decoy-cmd-$$-value" &); (DECOY_ENV_VAR="decoy-env-$$-value" bash -c "sleep 8; :" &); sleep 0.3
$D/leak-sample.sh $C/leak-control.out $C/decoy-cmd.secret $C/decoy-env.secret & CP=$!; sleep 4; kill -TERM $CP; wait $CP 2>/dev/null; sleep 0.5
echo "=== sampler positive control (expect hits well above 0): $(cat $C/leak-control.out)"; rm -f $C/decoy-cmd.secret $C/decoy-env.secret $C/leak-control.out

ours_up() {
  systemctl stop $UNIT $PROD_UNIT 2>/dev/null; rm -rf /var/lib/private/webfold-freighter/oci-p4
  EXTRA="  oci:
    enabled: true
    data_dir: $STATE/oci-p4
    proxy_file: $POL/proxy.yaml
    admission_file: $POL/admission.yaml"
  FREIGHTER_SERVICE_EXTRA_STAGING="$EXTRA" render_proof_cfg $CFG_S 3000 3001 $STATE $PEPPER_S freighter-staging staging true
  d=/etc/systemd/system/$UNIT.service.d; mkdir -p $d
  printf '[Service]\nExecStart=\nExecStart=%s --private-registry --config %%d/config.yaml\n' "$BIN" > $d/p4.conf
  systemctl daemon-reload; systemctl restart $CRED_UNIT; systemctl start $UNIT; sleep 6
  c=$(curl -s -o $C/tok-p4 -w '%{http_code}' --data username=p4-$(date +%s) http://127.0.0.1:3000/api/v1/crates/account); chmod 600 $C/tok-p4
  # a SECOND token for the conformance runner, minted in the same window in which registration is open (it is closed again below); a separate token so the sampler patterns (tok-p4) do not match the runner's own OCI_PASSWORD
  cc=$(curl -s -o $C/tok-conf -w "%{http_code}" --data username=conf-$(date +%s) http://127.0.0.1:3000/api/v1/crates/account); chmod 600 $C/tok-conf
  FREIGHTER_SERVICE_EXTRA_STAGING="$EXTRA" render_proof_cfg $CFG_S 3000 3001 $STATE $PEPPER_S freighter-staging staging false
  systemctl restart $CRED_UNIT; systemctl restart $UNIT; sleep 5
  echo "    up [$FLAG]: mint http=$c conformance-token mint http=$cc pid=$(systemctl show -p MainPID --value $UNIT) exe=$(readlink /proc/$(systemctl show -p MainPID --value $UNIT)/exe) oci_enabled=$(journalctl -u $UNIT -n 60 --no-pager | grep -o 'oci_enabled=[a-z]*' | tail -1); $(journalctl -u $UNIT -n 60 --no-pager | grep -o 'admission control and proxy cache.*' | tail -1 | cut -c1-200)"
}
ours_down() {
  systemctl stop $UNIT; rm -rf /etc/systemd/system/$UNIT.service.d
  render_placeholder_cfg $CFG_S 3000 3001 $STATE freighter-staging staging
  systemctl daemon-reload; systemctl restart $CRED_UNIT; systemctl restart $UNIT; systemctl start $PROD_UNIT; sleep 3
  rm -rf /var/lib/private/webfold-freighter/oci-p4; rm -f $C/tok-p4 $C/tok-conf $C/tok-wrong
  echo "    restored to the module package with placeholder config: $(systemctl is-active $UNIT), production $(systemctl is-active $PROD_UNIT)"
}
ACCEPT='application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json'
# an authenticated GET against the registry; body to $2, headers to $3; prints the status
rget() { printf 'user = "ci:%s"\n' "$(cat $C/tok-p4)" | curl -s -K - -o "$2" -D "$3" -w '%{http_code}' -H "Accept: $ACCEPT" "http://127.0.0.1:3000$1"; }
hdr() { tr -d '\r' < "$2" | awk -v k="$1" 'tolower($1)==k":"{print $2}' | head -1; }
child_digest() { tr -d ' \t\r\n' < "$1" | tr '{' '\n' | awk '{ s=$0; last=""; while (match(s, /,"digest":"sha256:[0-9a-f]+"/)) { t=substr(s,RSTART,RLENGTH); sub(/^,"digest":"/,"",t); sub(/"$/,"",t); last=t; s=substr(s,RSTART+RLENGTH) } if (last!="") d=last } /"architecture":"amd64"/ && /"os":"linux"/ {print d; exit}'; }
# pull an image the way a client does: manifest by tag, (index -> the linux/amd64 child by digest), config and layers by digest, every digest verified. prints a one-line summary
pull_image() { # repo ref label
  local repo=$1 ref=$2 label=$3 st dg media child n=0 bad=0
  st=$(rget /v2/$repo/manifests/$ref $R/m.json $R/m.h); dg=$(hdr docker-content-digest $R/m.h)
  [ "$st" = 200 ] || { echo "    [$label] manifest $repo:$ref -> http $st: $(head -c 200 $R/m.json)"; return 1; }
  [ "sha256:$(sha256sum < $R/m.json | cut -c1-64)" = "$dg" ] || { echo "    [$label] manifest bytes do not hash to $dg"; return 1; }
  if grep -q '"manifests"' $R/m.json; then
    child=$(child_digest $R/m.json); st=$(rget /v2/$repo/manifests/$child $R/c.json $R/c.h); cp $R/c.json $R/m.json
    [ "$st" = 200 ] && [ "sha256:$(sha256sum < $R/m.json | cut -c1-64)" = "$child" ] || { echo "    [$label] child manifest $child -> http $st"; return 1; }
  fi
  for d in $(grep -o 'sha256:[0-9a-f]\{64\}' $R/m.json | sort -u); do
    st=$(rget /v2/$repo/blobs/$d $R/b.bin $R/b.h)
    if [ "$st" = 200 ] && [ "sha256:$(sha256sum < $R/b.bin | cut -c1-64)" = "$d" ]; then n=$((n+1)); else bad=$((bad+1)); fi
  done
  echo "    [$label] $repo:$ref -> index/manifest digest $dg; blobs verified=$n failed=$bad"
  [ $bad = 0 ]
}
# run a command while sampling the registry process's OUTBOUND peers (not loopback) at 20 Hz
outbytes() { ss -tinpH 2>/dev/null | awk -v pid="pid=$1," '/users:/ { keep = (index($0, pid) > 0 && $5 !~ /^127\./ && $5 !~ /^\[::1\]/); detail = 1; next } detail == 1 { if (keep) { if (match($0, /bytes_sent:[0-9]+/)) s += substr($0, RSTART + 11, RLENGTH - 11); if (match($0, /bytes_received:[0-9]+/)) r += substr($0, RSTART + 15, RLENGTH - 15) } detail = 0 } END { print s + 0 " sent, " r + 0 " received" }'; }
outbound() { # label cmd...
  local label=$1; shift; local pid=$(systemctl show -p MainPID --value $UNIT)
  local b0; b0=$(outbytes $pid)
  : > $R/out.txt
  ( while true; do ss -tnpH 2>/dev/null | grep "pid=$pid," | awk '{print $5}' | grep -v '^127\.\|^\[::1\]' >> $R/out.txt; sleep 0.05; done ) & local sp=$!
  "$@"; local rc=$?
  kill $sp 2>/dev/null; wait $sp 2>/dev/null
  echo "    [$label] bytes on the registry's non-loopback sockets: before=$b0 after=$(outbytes $pid)"
  echo "    [$label] outbound peers of the registry during the phase (ip:port, samples): $(sort $R/out.txt | uniq -c | sort -rn | head -8 | awk '{printf "%s(%s) ", $2, $1}')total_samples=$(wc -l < $R/out.txt)"
  return $rc
}
hub_digest() { local T; T=$(curl -s "https://auth.docker.io/token?service=registry.docker.io&scope=repository:library/$1:pull" | sed 's/.*"token":"\([^"]*\)".*/\1/'); printf 'header = "Authorization: Bearer %s"\n' "$T" | curl -s -I -K - -H "Accept: $ACCEPT" "https://registry-1.docker.io/v2/library/$1/manifests/$2" | tr -d '\r' | awk 'tolower($1)=="docker-content-digest:"{print $2}'; }

echo "=== bring-up [$FLAG], proxy cache for proxy/hub (Docker Hub, library namespace) and proxy/k8s, admission allow-list"
ours_up
$D/leak-sample.sh $C/leak-p4.out $SECRETS $C/tok-p4 & LP=$!

echo "=== A. miss then hit: alpine:3.20 and busybox:1.36 from Docker Hub, pause:3.10 from registry.k8s.io [$FLAG]"
H_ALPINE=$(hub_digest alpine 3.20); H_BUSY=$(hub_digest busybox 1.36)
echo "    upstream digests now: alpine:3.20=$H_ALPINE busybox:1.36=$H_BUSY"
echo "--- first pull (misses: each object is fetched from the upstream, digest-checked, stored, served)"
t0=$(date +%s.%N)
outbound first-pull bash -c "$(declare -f rget hdr child_digest pull_image); C=$C; R=$R; ACCEPT='$ACCEPT'; pull_image proxy/hub/alpine 3.20 first; pull_image proxy/hub/busybox 1.36 first; pull_image proxy/k8s/pause 3.10 first"
t1=$(date +%s.%N); echo "    first pulls took $(awk -v a=$t0 -v b=$t1 'BEGIN{printf "%.2f", b-a}') s"
echo "    cached alpine:3.20 index digest at our registry: $(rget /v2/proxy/hub/alpine/manifests/3.20 $R/x.json $R/x.h >/dev/null; hdr docker-content-digest $R/x.h) (Docker Hub says $H_ALPINE) => $([ "$(hdr docker-content-digest $R/x.h)" = "$H_ALPINE" ] && echo EQUAL || echo MISMATCH)"
echo "--- second pull (hits: nothing may go outbound)"
t0=$(date +%s.%N)
outbound second-pull bash -c "$(declare -f rget hdr child_digest pull_image); C=$C; R=$R; ACCEPT='$ACCEPT'; pull_image proxy/hub/alpine 3.20 second; pull_image proxy/hub/busybox 1.36 second; pull_image proxy/k8s/pause 3.10 second"
t1=$(date +%s.%N); echo "    second pulls took $(awk -v a=$t0 -v b=$t1 'BEGIN{printf "%.2f", b-a}') s"

echo "=== B. restart durability: the cache is in our store [$FLAG]"
systemctl restart $UNIT; sleep 6
outbound after-restart bash -c "$(declare -f rget hdr child_digest pull_image); C=$C; R=$R; ACCEPT='$ACCEPT'; pull_image proxy/hub/alpine 3.20 restart; pull_image proxy/k8s/pause 3.10 restart"

echo "=== C. admission control [$FLAG]"
st=$(rget /v2/proxy/hub/secret-image/manifests/latest $R/d.json $R/d.h); echo "    denied repository proxy/hub/secret-image: http $st body: $(head -c 260 $R/d.json)"
outbound denied-repo bash -c "$(declare -f rget); C=$C; R=$R; ACCEPT='$ACCEPT'; rget /v2/proxy/hub/another-secret/manifests/latest $R/d2.json $R/d2.h > /dev/null; echo \"    (a second denied repository, status \$(head -1 $R/d2.h | tr -d '\r'))\""
st=$(rget /v2/proxy/hub/alpine/tags/list $R/t.json $R/t.h); echo "    allowed repository tags/list: http $st"
st=$(rget /v2/proxy/hub/secret-image/tags/list $R/t.json $R/t.h); echo "    denied repository tags/list: http $st"
st=$(printf 'user = "ci:%s"\n' "$(cat $C/tok-p4)" | curl -s -K - -o $R/w.json -w '%{http_code}' -X PUT -H "Content-Type: application/vnd.oci.image.manifest.v1+json" --data-binary '{}' http://127.0.0.1:3000/v2/proxy/hub/alpine/manifests/evil); echo "    a client write into the proxy namespace: http $st $(head -c 160 $R/w.json)"
printf 'fr1_definitely-not-the-token-0000\n' > $C/tok-wrong; chmod 600 $C/tok-wrong
rgetr() { printf 'user = "ci:%s"\n' "$(cat $C/tok-p4)" | curl -s --path-as-is -K - -o "$2" -D "$3" -w '%{http_code}' -H "Accept: $ACCEPT" "http://127.0.0.1:3000$1"; }
st=$(printf 'user = "ci:%s"\n' "$(cat $C/tok-wrong)" | curl -s -K - -o /dev/null -w '%{http_code}' http://127.0.0.1:3000/v2/proxy/hub/alpine/manifests/3.20); echo "    wrong client credential: http $st (want 401)"
for bad in "proxy/hub/../x/manifests/1" "proxy/hub/Alpine/manifests/1" "proxy/hub//alpine/manifests/1" "proxy/hub/alpine/manifests/sha256:zz"; do
  st=$(rgetr "/v2/$bad" $R/h.json $R/h.h); echo "    hostile request /v2/$bad: http $st"
done

echo "=== D. conformance (P1c profile, as-is credential) with proxy and admission configured (the policy allows conformance/*) [$FLAG]"
$D/oci-conformance.sh "p4 proxy+admission $FLAG" http://127.0.0.1:3000 $C/tok-conf $R/report-p4 as-is 2>&1 | grep -v '^\[profile\]' | grep -E "runner exit|Ran |SUCCESS|FAIL|junit|skipped|failed" | cut -c1-220
kill -TERM $LP; wait $LP 2>/dev/null; sleep 1
echo "=== secret sampling over the whole run: $(cat $C/leak-p4.out)"
snap
ours_down
tar -C $R -czf /root/p4-reports.tgz report-p4 2>/dev/null; ls -l /root/p4-reports.tgz | awk '{print "reports: "$5" bytes"}'
rm -rf $R/report-p4 $C/leak-p4.out $C/tok-conf
echo P4-DONE
