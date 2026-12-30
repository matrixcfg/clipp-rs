#!/usr/bin/env bash

check_update_key() {
    local expected actual
    expected=$(node scripts/release.mjs public-key) || return 1
    actual=$("$@" --update-public-key) || return 1
    if [[ -z $actual || $actual != "$expected" ]]; then
        echo "Missing or mismatched update public key in $1" >&2
        return 1
    fi
}

install_notices() {
    local docs=$1 file
    install -Dm644 LICENSE.md "$docs/copyright"
    for file in NOTICE.md assets/logo-notice.txt assets/fonts/OFL.txt assets/icons/LICENSE \
        docs/media-tools.md packaging/windows/NSIS-COPYING.txt packaging/macos/FFmpeg.txt; do
        install -Dm644 "$file" "$docs/$file"
    done
    # Keep the original installed paths alongside the links from NOTICE.md.
    ln -s assets/logo-notice.txt "$docs/logo-notice.txt"
    ln -s assets/fonts/OFL.txt "$docs/OFL.txt"
}
