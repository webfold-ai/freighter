set -u
P=/home/ctown-admin/factory/p0-freighter
cd $P/freighter-p4
free() { df -m /home | tail -1 | awk '{print $4}'; }
stop_low() { [ "$(free)" -ge 6000 ] || { echo "STOP: box free is $(free) MB, below the 6000 MB floor"; exit 2; }; }
echo "df box: $(free) MB free"; stop_low
test -z "$(git status --porcelain --untracked-files=no)" || { echo "refusing: the working tree is not clean (restore points are commits)"; exit 2; }
export PATH=$HOME/.cargo/bin:$PATH CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=$P/target-p4f GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=url.git@github.com:.insteadOf GIT_CONFIG_VALUE_0=https://github.com/ CARGO_NET_GIT_FETCH_WITH_CLI=true CARGO_PROFILE_DEV_DEBUG=0
L=crates/freighter-oci-proxy/src/lib.rs
H=crates/freighter-oci-summ-server-handlers/src/handlers/mod.rs
IT="cargo +1.99.0 test -p freighter-server --features oci-test-engine --test oci_proxy -j2 -- --test-threads=1"
UNIT="cargo +1.99.0 test -p freighter-oci-proxy --lib -j2"
fails=0; n=0
echo "baseline (unmutated) must be GREEN:"
for t in "$UNIT" "$IT"; do $t > $P/p4fix-mut-base.log 2>&1 && echo "  green: $t" || { echo "  RED at baseline: $t"; fails=$((fails+1)); }; done
mutant() { # name file perl-expression test-command
  name=$1; file=$2; expr=$3; tcmd=$4; n=$((n+1))
  stop_low
  perl -0pi -e "$expr" "$file"
  if git diff --quiet -- "$file"; then echo "MUTANT $name: DID NOT APPLY -> the selftest FAILS"; fails=$((fails+1)); return; fi
  rc=0; timeout 900 bash -c "$tcmd" > $P/p4fix-mut-$name.log 2>&1 || rc=$?
  git checkout -q -- "$file"
  if [ "$rc" -ne 0 ]; then echo "MUTANT $name: RED as required (rc=$rc; $(grep -a -E '^test .* FAILED' $P/p4fix-mut-$name.log | head -3 | sed 's/^test //; s/ \.\.\. FAILED//' | tr '\n' ',' ))"; else echo "MUTANT $name: GREEN -> the tests do NOT catch it"; fails=$((fails+1)); fi
}
mutant blob-get-without-the-admission-check $L 's~(async fn get_blob\(&self, name: &str, digest: &Digest, window: Option<ByteRange>\) -> OpsResult<BlobRead> \{\n)        self\.admit_repo\(name\)\?;\n~$1~' "$IT a_denied_repository_is_refused"
mutant blob-get-admitted-only-when-a-range-window-is-given $L 's~(async fn get_blob\(&self, name: &str, digest: &Digest, window: Option<ByteRange>\) -> OpsResult<BlobRead> \{\n)        self\.admit_repo\(name\)\?;\n~$1        if window.is_some() { self.admit_repo(name)?; }\n~' "$IT a_denied_repository_is_refused"
mutant blob-head-without-the-admission-check $L 's~(async fn stat_blob\(&self, name: &str, digest: &Digest\) -> OpsResult<u64> \{\n)        self\.admit_repo\(name\)\?;\n~$1~' "$IT a_denied_repository_is_refused"
mutant manifest-head-without-the-repository-check $L 's~(async fn stat_manifest\(&self, name: &str, reference: &Reference\) -> OpsResult<ManifestStat> \{\n)        self\.admit_repo\(name\)\?;\n~$1~' "$IT a_denied_repository_is_refused"
mutant manifest-head-without-the-digest-check $L 's~        self\.admit_manifest\(name, &stat\.digest\)\?;\n        Ok\(stat\)\n    \}\n\n    async fn get_manifest~        Ok(stat)\n    }\n\n    async fn get_manifest~' "$IT a_manifest_head_is_decided"
mutant referrers-without-the-admission-check $L 's~(\) -> OpsResult<Referrers> \{\n)        self\.admit_repo\(name\)\?;\n~$1~' "$IT a_denied_repository_is_refused"
mutant put-blob-writable-in-the-proxy-namespace $L 's~(async fn put_blob\(&self, name: &str, digest: &Digest, body: UploadBody\) -> OpsResult<\(\)> \{\n)        self\.read_only\(name\)\?;\n~$1~' "$IT a_denied_repository_is_refused"
mutant upstream-text-leaks-into-the-502 $L 's~upstream\("the upstream refused or failed the blob request"\)~upstream(\&format!("the upstream refused or failed the blob request: {e}"))~' "$IT leaks_nothing_of_itself"
echo "mutants: $n, selftest failures: $fails"
git status --short | head -5
echo "df box: $(free) MB free; done $(date -u +%T)"
