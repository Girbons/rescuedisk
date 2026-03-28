#!/usr/bin/env bash
# build.sh — compile rescuedisk in release mode
#
# Requirements:
#   Rust toolchain: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
#   (already installed? run: rustup update)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$SCRIPT_DIR"

echo "==> Building rescuedisk (release)…"
cargo build --release

BINARY="$SCRIPT_DIR/target/release/rescuedisk"
echo ""
echo "==> Build complete: $BINARY"
echo ""
echo "Usage examples:"
echo "  List disks:"
echo "    $BINARY --list"
echo ""
echo "  Full recovery (recommended):"
echo "    sudo $BINARY /dev/rdisk4 -o ~/Desktop/recovered"
echo ""
echo "  From a disk image:"
echo "    $BINARY sdcard.img -o ./recovered"
echo ""
echo "  Skip deep carving (faster):"
echo "    sudo $BINARY /dev/rdisk4 --no-carve"
echo ""
echo "  Carve only (skip filesystem scan):"
echo "    sudo $BINARY /dev/rdisk4 --carve-only"
