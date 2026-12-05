#!/bin/bash
# STAGING PROOF with SELF-MINTED AUTH (filesystem-auth-backend). This is NOT the production Cloudflare Access path and proves
# nothing about it. It refuses to run against a production-promoted or unclassified configuration.
#
# Runs as root on the host that runs the registry (systemd, no Nix needed). Expected layout (every path/name is overridable):
#   $FREIGHTER_CONF_DIR (default /etc/freighter) holds s3-staging.key, s3-production.key (S3 access key files) and the pepper files
#   named by FREIGHTER_PEPPER_STAGING / FREIGHTER_PEPPER_PRODUCTION (24 url-safe base64 chars each);
#   the module unit (FREIGHTER_UNIT, default webfold-freighter) and its credential unit (FREIGHTER_CRED_UNIT, default
#   freighter-credential) are installed, with the YAML at $CONF/nix-staging.yaml; a second unit (FREIGHTER_PROD_UNIT, default
#   freighter-production) serves the production-configuration instance on its own port, state, bucket and key;
#   an S3-compatible backend answers at FREIGHTER_S3_ENDPOINT (default http://127.0.0.1:18080/s3/) with the two buckets; if it is a
#   unit, name it in FREIGHTER_S3_UNIT and the proof also restarts it; cargo is on PATH.
# usage: FREIGHTER_PROOF_SELF_MINTED_AUTH=yes PROOF_BIN=<freighter-proof binary> PLAIN_BIN=<previous freighter-proof-capable binary> proof-staging.sh
# cargo must find its toolchain: set RUSTUP_HOME/PATH as needed (the script points CARGO_HOME at its own client directory).
# Secrets are written to 0600 files and never printed. Any failed expectation makes the script exit non-zero.
set -u
umask 077
HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/lib.sh"
die() { echo "refusing/aborting: $*" >&2; exit 2; }
[ "${FREIGHTER_PROOF_SELF_MINTED_AUTH:-}" = yes ] || die "set FREIGHTER_PROOF_SELF_MINTED_AUTH=yes (self-minted auth, not the Cloudflare Access path)"
: "${PROOF_BIN:?}" "${PLAIN_BIN:?}"
UNIT=${FREIGHTER_UNIT:-webfold-freighter}; PROD_UNIT=${FREIGHTER_PROD_UNIT:-freighter-production}; CRED_UNIT=${FREIGHTER_CRED_UNIT:-freighter-credential}
S3_UNIT=${FREIGHTER_S3_UNIT:-}
STAGING_STATE=${FREIGHTER_STAGING_STATE:-/var/lib/webfold-freighter}; PROD_STATE=${FREIGHTER_PROD_STATE:-/var/lib/freighter-production}
PEPPER_S=${FREIGHTER_PEPPER_STAGING:-$CONF/pepper-staging}; PEPPER_P=${FREIGHTER_PEPPER_PRODUCTION:-$CONF/pepper-production}
TOK_S=${FREIGHTER_TOKEN_STAGING:-$CONF/self/tok-staging}; TOK_P=${FREIGHTER_TOKEN_PRODUCTION:-$CONF/self/tok-production}
BUCKET_S=${FREIGHTER_BUCKET_STAGING:-freighter-staging}; BUCKET_P=${FREIGHTER_BUCKET_PRODUCTION:-freighter-production}
CLIENT=${FREIGHTER_CLIENT_DIR:-/var/lib/freighter-proof-client}; VER=${FREIGHTER_PROOF_VERSION:-0.4.0}
CFG_S=$CONF/nix-staging.yaml; CFG_P=$CONF/production.yaml
PORT_S=3000; MET_S=3001; PORT_P=3100; MET_P=3101

# ---- guards: nothing is changed until every one passes ----
promoted "$CONF/PRODUCTION-PROMOTED" && die "$CONF/PRODUCTION-PROMOTED exists"
require_classified "$CFG_S" staging || exit 2
require_classified "$CFG_P" production || exit 2
[ -x "$PROOF_BIN" ] && [ -x "$PLAIN_BIN" ] || die "PROOF_BIN and PLAIN_BIN must be executable files"
for f in "$CONF/s3-staging.key" "$CONF/s3-production.key" "$PEPPER_S" "$PEPPER_P"; do [ -s "$f" ] || die "missing $f"; done
set -e   # past the guards a failed step stops the run

fail=0
ok()  { echo "PASS  $*"; }
bad() { echo "FAIL  $*"; fail=1; }
code() { curl -s -o /dev/null -w '%{http_code}' "$@" || true; }
rb() { p=$(systemctl show -p MainPID --value "$1"); echo "[$2] $1 active=$(systemctl is-active "$1" || true) pid=$p exe=$(readlink /proc/$p/exe) listeners=$(ss -ltnp | grep -E "pid=$p," | awk '{print $4}' | tr '\n' ' ')"; }
dropin() { d=/etc/systemd/system/$1.service.d; mkdir -p "$d"; printf '[Service]\nExecStart=\nExecStart=%s --private-registry --config %%d/config.yaml\n' "$2" > "$d/proof.conf"; }
up() { systemctl is-active --quiet "$1" || { bad "$1 is not active"; return 1; }; }

# ---- set up: proof package on the module unit, a production-configuration instance on the same package ----
systemctl stop "$UNIT" "$PROD_UNIT" 2>/dev/null || true
mkdir -p "$CONF/self"
need_mint=0; { [ -s "$TOK_S" ] && head -c 4 "$TOK_S" | grep -q '^fr1_'; } || need_mint=1
render_proof_cfg "$CFG_S" $PORT_S $MET_S "$STAGING_STATE" "$PEPPER_S" "$BUCKET_S" staging "$([ $need_mint = 1 ] && echo true || echo false)"
render_proof_cfg "$CFG_P" $PORT_P $MET_P "$PROD_STATE" "$PEPPER_P" "$BUCKET_P" production false
dropin "$UNIT" "$PROOF_BIN"; dropin "$PROD_UNIT" "$PROOF_BIN"
systemctl daemon-reload
systemctl restart "$CRED_UNIT"
systemctl start "$UNIT" "$PROD_UNIT"; sleep 5
up "$UNIT" && up "$PROD_UNIT"
rb "$UNIT" "proof package"; rb "$PROD_UNIT" "proof package, production-configuration instance"
[ "$(code http://127.0.0.1:$PORT_S/healthcheck)" = 200 ] && [ "$(code http://127.0.0.1:$PORT_P/healthcheck)" = 200 ] && ok "healthcheck 200 on both" || bad "healthcheck"
if [ $need_mint = 1 ]; then
  c=$(curl -s -o "$TOK_S" -w '%{http_code}' --data username=ci-staging http://127.0.0.1:$PORT_S/api/v1/crates/account); chmod 600 "$TOK_S"
  [ "$c" = 200 ] && head -c 4 "$TOK_S" | grep -q '^fr1_' && ok "minted a staging token (0600, not shown)" || bad "mint staging token (http $c)"
  render_proof_cfg "$CFG_S" $PORT_S $MET_S "$STAGING_STATE" "$PEPPER_S" "$BUCKET_S" staging false
  systemctl restart "$CRED_UNIT"; systemctl restart "$UNIT"; sleep 4
fi
[ "$(code --data username=x http://127.0.0.1:$PORT_S/api/v1/crates/account)" = 401 ] && ok "registration closed" || bad "registration still open"
[ -s "$TOK_P" ] && head -c 4 "$TOK_P" | grep -q '^fr1_' || die "no production-environment token at $TOK_P (mint it once against the production-configuration instance)"

# ---- cargo client in its own home ----
export CARGO_HOME=$CLIENT/cargo
mkdir -p "$CARGO_HOME" "$CLIENT/pub/src" "$CLIENT/consumer/src"
# The registry is defined in the client's own config (not by an environment variable): cargo then keeps the login token under the same name it looks it up by.
printf '[registry]\nglobal-credential-providers = ["cargo:token"]\n\n[registries.freighter-staging]\nindex = "sparse+http://127.0.0.1:%s/index/"\n' "$PORT_S" > "$CARGO_HOME/config.toml"
# Secrets never appear in a command line or a process environment: HTTP requests read a 0600 header file (`-H @file`), cargo reads its token from
# the file written by `cargo login` (token on stdin), and all of it is removed at the end.
HS=$CLIENT/.hdr-staging; HP=$CLIENT/.hdr-production
printf 'Authorization: %s\n' "$(cat "$TOK_S")" > "$HS"; printf 'Authorization: %s\n' "$(cat "$TOK_P")" > "$HP"; chmod 600 "$HS" "$HP"
login() { cat "$1" | cargo login --registry freighter-staging >/dev/null 2>&1; }
printf '[package]\nname = "synthetic-fixture-crate"\nversion = "%s"\nedition = "2021"\ndescription = "SYNTHETIC fixture crate for the staging proof"\nlicense = "MIT"\npublish = ["freighter-staging"]\n' "$VER" > "$CLIENT/pub/Cargo.toml"
printf 'pub fn answer() -> u32 { 42 }\n' > "$CLIENT/pub/src/lib.rs"
dl() { code -H @$HS "http://127.0.0.1:$PORT_S/downloads/synthetic-fixture-crate/$VER"; }
dlsize() { curl -s -o /dev/null -w '%{http_code} %{size_download}B' -H @$HS "http://127.0.0.1:$PORT_S/downloads/synthetic-fixture-crate/$VER" || true; }

cd "$CLIENT/pub"
out=$(login "$TOK_S"; cargo publish --registry freighter-staging --allow-dirty --no-verify 2>&1 || true)
echo "$out" | grep -q "Published synthetic-fixture-crate v$VER" && ok "publish $VER with the staging token" || bad "publish $VER: $(echo "$out" | tail -n 2 | cut -c1-120)"
sed -i "s/^version = .*/version = \"${VER%.*}.$(( ${VER##*.} + 1 ))\"/" Cargo.toml
out=$(login "$TOK_P"; cargo publish --registry freighter-staging --allow-dirty --no-verify 2>&1 || true)
echo "$out" | grep -q "got 401" && ! echo "$out" | grep -q Published && ok "publish with the production-environment token refused (401)" || bad "cross-environment publish was not refused"

cd "$CLIENT/consumer"
printf '[package]\nname = "consumer"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\nsynthetic-fixture-crate = { version = "=%s", registry = "freighter-staging" }\n' "$VER" > Cargo.toml
printf 'fn main(){ println!("{}", synthetic_fixture_crate::answer()); }\n' > src/main.rs
rm -rf Cargo.lock "$CARGO_HOME/registry"
out=$(login "$TOK_S"; cargo fetch 2>&1 || true)
echo "$out" | grep -q "Downloaded synthetic-fixture-crate v$VER" && ok "cargo fetch resolved and downloaded $VER" || bad "cargo fetch: $(echo "$out" | tail -n 2 | cut -c1-120)"
[ "$(dl)" = 200 ] && ok "direct download: $(dlsize)" || bad "direct download"

# ---- cross-environment denial ----
[ "$(code -H @$HS http://127.0.0.1:$PORT_P/index/config.json)" = 401 ] && ok "staging token on the production-configuration index: 401" || bad "staging token accepted by production"
[ "$(code -H @$HP http://127.0.0.1:$PORT_S/index/config.json)" = 401 ] && ok "production token on the staging index: 401" || bad "production token accepted by staging (index)"
[ "$(code -H @$HP http://127.0.0.1:$PORT_S/downloads/synthetic-fixture-crate/$VER)" = 401 ] && ok "production token on a staging download: 401" || bad "production token accepted by staging (download)"
[ "$(code http://127.0.0.1:$PORT_S/downloads/synthetic-fixture-crate/$VER)" = 401 ] && ok "no token: 401" || bad "no-token download not refused"

# ---- restart durability ----
a=$(systemctl show -p MainPID --value "$UNIT"); systemctl restart "$UNIT"; sleep 4; up "$UNIT"; rb "$UNIT" "after restart, was pid $a"
[ "$(dl)" = 200 ] && ok "download after registry restart: $(dlsize)" || bad "download after registry restart"
if [ -n "$S3_UNIT" ]; then
  a=$(systemctl show -p MainPID --value "$S3_UNIT"); systemctl restart "$S3_UNIT"; sleep 6; systemctl restart "$UNIT"; sleep 4; up "$UNIT"
  echo "s3 pid $a -> $(systemctl show -p MainPID --value "$S3_UNIT")"; rb "$UNIT" "after backend+registry restart"
  [ "$(dl)" = 200 ] && ok "download after backend+registry restart: $(dlsize)" || bad "download after backend+registry restart"
fi

# ---- rollback to the previous binary and forward again ----
dropin "$UNIT" "$PLAIN_BIN"; systemctl daemon-reload; systemctl restart "$UNIT"; sleep 4; up "$UNIT"; rb "$UNIT" "rolled back"
[ "$(dl)" = 200 ] && ok "download on the previous binary: $(dlsize)" || bad "download on the previous binary"
dropin "$UNIT" "$PROOF_BIN"; systemctl daemon-reload; systemctl restart "$UNIT"; sleep 4; up "$UNIT"; rb "$UNIT" "forward again"
[ "$(dl)" = 200 ] && ok "download after rolling forward: $(dlsize)" || bad "download after rolling forward"

rm -f "$HS" "$HP" "$CARGO_HOME/credentials.toml"
# ---- restore the module configuration (placeholder Cloudflare Access values) and drop the proof drop-ins ----
systemctl stop "$PROD_UNIT"
rm -rf "/etc/systemd/system/$UNIT.service.d" "/etc/systemd/system/$PROD_UNIT.service.d"
render_placeholder_cfg "$CFG_S" $PORT_S $MET_S "$STAGING_STATE" "$BUCKET_S" staging
render_placeholder_cfg "$CFG_P" $PORT_P $MET_P "$PROD_STATE" "$BUCKET_P" production
systemctl daemon-reload; systemctl restart "$CRED_UNIT"; systemctl restart "$UNIT"; sleep 4; up "$UNIT"
rb "$UNIT" "restored to the module package with placeholder Cloudflare Access config"
[ "$(classify_cfg "$CFG_S" staging)" = placeholder ] && [ "$(classify_cfg "$CFG_P" production)" = placeholder ] && ok "both configs classify as placeholder again" || bad "restore"
[ $fail -eq 0 ] && echo "PROOF PASSED (self-minted auth; not the Cloudflare Access path)" || echo "PROOF FAILED"
exit $fail
