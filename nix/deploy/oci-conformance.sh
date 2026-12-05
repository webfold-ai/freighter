#!/bin/bash
# Run the OCI distribution-spec conformance suite (v1.1.1 runner) against one registry and print the counts as measured.
# usage: [CONF_AUTOMATIC_CROSSMOUNT=0|1] [CONF_DELETE_MANIFEST_BEFORE_BLOBS=0|1] oci-conformance.sh <label> <base-url> <credential-file> <report-dir> [as-is|wrong]
#   label          printed at the start of every result line (put the flag and the storage in it, e.g. "ours oci=on storage=fs")
#   credential     a file holding the password (the username is `ci`); with `wrong` the file is not read and a wrong password is used (negative control)
# The runner is OCI_CONFORMANCE_BIN (default /opt/freighter/conformance/conformance.test), taken from ghcr.io/opencontainers/distribution-spec/conformance:v1.1.1.
# The profile is explicit below; every OCI_* variable the v1.1.1 runner documents is either set here or listed as deliberately unset. Variables of the
# caller's own environment are cleared first, so the printed profile is the profile that ran. The two optional CONF_* variables set the two switches
# whose use has to be justified per run (default: both unset): CONF_AUTOMATIC_CROSSMOUNT and CONF_DELETE_MANIFEST_BEFORE_BLOBS.
# EXIT STATUS: this is a MEASURING tool, not a gate. It exits 0 whatever the runner returned (2 only if the runner binary is missing); the verdict is the
# printed counts (runner summary and junit.xml), never the exit status. A caller that needs a gate must read the "runner exit=" and count lines.
# The password reaches the runner through its environment (the runner has no other way): use a throw-away credential and keep it out of any secret sampling.
set -u
umask 077
LABEL=${1:?label}; URL=${2:?base url}; CRED=${3:?credential file}; REPORT=${4:?report dir}; MODE=${5:-as-is}
BIN=${OCI_CONFORMANCE_BIN:-/opt/freighter/conformance/conformance.test}
[ -x "$BIN" ] || { echo "runner not found: $BIN" >&2; exit 2; }
mkdir -p "$REPORT"; LOG=$REPORT/run.log
if [ "$MODE" = wrong ]; then PASS="definitely-the-wrong-password"; else PASS=$(cat "$CRED"); fi
XM=${CONF_AUTOMATIC_CROSSMOUNT:-}; DM=${CONF_DELETE_MANIFEST_BEFORE_BLOBS:-}
# clear every OCI_* variable the caller's environment may carry, so only the profile below reaches the runner
for v in $(compgen -e | grep '^OCI_'); do unset "$v"; done
profile() { cat <<EOF
OCI_ROOT_URL=$URL
OCI_NAMESPACE=conformance/repo1
OCI_CROSSMOUNT_NAMESPACE=conformance/repo2
OCI_USERNAME=ci
OCI_PASSWORD=<set, not printed>
OCI_TEST_PULL=1
OCI_TEST_PUSH=1
OCI_TEST_CONTENT_DISCOVERY=1
OCI_TEST_CONTENT_MANAGEMENT=1
OCI_HIDE_SKIPPED_WORKFLOWS=0
OCI_DEBUG=0
OCI_AUTOMATIC_CROSSMOUNT=${XM:-<unset>}$([ -z "$XM" ] && echo " (the two automatic-cross-mount specs are skipped; whether a registry mounts without a source is an implementation choice)")$([ "$XM" = 1 ] && echo " (the specs expect a mount WITHOUT a from= source to succeed with 201)")$([ "$XM" = 0 ] && echo " (the specs expect a mount without a from= source to NOT be honoured: a 202 upload session)")
OCI_DELETE_MANIFEST_BEFORE_BLOBS=${DM:-<unset>}$([ -z "$DM" ] && echo " (runner default, setup.go v1.1.1: teardown deletes MANIFESTS first, then blobs)")$([ "$DM" = 1 ] && echo " (same as the runner default: teardown deletes MANIFESTS first, then blobs; only the TEARDOWN order differs)")$([ "$DM" = 0 ] && echo " (teardown deletes BLOBS first, then manifests; only the TEARDOWN order differs)")
OCI_REPORT_DIR=$REPORT
unset: OCI_SKIP_EMPTY_LAYER_PUSH_TEST (the empty-layer test runs), OCI_AUTH_SCOPE (Basic credentials, no token service), OCI_MANIFEST_DIGEST / OCI_TAG_NAME / OCI_BLOB_DIGEST / OCI_TAG_LIST (the runner sets up its own content)
EOF
}
echo "[$LABEL] conformance v1.1.1 profile ($MODE credential):"; profile | sed 's/^/[profile] /'
export OCI_ROOT_URL=$URL OCI_NAMESPACE=conformance/repo1 OCI_CROSSMOUNT_NAMESPACE=conformance/repo2 OCI_USERNAME=ci OCI_PASSWORD=$PASS
export OCI_TEST_PULL=1 OCI_TEST_PUSH=1 OCI_TEST_CONTENT_DISCOVERY=1 OCI_TEST_CONTENT_MANAGEMENT=1 OCI_HIDE_SKIPPED_WORKFLOWS=0 OCI_DEBUG=0 OCI_REPORT_DIR=$REPORT
[ -n "$XM" ] && export OCI_AUTOMATIC_CROSSMOUNT=$XM
[ -n "$DM" ] && export OCI_DELETE_MANIFEST_BEFORE_BLOBS=$DM
"$BIN" > "$LOG" 2>&1
rc=$?
unset PASS OCI_PASSWORD
ran=$(sed "s/\x1b\[[0-9;]*m//g" "$LOG" | grep -E "Ran [0-9]+ of [0-9]+ Specs" | tail -1)
sum=$(sed "s/\x1b\[[0-9;]*m//g" "$LOG" | grep -E "(SUCCESS|FAIL)!" | tail -1)
echo "[$LABEL] runner exit=$rc"
echo "[$LABEL] ${ran:-no 'Ran N of M Specs' line}"
echo "[$LABEL] ${sum:-no summary line}"
if [ -s "$REPORT/junit.xml" ]; then
  echo "[$LABEL] junit: $(head -c 2000 "$REPORT/junit.xml" | grep -o '<testsuite[s]* [^>]*' | head -1 | sed 's/name="[^"]*"//' | cut -c1-160)"
  echo "[$LABEL] failed or errored specs (first 25):"
  grep -o 'testcase name="[^"]*" classname="[^"]*" status="\(failed\|errored\|panicked\|aborted\)"' "$REPORT/junit.xml" | sed 's/testcase name="\([^"]*\)".*/  \1/' | head -25 | sed "s/^/[$LABEL]/"
  echo "[$LABEL] skipped specs:"
  grep -o 'testcase name="[^"]*" classname="[^"]*" status="skipped"' "$REPORT/junit.xml" | sed 's/testcase name="\([^"]*\)".*/  \1/' | sed "s/^/[$LABEL]/"
fi
exit 0
