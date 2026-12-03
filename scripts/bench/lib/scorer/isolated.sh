#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "$(readlink -f "$0")")/env.sh"
usage() { echo "usage: $0 fetch IMAGE... | score RUN_ID PREDICTIONS|gold IMAGE INSTANCE_ID | purge" >&2; exit 2; }
fail() { echo "$*" >&2; exit 1; }
case "${1:-}" in
  fetch) [ $# -ge 2 ] || usage ;;
  score) [ $# -eq 5 ] || usage ;;
  purge) [ $# -eq 1 ] || usage ;;
  *) usage ;;
esac
uid=$(id -u)
STORE=${ISOLATED_STORE:-/dev/shm/nanna-swebench-$uid}
CACHE=${ISOLATED_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/nanna-swebench/oci}
MEMINFO=${ISOLATED_MEMINFO:-/proc/meminfo}
need_kb=${ISOLATED_MIN_AVAILABLE_KB:-12000000}
abort_kb=${ISOLATED_ABORT_KB:-8000000}
marker=$STORE/.nanna-swebench-store
default_pause=/run/user/$uid/libpod/tmp/pause.pid
[ "$(stat -f -c %T "$(dirname "$STORE")")" = tmpfs ] || fail "$STORE is not on tmpfs"
if [ "${ISOLATED_LOCKED:-}" != "$STORE" ]; then
  ISOLATED_LOCKED=$STORE exec flock -o "$STORE.lock" "$(readlink -f "$0")" "$@"
fi

tag_of() {
  local tag=${1##*x86_64.}
  echo "${tag%:latest}"
}

available_kb() { awk '/^MemAvailable:/{print $2}' "$MEMINFO"; }

fetch() {
  local image=$1 tag start end out=${OUT:-$RUNS/pull_times.tsv}
  tag=$(tag_of "$image")
  if skopeo inspect --raw "oci:$CACHE:$tag" >/dev/null 2>&1 </dev/null; then
    echo "cached $image"
    return
  fi
  mkdir -p "$CACHE"
  [ "$(df -B1 --output=avail "$CACHE" | tail -1)" -gt "${MIN_FREE_BYTES:-40000000000}" ] || fail "free disk below floor"
  printf '{"auths":{}}\n' >"$CACHE.auth.json"
  start=$(date +%s.%N)
  digest=$(python3 -I "$SCORER/lockref.py" "$image")
  source_ref=docker.io/$image
  [ -z "$digest" ] || source_ref=docker.io/${image%:*}@$digest
  skopeo copy --retry-times 5 --authfile "$CACHE.auth.json" "docker://$source_ref" "oci:$CACHE:$tag" </dev/null
  end=$(date +%s.%N)
  mkdir -p "$(dirname "$out")"
  [ -f "$out" ] || printf 'image\twall_s\tuser_images_bytes_after\n' >"$out"
  printf '%s\t%s\tisolated\n' "docker.io/$image" "$(echo "$end - $start" | bc)" | tee -a "$out"
}

enter() {
  default_pid=$(cat "$default_pause" 2>/dev/null || true)
  if [ -e "$STORE" ] && [ ! -f "$marker" ]; then
    fail "$STORE exists and was not created by this script"
  fi
  (umask 077 && mkdir -p "$STORE" && : >"$marker" && mkdir -p "$STORE"/{run,config,data-home,tmp})
  [ "$(stat -c %u:%a "$STORE")" = "$uid:700" ] || fail "$STORE must be owned by you with mode 700"
  cat >"$STORE/storage.conf" <<CONF
[storage]
driver = "overlay"
graphroot = "$STORE/root"
runroot = "$STORE/run/storage"

[storage.options.overlay]
ignore_chown_errors = "true"
mountopt = "nodev"
CONF
  cat >"$STORE/containers.conf" <<CONF
[engine]
lock_type = "file"
tmp_dir = "$STORE/run/libpod/tmp"
events_logger = "file"
image_copy_tmp_dir = "$STORE/tmp"
CONF
  printf '{"auths":{}}\n' >"$STORE/auth.json"
  unset DOCKER_HOST CONTAINER_HOST CONTAINER_CONNECTION CONTAINERS_CONF
  export DBUS_SESSION_BUS_ADDRESS=${DBUS_SESSION_BUS_ADDRESS:-unix:path=/run/user/$uid/bus}
  export XDG_RUNTIME_DIR=$STORE/run XDG_CONFIG_HOME=$STORE/config XDG_DATA_HOME=$STORE/data-home
  export CONTAINERS_STORAGE_CONF=$STORE/storage.conf CONTAINERS_CONF_OVERRIDE=$STORE/containers.conf
  export REGISTRY_AUTH_FILE=$STORE/auth.json TMPDIR=$STORE/tmp
  [ "$(podman info --format '{{.Store.GraphRoot}}')" = "$STORE/root" ] || fail "podman did not select the isolated store $STORE"
  entered=1
}

purge_store() {
  local pid
  podman rm --all --force || echo "could not remove isolated containers" >&2
  podman rmi --all --force || echo "could not remove isolated images" >&2
  for pid in $(pgrep -u "$uid" -x conmon || true); do
    if { tr '\0' '\n' <"/proc/$pid/cmdline"; } 2>/dev/null | grep -q "^$STORE/root/"; then
      kill "$pid" 2>/dev/null || true
    fi
  done
  podman unshare rm -rf "$STORE/root" "$STORE/run/storage" "$STORE/tmp" 2>/dev/null || true
  pid=$(cat "$STORE/run/libpod/tmp/pause.pid" 2>/dev/null || true)
  if [ -n "$pid" ] && [ "$pid" != "$default_pid" ] && [ "$(cat "/proc/$pid/comm" 2>/dev/null || true)" = catatonit ]; then
    kill "$pid" 2>/dev/null || true
  fi
  for _ in $(seq 50); do
    rm -rf "$STORE" 2>/dev/null && return 0
    sleep 0.2
  done
  echo "could not remove $STORE" >&2
  return 1
}

job=
entered=
guarded() {
  setsid "$@" &
  job=$!
  while kill -0 "$job" 2>/dev/null; do
    if [ "$(available_kb)" -lt "$abort_kb" ]; then
      echo "aborting: available memory fell below $abort_kb kB" >&2
      kill -TERM -- "-$job" 2>/dev/null || true
      podman kill --all || true
      wait "$job" || true
      job=
      return 1
    fi
    sleep "${ISOLATED_POLL_S:-2}"
  done
  local code=0
  wait "$job" || code=$?
  job=
  return "$code"
}

cleanup() {
  local code=$?
  trap - EXIT
  trap '' INT TERM HUP
  [ -z "$job" ] || kill -TERM -- "-$job" 2>/dev/null || true
  if [ -n "$entered" ]; then
    SOCK=$STORE/podman.sock PIDFILE=$STORE/podman-service.pid "$SCORER/service.sh" stop || true
    if [ -d "$RUNS/$run_id" ] && [ -f "$STORE/podman-service.log" ]; then
      cp "$STORE/podman-service.log" "$RUNS/$run_id/"
    fi
    purge_store || code=1
  fi
  exit "$code"
}

score() {
  run_id=$1
  local preds=$2 image=$3 instance=$4 required
  [ "$preds" = gold ] || preds=$(readlink -f "$preds")
  [ ! -e "$RUNS/$run_id" ] || fail "$RUNS/$run_id already exists"
  fetch "$image"
  required=$(python3 -I "$SCORER/oci_size.py" "$CACHE" "$(tag_of "$image")")
  [ $(($(available_kb) - required)) -ge "$need_kb" ] || fail "not enough available memory to hold $image in tmpfs"
  if [ -e "$STORE" ]; then
    enter
    purge_store
    entered=
  fi
  trap cleanup EXIT
  trap 'exit 130' INT TERM HUP
  enter
  guarded podman pull -q "oci:$CACHE:$(tag_of "$image")" >"$STORE/pulled-id"
  podman tag "$(tail -1 "$STORE/pulled-id")" "docker.io/$image"
  SOCK=$STORE/podman.sock PIDFILE=$STORE/podman-service.pid "$SCORER/service.sh" start
  guarded env "SOCK=$STORE/podman.sock" "PIDFILE=$STORE/podman-service.pid" MAX_WORKERS=1 "$SCORER/evaluate.sh" "$run_id" "$preds" "$instance"
  if [ "${KEEP_IMAGES:-1}" = 0 ] && [ -f "$CACHE/oci-layout" ]; then
    rm -rf "$CACHE"
  fi
}

command=$1
shift
case $command in
  fetch) for image in "$@"; do fetch "$image"; done ;;
  score) score "$@" ;;
  purge)
    if [ -e "$STORE" ]; then
      enter
      purge_store
    fi ;;
esac
