#!/usr/bin/env bash
# Build Sustainer.clap for macOS as a universal (arm64 + x86_64) CLAP bundle.
#
# `cargo aura install --clap` lays out the bundle (Contents/MacOS/Sustainer +
# Contents/Info.plist) from a build for this Mac's own architecture. This
# script then:
#   1. builds the other architecture and merges both into one binary (lipo);
#   2. sets CFBundleIdentifier to the plugin's clap_id (net.clisten4.sustainer).
#      AURA's Info.plist template hard-codes `com.lx-audiolabs.<Name>` and has
#      no setting for it (tools/cargo-aura/src/main.rs, clap_macos_info_plist);
#   3. ad-hoc signs the bundle (`codesign --sign -`). It is not signed with a
#      Developer ID or notarized; see "macOS" in the README.
#
# Needs: Rust with both Apple targets (`rustup target add aarch64-apple-darwin
# x86_64-apple-darwin`), cargo-aura, AURA at ../aura, Xcode command line tools.
#
# Usage: tools/package-macos.sh <out-dir>
#   Writes <out-dir>/Sustainer.clap. <out-dir> is a scratch or output folder;
#   point it at ~/Library/Audio/Plug-Ins/CLAP only to install.
set -euo pipefail

[ "$(uname -s)" = Darwin ] || { echo "package-macos.sh runs on macOS only" >&2; exit 1; }

repo="$(cd "$(dirname "$0")/.." && pwd)"
out="${1:?usage: tools/package-macos.sh <out-dir>}"
mkdir -p "$out"
out="$(cd "$out" && pwd)"
cd "$repo"

# The bundle identifier follows the plugin's CLAP ID, read from the source so
# the two cannot drift apart.
bundle_id="$(sed -n 's/^ *info\.clap_id = "\([^"]*\)";.*/\1/p' src/lib.rs)"
[ "$(printf '%s\n' "$bundle_id" | grep -c .)" = 1 ] || {
  echo "expected exactly one info.clap_id in src/lib.rs, got: '$bundle_id'" >&2
  exit 1
}

case "$(uname -m)" in
  arm64) other=x86_64-apple-darwin ;;
  x86_64) other=aarch64-apple-darwin ;;
  *) echo "unsupported host architecture $(uname -m)" >&2; exit 1 ;;
esac

# The same target dir cargo-aura uses (it asks `cargo metadata` too), so a
# CARGO_TARGET_DIR or a `build.target-dir` in a cargo config cannot make lipo
# pick up a stale build from somewhere else.
target_dir="$(cargo metadata --format-version 1 --no-deps \
  | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
lib=libsustainer_aura.dylib

# 1. Bundle for this Mac's architecture, laid out by AURA.
CLAPINS="$out" cargo aura install --clap --release --locked
bundle="$out/Sustainer.clap"
binary="$bundle/Contents/MacOS/Sustainer"
plist="$bundle/Contents/Info.plist"
test -f "$binary" || { echo "cargo aura install did not produce $binary" >&2; exit 1; }

# 2. The other architecture, merged into one universal binary.
cargo build --locked --release --features clap --target "$other"
lipo -create "$target_dir/release/$lib" "$target_dir/$other/release/$lib" -output "$binary"
chmod 755 "$binary"

# 3. Bundle identifier.
plutil -replace CFBundleIdentifier -string "$bundle_id" "$plist"
plutil -lint "$plist"

# 4. Ad-hoc signature over the finished bundle (binary + Info.plist).
codesign --force --sign - --timestamp=none "$bundle"

# Checks: both slices present, the identifier set, the signature valid.
archs="$(lipo -archs "$binary")"
for arch in arm64 x86_64; do
  case " $archs " in
    *" $arch "*) ;;
    *) echo "missing $arch slice in $binary (have: $archs)" >&2; exit 1 ;;
  esac
done
actual_id="$(plutil -extract CFBundleIdentifier raw "$plist")"
[ "$actual_id" = "$bundle_id" ] || { echo "CFBundleIdentifier is $actual_id, expected $bundle_id" >&2; exit 1; }
codesign --verify --strict --verbose=2 "$bundle"

echo "built $bundle"
echo "  architectures:     $archs"
echo "  CFBundleIdentifier: $actual_id"
echo "  signature:         ad-hoc (no Developer ID, not notarized)"
