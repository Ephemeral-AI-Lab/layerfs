#!/usr/bin/env bash
set -euo pipefail
# Proves formal/tla/check.sh fails loudly on:
# 1. bad tla2tools.jar SHA-256
# 2. a passing config wrongly expected to violate
# 3. a violating mutant wrongly expected to pass
# 4. a mutant violating the wrong invariant name

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/lfs-tla-selftest-XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT

# 1. bad SHA-256
bad_jar="$TMP_DIR/bad.jar"
printf 'not a jar\n' > "$bad_jar"
if TLA_JAR="$bad_jar" "$SCRIPT_DIR/check.sh" --filter CommitHeadSafe.cfg >"$TMP_DIR/out1" 2>&1; then
  echo "SELFTEST FAIL: bad jar sha256 passed" >&2
  exit 1
fi
grep -q "SHA-256 mismatch" "$TMP_DIR/out1"

# 2. pass expected to violate
cat > "$TMP_DIR/m2" <<'M'
commit-head/CommitHead.tla commit-head/CommitHeadSafe.cfg violates:NoLostUpdate
M
if "$SCRIPT_DIR/check.sh" --models "$TMP_DIR/m2" >"$TMP_DIR/out2" 2>&1; then
  echo "SELFTEST FAIL: pass-as-violates passed" >&2
  exit 1
fi
grep -q "^FAIL " "$TMP_DIR/out2" && grep -q "violated=None" "$TMP_DIR/out2"

# 3. mutant expected to pass
cat > "$TMP_DIR/m3" <<'M'
commit-head/CommitHead.tla commit-head/CommitHeadNoLaneNoAdv.cfg pass
M
if "$SCRIPT_DIR/check.sh" --models "$TMP_DIR/m3" >"$TMP_DIR/out3" 2>&1; then
  echo "SELFTEST FAIL: mutant-as-pass passed" >&2
  exit 1
fi
grep -q "^FAIL " "$TMP_DIR/out3" && grep -q "violated=NoLostUpdate" "$TMP_DIR/out3"

# 4. mutant violating wrong invariant
cat > "$TMP_DIR/m4" <<'M'
commit-head/CommitHead.tla commit-head/CommitHeadNoLaneNoAdv.cfg violates:HeadMonotonic
M
if "$SCRIPT_DIR/check.sh" --models "$TMP_DIR/m4" >"$TMP_DIR/out4" 2>&1; then
  echo "SELFTEST FAIL: wrong-invariant passed" >&2
  exit 1
fi
grep -q "^FAIL " "$TMP_DIR/out4" && grep -q "expected=HeadMonotonic got .* violated=NoLostUpdate" "$TMP_DIR/out4"

# 5. empty --filter must fail closed
if "$SCRIPT_DIR/check.sh" --filter __no_such_model__ >"$TMP_DIR/out5" 2>&1; then
  echo "SELFTEST FAIL: empty filter passed" >&2
  exit 1
fi
grep -q "0 models matched filter" "$TMP_DIR/out5"

echo "SELFTEST PASS: 5/5 negative cases caught"
