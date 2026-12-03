#!/bin/sh
# Logs "ready" after BOOT_DELAY seconds (default 10), then serves TCP 8080.
# As PID 1 the shell needs its own TERM handler; without one, docker stop
# waits out its grace period and then kills the container.
trap 'kill $PID 2>/dev/null; exit 0' TERM INT
DELAY=${BOOT_DELAY:-10}
echo "slow-boot: starting (delay=${DELAY}s)"
sleep "$DELAY" & PID=$!
wait $PID
echo "slow-boot: ready"
socat TCP-LISTEN:8080,fork,reuseaddr SYSTEM:'echo ok' & PID=$!
wait $PID
