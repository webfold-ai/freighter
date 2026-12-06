set -u
P=/home/ctown-admin/factory/p0-freighter
cd $P/freighter
export PATH=$HOME/.cargo/bin:$PATH CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=$P/target-p3 GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=url.git@github.com:.insteadOf GIT_CONFIG_VALUE_0=https://github.com/ CARGO_NET_GIT_FETCH_WITH_CLI=true CARGO_PROFILE_DEV_DEBUG=0
test -z "$(git status --porcelain --untracked-files=no)" || { echo "refusing: the working tree is not clean (restore points are commits)"; exit 2; }
SYNC=crates/freighter-oci-sync/src/lib.rs
WIRE=crates/freighter-oci-ocync-distribution/src/wire.rs
T_SYNC="cargo +1.99.0 test -p freighter-oci-sync --lib -j2"
T_WIRE="cargo +1.99.0 test -p freighter-oci-ocync-distribution --lib wire -j2"
T_IT="cargo +1.99.0 test -p freighter-server --features oci-test-engine --test oci_sync -j2 -- --test-threads=1"
fails=0; n=0
echo "baseline (unmutated) must be GREEN:"
for t in "$T_SYNC" "$T_WIRE" "$T_IT"; do $t > $P/mut-base.log 2>&1 && echo "  green: $t" || { echo "  RED at baseline: $t"; fails=$((fails+1)); }; done
mutant() { # name file perl-expression test-command
  name=$1; file=$2; expr=$3; tcmd=$4; n=$((n+1))
  perl -0pi -e "$expr" "$file"
  if git diff --quiet -- "$file"; then echo "MUTANT $name: DID NOT APPLY -> the selftest FAILS"; fails=$((fails+1)); return; fi
  rc=0; timeout 900 bash -c "$tcmd" > $P/mut-$name.log 2>&1 || rc=$?
  pkill -f "deps/oci_sync-" 2>/dev/null || true
  git checkout -q -- "$file"
  if [ "$rc" -ne 0 ]; then echo "MUTANT $name: RED as required (rc=$rc; $(grep -E '^test .* FAILED' $P/mut-$name.log | head -3 | sed 's/^test //; s/ \.\.\. FAILED//' | tr '\n' ',' ))"; else echo "MUTANT $name: GREEN -> the tests do NOT catch it"; fails=$((fails+1)); fi
}
mutant wire-digest-off "$WIRE" 's/(pub\(crate\) fn digest\(digest: &Digest\) -> Result<\(\), Error> \{\n)/$1    return Ok(());\n/' "$T_WIRE && $T_IT hostile_digests"
mutant wire-reference-off "$WIRE" 's/(pub\(crate\) fn reference\(reference: &str\) -> Result<\(\), Error> \{\n)/$1    return Ok(());\n/' "$T_WIRE"
mutant wire-sha256-only-off "$WIRE" 's/digest\.algorithm\(\) == "sha256"/digest.algorithm().len() > 0/' "$T_WIRE"
mutant repo-name-check-off "$SYNC" 's/(pub fn check_repo_name\(name: &str\) -> Result<\(\), ConfigError> \{\n)/$1    return Ok(());\n/' "$T_SYNC"
mutant digest-check-weak "$SYNC" 's/(pub fn check_digest\(digest: &str\) -> Result<Digest, ConfigError> \{\n)/$1    return digest.parse::<Digest>().map_err(|e| ConfigError(e.to_string()));\n/' "$T_SYNC"
mutant credential-mode-off "$SYNC" 's/if meta\.mode\(\) & 0o077 != 0 \{/if false {/' "$T_SYNC"
mutant credential-symlink-off "$SYNC" 's/if !meta\.file_type\(\)\.is_file\(\) \{/if false {/' "$T_SYNC"
mutant https-rule-off "$SYNC" 's/"http" if loopback => \{\}/"http" => {}/' "$T_SYNC"
mutant pin-check-off "$SYNC" 's/let ok = matches!\(destination\.manifest_head\(&repo, tag\.as_str\(\)\)\.await, Ok\(Some\(d\)\) if d == digest\);/let ok = true; let _ = (\&destination, \&repo, \&digest);/' "$T_IT a_tampered_blob"
mutant source-tag-filter-off "$SYNC" 's/partition\(\|t\| Tag::new\(t\.as_str\(\)\)\.is_ok\(\)\)/partition(|_t| true)/' "$T_IT hostile_tag"
mutant destination-credential-wrong "$SYNC" 's/STANDARD\.encode\(format!\("\{user\}:\{password\}"\)\)/STANDARD.encode(format!("{user}:x"))/' "$T_IT a_pinned_image"
mutant time-limit-off "$SYNC" 's/\(\) = tokio::time::sleep\(timeout\) => \{/() = std::future::pending::<()>() => {/' "timeout 150 $T_IT the_time_limit"
echo "mutants: $n, selftest failures: $fails"
git status --short | head -5
echo "done $(date -u +%T) df: $(df -m /home | tail -1 | awk '{print $4}') MB free"
