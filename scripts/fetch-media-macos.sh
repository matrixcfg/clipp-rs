#!/usr/bin/env bash
set -euo pipefail

[[ $(uname -s) == Darwin ]]
cd "$(dirname "$0")/.."
mkdir -p target/media
cd target/media

# These are the unmodified OSXExperts and evermeet.cx executables. Use a
# versioned mirror because the original download URLs roll to newer builds.
source_url=https://github.com/ponder-dev/ffmpeg-builds/releases/download/macos-1
arch=$(uname -m)
case $arch in
    arm64)
        suffix=9.0-darwin-arm64
        ffmpeg=591260c945d0eef150e3bf82b0ef988bd36a9cecc18ff05d6679617159f0a95e
        ffprobe=e11c17e8200b3ee4c4c186d245e2b4053f01d56957336c1817fca0b997469106
        ;;
    x86_64)
        suffix=9.1-darwin-x64
        ffmpeg=1e3026f19f8b8d67c5fa0987aa3bac376d45c7b0e0485dc22515fc011546f8c2
        ffprobe=272759075855b9d34a37b60dfef2274f599f12fe97735019aa5c763a2bf89e75
        ;;
    *) echo "Unsupported macOS architecture: $arch" >&2; exit 1 ;;
esac

work=$(mktemp -d .fetch.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
fetch() {
    local tool=$1 hash=$2
    [[ ! -L $tool && ! -d $tool ]]
    if [[ ! -f $tool ]] || ! echo "$hash  $tool" | shasum -a 256 -c -; then
        curl --proto '=https' --proto-redir '=https' -fsSL --retry 3 \
            "$source_url/$tool-$suffix" -o "$work/$tool"
        echo "$hash  $work/$tool" | shasum -a 256 -c -
        mv -f "$work/$tool" "$tool"
    fi
    chmod 755 "$tool"
    lipo "$tool" -verify_arch "$arch"
    otool -L "$tool" | awk 'NR > 1 && $1 !~ /^\/(System\/Library|usr\/lib)\// {
        print "Unexpected media dependency: " $1 > "/dev/stderr"; exit 1
    }'
    "./$tool" -hide_banner -version
}
fetch ffmpeg "$ffmpeg"
fetch ffprobe "$ffprobe"

./ffmpeg -hide_banner -encoders > "$work/encoders"
for encoder in h264_videotoolbox hevc_videotoolbox libx264 libx265 libaom-av1 aac; do
    grep -F " $encoder " "$work/encoders" || { echo "Missing encoder: $encoder" >&2; exit 1; }
done
