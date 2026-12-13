#!/usr/bin/env bash
# Cut a new WaveBrake version: build a universal, Developer-ID-signed,
# notarized and stapled app + DMG, and publish them as a GitHub Release.
#
#   ./scripts/release.sh 0.1.14
#
# Requires:
#   * a "Developer ID Application" certificate in the keychain (Xcode →
#     Settings → Accounts → Manage Certificates → + → Developer ID Application)
#   * notarytool credentials stored once under the profile below:
#       xcrun notarytool store-credentials wavebrake-notary \
#         --apple-id <apple id> --team-id <team id>
#   * `gh` authenticated with push access to the repos below
#
# Env overrides: SIGN_ID, NOTARY_PROFILE, RELEASE_REPO, LEGACY_REPO.
# The in-app updater (src/updater.rs) polls RELEASE_REPO's latest release and
# installs its .zip asset. LEGACY_REPO is where builds up to v0.1.13 looked for
# updates; publishing there too lets those installs reach this version (whose
# updater then follows RELEASE_REPO). Set LEGACY_REPO="" to skip it.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

VERSION="${1:-}"
if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
	echo "usage: $0 <X.Y.Z>" >&2
	exit 2
fi

NOTARY_PROFILE="${NOTARY_PROFILE:-wavebrake-notary}"
RELEASE_REPO="${RELEASE_REPO:-ashworthiv/WaveBrake}"
LEGACY_REPO="${LEGACY_REPO-ashworthiv/WaveBrake-releases}"
APP="$ROOT/dist/WaveBrake.app"
DMG="$ROOT/dist/WaveBrake.dmg"
ZIP="$ROOT/dist/WaveBrake.zip"

if [[ -z "${SIGN_ID:-}" ]]; then
	SIGN_ID="$(security find-identity -v -p codesigning | sed -n 's/.*"\(Developer ID Application:[^"]*\)".*/\1/p' | head -1)"
fi
if [[ -z "$SIGN_ID" ]]; then
	echo "no Developer ID Application certificate found in the keychain" >&2
	exit 1
fi
export SIGN_ID
xcrun notarytool history --keychain-profile "$NOTARY_PROFILE" >/dev/null 2>&1 || {
	echo "notarytool profile '$NOTARY_PROFILE' not found — run: xcrun notarytool store-credentials $NOTARY_PROFILE" >&2
	exit 1
}

notarize() { # <file> — submit, wait, fail loudly with Apple's log on rejection
	local out id
	out="$(xcrun notarytool submit "$1" --keychain-profile "$NOTARY_PROFILE" --wait --output-format json)"
	id="$(echo "$out" | /usr/bin/python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')"
	if ! echo "$out" | grep -q '"status" *: *"Accepted"'; then
		echo "notarization rejected for $1:" >&2
		xcrun notarytool log "$id" --keychain-profile "$NOTARY_PROFILE" >&2 || true
		exit 1
	fi
	echo "    accepted ($id)"
}

echo "==> bumping version to $VERSION"
sed -i '' "s/^version = \".*\"/version = \"$VERSION\"/" "$ROOT/Cargo.toml"
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $VERSION" "$ROOT/skim-agent/Info.plist"

echo "==> building + signing universal app"
"$ROOT/scripts/bundle.sh" --universal

echo "==> notarizing the app"
rm -f "$ZIP"
ditto -c -k --keepParent "$APP" "$ZIP"
notarize "$ZIP"
xcrun stapler staple "$APP"
spctl -a -t exec -vv "$APP"

echo "==> building, signing + notarizing the DMG"
"$ROOT/scripts/dmg.sh" --no-build
codesign --force --sign "$SIGN_ID" --timestamp "$DMG"
notarize "$DMG"
xcrun stapler staple "$DMG"
spctl -a -t open --context context:primary-signature -vv "$DMG"

echo "==> packaging the stapled app for the in-app updater"
rm -f "$ZIP"
ditto -c -k --keepParent "$APP" "$ZIP"

echo "==> committing the version bump"
git add Cargo.toml skim-agent/Info.plist Cargo.lock 2>/dev/null || true
git commit -q -m "Release v$VERSION" || echo "    (version files unchanged)"

NOTES="Download **WaveBrake.dmg**, open it and drag WaveBrake to Applications. Signed with a Developer ID and notarized by Apple. Universal (Apple Silicon + Intel), macOS 15+."
for repo in "$RELEASE_REPO" ${LEGACY_REPO:+"$LEGACY_REPO"}; do
	echo "==> publishing v$VERSION on $repo"
	gh release create "v$VERSION" "$DMG" "$ZIP" --repo "$repo" --title "WaveBrake v$VERSION" --notes "$NOTES"
done

echo "==> done"
