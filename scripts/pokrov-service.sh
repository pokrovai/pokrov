#!/usr/bin/env bash
set -euo pipefail

# Installs and controls Pokrov as a per-user macOS LaunchAgent without sudo.
# The installed binary runs with the repository root as its working directory,
# so relative file: references and model paths in the config resolve there.
# launchd does not inherit the user's shell environment: prefer file: references.

# An exported CDPATH makes `cd` print the selected directory, which would
# corrupt the captured script and repository roots below.
unset CDPATH

LABEL="ai.pokrov.runtime"
BINARY_NAME="pokrov-runtime"

SCRIPT_PATH="$0"
CALLER_CWD="$PWD"
HOME_DIR=""
LAUNCH_AGENTS_DIR=""
PLIST=""
INSTALL_DIR=""
INSTALLED_BINARY=""
LOG_DIR=""
STDOUT_LOG=""
STDERR_LOG=""
REPO_ROOT=""
CONFIG_PATH=""
RELEASE_BINARY=""
SERVICE_UID=""

die() {
  printf 'error: %s\n' "$1" >&2
  exit 1
}

usage_error() {
  printf 'usage: %s %s\n' "$SCRIPT_PATH" "$1" >&2
  exit 2
}

require_safe_path() {
  local name="$1"
  local value="$2"
  if [[ -z "$value" ]]; then
    die "$name path is empty"
  fi
  if [[ "$value" == *$'\n'* || "$value" == *$'\r'* ]]; then
    die "$name path contains a newline or carriage return; refusing"
  fi
}

init_paths() {
  if [[ -z "${HOME:-}" ]]; then
    die "HOME is not set"
  fi
  HOME_DIR="$HOME"
  require_safe_path "HOME" "$HOME_DIR"

  LAUNCH_AGENTS_DIR="$HOME_DIR/Library/LaunchAgents"
  PLIST="$LAUNCH_AGENTS_DIR/$LABEL.plist"
  INSTALL_DIR="$HOME_DIR/Library/Application Support/Pokrov"
  INSTALLED_BINARY="$INSTALL_DIR/$BINARY_NAME"
  LOG_DIR="$HOME_DIR/Library/Logs/Pokrov"
  STDOUT_LOG="$LOG_DIR/$BINARY_NAME.out.log"
  STDERR_LOG="$LOG_DIR/$BINARY_NAME.err.log"

  local script_dir
  if ! script_dir="$(cd -- "$(dirname "$SCRIPT_PATH")" && pwd -P)"; then
    die "cannot resolve the directory containing $SCRIPT_PATH"
  fi
  if ! REPO_ROOT="$(cd -- "$script_dir/.." && pwd -P)"; then
    die "cannot resolve the repository root from $script_dir"
  fi
  require_safe_path "repository root" "$REPO_ROOT"

  SERVICE_UID="$(id -u)"
}

require_macos() {
  local os_name
  os_name="$(uname -s)"
  if [[ "$os_name" != "Darwin" ]]; then
    die "Pokrov service manager supports macOS only (detected $os_name)"
  fi
}

agent_loaded() {
  launchctl print "gui/$SERVICE_UID/$LABEL" >/dev/null 2>&1
}

xml_escape() {
  # sed, not Bash ${value//...}: Bash treats '&' in a replacement as the
  # matched text, which would turn '&lt;' into '<lt;'.
  printf '%s' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g'
}

print_log_paths() {
  printf 'logs:\n  %s\n  %s\n' "$STDOUT_LOG" "$STDERR_LOG"
}

report_launch_failure() {
  printf 'plist: %s\n' "$PLIST" >&2
  printf 'logs:\n  %s\n  %s\n' "$STDOUT_LOG" "$STDERR_LOG" >&2
}

resolve_config() {
  local raw="$1"
  local dir
  local base

  require_safe_path "config" "$raw"
  if [[ "$raw" == /* ]]; then
    CONFIG_PATH="$raw"
  else
    CONFIG_PATH="$CALLER_CWD/$raw"
  fi
  if [[ ! -f "$CONFIG_PATH" ]]; then
    die "config file not found: $CONFIG_PATH (create it from config/pokrov.example.yaml or pass a path)"
  fi

  dir="$(dirname "$CONFIG_PATH")"
  base="$(basename "$CONFIG_PATH")"
  if ! dir="$(cd -- "$dir" && pwd -P)"; then
    die "cannot resolve the config directory: $dir"
  fi
  if [[ "$dir" == "/" ]]; then
    CONFIG_PATH="/$base"
  else
    CONFIG_PATH="$dir/$base"
  fi
  require_safe_path "config" "$CONFIG_PATH"
}

build_release() {
  local features
  local target_dir

  # An explicitly empty POKROV_SERVICE_FEATURES means "build without --features".
  features="${POKROV_SERVICE_FEATURES-ner}"
  if ! command -v cargo >/dev/null 2>&1; then
    die "cargo not found on PATH; install Rust or open a shell where cargo works"
  fi

  if [[ -n "$features" ]]; then
    printf 'building release %s with features: %s\n' "$BINARY_NAME" "$features"
    cargo build --release -p pokrov-runtime --features "$features"
  else
    printf 'building release %s without extra features\n' "$BINARY_NAME"
    cargo build --release -p pokrov-runtime
  fi

  target_dir="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"
  if [[ "$target_dir" != /* ]]; then
    target_dir="$REPO_ROOT/$target_dir"
  fi
  RELEASE_BINARY="$target_dir/release/$BINARY_NAME"
  if [[ ! -x "$RELEASE_BINARY" ]]; then
    die "release binary not found after build: $RELEASE_BINARY"
  fi
}

write_plist() {
  local tmp
  local escaped_binary
  local escaped_config
  local escaped_workdir
  local escaped_stdout
  local escaped_stderr

  require_safe_path "installed binary" "$INSTALLED_BINARY"
  require_safe_path "config" "$CONFIG_PATH"
  require_safe_path "working directory" "$REPO_ROOT"
  require_safe_path "stdout log" "$STDOUT_LOG"
  require_safe_path "stderr log" "$STDERR_LOG"

  escaped_binary="$(xml_escape "$INSTALLED_BINARY")"
  escaped_config="$(xml_escape "$CONFIG_PATH")"
  escaped_workdir="$(xml_escape "$REPO_ROOT")"
  escaped_stdout="$(xml_escape "$STDOUT_LOG")"
  escaped_stderr="$(xml_escape "$STDERR_LOG")"

  tmp="$(mktemp "$LAUNCH_AGENTS_DIR/.$LABEL.plist.XXXXXX")" || die "failed to create a temporary plist in $LAUNCH_AGENTS_DIR"
  if ! cat > "$tmp" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>$LABEL</string>
	<key>ProgramArguments</key>
	<array>
		<string>$escaped_binary</string>
		<string>--config</string>
		<string>$escaped_config</string>
	</array>
	<key>WorkingDirectory</key>
	<string>$escaped_workdir</string>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ThrottleInterval</key>
	<integer>10</integer>
	<key>Umask</key>
	<integer>63</integer>
	<key>StandardOutPath</key>
	<string>$escaped_stdout</string>
	<key>StandardErrorPath</key>
	<string>$escaped_stderr</string>
</dict>
</plist>
EOF
  then
    rm -f "$tmp"
    die "failed to write the temporary plist: $tmp"
  fi

  if ! chmod 644 "$tmp"; then
    rm -f "$tmp"
    die "failed to set plist permissions: $tmp"
  fi
  if ! mv -f "$tmp" "$PLIST"; then
    rm -f "$tmp"
    die "failed to install plist: $PLIST"
  fi
}

bootout_agent() {
  if ! agent_loaded; then
    return 1
  fi
  if ! launchctl bootout "gui/$SERVICE_UID/$LABEL"; then
    # A concurrent stop can win the race; it is only an error if the agent
    # remains loaded after bootout fails.
    if agent_loaded; then
      die "failed to unload LaunchAgent $LABEL"
    fi
  fi
  return 0
}

require_installed() {
  if [[ ! -f "$PLIST" ]]; then
    die "Pokrov service is not installed; run: $SCRIPT_PATH install [config]"
  fi
  if [[ ! -x "$INSTALLED_BINARY" ]]; then
    die "installed binary is missing: $INSTALLED_BINARY; run: $SCRIPT_PATH install [config]"
  fi
}

cmd_install() {
  if [[ $# -gt 1 ]]; then
    usage_error "install [config]"
  fi

  local raw_config
  if [[ $# -eq 1 ]]; then
    raw_config="$1"
  else
    raw_config="$REPO_ROOT/env/pokrov.local.yaml"
  fi
  resolve_config "$raw_config"

  if [[ ! -x "$REPO_ROOT/scripts/run-pokrov-local.sh" ]]; then
    die "missing executable foreground runner: $REPO_ROOT/scripts/run-pokrov-local.sh"
  fi

  printf 'config: %s\n' "$CONFIG_PATH"
  if ! cd -- "$REPO_ROOT"; then
    die "cannot change to repository root: $REPO_ROOT"
  fi
  build_release

  if agent_loaded; then
    printf 'unloading existing LaunchAgent: %s\n' "$LABEL"
    bootout_agent || true
  fi

  printf 'stopping foreground %s for %s (if any)\n' "$BINARY_NAME" "$CONFIG_PATH"
  "$REPO_ROOT/scripts/run-pokrov-local.sh" stop "$CONFIG_PATH"

  if ! mkdir -p "$INSTALL_DIR" "$LOG_DIR" "$LAUNCH_AGENTS_DIR"; then
    die "failed to create the install, log, or LaunchAgents directory"
  fi
  if ! install -m 755 "$RELEASE_BINARY" "$INSTALLED_BINARY"; then
    die "failed to install binary at $INSTALLED_BINARY"
  fi
  printf 'installed binary: %s\n' "$INSTALLED_BINARY"

  write_plist
  printf 'wrote LaunchAgent: %s\n' "$PLIST"

  # bootstrap loads the agent, and RunAtLoad starts it immediately.
  if ! launchctl bootstrap "gui/$SERVICE_UID" "$PLIST"; then
    report_launch_failure
    die "failed to load LaunchAgent $LABEL"
  fi
  printf 'LaunchAgent loaded: %s\n' "$LABEL"
  print_log_paths
}

cmd_uninstall() {
  if [[ $# -ne 0 ]]; then
    usage_error "uninstall"
  fi

  if bootout_agent; then
    printf 'LaunchAgent unloaded: %s\n' "$LABEL"
  fi

  if [[ -f "$PLIST" ]]; then
    if ! rm -f "$PLIST"; then
      die "failed to remove plist: $PLIST"
    fi
    printf 'removed plist: %s\n' "$PLIST"
  fi
  if [[ -f "$INSTALLED_BINARY" ]]; then
    if ! rm -f "$INSTALLED_BINARY"; then
      die "failed to remove installed binary: $INSTALLED_BINARY"
    fi
    printf 'removed binary: %s\n' "$INSTALLED_BINARY"
  fi

  printf 'kept config and logs; logs remain in: %s\n' "$LOG_DIR"
}

cmd_start() {
  if [[ $# -ne 0 ]]; then
    usage_error "start"
  fi
  require_installed

  if agent_loaded; then
    if ! launchctl kickstart "gui/$SERVICE_UID/$LABEL"; then
      report_launch_failure
      die "failed to start LaunchAgent $LABEL"
    fi
    printf 'LaunchAgent started: %s\n' "$LABEL"
  else
    if ! launchctl bootstrap "gui/$SERVICE_UID" "$PLIST"; then
      report_launch_failure
      die "failed to load LaunchAgent $LABEL"
    fi
    printf 'LaunchAgent loaded and started: %s\n' "$LABEL"
  fi
}

cmd_stop() {
  if [[ $# -ne 0 ]]; then
    usage_error "stop"
  fi

  if bootout_agent; then
    printf 'LaunchAgent stopped: %s\n' "$LABEL"
  else
    printf 'LaunchAgent not loaded: %s\n' "$LABEL"
  fi
}

cmd_restart() {
  if [[ $# -ne 0 ]]; then
    usage_error "restart"
  fi
  require_installed

  if agent_loaded; then
    if ! launchctl kickstart -k "gui/$SERVICE_UID/$LABEL"; then
      report_launch_failure
      die "failed to restart LaunchAgent $LABEL"
    fi
    printf 'LaunchAgent restarted: %s\n' "$LABEL"
  else
    if ! launchctl bootstrap "gui/$SERVICE_UID" "$PLIST"; then
      report_launch_failure
      die "failed to load LaunchAgent $LABEL"
    fi
    printf 'LaunchAgent loaded and started: %s\n' "$LABEL"
  fi
}

cmd_status() {
  if [[ $# -ne 0 ]]; then
    usage_error "status"
  fi

  printf 'Pokrov runtime service (%s)\n' "$LABEL"
  if [[ ! -f "$PLIST" ]]; then
    printf '  status: not installed\n'
    printf '  install: %s install [config]\n' "$SCRIPT_PATH"
  else
    printf '  plist: %s\n' "$PLIST"
    if [[ -x "$INSTALLED_BINARY" ]]; then
      printf '  binary: %s\n' "$INSTALLED_BINARY"
    else
      printf '  binary: missing (%s)\n' "$INSTALLED_BINARY"
    fi

    local print_output
    if print_output="$(launchctl print "gui/$SERVICE_UID/$LABEL" 2>/dev/null)"; then
      local state
      local pid
      state="$(printf '%s\n' "$print_output" | sed -n 's/^[[:space:]]*state = //p' | head -n 1)"
      pid="$(printf '%s\n' "$print_output" | sed -n 's/^[[:space:]]*pid = //p' | head -n 1)"
      printf '  status: loaded\n'
      if [[ -n "$state" ]]; then
        printf '  state: %s\n' "$state"
      else
        printf '  state: unknown\n'
      fi
      if [[ -n "$pid" ]]; then
        printf '  pid: %s\n' "$pid"
      fi
    else
      printf '  status: installed, not loaded\n'
    fi
  fi

  printf '  logs:\n'
  printf '    %s\n' "$STDOUT_LOG"
  printf '    %s\n' "$STDERR_LOG"
}

cmd_logs() {
  local follow=0
  local lines=50
  local logs_to_tail

  while [[ $# -gt 0 ]]; do
    case "$1" in
      -f)
        follow=1
        shift
        ;;
      -n)
        if [[ $# -lt 2 ]]; then
          usage_error "logs [-f] [-n N]"
        fi
        lines="$2"
        shift 2
        ;;
      -n*)
        lines="${1#-n}"
        shift
        ;;
      *)
        usage_error "logs [-f] [-n N]"
        ;;
    esac
  done

  case "$lines" in
    ''|*[!0-9]*)
      die "logs: -n expects a non-negative integer"
      ;;
  esac

  logs_to_tail=()
  if [[ -f "$STDOUT_LOG" ]]; then
    logs_to_tail+=("$STDOUT_LOG")
  fi
  if [[ -f "$STDERR_LOG" ]]; then
    logs_to_tail+=("$STDERR_LOG")
  fi

  if [[ "${#logs_to_tail[@]}" -eq 0 ]]; then
    printf 'no log files yet: %s\n' "$LOG_DIR"
    return 0
  fi

  if [[ "$follow" -eq 1 ]]; then
    exec tail -n "$lines" -f "${logs_to_tail[@]}"
  else
    tail -n "$lines" "${logs_to_tail[@]}"
  fi
}

print_help() {
  cat <<EOF
Usage: $SCRIPT_PATH <command> [options]

Manage Pokrov as a per-user macOS LaunchAgent. No sudo is required.

Commands:
  install [config]   Build release, install the binary and LaunchAgent, start it
  uninstall          Stop the LaunchAgent and remove the plist and binary
  start              Load and start the service
  stop               Stop and unload the service (idempotent)
  restart            Restart the service
  status             Show install and launchd state
  logs [-f] [-n N]   Tail logs (50 lines by default); -f follows
  help               Show this help

Config:
  install defaults to env/pokrov.local.yaml in the repository root.
  A relative config path is resolved from the current directory.

LaunchAgent:
  label:  $LABEL
  plist:  ~/Library/LaunchAgents/$LABEL.plist
  binary: ~/Library/Application Support/Pokrov/$BINARY_NAME
  logs:   ~/Library/Logs/Pokrov/$BINARY_NAME.out.log
          ~/Library/Logs/Pokrov/$BINARY_NAME.err.log

Environment:
  POKROV_SERVICE_FEATURES  Cargo features for the release build (default: ner;
                           set empty to build without --features)
  CARGO_TARGET_DIR         Cargo target directory (default: <repo>/target)

The service runs with the repository root as its working directory, so relative
file: references and model paths in the config resolve there. launchd does not
inherit shell environment variables: prefer file: references over env:.
EOF
}

main() {
  local command="help"
  if [[ $# -gt 0 ]]; then
    command="$1"
    shift
  fi

  case "$command" in
    install)
      require_macos
      cmd_install "$@"
      ;;
    uninstall)
      require_macos
      cmd_uninstall "$@"
      ;;
    start)
      require_macos
      cmd_start "$@"
      ;;
    stop)
      require_macos
      cmd_stop "$@"
      ;;
    restart)
      require_macos
      cmd_restart "$@"
      ;;
    status)
      require_macos
      cmd_status "$@"
      ;;
    logs)
      require_macos
      cmd_logs "$@"
      ;;
    help|-h|--help)
      print_help
      ;;
    *)
      printf 'error: unknown command: %s\n' "$command" >&2
      printf 'usage: %s <install|uninstall|start|stop|restart|status|logs|help>\n' "$SCRIPT_PATH" >&2
      exit 2
      ;;
  esac
}

init_paths
main "$@"
