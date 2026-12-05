#!/bin/bash
# OCI surface receipts with SELF-MINTED auth (filesystem-auth-backend), flag `service.oci.enabled=true`, blobs and metadata on the host's local disk
# (storage=fs). NOT the Cloudflare Access path. Every result line starts with "[oci=on storage=fs]" so a receipt can never be read as a statement
# about a deployment that has the surface off. Same guards as proof-staging.sh: nothing is changed unless the opt-in is set, the production-promoted
# marker is absent and the configuration files it rewrites are positively classified.
#
# usage: FREIGHTER_PROOF_SELF_MINTED_AUTH=yes PROOF_BIN=<oci-enabled freighter-proof binary> oci-staging-check.sh
# variables as for proof-staging.sh, plus FREIGHTER_OCI_DIR (default /var/lib/webfold-freighter/oci, under the unit's state directory) and
# FREIGHTER_OCI_BIG_MIB (default 1024: size of the large-layer test; the script refuses to run it with less than 6 GiB free).
# Secrets are read from files, never put in a command line or an environment variable.
set -u
umask 077
HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/lib.sh"
die() { echo "refusing/aborting: $*" >&2; exit 2; }
[ "${FREIGHTER_PROOF_SELF_MINTED_AUTH:-}" = yes ] || die "set FREIGHTER_PROOF_SELF_MINTED_AUTH=yes (self-minted auth, not the Cloudflare Access path)"
: "${PROOF_BIN:?}"
UNIT=${FREIGHTER_UNIT:-webfold-freighter}; PROD_UNIT=${FREIGHTER_PROD_UNIT:-freighter-production}; CRED_UNIT=${FREIGHTER_CRED_UNIT:-freighter-credential}
STAGING_STATE=${FREIGHTER_STAGING_STATE:-/var/lib/webfold-freighter}; PROD_STATE=${FREIGHTER_PROD_STATE:-/var/lib/freighter-production}
PEPPER_S=${FREIGHTER_PEPPER_STAGING:-$CONF/pepper-staging}
TOK_S=${FREIGHTER_TOKEN_STAGING:-$CONF/self/tok-staging}
BUCKET_S=${FREIGHTER_BUCKET_STAGING:-freighter-staging}; BUCKET_P=${FREIGHTER_BUCKET_PRODUCTION:-freighter-production}
OCI_DIR=${FREIGHTER_OCI_DIR:-/var/lib/webfold-freighter/oci}
BIG=${FREIGHTER_OCI_BIG_MIB:-1024}
W=${FREIGHTER_OCI_WORK:-/var/lib/freighter-oci-check}
CFG_S=$CONF/nix-staging.yaml; CFG_P=$CONF/production.yaml
PORT_S=3000; MET_S=3001; PORT_P=3100; MET_P=3101
U=http://127.0.0.1:$PORT_S

promoted "$CONF/PRODUCTION-PROMOTED" && die "$CONF/PRODUCTION-PROMOTED exists"
require_classified "$CFG_S" staging || exit 2
require_classified "$CFG_P" production || exit 2
[ -x "$PROOF_BIN" ] || die "PROOF_BIN must be an executable file"
for f in "$CONF/s3-staging.key" "$PEPPER_S" "$TOK_S"; do [ -s "$f" ] || die "missing $f"; done

fail=0
tag() { echo "[oci=on storage=fs] $*"; }
ok() { tag "PASS  $*"; }
bad() { tag "FAIL  $*"; fail=1; }
code() { curl -s -o /dev/null -w '%{http_code}' "$@" || true; }
mib() { awk -v b="$1" -v s="$2" 'BEGIN{printf "%.1f", b/1048576/s}'; }
HB=$W/.hdr-basic
restore() {
  rm -f "$HB"
  systemctl stop "$UNIT" 2>/dev/null
  rm -rf "/etc/systemd/system/$UNIT.service.d"
  render_placeholder_cfg "$CFG_S" $PORT_S $MET_S "$STAGING_STATE" "$BUCKET_S" staging
  systemctl daemon-reload; systemctl restart "$CRED_UNIT"; systemctl restart "$UNIT"
}
trap restore EXIT

mkdir -p "$W"; chmod 700 "$W"
tag "df -m / before: $(df -m / | tail -1 | awk '{print $4" MB free"}'); oci data dir: $OCI_DIR"
systemctl stop "$UNIT" "$PROD_UNIT" 2>/dev/null
rm -rf "$OCI_DIR"
FREIGHTER_SERVICE_EXTRA_STAGING="  oci:
    enabled: true
    data_dir: $OCI_DIR"
export FREIGHTER_SERVICE_EXTRA_STAGING
render_proof_cfg "$CFG_S" $PORT_S $MET_S "$STAGING_STATE" "$PEPPER_S" "$BUCKET_S" staging false
unset FREIGHTER_SERVICE_EXTRA_STAGING
d=/etc/systemd/system/$UNIT.service.d; mkdir -p "$d"
printf '[Service]\nExecStart=\nExecStart=%s --private-registry --config %%d/config.yaml\n' "$PROOF_BIN" > "$d/oci-check.conf"
systemctl daemon-reload; systemctl restart "$CRED_UNIT"; systemctl start "$UNIT"; sleep 6
systemctl is-active --quiet "$UNIT" || { bad "$UNIT is not active"; journalctl -u "$UNIT" -n 5 --no-pager | cut -c1-200; exit 1; }
PID=$(systemctl show -p MainPID --value "$UNIT")
tag "process: pid=$PID exe=$(readlink /proc/$PID/exe) listeners=$(ss -ltnp | grep -E "pid=$PID," | awk '{print $4}' | tr '\n' ' ')"
tag "journal start line: $(journalctl -u "$UNIT" -n 40 --no-pager | grep -o 'oci_enabled=[a-z]*' | tail -1)"
printf 'Authorization: Basic %s\n' "$(printf 'ci:%s' "$(cat "$TOK_S")" | base64 -w0)" > "$HB"; chmod 600 "$HB"
rq() { curl -s -H @"$HB" "$@"; }
rss() { awk '/VmRSS/{print $2}' /proc/"$PID"/status; }
tag "idle RSS: $(rss) KB"

# ---- authentication ----
[ "$(code "$U/v2/")" = 401 ] && ok "GET /v2/ without a credential: 401" || bad "unauthenticated /v2/"
[ "$(curl -s -D - -o /dev/null "$U/v2/" | tr -d '\r' | grep -ci '^www-authenticate: Basic')" = 1 ] && ok "401 carries the Basic challenge" || bad "no challenge"
wc=$(code -H 'Authorization: Basic YTpi' "$U/v2/"); case $wc in 401|403) ok "a wrong credential is refused: $wc" ;; *) bad "wrong credential gave $wc" ;; esac
[ "$(code -H @"$HB" "$U/v2/")" = 200 ] && ok "GET /v2/ with the credential: 200" || bad "authenticated /v2/"
[ "$(code -X PUT "$U/v2/x/manifests/latest")" = 401 ] && ok "an unauthenticated push: 401" || bad "unauthenticated push"

# ---- a small image by digest ----
cfg=$W/config.json; printf '{"architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[]}}' > "$cfg"
cdig=sha256:$(sha256sum "$cfg" | cut -d' ' -f1)
push() { # repo file digest
  loc=$(curl -s -D - -o /dev/null -X POST -H @"$HB" "$U/v2/$1/blobs/uploads/" | tr -d '\r' | awk 'tolower($1)=="location:"{print $2}')
  curl -s -o /dev/null -w '%{http_code}' -X PUT -H @"$HB" -H 'Content-Type: application/octet-stream' -T "$2" "$U${loc}?digest=$3"
}
[ "$(push p1b/app "$cfg" "$cdig")" = 201 ] && ok "config blob pushed" || bad "config blob push"
man=$W/manifest.json
printf '{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"%s","size":%s},"layers":[]}' "$cdig" "$(wc -c < "$cfg")" > "$man"
mdig=sha256:$(sha256sum "$man" | cut -d' ' -f1)
c=$(curl -s -o /dev/null -w '%{http_code}' -X PUT -H @"$HB" -H 'Content-Type: application/vnd.oci.image.manifest.v1+json' -T "$man" "$U/v2/p1b/app/manifests/stable")
[ "$c" = 201 ] && ok "manifest pushed by tag" || bad "manifest push ($c)"
for ref in stable "$mdig"; do
  got=sha256:$(rq "$U/v2/p1b/app/manifests/$ref" | sha256sum | cut -d' ' -f1)
  [ "$got" = "$mdig" ] && ok "pull manifest by $( [ "$ref" = stable ] && echo tag || echo digest ): digest equal ($mdig)" || bad "manifest by $ref: got $got"
done
got=sha256:$(rq "$U/v2/p1b/app/blobs/$cdig" | sha256sum | cut -d' ' -f1); [ "$got" = "$cdig" ] && ok "pull config blob by digest: equal" || bad "config blob digest"
rq "$U/v2/p1b/app/tags/list" | grep -q stable && ok "tags/list contains the tag" || bad "tags/list"
rq "$U/v2/_catalog" | grep -q 'p1b/app' && ok "_catalog lists the repository" || bad "_catalog"

# ---- a large layer through the fs path ----
free=$(df -m / | tail -1 | awk '{print $4}')
if [ "$free" -lt 6144 ]; then
  bad "large layer skipped: only $free MB free (need 6144)"
else
  head -c $((BIG*1048576)) /dev/urandom > "$W/big.bin"; bdig=sha256:$(sha256sum "$W/big.bin" | cut -d' ' -f1)
  rm -f "$W/rss-stop" "$W/rss-max"
  ( m=0; while [ ! -f "$W/rss-stop" ]; do r=$(rss); [ -n "$r" ] && [ "$r" -gt "$m" ] && m=$r && echo $m > "$W/rss-max"; sleep 0.2; done ) &
  SP=$!
  t0=$(date +%s.%N); c=$(push p1b/big "$W/big.bin" "$bdig"); t1=$(date +%s.%N)
  s=$(awk -v a="$t0" -v b="$t1" 'BEGIN{print b-a}')
  [ "$c" = 201 ] && ok "$BIG MiB layer pushed in one request: ${s}s ($(mib $((BIG*1048576)) "$s") MiB/s)" || bad "large push ($c)"
  t0=$(date +%s.%N); got=sha256:$(rq "$U/v2/p1b/big/blobs/$bdig" | sha256sum | cut -d' ' -f1); t1=$(date +%s.%N)
  s=$(awk -v a="$t0" -v b="$t1" 'BEGIN{print b-a}')
  [ "$got" = "$bdig" ] && ok "$BIG MiB layer pulled by digest: equal, ${s}s ($(mib $((BIG*1048576)) "$s") MiB/s)" || bad "large pull digest"
  rng=$(rq -H 'Range: bytes=1048576-2097151' "$U/v2/p1b/big/blobs/$bdig" | sha256sum | cut -d' ' -f1)
  src=$(dd if="$W/big.bin" bs=1048576 skip=1 count=1 2>/dev/null | sha256sum | cut -d' ' -f1)
  [ "$rng" = "$src" ] && ok "ranged pull (1 MiB at 1 MiB) equals the source bytes" || bad "range"
  touch "$W/rss-stop"; sleep 0.5; wait $SP 2>/dev/null
  tag "peak RSS of the freighter process during push+pull of $BIG MiB: $(cat "$W/rss-max" 2>/dev/null) KB ($(( $(cat "$W/rss-max" 2>/dev/null || echo 0) / 1024 )) MiB)"
  tag "data dir size: $(du -sm "$OCI_DIR" 2>/dev/null | cut -f1) MB; df now: $(df -m / | tail -1 | awk '{print $4" MB free"}')"
  rm -f "$W/big.bin"
fi

# ---- restart durability (metadata in RocksDB, blobs on disk) ----
a=$PID; systemctl restart "$UNIT"; sleep 6; PID=$(systemctl show -p MainPID --value "$UNIT")
tag "restart: pid $a -> $PID"
got=sha256:$(rq "$U/v2/p1b/app/manifests/stable" | sha256sum | cut -d' ' -f1); [ "$got" = "$mdig" ] && ok "after restart: tag still resolves to the same digest" || bad "tag lost on restart"
got=sha256:$(rq "$U/v2/p1b/app/blobs/$cdig" | sha256sum | cut -d' ' -f1); [ "$got" = "$cdig" ] && ok "after restart: blob by digest equal" || bad "blob lost on restart"
if [ -n "${bdig:-}" ]; then
  got=sha256:$(rq "$U/v2/p1b/big/blobs/$bdig" | sha256sum | cut -d' ' -f1); [ "$got" = "$bdig" ] && ok "after restart: $BIG MiB layer equal" || bad "large blob lost on restart"
fi
rq "$U/v2/p1b/app/tags/list" | grep -q stable && ok "after restart: tags/list intact" || bad "tags after restart"

# ---- clean up what this run created (it is test data on a staging host) ----
systemctl stop "$UNIT"; rm -rf "$OCI_DIR" "$W"; mkdir -p "$W"; chmod 700 "$W"
tag "removed the test data; df -m /: $(df -m / | tail -1 | awk '{print $4" MB free"}')"
[ $fail -eq 0 ] && tag "OCI CHECK PASSED (self-minted auth; not the Cloudflare Access path)" || tag "OCI CHECK FAILED"
exit $fail
