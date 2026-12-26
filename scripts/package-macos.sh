#!/usr/bin/env bash
set -euo pipefail

[[ $(uname -s) == Darwin ]]
cd "$(dirname "$0")/.."
case $(uname -m) in
    arm64) arch=arm64 ;;
    x86_64) arch=x64 ;;
    *) echo "Unsupported macOS architecture" >&2; exit 1 ;;
esac
version=$(node scripts/release.mjs version)
build=$(node scripts/release.mjs mac-build-version "$version")
output=${1:-dist/macos}
identity=${CLIPP_MACOS_SIGN_IDENTITY:--}
profile=${CLIPP_MACOS_NOTARY_PROFILE:-}
if [[ $identity == - && -n $profile ]]; then
    echo "Notarization requires a Developer ID signing identity" >&2
    exit 1
fi

umask 022
bash scripts/fetch-media-macos.sh
cargo build --release --workspace --locked
mkdir -p target/macos "$output"
work=$(mktemp -d target/macos/.build.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
app="$work/image/clipp-rs.app"
bin="$app/Contents/MacOS"
resources="$app/Contents/Resources"
agents="$app/Contents/Library/LaunchAgents"
plist="$app/Contents/Info.plist"
icons="$work/clipp.iconset"
mkdir -p "$bin" "$resources" "$agents" "$icons"

install -m644 packaging/macos/Info.plist "$plist"
id=$(plutil -extract CFBundleIdentifier raw -o - "$plist")
install -m644 "packaging/macos/$id.plist" "$agents/"
plutil -insert CFBundleShortVersionString -string "${version%%-*}" "$plist"
plutil -insert CFBundleVersion -string "$build" "$plist"
plutil -insert ClippVersion -string "$version" "$plist"
for key in NSMicrophoneUsageDescription NSAudioCaptureUsageDescription NSScreenCaptureUsageDescription; do
    usage=$(plutil -extract "$key" raw -o - packaging/macos/engine.plist)
    plutil -insert "$key" -string "$usage" "$plist"
done
plutil -lint "$plist" "$agents/$id.plist" packaging/macos/entitlements.plist
for size in 16 32 128 256 512; do
    icon="$icons/icon_${size}x$size"
    sips -Z "$size" assets/clipp_rs.png --out "$icon.png" >/dev/null
    sips -Z "$((size * 2))" assets/clipp_rs.png --out "$icon@2x.png" >/dev/null
done
iconutil -c icns -o "$resources/clipp.icns" "$icons"

install -m644 LICENSE.md NOTICE.md assets/fonts/OFL.txt assets/logo-notice.txt "$resources/"
install -m644 packaging/macos/FFmpeg.txt "$resources/"
echo >> "$resources/FFmpeg.txt"
target/media/ffmpeg -hide_banner -L >> "$resources/FFmpeg.txt"
for tool in clipp-engine clipp-dashboard; do
    install -m755 "${CARGO_TARGET_DIR:-target}/release/$tool" "$bin/$tool"
done
install -m755 target/media/ffmpeg target/media/ffprobe "$bin/"
for file in "$bin/"*; do
    test "$(lipo -archs "$file")" = "$(uname -m)"
    otool -L "$file" | awk 'NR > 1 && $1 !~ /^\/(System\/Library|usr\/lib)\// {
        print "Unexpected bundle dependency: " $1 > "/dev/stderr"; exit 1
    }'
done

# Give each helper a stable identity. Only the recorder and the dashboard
# microphone test need audio input. Sign the enclosing bundle last.
sign=(--force --sign "$identity" --options runtime)
if [[ $identity != - ]]; then sign+=(--timestamp); fi
for tool in ffmpeg ffprobe; do
    codesign "${sign[@]}" --identifier "$id.$tool" "$bin/$tool"
done
audio=(--entitlements packaging/macos/entitlements.plist)
engine_id=$(plutil -extract CFBundleIdentifier raw -o - packaging/macos/engine.plist)
codesign "${sign[@]}" "${audio[@]}" --identifier "$engine_id" "$bin/clipp-engine"
codesign "${sign[@]}" "${audio[@]}" "$app"
codesign --verify --deep --strict --verbose=2 "$app"
test "$("$bin/clipp-engine" --update-public-key)" = "$(node scripts/release.mjs public-key)"
CLIPP_SCOPE=package-check "$bin/clipp-engine" --check-application

notarize() {
    xcrun notarytool submit "$1" --keychain-profile "$profile" --wait
    xcrun stapler staple "$2"
    xcrun stapler validate "$2"
}
if [[ -n $profile ]]; then
    ditto -c -k --keepParent "$app" "$work/app.zip"
    notarize "$work/app.zip" "$app"
fi

ln -s /Applications "$work/image/Applications"
dmg="$work/clipp-rs-$version-macos-$arch.dmg"
hdiutil create -quiet -volname clipp-rs -srcfolder "$work/image" -fs HFS+ -format UDZO "$dmg"
if [[ $identity != - ]]; then
    codesign --sign "$identity" --timestamp --identifier "$id.dmg" "$dmg"
    codesign --verify --strict "$dmg"
fi
if [[ -n $profile ]]; then notarize "$dmg" "$dmg"; fi
hdiutil verify "$dmg"
if [[ -e target/macos/clipp-rs.app ]]; then
    mv target/macos/clipp-rs.app "$work/previous.app"
fi
mv "$app" target/macos/clipp-rs.app
mv "$dmg" "$output/"
