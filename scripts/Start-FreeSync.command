#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
endpoint_file="${FREESYNC_RUNTIME_DIR:-${TMPDIR:-/tmp}}/freesyncd.endpoint.json"
if ! pgrep -u "$(id -u)" -x freesyncd >/dev/null; then
  rm -f "$endpoint_file"
  nohup "$PWD/freesyncd" </dev/null >/dev/null 2>&1 &
  daemon_pid=$!
  ready=0
  for ((i=0; i<60; i++)); do
    kill -0 "$daemon_pid" || exit 1
    if [ -s "$endpoint_file" ]; then
      ready=1
      break
    fi
    sleep 0.1
  done
  if [ "$ready" -ne 1 ]; then
    echo "freesyncd did not publish its IPC endpoint within 6 seconds" >&2
    exit 1
  fi
fi
open -W "$PWD/FreeSync.app"
