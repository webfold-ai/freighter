# Helpers shared by proof-staging.sh and test-guard.sh. Source this file; do not execute it.
# Defaults are generic; every host-specific value is an environment variable.
HERE_LIB=$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" && pwd)
CONF=${FREIGHTER_CONF_DIR:-/etc/freighter}

# classify_cfg <file> <staging|production>  -> placeholder | proof | absent | refuse:<reason>
classify_cfg() {
  if [ ! -e "$1" ] && [ ! -L "$1" ]; then echo absent; return 0; fi
  if [ -L "$1" ] || [ ! -f "$1" ]; then echo "refuse:not a regular file"; return 0; fi
  awk -v env="$2" -f "$HERE_LIB/classify-cfg.awk" "$1"
}

# require_classified <file> <env>: succeed only for absent/placeholder/proof; otherwise say why and fail (never overwrite).
require_classified() {
  c=$(classify_cfg "$1" "$2")
  case $c in
    absent|placeholder|proof) return 0 ;;
    *) echo "refusing: $1 is not positively classified as placeholder or proof ($c)" >&2; return 1 ;;
  esac
}

# promoted <marker>: true if the production-promoted marker exists as a file OR a (possibly dangling) symlink.
promoted() { [ -e "$1" ] || [ -L "$1" ]; }

# render_placeholder_cfg <file> <port> <metrics> <statedir> <bucket> <env>
# The Cloudflare Access configuration with PLACEHOLDER values; the owner-held real values are never written by these scripts.
render_placeholder_cfg() {
  (
    umask 077
    {
      cat <<Y
service:
  address: "127.0.0.1:$2"
  metrics_address: "127.0.0.1:$3"
  download_endpoint: "http://127.0.0.1:$2/downloads/{crate}/{version}"
  api_endpoint: "http://127.0.0.1:$2"
  auth_required: true
  allow_registration: false
index_path: $4/index
# PLACEHOLDERS: the real Cloudflare Access team URL, audience tag and publisher service-token id are owner-held
auth_team_base_url: "https://placeholder-$6.cloudflareaccess.com"
auth_audience: "placeholder-audience-$6-not-a-real-tag"
auth_publish_access_ids: ["placeholder-$6-publisher.access"]
store:
  name: "$5"
  endpoint_url: "${FREIGHTER_S3_ENDPOINT:-http://127.0.0.1:18080/s3/}"
  region: "auto"
Y
      printf '  access_key_id: "%s"\n  access_key_secret: "%s"\n' "$(cat "$CONF/s3-$6.key")" "$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')"
    } > "$1"
    chmod 600 "$1"
  )
}

# render_proof_cfg <file> <port> <metrics> <statedir> <pepperfile> <bucket> <env> <registration true|false>
# Self-minted filesystem-auth configuration (marker comment on the first line is what classify_cfg looks for).
render_proof_cfg() {
  (
    umask 077
    # optional extra lines under `service:` (for example the OCI surface), per environment: FREIGHTER_SERVICE_EXTRA_STAGING / _PRODUCTION
    case $7 in
      staging) EXTRA=${FREIGHTER_SERVICE_EXTRA_STAGING:-} ;;
      production) EXTRA=${FREIGHTER_SERVICE_EXTRA_PRODUCTION:-} ;;
      *) EXTRA= ;;
    esac
    {
      cat <<Y
# SELF-MINTED AUTH PROOF config (filesystem-auth-backend), not the Cloudflare Access production config
service:
  address: "127.0.0.1:$2"
  metrics_address: "127.0.0.1:$3"
  download_endpoint: "http://127.0.0.1:$2/downloads/{crate}/{version}"
  api_endpoint: "http://127.0.0.1:$2"
  auth_required: true
  allow_registration: $8
$EXTRA
index_path: $4/index
auth_path: $4/auth
Y
      printf 'auth_tokens_pepper: "%s"\n' "$(cat "$5")"
      printf 'store:\n  name: "%s"\n  endpoint_url: "%s"\n  region: "auto"\n  access_key_id: "%s"\n  access_key_secret: "%s"\n' \
        "$6" "${FREIGHTER_S3_ENDPOINT:-http://127.0.0.1:18080/s3/}" "$(cat "$CONF/s3-$7.key")" "$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')"
    } > "$1"
    chmod 600 "$1"
  )
}
