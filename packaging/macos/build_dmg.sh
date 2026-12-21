#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
APP="$ROOT/dist/Vocal More.app"
STAGING="$ROOT/dist/dmg-staging"
VERSION="$(python3 "$ROOT/packaging/macos/read_version.py")"
DMG="$ROOT/dist/Vocal-More-${VERSION}.dmg"
VOLNAME="Vocal More"
IDENTITY="${VOCAL_MORE_SIGN_IDENTITY:-}"

"$ROOT/packaging/macos/build_app.sh"

if [[ -z "$IDENTITY" ]]; then
  IDENTITY="$(
    security find-identity -p codesigning -v |
      awk -F '"' '/Developer ID Application/ { print $2; exit }'
  )"
fi

if [[ -n "$IDENTITY" ]]; then
  VOCAL_MORE_SIGN_IDENTITY="$IDENTITY" "$ROOT/packaging/macos/sign_app.sh" "$APP"
elif [[ "${VOCAL_MORE_ALLOW_UNSIGNED_DMG:-0}" == "1" ]]; then
  echo "Warning: creating an unsigned local-test DMG because VOCAL_MORE_ALLOW_UNSIGNED_DMG=1." >&2
else
  echo "Developer ID Application signing identity was not found." >&2
  echo "A distributable DMG requires Developer ID signing and notarization." >&2
  echo "For a local-test DMG only, rerun with VOCAL_MORE_ALLOW_UNSIGNED_DMG=1." >&2
  exit 1
fi

rm -rf "$STAGING" "$DMG"
mkdir -p "$STAGING"
ditto "$APP" "$STAGING/Vocal More.app"
ditto "$ROOT/LICENSE" "$STAGING/LICENSE.txt"
ln -s /Applications "$STAGING/Applications"

DMG_FORMAT="${VOCAL_MORE_DMG_FORMAT:-ULFO}"
HDIUTIL_ARGS=(
  create
  -volname "$VOLNAME"
  -srcfolder "$STAGING"
  -ov
  -format "$DMG_FORMAT"
)
if [[ "$DMG_FORMAT" == "UDZO" ]]; then
  DMG_ZLIB_LEVEL="${VOCAL_MORE_DMG_ZLIB_LEVEL:-1}"
  HDIUTIL_ARGS+=(-imagekey "zlib-level=${DMG_ZLIB_LEVEL}")
fi
hdiutil "${HDIUTIL_ARGS[@]}" "$DMG"

rm -rf "$STAGING"

if [[ -n "$IDENTITY" ]]; then
  codesign --force --timestamp --sign "$IDENTITY" "$DMG"
  codesign --verify --verbose=2 "$DMG"
fi

echo "Built $DMG"
