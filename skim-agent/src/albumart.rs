//! Album-art extraction — pulls the embedded cover image bytes from an audio
//! file's container metadata (ID3 APIC, FLAC PICTURE, MP4 cover atom, …) via
//! Symphonia's probe. Decode-independent and cheap: it reads only the
//! container's metadata, never the audio samples. Returns the *encoded* image
//! bytes (JPEG/PNG/…); the caller turns them into an `NSImage`. `None` when the
//! file embeds no cover art.

use std::path::Path;

use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, MetadataRevision, StandardVisualKey};
use symphonia::core::probe::Hint;

/// The encoded cover-art bytes for `path`, if the file embeds any. Prefers a
/// visual tagged as the front cover, else falls back to the first visual.
pub fn extract_cover(path: &Path) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let mut probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()?;

    // Cover art can live in either the probe-level metadata (e.g. an ID3v2 tag
    // ahead of an MP3 stream) or the format reader's own metadata (e.g. FLAC
    // picture blocks). Check the probe log first, then the format.
    if let Some(bytes) = probed
        .metadata
        .get()
        .as_ref()
        .and_then(|m| m.current())
        .and_then(pick_cover)
    {
        return Some(bytes);
    }
    probed.format.metadata().current().and_then(pick_cover)
}

/// Choose the best visual from a metadata revision — a front-cover-tagged image
/// if present, otherwise the first — and copy its encoded bytes.
fn pick_cover(rev: &MetadataRevision) -> Option<Vec<u8>> {
    let visuals = rev.visuals();
    let chosen = visuals
        .iter()
        .find(|v| v.usage == Some(StandardVisualKey::FrontCover))
        .or_else(|| visuals.first())?;
    Some(chosen.data.to_vec())
}
