#!/bin/bash
set -euo pipefail

# LaunchAgent wrapper that optionally sources a local env file before exec'ing
# the runtime. launchd does not inherit shell exports, so this is the only way
# to pass proxy credentials or similar variables without putting values in the
# plist. The env file is trusted local shell input: it may contain
# `export KEY=VALUE` lines and should be mode 600.
#
# Installed as ~/Library/Application Support/Pokrov/pokrov-runtime-wrapper with
# mode 700 by pokrov-service.sh when install --env-file is used.

usage() {
  printf 'usage: %s --binary PATH --config PATH [--env-file PATH]\n' "$0" >&2
  exit 2
}

binary=""
config=""
env_file=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary|--config|--env-file)
      if [[ $# -lt 2 || -z "$2" ]]; then
        usage
      fi
      case "$1" in
        --binary)
          binary="$2"
          ;;
        --config)
          config="$2"
          ;;
        --env-file)
          env_file="$2"
          ;;
      esac
      shift 2
      ;;
    *)
      usage
      ;;
  esac
done

if [[ -z "$binary" || -z "$config" ]]; then
  usage
fi

if [[ ! -x "$binary" ]]; then
  printf 'error: runtime binary is missing or not executable: %s\n' "$binary" >&2
  exit 1
fi
if [[ ! -f "$config" ]]; then
  printf 'error: config file not found: %s\n' "$config" >&2
  exit 1
fi

if [[ -n "$env_file" ]]; then
  if [[ ! -f "$env_file" || ! -r "$env_file" ]]; then
    printf 'error: env file is missing or unreadable: %s\n' "$env_file" >&2
    exit 1
  fi
  set -a
  . "$env_file"
  set +a
fi

exec "$binary" --config "$config"
