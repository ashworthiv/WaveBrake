#!/usr/bin/env bash
# Assemble WaveBrake.app from the release binary.
#
#   ./scripts/bundle.sh              # native arch, ad-hoc signed (dev)
#   ./scripts/bundle.sh --universal  # aarch64 + x86_64 lipo'd (distribution)
#   ./scripts/bundle.sh --hardened   # add Hardened Runtime (notarization prep)
#
# Signs with a Developer ID certificate if one is in the keychain (see below),
# otherwise ad-hoc ("-") so the app still runs locally. Notarization happens in
# scripts/release.sh.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

UNIVERSAL=0
HARDENED=0
for arg in "$@"; do
	case "$arg" in
		--universal) UNIVERSAL=1 ;;
		--hardened)  HARDENED=1 ;;
		*) echo "unknown flag: $arg" >&2; exit 2 ;;
	esac
done

APP="$ROOT/dist/WaveBrake.app"
MACOS="$APP/Contents/MacOS"
RES="$APP/Contents/Resources"
PLIST="$ROOT/skim-agent/Info.plist"
ENT="$ROOT/skim-agent/Skim.entitlements"

echo "==> cleaning $APP"
rm -rf "$APP"
mkdir -p "$MACOS" "$RES"

if [[ "$UNIVERSAL" == "1" ]]; then
	echo "==> building universal (aarch64 + x86_64)"
	cargo build --release --target aarch64-apple-darwin -p skim-agent
	cargo build --release --target x86_64-apple-darwin  -p skim-agent
	lipo -create -output "$MACOS/skim-agent" \
		"$ROOT/target/aarch64-apple-darwin/release/skim-agent" \
		"$ROOT/target/x86_64-apple-darwin/release/skim-agent"
else
	echo "==> building native release"
	cargo build --release -p skim-agent
	cp "$ROOT/target/release/skim-agent" "$MACOS/skim-agent"
fi

echo "==> assembling bundle"
cp "$PLIST" "$APP/Contents/Info.plist"
printf 'APPL????' > "$APP/Contents/PkgInfo"
# App icon (CFBundleIconFile = AppIcon → Resources/AppIcon.icns).
if [[ -f "$ROOT/skim-agent/AppIcon.icns" ]]; then
	cp "$ROOT/skim-agent/AppIcon.icns" "$RES/AppIcon.icns"
fi

# Developer ID signing when a certificate is available (SIGN_ID env, or the
# first "Developer ID Application" identity in the keychain); otherwise ad-hoc.
# Developer ID always gets the Hardened Runtime + a secure timestamp, which
# notarization requires.
if [[ -z "${SIGN_ID:-}" ]]; then
	SIGN_ID="$(security find-identity -v -p codesigning | sed -n 's/.*"\(Developer ID Application:[^"]*\)".*/\1/p' | head -1)"
fi
if [[ -n "$SIGN_ID" ]]; then
	SIGN_OPTS=(--force --sign "$SIGN_ID" --entitlements "$ENT" --options runtime --timestamp)
	echo "==> signing with $SIGN_ID"
else
	SIGN_OPTS=(--force --sign - --entitlements "$ENT" --timestamp=none)
	if [[ "$HARDENED" == "1" ]]; then
		SIGN_OPTS+=(--options runtime)
	fi
	echo "==> ad-hoc signing (no Developer ID certificate found)"
fi
codesign "${SIGN_OPTS[@]}" "$APP"

echo "==> verifying"
plutil -lint "$APP/Contents/Info.plist"
codesign -dv "$APP" 2>&1 | sed 's/^/    /'
file "$MACOS/skim-agent"

echo "==> done: $APP"
