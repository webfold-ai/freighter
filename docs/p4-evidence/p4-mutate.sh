set -u
P=/home/ctown-admin/factory/p0-freighter
cd $P/freighter
export PATH=$HOME/.cargo/bin:$PATH CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=$P/target-p4 GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=url.git@github.com:.insteadOf GIT_CONFIG_VALUE_0=https://github.com/ CARGO_NET_GIT_FETCH_WITH_CLI=true CARGO_PROFILE_DEV_DEBUG=0
test -z "$(git status --porcelain --untracked-files=no)" || { echo "refusing: the working tree is not clean (restore points are commits)"; exit 2; }
PX=crates/freighter-oci-proxy/src/lib.rs
T_UNIT="cargo +1.99.0 test -p freighter-oci-proxy --lib -j2"
T_IT="cargo +1.99.0 test -p freighter-server --features oci-test-engine --test oci_proxy -j2 -- --test-threads=1"
fails=0; n=0
echo "baseline (unmutated) must be GREEN:"
for t in "$T_UNIT" "$T_IT"; do $t > $P/p4-mut-base.log 2>&1 && echo "  green: $t" || { echo "  RED at baseline: $t"; fails=$((fails+1)); }; done
mutant() { # name file perl-expression test-command
  name=$1; file=$2; expr=$3; tcmd=$4; n=$((n+1))
  perl -0pi -e "$expr" "$file"
  if git diff --quiet -- "$file"; then echo "MUTANT $name: DID NOT APPLY -> the selftest FAILS"; fails=$((fails+1)); return; fi
  rc=0; timeout 900 bash -c "$tcmd" > $P/p4-mut-$name.log 2>&1 || rc=$?
  git checkout -q -- "$file"
  if [ "$rc" -ne 0 ]; then echo "MUTANT $name: RED as required (rc=$rc; $(grep -E '^test .* FAILED' $P/p4-mut-$name.log | head -3 | sed 's/^test //; s/ \.\.\. FAILED//' | tr '\n' ',' ))"; else echo "MUTANT $name: GREEN -> the tests do NOT catch it"; fails=$((fails+1)); fi
}
mutant admit-repo-off "$PX" 's~(    fn admit_repo\(&self, name: &str\) -> OpsResult<\(\)> \{\n)~$1        return Ok(());\n~' "$T_IT"
mutant admit-manifest-off "$PX" 's~(    fn admit_manifest\(&self, name: &str, digest: &Digest\) -> OpsResult<\(\)> \{\n)~$1        return Ok(());\n~' "$T_IT"
mutant proxy-namespace-writable "$PX" 's~(    fn read_only\(&self, name: &str\) -> OpsResult<\(\)> \{\n)~$1        return Ok(());\n~' "$T_IT"
mutant mount-from-a-denied-repository-allowed "$PX" 's~            self\.admit_repo\(source\)\?;\n~~' "$T_IT"
mutant single-flight-off "$PX" 's~let _held = flight\.lock\(\)\.await;~let _held = ();~g' "$T_IT"
mutant below-pattern-too-loose "$PX" "s~rest\.starts_with\('/'\) && rest\.len\(\) > 1~true~" "$T_UNIT"
mutant default-becomes-allow "$PX" 's~    /// Pulls no rule allows are denied\.\n    #\[default\]\n    Deny,\n    /// Pulls no rule allows are allowed\.\n    Allow,~    Deny,\n    #[default]\n    Allow,~' "$T_UNIT"
mutant overlapping-prefixes-allowed "$PX" 's~if a == b \|\| a\.starts_with\(&format!\("\{b\}/"\)\) \|\| b\.starts_with\(&format!\("\{a\}/"\)\) \{~if false {~' "$T_UNIT"
mutant digest-pin-ignored "$PX" 's~r\.digests\.is_empty\(\) \|\| r\.digests\.iter\(\)\.any\(\|d\| d == digest\)~true~' "$T_UNIT"
echo "mutants: $n, selftest failures: $fails"
git status --short | head -5
echo "done $(date -u +%T) df: $(df -m /home | tail -1 | awk '{print $4}') MB free"
