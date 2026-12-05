#!/usr/bin/env bash
# Type-check Windows code from Linux. Pass cargo check flags to select other packages.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
if (( $# == 0 )); then
    set -- -p ene-platform-os
fi
exec nix develop .#windows-check --command cargo check --target x86_64-pc-windows-gnu "$@"
