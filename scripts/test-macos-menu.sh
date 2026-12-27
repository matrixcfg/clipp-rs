#!/usr/bin/env bash
# Run on a disposable graphical Mac. The menu dispatches only to a test receiver.
set -euo pipefail
cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
xcrun clang -fobjc-arc -fblocks -Wall -Wextra -mmacosx-version-min=15.0 \
    -Iapps/engine/src/tray/macos scripts/tests/macos-menu.m \
    -framework Cocoa -framework Foundation -framework CoreFoundation -framework Carbon \
    -framework ApplicationServices -framework CoreGraphics \
    -framework ServiceManagement -framework UserNotifications -o "$work/menu"
"$work/menu"
