#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

VERUS_CMD="${VERUS_BIN:-verus}"
VERUS_RELEASE="0.2026.12.13.c2ee748"

if [[ -n "${VERUS_BIN:-}" ]]; then
  if [[ ! -x "$VERUS_BIN" ]]; then
    echo "error: VERUS_BIN is set to '$VERUS_BIN' but it is not an executable file." >&2
    exit 1
  fi
elif ! command -v "$VERUS_CMD" >/dev/null 2>&1; then
  cat >&2 <<EOF
error: Verus binary not found on PATH (and VERUS_BIN is not set).

Install Verus release ${VERUS_RELEASE} from:
  https://github.com/verus-lang/verus/releases/tag/release/${VERUS_RELEASE}

For example (Linux x86_64):
  curl -fsSL -o verus.zip \\
    "https://github.com/verus-lang/verus/releases/download/release%2F${VERUS_RELEASE}/verus-${VERUS_RELEASE}-x86-linux.zip"
  unzip -oq verus.zip
  VERUS_BIN="\$(pwd)/verus-x86-linux/verus" ./scripts/verify-verus.sh

Or add the extracted \`verus\` binary to your PATH and re-run \`./scripts/verify-verus.sh\`.
EOF
  exit 1
fi

# Soundness guardrails: recursively scan all Rust files under proofs/ for
# assume(...), admit(...), or verifier bypass/axiom attributes.
if grep -rnE --include='*.rs' '\b(assume|admit)\s*\(' proofs/ >/dev/null 2>&1; then
  echo "error: forbidden assume(...) or admit(...) call detected in proofs/:" >&2
  grep -rnE --include='*.rs' '\b(assume|admit)\s*\(' proofs/ >&2
  exit 1
fi

if grep -rnE --include='*.rs' 'verifier\s*(::|\()\s*(external_body|external|external_fn_specification|assume_specification|axiom|exec_allows_no_decreases_clause)\b' proofs/ >/dev/null 2>&1; then
  echo "error: forbidden Verus trust/bypass attribute detected in proofs/:" >&2
  grep -rnE --include='*.rs' 'verifier\s*(::|\()\s*(external_body|external|external_fn_specification|assume_specification|axiom|exec_allows_no_decreases_clause)\b' proofs/ >&2
  exit 1
fi

echo "Running Verus formal verification suite: ${VERUS_CMD} --crate-type=lib --triggers-mode silent proofs/lib.rs"

set +e
OUTPUT="$("$VERUS_CMD" --crate-type=lib --triggers-mode silent proofs/lib.rs 2>&1)"
STATUS=$?
set -e

echo "$OUTPUT"

if [[ "$STATUS" -ne 0 ]]; then
  exit "$STATUS"
fi

if ! echo "$OUTPUT" | grep -qE 'verification results:: [1-9][0-9]* verified, 0 errors'; then
  echo "error: Verus did not report 'N verified, 0 errors' with N >= 1." >&2
  exit 1
fi
