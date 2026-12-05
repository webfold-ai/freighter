#!/bin/bash
# Push, pull and range-read one large layer through a registry's /v2 API with curl and report time, throughput, digest equality and the peak RSS of the server process.
# Works against any OCI registry that takes Basic credentials (Freighter with the OCI surface on, or an unmodified upstream summ), so two registries can be measured the same way on the same host.
# usage: oci-bench.sh <label> <base-url> <credential-file> <server-pid> <size-mib> <work-dir> [repo]
# The layer is a file of random bytes; if <work-dir>/layer.bin exists it is reused (so two registries get byte-identical content). Refuses with under 6 GiB free.
# The script ASSERTS its own protocol steps and exits non-zero with a FAIL line if one is wrong: upload session POST = 202 with a Location,
# monolithic PUT = 201, pull by digest = 200 with an equal digest, ranged read = 206 with equal bytes. A timing printed after a FAIL line is not a measurement.
# The 1 GiB layer.bin is deleted when the script ends (also on failure); set KEEP_LAYER=1 to keep it for a second registry measured on byte-identical content (the caller then deletes it).
# The credential file is read into a 0600 header file; no secret is put in a command line or an environment variable.
set -u
umask 077
LABEL=${1:?label}; URL=${2:?base url}; CRED=${3:?credential file}; PID=${4:?server pid}; MIB=${5:?size in MiB}; W=${6:?work dir}; REPO=${7:-bench/layer}
mkdir -p "$W"; chmod 700 "$W"
free=$(df -m "$W" | tail -1 | awk '{print $4}')
[ "$free" -ge 6144 ] || { echo "[$LABEL] FAIL large layer skipped: only $free MB free (need 6144)"; exit 1; }
HB=$W/.hdr-basic
printf 'Authorization: Basic %s\n' "$(printf 'ci:%s' "$(cat "$CRED")" | base64 -w0)" > "$HB"; chmod 600 "$HB"
cleanup() { rm -f "$HB" "$W/rss-stop" "$W/pull.hdr" "$W/range.hdr"; [ "${KEEP_LAYER:-0}" = 1 ] || rm -f "$W/layer.bin"; }
trap cleanup EXIT
FAILED=0
fail() { echo "[$LABEL] FAIL $*"; FAILED=1; }
rss() { awk '/VmRSS/{print $2}' /proc/"$PID"/status; }
mibs() { awk -v m="$1" -v s="$2" 'BEGIN{printf "%.1f", m/s}'; }
status_of() { head -1 "$1" | tr -d '\r' | awk '{print $2}'; }
[ -f "$W/layer.bin" ] || head -c $((MIB*1048576)) /dev/urandom > "$W/layer.bin"
DIG=sha256:$(sha256sum "$W/layer.bin" | cut -d' ' -f1)
echo "[$LABEL] layer $MIB MiB $DIG; server pid $PID idle RSS $(rss) KB; df $(df -m "$W" | tail -1 | awk '{print $4}') MB free; KEEP_LAYER=${KEEP_LAYER:-0}"
rm -f "$W/rss-stop" "$W/rss-max"
( m=0; while [ ! -f "$W/rss-stop" ]; do r=$(rss); [ -n "$r" ] && [ "$r" -gt "$m" ] && m=$r && echo $m > "$W/rss-max"; sleep 0.2; done ) &
SP=$!
post=$(curl -s -D - -o /dev/null -X POST -H @"$HB" "$URL/v2/$REPO/blobs/uploads/" | tr -d '\r')
pc=$(printf '%s\n' "$post" | head -1 | awk '{print $2}')
loc=$(printf '%s\n' "$post" | awk 'tolower($1)=="location:"{print $2}')
[ "$pc" = 202 ] || fail "upload session POST answered ${pc:-nothing}, expected 202"
[ -n "$loc" ] || fail "upload session POST returned no Location"
case $loc in http*) up=$loc ;; *) up=$URL$loc ;; esac
case $up in *\?*) sep='&' ;; *) sep='?' ;; esac
t0=$(date +%s.%N)
c=$(curl -s -o /dev/null -w '%{http_code}' -X PUT -H @"$HB" -H 'Content-Type: application/octet-stream' -T "$W/layer.bin" "${up}${sep}digest=$DIG")
t1=$(date +%s.%N); s=$(awk -v a="$t0" -v b="$t1" 'BEGIN{print b-a}')
echo "[$LABEL] push: http=$c ${s}s ($(mibs "$MIB" "$s") MiB/s)"
[ "$c" = 201 ] || fail "push answered $c, expected 201"
t0=$(date +%s.%N); got=sha256:$(curl -s -D "$W/pull.hdr" -H @"$HB" "$URL/v2/$REPO/blobs/$DIG" | sha256sum | cut -d' ' -f1); t1=$(date +%s.%N)
s=$(awk -v a="$t0" -v b="$t1" 'BEGIN{print b-a}')
pull=$(status_of "$W/pull.hdr")
echo "[$LABEL] pull by digest: http=${pull:-none} $([ "$got" = "$DIG" ] && echo equal || echo "NOT equal ($got)") ${s}s ($(mibs "$MIB" "$s") MiB/s)"
[ "$pull" = 200 ] || fail "pull answered ${pull:-nothing}, expected 200"
[ "$got" = "$DIG" ] || fail "pulled digest $got differs from pushed $DIG"
rng=$(curl -s -D "$W/range.hdr" -H @"$HB" -H 'Range: bytes=1048576-2097151' "$URL/v2/$REPO/blobs/$DIG" | sha256sum | cut -d' ' -f1)
src=$(dd if="$W/layer.bin" bs=1048576 skip=1 count=1 2>/dev/null | sha256sum | cut -d' ' -f1)
rc=$(status_of "$W/range.hdr")
echo "[$LABEL] range read 1 MiB at 1 MiB: http=${rc:-none} $([ "$rng" = "$src" ] && echo equal || echo NOT equal)"
[ "$rc" = 206 ] || fail "ranged read answered ${rc:-nothing}, expected 206"
[ "$rng" = "$src" ] || fail "ranged read bytes differ from the source"
touch "$W/rss-stop"; sleep 0.5; wait $SP 2>/dev/null
echo "[$LABEL] peak RSS of the server during push+pull+range: $(cat "$W/rss-max" 2>/dev/null) KB ($(( $(cat "$W/rss-max" 2>/dev/null || echo 0) / 1024 )) MiB)"
[ "$FAILED" = 0 ] && echo "[$LABEL] bench assertions: all passed" || echo "[$LABEL] bench assertions: FAILED"
exit "$FAILED"
