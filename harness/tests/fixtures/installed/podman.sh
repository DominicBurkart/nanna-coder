#!/bin/sh
S=$PODMAN_STATE
case "$(env)" in *canary-token*) secret=canary ;; *) secret=clean ;; esac
printf '%s %s\n' "$secret" "$*" >>"$S/log"

started() {
  name='' label=''
  previous=''
  for word in "$@"; do
    case "$previous" in
      --name) name=$word ;;
      --label) label=$word ;;
    esac
    previous=$word
  done
  name=${name:-unnamed-$$}
  printf '%s %s\n' "$$" "$label" >"$S/containers/$name"
}

ended() {
  rm -f "$S/containers/$name"
  exit "$1"
}

fails() {
  [ -e "$S/fail-$1" ] || return 1
  echo "$1 failed" >&2
  ended 1
}

hangs() {
  [ -e "$S/hang-$1" ] || return 0
  echo "$1" >>"$S/hanging"
  while :; do sleep 0.1; done
}

build_step() {
  fails "$1"
  hangs "$1"
}

run() {
  started "$@"
  case "$*" in
    *"/bin/nanna dev-image stage"*) build_step stage; echo 0123 ;;
    *"/bin/nanna dev-image exporter-script"*) build_step script; echo 'echo exporter' ;;
    *"/bin/nanna dev-image check"*) build_step check; cat "$S/exported" ;;
    *"/bin/nanna delegate"* | *"/bin/nanna mcp-serve"*)
      if [ -e "$S/refuse-start" ]; then ended 125; fi
      trap '' TERM
      mkdir "$S/channel/$name"
      SESSION=$name CHANNEL=$S/channel/$name sh "$S/task"
      ended $?
      ;;
    *"/bin/nanna "*) ;;
    *" --entrypoint cargo "*)
      words=$*
      echo "checked ${words##* --entrypoint cargo }"
      hangs cargo
      hangs "${words##* }"
      ended 101
      ;;
    *" nix --extra-experimental-features "*) build_step build; cat "$S/store-path" ;;
    *" --entrypoint /tools/var/nanna/skopeo "*) build_step export ;;
    *" tar -C "*) build_step load; echo layout ;;
    *" sh -c "*) build_step tools ;;
  esac
  ended 0
}

execute() {
  [ "$1" = -i ] && shift
  name=$1
  shift
  [ -d "$S/channel/$name" ] && [ -e "$S/containers/$name" ] || exit 125
  if [ "$1" = mkfifo ]; then
    exec mkfifo -m 600 "$S/channel/$name/${4##*/}"
  fi
  script=$(printf '%s' "$3" | sed "s|/run/nanna-dev|$S/channel/$name|g")
  reply=$S/channel/$name/${5##*/}
  case "$3" in
    *"exec cat"*)
      sh -c "$script" &
      reader=$!
      while [ -e "$S/containers/$name" ]; do sleep 0.05; done
      kill -KILL "$reader"
      ;;
    *) exec sh -c "$script" sh "$reply" ;;
  esac
}

remove() {
  [ ! -e "$S/fail-rm" ] || exit 1
  for name in "$@"; do :; done
  read -r pid _ <"$S/containers/$name" || exit 1
  kill -KILL "$pid"
  rm -f "$S/containers/$name"
}

command=$1
shift
case "$command" in
  run | exec | load | pod) ;;
  *) [ ! -e "$S/greedy" ] || cat >/dev/null ;;
esac
case "$command" in
  run) run "$@" ;;
  exec) execute "$@" ;;
  rm | stop) remove "$@" ;;
  wait) while [ -e "$S/containers/$1" ]; do sleep 0.05; done ;;
  ps) grep -l " ${3#label=}\$" "$S"/containers/* 2>/dev/null | sed 's|.*/||' ;;
  info) cat "$S/info" ;;
  load)
    cat >/dev/null
    cat "$S/loaded"
    ;;
  tag) fails tag; printf '%s' "$1" >"$S/images/$(echo "$2" | tr '/:' '__')" ;;
  pod) exit 1 ;;
  container) test -e "$S/containers/$2" ;;
  image)
    [ "$1" = exists ] && exit 0
    cat "$S/images/$(echo "$4" | tr '/:' '__')" 2>/dev/null
    ;;
  volume)
    case "$1" in
      create) fails "volume-${2##*-}"; : >"$S/volumes/$2"; echo "$2" ;;
      exists) test -e "$S/volumes/$2" ;;
      rm) rm "$S/volumes/$2" ;;
    esac
    ;;
esac
