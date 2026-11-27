#!/usr/bin/env bash
set -euo pipefail

# Installs and controls Pokrov as a per-user macOS LaunchAgent without sudo.
# install builds pokrov-runtime from source by default; --binary, --archive,
# and --url install a prebuilt runtime without cargo.
# The installed binary runs with the repository root as its working directory,
# so relative file: references and model paths in the config resolve there.
# launchd does not inherit the user's shell environment: prefer file: references,
# or install with --env-file to source a local env file through a small wrapper.

# An exported CDPATH makes `cd` print the selected directory, which would
# corrupt the captured script and repository roots below.
unset CDPATH

LABEL="ai.pokrov.runtime"
BINARY_NAME="pokrov-runtime"
WRAPPER_NAME="$BINARY_NAME-wrapper"

SCRIPT_PATH="$0"
CALLER_CWD="$PWD"
HOME_DIR=""
LAUNCH_AGENTS_DIR=""
PLIST=""
INSTALL_DIR=""
INSTALLED_BINARY=""
INSTALLED_WRAPPER=""
WRAPPER_SOURCE=""
LOG_DIR=""
STDOUT_LOG=""
STDERR_LOG=""
REPO_ROOT=""
CONFIG_PATH=""
ENV_FILE=""
RELEASE_BINARY=""
RESOLVED_FILE=""
TMP_DIR=""
SERVICE_UID=""

die() {
  printf 'error: %s\n' "$1" >&2
  exit 1
}

usage_error() {
  printf 'usage: %s %s\n' "$SCRIPT_PATH" "$1" >&2
  exit 2
}

cleanup() {
  if [[ -n "$TMP_DIR" && -d "$TMP_DIR" ]]; then
    rm -rf "$TMP_DIR"
  fi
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
  INSTALLED_WRAPPER="$INSTALL_DIR/$WRAPPER_NAME"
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
  WRAPPER_SOURCE="$REPO_ROOT/scripts/pokrov-service-run.sh"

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

warn_env_file_permissions() {
  local mode

  # stat -f is macOS/BSD syntax; this installer runs on macOS only. The env
  # file is sourced as shell, so group/world-writable or readable modes are
  # a real credential risk even though the file stays outside the plist.
  mode="$(/usr/bin/stat -f '%Lp' "$ENV_FILE" 2>/dev/null || true)"
  if [[ -z "$mode" ]]; then
    return 0
  fi
  if printf '%s' "$mode" | grep -Eq '[1-7][0-7]$'; then
    printf 'warning: env file is accessible to group or others (mode %s): %s\n' "$mode" "$ENV_FILE" >&2
    printf 'warning: recommend restricting it with: chmod 600 %s\n' "$ENV_FILE" >&2
  fi
}

resolve_env_file() {
  local raw="$1"
  local dir
  local base

  require_safe_path "env file" "$raw"
  if [[ "$raw" == /* ]]; then
    ENV_FILE="$raw"
  else
    ENV_FILE="$CALLER_CWD/$raw"
  fi
  if [[ ! -f "$ENV_FILE" ]]; then
    die "env file not found: $ENV_FILE (create it with mode 600; see config/pokrov.service.env.example)"
  fi
  if [[ ! -r "$ENV_FILE" ]]; then
    die "env file is not readable: $ENV_FILE"
  fi

  dir="$(dirname "$ENV_FILE")"
  base="$(basename "$ENV_FILE")"
  if ! dir="$(cd -- "$dir" && pwd -P)"; then
    die "cannot resolve the env file directory: $dir"
  fi
  if [[ "$dir" == "/" ]]; then
    ENV_FILE="/$base"
  else
    ENV_FILE="$dir/$base"
  fi
  require_safe_path "env file" "$ENV_FILE"
  warn_env_file_permissions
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

resolve_caller_file() {
  local raw="$1"
  local name="$2"

  require_safe_path "$name" "$raw"
  if [[ "$raw" == /* ]]; then
    RESOLVED_FILE="$raw"
  else
    RESOLVED_FILE="$CALLER_CWD/$raw"
  fi
  if [[ ! -f "$RESOLVED_FILE" ]]; then
    die "$name not found: $RESOLVED_FILE"
  fi
  require_safe_path "$name" "$RESOLVED_FILE"
}

validate_prebuilt_binary() {
  local path="$1"

  require_safe_path "prebuilt binary" "$path"
  if [[ ! -f "$path" ]]; then
    die "prebuilt binary not found: $path"
  fi
  if [[ ! -x "$path" ]]; then
    die "prebuilt binary is not executable: $path"
  fi
}

strip_quarantine() {
  local target="$1"

  # A binary downloaded with a browser or extracted from a quarantined archive
  # can be refused by launchd. Strip the attribute from the installed copy only.
  if [[ -x /usr/bin/xattr ]]; then
    /usr/bin/xattr -dr com.apple.quarantine "$target" >/dev/null 2>&1 || true
  fi
}

extract_archive() {
  local archive="$1"
  local destination="$2"

  if ! mkdir -p "$destination"; then
    die "failed to create the archive extraction directory: $destination"
  fi

  case "$archive" in
    *.tar.gz)
      if ! tar -xzf "$archive" -C "$destination"; then
        die "failed to extract tar.gz archive: $archive"
      fi
      ;;
    *.zip)
      local ditto_bin="/usr/bin/ditto"
      if [[ ! -x "$ditto_bin" ]]; then
        ditto_bin="$(command -v ditto)" || die "ditto not found; it is required to extract .zip archives"
      fi
      if ! "$ditto_bin" -x -k "$archive" "$destination"; then
        die "failed to extract zip archive: $archive"
      fi
      ;;
    *)
      die "unsupported archive type (expected .tar.gz or .zip): $archive"
      ;;
  esac
}

find_archive_binary() {
  local directory="$1"
  local binary=""
  local count=0
  local candidate

  while IFS= read -r -d '' candidate; do
    count=$((count + 1))
    binary="$candidate"
  done < <(find "$directory" -type f -name "$BINARY_NAME" -print0 2>/dev/null)

  case "$count" in
    0)
      die "archive does not contain $BINARY_NAME"
      ;;
    1)
      printf '%s\n' "$binary"
      ;;
    *)
      die "archive contains more than one $BINARY_NAME; expected exactly one"
      ;;
  esac
}

normalize_sha256() {
  local hex="$1"
  hex="$(printf '%s' "$hex" | tr '[:upper:]' '[:lower:]')"
  case "$hex" in
    ''|*[!0-9a-f]*)
      die "invalid SHA-256 (expected 64 hex characters): $1"
      ;;
  esac
  if [[ "${#hex}" -ne 64 ]]; then
    die "invalid SHA-256 (expected 64 hex characters): $1"
  fi
  printf '%s\n' "$hex"
}

verify_sha256() {
  local archive="$1"
  local expected="$2"
  local shasum_bin
  local actual

  if [[ -x /usr/bin/shasum ]]; then
    shasum_bin="/usr/bin/shasum"
  else
    shasum_bin="$(command -v shasum)" || die "shasum not found; it is required for --sha256"
  fi
  actual="$("$shasum_bin" -a 256 "$archive" | awk '{print $1}')" \
    || die "failed to compute SHA-256 for $archive"
  actual="$(printf '%s' "$actual" | tr '[:upper:]' '[:lower:]')"
  if [[ "$actual" != "$expected" ]]; then
    die "SHA-256 mismatch for $archive: expected $expected, got $actual"
  fi
  printf 'sha256 verified: %s\n' "$archive"
}

download_archive() {
  local url="$1"
  local destination="$2"
  local curl_bin

  case "$url" in
    *$'\n'*|*$'\r'*)
      die "--url contains a newline or carriage return; refusing"
      ;;
    https://?*)
      ;;
    *)
      die "--url must use HTTPS: $url"
      ;;
  esac
  if [[ -x /usr/bin/curl ]]; then
    curl_bin="/usr/bin/curl"
  else
    curl_bin="$(command -v curl)" || die "curl not found; it is required for --url"
  fi
  printf 'downloading runtime archive: %s\n' "$url"
  if ! "$curl_bin" --fail --location --proto '=https' --proto-redir '=https' \
    --silent --show-error --output "$destination" "$url"; then
    die "failed to download runtime archive: $url"
  fi
}

stage_prebuilt_release() {
  local mode="$1"
  local source="$2"
  local sha256="$3"
  local archive
  local extracted

  if [[ "$mode" == "binary" ]]; then
    resolve_caller_file "$source" "binary"
    validate_prebuilt_binary "$RESOLVED_FILE"
    RELEASE_BINARY="$RESOLVED_FILE"
  else
    TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pokrov-runtime.XXXXXX")" \
      || die "failed to create a temporary extraction directory"
    trap cleanup EXIT

    case "$mode" in
      archive)
        resolve_caller_file "$source" "archive"
        archive="$RESOLVED_FILE"
        ;;
      url)
        case "${source%%\?*}" in
          *.tar.gz)
            archive="$TMP_DIR/pokrov-runtime.tar.gz"
            ;;
          *.zip)
            archive="$TMP_DIR/pokrov-runtime.zip"
            ;;
          *)
            die "--url must point to a .tar.gz or .zip archive: $source"
            ;;
        esac
        download_archive "$source" "$archive"
        ;;
      *)
        die "internal error: unknown install mode: $mode"
        ;;
    esac

    if [[ -n "$sha256" ]]; then
      verify_sha256 "$archive" "$sha256"
    fi
    extracted="$TMP_DIR/extracted"
    extract_archive "$archive" "$extracted"
    RELEASE_BINARY="$(find_archive_binary "$extracted")"
    validate_prebuilt_binary "$RELEASE_BINARY"
  fi

  printf 'prebuilt binary: %s\n' "$RELEASE_BINARY"
}

require_wrapper_source() {
  require_safe_path "wrapper source" "$WRAPPER_SOURCE"
  if [[ ! -f "$WRAPPER_SOURCE" ]]; then
    die "missing service wrapper: $WRAPPER_SOURCE"
  fi
  if [[ ! -x "$WRAPPER_SOURCE" ]]; then
    die "service wrapper is not executable: $WRAPPER_SOURCE"
  fi
}

install_wrapper() {
  require_safe_path "installed wrapper" "$INSTALLED_WRAPPER"
  require_wrapper_source
  if ! install -m 700 "$WRAPPER_SOURCE" "$INSTALLED_WRAPPER"; then
    die "failed to install wrapper at $INSTALLED_WRAPPER"
  fi
}

write_plist() {
  local tmp
  local escaped_binary
  local escaped_config
  local escaped_wrapper
  local escaped_env
  local escaped_workdir
  local escaped_stdout
  local escaped_stderr
  local program_arguments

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

  if [[ -n "$ENV_FILE" ]]; then
    require_safe_path "installed wrapper" "$INSTALLED_WRAPPER"
    require_safe_path "env file" "$ENV_FILE"
    escaped_wrapper="$(xml_escape "$INSTALLED_WRAPPER")"
    escaped_env="$(xml_escape "$ENV_FILE")"
    # The wrapper sources the env file outside the plist; no EnvironmentVariables
    # entry means credentials never appear in the LaunchAgent.
    program_arguments="$(printf '\t\t<string>%s</string>\n\t\t<string>--binary</string>\n\t\t<string>%s</string>\n\t\t<string>--config</string>\n\t\t<string>%s</string>\n\t\t<string>--env-file</string>\n\t\t<string>%s</string>' \
      "$escaped_wrapper" "$escaped_binary" "$escaped_config" "$escaped_env")"
  else
    program_arguments="$(printf '\t\t<string>%s</string>\n\t\t<string>--config</string>\n\t\t<string>%s</string>' \
      "$escaped_binary" "$escaped_config")"
  fi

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
$program_arguments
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
  if grep -q '<string>--env-file</string>' "$PLIST" 2>/dev/null; then
    if [[ ! -x "$INSTALLED_WRAPPER" ]]; then
      die "installed wrapper is missing: $INSTALLED_WRAPPER; run: $SCRIPT_PATH install --env-file PATH [config]"
    fi
  fi
}

cmd_install() {
  local mode=""
  local binary_path=""
  local archive_path=""
  local download_url=""
  local sha256=""
  local raw_config=""
  local config_set=0
  local env_file_path=""
  local env_file_set=0
  local option

  while [[ $# -gt 0 ]]; do
    option="$1"
    case "$option" in
      --binary|--archive|--url)
        if [[ $# -lt 2 || -z "$2" || "$2" == --* ]]; then
          usage_error "install [--binary PATH | --archive PATH | --url URL] [--sha256 HEX] [--env-file PATH] [config]"
        fi
        if [[ -n "$mode" ]]; then
          die "install accepts only one of --binary, --archive, or --url"
        fi
        mode="${option#--}"
        case "$option" in
          --binary)
            binary_path="$2"
            ;;
          --archive)
            archive_path="$2"
            ;;
          --url)
            download_url="$2"
            ;;
        esac
        shift 2
        ;;
      --sha256)
        if [[ $# -lt 2 || -z "$2" || "$2" == --* ]]; then
          usage_error "install --sha256 HEX [--archive PATH | --url URL]"
        fi
        sha256="$(normalize_sha256 "$2")"
        shift 2
        ;;
      --env-file)
        if [[ $# -lt 2 || -z "$2" || "$2" == --* ]]; then
          usage_error "install --env-file PATH [--binary PATH | --archive PATH | --url URL] [--sha256 HEX] [config]"
        fi
        if [[ "$env_file_set" -eq 1 ]]; then
          die "install accepts at most one --env-file"
        fi
        env_file_path="$2"
        env_file_set=1
        shift 2
        ;;
      --)
        shift
        while [[ $# -gt 0 ]]; do
          if [[ "$config_set" -eq 1 ]]; then
            usage_error "install [--binary PATH | --archive PATH | --url URL] [--sha256 HEX] [--env-file PATH] [config]"
          fi
          raw_config="$1"
          config_set=1
          shift
        done
        ;;
      -?*)
        usage_error "install [--binary PATH | --archive PATH | --url URL] [--sha256 HEX] [--env-file PATH] [config]"
        ;;
      *)
        if [[ "$config_set" -eq 1 ]]; then
          usage_error "install [--binary PATH | --archive PATH | --url URL] [--sha256 HEX] [--env-file PATH] [config]"
        fi
        raw_config="$1"
        config_set=1
        shift
        ;;
    esac
  done

  if [[ "$config_set" -eq 0 ]]; then
    raw_config="$REPO_ROOT/env/pokrov.local.yaml"
  fi
  if [[ -n "$sha256" && "$mode" != "archive" && "$mode" != "url" ]]; then
    die "--sha256 requires --archive or --url"
  fi
  resolve_config "$raw_config"

  # Resolve and validate the env file (and wrapper) before building, staging,
  # bootout, or stopping anything, so a bad path cannot disturb the service.
  if [[ "$env_file_set" -eq 1 ]]; then
    resolve_env_file "$env_file_path"
    require_wrapper_source
  fi

  if [[ ! -x "$REPO_ROOT/scripts/run-pokrov-local.sh" ]]; then
    die "missing executable foreground runner: $REPO_ROOT/scripts/run-pokrov-local.sh"
  fi

  printf 'config: %s\n' "$CONFIG_PATH"
  if [[ -n "$ENV_FILE" ]]; then
    printf 'env file: %s\n' "$ENV_FILE"
  fi
  case "$mode" in
    "")
      if ! cd -- "$REPO_ROOT"; then
        die "cannot change to repository root: $REPO_ROOT"
      fi
      build_release
      ;;
    binary)
      stage_prebuilt_release "$mode" "$binary_path" ""
      ;;
    archive)
      stage_prebuilt_release "$mode" "$archive_path" "$sha256"
      ;;
    url)
      stage_prebuilt_release "$mode" "$download_url" "$sha256"
      ;;
  esac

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
  strip_quarantine "$INSTALLED_BINARY"
  printf 'installed binary: %s\n' "$INSTALLED_BINARY"

  if [[ -n "$ENV_FILE" ]]; then
    install_wrapper
    printf 'installed wrapper: %s\n' "$INSTALLED_WRAPPER"
  elif [[ -f "$INSTALLED_WRAPPER" ]]; then
    if ! rm -f "$INSTALLED_WRAPPER"; then
      die "failed to remove stale wrapper: $INSTALLED_WRAPPER"
    fi
    printf 'removed stale wrapper: %s\n' "$INSTALLED_WRAPPER"
  fi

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
  if [[ -f "$INSTALLED_WRAPPER" ]]; then
    if ! rm -f "$INSTALLED_WRAPPER"; then
      die "failed to remove wrapper: $INSTALLED_WRAPPER"
    fi
    printf 'removed wrapper: %s\n' "$INSTALLED_WRAPPER"
  fi

  printf 'kept config, env file, and logs; logs remain in: %s\n' "$LOG_DIR"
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

plist_env_file() {
  sed -n '/<string>--env-file<\/string>/{n;s/^[[:space:]]*<string>\(.*\)<\/string>[[:space:]]*$/\1/p;q;}' "$PLIST"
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

    local env_path
    env_path="$(plist_env_file)"
    if [[ -n "$env_path" ]]; then
      if [[ -f "$INSTALLED_WRAPPER" ]]; then
        printf '  wrapper: %s\n' "$INSTALLED_WRAPPER"
      else
        printf '  wrapper: missing (%s)\n' "$INSTALLED_WRAPPER"
      fi
      if [[ -f "$env_path" && -r "$env_path" ]]; then
        printf '  env file: %s\n' "$env_path"
      else
        printf '  env file: missing or unreadable (%s)\n' "$env_path"
      fi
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
  install [options] [config]
                     Build or install the runtime, install the LaunchAgent, start it
  uninstall          Stop the LaunchAgent and remove the plist, binary, wrapper
  start              Load and start the service
  stop               Stop and unload the service (idempotent)
  restart            Restart the service
  status             Show install and launchd state
  logs [-f] [-n N]   Tail logs (50 lines by default); -f follows
  help               Show this help

Install options:
  --binary PATH      Install an existing $BINARY_NAME executable; no cargo
  --archive PATH     Install $BINARY_NAME from a .tar.gz or .zip archive
  --url URL          Download a .tar.gz or .zip over HTTPS, then install it
  --sha256 HEX       Verify the --archive/--url file against this SHA-256
  --env-file PATH    Source PATH at launch through an installed wrapper

  With no install options, install builds $BINARY_NAME from source with cargo.
  The --binary, --archive, and --url modes are mutually exclusive. --sha256 is
  valid only with --archive or --url, and a digest mismatch aborts the install.
  A prebuilt install does not copy or replace the config; a pokrov.example.yaml
  inside an archive is ignored.

  --env-file is optional and works with source and prebuilt installs. The file
  is trusted local shell input, referenced in place, and sourced with
  "set -a" before the runtime starts. Keep it mode 600. Only its path appears
  in the plist; values are never printed.

Config:
  install defaults to env/pokrov.local.yaml in the repository root.
  A relative config or env file path is resolved from the current directory.

Examples:
  $SCRIPT_PATH install
  $SCRIPT_PATH install ./my.yaml
  $SCRIPT_PATH install --env-file env/pokrov.service.env env/pokrov.local.yaml
  $SCRIPT_PATH install --binary ./$BINARY_NAME env/pokrov.local.yaml
  $SCRIPT_PATH install --archive ./pokrov-v1.0.0-macos-arm64.tar.gz
  $SCRIPT_PATH install --url https://example.com/pokrov-v1.0.0-macos-arm64.tar.gz --sha256 HEX

LaunchAgent:
  label:   $LABEL
  plist:   ~/Library/LaunchAgents/$LABEL.plist
  binary:  ~/Library/Application Support/Pokrov/$BINARY_NAME
  wrapper: ~/Library/Application Support/Pokrov/$WRAPPER_NAME (--env-file only)
  logs:    ~/Library/Logs/Pokrov/$BINARY_NAME.out.log
           ~/Library/Logs/Pokrov/$BINARY_NAME.err.log

Environment:
  POKROV_SERVICE_FEATURES  Cargo features for the source build (default: ner;
                           set empty to build without --features)
  CARGO_TARGET_DIR         Cargo target directory for the source build
                           (default: <repo>/target)

The service runs with the repository root as its working directory, so relative
file: references and model paths in the config resolve there. launchd does not
inherit shell environment variables: prefer file: references over env:, or
install with --env-file. Restart the service after changing the env file; the
file is referenced in place and is never copied.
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
