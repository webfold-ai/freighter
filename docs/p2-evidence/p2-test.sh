set -u
P=/home/ctown-admin/factory/p0-freighter
export PATH=$HOME/.cargo/bin:$PATH CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=$P/target-p2 GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=url.git@github.com:.insteadOf GIT_CONFIG_VALUE_0=https://github.com/ CARGO_NET_GIT_FETCH_WITH_CLI=true CARGO_PROFILE_DEV_DEBUG=0
echo "df box: $(df -m /home | tail -1 | awk '{print $4}') MB free; start $(date -u +%T)"
suite() { # label dir
  cd $2
  echo "=== $1 ($(git rev-parse --short HEAD), tree $(git status --porcelain --untracked-files=no | wc -l) modified tracked files)"
  for spec in "freighter-oci-summ-storage|" "freighter-oci-summ-server-handlers|--features redb" "freighter-server|--features oci-test-engine"; do
    pkg=${spec%%|*}; feat=${spec#*|}
    timeout 3000 cargo +1.99.0 test -p $pkg $feat -j2 --no-fail-fast > $P/p2-t-$1-$pkg.log 2>&1
    echo "  $pkg $feat rc=$? : $(grep -E '^test result' $P/p2-t-$1-$pkg.log | awk '{p+=$4; f+=$6; i+=$8} END {print "passed="p" failed="f" ignored="i}')"
  done
}
cd $P/freighter
git worktree remove --force $P/base-wt 2>/dev/null
git worktree add -q --detach $P/base-wt origin/main
suite BASE $P/base-wt
suite P2 $P/freighter
echo "== the new tests by name (P2)"
grep -h -E "^test .*(backend|blob_seam|trait|every_blob)" $P/p2-t-P2-freighter-oci-summ-storage.log $P/p2-t-P2-freighter-server.log | cut -c1-200
grep -h -E "FAILED|panicked|^error" $P/p2-t-P2-*.log | head -20 | cut -c1-200
cd $P/freighter; git worktree remove --force $P/base-wt
echo "done $(date -u +%T) df: $(df -m /home | tail -1 | awk '{print $4}') MB free"
