set -u
P=/home/ctown-admin/factory/p0-freighter
cd $P/freighter
export PATH=$HOME/.cargo/bin:$PATH CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=$P/target-p4 GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=url.git@github.com:.insteadOf GIT_CONFIG_VALUE_0=https://github.com/ CARGO_NET_GIT_FETCH_WITH_CLI=true CARGO_PROFILE_DEV_DEBUG=0
echo "df box: $(df -m /home | tail -1 | awk '{print $4}') MB free; start $(date -u +%T); head $(git rev-parse --short HEAD) (+ working tree)"
echo "== 1: freighter-oci-proxy unit tests (policy, hostile policy values, proxy config)"
timeout 3000 cargo +1.99.0 test -p freighter-oci-proxy --lib -j2 > $P/p4-t-proxy.log 2>&1
echo "rc=$?"; grep -E "^test |^test result|^error|panicked" $P/p4-t-proxy.log | cut -c1-200
echo "== 2: proxy cache and admission through the real router, oci ON (oci-test-engine)"
timeout 3000 cargo +1.99.0 test -p freighter-server --features oci-test-engine --test oci_proxy -j2 -- --nocapture --test-threads=1 > $P/p4-t-oci-proxy.log 2>&1
echo "rc=$?"; grep -E "^\[oci=on|^test |^test result|^error|panicked|assert" -A1 $P/p4-t-oci-proxy.log | cut -c1-300 | head -80
echo "== 3: every freighter-server test with oci ON (oci, oci_sync, oci_blob_seam absent here, oci_proxy, startup)"
timeout 3000 cargo +1.99.0 test -p freighter-server --features oci-test-engine -j2 --no-fail-fast > $P/p4-t-server-on.log 2>&1
echo "rc=$?: $(grep -E '^test result' $P/p4-t-server-on.log | awk '{p+=$4; f+=$6; i+=$8} END {print "passed="p" failed="f" ignored="i}')"
grep -E "FAILED|panicked" $P/p4-t-server-on.log | head -5 | cut -c1-200
echo "== 4: freighter-server tests with the feature OFF, and the sync crate"
timeout 3000 cargo +1.99.0 test -p freighter-server -j2 --no-fail-fast > $P/p4-t-server-off.log 2>&1
echo "rc=$?: OFF $(grep -E '^test result' $P/p4-t-server-off.log | awk '{p+=$4; f+=$6; i+=$8} END {print "passed="p" failed="f" ignored="i}')"
timeout 3000 cargo +1.99.0 test -p freighter-oci-sync --lib -j2 > $P/p4-t-sync.log 2>&1
echo "sync lib rc=$?: $(grep -E '^test result' $P/p4-t-sync.log | head -1)"
echo "done $(date -u +%T) df: $(df -m /home | tail -1 | awk '{print $4}') MB free"
