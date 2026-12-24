#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
# The UI verifies authenticated IPC and starts its bundled daemon when needed.
open -W "$PWD/FreeSync.app"
