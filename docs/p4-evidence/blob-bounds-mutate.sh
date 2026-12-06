set -u
P=/home/ctown-admin/factory/p0-freighter
cd $P/freighter-p4
free() { df -m /home | tail -1 | awk '{print $4}'; }
stop_low() { [ "$(free)" -ge 6000 ] || { echo "STOP: box free is $(free) MB, below the 6000 MB floor"; exit 2; }; }
echo "df box: $(free) MB free"; stop_low
test -z "$(git status --porcelain --untracked-files=no)" || { echo "refusing: the working tree is not clean (restore points are commits)"; exit 2; }
export PATH=$HOME/.cargo/bin:$PATH CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=$P/target-blobs GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=url.git@github.com:.insteadOf GIT_CONFIG_VALUE_0=https://github.com/ CARGO_NET_GIT_FETCH_WITH_CLI=true CARGO_PROFILE_DEV_DEBUG=0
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
mutant blob-size-cap-not-applied $L 's~limit: Some\(limits\.max_blob_bytes\)~limit: None~' "$IT an_endless_blob"
mutant descriptor-size-not-passed-to-the-store $L 's~UploadBody \{ body, declared, limit:~UploadBody { body, declared: None, limit:~' "$IT does_not_carry_the_size"
mutant descriptor-above-the-cap-not-refused-up-front $L 's~if declared\.is_some_and\(\|size\| size > limits\.max_blob_bytes\) \{~if false {~' "$IT a_descriptor_above_the_cap"
mutant idle-timeout-not-applied-to-the-body $L 's~let wait = limits\.idle\.min\(remaining\);~let wait = remaining;~' "$IT a_stalled_upstream"
mutant total-deadline-not-applied-to-the-body $L 's~let remaining = deadline\.saturating_duration_since\(Instant::now\(\)\);~let remaining = Duration::from_secs(86_400);~' "$IT drips_bytes"
mutant request-timeout-not-applied-to-the-blob-request $L 's~tokio::time::timeout\(limits\.idle, up\.client\.blob_pull\(&repo, &wire\)\)\.await~Ok::<_, tokio::time::error::Elapsed>(up.client.blob_pull(\&repo, \&wire).await)~' "$IT never_answers"
mutant manifest-deadline-not-applied $L 's~tokio::time::timeout\(self\.limits\.deadline, up\.client\.manifest_pull\(&repo, &reference\.to_string\(\)\)\)\.await~Ok::<_, tokio::time::error::Elapsed>(up.client.manifest_pull(\&repo, \&reference.to_string()).await)~' "$IT never_delivers_a_manifest"
mutant failure-reason-not-named $L 's~\(Some\(reason\), _\) => upstream\(reason\),~(Some(_), e) => e,~' "$IT a_stalled_upstream"
mutant upstream-failure-is-not-a-502 $H 's~\.with_status\(StatusCode::BAD_GATEWAY\)\.with_message\(reason\)~.with_message(reason)~' "$IT a_descriptor_above_the_cap"
mutant limits-accept-zero $L 's~if self\.max_blob_bytes == 0 \|\| self\.idle_timeout_secs == 0 \|\| self\.blob_deadline_secs == 0 \{~if false {~' "$UNIT"
echo "mutants: $n, selftest failures: $fails"
git status --short | head -5
echo "df box: $(free) MB free; done $(date -u +%T)"
