#!/bin/bash
# Run on an isolated Mac. No desktop, microphone, system audio or library access.
set -euo pipefail
cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
native=apps/dashboard/src/platform/macos
xcrun clang -fobjc-arc -fblocks -Wall -Wextra -mmacosx-version-min=15.0 -I"$native" \
    "$native/player.m" scripts/tests/macos-playback.m \
    -framework Foundation -framework CoreFoundation -framework AVFoundation -framework CoreImage \
    -framework CoreMedia -framework CoreGraphics -framework CoreVideo -o "$work/playback"
clip="$work/clip #1.mp4"
target/media/ffmpeg -nostdin -v error \
    -f lavfi -i "color=blue:s=960x540:r=24:d=3,drawbox=h=ih/2:color=red:t=fill,drawbox=h=ih/2:color=lime:t=fill:enable='gte(t,1)'" \
    -f lavfi -i "sine=frequency=440:duration=3" \
    -f lavfi -i "sine=frequency=880:duration=3" \
    -map 0:v:0 -map 1:a:0 -map 2:a:0 -c:a aac -c:v libx264 -preset ultrafast \
    -pix_fmt yuv420p -movflags +faststart "$clip"
# Give the movie one full second of video after both AAC tracks end.
target/media/ffmpeg -nostdin -v error -f lavfi -i "color=blue:s=160x90:r=24:d=4" \
    -i "$clip" -map 0:v:0 -map 1:a -c:a copy \
    -c:v libaom-av1 -usage realtime -cpu-used 8 -lag-in-frames 0 \
    -threads 2 "$work/av1.mp4"
target/media/ffmpeg -nostdin -v error -i "$work/av1.mp4" -map 0:v:0 -c copy "$work/silent.mp4"
"$work/playback" "$clip" "$work/av1.mp4" "$work/silent.mp4"
