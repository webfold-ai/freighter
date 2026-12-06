set -u
P=/home/ctown-admin/factory/p0-freighter
cd $P/freighter
free() { df -m /home | tail -1 | awk '{print $4}'; }
stop_low() { [ "$(free)" -ge 6000 ] || { echo "STOP: box free is $(free) MB, below the 6000 MB floor"; exit 2; }; }
echo "df box: $(free) MB free"; stop_low
test -z "$(git status --porcelain --untracked-files=no)" || { echo "dirty tree"; exit 2; }
echo "branch $(git branch --show-current) head $(git rev-parse --short HEAD)"
D=crates/freighter-oci-ocync-distribution/src
# ---- apply the rows
perl -0pi -e 'BEGIN{ local $/; open(F,"<","'$P'/rows-tags.rs") or die; $r=<F>; close F } s~\n\}\n\z~$r\n}\n~' $D/tags.rs
perl -0pi -e 'BEGIN{ local $/; open(F,"<","'$P'/rows-hops.rs") or die; $r=<F>; close F } s~\n\}\n\z~$r\n}\n~' $D/client.rs
perl -0pi -e 'BEGIN{ local $/; open(F,"<","'$P'/rows-const.rs") or die; $r=<F>; close F } s~(    /// A body past the limit is refused from its declared length)~$r$1~' $D/json.rs
cp $P/blob_sizes.rs crates/freighter-oci-ocync-sync/tests/blob_sizes.rs
for f in $D/tags.rs $D/client.rs $D/json.rs; do git diff --quiet -- $f && { echo "ROWS DID NOT APPLY to $f"; exit 2; }; done
git diff --stat | tail -4
export PATH=$HOME/.cargo/bin:$PATH CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=$P/target-rows GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=url.git@github.com:.insteadOf GIT_CONFIG_VALUE_0=https://github.com/ CARGO_NET_GIT_FETCH_WITH_CLI=true CARGO_PROFILE_DEV_DEBUG=0
T_DIST="cargo +1.99.0 test -p freighter-oci-ocync-distribution --lib -j2"
T_SYNC="cargo +1.99.0 test -p freighter-oci-ocync-sync --test blob_sizes -j2"
echo "=== baseline: the new rows on the unmutated tree (must be green)"
timeout 2400 $T_DIST -- read_caps tag_page redirect_chain --nocapture --test-threads=1 > $P/rows-base-dist.log 2>&1; echo "distribution rc=$?"
grep -a -E "^test |tag page, endless|test result|^error" $P/rows-base-dist.log | cut -c1-220
stop_low
timeout 2400 $T_SYNC -- --nocapture --test-threads=1 > $P/rows-base-sync.log 2>&1; echo "sync blob_sizes rc=$?"
grep -a -E "^test |^\[(direct|staging)|test result|^error" $P/rows-base-sync.log | cut -c1-260
echo "=== the lib suite as a whole on the tree with the rows"
stop_low
timeout 2400 $T_DIST > $P/rows-lib-all.log 2>&1; echo "distribution lib rc=$?: $(grep -a -E '^test result' $P/rows-lib-all.log)"
# ---- restore point: the rows are committed locally so a mutant is undone with git checkout
git add $D/tags.rs $D/client.rs $D/json.rs crates/freighter-oci-ocync-sync/tests/blob_sizes.rs
printf 'wip(oci): five survivor rows of the #13 review (local restore point for the mutation run)\n\nCo-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>\n' > $P/msg-rows.txt
git commit -q -F $P/msg-rows.txt; rm -f $P/msg-rows.txt
echo "restore point $(git rev-parse --short HEAD)"
fails=0; n=0
mutant() { # name file perl-expression test-command
  name=$1; file=$2; expr=$3; tcmd=$4; n=$((n+1))
  stop_low
  perl -0pi -e "$expr" "$file"
  if git diff --quiet -- "$file"; then echo "MUTANT $name: DID NOT APPLY -> the selftest FAILS"; fails=$((fails+1)); return; fi
  rc=0; timeout 1500 bash -c "$tcmd" > $P/rows-mut-$name.log 2>&1 || rc=$?
  git checkout -q -- "$file"
  if [ "$rc" -ne 0 ]; then echo "MUTANT $name: RED as required (rc=$rc; $(grep -a -E '^test .* FAILED' $P/rows-mut-$name.log | head -3 | sed 's/^test //; s/ \.\.\. FAILED//' | tr '\n' ',' ))"; else echo "MUTANT $name: GREEN -> the tests do NOT catch it"; fails=$((fails+1)); fi
}
echo "=== mutation run"
CAPS="$T_DIST -- read_caps"
mutant tag-page-uncapped $D/tags.rs 's~crate::json::answer\(resp, crate::json::MAX_TAG_PAGE\)~crate::json::answer(resp, usize::MAX)~' "$T_DIST -- tag_page"
mutant tag-cap-raised-to-64MiB $D/json.rs 's~MAX_TAG_PAGE: usize = 16 \* 1024 \* 1024;~MAX_TAG_PAGE: usize = 64 * 1024 * 1024;~' "$CAPS"
mutant tag-cap-lowered-to-1MiB $D/json.rs 's~MAX_TAG_PAGE: usize = 16 \* 1024 \* 1024;~MAX_TAG_PAGE: usize = 1024 * 1024;~' "$CAPS"
mutant manifest-cap-raised-to-64MiB $D/json.rs 's~MAX_MANIFEST: usize = 4 \* 1024 \* 1024;~MAX_MANIFEST: usize = 64 * 1024 * 1024;~' "$CAPS"
mutant manifest-cap-lowered-to-1MiB $D/json.rs 's~MAX_MANIFEST: usize = 4 \* 1024 \* 1024;~MAX_MANIFEST: usize = 1024 * 1024;~' "$CAPS"
mutant redirect-hop-limit-off $D/client.rs 's~attempt\.previous\(\)\.len\(\) >= 10~false~' "$T_DIST -- redirect_chain"
mutant redirect-hop-limit-raised $D/client.rs 's~attempt\.previous\(\)\.len\(\) >= 10~attempt.previous().len() >= 100~' "$T_DIST -- redirect_chain"
mutant redirect-hop-limit-lowered $D/client.rs 's~attempt\.previous\(\)\.len\(\) >= 10~attempt.previous().len() >= 9~' "$T_DIST -- redirect_chain"
EN=crates/freighter-oci-ocync-sync/src/engine.rs
mutant direct-overlong-check-off $EN 's~(let seen = seen \+ chunk\.len\(\) as u64;\s+)if seen > size \{~${1}if false {~' "$T_SYNC"
mutant staging-overlong-check-off $EN 's~(seen \+= chunk\.len\(\) as u64;\s+)if seen > size \{~${1}if false {~' "$T_SYNC"
mutant staging-short-check-off $EN 's~if seen != size \{~if false {~' "$T_SYNC"
echo "mutants: $n, selftest failures: $fails"
git status --short | head -5
echo "df box: $(free) MB free; done $(date -u +%T)"
