#!/usr/bin/env bash
# Launch the VENUS Monitor GUI, rebuilding first if the sources changed.
#
# Usage: ./launch_venus_monitor.sh [nexus_file ...]
#   e.g. ./launch_venus_monitor.sh /SNS/VENUS/IPTS-36967/nexus/VENUS_23600.nxs.h5
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BINARY="$REPO_DIR/target/release/venus_monitor"

# Headless export mode does not need a display.
needs_display=true
for arg in "$@"; do
    [[ "$arg" == "--export" || "$arg" == "-h" || "$arg" == "--help" ]] && needs_display=false
done

if $needs_display && [[ -z "${DISPLAY:-}" && -z "${WAYLAND_DISPLAY:-}" ]]; then
    echo "Error: no display found (DISPLAY/WAYLAND_DISPLAY unset)." >&2
    echo "Run this from a graphical session such as ThinLinc," >&2
    echo "or use headless mode: $0 --export <output_dir> <nexus_file ...>" >&2
    exit 1
fi

# Rebuild if the binary is missing or any source/manifest file is newer.
needs_build=false
if [[ ! -x "$BINARY" ]]; then
    needs_build=true
elif [[ -n "$(find "$REPO_DIR/src" "$REPO_DIR/Cargo.toml" -newer "$BINARY" -print -quit 2>/dev/null)" ]]; then
    needs_build=true
fi

if $needs_build; then
    CARGO="$(command -v cargo || true)"
    [[ -z "$CARGO" && -x "$HOME/.cargo/bin/cargo" ]] && CARGO="$HOME/.cargo/bin/cargo"
    if [[ -z "$CARGO" ]]; then
        echo "Error: binary is out of date and cargo was not found to rebuild it." >&2
        exit 1
    fi
    echo "Building venus_monitor (release)..."
    (cd "$REPO_DIR" && "$CARGO" build --release)
fi

exec "$BINARY" "$@"
