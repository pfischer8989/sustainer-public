# Sustainer

![Sustainer faceplate](docs/faceplate.png)

Sustainer is a guitar pedal as a CLAP plugin: an infinite-style sustain that
still decays naturally, plus diatonic harmony voices that follow the key you
play in. It is built on [AURA](https://github.com/LX-Audiolabs/aura) (Rust,
CLAP-first, Slint UI) and published by cListen4.

## Features

- **Sustain that still decays.** An envelope-driven gain, referenced to each
  note's peak, stretches the string's natural decay instead of compressing it
  flat. Notes ring for far longer but still fade out on their own; the attack
  is exactly as played. Re-picks and mutes are tracked so a new note never
  overshoots and a muted string lets go. A 2 ms look-ahead keeps the pick of a
  new note from crackling while the previous note is still boosted (the plugin
  reports that delay to the host as latency).
- **Diatonic harmony.** A 3rd, 4th, 5th and 7th above the note you play, in the
  selected Key and Scale (major or natural minor). Each voice has its own
  on/off and level, and Harmony Pan places them together in the stereo field.
  A YIN pitch tracker names the note, with hysteresis so vibrato and bends do
  not flip the interval.
- **Rusted-steel stompbox UI.** The faceplate lays the controls out as a pedal:
  SUSTAIN, HARMONY (a row per voice) and MASTER (input, output, mix).
- **Host resize.** Drag the plugin window's edge in the host and the faceplate
  scales with it, from half size to double size, with sharp text at every
  step.
- Stereo or mono in/out.

The signal chain is: input gain → sustain → harmony → dry/wet mix → output
gain. Sustain is on by default at 50%; every harmony voice is off by default.

## Install

Pre-compiled builds are available on Gumroad
(<https://clisten4.gumroad.com>), pay what you want. The source is here under
GPL-3.0-or-later. Each build has:

- `Sustainer-<version>-linux-x86_64.zip`: Linux, x86_64.
- `Sustainer-<version>-macos-universal.zip`: macOS, Apple Silicon and Intel.
- `SHA256SUMS`: checksums of both zips (`sha256sum -c SHA256SUMS
  --ignore-missing` on Linux, `shasum -a 256 -c SHA256SUMS --ignore-missing`
  on macOS).

Each zip holds `Sustainer.clap`. Sustainer is a CLAP plugin only, so it loads
in CLAP hosts such as REAPER and Bitwig. After installing, rescan plugins in
the host.

### Linux

Unzip `Sustainer.clap` into `~/.clap` (just for you) or `/usr/lib/clap` (all
users):

```bash
mkdir -p ~/.clap
unzip Sustainer-<version>-linux-x86_64.zip -d ~/.clap
```

### macOS

Unzip `Sustainer.clap` into `~/Library/Audio/Plug-Ins/CLAP` (Safari may
already have unzipped it into Downloads; then move the bundle there instead):

```bash
mkdir -p ~/Library/Audio/Plug-Ins/CLAP
ditto -x -k Sustainer-<version>-macos-universal.zip ~/Library/Audio/Plug-Ins/CLAP/
```

The macOS build is **ad-hoc signed and not notarized** by Apple, so macOS
quarantines the downloaded copy and may block it the first time a host loads
it. Clear the quarantine flag once after installing:

```bash
xattr -dr com.apple.quarantine ~/Library/Audio/Plug-Ins/CLAP/Sustainer.clap
```

or allow it under System Settings → Privacy & Security, or right-click → Open
on it in Finder.

macOS gets CLAP only. AURA has no Audio Unit support, so Logic cannot load
Sustainer.

## Build from source

`Cargo.toml` finds AURA by relative path, so AURA must be checked out beside
this repository at `../aura`. CI pins AURA at commit `1e7a78a`
(`AURA_REF` in `.github/workflows/ci.yml`); building against that commit is
the tested combination.

```bash
# one-time: clone AURA beside this repo and install its cargo subcommand
git clone https://github.com/LX-Audiolabs/aura.git ../aura
git -C ../aura checkout 1e7a78a
cargo install --path ../aura/tools/cargo-aura --locked
export AURA_PATH="$(cd ../aura && pwd)"

# build, test, install
cargo aura build --clap --release
cargo test --features clap
CLAPINS="$HOME/.clap" cargo aura install --clap --release   # Linux
```

`cargo aura install` packages the plugin as `Sustainer.clap`. `aura.toml` has
a Windows install directory by default, so on Linux point `CLAPINS` at
`~/.clap` as above.

On Linux, the X11 editor tests are listed as ignored by `cargo test` because
they need an X server. Run them under Xvfb:

```bash
xvfb-run -a cargo test --features clap first_frame -- --ignored
```

### macOS bundle

To build the universal macOS bundle on a Mac (Rust with both Apple targets,
cargo-aura and AURA at `../aura` as above, plus the Xcode command line tools):

```bash
rustup target add aarch64-apple-darwin x86_64-apple-darwin
tools/package-macos.sh /tmp/sustainer-mac   # writes /tmp/sustainer-mac/Sustainer.clap
```

`tools/package-macos.sh` lets `cargo aura install` lay out the bundle, merges
both architectures into one binary, sets the bundle's `CFBundleIdentifier` to
the CLAP ID `net.clisten4.sustainer`, and signs it ad hoc.

### Faceplate

The faceplate is drawn in Slint (`ui/main.slint`, widgets in
`ui/widgets.slint`). The enclosure texture `ui/enclosure.jpg` is original and
procedural: `tools/enclosure_texture.py` (Pillow) regenerates it. To render
the faceplate headless:

```bash
tools/render-faceplate.sh /tmp/faceplate   # needs slint-viewer 1.18.1 on PATH and ../aura
```

### Continuous integration and releases

CI (`.github/workflows/ci.yml`) builds and tests on Linux and macOS, runs
clippy, validates the plugin with clap-validator, and uploads faceplate
screenshots and a macOS bundle as workflow artifacts. Release builds come
from `.github/workflows/release.yml`: pushing a `v*` tag, or running it by
hand, builds both zips, validates them, and keeps them with `SHA256SUMS` as a
workflow artifact for 90 days. Compiled builds are distributed on Gumroad
(<https://clisten4.gumroad.com>); the source is here under GPL-3.0-or-later.

## Notes

**Resizing.** The editor opens at 700 × 900 and scales from 350 × 450 to
1400 × 1800 as one piece, in 1/16 steps so labels stay sharp. The pinned AURA
does not send CLAP resize hints, so a host may let the window take any shape;
the faceplate then fills the width or height, whichever it reaches first. The
size lasts while the plugin instance is open but is not saved with the
project.

**Linux first frame.** The baseview version under the pinned AURA can miss
the moment the host shows its window and then never draw (a blank grey editor
on first open in REAPER). A small guard (`src/first_frame.rs`) watches a newly
opened editor and, if nothing has drawn 300 ms after the window is visible,
nudges baseview into drawing.

## License

Sustainer is free software, licensed under the GNU General Public License,
version 3 or (at your option) any later version (`GPL-3.0-or-later`); see
[LICENSE](LICENSE). The licence covers the whole combined work with AURA.

Copyright (C) 2026 cListen4.
