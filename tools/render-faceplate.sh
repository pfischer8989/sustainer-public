#!/usr/bin/env bash
# Render the Sustainer faceplate (ui/main.slint) to PNG screenshots, headless.
#
# Uses `slint-viewer --screenshot` from the Slint release that matches the
# pinned Slint version (1.18.1), with AURA's bundled fonts, so the images are
# real renders of the faceplate source. CI runs this and uploads the PNGs as
# the `faceplate-screenshots` artifact.
#
# Usage: tools/render-faceplate.sh <out-dir> [aura-dir]
#   aura-dir defaults to ../aura next to this repository.
#   SLINT_VIEWER overrides the viewer binary (default: slint-viewer on PATH).
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
out="${1:?usage: tools/render-faceplate.sh <out-dir> [aura-dir]}"
# Absolute: slint resolves a relative -I against the importing .slint file.
aura="$(cd "${2:-$repo/../aura}" && pwd)"
fonts="$aura/crates/aura-build/fonts"
viewer="${SLINT_VIEWER:-slint-viewer}"

test -f "$fonts/NotoSans-Regular.ttf" || { echo "AURA fonts not found in $fonts" >&2; exit 1; }
mkdir -p "$out"
states="$(mktemp -d)"
trap 'rm -rf "$states"' EXIT

# A fresh instance: sustain on at 50%, every harmony voice off.
echo '{}' > "$states/fresh.json"

# Playing: the 3rd and 5th on in A natural minor, panned a little left.
cat > "$states/harmony.json" <<'JSON'
{
  "sus-amount": 0.72,
  "sus-floor": -60.0,
  "thr-enabled": true,
  "thr-level": 0.4,
  "hrm-enabled": true,
  "hrm-level": 0.65,
  "hrm-pan": -0.3,
  "hrm-key": 9,
  "hrm-scale": 1,
  "input": 1.2,
  "mix": 0.8
}
JSON

# Sustain footswitch off, every LED dark.
echo '{ "sus-enabled": false }' > "$states/bypass.json"

for state in fresh harmony bypass; do
  for scale in 1 2; do
    suffix=""
    if [ "$scale" = 2 ]; then suffix="@2x"; fi
    SLINT_SCALE_FACTOR="$scale" "$viewer" -I "$fonts" --style fluent \
      --load-data "$states/$state.json" \
      --screenshot "$out/faceplate-$state$suffix.png" \
      "$repo/ui/main.slint"
  done
done

# Resized editors. A host may set any size from 350x450 to 1400x1800
# (src/editor.rs): 50%, 150% and 200% of the 700x900 design size, and a
# window of another shape, where the faceplate keeps its own shape with the
# chassis colour around it.
for size in 350x450 1050x1350 1400x1800 1000x900; do
  "$viewer" -I "$fonts" --style fluent --size "$size" \
    --load-data "$states/harmony.json" \
    --screenshot "$out/faceplate-harmony-$size.png" \
    "$repo/ui/main.slint"
done

ls -l "$out"
