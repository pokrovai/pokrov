#!/usr/bin/env bash
set -euo pipefail

# Installs and controls the optional Pokrov menu bar helper as a per-user
# macOS LaunchAgent. No sudo and no extra Rust dependencies are required. By
# default the helper is compiled from macos/PokrovMenuBar/PokrovMenuBar.m with
# the system Objective-C toolchain; prebuilt app bundles or executables from a
# GitHub Release can be installed instead, without clang. The helper talks to
# the ai.pokrov.runtime service through launchctl.

# An exported CDPATH makes `cd` print the selected directory, which would
# corrupt the captured script directories below.
unset CDPATH

LABEL="ai.pokrov.menubar"
SERVICE_LABEL="ai.pokrov.runtime"
APP_NAME="PokrovMenuBar.app"
EXECUTABLE_NAME="PokrovMenuBar"

SCRIPT_PATH="$0"
HOME_DIR=""
SCRIPT_DIR=""
SOURCE_PATH=""
INFO_PLIST_SOURCE=""
CLANG=""
LAUNCH_AGENTS_DIR=""
PLIST=""
APP_SUPPORT_DIR=""
APP_BUNDLE=""
APP_EXECUTABLE=""
APP_INFO_PLIST=""
LOG_DIR=""
STDOUT_LOG=""
STDERR_LOG=""
TRAY_UID=""
TMP_DIR=""
STAGING_APP=""
BACKUP_APP=""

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
  APP_SUPPORT_DIR="$HOME_DIR/Library/Application Support/Pokrov"
  APP_BUNDLE="$APP_SUPPORT_DIR/$APP_NAME"
  APP_EXECUTABLE="$APP_BUNDLE/Contents/MacOS/$EXECUTABLE_NAME"
  APP_INFO_PLIST="$APP_BUNDLE/Contents/Info.plist"
  LOG_DIR="$HOME_DIR/Library/Logs/Pokrov"
  STDOUT_LOG="$LOG_DIR/menubar.out.log"
  STDERR_LOG="$LOG_DIR/menubar.err.log"

  local script_dir
  if ! script_dir="$(cd -- "$(dirname "$SCRIPT_PATH")" && pwd -P)"; then
    die "cannot resolve the directory containing $SCRIPT_PATH"
  fi
  SCRIPT_DIR="$script_dir"
  local repo_dir
  repo_dir="$(cd -- "$SCRIPT_DIR/.." && pwd -P)"
  SOURCE_PATH="$repo_dir/macos/PokrovMenuBar/PokrovMenuBar.m"
  INFO_PLIST_SOURCE="$repo_dir/macos/PokrovMenuBar/Info.plist"
  require_safe_path "Objective-C source" "$SOURCE_PATH"
  require_safe_path "Info.plist template" "$INFO_PLIST_SOURCE"

  TRAY_UID="$(id -u)"
}

require_macos() {
  local os_name
  os_name="$(uname -s)"
  if [[ "$os_name" != "Darwin" ]]; then
    die "Pokrov menu bar helper supports macOS only (detected $os_name)"
  fi
}

agent_loaded() {
  /bin/launchctl print "gui/$TRAY_UID/$LABEL" >/dev/null 2>&1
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

cleanup() {
  local path
  for path in "$STAGING_APP" "$TMP_DIR" "$BACKUP_APP"; do
    if [[ -n "$path" ]]; then
      rm -rf "$path" 2>/dev/null || true
    fi
  done
}

resolve_clang() {
  if [[ -x /usr/bin/clang ]]; then
    CLANG="/usr/bin/clang"
  elif command -v clang >/dev/null 2>&1; then
    CLANG="$(command -v clang)"
  else
    die "clang not found; install the Xcode command line tools"
  fi
}

service_config_from_plist() {
  local service_plist
  local config
  service_plist="$HOME_DIR/Library/LaunchAgents/$SERVICE_LABEL.plist"
  [[ -f "$service_plist" ]] || return 1
  # The runtime LaunchAgent passes: <binary> --config <config>.
  config="$(/usr/bin/plutil -extract ProgramArguments.2 raw "$service_plist" 2>/dev/null)" || return 1
  if [[ -z "$config" || "$config" == *$'\n'* || "$config" == *$'\r'* ]]; then
    return 1
  fi
  printf '%s\n' "$config"
}

parse_server_port() {
  local config="$1"
  local port
  # Only a simple top-level server: block is supported. The block ends at the
  # next top-level key; the first port: entry inside it wins.
  port="$(awk '
    /^server:[[:space:]]*(#.*)?$/ { in_server = 1; next }
    in_server && /^[^[:space:]#]/ { exit }
    in_server && /^[[:space:]]+port[[:space:]]*:/ {
      line = $0
      sub(/^[[:space:]]+port[[:space:]]*:[[:space:]]*/, "", line)
      sub(/[[:space:]]*#.*$/, "", line)
      print line
      exit
    }
  ' "$config" | head -n 1 | tr -d "\"'[:space:]")"
  printf '%s\n' "$port"
}

normalize_server_port() {
  local port="$1"
  port="$(printf '%s' "$port" | sed -e 's/^0*//')"
  case "$port" in
    ''|*[!0-9]*)
      port=18080
      ;;
  esac
  if [[ "$port" -lt 1 || "$port" -gt 65535 ]]; then
    port=18080
  fi
  printf '%s\n' "$port"
}

derive_health_url() {
  local config=""
  local port=""
  if config="$(service_config_from_plist)"; then
    if [[ -f "$config" && -r "$config" ]]; then
      port="$(parse_server_port "$config")"
    fi
  fi
  port="$(normalize_server_port "$port")"
  printf 'http://127.0.0.1:%s/health\n' "$port"
}

normalize_health_url() {
  local raw="$1"
  local url
  if [[ -z "$raw" ]]; then
    die "health URL is empty"
  fi
  case "$raw" in
    *$'\n'*|*$'\r'*)
      die "health URL contains a newline or carriage return; refusing"
      ;;
  esac
  url="$(printf '%s' "$raw" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')"
  if [[ -z "$url" ]]; then
    die "health URL is empty"
  fi
  case "$url" in
    http://?*|https://?*) ;;
    *)
      die "health URL must start with http:// or https://: $url"
      ;;
  esac
  case "$url" in
    *[[:space:]]*)
      die "health URL must not contain whitespace: $url"
      ;;
  esac
  printf '%s\n' "$url"
}

resolve_health_url() {
  local explicit="${1:-}"
  local raw
  if [[ -n "$explicit" ]]; then
    raw="$explicit"
  elif [[ -n "${POKROV_TRAY_URL:-}" ]]; then
    raw="$POKROV_TRAY_URL"
  else
    derive_health_url
    return 0
  fi
  normalize_health_url "$raw"
}

compile_menu_bar() {
  local output="$1"
  if [[ ! -f "$SOURCE_PATH" ]]; then
    die "Objective-C source not found: $SOURCE_PATH"
  fi
  if [[ ! -x "$CLANG" ]]; then
    die "clang is not executable: $CLANG"
  fi
  printf 'compiling menu bar helper: %s\n' "$SOURCE_PATH"
  if ! "$CLANG" -fobjc-arc -O -framework Cocoa "$SOURCE_PATH" -o "$output"; then
    die "failed to compile $SOURCE_PATH"
  fi
  if [[ ! -x "$output" ]]; then
    die "clang did not produce an executable: $output"
  fi
}

copy_info_plist() {
  local destination="$1"
  require_safe_path "Info.plist" "$destination"
  if [[ ! -f "$INFO_PLIST_SOURCE" ]]; then
    die "Info.plist template not found: $INFO_PLIST_SOURCE"
  fi
  if ! cp "$INFO_PLIST_SOURCE" "$destination"; then
    die "failed to copy Info.plist template to $destination"
  fi
  if ! chmod 644 "$destination"; then
    die "failed to set Info.plist permissions: $destination"
  fi
  if [[ -x /usr/bin/plutil ]] && ! /usr/bin/plutil -lint "$destination" >/dev/null; then
    die "Info.plist failed plutil validation: $destination"
  fi
}

strip_quarantine() {
  local target="$1"
  # Downloaded archives are quarantined, and launchd refuses to start a
  # quarantined executable. Best effort: xattr may be unavailable or the
  # attribute may already be absent.
  if [[ -x /usr/bin/xattr ]]; then
    /usr/bin/xattr -dr com.apple.quarantine "$target" >/dev/null 2>&1 || true
  fi
}

validate_executable() {
  local path="$1"
  local name="$2"
  require_safe_path "$name" "$path"
  if [[ ! -f "$path" ]]; then
    die "$name not found: $path"
  fi
  if [[ ! -x "$path" ]]; then
    die "$name is not executable: $path"
  fi
}

validate_app_bundle() {
  local app="$1"
  local executable="$app/Contents/MacOS/$EXECUTABLE_NAME"
  local info_plist="$app/Contents/Info.plist"

  require_safe_path "app bundle" "$app"
  if [[ ! -d "$app" ]]; then
    die "app bundle not found: $app"
  fi
  if [[ ! -f "$executable" ]]; then
    die "app bundle is missing Contents/MacOS/$EXECUTABLE_NAME: $app"
  fi
  if [[ ! -x "$executable" ]]; then
    die "app bundle executable is not executable: $executable"
  fi
  if [[ ! -f "$info_plist" ]]; then
    die "app bundle is missing Contents/Info.plist: $app"
  fi
  if ! /usr/bin/plutil -lint "$info_plist" >/dev/null 2>&1; then
    die "app bundle Info.plist failed plutil validation: $info_plist"
  fi
}

new_staging_app() {
  STAGING_APP="$(mktemp -d "$APP_SUPPORT_DIR/.$APP_NAME.XXXXXX")" \
    || die "failed to create a staging app bundle in $APP_SUPPORT_DIR"
}

install_staged_app() {
  if [[ -e "$APP_BUNDLE" || -L "$APP_BUNDLE" ]]; then
    BACKUP_APP="$(mktemp -d "$APP_SUPPORT_DIR/.$APP_NAME.backup.XXXXXX")" \
      || die "failed to create an app bundle backup path in $APP_SUPPORT_DIR"
    if ! rmdir "$BACKUP_APP"; then
      die "failed to prepare the app bundle backup path"
    fi
    if ! mv "$APP_BUNDLE" "$BACKUP_APP"; then
      die "failed to move the existing app bundle aside: $APP_BUNDLE"
    fi
  fi

  if ! mv "$STAGING_APP" "$APP_BUNDLE"; then
    if [[ -n "$BACKUP_APP" ]]; then
      mv "$BACKUP_APP" "$APP_BUNDLE" 2>/dev/null || true
      BACKUP_APP=""
    fi
    die "failed to install app bundle: $APP_BUNDLE"
  fi
  STAGING_APP=""
  printf 'installed app bundle: %s\n' "$APP_BUNDLE"

  if [[ -n "$BACKUP_APP" ]]; then
    rm -rf "$BACKUP_APP" 2>/dev/null || true
    BACKUP_APP=""
  fi
}

build_app_bundle() {
  local binary="$1"
  local contents

  new_staging_app
  contents="$STAGING_APP/Contents"
  if ! mkdir -p "$contents/MacOS"; then
    die "failed to create the app bundle layout"
  fi
  if ! chmod 755 "$STAGING_APP" "$contents" "$contents/MacOS"; then
    die "failed to set app bundle directory permissions"
  fi

  copy_info_plist "$contents/Info.plist"
  if ! install -m 755 "$binary" "$contents/MacOS/$EXECUTABLE_NAME"; then
    die "failed to install the menu bar executable into the app bundle"
  fi
  if [[ ! -x "$contents/MacOS/$EXECUTABLE_NAME" ]]; then
    die "menu bar executable is missing from the staged app bundle"
  fi

  install_staged_app
}

install_app_bundle() {
  local source_app="$1"
  local ditto_bin="/usr/bin/ditto"

  new_staging_app
  if [[ ! -x "$ditto_bin" ]]; then
    ditto_bin="$(command -v ditto)" || die "ditto not found; it is required to copy app bundles"
  fi
  if ! "$ditto_bin" "$source_app" "$STAGING_APP"; then
    die "failed to stage app bundle: $source_app"
  fi
  if ! chmod 755 "$STAGING_APP" "$STAGING_APP/Contents" "$STAGING_APP/Contents/MacOS"; then
    die "failed to set app bundle directory permissions"
  fi
  strip_quarantine "$STAGING_APP"
  install_staged_app
}

extract_archive() {
  local archive="$1"
  local destination="$2"

  require_safe_path "archive" "$archive"
  if [[ ! -f "$archive" ]]; then
    die "archive not found: $archive"
  fi
  if ! mkdir -p "$destination"; then
    die "failed to create the archive extraction directory: $destination"
  fi

  case "$archive" in
    *.zip)
      local ditto_bin="/usr/bin/ditto"
      if [[ ! -x "$ditto_bin" ]]; then
        ditto_bin="$(command -v ditto)" || die "ditto not found; it is required to extract .zip archives"
      fi
      if ! "$ditto_bin" -x -k "$archive" "$destination"; then
        die "failed to extract zip archive: $archive"
      fi
      ;;
    *.tar.gz)
      if ! tar -xzf "$archive" -C "$destination"; then
        die "failed to extract tar.gz archive: $archive"
      fi
      ;;
    *)
      die "unsupported archive type (expected .zip or .tar.gz): $archive"
      ;;
  esac
}

find_archive_app() {
  local directory="$1"
  local app=""
  local count=0
  local candidate

  while IFS= read -r -d '' candidate; do
    count=$((count + 1))
    app="$candidate"
  done < <(find "$directory" -type d -name "$APP_NAME" -prune -print0 2>/dev/null)

  case "$count" in
    0)
      die "archive does not contain $APP_NAME"
      ;;
    1)
      printf '%s\n' "$app"
      ;;
    *)
      die "archive contains more than one $APP_NAME; expected exactly one"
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
  expected="$(printf '%s' "$expected" | tr '[:upper:]' '[:lower:]')"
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
  printf 'downloading menu bar archive: %s\n' "$url"
  if ! "$curl_bin" --fail --location --proto '=https' --proto-redir '=https' \
    --silent --show-error --output "$destination" "$url"; then
    die "failed to download menu bar archive: $url"
  fi
}

write_plist() {
  local health_url="$1"
  local tmp
  local escaped_executable
  local escaped_health_url
  local escaped_stdout
  local escaped_stderr

  require_safe_path "app executable" "$APP_EXECUTABLE"
  require_safe_path "health URL" "$health_url"
  require_safe_path "stdout log" "$STDOUT_LOG"
  require_safe_path "stderr log" "$STDERR_LOG"

  escaped_executable="$(xml_escape "$APP_EXECUTABLE")"
  escaped_health_url="$(xml_escape "$health_url")"
  escaped_stdout="$(xml_escape "$STDOUT_LOG")"
  escaped_stderr="$(xml_escape "$STDERR_LOG")"

  tmp="$(mktemp "$LAUNCH_AGENTS_DIR/.$LABEL.plist.XXXXXX")" \
    || die "failed to create a temporary plist in $LAUNCH_AGENTS_DIR"
  if ! cat > "$tmp" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>$LABEL</string>
	<key>ProgramArguments</key>
	<array>
		<string>$escaped_executable</string>
		<string>--url</string>
		<string>$escaped_health_url</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>LimitLoadToSessionType</key>
	<string>Aqua</string>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>StandardOutPath</key>
	<string>$escaped_stdout</string>
	<key>StandardErrorPath</key>
	<string>$escaped_stderr</string>
	<key>Umask</key>
	<integer>63</integer>
	<key>ThrottleInterval</key>
	<integer>10</integer>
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
  if ! /bin/launchctl bootout "gui/$TRAY_UID/$LABEL"; then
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
    die "Pokrov menu bar is not installed; run: $SCRIPT_PATH install [health-url]"
  fi
  if [[ ! -x "$APP_EXECUTABLE" ]]; then
    die "menu bar executable is missing: $APP_EXECUTABLE; run: $SCRIPT_PATH install"
  fi
}

print_install_summary() {
  local health_url="$1"
  printf 'app: %s\n' "$APP_BUNDLE"
  printf 'plist: %s\n' "$PLIST"
  printf 'health url: %s\n' "$health_url"
  print_log_paths
}

tray_health_url() {
  local plist="$1"
  local url
  [[ -f "$plist" ]] || return 1
  url="$(/usr/bin/plutil -extract ProgramArguments.2 raw "$plist" 2>/dev/null)" || return 1
  if [[ -z "$url" ]]; then
    return 1
  fi
  printf '%s\n' "$url"
}

cmd_install() {
  local mode=""
  local binary_path=""
  local app_path=""
  local archive_path=""
  local download_url=""
  local sha256=""
  local explicit_health_url=""
  local explicit_health_url_set=0
  local health_url
  local tmp_binary
  local extracted_app
  local option

  while [[ $# -gt 0 ]]; do
    option="$1"
    case "$option" in
      --binary|--app|--archive|--url)
        if [[ $# -lt 2 || -z "$2" || "$2" == --* ]]; then
          usage_error "install $option PATH [health-url]"
        fi
        if [[ -n "$mode" ]]; then
          die "install accepts only one of --app, --binary, --archive, or --url"
        fi
        mode="${option#--}"
        case "$option" in
          --binary)
            binary_path="$2"
            ;;
          --app)
            app_path="$2"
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
          usage_error "install --sha256 HEX --archive PATH|--url URL"
        fi
        sha256="$(normalize_sha256 "$2")"
        shift 2
        ;;
      --)
        shift
        while [[ $# -gt 0 ]]; do
          if [[ "$explicit_health_url_set" -eq 1 ]]; then
            usage_error "install [options] [health-url]"
          fi
          explicit_health_url="$1"
          explicit_health_url_set=1
          shift
        done
        ;;
      -?*)
        usage_error "install [--app PATH | --binary PATH | --archive PATH | --url URL] [--sha256 HEX] [health-url]"
        ;;
      *)
        if [[ "$explicit_health_url_set" -eq 1 ]]; then
          usage_error "install [--app PATH | --binary PATH | --archive PATH | --url URL] [--sha256 HEX] [health-url]"
        fi
        explicit_health_url="$1"
        explicit_health_url_set=1
        shift
        ;;
    esac
  done

  if [[ "$explicit_health_url_set" -eq 1 && -z "$explicit_health_url" ]]; then
    die "health URL is empty"
  fi
  if [[ -n "$sha256" && "$mode" != "archive" && "$mode" != "url" ]]; then
    die "--sha256 requires --archive or --url"
  fi

  health_url="$(resolve_health_url "$explicit_health_url")"

  printf 'health url: %s\n' "$health_url"
  if ! mkdir -p "$APP_SUPPORT_DIR" "$LOG_DIR" "$LAUNCH_AGENTS_DIR"; then
    die "failed to create the install, log, or LaunchAgents directory"
  fi

  TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pokrov-menubar.XXXXXX")" \
    || die "failed to create a temporary build directory"
  trap cleanup EXIT

  case "$mode" in
    "")
      resolve_clang
      tmp_binary="$TMP_DIR/$EXECUTABLE_NAME"
      compile_menu_bar "$tmp_binary"
      build_app_bundle "$tmp_binary"
      ;;
    binary)
      validate_executable "$binary_path" "menu bar binary"
      build_app_bundle "$binary_path"
      ;;
    app)
      validate_app_bundle "$app_path"
      install_app_bundle "$app_path"
      ;;
    archive|url)
      if [[ "$mode" == "url" ]]; then
        case "${download_url%%\?*}" in
          *.zip)
            archive_path="$TMP_DIR/pokrov-menu-bar.zip"
            ;;
          *.tar.gz)
            archive_path="$TMP_DIR/pokrov-menu-bar.tar.gz"
            ;;
          *)
            die "--url must point to a .zip or .tar.gz archive: $download_url"
            ;;
        esac
        download_archive "$download_url" "$archive_path"
      fi
      if [[ -n "$sha256" ]]; then
        verify_sha256 "$archive_path" "$sha256"
      fi
      extract_archive "$archive_path" "$TMP_DIR/extracted"
      extracted_app="$(find_archive_app "$TMP_DIR/extracted")"
      validate_app_bundle "$extracted_app"
      install_app_bundle "$extracted_app"
      ;;
  esac

  if bootout_agent; then
    printf 'unloaded existing menu bar LaunchAgent: %s\n' "$LABEL"
  fi

  write_plist "$health_url"
  printf 'wrote LaunchAgent: %s\n' "$PLIST"

  # bootstrap loads the agent, and RunAtLoad starts it immediately.
  if ! /bin/launchctl bootstrap "gui/$TRAY_UID" "$PLIST"; then
    report_launch_failure
    die "failed to load LaunchAgent $LABEL"
  fi
  printf 'LaunchAgent loaded: %s\n' "$LABEL"
  print_install_summary "$health_url"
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
  if [[ -e "$APP_BUNDLE" || -L "$APP_BUNDLE" ]]; then
    if ! rm -rf "$APP_BUNDLE"; then
      die "failed to remove app bundle: $APP_BUNDLE"
    fi
    printf 'removed app bundle: %s\n' "$APP_BUNDLE"
  fi

  printf 'kept logs; logs remain in: %s\n' "$LOG_DIR"
}

cmd_start() {
  if [[ $# -ne 0 ]]; then
    usage_error "start"
  fi
  require_installed

  if agent_loaded; then
    if ! /bin/launchctl kickstart "gui/$TRAY_UID/$LABEL"; then
      report_launch_failure
      die "failed to start LaunchAgent $LABEL"
    fi
    printf 'LaunchAgent started: %s\n' "$LABEL"
  else
    if ! /bin/launchctl bootstrap "gui/$TRAY_UID" "$PLIST"; then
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
    if ! /bin/launchctl kickstart -k "gui/$TRAY_UID/$LABEL"; then
      report_launch_failure
      die "failed to restart LaunchAgent $LABEL"
    fi
    printf 'LaunchAgent restarted: %s\n' "$LABEL"
  else
    if ! /bin/launchctl bootstrap "gui/$TRAY_UID" "$PLIST"; then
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

  printf 'Pokrov menu bar (%s)\n' "$LABEL"
  if [[ ! -f "$PLIST" ]]; then
    printf '  status: not installed\n'
    printf '  install: %s install [health-url]\n' "$SCRIPT_PATH"
  else
    printf '  plist: %s\n' "$PLIST"
    if [[ -x "$APP_EXECUTABLE" ]]; then
      printf '  app: %s\n' "$APP_BUNDLE"
    else
      printf '  app: missing (%s)\n' "$APP_BUNDLE"
    fi

    local health_url
    if health_url="$(tray_health_url "$PLIST")"; then
      printf '  health url: %s\n' "$health_url"
    fi

    local print_output
    if print_output="$(/bin/launchctl print "gui/$TRAY_UID/$LABEL" 2>/dev/null)"; then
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

Install and control the optional Pokrov menu bar helper on macOS. The helper
shows service health and can start, stop, and restart ai.pokrov.runtime.
No sudo is required.

Commands:
  install [options] [health-url]
                        Install the helper, app bundle, and LaunchAgent, then start it;
                        without options it compiles the helper with clang
  uninstall             Stop the helper and remove the app and plist (logs are kept)
  start                 Load and start the menu bar helper
  stop                  Stop and unload the menu bar helper (idempotent)
  restart               Restart the menu bar helper
  status                Show install and launchd state
  logs [-f] [-n N]      Tail logs (50 lines by default); -f follows
  help                  Show this help

Install options:
  --binary PATH         Install an existing PokrovMenuBar executable; no clang needed
  --app PATH            Install an existing PokrovMenuBar.app bundle; no clang needed
  --archive PATH        Install PokrovMenuBar.app from a .zip or .tar.gz archive
  --url URL             Download a .zip or .tar.gz over HTTPS, then install it
  --sha256 HEX          Verify the --archive/--url file against this SHA-256

  Install options are mutually exclusive. --sha256 is valid only with
  --archive or --url, and a digest mismatch aborts the install. A prebuilt app
  keeps its own Info.plist; --binary builds a bundle around the executable.
  Prebuilt installs do not run clang and strip com.apple.quarantine from the
  staged app so launchd can start it.

Examples:
  $SCRIPT_PATH install
  $SCRIPT_PATH install http://127.0.0.1:18080/health
  $SCRIPT_PATH install --archive ~/Downloads/pokrov-menu-bar-v1.0.0-macos-arm64.zip
  $SCRIPT_PATH install --url https://example.com/pokrov-menu-bar.zip --sha256 HEX
  $SCRIPT_PATH install --app /Applications/PokrovMenuBar.app
  $SCRIPT_PATH install --binary ./PokrovMenuBar


Health URL:
  Defaults to http://127.0.0.1:<server.port>/health, derived from the installed
  ai.pokrov.runtime LaunchAgent and its config; the port falls back to 18080.
  An explicit install argument wins over POKROV_TRAY_URL.

LaunchAgent:
  label:  $LABEL
  plist:  ~/Library/LaunchAgents/$LABEL.plist
  app:    ~/Library/Application Support/Pokrov/PokrovMenuBar.app
  logs:   ~/Library/Logs/Pokrov/menubar.out.log
          ~/Library/Logs/Pokrov/menubar.err.log

Environment:
  POKROV_TRAY_URL  Health URL used when install has no explicit argument.

The helper is compiled with /usr/bin/clang unless --app, --binary, --archive,
or --url supplies a prebuilt bundle. It polls the health URL every two seconds:
green means HTTP 200, orange means another HTTP status, and red means the
service is unreachable. Prebuilt GitHub Release bundles are ad-hoc signed, not
notarized; install strips the quarantine attribute from the staged app.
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

if [[ "${BASH_SOURCE[0]:-}" == "$0" ]]; then
  init_paths
  main "$@"
fi
