: "${ROOT:?set ROOT to a working directory outside the repository}"
export ROOT
SCORER=$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")
export SCORER
export DATA=${DATA:-$ROOT/data}
export RUNS=${RUNS:-$ROOT/runs}
export VENV=${VENV:-$ROOT/venv}
export BENCH=${BENCH:-verified}
case $BENCH in
  verified) default_instances="pallets__flask-5014 django__django-15127 sympy__sympy-24443 pytest-dev__pytest-10051 sphinx-doc__sphinx-8593" ;;
  lite) default_instances="" ;;
  *) echo "unknown benchmark $BENCH; known: lite, verified" >&2; exit 2 ;;
esac
export DATASET=${DATASET:-$DATA/swebench_${BENCH}_test.jsonl}
export SOCK=${SOCK:-$ROOT/podman.sock}
export DOCKER_HOST=unix://$SOCK
export HF_HOME=${HF_HOME:-$DATA/hf}
export HF_HUB_DISABLE_TELEMETRY=1
export UV_CACHE_DIR=${UV_CACHE_DIR:-$ROOT/uv-cache}
export INSTANCES=${INSTANCES:-$default_instances}
podman_api() { podman --remote --url "unix://$SOCK" "$@"; }
