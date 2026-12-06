set -u
P=/home/ctown-admin/factory/p0-freighter
cd $P/freighter
export PATH=$HOME/.cargo/bin:$PATH CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=$P/target-p4 GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=url.git@github.com:.insteadOf GIT_CONFIG_VALUE_0=https://github.com/ CARGO_NET_GIT_FETCH_WITH_CLI=true CARGO_PROFILE_DEV_DEBUG=0
test -z "$(git status --porcelain --untracked-files=no)" || { echo "refusing: the working tree is not clean (restore points are commits)"; exit 2; }
DJ=crates/freighter-oci-ocync-distribution/src/json.rs
DC=crates/freighter-oci-ocync-distribution/src/client.rs
DT=crates/freighter-oci-ocync-distribution/src/auth/token_exchange.rs
EN=crates/freighter-oci-ocync-sync/src/engine.rs
SY=crates/freighter-oci-sync/src/lib.rs
T_DIST_REDIRECT="cargo +1.99.0 test -p freighter-oci-ocync-distribution --lib -j2 redirect"
T_DIST_PORT="cargo +1.99.0 test -p freighter-oci-ocync-distribution --lib -j2 port_binding"
T_DIST_WIRE="cargo +1.99.0 test -p freighter-oci-ocync-distribution --lib -j2 wire"
T_IT="cargo +1.99.0 test -p freighter-server --features oci-test-engine --test oci_sync -j2 -- --test-threads=1"
fails=0; n=0
echo "baseline (unmutated) must be GREEN:"
for t in "$T_DIST_REDIRECT" "$T_DIST_PORT" "$T_IT"; do $t > $P/fix-mut-base.log 2>&1 && echo "  green: $t" || { echo "  RED at baseline: $t"; fails=$((fails+1)); }; done
mutant() { # name file perl-expression test-command
  name=$1; file=$2; expr=$3; tcmd=$4; n=$((n+1))
  perl -0pi -e "$expr" "$file"
  if git diff --quiet -- "$file"; then echo "MUTANT $name: DID NOT APPLY -> the selftest FAILS"; fails=$((fails+1)); return; fi
  rc=0; timeout 900 bash -c "$tcmd" > $P/fix-mut-$name.log 2>&1 || rc=$?
  git checkout -q -- "$file"
  if [ "$rc" -ne 0 ]; then echo "MUTANT $name: RED as required (rc=$rc; $(grep -a -E '^test .* FAILED' $P/fix-mut-$name.log | head -3 | sed 's/^test //; s/ \.\.\. FAILED//' | tr '\n' ',' ))"; else echo "MUTANT $name: GREEN -> the tests do NOT catch it"; fails=$((fails+1)); fi
}
mutant manifest-cap-off "$DJ" 's~pub\(crate\) const MAX_MANIFEST: usize = 4 \* 1024 \* 1024;~pub(crate) const MAX_MANIFEST: usize = usize::MAX;~' "$T_IT a_manifest_over_the_cap"
mutant descriptor-size-not-enforced "$EN" 's~if seen > size \{~if false {~g; s~if seen != size \{~if false {~g; s~None => Some\(\(Err\(size_error\(&digest, size, seen\)\), \(inner, seen, true\)\)\),~None => None,~g' "$T_IT a_blob_that_does_not_carry"
mutant redirect-denylist-off "$DC" 's~if !registry_is_non_public && attempt~if false \&\& attempt~' "$T_DIST_REDIRECT"
mutant realm-port-binding-off "$DT" 's~realm\.port_or_known_default\(\) != registry_base\.port_or_known_default\(\)~false~' "$T_DIST_PORT"
mutant pin-accepts-any-destination-digest "$SY" 's~Ok\(Some\(d\)\) if d == digest\)~Ok(Some(_)))~' "$T_IT a_pin_the_destination"
mutant engine-ignores-a-blob-failure "$EN" 's~            BlobResult::Failed\(err\) => \{\n                cancel\.trigger\(\);\n                if outcome\.error\.is_none\(\) \{~            BlobResult::Failed(err) => {\n                cancel.trigger();\n                if false {~' "$T_IT after_a_blob_failure"
mutant wire-digest-guard-off crates/freighter-oci-ocync-distribution/src/wire.rs 's~(pub\(crate\) fn digest\(digest: &Digest\) -> Result<\(\), Error> \{\n)~$1    return Ok(());\n~' "$T_DIST_WIRE"
echo "mutants: $n, selftest failures: $fails"
git status --short | head -5
echo "done $(date -u +%T) df: $(df -m /home | tail -1 | awk '{print $4}') MB free"
