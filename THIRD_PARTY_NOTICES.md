# Third-party notices

WaveBrake's own source code is MIT-licensed (see `LICENSE`). Release builds statically link the following third-party code:

| Component | Used for | License |
|---|---|---|
| [LAME 3.100](https://lame.sourceforge.io/) (vendored by [`mp3lame-sys`](https://crates.io/crates/mp3lame-sys) through [`mp3lame-encoder`](https://crates.io/crates/mp3lame-encoder)) | MP3 encoding | LGPL-2.1-or-later |
| [Symphonia](https://github.com/pdeljanov/Symphonia) | Audio decoding | MPL-2.0 |
| [flacenc](https://github.com/yotarok/flacenc-rs) | FLAC encoding | Apache-2.0 |
| [RustFFT](https://github.com/ejmahler/RustFFT) | Key/BPM analysis | MIT OR Apache-2.0 |
| [objc2](https://github.com/madsmtm/objc2) and its framework crates | AppKit / AVFoundation / Metal bindings | MIT OR Apache-2.0 OR Zlib |

## LAME (LGPL-2.1)

The prebuilt WaveBrake binaries statically link LAME. LGPL-2.1 §6 requires that you can relink the application against a modified version of the library. WaveBrake's complete source is public in this repository, so you can do that: modify the vendored LAME sources (or point `mp3lame-sys` at your own copy) and rebuild with `cargo build --release`. The LAME source is available at <https://lame.sourceforge.io/>.

Run `cargo tree` to see the complete dependency graph, and check each crate's `license` field for the rest of the transitive dependencies.
