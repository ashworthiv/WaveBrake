#!/usr/bin/env bash
# Build a distributable WaveBrake.dmg — a drag-to-Applications installer.
#
#   ./scripts/dmg.sh              # native-arch app, ad-hoc signed
#   ./scripts/dmg.sh --universal  # aarch64 + x86_64 (send to any Mac)
#
# Produces dist/WaveBrake.dmg. Note: ad-hoc signing means recipients get
# Gatekeeper's "unidentified developer" warning (right-click → Open, once).
# A Developer ID signature + notarization removes that — separate step.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# Build the .app first (passes flags like --universal straight through).
./scripts/bundle.sh "$@"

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
