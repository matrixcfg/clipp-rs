#!/usr/bin/env bash
# The test shares only its own borderless fixture. Do not request TCC grants.
set -euo pipefail
cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
native=apps/engine/src/capture/macos
xcrun clang -fobjc-arc -fblocks -mmacosx-version-min=15.0 -I"$native" \
    "$native"/{capture,encoding,audio}.m scripts/tests/macos-window.m \
    -framework Cocoa -framework AVFoundation -framework AVFAudio -framework ScreenCaptureKit \
    -framework CoreVideo -framework CoreMedia -framework CoreGraphics -framework VideoToolbox \
    -framework AudioToolbox -framework ImageIO -o "$work/window"
"$work/window"
