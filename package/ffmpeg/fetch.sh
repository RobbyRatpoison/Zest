#!/bin/sh
# Puts Zest's ffmpeg (built and published by .github/workflows/ffmpeg.yml) into a folder, checked against pinned.txt.
# Usage: package/ffmpeg/fetch.sh <linux|windows|macos> <output folder>
#   ZEST_FFMPEG_BIN=<program> takes that file instead (a local build from build-ffmpeg.sh).
set -eu
HERE="$(cd "$(dirname "$0")" && pwd)"
. "$HERE/source.env"
case "${1:?usage: fetch.sh <linux|windows|macos> <output folder>}" in
  linux) ASSET=zest-ffmpeg-linux-x86_64; NAME=zest-ffmpeg ;;
  windows) ASSET=zest-ffmpeg-windows-x86_64.exe; NAME=zest-ffmpeg.exe ;;
  macos) ASSET=zest-ffmpeg-macos-universal; NAME=zest-ffmpeg ;;
  *) echo "unknown system: $1" >&2; exit 1 ;;
esac
OUT="${2:?no output folder}"
mkdir -p "$OUT"
if [ -n "${ZEST_FFMPEG_BIN:-}" ]; then
  cp "$ZEST_FFMPEG_BIN" "$OUT/$NAME"
else
  WANT="$(awk -v f="$ASSET" '$2 == f || $2 == "*"f { print $1 }' "$HERE/pinned.txt")"
  [ -n "$WANT" ] || { echo "pinned.txt has no checksum for $ASSET: run the Build ffmpeg workflow and copy its SHA256SUMS" >&2; exit 1; }
  curl -fsSL --retry 3 -o "$OUT/$NAME.part" "https://github.com/RobbyRatpoison/Zest/releases/download/ffmpeg-$FFMPEG_VERSION-$ZEST_BUILD/$ASSET"
  if command -v sha256sum >/dev/null 2>&1; then GOT="$(sha256sum "$OUT/$NAME.part" | cut -d' ' -f1)"; else GOT="$(shasum -a 256 "$OUT/$NAME.part" | cut -d' ' -f1)"; fi
  [ "$GOT" = "$WANT" ] || { echo "$ASSET does not match its checksum; $OUT/$NAME.part was not used" >&2; exit 1; }
  mv "$OUT/$NAME.part" "$OUT/$NAME"
fi
chmod 755 "$OUT/$NAME"
echo "$OUT/$NAME"
