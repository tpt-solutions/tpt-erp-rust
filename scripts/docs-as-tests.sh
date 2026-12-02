#!/usr/bin/env bash
# Docs-as-tests: run the commands that the docs advertise, so a broken Makefile target or a
# stale README quickstart fails CI instead of surprising a newcomer.
#
#   1. Every target listed in the Makefile's .PHONY line dry-runs (`make -n`), so the
#      recipes parse and reference real paths.
#   2. The README quickstart binary runs.
#   3. The README "Without Docker" API flow works end to end: start the reference server,
#      mint a dev JWT with the `tpt` CLI, post a balanced transaction, read balances, and
#      check that an unauthenticated request is refused.
#
# Run from the repository root:  scripts/docs-as-tests.sh
set -euo pipefail

SECRET="docs-as-tests-secret-0123456789abcdef-long-enough"
BIND="127.0.0.1:3000"
BASE="http://${BIND}"
SERVER_PID=""
LOG_FILE="${TMPDIR:-/tmp}/docs-as-tests-server.log"

cleanup() {
  if [[ -n "${SERVER_PID}" ]]; then
    kill "${SERVER_PID}" 2>/dev/null || true
    wait "${SERVER_PID}" 2>/dev/null || true
  fi
}
trap cleanup EXIT

step() { printf '\n==> %s\n' "$*"; }
fail() { printf 'docs-as-tests FAILED: %s\n' "$*" >&2; exit 1; }

# ---------------------------------------------------------------------------
step "1. Makefile targets dry-run"
# The .PHONY list continues over backslash-terminated lines, so read until a line without one.
targets=$(awk '/^\.PHONY:/{f=1} f{print; if ($0 !~ /\\$/) exit}' Makefile \
  | sed -E 's/^\.PHONY://; s/\\$//' | tr ' ' '\n' | sed '/^$/d')
[[ -n "${targets}" ]] || fail "no .PHONY targets found in Makefile"
# `make help` prints the advertised list; it must succeed on its own.
make help > /dev/null
for t in ${targets}; do
  # Targets that need arguments still dry-run with their defaults; -n never executes.
  make -n "${t}" PLUGIN=pricing ARGS="--help" > /dev/null || fail "make -n ${t} failed"
  echo "   ok: ${t}"
done

# ---------------------------------------------------------------------------
step "2. README quickstart (cargo run -p quickstart)"
cargo run -q -p quickstart > /dev/null || fail "quickstart example failed"
echo "   ok: quickstart"

# ---------------------------------------------------------------------------
step "3. README API flow (server + tpt CLI)"
cargo build -q -p tpt-erp-cli -p server
# Windows binaries carry an .exe suffix; Linux and macOS binaries do not.
EXE=""
[[ -f target/debug/tpt.exe ]] && EXE=".exe"
TPT_BIN="target/debug/tpt${EXE}"
SERVER_BIN="target/debug/server${EXE}"
[[ -f "${TPT_BIN}" ]] || fail "tpt binary not built at ${TPT_BIN}"

TPT_JWT_SECRET="${SECRET}" TPT_BIND="${BIND}" "${SERVER_BIN}" > "${LOG_FILE}" 2>&1 &
SERVER_PID=$!

for _ in $(seq 1 60); do
  if curl -fsS "${BASE}/health" > /dev/null 2>&1; then break; fi
  sleep 1
done
curl -fsS "${BASE}/health" > /dev/null || { cat "${LOG_FILE}"; fail "server did not become healthy"; }
echo "   ok: /health"

TOKEN=$("${TPT_BIN}" token mint --tenant acme --roles admin --secret "${SECRET}")
[[ -n "${TOKEN}" ]] || fail "token mint produced no token"
echo "   ok: token minted"

# Unauthenticated requests must be refused (the README's auth claim).
code=$(curl -s -o /dev/null -w '%{http_code}' "${BASE}/balances")
[[ "${code}" == "401" ]] || fail "unauthenticated /balances returned ${code}, expected 401"
echo "   ok: unauthenticated request refused"

# The exact transaction from the README.
post=$(curl -fsS -X POST "${BASE}/transactions" \
  -H "Authorization: Bearer ${TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{"entries":[
        {"account":"11111111-1111-1111-1111-111111111111","side":"debit","amount":"100.00"},
        {"account":"22222222-2222-2222-2222-222222222222","side":"credit","amount":"100.00"}
      ]}') || fail "POST /transactions failed"
echo "   ok: transaction posted: ${post}"

balances=$(curl -fsS "${BASE}/balances" -H "Authorization: Bearer ${TOKEN}")
echo "   balances: ${balances}"
# Balances are signed (debits negative, credits positive, as the projection stores them), so
# the check accepts either sign and requires both legs to carry 100.00 in magnitude.
for acct in 11111111-1111-1111-1111-111111111111 22222222-2222-2222-2222-222222222222; do
  if ! grep -Eq "\"${acct}\":\"-?100\.00\"" <<< "${balances}"; then
    fail "account ${acct} does not carry a 100.00 leg"
  fi
done
echo "   ok: both legs of the posting are reflected in balances"

printf '\ndocs-as-tests passed.\n'
