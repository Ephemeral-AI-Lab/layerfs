#!/usr/bin/env bash
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
JAVA_BIN="${JAVA_BIN:-java}"
TLA_JAR="${TLA_JAR:-}"

if [[ -z "$TLA_JAR" ]]; then
  echo "error: set TLA_JAR=/path/to/tla2tools.jar (TLC v1.8.0)" >&2
  exit 2
fi

TMP_META="$(mktemp -d)"
trap 'rm -rf "$TMP_META"' EXIT

pass_count=0
fail_count=0

while IFS= read -r line || [[ -n "$line" ]]; do
  line="${line%%#*}"
  [[ -z "${line// }" ]] && continue
  read -r spec cfg expect <<<"$line"
  out="$TMP_META/${cfg}.out"
  meta="$TMP_META/${cfg}.meta"
  mkdir -p "$meta"
  set +e
  "$JAVA_BIN" -XX:+UseParallelGC -cp "$TLA_JAR" tlc2.TLC \
    -workers auto -metadir "$meta" -config "$DIR/$cfg" "$DIR/$spec" >"$out" 2>&1
  rc=$?
  set -e
  stats="$(grep -E 'states generated,' "$out" | tail -1 || true)"
  if [[ "$expect" == "pass" ]]; then
    if [[ $rc -eq 0 ]] && grep -q "Model checking completed. No error has been found." "$out"; then
      echo "PASS     $cfg  [$stats]"
      pass_count=$((pass_count + 1))
    else
      echo "FAIL     $cfg  (expected pass, rc=$rc)"
      tail -25 "$out"
      fail_count=$((fail_count + 1))
    fi
  elif [[ "$expect" == violates:* ]]; then
    inv="${expect#violates:}"
    if [[ $rc -ne 0 ]] && grep -Fq "Error: Invariant ${inv} is violated." "$out"; then
      depth="$(grep -c '^State [0-9]' "$out" || true)"
      echo "CAUGHT   $cfg  violates:${inv} (trace=${depth} states)  [$stats]"
      pass_count=$((pass_count + 1))
    else
      echo "FAIL     $cfg  (expected violates:${inv}, rc=$rc)"
      tail -25 "$out"
      fail_count=$((fail_count + 1))
    fi
  else
    echo "FAIL     $cfg  (unknown expectation: $expect)"
    fail_count=$((fail_count + 1))
  fi
done < "$DIR/MODELS"

echo "Summary: ${pass_count} passed, ${fail_count} failed"
[[ $fail_count -eq 0 ]]
