#!/bin/sh
# flaky-api: works, then crashes after LIFETIME seconds (default 90).
# A fixed default keeps seeded fuzz runs repeatable.
trap 'kill $HTTP_PID 2>/dev/null; exit 0' TERM

echo "flaky-api: starting"
echo "flaky-api: dependency connected"

LIFETIME=${LIFETIME:-90}
echo "flaky-api: listening on :8080 (will crash in ${LIFETIME}s)"
socat TCP-LISTEN:8080,fork,reuseaddr SYSTEM:'echo HTTP/1.1 200 OK; echo; echo ok' &
HTTP_PID=$!
sleep "$LIFETIME" & wait $!
echo "flaky-api: crashing!"
kill $HTTP_PID 2>/dev/null
exit 1
