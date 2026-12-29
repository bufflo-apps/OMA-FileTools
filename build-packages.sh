#!/usr/bin/env bash
# OMA-FileTools package build: deb + rpm + AppImage (Tauri bundler).
# Usage:
#   ./build-packages.sh            deb, rpm, AppImage 전부
#   ./build-packages.sh deb        deb만 (rpm / appimage도 가능)
# Flatpak은 flatpak/ 폴더의 매니페스트로 따로 빌드합니다 (README 참고).
set -euo pipefail
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"

BUNDLES="${1:-deb,rpm,appimage}"
if ! cargo tauri --version >/dev/null 2>&1; then
  echo "cargo-tauri가 없습니다. 설치: cargo install tauri-cli --version '^2'"
  exit 1
fi
cargo tauri build --bundles "$BUNDLES" --verbose 2>&1 | tee build-packages.log
echo
echo "결과물:"
find src-tauri/target -path '*bundle*' \( -name '*.deb' -o -name '*.rpm' -o -name '*.AppImage' \) -print 2>/dev/null || true
find "$HOME/.cache/cargo-target" -path '*bundle*' \( -name '*.deb' -o -name '*.rpm' -o -name '*.AppImage' \) -print 2>/dev/null || true
