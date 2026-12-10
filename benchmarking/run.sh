#!/bin/sh
# Replay every trace on every arm, RUNS times each, each replay in a fresh container.
# Results land in $OUT/<trace>/<arm>-<run>.json, with the replay's output next to it as .log.
# The arm order rotates each round, so no arm always runs first (or last) after a rebuild.
#
#   benchmarking/run.sh                      # 3 runs of everything into benchmarking/results/latest
#   RUNS=1 TRACES=minimal benchmarking/run.sh
#   RUNS=1 START=1 benchmarking/run.sh       # one more round later, saved as <arm>-1.json
#   ARMS=fuse LIMITS="--cpus 8 --memory 24g" OUT=benchmarking/results/24g-32k benchmarking/run.sh
set -u
cd "$(dirname "$0")/.." || exit 1
RUNS=${RUNS:-3}
START=${START:-0}
TRACES=${TRACES:-"minimal minor major"}
OUT=${OUT:-benchmarking/results/latest}
ARMS=${ARMS:-"git git-sccache fuse"}
# Container limits: 8 CPUs, 9 GiB by default, recorded in each result as cpu.max / memory.max.
LIMITS=${LIMITS:-"--cpus 8 --memory 9g"}

docker build -q -f benchmarking/Dockerfile -t trees-bench . || exit 1
failed=0
run=$START
while [ "$run" -lt "$((START + RUNS))" ]; do
    order=$(echo $ARMS | awk -v r="$run" '{ for (i = 0; i < NF; i++) printf "%s ", $((i + r) % NF + 1) }')
    for trace in $TRACES; do
        mkdir -p "$OUT/$trace"
        for arm in $order; do
            echo "=== $(date '+%H:%M:%S') run $run: $trace / $arm"
            # shellcheck disable=SC2086
            docker run --rm $LIMITS \
                --device /dev/fuse --cap-add SYS_ADMIN --security-opt apparmor:unconfined \
                -v "$PWD/$OUT/$trace":/out trees-bench \
                python3 bench.py replay --arm "$arm" --trace "traces/three-agents-$trace-edits.json" \
                    --out "/out/$arm-$run.json" > "$OUT/$trace/$arm-$run.log" 2>&1
            code=$?
            echo "    exit $code ($(date '+%H:%M:%S'))"
            [ "$code" -eq 0 ] || failed=$((failed + 1))
        done
    done
    run=$((run + 1))
done
echo "=== done $(date '+%H:%M:%S'), $failed failed"
[ "$failed" -eq 0 ]
