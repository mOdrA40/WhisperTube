#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"

case "$(uname -s)" in
  Darwin)
    RUNTIME="$ROOT/src-tauri/runtime/macos"
    PLATFORM="macOS"
    ;;
  Linux)
    RUNTIME="$ROOT/src-tauri/runtime/linux"
    PLATFORM="Linux"
    ;;
  *)
    echo "Script ini hanya untuk macOS atau Linux." >&2
    exit 1
    ;;
esac

for directory in "$ROOT/src-tauri" "$ROOT/src-tauri/runtime" "$RUNTIME"; do
  if [[ -L "$directory" ]]; then
    echo "Cleanup runtime menolak symbolic link: $directory" >&2
    exit 1
  fi
done

if [[ ! -d "$RUNTIME" ]]; then
  echo "Runtime developer $PLATFORM tidak ditemukan; tidak ada yang perlu dibersihkan."
  exit 0
fi

# The path is selected from the fixed repository root above. Preserve the
# tracked placeholder while removing the platform's generated runtime tree.
find -P "$RUNTIME" -mindepth 1 -maxdepth 1 ! -name .gitkeep -exec rm -rf -- {} +
echo "Runtime developer $PLATFORM dibersihkan. Data user aplikasi tidak disentuh."
