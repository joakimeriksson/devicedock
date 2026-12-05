#!/usr/bin/env bash
# DeviceDock control script: ./devicedock.sh {console (default)|start|stop|restart|status|open|logs|login|build|pull|upgrade|test|clean|vm}
set -euo pipefail
cd "$(dirname "$0")"
PORT="${PORT:-47831}"
RUN=.runtime; PIDFILE=$RUN/backend.pid; LOG=$RUN/backend.log
IMAGE=devicedock-sandbox:local; CONTAINER=devicedock-sandbox
# Which sandbox image: base | contiki | esp32 | full (see sandbox/Dockerfile). Published builds come from REMOTE.
VARIANT="${DEVICEDOCK_VARIANT:-contiki}"
REMOTE="${DEVICEDOCK_REMOTE:-ghcr.io/joakimeriksson/devicedock-sandbox}"
# The Docker endpoint the user had when this started (the dedicated VM replaces DOCKER_HOST, see load_vm).
ORIG_DOCKER_HOST="${DOCKER_HOST-}"; ORIG_DOCKER_HOST_SET="${DOCKER_HOST+1}"
mkdir -p "$RUN"

say() { printf '\033[1m%s\033[0m\n' "$*"; }
die() { echo "error: $*" >&2; exit 1; }

need_docker() {
  if [ -n "$VM" ]; then
    ddctl vm start || die "could not start the DeviceDock VM (colima profile $VM). See: colima status --profile $VM"
    docker info >/dev/null 2>&1 || die "the DeviceDock VM runs but its Docker is not reachable ($DOCKER_HOST)"
  else
    docker info >/dev/null 2>&1 || die "Docker is not reachable. Start it (e.g. 'colima start') and retry."
  fi
}

# Backend: the self-contained Rust binary (web UI embedded). DEVICEDOCK_BIN picks one; otherwise bin/devicedock (from a
# release) or this checkout's build, which is made with cargo when there is none yet. In a source checkout the backend
# serves the page from ./apps/web, so a change to the page needs only a reload.
find_bin() {
  local b; for b in "${DEVICEDOCK_BIN:-}" bin/devicedock server-rs/target/release/devicedock; do
    [ -n "$b" ] && [ -x "$b" ] && { echo "$b"; return; }; done; return 0
}
BIN=$(find_bin)
if [ -z "$BIN" ] && command -v cargo >/dev/null; then
  say "Building the backend (one time, about a minute)"
  cargo build --release --manifest-path server-rs/Cargo.toml && BIN=server-rs/target/release/devicedock
fi
[ -n "$BIN" ] || die "no backend binary: install a release (see README) or Rust (cargo) to build one"
ddctl() { "$BIN" "$@"; }
CMD=./devicedock.sh; [ "$BIN" != bin/devicedock ] || CMD=devicedock  # for hints

# The dedicated VM (`vm on`, server-rs/src/vm.rs): the sandbox runs in its own Colima VM that mounts only the shared
# folders. Then every docker command here and in the backend goes to that VM's socket; the user's own Docker context
# is left alone. Off (the default): the Docker you already have, as before.
VM=
load_vm() {
  VM=$(cat "$RUN/vm" 2>/dev/null || true)
  case "$VM" in
    "" | off)
      VM=
      if [ -n "$ORIG_DOCKER_HOST_SET" ]; then export DOCKER_HOST="$ORIG_DOCKER_HOST"; else unset DOCKER_HOST; fi ;;
    *)
      local h; h=$(ddctl vm docker-host 2>/dev/null || true)
      [ -n "$h" ] || die "$RUN/vm names '$VM', which this backend binary does not accept (rebuild or upgrade it, or remove the file)"
      export DOCKER_HOST="$h" ;;
  esac
}
load_vm

backend_pid() {
  # PID listening on our port, only if it is this project's backend.
  local pid; pid=$(lsof -ti "tcp:$PORT" -sTCP:LISTEN 2>/dev/null | head -1 || true)
  [ -n "$pid" ] && ps -o command= -p "$pid" | grep -q "devicedock serve" && echo "$pid" || true
}
# Warning lines when the running backend (pid $1) is out of date: a local build older than its sources, or a
# binary that was rebuilt or replaced (the installer does that) after the backend started.
# $2 = console names the console commands in the hints; otherwise the one-shot forms.
backend_stale() {
  local cmd bin newer local_build=server-rs/target/release/devicedock up="./devicedock.sh upgrade" rb="./devicedock.sh restart-backend"
  cmd=$(ps -o command= -p "$1" 2>/dev/null || true); bin=${cmd%% *}
  case "$cmd" in *" serve"*) ;; *) return 0 ;; esac
  [ -f "$bin" ] || return 0
  [ "$bin" != bin/devicedock ] || { up="devicedock upgrade"; rb="devicedock restart-backend"; }
  [ "${2:-}" != console ] || { up=u; rb=rb; }
  if [ "$bin" = "$local_build" ]; then
    newer=$(find server-rs/src server-rs/Cargo.toml server-rs/Cargo.lock -newer "$bin" -type f 2>/dev/null | head -1 || true)
    if [ -n "$newer" ]; then
      echo "backend binary is OLDER than its sources (changed: $newer)."
      echo "$up upgrades everything (also downloads the newest sandbox image), or rebuild only the backend:"
      echo "cargo build --release --manifest-path server-rs/Cargo.toml, then $rb"
      return 0
    fi
  fi
  # Change time, not modification time: an installed binary keeps the modification time it was built with.
  if [ -f "$PIDFILE" ] && [ -n "$(find "$bin" -newercm "$PIDFILE" 2>/dev/null)" ]; then
    if [ "$bin" = "$local_build" ]; then echo "backend binary was rebuilt after this backend started (use: $rb)"
    else echo "backend binary was replaced after this backend started (use: $up, or $rb for the backend only)"; fi
  fi
}
sandbox_running() { [ "$(docker inspect -f '{{.State.Running}}' $CONTAINER 2>/dev/null || true)" = true ]; }

# An unauthenticated Codex TUI holds its own login server on port 1455 in the
# container and hijacks the login callback. End it when Codex is not logged in.
end_stray_codex() {
  sandbox_running || return 0
  docker exec -e DEVICEDOCK_AGENT_NO_INSTALL=1 $CONTAINER codex login status >/dev/null 2>&1 && return 0
  docker exec $CONTAINER sh -c 'for p in /proc/[0-9]*; do case "$(tr "\\0" " " < $p/cmdline 2>/dev/null)" in */bin/codex*) kill ${p#/proc/} 2>/dev/null && echo "Ended unauthenticated codex (pid ${p#/proc/})";; esac; done'
}

build_image() {
  [ -f sandbox/Dockerfile ] || die "building the image needs a source checkout; download it instead (p)"
  say "Building the sandbox image ($VARIANT) locally"; docker build --target "$VARIANT" -t $IMAGE -f sandbox/Dockerfile .; }
# Download the published image for VARIANT and use it as the local sandbox image.
cmd_pull() {
  need_docker; say "Downloading $REMOTE:$VARIANT"
  docker pull "$REMOTE:$VARIANT" && docker tag "$REMOTE:$VARIANT" $IMAGE && say "Using $REMOTE:$VARIANT (recreate the sandbox to switch: rs)"
}
cmd_build() { need_docker; build_image; }

# Bring a running installation up to date: the newest published image for the sandbox's own variant, a sandbox
# recreated from it (volumes, so files and agent logins, are kept), and a backend restarted on the current binary.
# In a source checkout it also rebuilds the backend. The installer (install.sh) updates the binary itself.
cmd_upgrade() {
  need_docker
  local v; v=$(docker exec $CONTAINER cat /etc/devicedock-variant 2>/dev/null || true)
  VARIANT="${v:-$VARIANT}"
  if [ "$BIN" = server-rs/target/release/devicedock ] && command -v cargo >/dev/null; then
    say "Rebuilding the backend from this checkout"
    cargo build --release --manifest-path server-rs/Cargo.toml || die "backend build failed"
  fi
  cmd_pull || die "could not download the sandbox image"
  if docker inspect $CONTAINER >/dev/null 2>&1; then say "Recreating the sandbox (files and logins kept)"; ddctl sandbox clean; fi
  ddctl sandbox start; end_stray_codex
  cmd_restart_backend
}

start_backend() {
  if [ -n "$(backend_pid)" ]; then
    say "Backend already running (pid $(backend_pid))"
  else
    [ -z "$(lsof -ti "tcp:$PORT" -sTCP:LISTEN 2>/dev/null || true)" ] || die "port $PORT is used by another program"
    say "Starting backend on 127.0.0.1:$PORT"
    nohup "$BIN" serve >"$LOG" 2>&1 &
    echo $! >"$PIDFILE"
    for _ in $(seq 1 40); do
      curl -s -o /dev/null "http://127.0.0.1:$PORT/" && break; sleep 0.5
    done
    [ -n "$(backend_pid)" ] || { tail -20 "$LOG"; die "backend failed to start"; }
  fi
}

# Restart only the backend (the sandbox keeps running). Ends agent terminals and browser sessions.
cmd_restart_backend() {
  local pid; pid=$(backend_pid)
  if [ -n "$pid" ]; then say "Stopping backend ($pid)"; kill "$pid"; sleep 1; fi
  rm -f "$PIDFILE"
  start_backend
  cmd_status
}

cmd_start() {
  need_docker
  docker image inspect $IMAGE >/dev/null 2>&1 || { say "Sandbox image missing"; cmd_pull || build_image; }
  say "Starting sandbox container"; ddctl sandbox start
  end_stray_codex
  start_backend
  cmd_status
  say "Next: ./devicedock.sh open   (mints a fresh one-time login link; use it whenever you are logged out, no restart needed)"
}

cmd_stop() {
  local pid; pid=$(backend_pid)
  if [ -n "$pid" ]; then say "Stopping backend ($pid)"; kill "$pid"; sleep 1; else echo "Backend not running"; fi
  rm -f "$PIDFILE"
  if docker info >/dev/null 2>&1 && docker inspect $CONTAINER >/dev/null 2>&1; then
    say "Stopping sandbox (workspace and credentials preserved)"; ddctl sandbox stop
  fi
  # The dedicated VM holds only the sandbox: stop it too (its disk, with the volumes and the image, is kept).
  [ -z "$VM" ] || ddctl vm stop
}

cmd_status() {
  local pid; pid=$(backend_pid)
  if [ -n "$pid" ]; then echo "backend : running (pid $pid, http://127.0.0.1:$PORT)"; else echo "backend : stopped"; fi
  [ -z "$pid" ] || backend_stale "$pid" | sed 's/^/  /'
  [ -z "$(vm_line)" ] || echo "vm      : $(vm_line)"
  if docker info >/dev/null 2>&1; then
    echo "docker  : ok"
    echo "sandbox : $(sandbox_running && echo running || echo stopped)"
    if sandbox_running; then
      for a in codex claude opencode; do
        printf '  %-9s %s\n' "$a" "$(docker exec -e DEVICEDOCK_AGENT_NO_INSTALL=1 $CONTAINER $a --version 2>&1 | head -1)"
      done
      echo "  codex login : $(docker exec -e DEVICEDOCK_AGENT_NO_INSTALL=1 $CONTAINER codex login status 2>&1 | head -1)"
      echo "  claude login: $(docker exec -e DEVICEDOCK_AGENT_NO_INSTALL=1 $CONTAINER claude auth status 2>&1 | grep -o '"loggedIn": *[a-z]*' | head -1)"
      echo "  agent updates: $(docker exec $CONTAINER printenv DEVICEDOCK_AGENT_UPDATES 2>/dev/null || echo off)"
    fi
  else echo "docker  : NOT reachable"; fi
}

# ---- the dedicated VM (see load_vm and server-rs/src/vm.rs) ----
vm_line() {
  if [ -n "$VM" ]; then echo "own VM (colima profile $VM), mounts only the shared folders"
  elif [ "$(uname -s)" = Darwin ]; then echo "Docker's shared VM (usually sees your home folder): 'vm on' gives the sandbox its own"; fi
}

# The Docker DeviceDock used before the dedicated VM: DEVICEDOCK_VM_FROM, else what 'vm on' saved, else the DOCKER_HOST
# this started with, else the endpoint of the current docker context.
old_docker() {
  local h="${DEVICEDOCK_VM_FROM:-}"
  [ -n "$h" ] || h=$(cat "$RUN/vm-from" 2>/dev/null || true)
  [ -n "$h" ] || h="$ORIG_DOCKER_HOST"
  [ -n "$h" ] || h=$(env -u DOCKER_HOST docker context inspect --format '{{.Endpoints.docker.Host}}' 2>/dev/null || true)
  echo "$h"
}

ask_yes() {  # $1 = question; default yes. No terminal: no.
  local a; [ -t 0 ] || return 1
  printf '%s [Y/n] ' "$1"; read -r a || return 1
  case "$a" in n | N | no | No) return 1 ;; *) return 0 ;; esac
}
ask_no() {  # $1 = question; default no.
  local a; [ -t 0 ] || return 1
  printf '%s [y/N] ' "$1"; read -r a || return 1
  case "$a" in y | Y | yes | Yes) return 0 ;; *) return 1 ;; esac
}

# Moves DeviceDock to its own VM: stops the backend and the old sandbox (nothing is deleted), saves the setting,
# creates and starts the VM, copies the sandbox image into it and offers to copy the volumes.
vm_enable() {
  [ "$(uname -s)" = Darwin ] || die "the dedicated VM is for macOS; on Linux Docker runs without a VM"
  command -v colima >/dev/null || die "the dedicated VM needs Colima: brew install colima docker"
  [ -z "$VM" ] || { say "The sandbox already runs in its own VM (colima profile $VM)"; return 0; }
  local from pid profile="${DEVICEDOCK_VM_PROFILE:-devicedock}"
  from=$(old_docker)
  pid=$(backend_pid)
  if [ -n "$pid" ]; then say "Stopping backend ($pid)"; kill "$pid"; sleep 1; fi
  rm -f "$PIDFILE"
  if [ -n "$from" ] && docker -H "$from" info >/dev/null 2>&1; then
    if [ "$(docker -H "$from" inspect -f '{{.State.Running}}' $CONTAINER 2>/dev/null || true)" = true ]; then
      say "Stopping the sandbox on your current Docker (it and its volumes are kept)"
      DOCKER_HOST="$from" ddctl sandbox stop
    fi
  else from=; fi
  ddctl vm on "$profile"
  [ -z "$from" ] || { printf '%s' "$from" >"$RUN/vm-from"; chmod 600 "$RUN/vm-from"; }
  load_vm
  [ "$from" != "$DOCKER_HOST" ] || from=
  echo "(Creating the VM the first time downloads Colima's disk image: a few minutes.)"
  need_docker
  if [ -n "$from" ] && ! docker image inspect $IMAGE >/dev/null 2>&1 && docker -H "$from" image inspect $IMAGE >/dev/null 2>&1; then
    say "Copying the sandbox image from your current Docker"
    docker -H "$from" save $IMAGE | docker load || say "Copying the image failed; it is downloaded instead"
  fi
  if [ -n "$from" ] && { docker -H "$from" volume inspect devicedock-workspace || docker -H "$from" volume inspect devicedock-home; } >/dev/null 2>&1; then
    if ask_yes "Copy your sandbox files and agent logins (the volumes) into the new VM? The old ones stay where they are."; then
      vm_migrate
    else echo "Your old files stay on the old Docker. Copy them later with: ${CMD} vm migrate"; fi
  fi
  say "The sandbox now runs in its own VM. Back to the shared one: ${CMD} vm off"
}

# Copies the volumes devicedock-workspace and devicedock-home from the old Docker into the VM, with tar in throwaway
# containers of the sandbox image (no network). The old volumes are never changed or removed.
vm_migrate() {
  [ -n "$VM" ] || die "the dedicated VM is off; turn it on first: ${CMD} vm on"
  local from v; from=$(old_docker)
  [ -n "$from" ] && [ "$from" != "$DOCKER_HOST" ] || die "cannot tell which Docker to copy from; name it: DEVICEDOCK_VM_FROM=unix:///path/to/docker.sock ${CMD} vm migrate"
  docker -H "$from" info >/dev/null 2>&1 || die "the old Docker ($from) is not reachable: start it (for example: colima start) and retry"
  [ "$(docker -H "$from" inspect -f '{{.State.Running}}' $CONTAINER 2>/dev/null || true)" != true ] \
    || die "the sandbox on the old Docker is running; stop it first: docker -H $from stop $CONTAINER"
  docker -H "$from" image inspect $IMAGE >/dev/null 2>&1 || die "the old Docker has no $IMAGE to copy with"
  need_docker
  docker image inspect $IMAGE >/dev/null 2>&1 || { say "Sandbox image missing in the VM"; cmd_pull || build_image; }
  if sandbox_running; then say "Stopping the sandbox in the VM for the copy"; ddctl sandbox stop; fi
  for v in devicedock-workspace devicedock-home; do
    docker -H "$from" volume inspect $v >/dev/null 2>&1 || { echo "$v: not on the old Docker, skipped"; continue; }
    if docker volume inspect $v >/dev/null 2>&1 \
      && [ -n "$(docker run --rm --network none --user 0 -v "$v:/to" --entrypoint sh $IMAGE -c 'ls -A /to | head -1')" ]; then
      ask_no "$v already has files in the VM. Copy over them (same names are replaced, others kept)?" \
        || { echo "$v: already has files in the VM, skipped"; continue; }
    fi
    say "Copying $v"
    docker -H "$from" run --rm --network none --user 0 -v "$v:/from:ro" --entrypoint tar $IMAGE -C /from --numeric-owner -cf - . \
      | docker run --rm -i --network none --user 0 -v "$v:/to" --entrypoint tar $IMAGE -C /to --numeric-owner -xpf - \
      || die "copying $v failed (the old volume is unchanged)"
  done
  say "Copied. The old volumes are untouched on $from; once you are happy, remove them yourself:"
  echo "  docker -H $from volume rm devicedock-workspace devicedock-home"
}

# Back to the user's own Docker. The VM is stopped, not deleted: its image and volumes stay for a later 'vm on'.
vm_disable() {
  [ -n "$VM" ] || { say "The dedicated VM is already off"; return 0; }
  local pid profile="$VM"; pid=$(backend_pid)
  if [ -n "$pid" ]; then say "Stopping backend ($pid)"; kill "$pid"; sleep 1; fi
  rm -f "$PIDFILE"
  if docker info >/dev/null 2>&1 && docker inspect $CONTAINER >/dev/null 2>&1; then ddctl sandbox stop; fi
  ddctl vm stop
  ddctl vm off
  load_vm
  say "Back on your own Docker. The VM is kept (with its files): colima start|stop|delete --profile $profile"
  echo "Files made in the VM are not copied back; the sandbox on your own Docker has what it had before 'vm on'."
}

cmd_vm() {
  case "${1:-status}" in
    status) ddctl vm status ;;
    on) vm_enable; cmd_start ;;
    off) vm_disable; cmd_start ;;
    migrate) vm_migrate ;;
    *) die "usage: $0 vm [status|on|off|migrate]" ;;
  esac
}

# A new install (no sandbox made yet) on a Mac with Colima is asked once whether to use the dedicated VM.
offer_vm() {
  [ "$(uname -s)" = Darwin ] && command -v colima >/dev/null || return 0
  [ ! -e "$RUN/vm" ] && [ ! -e "$RUN/bridge-token" ] && [ -t 0 ] || return 0
  cat <<'T'
Docker on a Mac runs in a Linux VM, and that VM normally sees your whole home folder (~/.ssh too). DeviceDock can
run its sandbox in a VM of its own (a Colima profile 'devicedock') that sees only the folders you share in the page.
It costs a second VM (2 CPUs, 4 GB memory) and a restart of that VM (about half a minute) when you change shares.
T
  if ask_yes "Run the sandbox in its own VM?"; then ( vm_enable ) || say "The VM could not be set up; see above"
  else ddctl vm off; echo "Your current Docker it is. '${CMD} vm on' changes that later."; fi
  load_vm
}

cmd_login() {
  need_docker; sandbox_running || die "sandbox not running; run ./devicedock.sh start"
  case "${1:-}" in
    codex)    ddctl login-codex; exit ;;
    claude)   exec docker exec -it $CONTAINER claude auth login ;;
    opencode) exec docker exec -it $CONTAINER opencode auth login ;;
    *) die "usage: $0 login {codex|claude|opencode}" ;;
  esac
}

run_tests() {
  if command -v cargo >/dev/null; then cargo test --manifest-path server-rs/Cargo.toml || return 1; fi
  # The page's tests need Deno (https://deno.com); everything else is in cargo test.
  if command -v deno >/dev/null; then deno test || return 1; else echo "(deno not installed: skipping the page's tests)"; fi
}

cmd_clean() {
  cmd_stop
  docker info >/dev/null 2>&1 && docker inspect $CONTAINER >/dev/null 2>&1 && ddctl sandbox clean
  say "Container removed. Volumes (devicedock-workspace, devicedock-home) kept."
}

# ---- interactive console: starts everything, shows status, takes restart commands ----
image_state() {
  docker image inspect $IMAGE >/dev/null 2>&1 || { echo "missing"; return; }
  local img ctr; img=$(docker image inspect -f '{{.Id}}' $IMAGE); ctr=$(docker inspect -f '{{.Image}}' $CONTAINER 2>/dev/null || true)
  [ -z "$ctr" ] || [ "$img" = "$ctr" ] && echo "ok" || echo "container uses an OLDER image (use: rs)"
}
console_status() {
  local pid; pid=$(backend_pid)
  printf '\n\033[1m── DeviceDock %s ──\033[0m\n' "$(date +%T)"
  if [ -n "$pid" ]; then printf 'backend  : \033[32mrunning\033[0m pid %s  http://127.0.0.1:%s\n' "$pid" "$PORT"
  else printf 'backend  : \033[31mstopped\033[0m\n'; fi
  [ -z "$pid" ] || backend_stale "$pid" console | while IFS= read -r l; do printf '  \033[33m%s\033[0m\n' "$l"; done
  if [ -n "$VM" ]; then printf 'vm       : \033[32m%s\033[0m\n' "$(vm_line)"
  elif [ -n "$(vm_line)" ]; then printf 'vm       : \033[33m%s\033[0m\n' "$(vm_line)"; fi
  if docker info >/dev/null 2>&1; then
    if sandbox_running; then printf 'sandbox  :\033[32mrunning\033[0m  %s image, %s\n' "$(docker exec $CONTAINER cat /etc/devicedock-variant 2>/dev/null || echo older)" "$(image_state)"
      if [ "$(docker inspect -f '{{index .Config.Labels "devicedock.network"}}' $CONTAINER 2>/dev/null)" = tunnel ]; then
        printf 'network  : \033[32mfirewall on\033[0m  (allowed sites only; Settings → Internet in the page)\n'
      else printf 'network  : \033[33mopen internet\033[0m  (older sandbox: u upgrades it)\n'; fi
      echo "devices  :"; docker exec $CONTAINER device list 2>&1 | sed 's/^/  /' | head -20
      local shares; shares=$(docker inspect -f '{{range .Mounts}}{{if eq .Type "bind"}}{{.Source}} -> {{.Destination}}{{if not .RW}} (read-only){{end}}{{"\n"}}{{end}}{{end}}' $CONTAINER 2>/dev/null | sed '/^$/d' || true)
      [ -n "$shares" ] && { echo "shares   :"; echo "$shares" | sed "s|^$HOME|~|; s/^/  /"; }
    else printf 'sandbox  : \033[31mstopped\033[0m\n'; fi
  else printf 'docker   : \033[31mNOT reachable\033[0m\n'; fi
  local errs; errs=$(grep -iE 'error|fail' "$LOG" 2>/dev/null | tail -3 || true)
  [ -n "$errs" ] && { echo "recent backend errors:"; echo "$errs" | sed 's/^/  /'; }
  return 0
}
console_help() {
  cat <<'H'
commands:  s status   rb restart backend   rs recreate sandbox   u upgrade (newest image + restart)
           i build image   p download image   o login link   l backend log   d device list   sh sandbox shell   t tests   login <codex|claude|opencode>
           ra reset agents (back to the image's versions)
           vm  the sandbox's own VM (macOS): vm on | vm off | vm migrate (copy files and logins into it)
           stop  stop everything   q quit (leave running)   x quit and stop everything   h help
H
}
cmd_console() {
  set +e  # a failing command must not end the console
  offer_vm
  ( cmd_start ) || say "start reported a problem; fix it and use the commands below"
  console_help; console_status
  local line
  while printf '\n\033[1mdevicedock>\033[0m '; read -r line; do
    case "$line" in
      ""|s|status) console_status ;;
      rb) ( cmd_restart_backend ) ;;
      rs) printf 'Recreate the sandbox container? Agent terminals end; volumes are kept. [y/N] '; read -r a
          [ "$a" = y ] && ( need_docker; ddctl sandbox clean; ddctl sandbox start; end_stray_codex ); console_status ;;
      i)  ( need_docker; build_image ) && say "Image built: use rs to recreate the sandbox from it" ;;
      p)  ( cmd_pull ) ;;
      u)  printf 'Upgrade: download the newest sandbox image, recreate the sandbox and restart the backend.\nAgent terminals end; files and logins are kept. Continue? [y/N] '; read -r a
          [ "$a" = y ] && ( cmd_upgrade ) ;;
      o)  ddctl open ;;
      l)  tail -n 30 "$LOG" ;;
      d)  docker exec $CONTAINER device list ;;
      sh) docker exec -it -w /workspace $CONTAINER bash -l ;;
      t)  ( run_tests ) ;;
      ra) echo "This removes the agents from the home volume, and anything else installed there with 'npm install -g'."
          echo "They are set up again at the image's versions on next start; logins are kept."
          echo "Agents that are running keep running until you restart their terminals."
          printf 'Remove them? [y/N] '; read -r a
          [ "$a" = y ] && docker exec $CONTAINER sh -c 'rm -rf "$HOME/.devicedock/agents" "$HOME/.devicedock/claude-code" "$HOME/.npm/_cacache"' && say "Agents removed: restart the agent terminals" ;;
      login\ *) ( cmd_login "${line#login }" ) ;;
      vm) ( cmd_vm status ) ;;
      vm\ *) ( cmd_vm "${line#vm }" ); load_vm; console_status ;;
      stop) ( cmd_stop ) ;;
      x)  ( cmd_stop ); break ;;
      q|quit|exit) say "Leaving everything running"; break ;;
      h|help|\?) console_help ;;
      *) echo "unknown command: $line (h for help)" ;;
    esac
  done
}

case "${1:-console}" in
  console) cmd_console ;;
  start)   cmd_start ;;
  stop)    cmd_stop ;;
  restart) cmd_stop; cmd_start ;;
  restart-backend) cmd_restart_backend ;;
  status)  cmd_status ;;
  open)    [ -n "$(backend_pid)" ] || die "backend not running"; ddctl open ;;
  logs)    tail -n 50 -f "$LOG" ;;
  login)   shift; cmd_login "${1:-}" ;;
  build)   cmd_build ;;
  pull)    cmd_pull ;;
  upgrade) cmd_upgrade ;;
  test)    run_tests ;;
  clean)   cmd_clean ;;
  vm)      shift; cmd_vm "${1:-status}" ;;
  *) echo "usage: $0 {console (default)|start|stop|restart|restart-backend|status|open|logs|login <codex|claude|opencode>|build|pull|upgrade|test|clean|vm [on|off|migrate]}  (DEVICEDOCK_VARIANT=base|contiki|esp32|full, default contiki)"; exit 1 ;;
esac
