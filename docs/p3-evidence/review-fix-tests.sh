set -u
P=/home/ctown-admin/factory/p0-freighter
cd $P/freighter
export PATH=$HOME/.cargo/bin:$PATH CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=$P/target-p4 GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=url.git@github.com:.insteadOf GIT_CONFIG_VALUE_0=https://github.com/ CARGO_NET_GIT_FETCH_WITH_CLI=true CARGO_PROFILE_DEV_DEBUG=0
echo "df box: $(df -m /home | tail -1 | awk '{print $4}') MB free; start $(date -u +%T); branch $(git branch --show-current) (merge of origin/main $(git rev-parse --short origin/main) staged)"
run() { # label cmd...
  l=$1; shift; "$@" > $P/final-t-$l.log 2>&1; rc=$?
  echo "$l rc=$rc: $(grep -E '^test result' $P/final-t-$l.log | awk '{p+=$4; f+=$6; i+=$8} END {print "passed="p" failed="f" ignored="i}')"
  grep -E "FAILED|panicked|^error" $P/final-t-$l.log | head -5 | cut -c1-220
}
run dist cargo +1.99.0 test -p freighter-oci-ocync-distribution --lib -j2
run engine cargo +1.99.0 test -p freighter-oci-ocync-sync --lib -j2
run synclib cargo +1.99.0 test -p freighter-oci-sync --lib -j2
run server-on cargo +1.99.0 test -p freighter-server --features oci-test-engine -j2 --no-fail-fast
run server-off cargo +1.99.0 test -p freighter-server -j2 --no-fail-fast
run storage cargo +1.99.0 test -p freighter-oci-summ-storage -j2
run cli cargo +1.99.0 test --release -p freighter --no-default-features --features filesystem-index-backend,filesystem-auth-backend,oci --test cli_sync -j2
grep -E "^test .*(oci_sync|manifest|descriptor|lax|pin_the|blob_failure|endless)" $P/final-t-server-on.log | cut -c1-200 | head -20
echo "lock changes: $(git diff --stat -- Cargo.lock | tail -1)"
echo "done $(date -u +%T) df: $(df -m /home | tail -1 | awk '{print $4}') MB free"
