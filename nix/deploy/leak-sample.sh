#!/bin/bash
# Sample every process's command line and environment (and, at the end, the journal) for the VALUE of any of the given secret files, and report
# only counts: "samples=N hits=H". Nothing secret is printed. Run it in the background around a bring-up or a proof run, then stop it with SIGTERM.
# usage: leak-sample.sh <out-file> <secret-file>...   (as root: /proc/*/environ of other users is only readable by root)
# The patterns file is a private temp file (0600) removed on exit; no secret is placed on a command line or in this script's environment.
set -u
umask 077
OUT=${1:?output file}; shift
[ $# -gt 0 ] || { echo "no secret files given" >&2; exit 2; }
PAT=$(mktemp)
SINCE=$(date '+%Y-%m-%d %H:%M:%S')
trap 'rm -f "$PAT"' EXIT
for f in "$@"; do [ -s "$f" ] && { tr -d '\n' < "$f"; echo; } >> "$PAT"; done
samples=0; hits=0
finish() {
  # the journal since the start of sampling, in the same count-only way
  jh=$(journalctl --since "$SINCE" --no-pager 2>/dev/null | grep -c -F -f "$PAT")
  total=0; unread=0
  for p in /proc/[0-9]*; do total=$((total + 1)); (cat "$p/environ" > /dev/null) 2>/dev/null || unread=$((unread + 1)); done
  echo "samples=$samples hits=$hits journal_hits=$jh patterns=$(wc -l < "$PAT") cmdline=all-processes environ_unreadable_at_end=$unread/$total" > "$OUT"
  exit 0
}
trap finish TERM INT
while :; do
  h=$({ { ps -eww -o args=; for p in /proc/[0-9]*; do tr '\0' '\n' < "$p/cmdline"; tr '\0' '\n' < "$p/environ"; done; } 2>/dev/null; } | grep -c -F -f "$PAT")
  hits=$((hits + h)); samples=$((samples + 1))
  sleep 0.2
done
