#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
source packaging/linux/payload.sh

docs=$(mktemp -d)
trap 'rm -rf -- "$docs"' EXIT
install_notices "$docs"
cmp LICENSE.md "$docs/copyright"
cmp NOTICE.md "$docs/NOTICE.md"
cmp assets/logo-notice.txt "$docs/logo-notice.txt"
cmp assets/fonts/OFL.txt "$docs/OFL.txt"
links=$(grep -oP '\]\(\K(?!https?://)[^)]+' "$docs/NOTICE.md")
while IFS= read -r file; do
    file=${file%%#*}
    cmp "$file" "$docs/$file"
done <<< "$links"

# Return the requested stdout and exit status independently for each probe.
node() {
    [[ $* == 'scripts/release.mjs public-key' ]] || return 1
    printf '%s\n' "$release_key"
    return "$release_status"
}
engine() {
    [[ $* == --update-public-key ]] || return 1
    printf '%s\n' "$engine_key"
    return "$engine_status"
}
probe() {
    local release_key=$1 release_status=$2 engine_key=$3 engine_status=$4
    check_update_key engine
}
reject() {
    if probe "$@" 2>/dev/null; then
        echo "Accepted invalid update key (release=$1/$2, engine=$3/$4)" >&2
        exit 1
    fi
}

probe  key 0 key 0
reject key 0 other 0
reject key 1 key 0
reject key 0 key 1
reject ''  0 key 0
reject key 0 ''  0
reject ''  0 ''  0
reject ''  1 ''  1
