#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
APP="${1:-$ROOT/dist/Vocal More.app}"
ENTITLEMENTS="$ROOT/packaging/macos/entitlements.plist"
IDENTITY="${VOCAL_MORE_SIGN_IDENTITY:-}"
SPARKLE_FRAMEWORK="$APP/Contents/Frameworks/Sparkle.framework"
SPARKLE_CACHE_ROOT="$ROOT/.build/release-cache/signed-sparkle"

if [[ ! -d "$APP" ]]; then
  echo "App bundle not found: $APP" >&2
  exit 1
fi

if [[ -z "$IDENTITY" ]]; then
  IDENTITY="$(
    security find-identity -p codesigning -v |
      awk -F '"' '/Developer ID Application/ { print $2; exit }'
  )"
fi

if [[ -z "$IDENTITY" ]]; then
  echo "Developer ID Application signing identity was not found." >&2
  echo "Install one in Keychain Access, or set VOCAL_MORE_SIGN_IDENTITY." >&2
  exit 1
fi

echo "Signing $APP"
echo "Identity: $IDENTITY"

# Cache the Developer-ID-signed Sparkle.framework keyed by its Mach-O binary,
# Info.plist, sign_sparkle.sh script, and signing identity. Always verify the
# cached signature strictly before reusing so stale/revoked certs re-sign cleanly.
SPARKLE_CACHE_KEY="$(
  {
    printf '%s\0' "$IDENTITY"
    shasum -a 256 \
      "$ROOT/packaging/macos/sign_sparkle.sh" \
      "$SPARKLE_FRAMEWORK/Versions/Current/Sparkle" \
      "$SPARKLE_FRAMEWORK/Versions/Current/Resources/Info.plist"
  } | shasum -a 256 | awk '{print substr($1, 1, 16)}'
)"
CACHED_SPARKLE="$SPARKLE_CACHE_ROOT/$SPARKLE_CACHE_KEY/Sparkle.framework"

SPARKLE_REUSED=0
if [[ -d "$CACHED_SPARKLE" ]]; then
  rm -rf "$SPARKLE_FRAMEWORK"
  ditto "$CACHED_SPARKLE" "$SPARKLE_FRAMEWORK"
  if codesign --verify --deep --strict "$SPARKLE_FRAMEWORK" >/dev/null 2>&1; then
    SPARKLE_REUSED=1
    echo "Reused verified signed Sparkle.framework ($SPARKLE_CACHE_KEY)"
  fi
fi

if [[ "$SPARKLE_REUSED" == "0" ]]; then
  "$ROOT/packaging/macos/sign_sparkle.sh" "$SPARKLE_FRAMEWORK" "$IDENTITY" 1
  if mkdir -p "$SPARKLE_CACHE_ROOT/$SPARKLE_CACHE_KEY" 2>/dev/null; then
    TMP_SPARKLE="$SPARKLE_CACHE_ROOT/$SPARKLE_CACHE_KEY/.Sparkle.framework.tmp.$$"
    rm -rf "$TMP_SPARKLE"
    if ditto "$SPARKLE_FRAMEWORK" "$TMP_SPARKLE" 2>/dev/null; then
      rm -rf "$CACHED_SPARKLE"
      mv "$TMP_SPARKLE" "$CACHED_SPARKLE" 2>/dev/null || rm -rf "$TMP_SPARKLE"
    fi
  fi
fi

# Sign independent non-Sparkle Mach-O binaries in parallel (Rust desktop has
# no py2app hard links; only Vocal More + libvocal_more_audio.dylib).
SIGN_PIDS=()
while IFS= read -r file; do
  [[ -z "$file" ]] && continue
  codesign --force --timestamp --options runtime --sign "$IDENTITY" "$file" &
  SIGN_PIDS+=("$!")
done < <(
  find "$APP/Contents" -path "$SPARKLE_FRAMEWORK/*" -prune -o -type f -print0 |
    xargs -0 file |
    awk -F: '/Mach-O/ { sub(/ [(]for architecture .*/, "", $1); print $1 }' |
    sort -ru
)

SIGN_FAIL=0
for pid in "${SIGN_PIDS[@]}"; do
  if ! wait "$pid"; then
    SIGN_FAIL=1
  fi
done
if [[ "$SIGN_FAIL" != "0" ]]; then
  echo "Parallel Mach-O signing failed" >&2
  exit 1
fi

codesign --force --timestamp --options runtime \
  --entitlements "$ENTITLEMENTS" \
  --sign "$IDENTITY" "$APP"

codesign --verify --deep --strict --verbose=2 "$APP"

echo "Signed $APP"
