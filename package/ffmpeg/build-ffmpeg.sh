#!/bin/sh
# Builds the small ffmpeg that ships with Zest (grid-own/src/video.rs runs it): it only decodes, from a file or a pipe, into plain pictures and
# samples. LGPL (no --enable-gpl, no --enable-nonfree), no networking, no outside libraries but zlib.
# Usage: package/ffmpeg/build-ffmpeg.sh <linux|windows|macos> <output folder>
#   linux: on Linux; windows: cross-built on Linux with MinGW (needs libz-mingw-w64-dev); macos: on a Mac, one universal program.
# Needs nasm for the Intel speedups (ZEST_FFMPEG_NOASM=1 builds without, for a quick local try).
set -eu
HERE="$(cd "$(dirname "$0")" && pwd)"
. "$HERE/source.env"
OS="${1:?usage: build-ffmpeg.sh <linux|windows|macos> <output folder>}"
mkdir -p "${2:?no output folder}"
OUT="$(cd "$2" && pwd)"
WORK="${ZEST_FFMPEG_WORK:-$(mktemp -d)}"
mkdir -p "$WORK"
TARBALL="ffmpeg-$FFMPEG_VERSION.tar.xz"
[ -f "$WORK/$TARBALL" ] || curl -fsSL --retry 3 -o "$WORK/$TARBALL" "https://ffmpeg.org/releases/$TARBALL"
if command -v sha256sum >/dev/null; then GOT="$(sha256sum "$WORK/$TARBALL" | cut -d' ' -f1)"; else GOT="$(shasum -a 256 "$WORK/$TARBALL" | cut -d' ' -f1)"; fi
[ "$GOT" = "$FFMPEG_SHA256" ] || { echo "$TARBALL does not match its checksum" >&2; exit 1; }
rm -rf "$WORK/src"; mkdir "$WORK/src"
tar -C "$WORK/src" --strip-components=1 -xJf "$WORK/$TARBALL"

DECODERS=h264,hevc,vp8,vp9,mpeg1video,mpeg2video,mpeg4,msmpeg4v2,msmpeg4v3,h263,vc1,wmv3,mjpeg,png,gif,prores,theora,rawvideo
DECODERS=$DECODERS,aac,mp3,mp3float,mp2,opus,vorbis,flac,alac,ac3,eac3,pcm_s16le,pcm_s16be,pcm_s24le,pcm_s32le,pcm_f32le,pcm_u8
DEMUXERS=mov,matroska,avi,mpegts,mpegps,mpegvideo,flv,gif,ogg,wav,mp3,flac,aac
PARSERS=h264,hevc,vp8,vp9,mpeg4video,mpegvideo,h263,vc1,mjpeg,png,gif,aac,mpegaudio,opus,vorbis,flac,ac3
# transpose, hflip, vflip and rotate turn videos recorded sideways; trim and atrim are how a start time is applied
FILTERS=fps,scale,pad,setsar,format,aformat,aresample,null,anull,trim,atrim,transpose,hflip,vflip,rotate

configure() {  # <build folder> <extra configure arguments...>
  DIR="$1"; shift
  rm -rf "$DIR"; mkdir -p "$DIR"
  ASM=""; [ -n "${ZEST_FFMPEG_NOASM:-}" ] && ASM=--disable-x86asm
  ( cd "$DIR" && "$WORK/src/configure" --disable-everything --disable-autodetect --disable-network --disable-doc --disable-debug \
      --disable-ffplay --disable-ffprobe --disable-avdevice --enable-zlib --enable-static --disable-shared $ASM \
      --enable-protocol=file,pipe --enable-decoder="$DECODERS" --enable-demuxer="$DEMUXERS" --enable-parser="$PARSERS" \
      --enable-filter="$FILTERS" --enable-encoder=rawvideo,pcm_f32le --enable-muxer=rawvideo,pcm_f32le "$@" ) || { tail -40 "$DIR/ffbuild/config.log" >&2; exit 1; }
  grep -q '^#define CONFIG_GPL 0' "$DIR/config.h"
  ( cd "$DIR" && make -j"$(getconf _NPROCESSORS_ONLN)" >/dev/null )
}

case "$OS" in
  linux)
    configure "$WORK/linux"
    cp "$WORK/linux/ffmpeg" "$OUT/zest-ffmpeg" ;;
  windows)
    configure "$WORK/windows" --enable-cross-compile --cross-prefix=x86_64-w64-mingw32- --target-os=mingw32 --arch=x86_64 \
      --pkg-config=false --extra-ldflags=-static
    cp "$WORK/windows/ffmpeg.exe" "$OUT/zest-ffmpeg.exe" ;;
  macos)
    for A in x86_64 arm64; do
      FLAGS="-arch $A -mmacosx-version-min=11.0"
      configure "$WORK/macos-$A" --enable-cross-compile --target-os=darwin --arch="$A" --cc="clang" --extra-cflags="$FLAGS" --extra-ldflags="$FLAGS"
    done
    lipo -create -output "$OUT/zest-ffmpeg" "$WORK/macos-x86_64/ffmpeg" "$WORK/macos-arm64/ffmpeg"
    codesign --force --sign - "$OUT/zest-ffmpeg" ;;
  *) echo "unknown system: $OS" >&2; exit 1 ;;
esac
cp "$WORK/src/COPYING.LGPLv2.1" "$OUT/ffmpeg-LICENSE.txt"
cp "$WORK/$TARBALL" "$OUT/"
ls -l "$OUT"
