/// Directory inside the container that holds the beat file and the expiry marker.
pub const STATE_DIR: &str = "/run/nanna";

const DEADMAN: &str = r#"(
    shift 3
    exec "$@"
) &
child=$!
ttl=$1
state=$2
grace=$3
tools="${PATH:+$PATH:}/usr/sbin:/usr/bin:/sbin:/bin"
tick=
stop() {
    trap '' TERM INT
    kill "$tick" 2>/dev/null
    kill -TERM "$child" 2>/dev/null
    waited=0
    while kill -0 "$child" 2>/dev/null && [ "$waited" -lt "$grace" ]; do
        PATH=$tools sleep 1 || break
        waited=$((waited + 1))
    done
    kill -KILL "$child" 2>/dev/null
}
consume_beat() {
    [ -e "$state/beat" ] && PATH=$tools rm -f "$state/beat"
}
trap 'stop; exit 143' TERM
trap 'stop; exit 130' INT
idle=0
while :; do
    if ! kill -0 "$child" 2>/dev/null; then
        wait "$child"
        exit $?
    fi
    PATH=$tools sleep 1 &
    tick=$!
    if ! wait "$tick"; then
        echo >"$state/expiring"
        break
    fi
    if consume_beat; then
        idle=0
        continue
    fi
    idle=$((idle + 1))
    if [ "$idle" -lt "$ttl" ]; then
        continue
    fi
    echo >"$state/expiring"
    if consume_beat; then
        PATH=$tools rm -f "$state/expiring"
        idle=0
        continue
    fi
    break
done
echo >"$state/expired"
trap '' TERM INT
kill -TERM "$child" 2>/dev/null
PATH=$tools sleep 1
kill -KILL "$child" 2>/dev/null
exit 124
"#;

const BEAT: &str = r#"echo >"$1/beat" || exit 1
while [ -e "$1/expiring" ] && [ ! -e "$1/expired" ]; do
    PATH="${PATH:+$PATH:}/usr/sbin:/usr/bin:/sbin:/bin" sleep 1 || exit 1
done
if [ -e "$1/expired" ]; then
    echo expired
else
    echo alive
fi
"#;

/// Shell script used as the container entrypoint.
///
/// Arguments are `<ttl-seconds> <state-dir> <grace-seconds> <command...>`. It runs
/// the command and kills it with exit status 124 once `ttl` one-second sleeps pass
/// without a beat. On TERM or INT the command has `grace` seconds before it is killed.
///
/// ```
/// use harness::model_lifecycle::deadman_script;
///
/// assert!(deadman_script().contains("exit 124"));
/// ```
pub fn deadman_script() -> &'static str {
    DEADMAN
}

/// Shell script that records one heartbeat and prints `alive` or `expired`.
///
/// Its only argument is the state directory.
///
/// ```
/// use harness::model_lifecycle::heartbeat_script;
///
/// assert!(heartbeat_script().contains("expired"));
/// ```
pub fn heartbeat_script() -> &'static str {
    BEAT
}
