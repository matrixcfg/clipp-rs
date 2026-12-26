#!/bin/bash
# Run between package-macos.sh --prepare and --verify in a protected job.
set +x
set -euo pipefail
if [[ ${GITHUB_ACTIONS:-} != true || ${RUNNER_ENVIRONMENT:-} != github-hosted ||
      ${GITHUB_REPOSITORY:-} != ohne-b/clipp-rs || ${GITHUB_REF:-} != refs/heads/main ||
      ${GITHUB_WORKFLOW_REF:-} != ohne-b/clipp-rs/.github/workflows/validation.yml@refs/heads/main ||
      ( ${GITHUB_EVENT_NAME:-} != push && ${GITHUB_EVENT_NAME:-} != workflow_dispatch ) ]]; then
    echo "Developer ID signing requires hosted validation on canonical main." >&2
    exit 1
fi

# Do not pass the encoded credentials to any tools, or use tools from
# the checkout, Homebrew or a previously modified Actions PATH.
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
certificate=${CLIPP_MACOS_P12_BASE64:?}
password=${CLIPP_MACOS_P12_PASSWORD:?}
private_key=${CLIPP_MACOS_API_KEY_BASE64:?}
export -n certificate password private_key
unset CLIPP_MACOS_P12_BASE64 CLIPP_MACOS_P12_PASSWORD CLIPP_MACOS_API_KEY_BASE64
: "${CLIPP_MACOS_API_ISSUER_ID:?}" "${CLIPP_MACOS_API_KEY_ID:?}"
[[ ${CLIPP_MACOS_TEAM_ID:?} =~ ^[A-Z0-9]{10}$ && $(uname -s) == Darwin ]]
cd "$(dirname "$0")/.."
umask 077
work=$(mktemp -d "${RUNNER_TEMP:?}/clipp-sign.XXXXXXXX")
chain="$work/signing.keychain-db"
cleanup() {
    if [[ -f $chain ]]; then security delete-keychain "$chain" || true; fi
    rm -rf -- "$work"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
printf '%s' "$certificate" | base64 -D > "$work/application.p12"
printf '%s' "$private_key" | base64 -D > "$work/api.p8"
unset certificate private_key
passphrase=$(openssl rand -hex 32)
security create-keychain -p "$passphrase" "$chain"
security unlock-keychain -p "$passphrase" "$chain"
security set-keychain-settings -lut 5400 "$chain"
security import "$work/application.p12" -k "$chain" -P "$password" -T /usr/bin/codesign
unset password
rm "$work/application.p12"
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$passphrase" "$chain" >/dev/null
unset passphrase
identity=$(security find-identity -v -p codesigning "$chain" |
    awk -v team="$CLIPP_MACOS_TEAM_ID" '/"Developer ID Application: / && index($0, "(" team ")\"") { print $2 }')
if [[ ! $identity =~ ^[0-9A-Fa-f]{40}$ ]]; then
    echo "Expected one valid Developer ID Application certificate for the configured team." >&2
    exit 1
fi

env -i HOME="$HOME" PATH="$PATH" TMPDIR="${TMPDIR:-/tmp}" \
    CLIPP_MACOS_SIGN_IDENTITY="$identity" CLIPP_MACOS_KEYCHAIN="$chain" \
    CLIPP_MACOS_API_KEY_FILE="$work/api.p8" CLIPP_MACOS_API_KEY_ID="$CLIPP_MACOS_API_KEY_ID" \
    CLIPP_MACOS_API_ISSUER_ID="$CLIPP_MACOS_API_ISSUER_ID" \
    /bin/bash scripts/package-macos.sh --sign
