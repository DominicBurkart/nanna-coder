#!/usr/bin/env bash
# Nanna Coder one-line installer (Linux + macOS).
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/DominicBurkart/nanna-coder/main/scripts/install.sh | bash
#   curl -fsSL https://raw.githubusercontent.com/DominicBurkart/nanna-coder/main/scripts/install.sh | bash -s -- --skip-model-pull
#
# Flags:
#   --skip-model-pull   Don't pull the Gemma 4 model. Bring up the pod with a
#                       model-less Ollama; you can pull a model later. Used by CI.
#   --no-start          Do everything except start the pod.
#   --registry <url>    Override container registry base (default:
#                       ghcr.io/dominicburkart/nanna-coder; env: NANNA_REGISTRY).
#   --tag <tag>         Image tag to pull (default: latest; env: NANNA_TAG).
#   --model <name>      Ollama model to pull (default: gemma4:e4b; env: NANNA_MODEL).
#   --harness-image <ref>  Use this exact harness image ref (overrides --registry/--tag).
#   --ollama-image <ref>   Use this exact ollama image ref (overrides --registry/--tag).
#   --no-pull           Don't `podman pull` the images. Use already-loaded local images
#                       (e.g. loaded via nix2container's copyToPodman). Used by CI.
#   --dry-run           Print what the installer would do for the detected OS and exit.
#                       Doesn't install anything. Used by CI to validate the script
#                       across platforms without depending on container runtimes.
#   --yes               Don't prompt; assume yes for sudo notices.
#   --no-claude-mcp     Don't register nanna-coder as a Claude Code MCP server even
#                       if a Claude Code config is detected.
#   -h, --help          Show this help.
#
# What this script does (in order):
#   1. Installs Podman if missing (apt / dnf / pacman / zypper / brew). REQUIRES SUDO on Linux.
#   2. On macOS, initializes and starts a Podman machine if needed.
#   3. Pulls prebuilt nanna-coder harness + ollama images from the registry.
#   4. Creates a pod and starts the harness + ollama containers.
#   5. Pulls the Gemma 4 model into the running Ollama container.
#   6. Writes a `nanna` command to ~/.local/bin (env: NANNA_BIN_DIR) that runs
#      the harness image against the current repository, then `nanna init`.
#
# All steps that need sudo print a clear notification first explaining why.
# Build-from-source is available via `nix build .#gemma-container` (see README).

set -euo pipefail

REGISTRY="${NANNA_REGISTRY:-ghcr.io/dominicburkart/nanna-coder}"
TAG="${NANNA_TAG:-latest}"
MODEL="${NANNA_MODEL:-gemma4:e4b}"
HARNESS_IMAGE_OVERRIDE=""
OLLAMA_IMAGE_OVERRIDE=""
SKIP_MODEL_PULL=0
NO_START=0
NO_PULL=0
DRY_RUN=0
ASSUME_YES=0
NO_CLAUDE_MCP=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --skip-model-pull) SKIP_MODEL_PULL=1; shift;;
    --no-start)        NO_START=1; shift;;
    --no-pull)         NO_PULL=1; shift;;
    --dry-run)         DRY_RUN=1; shift;;
    --registry)        REGISTRY="$2"; shift 2;;
    --tag)             TAG="$2"; shift 2;;
    --model)           MODEL="$2"; shift 2;;
    --harness-image)   HARNESS_IMAGE_OVERRIDE="$2"; shift 2;;
    --ollama-image)    OLLAMA_IMAGE_OVERRIDE="$2"; shift 2;;
    --yes|-y)          ASSUME_YES=1; shift;;
    --no-claude-mcp)   NO_CLAUDE_MCP=1; shift;;
    -h|--help)         sed -n '2,32p' "$0" 2>/dev/null || true; exit 0;;
    *) echo "unknown flag: $1" >&2; exit 64;;
  esac
done

HARNESS_IMAGE="${HARNESS_IMAGE_OVERRIDE:-$REGISTRY/harness:$TAG}"
OLLAMA_IMAGE="${OLLAMA_IMAGE_OVERRIDE:-$REGISTRY/ollama:$TAG}"
POD_NAME="nanna-coder-pod"
BIN_DIR="${NANNA_BIN_DIR:-$HOME/.local/bin}"
NANNA_CMD="$BIN_DIR/nanna"
WRAPPER_MARK="nanna_installer_wrapper=1"
WRAPPER_WRITTEN=0

# ---------- helpers ----------

if [[ -t 1 ]]; then
  C_RESET=$'\033[0m'; C_BOLD=$'\033[1m'
  C_GREEN=$'\033[32m'; C_YELLOW=$'\033[33m'; C_RED=$'\033[31m'; C_BLUE=$'\033[34m'
else
  C_RESET=''; C_BOLD=''; C_GREEN=''; C_YELLOW=''; C_RED=''; C_BLUE=''
fi

log()  { printf '%s==>%s %s\n' "$C_BLUE$C_BOLD" "$C_RESET" "$*"; }
ok()   { printf '%s✓%s %s\n'  "$C_GREEN" "$C_RESET" "$*"; }
warn() { printf '%s!%s %s\n'  "$C_YELLOW" "$C_RESET" "$*" >&2; }
die()  { printf '%s✗%s %s\n'  "$C_RED" "$C_RESET" "$*" >&2; exit 1; }

notify_sudo() {
  # The wizard's plan + confirmation already covered the sudo step. Print
  # a short banner so the user knows this is the privileged moment, but
  # don't double-prompt; sudo itself will ask for the password.
  printf '\n%s┌─ sudo step ─────────────────────────────────────%s\n' "$C_YELLOW$C_BOLD" "$C_RESET"
  printf '%s│%s component: %s\n' "$C_YELLOW" "$C_RESET" "$1"
  printf '%s│%s reason:    %s\n' "$C_YELLOW" "$C_RESET" "$2"
  printf '%s└─────────────────────────────────────────────────%s\n\n' "$C_YELLOW" "$C_RESET"
}

have() { command -v "$1" >/dev/null 2>&1; }

is_wsl() { [[ -r /proc/version ]] && grep -qiE 'microsoft|wsl' /proc/version; }

# ---------- OS detection ----------

case "$(uname -s)" in
  Linux*)
    if is_wsl; then
      cat >&2 <<'EOF'
✗ WSL2 (Windows Subsystem for Linux) is not a supported install target for
  scripts/install.sh.

  The bash installer drives podman directly inside the host kernel, but
  WSL2's kernel does not provide the network-namespace bind-mount path
  (/run/netns/) that podman pod creation requires. You will get errors
  such as:
    failed to bind mount ns at /run/netns/...: invalid argument

  Supported Windows install path: run scripts/install.ps1 from a Windows
  PowerShell session, which sets up Podman Desktop / WSL with a
  preconfigured environment. See README for details.
EOF
      die "WSL2 detected; not supported by install.sh"
    fi
    OS=linux ;;
  Darwin*) OS=macos ;;
  *) die "unsupported OS: $(uname -s). Linux and macOS only. (Windows: use scripts/install.ps1)" ;;
esac
ARCH="$(uname -m)"

# ---------- audit / plan / confirm ----------
#
# Before doing anything, inspect the system and tell the user exactly which
# steps will run, which will be skipped (already done), and where sudo will
# kick in. This is the wizard the user sees first; nothing destructive runs
# until they confirm. resolve_image_ref() is defined later but only called
# from audit_system() during execution — fine because audit runs after all
# functions are defined.

port_in_use_by() {
  local port="$1"
  if have ss; then
    ss -ltnp 2>/dev/null | awk -v p=":$port\$" '$4 ~ p' | head -3
  elif have lsof; then
    # lsof exits 1 (not just empty output) when nothing matches, which
    # would otherwise kill the whole script via `x="$(port_in_use_by ...)"`
    # under `set -e` on a clean host with nothing listening.
    lsof -nP -iTCP:"$port" -sTCP:LISTEN 2>/dev/null | tail -n +2 | head -3 || true
  elif have netstat; then
    netstat -an 2>/dev/null | awk -v p="\\.$port\$|:$port\$" '$4 ~ p && /LISTEN/' | head -3
  fi
  return 0
}

detect_pkg_mgr() {
  if [[ "$OS" == macos ]]; then echo brew; return; fi
  for m in apt-get dnf pacman zypper; do have "$m" && { echo "$m"; return; }; done
  echo "(none — manual podman install required)"
}

audit_system() {
  AUDIT_PODMAN=no
  AUDIT_PODMAN_VERSION=""
  AUDIT_MACHINE_RUNNING=no
  AUDIT_POD_EXISTS=no
  AUDIT_PORT_8080_HOLDER=""
  AUDIT_PORT_11434_HOLDER=""
  AUDIT_HARNESS_LOADED=no
  AUDIT_OLLAMA_LOADED=no
  AUDIT_CLAUDE=""

  if have podman; then
    AUDIT_PODMAN=yes
    AUDIT_PODMAN_VERSION="$(podman --version 2>/dev/null | head -1)"
    if [[ "$OS" == macos ]] && [[ "${NANNA_SKIP_PODMAN_MACHINE:-0}" != "1" ]]; then
      podman machine list --format '{{.Running}}' 2>/dev/null | grep -qi true \
        && AUDIT_MACHINE_RUNNING=yes
    fi
    # podman info works only once the machine is up (mac) or the daemon is
    # responsive (linux). Skip pod/image probes silently if it isn't.
    if podman info >/dev/null 2>&1; then
      podman pod exists "$POD_NAME" 2>/dev/null && AUDIT_POD_EXISTS=yes
      if [[ $NO_PULL -eq 1 ]]; then
        # Self-contained: don't depend on resolve_image_ref (defined later).
        for cand in "$HARNESS_IMAGE" "localhost/$HARNESS_IMAGE" "docker.io/library/$HARNESS_IMAGE"; do
          podman image exists "$cand" 2>/dev/null && AUDIT_HARNESS_LOADED=yes && break
        done
        for cand in "$OLLAMA_IMAGE" "localhost/$OLLAMA_IMAGE" "docker.io/library/$OLLAMA_IMAGE"; do
          podman image exists "$cand" 2>/dev/null && AUDIT_OLLAMA_LOADED=yes && break
        done
      fi
    fi
  fi

  AUDIT_PORT_8080_HOLDER="$(port_in_use_by 8080)"
  AUDIT_PORT_11434_HOLDER="$(port_in_use_by 11434)"
  if have claude; then AUDIT_CLAUDE=yes; fi
}

print_plan() {
  printf '\n%sNanna Coder installer%s\n' "$C_BOLD" "$C_RESET"
  printf '  detected:       %s/%s\n' "$OS" "$ARCH"
  printf '  registry:       %s\n' "$REGISTRY"
  printf '  tag:            %s\n' "$TAG"
  printf '  model:          %s%s\n' "$MODEL" \
    "$([[ $SKIP_MODEL_PULL -eq 1 ]] && echo ' (skipped)')"
  printf '  pod name:       %s\n' "$POD_NAME"

  printf '\n%sCurrent state:%s\n' "$C_BOLD" "$C_RESET"
  if [[ "$AUDIT_PODMAN" == yes ]]; then
    printf '  %s✓%s %s\n' "$C_GREEN" "$C_RESET" "$AUDIT_PODMAN_VERSION"
  else
    printf '  %s✗%s podman: not installed\n' "$C_RED" "$C_RESET"
  fi
  if [[ "$OS" == macos && "${NANNA_SKIP_PODMAN_MACHINE:-0}" != "1" ]]; then
    if [[ "$AUDIT_MACHINE_RUNNING" == yes ]]; then
      printf '  %s✓%s podman machine: running\n' "$C_GREEN" "$C_RESET"
    elif [[ "$AUDIT_PODMAN" == yes ]]; then
      printf '  %s✗%s podman machine: not running\n' "$C_RED" "$C_RESET"
    fi
  fi
  if [[ "$AUDIT_POD_EXISTS" == yes ]]; then
    printf '  %s!%s existing pod %s detected (will be replaced for a clean start)\n' \
      "$C_YELLOW" "$C_RESET" "$POD_NAME"
  fi
  if [[ -n "$AUDIT_PORT_8080_HOLDER" && "$AUDIT_POD_EXISTS" != yes ]]; then
    printf '  %s!%s port 8080 in use by another process:\n' "$C_YELLOW" "$C_RESET"
    printf '%s\n' "$AUDIT_PORT_8080_HOLDER" | sed 's/^/      /'
  fi
  if [[ -n "$AUDIT_PORT_11434_HOLDER" && "$AUDIT_POD_EXISTS" != yes ]]; then
    printf '  %s!%s port 11434 in use by another process:\n' "$C_YELLOW" "$C_RESET"
    printf '%s\n' "$AUDIT_PORT_11434_HOLDER" | sed 's/^/      /'
  fi
  if [[ $NO_PULL -eq 1 ]]; then
    if [[ "$AUDIT_HARNESS_LOADED" == yes ]]; then
      printf '  %s✓%s harness image already loaded locally\n' "$C_GREEN" "$C_RESET"
    fi
    if [[ "$AUDIT_OLLAMA_LOADED" == yes ]]; then
      printf '  %s✓%s ollama image already loaded locally\n' "$C_GREEN" "$C_RESET"
    fi
  fi
  if [[ -n "$AUDIT_CLAUDE" ]]; then
    if [[ $NO_CLAUDE_MCP -eq 1 ]]; then
      printf '  %si%s Claude Code found (skipping auto-MCP registration: --no-claude-mcp)\n' \
        "$C_BLUE" "$C_RESET"
    else
      printf '  %s✓%s Claude Code found (will register nanna-coder as MCP server)\n' \
        "$C_GREEN" "$C_RESET"
    fi
  fi

  printf '\n%sPlan:%s\n' "$C_BOLD" "$C_RESET"
  local n=1 sudo_needed=0
  if [[ "$AUDIT_PODMAN" != yes ]]; then
    local pm; pm="$(detect_pkg_mgr)"
    if [[ "$OS" == linux ]]; then
      printf '  %d. Install podman via %s   %s(REQUIRES SUDO)%s\n' \
        "$n" "$pm" "$C_YELLOW$C_BOLD" "$C_RESET"
      sudo_needed=1
    else
      printf '  %d. Install podman via %s\n' "$n" "$pm"
    fi
    n=$((n+1))
  else
    printf '  %s·%s podman already installed — skipping install\n' "$C_BLUE" "$C_RESET"
  fi
  if [[ "$OS" == macos && "${NANNA_SKIP_PODMAN_MACHINE:-0}" != "1" ]]; then
    if [[ "$AUDIT_MACHINE_RUNNING" != yes ]]; then
      printf '  %d. Init/start podman machine\n' "$n"; n=$((n+1))
    else
      printf '  %s·%s podman machine already running — skipping\n' "$C_BLUE" "$C_RESET"
    fi
  fi
  if [[ $NO_PULL -eq 1 ]]; then
    if [[ "$AUDIT_HARNESS_LOADED" == yes && "$AUDIT_OLLAMA_LOADED" == yes ]]; then
      printf '  %s·%s images already loaded (--no-pull) — skipping pull\n' "$C_BLUE" "$C_RESET"
    else
      printf '  %d. Resolve already-loaded images (--no-pull set)\n' "$n"; n=$((n+1))
    fi
  else
    printf '  %d. Pull harness + ollama images from %s\n' "$n" "$REGISTRY"; n=$((n+1))
  fi
  if [[ $NO_START -eq 0 ]]; then
    if [[ "$AUDIT_POD_EXISTS" == yes ]]; then
      printf '  %d. Stop and remove existing %s, recreate publishing :8080 and :11434\n' \
        "$n" "$POD_NAME"
    else
      printf '  %d. Create pod %s publishing :8080 and :11434\n' "$n" "$POD_NAME"
    fi
    n=$((n+1))
    printf '  %d. Run ollama-service inside the pod\n' "$n"; n=$((n+1))
    printf '  %d. Wait for ollama API at http://localhost:11434/api/tags (120s timeout)\n' "$n"; n=$((n+1))
    if [[ $SKIP_MODEL_PULL -eq 0 ]]; then
      printf '  %d. Pull model %s (multi-GB, the slow step)\n' "$n" "$MODEL"; n=$((n+1))
    fi
    if [[ -n "$AUDIT_CLAUDE" && $NO_CLAUDE_MCP -eq 0 ]]; then
      printf '  %d. Register nanna-coder as a Claude Code MCP server\n' "$n"; n=$((n+1))
    fi
  else
    printf '  %s·%s --no-start: skipping pod bring-up\n' "$C_BLUE" "$C_RESET"
  fi

  if [[ $sudo_needed -eq 1 ]]; then
    printf '\n  %sNote:%s the install step needs sudo. The shell will prompt for your password before the privileged command runs.\n' \
      "$C_YELLOW$C_BOLD" "$C_RESET"
  fi

  printf '  %s·%s write the nanna command to %s and run nanna init\n' "$C_BLUE" "$C_RESET" "$NANNA_CMD"

  printf '\n%sIdempotency:%s re-running this script is safe — it skips any step\n' \
    "$C_BOLD" "$C_RESET"
  printf '  already complete and replaces an existing %s for a clean restart.\n' "$POD_NAME"
}

preflight_port_check() {
  # If our pod already exists, tear it down FIRST so its containers
  # release any ports they hold. Then probe ports — anything still
  # listening is a real conflict from a process outside our pod.
  # Previously start_pod() did the cleanup, but that meant the audit's
  # port probe ran while our stale pod's containers were still bound,
  # masking conflicts from other processes (e.g. a host ollama on
  # :11434).
  if [[ "$AUDIT_POD_EXISTS" == yes ]]; then
    log "removing existing $POD_NAME so its ports are released before the conflict check..."
    podman pod stop "$POD_NAME" >/dev/null 2>&1 || true
    podman pod rm   "$POD_NAME" >/dev/null 2>&1 || true
    AUDIT_POD_EXISTS=no
    # Give the kernel a moment to release the listening sockets after
    # pasta exits. Without this, the re-probe can race and miss a still-
    # transitioning port.
    sleep 1
    AUDIT_PORT_8080_HOLDER="$(port_in_use_by 8080)"
    AUDIT_PORT_11434_HOLDER="$(port_in_use_by 11434)"
  fi

  local conflict=0 holder
  for spec in "8080:AUDIT_PORT_8080_HOLDER" "11434:AUDIT_PORT_11434_HOLDER"; do
    local port="${spec%%:*}" var="${spec##*:}"
    holder="${!var}"
    [[ -z "$holder" ]] && continue
    warn "port $port is held by another process:"
    printf '%s\n' "$holder" | sed 's/^/    /' >&2
    conflict=1
  done
  [[ $conflict -eq 0 ]] && return 0
  cat >&2 <<EOF

${C_RED}${C_BOLD}✗ port conflict on 8080 and/or 11434${C_RESET}

Free the port(s) and re-run. Common culprits:
  - host ollama on 11434:
      Linux:  sudo systemctl stop ollama
      macOS:  pkill ollama   (or brew services stop ollama)
  - another pod publishing the same ports:
      podman ps -a | grep -E '8080|11434'
  - an orphaned process holding the port:
      Linux:  ss -ltnp | grep -E ':8080|:11434'
      macOS:  lsof -iTCP:11434 -sTCP:LISTEN
EOF
  exit 1
}

confirm_plan() {
  if [[ $ASSUME_YES -eq 1 ]]; then
    log "--yes set: proceeding without prompt"
    return 0
  fi
  if [[ ! -t 0 ]]; then
    log "non-interactive (no tty): proceeding"
    return 0
  fi
  printf '\n'
  read -r -p "Proceed with the plan above? [Y/n] " ans
  case "$ans" in N|n|no|No) die "aborted by user" ;; esac
}

register_claude_mcp() {
  [[ -z "$AUDIT_CLAUDE" ]] && return 0
  if [[ $NO_CLAUDE_MCP -eq 1 ]]; then
    log "skipping Claude MCP registration (--no-claude-mcp)"
    return 0
  fi
  if [[ $WRAPPER_WRITTEN -ne 1 ]]; then
    warn "no nanna command was written; skipping Claude Code MCP registration."
    return 0
  fi
  claude mcp remove --scope user nanna-coder </dev/null >/dev/null 2>&1 || true
  if claude mcp add --scope user nanna-coder -- "$NANNA_CMD" mcp-serve --model "$MODEL" </dev/null; then
    ok "registered nanna-coder as a Claude Code MCP server"
  else
    warn "claude mcp add failed; register it yourself:"
    warn "  claude mcp add --scope user nanna-coder -- $NANNA_CMD mcp-serve --model $MODEL"
  fi
}

audit_system
print_plan

if [[ $DRY_RUN -eq 1 ]]; then
  printf '\n%s--dry-run set: nothing executed.%s\n' "$C_YELLOW$C_BOLD" "$C_RESET"
  exit 0
fi

confirm_plan
if [[ $NO_START -eq 0 ]]; then
  preflight_port_check
fi

# ---------- 1. podman ----------

install_podman_linux() {
  if have apt-get; then
    notify_sudo "Podman" "Installing podman via apt-get. Podman runs the model + harness containers."
    sudo apt-get update -y
    sudo apt-get install -y podman
  elif have dnf; then
    notify_sudo "Podman" "Installing podman via dnf."
    sudo dnf install -y podman
  elif have pacman; then
    notify_sudo "Podman" "Installing podman via pacman."
    sudo pacman -Sy --noconfirm podman
  elif have zypper; then
    notify_sudo "Podman" "Installing podman via zypper."
    sudo zypper install -y podman
  else
    die "no supported package manager found (apt-get/dnf/pacman/zypper). Install podman manually then re-run."
  fi
}

install_podman_macos() {
  if ! have brew; then
    die "Homebrew not found. Install from https://brew.sh and re-run, or install podman manually."
  fi
  log "installing podman via brew (no sudo needed)..."
  brew install podman
}

wants_libkrun_macos() {
  # install.sh itself never picks a provider -- podman decides, and
  # Homebrew's podman formula defaults that decision to applehv, not
  # libkrun (homebrew-core#291552 was resolved by reverting podman's
  # own libkrun-default change, not by bundling krunkit). So only
  # install krunkit when the caller has actually opted into libkrun,
  # explicitly or via an existing machine already configured that way.
  [[ "${CONTAINERS_MACHINE_PROVIDER:-}" == libkrun ]] && return 0
  podman machine list --format '{{.VMType}}' 2>/dev/null | grep -qx libkrun
}

ensure_krunkit_macos() {
  if have krunkit; then
    return
  fi
  log "installing krunkit via brew (for the libkrun machine provider)..."
  brew tap libkrun/krun
  brew trust libkrun/krun || true
  brew install krunkit
}

new_machine_memory_mib() {
  local want=10240 bytes room
  bytes="$(sysctl -n hw.memsize 2>/dev/null || true)"
  if [[ "$bytes" =~ ^[0-9]+$ ]]; then
    room=$((bytes / 1048576 - 2048))
    if [[ $room -lt $want ]]; then want=$room; fi
    if [[ $want -lt 2048 ]]; then want=2048; fi
  fi
  echo "$want"
}

require_machine_memory_for_model() {
  [[ $NO_START -eq 0 && $SKIP_MODEL_PULL -eq 0 && "$MODEL" == gemma4:e4b ]] || return 0
  local mib
  mib="$(podman machine inspect --format '{{.Resources.Memory}}' 2>/dev/null | head -1 || true)"
  [[ "$mib" =~ ^[0-9]+$ ]] || return 0
  [[ $mib -lt 8192 ]] || return 0
  die "the podman machine has $mib MiB of memory; $MODEL needs at least 8192 MiB.
Give it more, then re-run:
  podman machine stop; podman machine set --memory 10240; podman machine start
On a Mac too small for that, re-run with --model <smaller model> or --skip-model-pull."
}

ensure_podman_machine_macos() {
  if ! podman machine list --format '{{.Name}}' 2>/dev/null | grep -q .; then
    log "initializing podman machine (this can take a few minutes)..."
    podman machine init --memory "$(new_machine_memory_mib)"
  fi
  if ! podman machine list --format '{{.Running}}' 2>/dev/null | grep -qi true; then
    log "starting podman machine..."
    podman machine start
  fi
}

if have podman; then
  ok "podman already installed: $(podman --version)"
else
  if [[ "$OS" == linux ]]; then install_podman_linux; else install_podman_macos; fi
  have podman || die "podman install reported success but \`podman\` not on PATH"
  ok "podman installed: $(podman --version)"
fi

if [[ "$OS" == macos ]]; then
  if [[ "${NANNA_SKIP_PODMAN_MACHINE:-0}" == "1" ]]; then
    warn "NANNA_SKIP_PODMAN_MACHINE=1: not touching podman machine (caller manages the VM, e.g. colima)."
  else
    if [[ "$ARCH" == arm64 || "$ARCH" == aarch64 ]] && wants_libkrun_macos; then
      ensure_krunkit_macos
    fi
    ensure_podman_machine_macos
    require_machine_memory_for_model
  fi
fi

# Sanity: podman is responsive.
if ! podman info >/dev/null 2>&1; then
  die "podman is installed but not responsive. Try: podman machine start (macOS) or starting the podman service (Linux)."
fi

# ---------- 2. pull images ----------

# `podman image exists <ref>` is an exact-match check, but `podman load` of a
# docker-archive often stores short-name images with a `localhost/` prefix and
# `podman run`/`podman tag` may reject bare refs under enforcing short-name
# resolution. Resolve a user-supplied ref to whatever podman actually has it
# stored as, so downstream `podman run` uses the canonical ref.
resolve_image_ref() {
  local ref="$1" candidate
  for candidate in "$ref" "localhost/$ref" "docker.io/library/$ref"; do
    if podman image exists "$candidate" 2>/dev/null; then
      echo "$candidate"
      return 0
    fi
  done
  candidate=$(podman images --format '{{.Repository}}:{{.Tag}}' \
    | grep -E "(^|/)${ref//\//\\/}\$" | head -1)
  if [[ -n "$candidate" ]]; then
    echo "$candidate"
    return 0
  fi
  return 1
}

if [[ $NO_PULL -eq 1 ]]; then
  warn "--no-pull set: skipping podman pull. Expecting images already loaded:"
  warn "  $HARNESS_IMAGE"
  warn "  $OLLAMA_IMAGE"
  if HARNESS_RESOLVED=$(resolve_image_ref "$HARNESS_IMAGE"); then
    [[ "$HARNESS_RESOLVED" == "$HARNESS_IMAGE" ]] || \
      log "harness image resolved: $HARNESS_IMAGE -> $HARNESS_RESOLVED"
    HARNESS_IMAGE="$HARNESS_RESOLVED"
  else
    podman images >&2 || true
    die "harness image $HARNESS_IMAGE not loaded locally and --no-pull was set."
  fi
  if OLLAMA_RESOLVED=$(resolve_image_ref "$OLLAMA_IMAGE"); then
    [[ "$OLLAMA_RESOLVED" == "$OLLAMA_IMAGE" ]] || \
      log "ollama image resolved: $OLLAMA_IMAGE -> $OLLAMA_RESOLVED"
    OLLAMA_IMAGE="$OLLAMA_RESOLVED"
  else
    podman images >&2 || true
    die "ollama image $OLLAMA_IMAGE not loaded locally and --no-pull was set."
  fi
else
  log "pulling $HARNESS_IMAGE"
  podman pull "$HARNESS_IMAGE" \
    || die "failed to pull $HARNESS_IMAGE. The image may be private; run \`podman login ghcr.io\` and re-run, or override with --registry."

  log "pulling $OLLAMA_IMAGE"
  podman pull "$OLLAMA_IMAGE" || die "failed to pull $OLLAMA_IMAGE."

  ok "images pulled"
fi

# ---------- 3. start pod ----------

start_pod() {
  # preflight_port_check() only sees an existing pod when podman was already
  # responsive during the audit, so check again now that it is.
  if podman pod exists "$POD_NAME" 2>/dev/null; then
    podman pod stop "$POD_NAME" >/dev/null 2>&1 || true
    podman pod rm "$POD_NAME" >/dev/null
  fi
  log "creating pod $POD_NAME (ports 8080, 11434)..."
  podman pod create --name "$POD_NAME" -p 8080:8080 -p 11434:11434

  log "starting ollama-service..."
  podman run -d --pod "$POD_NAME" --name ollama-service \
    -v ollama-data:/root/.ollama "$OLLAMA_IMAGE"
}

dump_ollama_logs() {
  printf '%s┌─ podman logs ollama-service (last 50 lines) ─────%s\n' "$C_YELLOW$C_BOLD" "$C_RESET" >&2
  podman logs --tail 50 ollama-service 2>&1 | sed 's/^/    /' >&2 || true
  printf '%s└──────────────────────────────────────────────────%s\n' "$C_YELLOW" "$C_RESET" >&2
}

wait_for_ollama() {
  local i=0 status
  log "waiting for ollama API to come up..."
  until curl -fsS --max-time 2 http://localhost:11434/api/tags >/dev/null 2>&1; do
    # Detect crashloop early: if the container has already exited,
    # waiting another 120s won't help. Surface the logs immediately.
    status=$(podman inspect ollama-service --format '{{.State.Status}}' 2>/dev/null || echo "missing")
    if [[ "$status" == "exited" || "$status" == "missing" ]]; then
      dump_ollama_logs
      die "ollama-service container exited (status=$status). Container did not stay running long enough to serve. Common cause: image config bug — e.g. ollama panics with 'panic: \$HOME is not defined' if HOME is missing from the container Env (fixed in PR #321; if you pulled from ghcr.io you may have an older image — try \`podman pull --policy=always\` or rebuild locally + use --no-pull)."
    fi
    i=$((i + 1))
    if [[ $i -gt 60 ]]; then
      dump_ollama_logs
      die "ollama did not become ready within 120s (container is $status). See logs above."
    fi
    sleep 2
  done
  ok "ollama API is up"
}

pull_model() {
  log "pulling model $MODEL into the running ollama container (this is the multi-GB step)..."
  podman exec ollama-service ollama pull "$MODEL"
  ok "model $MODEL ready"
}

install_wrapper() {
  if [[ -e "$NANNA_CMD" ]] && ! grep -qs "$WRAPPER_MARK" "$NANNA_CMD"; then
    warn "$NANNA_CMD exists and was not written by this installer; leaving it."
    warn "to install elsewhere: re-run with NANNA_BIN_DIR=<directory>"
    return 0
  fi
  mkdir -p "$BIN_DIR"
  {
    printf '#!/usr/bin/env bash\nset -euo pipefail\n%s\n' "$WRAPPER_MARK"
    printf 'image=%q\npod=%q\ndefault_model=%q\n' "$HARNESS_IMAGE" "$POD_NAME" "$MODEL"
    local manage_machine=0
    if [[ "$OS" == macos && "${NANNA_SKIP_PODMAN_MACHINE:-0}" != "1" ]]; then
      manage_machine=1
    fi
    printf 'os=%q\nmanage_machine=%q\npodman_dir=%q\n' \
      "$OS" "$manage_machine" "$(dirname "$(command -v podman)")"
    cat <<'WRAPPER'

config=${NANNA_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/nanna}
state=$HOME/.local/state/nanna
data=${XDG_DATA_HOME:-$HOME/.local/share}

command -v podman >/dev/null 2>&1 || PATH="$PATH:$podman_dir"
if [[ $manage_machine == 1 ]] && ! podman info >/dev/null 2>&1; then
  podman machine start </dev/null >&2
fi

builder=docker.io/nixos/nix@sha256:b49cb33f3a7e5cf3933ad8774529de0e3807ec5cf54987aa7ccdfb49f2fc55ed
session=
dev=()
dev_commit=
dev_common=
dev_repository=
dev_image=
slots=0
busy=()
unlimited="podman here cannot limit a rootless container's memory and processes"
local_only=()
[[ $os == macos ]] || local_only=(--env-host=false)

say() {
  printf 'nanna: %s\n' "$*" >&2
}

digest() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum; else shasum -a 256; fi | cut -c "1-$1"
}

option() {
  local long=$1 short=$2 value=$3 previous='' arg
  shift 3
  for arg in "$@"; do
    case "$previous" in "$long" | "$short") value=$arg ;; esac
    case "$arg" in
      "$long="*) value=${arg#*=} ;;
      "$short"?*)
        value=${arg#"$short"}
        value=${value#=}
        ;;
    esac
    previous=$arg
  done
  printf '%s' "$value"
}

identify_repository() {
  dev_common=$(git -C "$1" rev-parse --git-common-dir) || return 1
  dev_common=$(unset CDPATH && cd -- "$1" && cd -- "$dev_common" && pwd -P) || return 1
  dev_repository=$(printf '%s' "$dev_common" | digest 16) || return 1
}

identify() {
  case "$2" in -*) return 1 ;; esac
  dev_commit=$(git -C "$1" rev-parse --verify --quiet "$2^{commit}") || return 1
  identify_repository "$1" || return 1
  dev_image=localhost/nanna-dev/$dev_repository:$dev_commit
}

image_id() {
  local id
  id=$(podman image inspect --format '{{.Id}}' "$1" 2>/dev/null) || return 1
  [[ $id =~ ^[0-9a-f]{64}$ ]] || return 1
  printf '%s' "$id"
}

name_session() {
  session=nanna-dev-$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')
}

drop_secrets() {
  local name
  unset GITHUB_TOKEN
  for name in "${!NANNA_@}"; do unset "$name"; done
}

remove_containers() {
  local id
  podman ps -aq --filter "label=nanna.session=$session" 2>/dev/null | while IFS= read -r id; do
    podman rm -f -t 0 "$id" >/dev/null 2>&1 || true
  done || true
}

remove_volume() {
  local tries=0
  while podman volume exists "$1" 2>/dev/null; do
    podman volume rm "$1" >/dev/null 2>&1 && return 0
    tries=$((tries + 1))
    [[ $tries -lt 50 ]] || return 1
    sleep 0.2
  done
}

step() {
  local name=$1
  shift
  podman run --rm --name "$session-$name" --label "nanna.session=$session" \
    --http-proxy=false ${local_only[@]+"${local_only[@]}"} \
    --security-opt no-new-privileges "$@" </dev/null
}

build_dev_image() {
  local script tools store path id loaded
  step stage --network=none --cap-drop=all --security-opt label=disable \
    -v "$dev_common:/repository:ro" -v "$session-src:/stage" "$image" \
    /bin/nanna dev-image stage --repo-path /repository --commit "$dev_commit" \
    --into /stage/src >/dev/null || return 1
  script=$(step script --network=none --cap-drop=all "$image" \
    /bin/nanna dev-image exporter-script) || return 1
  tools=nanna-dev-image-tools-$(printf '%s%s' "$builder" "$script" | digest 16)
  store=nanna-dev-image-nix-$(printf '%s' "$builder" | digest 12)-$dev_repository
  say "building the dev container of ${dev_commit:0:12}; a first build downloads a toolchain"
  step tools -v "$tools:/nix" "$builder" sh -c "$script" >&2 || return 1
  path=$(step build -v "$store:/nix" -v "$session-src:/stage:ro" "$builder" \
    nix --extra-experimental-features 'nix-command flakes' --option sandbox false \
    --option build-users-group nixbld --option accept-flake-config false \
    build 'path:/stage/src#devContainerImage' --no-write-lock-file --print-out-paths --no-link) || return 1
  if ! [[ $path =~ ^/nix/store/[0-9a-z]{32}-[A-Za-z0-9+._?=-]+$ ]]; then
    say "the build did not print one store path"
    return 1
  fi
  step export --network=none --read-only --cap-drop=all \
    -v "$tools:/tools:ro" -v "$store:/nix:ro" -v "$session-out:/out" \
    --entrypoint /tools/var/nanna/skopeo "$builder" \
    --insecure-policy copy "nix:$path" oci:/out/image >&2 || return 1
  id=$(step check --network=none --cap-drop=all -v "$session-out:/out:ro" "$image" \
    /bin/nanna dev-image check /out/image) || return 1
  if ! [[ $id =~ ^[0-9a-f]{64}$ ]]; then
    say "the exported image has no usable ID"
    return 1
  fi
  loaded=$(step load --network=none -v "$session-out:/out:ro" "$builder" \
    tar -C /out/image -c . | podman load -q) || return 1
  if [[ ${loaded##*:} != "$id" ]]; then
    say "podman loaded $loaded, expected $id"
    return 1
  fi
  podman tag "$id" "$dev_image" || return 1
  say "tagged $dev_image"
  printf '%s\n' "$id"
}

end_build() {
  local tries=0
  trap '' HUP INT TERM
  if [[ -n $1 ]]; then
    kill -TERM -- "-$1" 2>/dev/null || true
    while kill -0 -- "-$1" 2>/dev/null; do
      remove_containers
      tries=$((tries + 1))
      [[ $tries -lt 50 ]] || kill -KILL -- "-$1" 2>/dev/null || true
      sleep 0.2
    done
  fi
  remove_containers
  remove_volume "$session-src" || say "could not remove the volume $session-src"
  remove_volume "$session-out" || say "could not remove the volume $session-out"
}

build_command() {
  local commit='' repo=$PWD id building='' status=0
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --commit=*) commit=${1#*=} ;;
      --repo-path=*) repo=${1#*=} ;;
      --commit | --repo-path)
        [[ $# -ge 2 ]] || return 0
        if [[ $1 == --commit ]]; then commit=$2; else repo=$2; fi
        shift
        ;;
      *) return 0 ;;
    esac
    shift
  done
  [[ -n $commit ]] || return 0
  drop_secrets
  if ! identify "$repo" "$commit"; then
    say "no commit $commit in $repo"
    exit 1
  fi
  if id=$(image_id "$dev_image"); then
    say "already built: $dev_image"
    printf '%s\n' "$id"
    exit 0
  fi
  name_session
  trap 'end_build "$building"; exit 129' HUP
  trap 'end_build "$building"; exit 130' INT
  trap 'end_build "$building"; exit 143' TERM
  if ! podman volume create "$session-src" >/dev/null || ! podman volume create "$session-out" >/dev/null; then
    end_build ""
    exit 1
  fi
  set -m
  build_dev_image </dev/null &
  building=$!
  set +m
  wait "$building" || status=$?
  end_build ""
  if [[ $status != 0 ]]; then
    say "could not build the dev container of $commit"
    exit 1
  fi
  exit 0
}

if [[ ${1-} == dev-image && ${2-} == build ]]; then
  build_command "${@:3}"
fi

session_exists() {
  local status=0
  podman container exists "$session" 2>/dev/null || status=$?
  [[ $status == 0 ]] || { [[ $status != 1 ]] && kill -0 "$$" 2>/dev/null; }
}

refuse() {
  refused=$((refused + 1))
  [[ $refused -gt 100 ]] || echo "$session: refused a malformed request"
}

reply() {
  printf 'exit %s\n%s\n' "$1" "$2" | podman exec -i "$session" /bin/sh -c \
    'cat >"$1.part" && mv "$1.part" "$1"' sh "/run/nanna-dev/reply-$id" >/dev/null 2>&1 || true
}

run_cargo() {
  local code=0 out cargo
  case "$verb" in
    cargo-build-release) cargo=(build --release) ;;
    *) cargo=("${verb#cargo-}") ;;
  esac
  [[ $package == - ]] || cargo+=(--package "$package")
  [[ $verb != cargo-test || $filter == - ]] || cargo+=("$filter")
  out=$(
    podman run --rm --name "$name" --label "nanna.session=$session" \
      --pull=never --network=none --http-proxy=false ${local_only[@]+"${local_only[@]}"} \
      --userns=keep-id --cap-drop=all --security-opt no-new-privileges \
      --pids-limit=4096 --memory=8g --memory-swap=8g --timeout=1800 \
      --image-volume=ignore --tmpfs /tmp:rw,mode=1777 \
      -v "$volume:/workspace:O" -w /workspace/tree -e HOME=/tmp -e CARGO_NET_OFFLINE=true \
      --entrypoint cargo "$from" "${cargo[@]}" 2>&1 </dev/null | tail -c 65536 | tr -d '\000'
    exit "${PIPESTATUS[0]}"
  ) || code=$?
  reply "$code" "$out"
}

container_absent() {
  local status=0
  podman container exists "$1" 2>/dev/null || status=$?
  [[ $status == 1 ]]
}

stop_check() {
  local pid=${busy[$slot]-} tries=0
  until { [[ -z $pid ]] || ! kill -0 "$pid" 2>/dev/null; } && container_absent "$name"; do
    tries=$((tries + 1))
    if [[ $tries -ge 100 ]]; then
      reply 1 "the check in slot $slot did not stop"
      return 0
    fi
    podman rm -f -t 0 "$name" >/dev/null 2>&1 || true
    sleep 0.1
  done
  busy[slot]=
  reply 0 ""
}

answer_slot() {
  if [[ -z $slot || $slot -ge $slots ]]; then
    refuse
    return 0
  fi
  name=$session-$slot-check
  volume=$session-$slot
  if [[ $verb == stop ]]; then
    stop_check
    return 0
  fi
  if ! from=$(image_id "localhost/nanna-dev/$dev_repository:$commit"); then
    if [[ $verb == image ]]; then reply 1 ""; else reply 125 "the dev container image is gone"; fi
    return 0
  fi
  if [[ $verb == image ]]; then
    reply 0 ""
    return 0
  fi
  [[ -z ${busy[$slot]-} ]] || wait "${busy[$slot]}" 2>/dev/null || true
  run_cargo </dev/null &
  busy[slot]=$!
}

answer() {
  local id verb package filter slot commit
  local from=$dev_image volume=$session name=$session-check
  local request='^([0-9a-f]{32}) (cargo-check|cargo-build|cargo-build-release|cargo-test|image|stop) (-|[A-Za-z0-9_][A-Za-z0-9_-]{0,63}) (-|[A-Za-z0-9_][A-Za-z0-9_:]{0,99})( (0|[1-9][0-9]?) ([0-9a-f]{40}))?$'
  if ! [[ $1 =~ $request ]]; then
    refuse
    return 0
  fi
  id=${BASH_REMATCH[1]}
  verb=${BASH_REMATCH[2]}
  package=${BASH_REMATCH[3]}
  filter=${BASH_REMATCH[4]}
  slot=${BASH_REMATCH[6]-}
  commit=${BASH_REMATCH[7]-}
  if [[ $slots != 0 ]]; then
    answer_slot
  elif [[ -n $slot || $verb != cargo-* ]]; then
    refuse
  else
    run_cargo
  fi
}

answer_requests() {
  local line refused=0 longest=256
  [[ $slots == 0 ]] || longest=300
  while session_exists; do
    while IFS= read -r -n "$longest" line; do
      session_exists || break
      answer "$line"
    done < <(podman exec "$session" /bin/sh -c 'exec cat <>/run/nanna-dev/requests' 2>/dev/null)
    sleep 0.5
  done
  wait
}

outlive_server() {
  local tries=0 seconds=0
  while kill -0 "$$" 2>/dev/null; do
    sleep 1
    seconds=$((seconds + 1))
    [[ $((seconds % 10)) != 0 ]] || session_exists || return 0
  done
  while session_exists && [[ $tries -lt 50 ]]; do
    tries=$((tries + 1))
    sleep 0.2
  done
  while session_exists; do
    podman stop -t 10 "$session" >/dev/null 2>&1 || true
    podman rm -f -t 0 "$session" >/dev/null 2>&1 || true
    sleep 0.2
  done
}

remove_session_volumes() {
  local slot=0
  if [[ $slots == 0 ]]; then
    remove_volume "$session" || echo "$session: could not remove the volume"
  fi
  while [[ $slot -lt $slots ]]; do
    remove_volume "$session-$slot" || echo "$session: could not remove the volume of slot $slot"
    slot=$((slot + 1))
  done
}

serve_checks() {
  local tries=0 answering
  trap '' HUP INT TERM
  drop_secrets
  export LC_ALL=C
  until podman exec "$session" mkfifo -m 600 /run/nanna-dev/requests 2>/dev/null; do
    tries=$((tries + 1))
    if [[ $tries -ge 1200 ]] || ! kill -0 "$$" 2>/dev/null; then break; fi
    sleep 0.5
  done
  answer_requests &
  answering=$!
  [[ $slots == 0 ]] || outlive_server
  while session_exists; do
    podman wait "$session" >/dev/null 2>&1 || true
    sleep 0.2
  done
  while kill -0 "$answering" 2>/dev/null; do
    remove_containers
    sleep 0.2
  done
  remove_containers
  remove_session_volumes
  [[ -s $log ]] || rm -f "$log"
}

podman_limits() {
  local host
  host=$(podman info --format '{{.Host.Security.Rootless}} {{.Host.CgroupControllers}}' 2>/dev/null) || host=
  case "$host" in
    "true "*memory*pids* | "true "*pids*memory*) ;;
    *) return 1 ;;
  esac
}

offer_checks() {
  local repo revision id log hint
  repo=$(option --repo-path -r "$PWD" "$@")
  revision=$(option --branch -b HEAD "$@")
  dev=(-e NANNA_DEV_CHECK_COMMIT=)
  identify "$repo" "$revision" || return 0
  git -C "$repo" cat-file -e "$dev_commit:flake.nix" 2>/dev/null || return 0
  git -C "$repo" cat-file -e "$dev_commit:.devcontainer" 2>/dev/null || return 0
  if ! id=$(image_id "$dev_image"); then
    hint=$(printf 'nanna dev-image build --commit %q' "$revision")
    [[ $repo == "$PWD" ]] || hint="$hint $(printf -- '--repo-path %q' "$repo")"
    say "commit ${dev_commit:0:12} has no dev container image, so this task has no cargo tools."
    say "to build one: $hint"
    return 0
  fi
  if ! podman_limits; then
    say "$unlimited, so this task has no cargo tools."
    return 0
  fi
  dev_image=$id
  name_session
  log=$(mktemp "${TMPDIR:-/tmp}/nanna-dev-check.XXXXXX")
  if ! podman volume create "$session" >/dev/null; then
    rm -f "$log"
    exit 1
  fi
  dev=(--name "$session" -v "$session:/nanna-dev/$session" --tmpfs /run/nanna-dev
    -e "NANNA_DEV_CHECK_COMMIT=$dev_commit" -e NANNA_DEV_CHECK_CHANNEL=/run/nanna-dev
    -e "NANNA_DEV_CHECK_WORKTREE=/nanna-dev/$session/tree")
  serve_checks </dev/null >"$log" 2>&1 &
}

offer_slots() {
  local wanted log slot=0
  dev=(-e NANNA_DEV_CHECK_COMMIT=)
  identify_repository "$PWD" 2>/dev/null || return 0
  if ! podman_limits; then
    dev+=(-e "NANNA_DEV_CHECK_NOTE=$unlimited")
    return 0
  fi
  wanted=$(option --max-concurrent-tasks --max-concurrent-tasks "${NANNA_MAX_CONCURRENT_TASKS:-2}" "$@")
  [[ $wanted =~ ^[1-9][0-9]*$ ]] || wanted=2
  [[ ${#wanted} -le 2 ]] || wanted=99
  name_session
  log=$(mktemp "${TMPDIR:-/tmp}/nanna-dev-check.XXXXXX") || return 0
  dev+=(--name "$session" --tmpfs /run/nanna-dev -e NANNA_DEV_CHECK_CHANNEL=/run/nanna-dev
    -e "NANNA_DEV_CHECK_WORKTREE=/nanna-dev/$session" -e "NANNA_DEV_CHECK_SLOTS=$wanted")
  slots=$wanted
  while [[ $slot -lt $slots ]]; do
    if ! podman volume create "$session-$slot" >/dev/null; then
      remove_session_volumes
      rm -f "$log"
      dev=(-e NANNA_DEV_CHECK_COMMIT= -e "NANNA_DEV_CHECK_NOTE=podman could not create a volume for a task's files")
      return 0
    fi
    dev+=(-v "$session-$slot:/nanna-dev/$session/$slot")
    slot=$((slot + 1))
  done
  set -m
  serve_checks </dev/null >"$log" 2>&1 3<&- 4>&- &
  set +m
}

mounted=:
mounts=()
mount_at() {
  case "$mounted" in *":$2:"*) return 0 ;; esac
  mounted="$mounted$2:"
  mounts+=(-v "$1:$2")
}

mount_dir() {
  local logical physical
  logical=$(CDPATH='' cd -- "$1" && pwd)
  physical=$(CDPATH='' cd -- "$1" && pwd -P)
  mount_at "$physical" "$logical"
}

mount_repo() {
  local top common logical physical inside
  [[ -d "$1" ]] || return 0
  top=$(git -C "$1" rev-parse --show-toplevel 2>/dev/null) || return 0
  common=$(cd "$1" && cd "$(git rev-parse --git-common-dir)" && pwd -P)
  mount_at "$top" "$top"
  [[ "$common" == "$top"/* ]] || mount_at "$common" "$common"
  logical=$(CDPATH='' cd -- "$1" && pwd)
  physical=$(CDPATH='' cd -- "$1" && pwd -P)
  inside=${physical#"$top"}
  if [[ "$logical" != "$physical" && "$logical" == *"$inside" ]]; then
    mount_at "$top" "${logical%"$inside"}"
  else
    mount_at "$physical" "$logical"
  fi
}

mkdir -p "$config" "$state" "$data/nanna"
mount_dir "$config"
mount_dir "$state"
mount_dir "$data/nanna"

workdir=()
git -C "$PWD" rev-parse --show-toplevel >/dev/null 2>&1 && workdir=(-w "$PWD")
mount_repo "$PWD"

previous=
for arg in "$@"; do
  case "$previous" in --repo-path | --repo | --work-dir) mount_repo "$arg" ;; esac
  case "$arg" in --repo-path=* | --repo=* | --work-dir=*) mount_repo "${arg#*=}" ;; esac
  previous=$arg
done

pod_running=0
if podman pod exists "$pod" && podman pod start "$pod" >/dev/null 2>&1; then
  pod_running=1
  network=(--pod "$pod")
else
  network=(--network=host)
fi

if [[ $os == macos ]]; then
  url=${NANNA_OLLAMA_URL-}
  [[ -n $url || $pod_running == 1 ]] || url=http://localhost:11434
  case "$url" in
    http://localhost | http://localhost[:/]* | http://127.0.0.1 | http://127.0.0.1[:/]*)
      url=${url/localhost/host.containers.internal}
      url=${url/127.0.0.1/host.containers.internal}
      ;;
  esac
  [[ -z $url ]] || export NANNA_OLLAMA_URL="$url"
fi

forwarded=()
for name in "${!NANNA_@}" ${GITHUB_TOKEN+GITHUB_TOKEN}; do
  case "$name" in
    NANNA_CONFIG_DIR | NANNA_MODEL | NANNA_DEV_CHECK_*) ;;
    NANNA_*_PATH)
      mkdir -p "$(dirname "${!name}")"
      mount_dir "$(dirname "${!name}")"
      forwarded+=(-e "$name")
      ;;
    NANNA_* | GITHUB_TOKEN) forwarded+=(-e "$name") ;;
  esac
done

tty=()
if [[ -t 0 && -t 1 && -t 2 && ${1-} != mcp-serve ]]; then
  tty=(-t)
fi

[[ ${1-} != delegate ]] || offer_checks "$@"
if [[ ${1-} == mcp-serve ]]; then
  exec 3<&0 4>&1 </dev/null >&2
  offer_slots "$@"
  exec <&3 >&4 3<&- 4>&-
fi

exec podman run --rm -i ${tty[@]+"${tty[@]}"} "${network[@]}" \
  --security-opt label=disable --tmpfs /tmp \
  "${mounts[@]}" ${workdir[@]+"${workdir[@]}"} \
  ${dev[@]+"${dev[@]}"} \
  -e HOME="$HOME" -e XDG_DATA_HOME="$data" -e NANNA_CONFIG_DIR="$config" \
  -e NANNA_MODEL="${NANNA_MODEL:-$default_model}" \
  -e RUST_LOG="${RUST_LOG:-warn}" \
  ${forwarded[@]+"${forwarded[@]}"} \
  "$image" /bin/nanna "$@"
WRAPPER
  } >"$NANNA_CMD"
  chmod 0755 "$NANNA_CMD"
  WRAPPER_WRITTEN=1
  ok "wrote $NANNA_CMD"
}

init_cards() {
  [[ $WRAPPER_WRITTEN -eq 1 ]] || return 0
  log "writing identity cards (nanna init)"
  bash "$NANNA_CMD" init </dev/null \
    || warn "nanna init failed; this image may predate it. Re-run with a newer --tag."
}

if [[ $NO_START -eq 1 ]]; then
  warn "--no-start set: skipping pod bring-up and model pull"
else
  start_pod
  wait_for_ollama
  if [[ $SKIP_MODEL_PULL -eq 1 ]]; then
    warn "--skip-model-pull set: NOT pulling $MODEL. Chat/agent will fail until you pull a model."
    warn "to pull later: podman exec ollama-service ollama pull $MODEL"
  else
    pull_model
  fi
fi
install_wrapper
init_cards
if [[ $NO_START -eq 0 ]]; then
  register_claude_mcp
fi

# ---------- done ----------

cat <<EOF

${C_GREEN}${C_BOLD}✓ Nanna Coder installed${C_RESET}

  pod:          $POD_NAME
  ollama:       http://localhost:11434
  model:        $([[ $SKIP_MODEL_PULL -eq 1 ]] && echo "(none — pull manually)" || echo "$MODEL")

Common commands:
  podman pod ps
  podman logs -f ollama-service
  podman pod stop $POD_NAME
  podman pod start $POD_NAME

Delegate a task from inside a git repository with an origin remote:
  nanna init
  nanna delegate --identity implementer --repo-path "\$PWD" --description "..."
$([[ ":$PATH:" == *":$BIN_DIR:"* ]] || echo "
Add $BIN_DIR to your PATH.")
EOF
