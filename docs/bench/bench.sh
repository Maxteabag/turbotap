#!/bin/bash
set -u
D=$(cd "$(dirname "$0")" && pwd); OUT=${OUT:-$PWD/bench-out}; mkdir -p "$OUT"; N=${N:-7}
export TURBOTAP_TIMINGS="$OUT/timings.jsonl"
STOP=${STOP_FILE:-/nonexistent}
DEV_ARGS=(); [ -n "${DEVICE:-}" ] && DEV_ARGS=(--device "$DEVICE")
LABEL_AIRPLANE=${LABEL_AIRPLANE:-Airplane Mode}
LABEL_SEARCH=${LABEL_SEARCH:-Search}
LABEL_GENERAL=${LABEL_GENERAL:-General}
LABEL_ABOUT=${LABEL_ABOUT:-About}
LABEL_VERSION=${LABEL_VERSION:-iOS Version}
T=(turbotap "${DEV_ARGS[@]}" flow --quiet --allow-app com.apple.Preferences)
run() { local label=$1; shift; [ -e "$STOP" ] && exit 6
  local t0=$(date +%s%N); "${T[@]}" "$@" > "$OUT/last.json" 2>"$OUT/last.err"; local rc=$?; local t1=$(date +%s%N)
  echo "{\"label\":\"$label\",\"rep\":$rep,\"rc\":$rc,\"wall_ms\":$(( (t1-t0)/1000000 ))}" >> "$OUT/runs.jsonl"
  [ $rc -eq 6 ] && exit 6
  [ $rc -ne 0 ] && { echo "$label rep $rep rc=$rc"; jq -c '.failed_step,.error' "$OUT/last.json"; }
  return 0; }
cli() { local label=$1; shift; [ -e "$STOP" ] && exit 6
  local t0=$(date +%s%N); "$@" > "$OUT/last.json" 2>"$OUT/last.err"; local rc=$?; local t1=$(date +%s%N)
  echo "{\"label\":\"$label\",\"rep\":$rep,\"rc\":$rc,\"wall_ms\":$(( (t1-t0)/1000000 ))}" >> "$OUT/runs.jsonl"; }
for rep in $(seq 1 "$N"); do
  run perstep launch:com.apple.Preferences "wait:$LABEL_AIRPLANE" settle read:ocr read ui read:vision "read:120-320" "tapxy:200,142"
  run type launch:com.apple.Preferences "wait:$LABEL_AIRPLANE" "tapel:$LABEL_SEARCH" 'type:bluetooth wifi battery about'
  run fullflow launch:com.apple.Preferences "wait:$LABEL_AIRPLANE" settle "scrollto:re:^${LABEL_GENERAL}$" "tap:re:^${LABEL_GENERAL}$" "tap:${LABEL_ABOUT}@y>380" "wait:re:${LABEL_VERSION}" read:ocr
  cli cli_ocr turbotap "${DEV_ARGS[@]}" ocr
  cli cli_ui turbotap "${DEV_ARGS[@]}" tree
done
turbotap daemon start >/dev/null; sleep 2; turbotap --daemon "${DEV_ARGS[@]}" ocr >/dev/null 2>&1  # warm-up call, not counted
for rep in $(seq 1 "$N"); do cli cli_ocr_daemon turbotap --daemon "${DEV_ARGS[@]}" ocr; done
turbotap daemon stop >/dev/null
