#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
tag="${1:-${GITHUB_REF_NAME:?Tag release aplikasi wajib diisi.}}"
if [[ "$tag" != v?* ]]; then
  echo "Tag release aplikasi harus diawali v: $tag" >&2
  exit 1
fi
version="${tag#v}"
package_version="$(node -p "require('./package.json').version")"
tauri_version="$(node -p "require('./src-tauri/tauri.conf.json').version")"
cargo_version="$(awk '/^\[package\]/{ package=1; next } /^\[/{ package=0 } package && /^version[[:space:]]*=/{ split($0, fields, "\""); print fields[2]; exit }' src-tauri/Cargo.toml)"
if [[ "$package_version" != "$version" || "$tauri_version" != "$version" || "$cargo_version" != "$version" ]]; then
  echo "Versi release tidak konsisten: tag=$version package.json=$package_version tauri.conf.json=$tauri_version Cargo.toml=$cargo_version" >&2
  exit 1
fi
