#!/usr/bin/env bash
# Cut a new WaveBrake version and publish it as a GitHub Release on the
# binaries-only WaveBrake-releases repo — the one command that replaces
# "send everyone a new zip". The app's built-in updater (src/updater.rs)
# polls that repo's "latest release" and offers to install it.
#
#   ./scripts/release.sh 0.1.1
#
# What it does:
#   1. Bumps the version in Cargo.toml (workspace.package.version) and
#      skim-agent/Info.plist (CFBundleShortVersionString) — kept in lockstep,
#      since the in-app updater compares against CARGO_PKG_VERSION at compile
#      time and Info.plist drives the Finder-visible version.
#   2. Builds the release .app, .dmg, and .zip (via bundle.sh / dmg.sh).
#   3. Creates a GitHub Release tagged vX.Y.Z on ashworthiv/WaveBrake-releases
#      with the .zip and .dmg attached.
#
# Requires: `gh` authenticated with push access to WaveBrake-releases.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

VERSION="${1:-}"
if [[ -z "$VERSION" ]]; then
	echo "usage: $0 <version>   e.g. $0 0.1.1" >&2
	exit 2
fi
if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
	echo "version must be X.Y.Z (got: $VERSION)" >&2
	exit 2
fi

RELEASES_REPO="ashworthiv/WaveBrake-releases"

echo "==> bumping version to $VERSION"
sed -i '' "s/^version = \".*\"/version = \"$VERSION\"/" "$ROOT/Cargo.toml"
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $VERSION" "$ROOT/skim-agent/Info.plist"

echo "==> building release artifacts"
"$ROOT/scripts/dmg.sh"
ditto -c -k --keepParent "$ROOT/dist/WaveBrake.app" "$ROOT/dist/WaveBrake.zip"

echo "==> committing the version bump"
git add Cargo.toml skim-agent/Info.plist Cargo.lock 2>/dev/null || true
git commit -q -m "Release v$VERSION" || echo "    (nothing to commit — version files unchanged)"

echo "==> publishing GitHub Release v$VERSION on $RELEASES_REPO"
gh release create "v$VERSION" \
	"$ROOT/dist/WaveBrake.zip" \
	"$ROOT/dist/WaveBrake.dmg" \
	--repo "$RELEASES_REPO" \
	--title "WaveBrake v$VERSION" \
	--notes "See the app's Settings → Updates, or download WaveBrake.dmg below."

echo "==> done — anyone running an older WaveBrake will be offered this update automatically."
