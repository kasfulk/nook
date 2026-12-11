#!/usr/bin/env bash
# Live MongoDB battery: a throwaway server, the engine live tests, and a nook-cli smoke.
#
# Idempotent: reuses a reachable server on the scratch port, otherwise starts
# `mongod --port 27018 --dbpath <tmp> --logpath <tmp>/log --fork` (standalone, no
# replica set) and stops it on exit. Non-zero on the first failure.
set -euo pipefail

cd "$(dirname "$0")/.."
PORT="${NOOK_MONGODB_PORT:-27018}"
URI="mongodb://127.0.0.1:${PORT}/test"
TMPDIR="$(mktemp -d)"
STARTED_PID=""

cleanup() {
  if [ -n "$STARTED_PID" ]; then
    mongod --port "$PORT" --dbpath "$TMPDIR" --shutdown 2>/dev/null || kill "$STARTED_PID" 2>/dev/null || true
  fi
  rm -rf "$TMPDIR"
}
trap cleanup EXIT

if mongosh --quiet "mongodb://127.0.0.1:${PORT}/test" --eval "db.runCommand({ping:1})" >/dev/null 2>&1; then
  echo "== reusing mongod on 127.0.0.1:${PORT} =="
else
  echo "== starting mongod on 127.0.0.1:${PORT} =="
  mongod --port "$PORT" --dbpath "$TMPDIR" --logpath "$TMPDIR/log" --fork
  sleep 2
fi

# A scratch server must answer hello before the battery starts.
mongosh --quiet "mongodb://127.0.0.1:${PORT}/test" --eval "db.runCommand({hello:1})" >/dev/null

cargo build -q -p nook-cli
CLI=./target/debug/nook-cli

echo "== engine live tests (NOOK_MONGODB_URI) =="
NOOK_MONGODB_URI="$URI" cargo test -p nook-engine --test mongo_live 2>&1 | tail -15

echo "== console smoke =="
$CLI sql "$URI" '{"insert":"nook_smoke","documents":[{"n":1}]}' | head -5
$CLI sql "$URI" '{"find":"nook_smoke","filter":{"n":1}}' | head -5
$CLI sql "$URI" '{"count":"nook_smoke"}' | head -5

echo "== catalog =="
$CLI tables "$URI" | head -10
$CLI describe "$URI" nook_smoke | head -12

echo "== dump and monitor =="
$CLI dump "$URI" --out "$TMPDIR/dump.js"
grep -q "insertMany" "$TMPDIR/dump.js" || {
  echo "expected an insertMany dump" >&2
  exit 1
}
grep -q '\$oid' "$TMPDIR/dump.js" || {
  echo "expected the _id to keep its ObjectId type" >&2
  exit 1
}
echo "dump writes insertMany documents"
if ($CLI monitor "$URI" --processes 2>&1 || true) | grep -qi "refused\|currentOp\|does not speak SQL\|unsupported"; then
  echo "monitor refused as expected"
else
  echo "expected the monitor refusal message" >&2
  exit 1
fi

echo "== cleanup =="
$CLI sql "$URI" '{"delete":"nook_smoke","deletes":[{"q":{},"limit":0}]}' | head -3
echo "done"
