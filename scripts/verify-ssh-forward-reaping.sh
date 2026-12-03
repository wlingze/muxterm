#!/usr/bin/env bash
# Verify SSH forward reaping without touching the user's running Muxterm.
#
# Usage (macOS):
#   scripts/verify-ssh-forward-reaping.sh report
#   MUXTERM_FORWARD_PROBE_SSH=ryzen scripts/verify-ssh-forward-reaping.sh probe
#   scripts/verify-ssh-forward-reaping.sh startup
#   scripts/verify-ssh-forward-reaping.sh all
#
# `report` only reads process tables and /tmp.
# `probe` opens one real SSH channel and closes it; the test asserts the child
#   and /tmp/mt-fwd-* directory are gone before it returns.
# `startup` creates an isolated fake orphan plus a fake forward process in a
#   temporary root, then runs the built binary's startup sweep against that
#   root. It cannot touch real forwards.
# `all` runs report, probe, then startup.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
CARGO="${CARGO:-$HOME/.cargo/bin/cargo}"
if [[ ! -x "$CARGO" ]]; then
  CARGO="$(command -v cargo || true)"
fi
require_cargo() {
  if [[ -z "$CARGO" ]]; then
    echo "cargo not found; set CARGO=/path/to/cargo" >&2
    exit 1
  fi
}
BIN="${MUXTERM_BIN:-${CARGO_TARGET_DIR:-$ROOT/target}/debug/muxterm}"
UID_CURRENT="$(id -u)"

count_dirs() {
  # /tmp only. Never scan /mnt/data or the whole filesystem.
  local count=0
  shopt -s nullglob
  local entries=(/tmp/mt-fwd-*)
  shopt -u nullglob
  count=${#entries[@]}
  printf '%s\n' "$count"
}

forward_ps() {
  ps -ww -axo pid=,ppid=,uid=,comm=,args= 2>/dev/null |
    awk -v uid="$UID_CURRENT" '
      $3 != uid { next }
      $0 ~ /\/mt-fwd-/ && $0 ~ /-L/ &&
      ($4 ~ /(^|\/)(ssh|muxterm-sshd)$/ || $5 ~ /(^|\/)muxterm-sshd$/) { print }
    '
}

report() {
  local dirs
  dirs="$(count_dirs)"
  local pids
  pids="$(forward_ps)"
  local count
  count="$(printf '%s\n' "$pids" | sed '/^$/d' | wc -l | tr -d ' ')"
  echo "time: $(date -Iseconds)"
  echo "mt-fwd dirs: $dirs"
  echo "forward ssh processes: $count"
  if [[ -n "$pids" ]]; then
    printf '%s\n' "$pids"
  fi
}

probe() {
  require_cargo
  local alias="${MUXTERM_FORWARD_PROBE_SSH:-ryzen}"
  echo "== real SSH lifecycle probe (alias=$alias) =="
  MUXTERM_FORWARD_PROBE_SSH="$alias" \
    "$CARGO" test --no-default-features --features tui \
      --test ssh_forward_reap_contract -- --ignored --nocapture
}

startup() {
  require_cargo
  echo "== isolated startup sweep =="
  "$CARGO" build --no-default-features --features tui
  if [[ ! -x "$BIN" ]]; then
    echo "binary not found: $BIN" >&2
    exit 1
  fi

  local root dir owner_pid fake_pid
  root="$(mktemp -d /tmp/muxterm-reaper-verify.XXXXXX)"
  owner_pid=999999
  dir="$root/mt-fwd-$owner_pid-$(openssl rand -hex 8)"
  mkdir "$dir"
  chmod 700 "$dir"
  printf '%s\n' "$owner_pid" >"$dir/owner"
  : >"$dir/s"
  : >"$dir/stderr"

  # argv[0] is the cleanup marker; the shell stays alive until killed.
  /usr/bin/env bash -c \
    'exec -a muxterm-sshd /bin/sh -c "while :; do sleep 1; done" muxterm-sshd -nNT -L '"$dir"'/s:/remote test-host' \
    >/dev/null 2>&1 &
  fake_pid=$!
  cleanup() {
    if kill -0 "$fake_pid" 2>/dev/null; then
      kill "$fake_pid" 2>/dev/null || true
      wait "$fake_pid" 2>/dev/null || true
    fi
    if [[ -e "$dir/s" ]]; then rm -f "$dir/s"; fi
    if [[ -e "$dir/owner" ]]; then rm -f "$dir/owner"; fi
    if [[ -e "$dir/stderr" ]]; then rm -f "$dir/stderr"; fi
    if [[ -d "$dir" ]]; then rmdir "$dir" 2>/dev/null || true; fi
    if [[ -d "$root" ]]; then rmdir "$root" 2>/dev/null || true; fi
  }
  trap cleanup EXIT

  local deadline=$((SECONDS + 5))
  while (( SECONDS < deadline )); do
    if forward_ps | grep -F "$dir" >/dev/null; then
      break
    fi
    sleep 0.05
  done
  if ! forward_ps | grep -F "$dir" >/dev/null; then
    echo "fake forward process did not appear" >&2
    exit 1
  fi

  MUXTERM_FORWARD_ROOT="$root" \
    "$BIN" config show >/dev/null 2>&1 || true

  if [[ -d "$dir" ]]; then
    echo "FAIL: startup sweep left $dir" >&2
    exit 1
  fi
  if kill -0 "$fake_pid" 2>/dev/null; then
    echo "FAIL: startup sweep left fake forward pid $fake_pid" >&2
    exit 1
  fi
  echo "OK: fake orphan directory and process removed"
  trap - EXIT
  cleanup
}

crash() {
  require_cargo
  local alias="${MUXTERM_FORWARD_PROBE_SSH:-ryzen}"
  "$CARGO" build --no-default-features --features tui >/dev/null
  echo "== SIGKILL-parent crash recovery (alias=$alias) =="
  local root dir parent ssh_pid remote
  root="$(mktemp -d /tmp/muxterm-reaper-crash.XXXXXX)"
  dir="$root/mt-fwd-999999-$(openssl rand -hex 8)"
  remote="/tmp/muxterm-crash-probe.sock"
  mkdir "$dir"
  chmod 700 "$dir"
  printf '999999\n' >"$dir/owner"
  : >"$dir/stderr"

  # Two small scripts keep the quoting simple: parent.sh is the direct parent
  # of the ssh process. Killing parent.sh with SIGKILL reparents ssh to launchd.
  cat >"$root/ssh.sh" <<EOF
#!/bin/bash
exec -a muxterm-sshd ssh -nNT -o BatchMode=yes -o ExitOnForwardFailure=yes -o ConnectTimeout=2 -o ControlMaster=no -o ControlPath=none -L "$dir/s:$remote" "$alias"
EOF
  cat >"$root/parent.sh" <<EOF
#!/bin/bash
"$root/ssh.sh" &
echo \$! >"$root/pid"
wait
EOF
  chmod +x "$root/ssh.sh" "$root/parent.sh"

  "$root/parent.sh" >/dev/null 2>&1 &
  parent=$!
  cleanup() {
    if [[ -n "${ssh_pid:-}" ]] && kill -0 "$ssh_pid" 2>/dev/null; then
      kill "$ssh_pid" 2>/dev/null || true
    fi
    if [[ -n "${parent:-}" ]] && kill -0 "$parent" 2>/dev/null; then
      kill "$parent" 2>/dev/null || true
    fi
    for name in s stderr owner; do
      if [[ -e "$dir/$name" ]]; then rm -f "$dir/$name"; fi
    done
    if [[ -e "$root/pid" ]]; then rm -f "$root/pid"; fi
    for name in ssh.sh parent.sh; do
      if [[ -e "$root/$name" ]]; then rm -f "$root/$name"; fi
    done
    if [[ -d "$dir" ]]; then rmdir "$dir" 2>/dev/null || true; fi
    if [[ -d "$root" ]]; then rmdir "$root" 2>/dev/null || true; fi
  }
  trap cleanup EXIT

  local deadline=$((SECONDS + 10))
  while (( SECONDS < deadline )); do
    if [[ -S "$dir/s" ]] && [[ -s "$root/pid" ]]; then break; fi
    sleep 0.05
  done
  if [[ ! -S "$dir/s" ]]; then
    echo "ssh forward did not create $dir/s" >&2
    exit 1
  fi
  ssh_pid="$(cat "$root/pid")"
  if ! forward_ps | grep -F "$dir/s" >/dev/null; then
    echo "forward ssh did not appear in ps" >&2
    exit 1
  fi

  kill -9 "$parent" 2>/dev/null || true
  wait "$parent" 2>/dev/null || true
  sleep 0.3
  if ! kill -0 "$ssh_pid" 2>/dev/null; then
    echo "ssh exited with its parent; crash simulation invalid" >&2
    exit 1
  fi
  echo "orphan ssh pid=$ssh_pid dir=$dir"

  MUXTERM_FORWARD_ROOT="$root" "$BIN" config show >/dev/null 2>&1 || true
  if [[ -d "$dir" ]]; then
    echo "FAIL: crash sweep left $dir" >&2
    exit 1
  fi
  if kill -0 "$ssh_pid" 2>/dev/null; then
    echo "FAIL: crash sweep left ssh pid $ssh_pid" >&2
    exit 1
  fi
  echo "OK: crash orphan reaped on next startup"
  trap - EXIT
  cleanup
}

case "${1:-report}" in
  report) report ;;
  probe) probe ;;
  startup) startup ;;
  crash) crash ;;
  all)
    report
    probe
    startup
    crash
    report
    ;;
  *)
    echo "usage: $0 [report|probe|startup|crash|all]" >&2
    exit 2
    ;;
esac
