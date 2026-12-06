set -u
P=/home/ctown-admin/factory/p0-freighter
cd $P/freighter
export PATH=$HOME/.cargo/bin:$PATH CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=$P/target-p2 GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=url.git@github.com:.insteadOf GIT_CONFIG_VALUE_0=https://github.com/ CARGO_NET_GIT_FETCH_WITH_CLI=true CARGO_PROFILE_DEV_DEBUG=0
test -z "$(git status --porcelain --untracked-files=no)" || { echo "refusing: the working tree is not clean (restore points are commits)"; exit 2; }
BK=crates/freighter-oci-summ-storage/src/backend.rs
HB=crates/freighter-oci-summ-server-handlers/src/backend.rs
T_ST="cargo +1.99.0 test -p freighter-oci-summ-storage --test backend_trait -j2"
T_SEAM="cargo +1.99.0 test -p freighter-server --features oci-test-engine --test oci_blob_seam -j2"
fails=0; n=0
echo "baseline (unmutated) must be GREEN:"
for t in "$T_ST" "$T_SEAM"; do $t > $P/p2-mut-base.log 2>&1 && echo "  green: $t" || { echo "  RED at baseline: $t"; fails=$((fails+1)); }; done
mutant() { # name file perl-expression test-command
  name=$1; file=$2; expr=$3; tcmd=$4; n=$((n+1))
  perl -0pi -e "$expr" "$file"
  if git diff --quiet -- "$file"; then echo "MUTANT $name: DID NOT APPLY -> the selftest FAILS"; fails=$((fails+1)); return; fi
  rc=0; timeout 900 bash -c "$tcmd" > $P/p2-mut-$name.log 2>&1 || rc=$?
  git checkout -q -- "$file"
  if [ "$rc" -ne 0 ]; then echo "MUTANT $name: RED as required (rc=$rc; $(grep -E '^test .* FAILED' $P/p2-mut-$name.log | head -3 | sed 's/^test //; s/ \.\.\. FAILED//' | tr '\n' ',' ))"; else echo "MUTANT $name: GREEN -> the tests do NOT catch it"; fails=$((fails+1)); fi
}
mutant stat-forward-lost "$BK" 's/BlobStore::stat\(self, digest\)\.await\n/Ok(None)\n/' "$T_ST"
mutant delete-forward-lost "$BK" 's/BlobStore::delete_blob\(self, digest\)\.await\n/Ok(false)\n/' "$T_ST"
mutant commit-expected-ignored "$BK" 's/BlobStore::commit_upload\(self, upload, expected\)\.await/BlobStore::commit_upload(self, upload, \&Digest::Sha256([0u8; 32])).await/' "$T_ST"
mutant default-contains-always-true "$BK" 's/Ok\(self\.stat\(digest\)\.await\?\.is_some\(\)\)/Ok(true)/' "$T_ST"
mutant open-with-blobs-ignores-the-backend "$HB" 's/(        Ok\(Backend \{\n            ops: Arc::new\(Ops::with_options\(engine, options\)\),\n)            blobs,\n/$1            blobs: Arc::new(BlobStore::open(data_dir).map_err(|e| format!("opening blob store: {e}"))?),\n/' "$T_SEAM"
echo "mutants: $n, selftest failures: $fails"
git status --short | head -5
echo "done $(date -u +%T) df: $(df -m /home | tail -1 | awk '{print $4}') MB free"
