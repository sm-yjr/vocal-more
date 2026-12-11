#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MANIFEST="$ROOT/eval/context-accuracy-manifest.yaml"
OVERWRITE=0
RATE=175

usage() {
  cat <<'EOF'
Usage: scripts/generate_context_eval_audio.sh [options]

Synthesizes 16kHz mono PCM16 WAV calibration audio for each sample in
eval/context-accuracy-manifest.yaml using macOS say + ffmpeg.
Existing WAV files are preserved by default so real human recordings are not clobbered.

Options:
  --manifest <path>  Path to context accuracy YAML manifest
  --overwrite        Regenerate WAV files even if they already exist
  --rate <wpm>       Speech rate passed to macOS say (default: 175)
  -h, --help         Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --manifest)
      [[ $# -ge 2 ]] || { echo "--manifest requires a value" >&2; exit 2; }
      MANIFEST="$2"
      shift 2
      ;;
    --overwrite)
      OVERWRITE=1
      shift
      ;;
    --rate)
      [[ $# -ge 2 ]] || { echo "--rate requires a value" >&2; exit 2; }
      RATE="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

for command in say ffmpeg; do
  if ! command -v "$command" >/dev/null 2>&1; then
    echo "$command is required" >&2
    exit 1
  fi
done

if [[ ! -f "$MANIFEST" ]]; then
  echo "Manifest not found: $MANIFEST" >&2
  exit 1
fi

if command -v uv >/dev/null 2>&1 && [[ -f "$ROOT/pyproject.toml" ]]; then
  PYTHON_CMD=(uv run python)
else
  PYTHON_CMD=(python3)
fi

TEMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/vocal-more-context-eval.XXXXXX")"
cleanup() {
  find "$TEMP_DIR" -type f -delete
  rmdir "$TEMP_DIR"
}
trap cleanup EXIT

GENERATED=0
SKIPPED=0

while IFS= read -r -d '' sample_id \
  && IFS= read -r -d '' audio_path \
  && IFS= read -r -d '' tts_voice \
  && IFS= read -r -d '' tts_text; do
  mkdir -p "$(dirname "$audio_path")"
  if [[ -f "$audio_path" && "$OVERWRITE" -eq 0 ]]; then
    SKIPPED=$((SKIPPED + 1))
    continue
  fi
  aiff_file="$TEMP_DIR/$sample_id.aiff"
  tmp_wav="$audio_path.tmp.wav"
  say -v "$tts_voice" -r "$RATE" -o "$aiff_file" "$tts_text"
  ffmpeg -hide_banner -loglevel error -y \
    -i "$aiff_file" \
    -ar 16000 -ac 1 -c:a pcm_s16le \
    "$tmp_wav"
  mv "$tmp_wav" "$audio_path"
  GENERATED=$((GENERATED + 1))
done < <(
  "${PYTHON_CMD[@]}" - "$MANIFEST" <<'PY'
from pathlib import Path
import sys
import yaml

manifest_path = Path(sys.argv[1]).resolve()
payload = yaml.safe_load(manifest_path.read_text(encoding="utf-8"))
if not isinstance(payload, dict) or not isinstance(payload.get("samples"), list):
    raise SystemExit("Manifest must contain a 'samples' list")

base_dir = manifest_path.parent
out = sys.stdout.buffer
for sample in payload["samples"]:
    sample_id = str(sample["id"])
    audio_path = str((base_dir / str(sample["audio"])).resolve())
    tts_voice = str(sample.get("tts_voice") or "Tingting")
    tts_text = str(sample.get("tts_text") or sample.get("reference_text") or "")
    for field in (sample_id, audio_path, tts_voice, tts_text):
        out.write(field.encode("utf-8") + b"\0")
PY
)

echo "Context eval audio ready: generated=$GENERATED skipped=$SKIPPED (manifest: $MANIFEST)"
