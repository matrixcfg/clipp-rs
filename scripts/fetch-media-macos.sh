#!/usr/bin/env bash
set -euo pipefail

[[ $(uname -s) == Darwin ]]
cd "$(dirname "$0")/.."
case ${1:-} in
    '') resources= ;;
    --resources) resources=$(cd "${2:?Missing application resources directory}" && pwd -P) ;;
    *) echo "Usage: $0 [--resources directory]" >&2; exit 1 ;;
esac
mkdir -p target/media
cd target/media

# These are the unmodified OSXExperts and evermeet.cx executables. Use a
# versioned mirror because the original download URLs roll to newer builds.
source_url=https://github.com/ponder-dev/ffmpeg-builds/releases/download/macos-1
arch=$(uname -m)
case $arch in
    arm64)
        suffix=9.0-darwin-arm64
        archive=7f607a00dd0d28a729d5a4811205812eef01cf6ef6155025febb6f36a9062d52
        ffmpeg=591260c945d0eef150e3bf82b0ef988bd36a9cecc18ff05d6679617159f0a95e
        ffprobe=e11c17e8200b3ee4c4c186d245e2b4053f01d56957336c1817fca0b997469106
        ;;
    x86_64)
        suffix=9.1-darwin-x64
        archive=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433
        ffmpeg=1e3026f19f8b8d67c5fa0987aa3bac376d45c7b0e0485dc22515fc011546f8c2
        ffprobe=272759075855b9d34a37b60dfef2274f599f12fe97735019aa5c763a2bf89e75
        ;;
    *) echo "Unsupported macOS architecture: $arch" >&2; exit 1 ;;
esac

work=$(mktemp -d .fetch.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
fetch() {
    local file=$1 hash=$2 remote=$3
    [[ ! -L $file && ! -d $file ]]
    if [[ ! -f $file ]] || ! echo "$hash  $file" | shasum -a 256 -c -; then
        curl --proto '=https' --proto-redir '=https' -fsSL --retry 3 \
            "$source_url/$remote" -o "$work/$file"
        echo "$hash  $work/$file" | shasum -a 256 -c -
        mv -f "$work/$file" "$file"
    fi
}
fetch ffmpeg "$ffmpeg" "ffmpeg-$suffix"
fetch ffprobe "$ffprobe" "ffprobe-$suffix"
for tool in ffmpeg ffprobe; do
    chmod 755 "$tool"
    lipo "$tool" -verify_arch "$arch"
    otool -L "$tool" | awk 'NR > 1 && $1 !~ /^\/(System\/Library|usr\/lib)\// {
        print "Unexpected media dependency: " $1 > "/dev/stderr"; exit 1
    }'
    "./$tool" -hide_banner -version
done

./ffmpeg -hide_banner -encoders > "$work/encoders"
for encoder in h264_videotoolbox hevc_videotoolbox libx264 libx265 libaom-av1 aac; do
    grep -F " $encoder " "$work/encoders" || { echo "Missing encoder: $encoder" >&2; exit 1; }
done
./ffmpeg -hide_banner -bsfs > "$work/bsfs"
grep -x setts "$work/bsfs" || { echo "Missing VideoToolbox timestamp filter" >&2; exit 1; }
./ffmpeg -hide_banner -filters > "$work/filters"
for filter in afftdn aformat amix asplit aresample pan volume scale pad setsar setparams format; do
    grep -F " $filter " "$work/filters" || { echo "Missing filter: $filter" >&2; exit 1; }
done

if [[ -n $resources ]]; then
    source="ffmpeg-${suffix%%-*}"
    fetch "$source.tar.xz" "$archive" "$source.tar.xz"
    install -m644 "$source.tar.xz" "$resources/"
    for file in COPYING.GPLv2 COPYING.GPLv3 LICENSE.md; do
        tar -xOf "$source.tar.xz" "$source/$file" > "$resources/FFmpeg-$file"
    done
    {
        cat ../../packaging/macos/FFmpeg.txt
        printf '\nSHA-256 of %s.tar.xz\n%s\n' "$source" "$archive"
        for tool in ffmpeg ffprobe; do
            "./$tool" -hide_banner -L
            "./$tool" -hide_banner -buildconf
        done
    } > "$resources/FFmpeg.txt" 2>&1
fi
