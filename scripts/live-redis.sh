#!/usr/bin/env bash
# Live Redis battery: a throwaway server, the engine live tests, and a nook-cli smoke.
#
# Idempotent: reuses a reachable server on the scratch port, otherwise starts
# `redis-server --port 6399 --save '' --appendonly no` in a temp dir and stops
# it on exit. Non-zero on the first failure.
set -euo pipefail

cd "$(dirname "$0")/.."
PORT="${NOOK_REDIS_PORT:-6399}"
URI="redis://127.0.0.1:${PORT}/0"
TMPDIR="$(mktemp -d)"
STARTED_PID=""

cleanup() {
  if [ -n "$STARTED_PID" ]; then
    kill "$STARTED_PID" 2>/dev/null || true
    wait "$STARTED_PID" 2>/dev/null || true
  fi
  rm -rf "$TMPDIR"
}
trap cleanup EXIT

if redis-cli -h 127.0.0.1 -p "$PORT" ping >/dev/null 2>&1; then
  echo "== reusing redis on 127.0.0.1:${PORT} =="
else
  echo "== starting redis-server on 127.0.0.1:${PORT} =="
  redis-server --port "$PORT" --save '' --appendonly no --dir "$TMPDIR" --daemonize yes
  sleep 1
  redis-cli -h 127.0.0.1 -p "$PORT" ping >/dev/null
fi

cargo build -q -p nook-cli
CLI=./target/debug/nook-cli

echo "== engine live tests (NOOK_REDIS_URI) =="
NOOK_REDIS_URI="$URI" cargo test -p nook-engine --test redis_live 2>&1 | tail -15

echo "== console smoke =="
$CLI sql "$URI" "PING" | head -5
$CLI sql "$URI" "SET nook:live 1" | head -5
$CLI sql "$URI" "GET nook:live" | head -5
$CLI sql "$URI" "DBSIZE" | head -5

echo "== catalog =="
$CLI tables "$URI" | head -10
$CLI describe "$URI" keys | head -12

echo "== monitor and users =="
$CLI monitor "$URI" --status | head -15
$CLI users "$URI" | head -8

echo "== dump refusal =="
if ($CLI dump "$URI" --out "$TMPDIR/dump.sql" 2>&1 || true) | grep -qi "not implemented\|does not speak SQL\|no driver\|unsupported"; then
  echo "dump refused as expected"
else
  echo "expected the dump refusal message" >&2
  exit 1
fi

echo "== cleanup keys =="
$CLI sql "$URI" "DEL nook:live" | head -3
echo "done"
