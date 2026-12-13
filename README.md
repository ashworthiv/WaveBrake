# WaveBrake

**Preview, for audio.** Ever double-click an audio file and watch the *entire* Apple Music app launch, just to hear eight seconds of it? Ever wish Preview could trim audio?

WaveBrake is the tiny Mac app that should have shipped with macOS. Double-click a file and it's already playing. Double-click another and it swaps in instantly. Drag the yellow grips to trim, export an MP3, and hit **Esc**: it's gone.

<p align="center"><img src="assets/demo.gif" alt="Trimming a track in WaveBrake by dragging the yellow grips, then the WaveBrake window" width="800"></p>

<p align="center"><b><a href="assets/wavebrake-promo.mp4">▶ Watch the 1-minute promo video (with sound)</a></b></p>

There's no Dock icon, no ⌘-Tab entry, no library to import into, and no project to save. It's written in Rust and talks to AppKit, AVAudioEngine and Metal directly through [objc2](https://github.com/madsmtm/objc2): no Electron, no web view.

## What it does

- **Double-click and it plays.** Set WaveBrake as your default audio app (it offers on first launch) and double-click becomes your preview key. Double-click another file and it swaps in, in the same window.
- **Plays anything you've got:** MP3, WAV, AIFF, FLAC, M4A (AAC/ALAC) and OGG Vorbis, decoded in pure Rust with [Symphonia](https://github.com/pdeljanov/Symphonia) and played through AVAudioEngine.
- **GPU waveform scrubber** drawn with a hand-written Metal shader. Click or drag to scrub.
- **Trim with a drag.** Pull the yellow in/out grips; they snap to the nearest zero-crossing so cuts don't click. Playback stays inside the selection.
- **Lossless trim (⇧E):**

  | Format | How it's cut | Result |
  |---|---|---|
  | WAV / AIFF | byte-copies the sample range and rewrites the header | bit-identical audio |
  | MP3 | cuts on frame boundaries, never re-encodes | no generation loss |
  | FLAC | lossless re-encode | mathematically identical audio |

- **Export as MP3 (320 kbps, LAME), WAV, AIFF or FLAC**, either the whole file or just the selection. Files are written next to the original as `Name [Edit 1].mp3` and never overwrite anything.
- **Replace Original**: losslessly overwrite the source with the trimmed selection. The write is atomic (temp file plus rename), so a failed write can't corrupt the original.
- **Key and BPM detection**, shown as e.g. `144 BPM · A min`. Key detection is a hint, roughly 70–80% accurate. BPM is folded into the 70–180 range.
- **Tempo without pitch change.** Set 0.5–2.0× with the slider, or type a target BPM. **Exports bake in the tempo you're hearing.** The menu says so ("Export as MP3 · 160 BPM") and names the file `Name [Edit 1] [160 BPM].mp3`.
- **Recents with memory.** Up to five recent tracks in the `>>` popover; click one to A/B between files. Each track remembers its playhead position, volume and speed.
- **Drag out to your DAW.** ⌥-drag the panel to drop the selection into Ableton, Logic or anywhere else as a real WAV file.
- **Light, dark, or follow the system**, plus a built-in updater that checks this repo's GitHub Releases.

## Keyboard and mouse

| Input | Action |
|---|---|
| Space | Play / pause |
| ← / → | Seek 5 s |
| E or ⌘E | Export selection as MP3 (at the current tempo) |
| ⇧E or ⇧⌘E | Lossless trim in the source format (always original tempo) |
| ⌘, | Settings |
| Esc or ⌘Q | Quit |
| Drag the yellow grips | Set in / out points |
| ⌥-drag | Drag the selection out as a file |

## Install

1. Download **[WaveBrake.dmg](https://github.com/ashworthiv/WaveBrake/releases/latest/download/WaveBrake.dmg)** (or grab it from [Releases](https://github.com/ashworthiv/WaveBrake/releases/latest)).
2. Open it and drag WaveBrake to Applications. It's signed with a Developer ID and notarized by Apple, so it opens normally.
3. Open any audio file with WaveBrake (right-click → Open With → WaveBrake). On first launch it offers to become your default audio player, or you can do that later in Settings.

Requires **macOS 15 Sequoia or later**. Universal: Apple Silicon and Intel. WaveBrake checks GitHub Releases for updates and offers to install them.

```bash
open -a WaveBrake path/to/file.wav   # from the terminal
```

## Build from source

You need Rust 1.85+ and Xcode Command Line Tools.

```bash
git clone https://github.com/ashworthiv/WaveBrake.git
cd WaveBrake
cargo test --workspace
./scripts/bundle.sh              # → dist/WaveBrake.app (native arch, ad-hoc signed)
./scripts/bundle.sh --universal  # Apple Silicon + Intel
```

The crate is still called `skim-agent`, after the project's working title.

## How it's built

| Layer | Choice |
|---|---|
| App shell | Rust + [objc2](https://github.com/madsmtm/objc2): an `NSPanel` in an `LSUIElement` agent app |
| Decode | [Symphonia](https://github.com/pdeljanov/Symphonia), pure Rust |
| Playback | AVAudioEngine → AVAudioUnitTimePitch (pitch-preserving speed) |
| Tempo export | the same time-pitch unit in an offline manual-rendering engine, so the file matches what you heard |
| Waveform | `CAMetalLayer` plus a small hand-rolled Metal pipeline; no wgpu, no winit |
| MP3 encode | [`mp3lame-encoder`](https://crates.io/crates/mp3lame-encoder) (LAME 3.100, statically linked) |
| FLAC encode | [flacenc](https://github.com/yotarok/flacenc-rs) |
| Key / BPM | FFT onset autocorrelation + Krumhansl–Schmuckler key profiles via [RustFFT](https://github.com/ejmahler/RustFFT) |

## What it doesn't do (yet)

- **No Spacebar Quick Look.** macOS reserves Quick Look for audio formats it previews natively, and third-party extensions aren't invoked for MP3/WAV/AIFF/M4A/FLAC. Set WaveBrake as your default player and double-click becomes your preview key.
- **No drag-a-file-onto-the-panel.** Open files with Open With, double-click or `open -a`.
- **Lossless trim and Replace Original don't support M4A or OGG.** Use Export for those.
- **No keyboard in/out points**; trim is mouse-only for now.

PRs welcome, especially for any of the above.

## License

MIT. See [LICENSE](LICENSE). Release builds statically link LAME (LGPL-2.1) and other third-party crates; see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

Music in the promo video: "Psychic Energy" by Cope Cutters, written and produced by Gabriel Charles Kirshoff and Jeff Peters. Used with permission.
