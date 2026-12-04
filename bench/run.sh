#!/usr/bin/env bash
# Benchmark: direct-to-mock vs llm-gateway vs LiteLLM proxy.
# Usage: bench/run.sh <target> [stream|json] [mock_latency_ms]
#   target: direct | gateway | gateway-cache | litellm
# Writes bench/results/<target>-<mode>-lat<ms>-c<N>.json plus a resource sample file.
set -euo pipefail
cd "$(dirname "$0")/.."
TARGET=${1:?target}; MODE=${2:-json}; LAT=${3:-200}
DURATION=${DURATION:-20}; CONCS=${CONCS:-"10 50 200 500"}
OUT=bench/results; mkdir -p "$OUT"
BIN=target/release
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [ -n "$p" ] && kill "$p" 2>/dev/null || true; done; docker rm -f bench-litellm >/dev/null 2>&1 || true; }
trap cleanup EXIT
ulimit -n 65536 || ulimit -n 10240 || true

MOCK_LISTEN=0.0.0.0:9000 MOCK_LATENCY_MS=$LAT MOCK_STREAM_TOKENS=50 MOCK_TOKENS_PER_SEC=0 $BIN/mock-upstream >/dev/null 2>&1 &
PIDS+=($!)
sleep 1

BODY=bench/body.json; [ "$MODE" = stream ] && BODY=bench/body.stream.json
case $TARGET in
  direct)
    URL=http://127.0.0.1:9000/v1/chat/completions; AUTH="Bearer sk-mock"; MON_PID=${PIDS[0]};;
  gateway|gateway-cache)
    rm -f /tmp/llm-gateway-bench.db*
    GATEWAY_ADMIN_TOKEN=bench-admin $BIN/llm-gateway --config bench/gateway.bench.toml >/tmp/gw-bench.log 2>&1 &
    PIDS+=($!); MON_PID=$!
    for _ in $(seq 50); do curl -sf http://127.0.0.1:8080/healthz >/dev/null && break; sleep 0.2; done
    KEY=$(curl -sf -X POST http://127.0.0.1:8080/admin/keys -H 'Authorization: Bearer bench-admin' -H 'Content-Type: application/json' \
      -d '{"name":"bench"}' | python3 -c 'import sys,json; d=json.load(sys.stdin); print(d.get("key") or d.get("secret") or d.get("api_key"))')
    URL=http://127.0.0.1:8080/v1/chat/completions; AUTH="Bearer $KEY"
    [ "$TARGET" = gateway-cache ] && BODY=bench/body.cached.json;;
  litellm)
    docker rm -f bench-litellm >/dev/null 2>&1 || true
    docker run -d --name bench-litellm -p 4000:4000 -v "$PWD/bench/litellm.yaml:/app/config.yaml:ro" \
      ${LITELLM_IMAGE:-ghcr.io/berriai/litellm:main-stable} --config /app/config.yaml --port 4000 --num_workers "${LITELLM_WORKERS:-1}" >/dev/null
    for _ in $(seq 120); do curl -sf http://127.0.0.1:4000/health/liveliness >/dev/null && break; sleep 1; done
    URL=http://127.0.0.1:4000/v1/chat/completions; AUTH="Bearer sk-bench"; MON_PID="";;
  *) echo "unknown target"; exit 1;;
esac

# stepped warmup so upstream connection pools fill without one huge connect burst
# (macOS caps the listen backlog at kern.ipc.somaxconn=128)
for WC in 20 100 250 500; do
  oha -z 3s -c $WC --no-tui -m POST -H "Authorization: $AUTH" -H 'Content-Type: application/json' -D "$BODY" "$URL" >/dev/null 2>&1 || true
done

for C in $CONCS; do
  TAG=$TARGET${TAGSUFFIX:-}-$MODE-lat$LAT-c$C
  RES=$OUT/$TAG.resources.txt; : >"$RES"
  (
    sleep 3
    while true; do
      if [ "$TARGET" = litellm ]; then
        docker stats --no-stream --format '{{.CPUPerc}} {{.MemUsage}}' bench-litellm >>"$RES" 2>/dev/null || true
      else
        ps -o rss=,%cpu= -p "$MON_PID" >>"$RES" 2>/dev/null || true
      fi
      sleep 1
    done
  ) &
  SAMP=$!
  oha -z ${DURATION}s -c "$C" --no-tui --output-format json -m POST -H "Authorization: $AUTH" -H 'Content-Type: application/json' -D "$BODY" "$URL" >"$OUT/$TAG.json" 2>"$OUT/$TAG.err" || true
  kill $SAMP 2>/dev/null || true; wait $SAMP 2>/dev/null || true
  echo "$TAG done"
done
