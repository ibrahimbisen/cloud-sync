#!/bin/bash
# Mac: cross-builds the Windows app and installer.  ./build.sh  ->  dist/CloudSync-Setup-<version>.exe
# Needs: rustup target add x86_64-pc-windows-gnu; brew install mingw-w64 makensis
set -euo pipefail
cd "$(dirname "$0")"
cargo build --release --target x86_64-pc-windows-gnu
mkdir -p dist
# Homebrew's makensis crashes (std::bad_alloc) without a UTF-8 locale.
LC_ALL=en_US.UTF-8 LANG=en_US.UTF-8 makensis -V2 installer/installer.nsi
ls -la dist
