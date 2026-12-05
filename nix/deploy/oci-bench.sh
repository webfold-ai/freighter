#!/bin/bash
# Push, pull and range-read one large layer through a registry's /v2 API with curl and report time, throughput, digest equality and the peak RSS of the server process.
# Works against any OCI registry that takes Basic credentials (Freighter with the OCI surface on, or an unmodified upstream summ), so two registries can be measured the same way on the same host.
# usage: oci-bench.sh <label> <base-url> <credential-file> <server-pid> <size-mib> <work-dir> [repo]
# The layer is a file of random bytes; if <work-dir>/layer.bin exists it is reused (so two registries get byte-identical content). Refuses with under 6 GiB free.
# The credential file is read into a 0600 header file; no secret is put in a command line or an environment variable.
set -u
umask 077
LABEL=${1:?label}; URL=${2:?base url}; CRED=${3:?credential file}; PID=${4:?server pid}; MIB=${5:?size in MiB}; W=${6:?work dir}; REPO=${7:-bench/layer}
mkdir -p "$W"; chmod 700 "$W"
free=$(df -m "$W" | tail -1 | awk '{print $4}')
[ "$free" -ge 6144 ] || { echo "[$LABEL] FAIL large layer skipped: only $free MB free (need 6144)"; exit 1; }
HB=$W/.hdr-basic
printf 'Authorization: Basic %s\n' "$(printf 'ci:%s' "$(cat "$CRED")" | base64 -w0)" > "$HB"; chmod 600 "$HB"
trap 'rm -f "$HB" "$W/rss-stop"' EXIT
rss() { awk '/VmRSS/{print $2}' /proc/"$PID"/status; }
mibs() { awk -v m="$1" -v s="$2" 'BEGIN{printf "%.1f", m/s}'; }
[ -f "$W/layer.bin" ] || head -c $((MIB*1048576)) /dev/urandom > "$W/layer.bin"
DIG=sha256:$(sha256sum "$W/layer.bin" | cut -d' ' -f1)
echo "[$LABEL] layer $MIB MiB $DIG; server pid $PID idle RSS $(rss) KB; df $(df -m "$W" | tail -1 | awk '{print $4}') MB free"
rm -f "$W/rss-stop" "$W/rss-max"
( m=0; while [ ! -f "$W/rss-stop" ]; do r=$(rss); [ -n "$r" ] && [ "$r" -gt "$m" ] && m=$r && echo $m > "$W/rss-max"; sleep 0.2; done ) &
SP=$!
loc=$(curl -s -D - -o /dev/null -X POST -H @"$HB" "$URL/v2/$REPO/blobs/uploads/" | tr -d '\r' | awk 'tolower($1)=="location:"{print $2}')
case $loc in http*) up=$loc ;; *) up=$URL$loc ;; esac
case $up in *\?*) sep='&' ;; *) sep='?' ;; esac
t0=$(date +%s.%N)
c=$(curl -s -o /dev/null -w '%{http_code}' -X PUT -H @"$HB" -H 'Content-Type: application/octet-stream' -T "$W/layer.bin" "${up}${sep}digest=$DIG")
t1=$(date +%s.%N); s=$(awk -v a="$t0" -v b="$t1" 'BEGIN{print b-a}')
echo "[$LABEL] push: http=$c ${s}s ($(mibs "$MIB" "$s") MiB/s)"
t0=$(date +%s.%N); got=sha256:$(curl -s -H @"$HB" "$URL/v2/$REPO/blobs/$DIG" | sha256sum | cut -d' ' -f1); t1=$(date +%s.%N)
s=$(awk -v a="$t0" -v b="$t1" 'BEGIN{print b-a}')
echo "[$LABEL] pull by digest: $([ "$got" = "$DIG" ] && echo equal || echo "NOT equal ($got)") ${s}s ($(mibs "$MIB" "$s") MiB/s)"
rng=$(curl -s -H @"$HB" -H 'Range: bytes=1048576-2097151' "$URL/v2/$REPO/blobs/$DIG" | sha256sum | cut -d' ' -f1)
src=$(dd if="$W/layer.bin" bs=1048576 skip=1 count=1 2>/dev/null | sha256sum | cut -d' ' -f1)
echo "[$LABEL] range read 1 MiB at 1 MiB: $([ "$rng" = "$src" ] && echo equal || echo NOT equal)"
touch "$W/rss-stop"; sleep 0.5; wait $SP 2>/dev/null
echo "[$LABEL] peak RSS of the server during push+pull+range: $(cat "$W/rss-max" 2>/dev/null) KB ($(( $(cat "$W/rss-max" 2>/dev/null || echo 0) / 1024 )) MiB)"
exit 0
