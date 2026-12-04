set -u
echo "$*" >> "$FAKE_PODMAN_DIR/calls.log"
C="$FAKE_PODMAN_DIR/containers"
V="$FAKE_PODMAN_DIR/volumes"
mkdir -p "$C" "$V" "$FAKE_PODMAN_DIR/pods"

mapp() {
  local p="$1" name="$2"
  case "$p" in
    /run/nanna/*) printf '%s' "$C/$name/run/${p#/run/nanna/}" ;;
    /state*) printf '%s' "$V/$(cat "$C/$name/state_volume")${p#/state}" ;;
    /etc/nanna*) printf '%s' "$V/$(cat "$C/$name/config_volume")${p#/etc/nanna}" ;;
    *) printf '%s' "$p" ;;
  esac
}

alive() {
  [ -f "$C/$1/pid" ] || return 1
  local pid
  pid="$(cat "$C/$1/pid")"
  kill -0 "$pid" 2>/dev/null || return 1
  ! grep -q '^[0-9]* ([^)]*) Z' "/proc/$pid/stat" 2>/dev/null
}

launch() {
  local name="$1" d="$C/$1"
  mkdir -p "$d/run"
  rm -f "$d/run/mcp.sock"
  local socket model
  socket="$(mapp "$(cat "$d/socket")" "$name")"
  model="$(cat "$d/model")"
  local -a envs=()
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    local key="${line%%=*}" value="${line#*=}"
    envs+=("$key=$(mapp "$value" "$name")")
  done < "$d/env"
  case "$(cat "$d/mode" 2>/dev/null)" in
    exit) ( false > "$d/log" 2>&1 & echo $! > "$d/pid" ) ;;
    hang) ( sleep 3600 > "$d/log" 2>&1 & echo $! > "$d/pid" ) ;;
    *) ( env "${envs[@]}" HOME="$FAKE_PODMAN_DIR" NANNA_REPOS_DIR="$d/repos" NANNA_MODEL="$model" "$NANNA_BIN" mcp-serve --listen "$socket" > "$d/log" 2>&1 < /dev/null & echo $! > "$d/pid" ) ;;
  esac
}

kill_container() {
  local d="$C/$1"
  if [ -f "$d/pid" ]; then
    kill "$(cat "$d/pid")" 2>/dev/null
    rm -f "$d/pid"
  fi
}

cmd="${1:-}"
[ $# -gt 0 ] && shift
case "$cmd" in
  container)
    [ "$1" = exists ] && [ -d "$C/$2" ] && exit 0
    exit 1 ;;
  pod)
    [ "$1" = exists ] && [ -e "$FAKE_PODMAN_DIR/pods/$2" ] && exit 0
    exit 1 ;;
  volume)
    sub="$1"; shift
    case "$sub" in
      exists) [ -d "$V/$1" ] && exit 0; exit 1 ;;
      ls) for v in "$V"/*; do [ -d "$v" ] && basename "$v"; done; exit 0 ;;
      create) mkdir -p "$V/$1"; exit 0 ;;
      rm) shift; rm -rf "$V/${1:-}"; exit 0 ;;
    esac
    exit 0 ;;
  image)
    [ "$1" = inspect ] && { echo "sha-$4"; exit 0; }
    exit 0 ;;
  inspect)
    shift
    fmt="$1"; name="$2"
    [ -d "$C/$name" ] || { echo "no such container" >&2; exit 125; }
    case "$fmt" in
      *State.Running*) if alive "$name"; then echo true; else echo false; fi ;;
      *Config.Labels*) cat "$C/$name/labels.json" ;;
      *.Image*) cat "$C/$name/image_id" ;;
    esac
    exit 0 ;;
  run)
    name=""; image=""; labels="{}"; sock=""; model=""; envf=""
    while [ $# -gt 0 ]; do
      case "$1" in
        -d|--restart=*) shift ;;
        --name) name="$2"; shift 2 ;;
        --pod) shift 2 ;;
        --label) k="${2%%=*}"; v="${2#*=}"; labels="$(printf '%s' "$labels" | sed "s/}\$/,\"$k\":\"$v\"}/; s/{,/{/")"; shift 2 ;;
        -v) vols="${vols:-}$2"$'\n'; shift 2 ;;
        -e) envf="$envf$2"$'\n'; shift 2 ;;
        -*) shift ;;
        *) image="$1"; shift; break ;;
      esac
    done
    while [ $# -gt 0 ]; do
      case "$1" in
        --listen) sock="$2"; shift 2 ;;
        --model) model="$2"; shift 2 ;;
        *) shift ;;
      esac
    done
    if [ -f "$FAKE_PODMAN_DIR/fail-run" ]; then echo "boom" >&2; exit 125; fi
    if [ -d "$C/$name" ]; then echo "name $name already in use" >&2; exit 125; fi
    d="$C/$name"; mkdir -p "$d"
    printf '%s' "$labels" > "$d/labels.json"
    printf '%s' "$sock" > "$d/socket"; printf '%s' "$model" > "$d/model"
    printf '%s' "$envf" > "$d/env"; printf '%s' "$image" > "$d/image_id"
    printf '%s' "${vols:-}" > "$d/volumes"
    while IFS= read -r spec; do
      [ -n "$spec" ] || continue
      vol="${spec%%:*}"; rest="${spec#*:}"; path="${rest%%:*}"
      mkdir -p "$V/$vol"
      [ "$path" = /state ] && printf '%s' "$vol" > "$d/state_volume"
      [ "$path" = /etc/nanna ] && printf '%s' "$vol" > "$d/config_volume"
      case "$path" in /repos/*) mkdir -p "$d/repos"; ln -sfn "$V/$vol" "$d/repos/${path#/repos/}" ;; esac
    done <<< "${vols:-}"
    [ -f "$FAKE_PODMAN_DIR/mode" ] && cp "$FAKE_PODMAN_DIR/mode" "$d/mode"
    launch "$name"
    if [ -f "$FAKE_PODMAN_DIR/race-once" ]; then rm -f "$FAKE_PODMAN_DIR/race-once"; echo "name already in use" >&2; exit 125; fi
    echo "$name"; exit 0 ;;
  start)
    [ -d "$C/$1" ] || exit 125
    alive "$1" || launch "$1"
    exit 0 ;;
  stop) kill_container "$1"; exit 0 ;;
  rm) shift; name="${1:-}"; [ "$name" = "-f" ] && name="$2"; kill_container "$name"; rm -rf "$C/$name"; exit 0 ;;
  logs) shift 2; tail -n 20 "$C/$1/log" 2>/dev/null; exit 0 ;;
  exec)
    while [ "${1:-}" = "-i" ]; do shift; done
    name="$1"; shift
    alive "$name" || { echo "container $name is not running" >&2; exit 125; }
    if [ "${1:-}" = /bin/nanna ] && [ "${2:-}" = mcp-attach ]; then
      shift 2
      args=()
      while [ $# -gt 0 ]; do
        case "$1" in
          --socket) args+=(--socket "$(mapp "$2" "$name")"); shift 2 ;;
          *) args+=("$1"); shift ;;
        esac
      done
      exec "$NANNA_BIN" mcp-attach "${args[@]}"
    fi
    exit 0 ;;
esac
exit 0
