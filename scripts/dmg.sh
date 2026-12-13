#!/usr/bin/env bash
# Build a distributable WaveBrake.dmg — a drag-to-Applications installer.
#
#   ./scripts/dmg.sh              # native-arch app, ad-hoc signed
#   ./scripts/dmg.sh --universal  # aarch64 + x86_64 (send to any Mac)
#
#   ./scripts/dmg.sh --no-build   # package the existing dist/WaveBrake.app
#
# Produces dist/WaveBrake.dmg. Signing/notarizing the DMG is done by release.sh.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# Build the .app first (passes flags like --universal straight through), unless
# --no-build: package the existing dist/WaveBrake.app as-is (release.sh uses this
# so the already-notarized, stapled app goes into the DMG untouched).
if [[ "${1:-}" == "--no-build" ]]; then
	shift
else
	./scripts/bundle.sh "$@"
fi

APP="$ROOT/dist/WaveBrake.app"
DMG="$ROOT/dist/WaveBrake.dmg"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

echo "==> staging"
cp -R "$APP" "$STAGE/WaveBrake.app"
ln -s /Applications "$STAGE/Applications"   # drag-target

echo "==> building $DMG"
rm -f "$DMG"
hdiutil create \
	-volname "WaveBrake" \
	-srcfolder "$STAGE" \
	-fs HFS+ \
	-format UDZO \
	-ov \
	"$DMG" >/dev/null

echo "==> done: $DMG"
ls -lh "$DMG" | awk '{print "    " $5 "  " $9}'
