#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
RUNTIME="$ROOT/src-tauri/runtime/linux"
CPU="$RUNTIME/cpu"
source "$ROOT/scripts/activate-runtime.sh"
STAGED_CPU=""
STAGED_FFMPEG=""
WORK="$(mktemp -d "${TMPDIR:-/tmp}/whispertube-linux.XXXXXX")"
FFMPEG_VERSION="9.0.2"
FFMPEG_SOURCE_SHA256="8c3850283eb25fa026482078a04051e0be17347b09ef81a0849bec15a96e002e"
YT_DLP_VERSION="2026.11.23"
YT_DLP_SHA256="249ddb058234276bc449b9cd9492aad9f133bda5923c61a9e39983ae114ef17d"
YT_DLP_TMP="$RUNTIME/.yt-dlp.tmp"

cleanup() {
  if [[ -n "$STAGED_FFMPEG" ]]; then rm -f "$STAGED_FFMPEG"; fi
  if [[ -n "$STAGED_CPU" ]]; then rm -rf "$STAGED_CPU"; fi
  rm -rf "$WORK"
  rm -f "$YT_DLP_TMP"
}
trap cleanup EXIT

require_command() {
  command -v "$1" >/dev/null 2>&1 || {
    echo "$1 tidak ditemukan. $2" >&2
    exit 1
  }
}

require_command cargo "Install Rust dari https://rustup.rs/."
require_command npm "Install Node.js/npm dari https://nodejs.org/."
require_command cmake "Install CMake dari package manager distro kamu."
require_command make "Install build-essential dari package manager distro kamu."
require_command nasm "Install nasm dari package manager distro kamu."
require_command curl "Install curl dari package manager distro kamu."
require_command git "Install git dari package manager distro kamu."
require_command tar "Install tar dari package manager distro kamu."
require_command xz "Install xz-utils dari package manager distro kamu."
require_command getconf "Install libc-dev dari package manager distro kamu."
require_command ldd "Install libc-dev dari package manager distro kamu."
require_command file "Install file dari package manager distro kamu."
require_command patchelf "Install patchelf dari package manager distro kamu."
require_command pkg-config "Install pkg-config dari package manager distro kamu."
require_command sha256sum "Install coreutils dari package manager distro kamu."
node "$ROOT/scripts/test-distribution-config.mjs"

if ! pkg-config --exists webkit2gtk-4.1; then
  cat >&2 <<'EOF'
Dependency Tauri WebKitGTK 4.1 belum ditemukan.
Untuk Ubuntu/Debian, jalankan:
sudo apt-get update
sudo apt-get install libwebkit2gtk-4.1-dev build-essential curl wget file libxdo-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev patchelf xdg-utils nasm xz-utils
EOF
  exit 1
fi

if ! pkg-config --exists openssl; then
  echo "OpenSSL development package belum ditemukan. Install libssl-dev (Ubuntu/Debian) atau padanan distro kamu." >&2
  exit 1
fi

mkdir -p "$CPU" "$RUNTIME"

ffmpeg_archive="$WORK/ffmpeg-${FFMPEG_VERSION}.tar.xz"
# Retry TLS/connection resets as well as HTTP transient failures; keep every
# attempt and the retry window bounded. The checksum still gates extraction.
curl --fail --location --retry 3 --retry-all-errors --retry-max-time 300 --connect-timeout 30 --max-time 120 \
  "https://ffmpeg.org/releases/ffmpeg-${FFMPEG_VERSION}.tar.xz" \
  -o "$ffmpeg_archive"
if ! echo "$FFMPEG_SOURCE_SHA256  $ffmpeg_archive" | sha256sum --check --status; then
  echo "Checksum source FFmpeg tidak cocok; build dibatalkan." >&2
  exit 1
fi
tar -xf "$ffmpeg_archive" -C "$WORK"

ffmpeg_source="$WORK/ffmpeg-${FFMPEG_VERSION}"
ffmpeg_prefix="$WORK/ffmpeg-prefix"
pushd "$ffmpeg_source" >/dev/null
./configure \
  --prefix="$ffmpeg_prefix" \
  --disable-shared \
  --enable-static \
  --disable-autodetect \
  --disable-debug \
  --disable-doc \
  --disable-ffplay \
  --disable-ffprobe \
  --disable-network \
  --extra-ldflags="-static"
make -j"$(getconf _NPROCESSORS_ONLN)"
make install
popd >/dev/null

if [[ ! -x "$ffmpeg_prefix/bin/ffmpeg" ]]; then
  echo "FFmpeg statik tidak ditemukan setelah build." >&2
  exit 1
fi
"$ffmpeg_prefix/bin/ffmpeg" -version >/dev/null
ffmpeg_dependencies="$(ldd "$ffmpeg_prefix/bin/ffmpeg" 2>&1 || true)"
if grep -Eq 'not found|libav(util|codec|format|device|filter|swscale|swresample|postproc)' <<<"$ffmpeg_dependencies"; then
  echo "FFmpeg masih memiliki dependency FFmpeg eksternal atau dependency hilang; build dibatalkan." >&2
  exit 1
fi
STAGED_FFMPEG="$(mktemp "$RUNTIME/.ffmpeg-staging.XXXXXX")"
cp -p "$ffmpeg_prefix/bin/ffmpeg" "$STAGED_FFMPEG"
"$STAGED_FFMPEG" -version >/dev/null
ffmpeg_digest="$(sha256sum "$STAGED_FFMPEG" | awk '{print $1}')"
mv -f "$STAGED_FFMPEG" "$RUNTIME/ffmpeg"
STAGED_FFMPEG=""
printf '%s %s\n' "$FFMPEG_VERSION" "$ffmpeg_digest" > "$RUNTIME/.ffmpeg-pin"
chmod +x "$RUNTIME/ffmpeg"

curl --fail --location --retry 3 --connect-timeout 30 \
  "https://github.com/yt-dlp/yt-dlp/releases/download/$YT_DLP_VERSION/yt-dlp_linux" \
  -o "$YT_DLP_TMP"
if ! echo "$YT_DLP_SHA256  $YT_DLP_TMP" | sha256sum --check --status; then
  echo "Checksum yt-dlp tidak cocok; file tidak dipasang." >&2
  exit 1
fi
mv "$YT_DLP_TMP" "$RUNTIME/yt-dlp"
chmod +x "$RUNTIME/yt-dlp"

WHISPER_VERSION="v1.9.5"
WHISPER_COMMIT="d1be6fde11ac6e0407606b4e42fe72d34add8037"
git clone --depth 1 --branch "$WHISPER_VERSION" https://github.com/ggml-org/whisper.cpp.git "$WORK/whisper.cpp"
actual_whisper_commit="$(git -C "$WORK/whisper.cpp" rev-parse HEAD)"
if [[ "$actual_whisper_commit" != "$WHISPER_COMMIT" ]]; then
  echo "Commit whisper.cpp tidak sesuai: expected $WHISPER_COMMIT, actual $actual_whisper_commit" >&2
  exit 1
fi
cmake -S "$WORK/whisper.cpp" -B "$WORK/build" \
  -C "$ROOT/scripts/whisper-distribution.cmake" \
  -DGGML_METAL=OFF \
  -DWHISPER_BUILD_TESTS=OFF \
  -DCMAKE_BUILD_TYPE=Release
cmake --build "$WORK/build" --config Release --target whisper-cli --parallel

cli="$(find "$WORK/build" -type f -name whisper-cli -print -quit)"
if [[ -z "$cli" ]]; then
  echo "whisper-cli tidak ditemukan setelah build." >&2
  exit 1
fi

STAGED_CPU="$(mktemp -d "$RUNTIME/.cpu-staging.XXXXXX")"
find "$(dirname "$cli")" -maxdepth 1 \( -type f -o -type l \) \( \
  -name whisper-cli -o \
  -name 'libwhisper*' -o \
  -name 'libggml*' -o \
  -name 'ggml*' \
\) -exec cp -a {} "$STAGED_CPU/" \;
if [[ ! -x "$STAGED_CPU/whisper-cli" ]]; then
  echo "whisper-cli gagal disalin ke runtime yang diizinkan." >&2
  exit 1
fi
chmod +x "$STAGED_CPU/whisper-cli"

# whisper.cpp emits sibling shared libraries. Preserve that relationship after
# Tauri relocates the runtime into a Debian package or AppImage.
while IFS= read -r -d '' binary; do
  if file -b "$binary" | grep -Eq 'ELF .* (dynamically linked|shared object)'; then
    patchelf --set-rpath '$ORIGIN' "$binary"
  fi
done < <(find "$STAGED_CPU" -maxdepth 1 -type f -print0)

if ldd "$STAGED_CPU/whisper-cli" | grep -q 'not found'; then
  echo "whisper.cpp Linux runtime masih memiliki dependency yang tidak ditemukan." >&2
  ldd "$STAGED_CPU/whisper-cli" >&2
  exit 1
fi

rm -rf "$WORK/build" "$WORK/whisper.cpp"
"$STAGED_CPU/whisper-cli" --version >/dev/null

node "$ROOT/scripts/runtime-integrity.mjs" record-whisper "$STAGED_CPU" "$actual_whisper_commit"
activate_runtime "$STAGED_CPU" "$CPU"
STAGED_CPU=""

cd "$ROOT"
npm ci
echo "Linux development runtime ready. Run: npm run tauri:dev"
