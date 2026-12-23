#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
RUNTIME="$ROOT/src-tauri/runtime/macos"
source "$ROOT/scripts/activate-runtime.sh"
STAGED_SET=""
WORK="$(mktemp -d "${TMPDIR:-/tmp}/whispertube-macos.XXXXXX")"
FFMPEG_VERSION="9.0.2"
FFMPEG_SOURCE_SHA256="8c3850283eb25fa026482078a04051e0be17347b09ef81a0849bec15a96e002e"
YT_DLP_VERSION="2026.11.23"
YT_DLP_SHA256="57654854886d0398a798895aadf5173e2749fbb5e249b9f3728022ab376e11fb"

cleanup() {
  if [[ -n "$STAGED_SET" ]]; then rm -rf "$STAGED_SET"; fi
  rm -rf "$WORK"
}
trap cleanup EXIT

require_command() {
  command -v "$1" >/dev/null 2>&1 || {
    echo "$1 tidak ditemukan. $2" >&2
    exit 1
  }
}

require_command brew "Install Homebrew dari https://brew.sh/."
require_command cargo "Install Rust dari https://rustup.rs/."
require_command npm "Install Node.js/npm dari https://nodejs.org/."
require_command perl "Perl diperlukan untuk mengunci aktivasi runtime."
require_command git "Install git atau Xcode Command Line Tools."
require_command curl "Install curl atau Xcode Command Line Tools."
require_command shasum "Install Xcode Command Line Tools."
require_command xcode-select "Install Xcode Command Line Tools dengan: xcode-select --install"

if ! xcode-select -p >/dev/null 2>&1; then
  echo "Xcode Command Line Tools belum aktif. Jalankan: xcode-select --install" >&2
  exit 1
fi

brew install cmake nasm openssl@3 pkgconf lame mpg123
require_command cmake "CMake gagal terpasang melalui Homebrew."
require_command make "Install Xcode Command Line Tools."
require_command tar "Install Xcode Command Line Tools."
require_command getconf "Install Xcode Command Line Tools."
require_command otool "Install Xcode Command Line Tools."
require_command openssl "Install Xcode Command Line Tools."
require_command pkg-config "pkgconf gagal terpasang melalui Homebrew."
node "$ROOT/scripts/test-distribution-config.mjs"

STAGED_SET="$(stage_runtime_set "$RUNTIME" metal)"
STAGED_CPU="$STAGED_SET/cpu"
mkdir "$STAGED_CPU"
STAGED_METAL="$STAGED_SET/metal"
mkdir "$STAGED_METAL"

ffmpeg_archive="$WORK/ffmpeg-${FFMPEG_VERSION}.tar.xz"
# Retry TLS/connection resets as well as HTTP transient failures; keep every
# attempt and the retry window bounded. The checksum still gates extraction.
curl --fail --location --proto '=https' --proto-redir '=https' --retry 3 --retry-all-errors --retry-max-time 300 --connect-timeout 30 --max-time 120 \
  "https://ffmpeg.org/releases/ffmpeg-${FFMPEG_VERSION}.tar.xz" \
  -o "$ffmpeg_archive"
if ! echo "$FFMPEG_SOURCE_SHA256  $ffmpeg_archive" | shasum -a 256 --check --status; then
  echo "Checksum source FFmpeg tidak cocok; build dibatalkan." >&2
  exit 1
fi
tar -xf "$ffmpeg_archive" -C "$WORK"

ffmpeg_source="$WORK/ffmpeg-${FFMPEG_VERSION}"
ffmpeg_prefix="$WORK/ffmpeg-prefix"
openssl_prefix="$(brew --prefix openssl@3)"
lame_prefix="$(brew --prefix lame)"
mpg123_prefix="$(brew --prefix mpg123)"
# Only expose the static archive to the linker, never the Homebrew dylib.
mkdir "$WORK/lame-static"
cp "$lame_prefix/lib/libmp3lame.a" "$WORK/lame-static/"
# Homebrew LAME 4.1 uses mpg123. The static archive cannot convey that
# dependency to FFmpeg's -lmp3lame configure probe or its final link.
cp "$mpg123_prefix/lib/libmpg123.a" "$WORK/lame-static/"
openssl_static_pc="$WORK/openssl-static"
mkdir "$openssl_static_pc"
openssl_version="$(PKG_CONFIG_PATH= PKG_CONFIG_LIBDIR="$openssl_prefix/lib/pkgconfig" pkg-config --modversion openssl)"
# Use the archive paths explicitly: pkg-config --static alone still lets ld
# select Homebrew's dylibs. The packaged FFmpeg must run on a clean Mac.
cat > "$openssl_static_pc/openssl.pc" <<EOF
Name: OpenSSL
Description: Homebrew OpenSSL static archives
Version: $openssl_version
Cflags: -I$openssl_prefix/include
Libs: $openssl_prefix/lib/libssl.a $openssl_prefix/lib/libcrypto.a
EOF
pushd "$ffmpeg_source" >/dev/null
PKG_CONFIG_PATH= PKG_CONFIG_LIBDIR="$openssl_static_pc" ./configure \
  --prefix="$ffmpeg_prefix" \
  --disable-shared \
  --enable-static \
  --disable-autodetect \
  --disable-debug \
  --disable-doc \
  --disable-ffplay \
  --disable-ffprobe \
  --enable-libmp3lame \
  --enable-openssl \
  --enable-version3 \
  --extra-cflags="-I$lame_prefix/include" \
  --extra-ldflags="-L$WORK/lame-static" \
  --extra-libs="$WORK/lame-static/libmpg123.a" \
  --disable-securetransport || {
    tail -n 40 ffbuild/config.log >&2
    exit 1
  }
make -j"$(getconf _NPROCESSORS_ONLN)"
make install
popd >/dev/null

if [[ ! -x "$ffmpeg_prefix/bin/ffmpeg" ]]; then
  echo "FFmpeg statik tidak ditemukan setelah build." >&2
  exit 1
fi
"$ffmpeg_prefix/bin/ffmpeg" -version >/dev/null
ffmpeg_dependencies="$(otool -L "$ffmpeg_prefix/bin/ffmpeg")"
if grep -Eq '/opt/homebrew|/usr/local/opt|/opt/local|lib(ssl|crypto|mp3lame|mpg123)[^[:space:]]*\.dylib' <<<"$ffmpeg_dependencies"; then
  echo "FFmpeg masih memiliki dependency package manager macOS; build dibatalkan." >&2
  exit 1
fi
STAGED_FFMPEG="$STAGED_SET/ffmpeg"
cp -p "$ffmpeg_prefix/bin/ffmpeg" "$STAGED_FFMPEG"
chmod +x "$STAGED_FFMPEG"

curl --fail --location --proto '=https' --proto-redir '=https' --retry 3 --connect-timeout 30 \
  "https://github.com/yt-dlp/yt-dlp/releases/download/$YT_DLP_VERSION/yt-dlp_macos" \
  -o "$STAGED_SET/yt-dlp"
if ! echo "$YT_DLP_SHA256  $STAGED_SET/yt-dlp" | shasum -a 256 --check --status; then
  echo "Checksum yt-dlp macOS tidak cocok; file tidak dipasang." >&2
  exit 1
fi
chmod +x "$STAGED_SET/yt-dlp"
node "$ROOT/scripts/runtime-integrity.mjs" stage-quickjs "$STAGED_SET" "$WORK"
node "$ROOT/scripts/runtime-integrity.mjs" record-ffmpeg "$STAGED_SET"

WHISPER_VERSION="v1.9.5"
WHISPER_COMMIT="d1be6fde11ac6e0407606b4e42fe72d34add8037"
git clone --depth 1 --branch "$WHISPER_VERSION" https://github.com/ggml-org/whisper.cpp.git "$WORK/whisper.cpp"
actual_whisper_commit="$(git -C "$WORK/whisper.cpp" rev-parse HEAD)"
if [[ "$actual_whisper_commit" != "$WHISPER_COMMIT" ]]; then
  echo "Commit whisper.cpp tidak sesuai: expected $WHISPER_COMMIT, actual $actual_whisper_commit" >&2
  exit 1
fi

build_engine() {
  local build_dir="$1"
  local destination="$2"
  local metal="$3"
  local cli

  cmake -S "$WORK/whisper.cpp" -B "$build_dir" \
    -C "$ROOT/scripts/whisper-distribution.cmake" \
    -DGGML_METAL="$metal" \
    -DWHISPER_BUILD_TESTS=OFF \
    -DCMAKE_BUILD_TYPE=Release
  cmake --build "$build_dir" --config Release --target whisper-cli --parallel "$(sysctl -n hw.ncpu)"

  cli="$(find "$build_dir" -type f -name whisper-cli -print -quit)"
  if [[ -z "$cli" ]]; then
    echo "whisper-cli tidak ditemukan setelah build ($destination)." >&2
    exit 1
  fi

  # Destination is an empty staging directory, never the active runtime.
  find "$(dirname "$cli")" -maxdepth 1 \( -type f -o -type l \) \( \
    -name "whisper-cli" -o \
    -name "libwhisper*" -o \
    -name "libggml*" -o \
    -name "ggml*" \
  \) -exec cp -a {} "$destination/" \;
  if [[ ! -x "$destination/whisper-cli" ]]; then
    echo "whisper-cli gagal disalin ke runtime yang diizinkan." >&2
    exit 1
  fi
  "$destination/whisper-cli" --version >/dev/null
}

build_engine "$WORK/build-cpu" "$STAGED_CPU" OFF
build_engine "$WORK/build-metal" "$STAGED_METAL" ON

# A build-tree self-check can accidentally resolve absolute dylib paths. Remove
# both trees before exercising only the staged runtime that will be bundled.
rm -rf "$WORK/build-cpu" "$WORK/build-metal" "$WORK/whisper.cpp"
"$STAGED_CPU/whisper-cli" --version >/dev/null
"$STAGED_METAL/whisper-cli" --version >/dev/null
node "$ROOT/scripts/runtime-integrity.mjs" record-whisper "$STAGED_CPU" "$actual_whisper_commit"
node "$ROOT/scripts/runtime-integrity.mjs" record-whisper "$STAGED_METAL" "$actual_whisper_commit"
activate_runtime "$STAGED_SET" "$RUNTIME" metal
STAGED_SET=""

cd "$ROOT"
npm ci
echo "macOS development runtime ready. Run: npm run tauri:dev"
