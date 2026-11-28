#!/usr/bin/env bash
set -euo pipefail

# An exported CDPATH makes `cd` print the selected directory, which would
# corrupt the captured repository root below.
unset CDPATH

caller_cwd="$PWD"
repo_root="$(cd "$(dirname "$0")/.." && pwd)"

action="restart"
if [[ $# -gt 0 ]]; then
  case "$1" in
    start|stop|restart)
      action="$1"
      shift
      ;;
  esac
fi

if [[ $# -gt 0 ]]; then
  CONFIG="$1"
  # Only the default config is repo-root relative; an explicit relative path
  # belongs to the caller's working directory.
  if [[ "$CONFIG" != /* ]]; then
    CONFIG="$caller_cwd/$CONFIG"
  fi
else
  CONFIG="$repo_root/env/pokrov.local.yaml"
fi

if [[ $# -gt 1 ]]; then
  echo "usage: $0 [start|stop|restart] [config]" >&2
  exit 2
fi

# The local config is gitignored; create it from config/pokrov.example.yaml.
if [[ ! -f "$CONFIG" ]]; then
  echo "missing local config: $CONFIG" >&2
  echo "create it from config/pokrov.example.yaml or pass a path as the first argument" >&2
  exit 1
fi

cd "$repo_root"

config_base="$(basename "$CONFIG")"
pid_file="$repo_root/tmp/${config_base}.pid"
target_dir="${CARGO_TARGET_DIR:-$repo_root/target}"

wait_for_exit() {
  local pid="$1"
  local attempt
  for ((attempt = 0; attempt < 50; attempt++)); do
    if ! kill -0 "$pid" 2>/dev/null; then
      return 0
    fi
    sleep 0.2
  done
  if kill -0 "$pid" 2>/dev/null; then
    echo "pid $pid did not exit; sending SIGKILL" >&2
    kill -9 "$pid" 2>/dev/null || true
  fi
}

is_runtime_pid() {
  local pid="$1"
  kill -0 "$pid" 2>/dev/null || return 1
  ps -p "$pid" -o command= 2>/dev/null | grep -q "pokrov-runtime"
}

stop_runtime() {
  local stopped=0
  local pid

  if [[ -f "$pid_file" ]]; then
    pid="$(cat "$pid_file" 2>/dev/null || true)"
    if [[ -n "$pid" ]] && is_runtime_pid "$pid"; then
      echo "stopping pokrov-runtime pid $pid"
      kill "$pid" 2>/dev/null || true
      wait_for_exit "$pid"
      stopped=1
    fi
    rm -f "$pid_file"
  fi

  # The runtime may have been started outside this script. Match its command
  # line by the config basename so a plain `restart` still replaces it.
  if command -v pgrep >/dev/null 2>&1; then
    local pids
    pids="$(pgrep -f "pokrov-runtime.*--config[= ].*${config_base}" || true)"
    for pid in $pids; do
      if [[ "$pid" == "$$" ]]; then
        continue
      fi
      if is_runtime_pid "$pid"; then
        echo "stopping pokrov-runtime pid $pid"
        kill "$pid" 2>/dev/null || true
        wait_for_exit "$pid"
        stopped=1
      fi
    done
  fi

  if [[ "$stopped" -eq 0 ]]; then
    echo "no running pokrov-runtime found"
  fi
}

start_runtime() {
  echo "building pokrov-runtime"
  cargo build -p pokrov-runtime --features ner

  mkdir -p "$(dirname "$pid_file")"
  # The shell PID becomes the runtime PID after exec.
  echo "$$" > "$pid_file"
  echo "starting pokrov-runtime with $CONFIG"
  exec "$target_dir/debug/pokrov-runtime" --config "$CONFIG"
}

case "$action" in
  stop)
    stop_runtime
    ;;
  start|restart)
    stop_runtime
    start_runtime
    ;;
  *)
    echo "usage: $0 [start|stop|restart] [config]" >&2
    exit 2
    ;;
esac
