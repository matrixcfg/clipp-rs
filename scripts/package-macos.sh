#!/usr/bin/env bash
set -euo pipefail

[[ $(uname -s) == Darwin ]]
cd "$(dirname "$0")/.."
case ${1:-} in
    --prepare|--sign|--verify) step=$1; shift ;;
    --*) echo "Usage: $0 [--prepare|--sign|--verify] [output-directory]" >&2; exit 1 ;;
    *)
        for step in --prepare --sign --verify; do
            bash scripts/package-macos.sh "$step" "$@"
        done
        exit 0 ;;
esac
case $(uname -m) in
    arm64) arch=arm64 ;;
    x86_64) arch=x64 ;;
    *) echo "Unsupported macOS architecture" >&2; exit 1 ;;
esac
output=${1:-dist/macos}
prepared=target/macos/prepared.app
product=target/macos/clipp-rs.app
# Preserve the relative links in NOTICE.md alongside the original flat resources.
notice_files=(
    assets/logo-notice.txt assets/fonts/OFL.txt assets/icons/LICENSE
    docs/media-tools.md packaging/macos/FFmpeg.txt packaging/windows/NSIS-COPYING.txt
)
if [[ $step == --verify ]]; then
    version=$(node scripts/release.mjs version)
    test "$(plutil -extract ClippVersion raw -o - "$product/Contents/Info.plist")" = "$version"
    codesign --verify --deep --strict --verbose=2 "$product"
    hdiutil verify "$output/clipp-rs-$version-macos-$arch.dmg"
    bin="$product/Contents/MacOS"
    embedded_key=$("$bin/clipp-engine" --update-public-key)
    expected_key=$(node scripts/release.mjs public-key)
    if [[ ! $embedded_key =~ [^[:space:]] || $embedded_key != "$expected_key" ]]; then
        echo "Missing or mismatched update public key" >&2
        exit 1
    fi
    for file in NOTICE.md "${notice_files[@]}"; do
        cmp "$file" "$product/Contents/Resources/$file"
    done
    CLIPP_SCOPE=package-check "$bin/clipp-engine" --check-application
    exit 0
fi

umask 022
mkdir -p target/macos "$output"
work=$(mktemp -d target/macos/.build.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
app="$work/image/clipp-rs.app"
bin="$app/Contents/MacOS"
resources="$app/Contents/Resources"
agents="$app/Contents/Library/LaunchAgents"
plist="$app/Contents/Info.plist"
id=$(plutil -extract CFBundleIdentifier raw -o - packaging/macos/Info.plist)

# CI builds and runs third-party tools before importing signing credentials.
if [[ $step == --prepare ]]; then
    version=$(node scripts/release.mjs version)
    build=$(node scripts/release.mjs mac-build-version "$version")
    cargo build --release --workspace --locked
    icons="$work/clipp.iconset"
    mkdir -p "$bin" "$resources" "$agents" "$icons"

    install -m644 packaging/macos/Info.plist "$plist"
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
    for file in "${notice_files[@]}"; do
        mkdir -p "$resources/${file%/*}"
        install -m644 "$file" "$resources/$file"
    done
    bash scripts/fetch-media-macos.sh --resources "$resources"
    for tool in clipp-engine clipp-dashboard; do
        install -m755 "${CARGO_TARGET_DIR:-target}/release/$tool" "$bin/$tool"
    done
    install -m755 target/media/ffmpeg target/media/ffprobe "$bin/"
    for file in "$bin/"*; do
        test "$(lipo -archs "$file")" = "$(uname -m)"
        # A newer SDK is fine. The loader must still accept every binary
        # on 15.0, including media tools with older Mach-O load commands.
        otool -l "$file" | awk '
            $1 == "cmd" { legacy = ($2 == "LC_VERSION_MIN_MACOSX") }
            $1 == "minos" || (legacy && $1 == "version") {
                split($2, v, /\./)
                if (v[1] + 0 > 15 || (v[1] == 15 && v[2] + v[3] > 0)) exit 1
                found = 1
            }
            END { if (!found) exit 1 }
        ' || { echo "Incompatible macOS deployment target: $file" >&2; exit 1; }
        otool -L "$file" | awk 'NR > 1 && $1 !~ /^\/(System\/Library|usr\/lib)\// {
            print "Unexpected bundle dependency: " $1 > "/dev/stderr"; exit 1
        }'
    done

    if [[ -e $prepared || -L $prepared ]]; then mv "$prepared" "$work/stale.app"; fi
    mv "$app" "$prepared"
    exit 0
fi

# While the signing key is available, run only system tools. No cargo,
# Node.js, packaged binaries or programs supplied by the build may run.
[[ -d $prepared && ! -L $prepared ]]
links=$(find "$prepared" -type l -print)
[[ -z $links ]]
mkdir "$work/image"
mv "$prepared" "$app"
version=$(plutil -extract ClippVersion raw -o - "$plist")
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-(alpha|beta|rc)\.[0-9]+)?$ ]]
identity=${CLIPP_MACOS_SIGN_IDENTITY:--}
profile=${CLIPP_MACOS_NOTARY_PROFILE:-}
key=${CLIPP_MACOS_API_KEY_FILE:-}
if [[ $identity == - && ( -n $profile || -n $key ) ]]; then
    echo "Notarization requires a Developer ID signing identity" >&2
    exit 1
fi

# Give each helper a stable identity. Only the recorder and the dashboard
# microphone test need audio input. Sign the enclosing bundle last.
sign=(--force --sign "$identity")
if [[ -n ${CLIPP_MACOS_KEYCHAIN:-} ]]; then sign+=(--keychain "$CLIPP_MACOS_KEYCHAIN"); fi
if [[ $identity != - ]]; then sign+=(--timestamp); fi
image_sign=("${sign[@]}")
sign+=(--options runtime)
for tool in ffmpeg ffprobe; do
    codesign "${sign[@]}" --identifier "$id.$tool" "$bin/$tool"
done
audio=(--entitlements packaging/macos/entitlements.plist)
engine_id=$(plutil -extract CFBundleIdentifier raw -o - packaging/macos/engine.plist)
codesign "${sign[@]}" "${audio[@]}" --identifier "$engine_id" "$bin/clipp-engine"
codesign "${sign[@]}" "${audio[@]}" "$app"
codesign --verify --deep --strict --verbose=2 "$app"

notarize() {
    local auth
    if [[ -n $key ]]; then
        auth=(--key "$key" --key-id "${CLIPP_MACOS_API_KEY_ID:?}" --issuer "${CLIPP_MACOS_API_ISSUER_ID:?}")
    else
        auth=(--keychain-profile "$profile")
    fi
    xcrun notarytool submit "$1" "${auth[@]}" --wait --output-format plist > "$work/submission.plist"
    plutil -p "$work/submission.plist"
    test "$(plutil -extract status raw -o - "$work/submission.plist")" = Accepted
    xcrun stapler staple "$2"
    xcrun stapler validate "$2"
}
if [[ -n $profile || -n $key ]]; then
    ditto -c -k --keepParent "$app" "$work/app.zip"
    notarize "$work/app.zip" "$app"
fi

ln -s /Applications "$work/image/Applications"
dmg="$work/clipp-rs-$version-macos-$arch.dmg"
# DiskImages can report a busy device while it detaches the temporary
# volume. Keep its diagnostics and retry only inside this private build.
for attempt in 1 2 3; do
    if hdiutil create -ov -volname clipp-rs -srcfolder "$work/image" -fs HFS+ -format UDZO "$dmg"; then
        break
    fi
    echo "Disk image creation failed on attempt $attempt" >&2
    if [[ $attempt == 3 ]]; then exit 1; fi
    sleep "$((attempt * 3))"
done
if [[ $identity != - ]]; then
    codesign "${image_sign[@]}" --identifier "$id.dmg" "$dmg"
    codesign --verify --strict "$dmg"
fi
if [[ -n $profile || -n $key ]]; then notarize "$dmg" "$dmg"; fi
if [[ -e $product || -L $product ]]; then
    mv "$product" "$work/previous.app"
fi
mv "$app" "$product"
mv "$dmg" "$output/"
