#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "$(readlink -f "$0")")/env.sh"
PIDFILE=$ROOT/podman-service.pid
ping() { curl -sf --unix-socket "$SOCK" http://d/_ping >/dev/null 2>&1; }
case "${1:-}" in
  start)
    if [ -S "$SOCK" ] && ping; then echo "already running"; exit 0; fi
    mkdir -p "$ROOT"
    nohup podman system service --time=0 "unix://$SOCK" >"$ROOT/podman-service.log" 2>&1 &
    echo $! >"$PIDFILE"
    for _ in $(seq 50); do ping && { echo "started"; exit 0; }; sleep 0.2; done
    echo "service did not come up" >&2; exit 1 ;;
  stop)
    if [ -f "$PIDFILE" ]; then
      pid=$(cat "$PIDFILE")
      if { tr '\0' ' ' <"/proc/$pid/cmdline"; } 2>/dev/null | grep -qF -- "system service --time=0 unix://$SOCK "; then
        kill "$pid" 2>/dev/null || true
      fi
      rm -f "$PIDFILE" "$SOCK"
    fi
    echo "stopped" ;;
  *) echo "usage: $0 start|stop" >&2; exit 2 ;;
esac
