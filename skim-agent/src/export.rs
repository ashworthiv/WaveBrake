//! Export — the differentiator. MP3 encode (statically-linked LAME 3.100) plus
//! a plain PCM WAV writer. Apple's tools don't export MP3; WaveBrake does.
//!
//! Note the distinction:
//!   * **MP3 export** (this file) always *encodes* — you are creating an MP3.
//!   * **MP3 trim** (lossless, frame-aligned, never re-encoded) is a different
//!     operation handled by the trim writers.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use mp3lame_encoder::{Bitrate, Builder, DualPcm, FlushNoGap, MonoPcm, Quality};

use crate::editing::Selection;
use crate::playback::Decoded;

/// REAL progress, not a fake animation: a 0.0–1.0 fraction updated by whichever
/// export function is doing the actual work (frames encoded, bytes written),
/// shared with the main thread so the UI can show a genuine determinate bar.
/// Fixed-point over an `AtomicU64` (0..=1_000_000) so it's lock-free and cheap
/// to poll every tick.
#[derive(Clone)]
pub struct Progress {
    cell: Arc<AtomicU64>,
    /// The slice of the shared bar this handle drives: `set(f)` stores
    /// `lo + span × f`. A fresh handle owns the whole bar (`0.0`, `1.0`); see
    /// [`Progress::slice`].
    lo: f64,
    span: f64,
}

impl Progress {
    pub fn new() -> Self {
        Self {
            cell: Arc::new(AtomicU64::new(0)),
            lo: 0.0,
            span: 1.0,
        }
    }

    /// A handle onto the SAME bar that maps its own 0.0–1.0 into `[lo, hi]` of
    /// this one. Lets a multi-stage job hand each stage (tempo render, then
    /// encode) a plain `Progress` while the user sees one continuous, real bar.
    pub fn slice(&self, lo: f64, hi: f64) -> Self {
        let (lo, hi) = (lo.clamp(0.0, 1.0), hi.clamp(0.0, 1.0));
        Self {
            cell: Arc::clone(&self.cell),
            lo: self.lo + self.span * lo,
            span: self.span * (hi - lo).max(0.0),
        }
    }

    /// Report real progress as a 0.0–1.0 fraction (clamped).
    pub fn set(&self, frac: f64) {
        let frac = self.lo + self.span * frac.clamp(0.0, 1.0);
        self.cell.store((frac * 1_000_000.0) as u64, Ordering::Relaxed);
    }

    /// Current fraction of the whole bar, 0.0–1.0 — polled from the main thread.
    pub fn get(&self) -> f64 {
        self.cell.load(Ordering::Relaxed) as f64 / 1_000_000.0
    }
}

impl Default for Progress {
    fn default() -> Self {
        Self::new()
    }
}

/// Frames per LAME `encode()` call — chunked (rather than one call for the
/// whole selection) purely so `progress` reports REAL fraction-encoded, not a
/// single 0%→100% jump. ~0.19s of audio at 44.1kHz; small enough for smooth
/// progress on a multi-minute export, large enough not to burn cycles on
/// per-chunk overhead for a short one.
const MP3_CHUNK_FRAMES: usize = 8192;

/// Encode a selection of the decoded source to a CBR MP3 at `bitrate_kbps`.
pub fn encode_mp3(
    decoded: &Decoded,
    sel: Selection,
    bitrate_kbps: u16,
    out_path: &Path,
    progress: &Progress,
) -> Result<(), String> {
    if sel.is_empty() {
        return Err("empty selection".into());
    }
    let in_f = sel.in_frame as usize;
    let out_f = sel.out_frame as usize;
    let n = out_f - in_f;
    let channels: u8 = if decoded.channels >= 2 { 2 } else { 1 };

    let mut builder = Builder::new().ok_or("LAME: builder allocation failed")?;
    builder
        .set_num_channels(channels)
        .map_err(|e| format!("LAME channels: {e:?}"))?;
    builder
        .set_sample_rate(decoded.sample_rate)
        .map_err(|e| format!("LAME sample rate: {e:?}"))?;
    builder
        .set_brate(map_bitrate(bitrate_kbps))
        .map_err(|e| format!("LAME bitrate: {e:?}"))?;
    builder
        .set_quality(Quality::Best)
        .map_err(|e| format!("LAME quality: {e:?}"))?;
    let mut encoder = builder.build().map_err(|e| format!("LAME build: {e:?}"))?;

    let mut mp3 = Vec::<u8>::with_capacity(mp3lame_encoder::max_required_buffer_size(n) + 7200);

    // Feed the encoder MP3_CHUNK_FRAMES at a time (LAME is a streaming encoder —
    // sequential encode() calls with contiguous PCM is exactly how it's meant to
    // be driven) and report real frames-encoded/total after each chunk.
    let mut done = 0usize;
    while done < n {
        let chunk_len = MP3_CHUNK_FRAMES.min(n - done);
        let lo = in_f + done;
        let hi = lo + chunk_len;
        mp3.reserve(mp3lame_encoder::max_required_buffer_size(chunk_len));
        let written = if channels == 2 {
            let left = &decoded.planar[0][lo..hi];
            let right = &decoded.planar[1][lo..hi];
            encoder.encode(DualPcm { left, right }, mp3.spare_capacity_mut())
        } else {
            let mono = &decoded.planar[0][lo..hi];
            encoder.encode(MonoPcm(mono), mp3.spare_capacity_mut())
        }
        .map_err(|e| format!("LAME encode: {e:?}"))?;
        // SAFETY: the encoder wrote `written` initialized bytes into the spare capacity.
        unsafe { mp3.set_len(mp3.len() + written) };
        done += chunk_len;
        // Reserve the last 3% for flush + the actual file write.
        progress.set(0.97 * done as f64 / n as f64);
    }

    mp3.reserve(7200); // headroom for the flush frame
    let flushed = encoder
        .flush::<FlushNoGap>(mp3.spare_capacity_mut())
        .map_err(|e| format!("LAME flush: {e:?}"))?;
    unsafe { mp3.set_len(mp3.len() + flushed) };
    progress.set(0.98);

    write_all_chunked(out_path, &mp3, progress, 0.98)?;
    progress.set(1.0);
    Ok(())
}

/// Write `data` to `path` in chunks, advancing `progress` from `start_frac` to
/// 1.0 as real bytes hit disk — used by every export function's final write so
/// the last stretch of the bar (not just the encode/copy loop before it)
/// reflects genuine work instead of jumping straight to 100%.
fn write_all_chunked(path: &Path, data: &[u8], progress: &Progress, start_frac: f64) -> Result<(), String> {
    const CHUNK: usize = 1 << 20; // 1 MiB
    let mut f = std::fs::File::create(path).map_err(|e| format!("write {}: {e}", path.display()))?;
    if data.is_empty() {
        return Ok(());
    }
    let mut written = 0usize;
    while written < data.len() {
        let end = (written + CHUNK).min(data.len());
        f.write_all(&data[written..end])
            .map_err(|e| format!("write {}: {e}", path.display()))?;
        written = end;
        let span = 1.0 - start_frac;
        progress.set(start_frac + span * written as f64 / data.len() as f64);
    }
    Ok(())
}

/// Encode a time selection of a source *file* to MP3, re-decoding the source.
///
/// The interactive `E` / `⌘E` export goes through here: the panel holds the
/// selection as fractions of the live decode, but `encode_mp3` needs the PCM
/// and a frame-accurate `Selection`. Re-decoding (rather than reaching into the
/// `Player`'s private buffer) keeps export self-contained and keeps playback
/// state owned by `playback.rs`. `in_s`/`out_s` are clamped to the source.
pub fn export_selection_mp3_from_file(
    input: &Path,
    in_s: f64,
    out_s: f64,
    bitrate_kbps: u16,
    output: &Path,
    progress: &Progress,
) -> Result<(), String> {
    let decoded = crate::playback::decode_file(input)?;
    let sel = Selection::from_seconds(&decoded, in_s, out_s);
    encode_mp3(&decoded, sel, bitrate_kbps, output, progress)
}

/// Same shape as `export_selection_mp3_from_file` — decodes `input` fresh
/// (rather than reading the live Player's cached PCM) so callers can run the
/// whole "Export as WAV" operation on a background thread with no dependency
/// on Player/AVFoundation state (which isn't `Send`).
pub fn export_selection_wav_from_file(
    input: &Path,
    in_s: f64,
    out_s: f64,
    output: &Path,
    progress: &Progress,
) -> Result<(), String> {
    let decoded = crate::playback::decode_file(input)?;
    let sel = Selection::from_seconds(&decoded, in_s, out_s);
    export_wav(&decoded, sel, output, progress)
}

/// AIFF counterpart to `export_selection_wav_from_file` — see its docs.
pub fn export_selection_aiff_from_file(
    input: &Path,
    in_s: f64,
    out_s: f64,
    output: &Path,
    progress: &Progress,
) -> Result<(), String> {
    let decoded = crate::playback::decode_file(input)?;
    let sel = Selection::from_seconds(&decoded, in_s, out_s);
    export_aiff(&decoded, sel, output, progress)
}

/// The four "Export as …" targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Mp3 { kbps: u16 },
    Wav,
    Aiff,
    Flac,
}

/// How much of the progress bar a tempo export gives the offline time-stretch
/// render; the encode + file write get the rest. Both halves report real work.
const TEMPO_RENDER_SHARE: f64 = 0.5;

/// The single entry point for "Export as …" / `E`: write `[in_s, out_s]` of
/// `input` as `format`, at playback speed `rate`.
///
/// At 1× this is exactly the per-format function it always was — same code,
/// byte-identical file. At any other rate the selection is first time-stretched
/// (pitch preserved) through the same `AVAudioUnitTimePitch` playback uses, in
/// a private offline engine (see `tempo.rs`), and the encoder is fed that — so
/// the file carries the tempo you were hearing.
pub fn export_selection_from_file(
    input: &Path,
    in_s: f64,
    out_s: f64,
    rate: f32,
    format: ExportFormat,
    output: &Path,
    progress: &Progress,
) -> Result<(), String> {
    if !crate::tempo::is_changed(rate) {
        return match format {
            ExportFormat::Mp3 { kbps } => {
                export_selection_mp3_from_file(input, in_s, out_s, kbps, output, progress)
            }
            ExportFormat::Wav => export_selection_wav_from_file(input, in_s, out_s, output, progress),
            ExportFormat::Aiff => export_selection_aiff_from_file(input, in_s, out_s, output, progress),
            ExportFormat::Flac => trim_flac(input, in_s, out_s, output, progress),
        };
    }

    let decoded = crate::playback::decode_file(input)?;
    let sel = Selection::from_seconds(&decoded, in_s, out_s);
    let stretched =
        crate::tempo::render(&decoded, sel, rate, &progress.slice(0.0, TEMPO_RENDER_SHARE))?;
    drop(decoded); // the source PCM is no longer needed — free it before encoding
    let whole = Selection::whole(&stretched);
    let progress = progress.slice(TEMPO_RENDER_SHARE, 1.0);
    match format {
        ExportFormat::Mp3 { kbps } => encode_mp3(&stretched, whole, kbps, output, &progress),
        ExportFormat::Wav => export_wav(&stretched, whole, output, &progress),
        ExportFormat::Aiff => export_aiff(&stretched, whole, output, &progress),
        ExportFormat::Flac => encode_flac(&stretched, whole, output, &progress),
    }
}

// ───────────────────────── Tempo naming ──────────────────────────

/// Tempo tag for a FILENAME, or `None` at 1× (nothing to say): `160 BPM` when
/// the track's BPM was detected (detected × rate, rounded — the same number the
/// speed popover shows), else the bare ratio as `1.11x`.
pub fn tempo_file_tag(detected_bpm: Option<f32>, rate: f32) -> Option<String> {
    tempo_tag(detected_bpm, rate, "x")
}

/// Tempo tag for the export MENU — as [`tempo_file_tag`], but with a real
/// multiplication sign (`1.11×`), matching the speed popover's readout.
pub fn tempo_menu_tag(detected_bpm: Option<f32>, rate: f32) -> Option<String> {
    tempo_tag(detected_bpm, rate, "×")
}

fn tempo_tag(detected_bpm: Option<f32>, rate: f32, times: &str) -> Option<String> {
    if !crate::tempo::is_changed(rate) {
        return None;
    }
    Some(match detected_bpm {
        Some(bpm) if bpm > 0.0 => format!("{} BPM", (bpm * rate).round() as i32),
        _ => format!("{rate:.2}{times}"),
    })
}

/// Filename of edited copy number `n`: `Name [Edit 3].mp3`, or with a tempo tag
/// `Name [Edit 3] [160 BPM].mp3`.
pub fn edit_file_name(stem: &str, n: u32, tempo: Option<&str>, ext: &str) -> String {
    match tempo {
        Some(tag) => format!("{stem} [Edit {n}] [{tag}].{ext}"),
        None => format!("{stem} [Edit {n}].{ext}"),
    }
}

/// First free edited-copy path in `dir` (N = 1, 2, 3, …) — WaveBrake's
/// never-overwrite naming, written alongside the original.
///
/// Without a tempo tag this is the long-standing rule: the first
/// `Name [Edit N].ext` that doesn't exist. With one, N must be free in BOTH
/// spellings (`Name [Edit N].ext` and `Name [Edit N] [tag].ext`), so a tempo
/// export never reuses the number of an existing plain edit — the tempo copy
/// reads as its own edit, not as a variant of an unrelated one.
pub fn next_edit_path(dir: &Path, stem: &str, ext: &str, tempo: Option<&str>) -> PathBuf {
    for n in 1..10_000 {
        let cand = dir.join(edit_file_name(stem, n, tempo, ext));
        let taken = cand.exists()
            || (tempo.is_some() && dir.join(edit_file_name(stem, n, None, ext)).exists());
        if !taken {
            return cand;
        }
    }
    match tempo {
        Some(tag) => dir.join(format!("{stem} [Edit] [{tag}].{ext}")),
        None => dir.join(format!("{stem} [Edit].{ext}")),
    }
}

/// Map a kbps number to the nearest LAME CBR bitrate, defaulting to 192.
fn map_bitrate(kbps: u16) -> Bitrate {
    match kbps {
        0..=72 => Bitrate::Kbps64,
        73..=104 => Bitrate::Kbps96,
        105..=144 => Bitrate::Kbps128,
        145..=176 => Bitrate::Kbps160,
        177..=240 => Bitrate::Kbps192,
        241..=288 => Bitrate::Kbps256,
        _ => Bitrate::Kbps320,
    }
}

/// Truly-lossless WAV trim: byte-copy the sample range and rewrite the header.
/// The audio bytes are preserved exactly (bit depth, channel layout — whatever
/// the source used). Chunks before `data` are kept verbatim; trailing chunks
/// after `data` are dropped. In/out are in seconds, resolved against the file's
/// own sample rate. (AIFF gets the analogous treatment in a follow-up.)
pub fn lossless_trim_wav(
    input: &Path,
    in_s: f64,
    out_s: f64,
    output: &Path,
    progress: &Progress,
) -> Result<(), String> {
    let bytes = std::fs::read(input).map_err(|e| format!("read {}: {e}", input.display()))?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }

    // Walk the chunk list to find `fmt ` (for block align + rate) and `data`.
    let mut pos = 12usize;
    let mut block_align = 0u16;
    let mut sample_rate = 0u32;
    let mut data: Option<(usize, usize)> = None; // (content start, len)
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let sz = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let content = pos + 8;
        if id == b"fmt " && content + 16 <= bytes.len() {
            sample_rate = u32::from_le_bytes(bytes[content + 4..content + 8].try_into().unwrap());
            block_align = u16::from_le_bytes(bytes[content + 12..content + 14].try_into().unwrap());
        } else if id == b"data" {
            data = Some((content, sz.min(bytes.len() - content)));
        }
        // Chunks are word-aligned: an odd size carries a trailing pad byte.
        pos = content + sz + (sz & 1);
    }

    let (data_start, data_len) = data.ok_or("no data chunk")?;
    if block_align == 0 || sample_rate == 0 {
        return Err("missing or invalid fmt chunk".into());
    }
    let ba = block_align as usize;
    let total_frames = (data_len / ba) as u64;
    let to_frame = |s: f64| ((s.max(0.0) * sample_rate as f64) as u64).min(total_frames);
    let in_frame = to_frame(in_s.min(out_s)) as usize;
    let out_frame = to_frame(in_s.max(out_s)) as usize;

    let new_data_len = (out_frame - in_frame) * ba;
    let src_start = data_start + in_frame * ba;
    let src_end = data_start + out_frame * ba;

    // Everything up to (but not including) the data-length field — keeps the
    // `data` tag and all preceding chunks (fmt, fact, …) byte-for-byte.
    let header_prefix = &bytes[0..data_start - 4];
    let mut out = Vec::with_capacity(header_prefix.len() + 4 + new_data_len);
    out.extend_from_slice(header_prefix);
    out.extend_from_slice(&(new_data_len as u32).to_le_bytes());
    out.extend_from_slice(&bytes[src_start..src_end]);
    // Fix the top-level RIFF size now that the file length is known.
    let riff_size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&riff_size.to_le_bytes());

    progress.set(0.05); // read + byte-copy done (near-instant); the write is the real cost
    write_all_chunked(output, &out, progress, 0.05)?;
    progress.set(1.0);
    Ok(())
}

// ───────────────────────────── AIFF ──────────────────────────────

/// Decode an 80-bit IEEE 754 extended-precision float (big-endian) — the
/// encoding AIFF uses for `COMM.sampleRate`. Only the positive normalized range
/// that sample rates live in matters, but this covers the general case.
fn extended80_to_f64(b: &[u8]) -> f64 {
    let sign = if b[0] & 0x80 != 0 { -1.0 } else { 1.0 };
    let exponent = (((b[0] & 0x7f) as u32) << 8) | b[1] as u32; // 15 bits
    let mantissa = u64::from_be_bytes(b[2..10].try_into().unwrap());
    if exponent == 0 && mantissa == 0 {
        return 0.0;
    }
    // value = mantissa * 2^(exponent - 16383 - 63); the integer bit is explicit.
    sign * (mantissa as f64) * 2f64.powi(exponent as i32 - 16383 - 63)
}

/// Truly-lossless AIFF trim: byte-copy the SSND sample range and rewrite the
/// chunk sizes + `COMM.numSampleFrames`. AIFF is big-endian IFF. The sample
/// bytes are preserved exactly — same bit depth, channel layout, endianness.
/// Chunks before `SSND` are kept verbatim (with `COMM` patched); chunks after
/// `SSND` are dropped, mirroring the WAV trimmer. AIFF-C is handled when its
/// stored audio is uncompressed (PCM-equivalent compression types); a genuinely
/// compressed AIFF-C cannot be frame-aligned by byte copy and is rejected.
pub fn lossless_trim_aiff(
    input: &Path,
    in_s: f64,
    out_s: f64,
    output: &Path,
    progress: &Progress,
) -> Result<(), String> {
    let bytes = std::fs::read(input).map_err(|e| format!("read {}: {e}", input.display()))?;
    if bytes.len() < 12 || &bytes[0..4] != b"FORM" {
        return Err("not a FORM/AIFF file".into());
    }
    let form_type = &bytes[8..12];
    let is_aifc = match form_type {
        b"AIFF" => false,
        b"AIFC" => true,
        _ => return Err("FORM type is not AIFF or AIFC".into()),
    };

    // First pass: locate COMM and SSND and capture their fields.
    let mut comm_pos: Option<usize> = None;
    let mut num_channels = 0i16;
    let mut sample_size = 0i16;
    let mut sample_rate = 0f64;
    let mut ssnd_pos: Option<usize> = None;
    let mut ssnd_size = 0usize;

    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let sz = u32::from_be_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let content = pos + 8;
        if id == b"COMM" {
            if content + 18 > bytes.len() {
                return Err("truncated COMM chunk".into());
            }
            num_channels = i16::from_be_bytes(bytes[content..content + 2].try_into().unwrap());
            sample_size = i16::from_be_bytes(bytes[content + 6..content + 8].try_into().unwrap());
            sample_rate = extended80_to_f64(&bytes[content + 8..content + 18]);
            if is_aifc {
                // AIFF-C COMM carries a 4-byte compressionType after the rate.
                if content + 22 > bytes.len() {
                    return Err("truncated AIFF-C COMM chunk".into());
                }
                let comp = &bytes[content + 18..content + 22];
                // Whitelist of uncompressed (PCM-equivalent) types — byte-copy
                // frame alignment only holds for these.
                let uncompressed: &[&[u8; 4]] = &[
                    b"NONE", b"sowt", b"twos", b"raw ", b"in24", b"in32", b"fl32", b"fl64",
                    b"FL32", b"FL64", b"23ni", b"42ni",
                ];
                if !uncompressed.iter().any(|t| comp == &t[..]) {
                    return Err(format!(
                        "compressed AIFF-C ('{}') cannot be losslessly byte-trimmed; re-encode instead",
                        String::from_utf8_lossy(comp)
                    ));
                }
            }
            comm_pos = Some(pos);
        } else if id == b"SSND" {
            ssnd_pos = Some(pos);
            ssnd_size = sz.min(bytes.len() - content);
        }
        pos = content + sz + (sz & 1); // chunks are 2-byte aligned
    }

    let comm_pos = comm_pos.ok_or("no COMM chunk")?;
    let ssnd_pos = ssnd_pos.ok_or("no SSND chunk")?;
    if comm_pos > ssnd_pos {
        return Err("malformed AIFF: COMM must precede SSND".into());
    }
    if num_channels <= 0 || sample_size <= 0 || sample_rate <= 0.0 {
        return Err("invalid COMM fields".into());
    }
    let bytes_per_sample = (sample_size as usize).div_ceil(8);
    let ba = num_channels as usize * bytes_per_sample; // frame size in bytes
    if ba == 0 {
        return Err("zero block align".into());
    }

    // SSND content: offset(u32), blockSize(u32), then `offset` align bytes, then
    // the sample frames. We keep offset+blockSize+align verbatim and copy the
    // trimmed frame range after them.
    let ssnd_content = ssnd_pos + 8;
    if ssnd_size < 8 {
        return Err("truncated SSND chunk".into());
    }
    let ssnd_offset = u32::from_be_bytes(bytes[ssnd_content..ssnd_content + 4].try_into().unwrap())
        as usize;
    let pre = 8 + ssnd_offset; // offset + blockSize fields + alignment pad
    if pre > ssnd_size {
        return Err("SSND offset exceeds chunk".into());
    }
    let sound_start = ssnd_content + pre;
    let sound_len = ssnd_size - pre;
    let total_frames = (sound_len / ba) as u64;

    let to_frame = |s: f64| ((s.max(0.0) * sample_rate) as u64).min(total_frames);
    let in_frame = to_frame(in_s.min(out_s)) as usize;
    let out_frame = to_frame(in_s.max(out_s)) as usize;
    let new_frames = out_frame - in_frame;
    let src_start = sound_start + in_frame * ba;
    let src_end = sound_start + out_frame * ba;

    // Second pass: rebuild the file. FORM header first, then chunks in order up
    // to and including SSND (COMM patched, SSND rewritten); drop the rest.
    let mut out = Vec::with_capacity(12 + (comm_pos - 12) + 16 + pre + new_frames * ba);
    out.extend_from_slice(b"FORM");
    out.extend_from_slice(&0u32.to_be_bytes()); // FORM size — fixed up at the end
    out.extend_from_slice(form_type);

    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let sz = u32::from_be_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let content = pos + 8;
        if id == b"SSND" {
            let new_size = pre + new_frames * ba;
            out.extend_from_slice(b"SSND");
            out.extend_from_slice(&(new_size as u32).to_be_bytes());
            out.extend_from_slice(&bytes[content..content + pre]); // offset/blockSize/align
            out.extend_from_slice(&bytes[src_start..src_end]); // trimmed frames
            if new_size & 1 == 1 {
                out.push(0); // pad to even
            }
            break; // drop everything after SSND
        } else if id == b"COMM" {
            out.extend_from_slice(b"COMM");
            out.extend_from_slice(&(sz as u32).to_be_bytes());
            let mut comm = bytes[content..(content + sz).min(bytes.len())].to_vec();
            comm[2..6].copy_from_slice(&(new_frames as u32).to_be_bytes()); // numSampleFrames
            out.extend_from_slice(&comm);
            if sz & 1 == 1 {
                out.push(0);
            }
        } else {
            // Copy verbatim, including any trailing pad byte.
            let total = 8 + sz + (sz & 1);
            out.extend_from_slice(&bytes[pos..(pos + total).min(bytes.len())]);
        }
        pos = content + sz + (sz & 1);
    }

    let form_size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&form_size.to_be_bytes());
    progress.set(0.05);
    write_all_chunked(output, &out, progress, 0.05)?;
    progress.set(1.0);
    Ok(())
}

// ───────────────────────────── MP3 ───────────────────────────────

/// Parsed MPEG audio frame header geometry.
struct Mp3Frame {
    len: usize,       // total frame length in bytes (incl. 4-byte header)
    samples: usize,   // PCM samples this frame decodes to
    sample_rate: u32, // output sample rate
    side_info: usize, // bytes of side info after the header (Xing/Info sits past it)
}

/// Parse a 4-byte MPEG audio frame header. Returns `None` for anything that
/// isn't a valid MPEG-1/2/2.5 Layer I/II/III header with a usable bitrate.
fn parse_mp3_header(h: u32) -> Option<Mp3Frame> {
    if (h >> 21) & 0x7ff != 0x7ff {
        return None; // 11-bit frame sync
    }
    let version = (h >> 19) & 0x3; // 0=2.5, 1=reserved, 2=2, 3=1
    if version == 1 {
        return None;
    }
    let layer = (h >> 17) & 0x3; // 0=reserved, 1=III, 2=II, 3=I
    if layer == 0 {
        return None;
    }
    let bitrate_idx = ((h >> 12) & 0xf) as usize;
    if bitrate_idx == 0 || bitrate_idx == 15 {
        return None; // free/bad — unsupported for frame-accurate cuts
    }
    let sr_idx = ((h >> 10) & 0x3) as usize;
    if sr_idx == 3 {
        return None;
    }
    let padding = ((h >> 9) & 0x1) as usize;
    let channel_mode = (h >> 6) & 0x3; // 3 = mono
    let mpeg1 = version == 3;

    // Bitrate (kbps) by [table][index]. Tables: 0=MPEG1 LI, 1=MPEG1 LII,
    // 2=MPEG1 LIII, 3=MPEG2/2.5 LI, 4=MPEG2/2.5 LII&LIII.
    const BITRATE: [[u32; 16]; 5] = [
        [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448, 0],
        [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 0],
        [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0],
        [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256, 0],
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0],
    ];
    let br_table = match (layer, mpeg1) {
        (3, true) => 0, // Layer I, MPEG1
        (2, true) => 1, // Layer II, MPEG1
        (1, true) => 2, // Layer III, MPEG1
        (3, false) => 3,
        _ => 4, // Layer II/III, MPEG2/2.5
    };
    let bitrate = BITRATE[br_table][bitrate_idx] * 1000;

    const SR: [[u32; 3]; 4] = [
        [11025, 12000, 8000], // 2.5
        [0, 0, 0],            // reserved
        [22050, 24000, 16000], // 2
        [44100, 48000, 32000], // 1
    ];
    let sample_rate = SR[version as usize][sr_idx];

    let samples = match (layer, mpeg1) {
        (3, _) => 384,        // Layer I
        (2, _) => 1152,       // Layer II
        (1, true) => 1152,    // Layer III, MPEG1
        (1, false) => 576,    // Layer III, MPEG2/2.5
        _ => return None,
    };

    let len = if layer == 3 {
        ((12 * bitrate / sample_rate) as usize + padding) * 4 // Layer I: 4-byte slots
    } else {
        (samples / 8 * bitrate as usize / sample_rate as usize) + padding
    };
    if len <= 4 {
        return None;
    }

    let side_info = if mpeg1 {
        if channel_mode == 3 { 17 } else { 32 }
    } else if channel_mode == 3 { 9 } else { 17 };

    Some(Mp3Frame {
        len,
        samples,
        sample_rate,
        side_info,
    })
}

/// Read a 4-byte ID3v2 syncsafe integer (7 bits per byte).
fn syncsafe(b: &[u8]) -> usize {
    ((b[0] as usize & 0x7f) << 21)
        | ((b[1] as usize & 0x7f) << 14)
        | ((b[2] as usize & 0x7f) << 7)
        | (b[3] as usize & 0x7f)
}

/// Lossless, frame-aligned MP3 trim — copies whole MPEG frames covering
/// `[in_s, out_s]`, never re-encoding (no generation loss). The leading
/// Xing/Info/VBRI header frame is **dropped**: after a cut its frame count and
/// seek TOC are stale and would make players mis-seek, and for the CBR streams
/// we copy the duration is derivable from the byte length. A leading ID3v2 tag
/// is preserved verbatim (lossless metadata); a trailing ID3v1 tag is dropped.
pub fn lossless_trim_mp3(
    input: &Path,
    in_s: f64,
    out_s: f64,
    output: &Path,
    progress: &Progress,
) -> Result<(), String> {
    let bytes = std::fs::read(input).map_err(|e| format!("read {}: {e}", input.display()))?;

    // Leading ID3v2 tag — preserve verbatim, but skip past it to find audio.
    let mut audio_start = 0usize;
    let mut id3v2_end = 0usize;
    if bytes.len() >= 10 && &bytes[0..3] == b"ID3" {
        let mut taglen = 10 + syncsafe(&bytes[6..10]);
        if bytes[5] & 0x10 != 0 {
            taglen += 10; // footer present
        }
        id3v2_end = taglen.min(bytes.len());
        audio_start = id3v2_end;
    }

    // Trailing ID3v1 tag — exclude from the frame scan (dropped from output).
    let mut audio_end = bytes.len();
    if audio_end >= 128 + audio_start && &bytes[audio_end - 128..audio_end - 125] == b"TAG" {
        audio_end -= 128;
    }

    // Find the first real frame sync (skip any padding after the tag).
    let mut first = None;
    let mut p = audio_start;
    while p + 4 <= audio_end {
        if bytes[p] == 0xff && (bytes[p + 1] & 0xe0) == 0xe0 {
            let h = u32::from_be_bytes(bytes[p..p + 4].try_into().unwrap());
            if parse_mp3_header(h).is_some() {
                first = Some(p);
                break;
            }
        }
        p += 1;
    }
    let first = first.ok_or("no MPEG audio frames found")?;

    // Walk frames: (offset, len, samples, is_vbr_header).
    let mut frames: Vec<(usize, usize, usize, bool)> = Vec::new();
    let mut sample_rate = 0u32;
    let mut pos = first;
    let mut is_first = true;
    while pos + 4 <= audio_end {
        let h = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap());
        let Some(frame) = parse_mp3_header(h) else {
            break;
        };
        if pos + frame.len > audio_end {
            break; // truncated trailing frame — drop it
        }
        sample_rate = frame.sample_rate;
        let is_header = is_first && {
            let xoff = pos + 4 + frame.side_info;
            let xing = xoff + 4 <= audio_end
                && (&bytes[xoff..xoff + 4] == b"Xing" || &bytes[xoff..xoff + 4] == b"Info");
            let voff = pos + 4 + 32;
            let vbri = voff + 4 <= audio_end && &bytes[voff..voff + 4] == b"VBRI";
            xing || vbri
        };
        frames.push((pos, frame.len, frame.samples, is_header));
        is_first = false;
        pos += frame.len;
    }
    if sample_rate == 0 {
        return Err("no decodable MPEG frames".into());
    }

    // Select whole frames whose sample span overlaps [in_s, out_s). The VBR
    // header frame contributes no audio and is skipped from the timeline.
    let in_sample = (in_s.min(out_s).max(0.0) * sample_rate as f64) as i64;
    let out_sample = (in_s.max(out_s).max(0.0) * sample_rate as f64) as i64;
    let mut cum = 0i64;
    let mut selected: Vec<usize> = Vec::new();
    for (i, &(_, _, samples, is_header)) in frames.iter().enumerate() {
        if is_header {
            continue;
        }
        let start = cum;
        let end = cum + samples as i64;
        if end > in_sample && start < out_sample {
            selected.push(i);
        }
        cum = end;
    }
    if selected.is_empty() {
        return Err("selection covers no frames".into());
    }

    // Output: preserved ID3v2 (if any) followed by the selected whole frames.
    let mut out = Vec::new();
    if id3v2_end > 0 {
        out.extend_from_slice(&bytes[0..id3v2_end]);
    }
    let total_selected = selected.len().max(1);
    for (n, &i) in selected.iter().enumerate() {
        let (off, len, _, _) = frames[i];
        out.extend_from_slice(&bytes[off..off + len]);
        // Real per-frame progress (up to 90% — the write gets the rest).
        progress.set(0.9 * (n + 1) as f64 / total_selected as f64);
    }
    write_all_chunked(output, &out, progress, 0.9)?;
    progress.set(1.0);
    Ok(())
}

/// Write a selection as a 16-bit PCM WAV. Simple and correct; not the
/// byte-copy-lossless trimmer (that preserves the original encoding).
pub fn export_wav(
    decoded: &Decoded,
    sel: Selection,
    out_path: &Path,
    progress: &Progress,
) -> Result<(), String> {
    if sel.is_empty() {
        return Err("empty selection".into());
    }
    let channels = decoded.channels.max(1);
    let rate = decoded.sample_rate;
    let n = sel.frames() as usize;
    let in_f = sel.in_frame as usize;

    let bits: u16 = 16;
    let block_align = channels as u16 * (bits / 8);
    let byte_rate = rate * block_align as u32;
    let data_len = (n * channels * 2) as u32;

    let mut buf = Vec::with_capacity(44 + data_len as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_len).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    buf.extend_from_slice(&1u16.to_le_bytes()); // audio format = PCM
    buf.extend_from_slice(&(channels as u16).to_le_bytes());
    buf.extend_from_slice(&rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());

    // Real per-frame progress up to 80% (the write covers the rest) —
    // reported every 8192 frames so it isn't a hot atomic-store-per-sample.
    let n_nonzero = n.max(1);
    for i in 0..n {
        for ch in 0..channels {
            let s = decoded.planar[ch][in_f + i];
            let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
            buf.extend_from_slice(&v.to_le_bytes());
        }
        if i % 8192 == 0 || i + 1 == n {
            progress.set(0.8 * (i + 1) as f64 / n_nonzero as f64);
        }
    }

    write_all_chunked(out_path, &buf, progress, 0.8)?;
    progress.set(1.0);
    Ok(())
}

// ───────────────────────────── AIFF ──────────────────────────────

/// Write the selection as a 16-bit PCM AIFF (big-endian) — a generic encoder
/// from the decoded buffer, so it works for any source format (unlike
/// `lossless_trim_aiff`, which byte-copies an AIFF source). Used by the Export
/// menu's "Export as AIFF".
pub fn export_aiff(
    decoded: &Decoded,
    sel: Selection,
    out_path: &Path,
    progress: &Progress,
) -> Result<(), String> {
    if sel.is_empty() {
        return Err("empty selection".into());
    }
    let channels = decoded.channels.max(1);
    let rate = decoded.sample_rate;
    let n = sel.frames() as usize;
    let in_f = sel.in_frame as usize;

    let bits: u16 = 16;
    let data_len = n * channels * 2; // sample bytes (always even)
    let ssnd_len = 8 + data_len; // offset(4) + blockSize(4) + samples
    let comm_len = 18usize; // channels(2)+frames(4)+bits(2)+rate(10)
    let form_len = 4 + (8 + comm_len) + (8 + ssnd_len); // "AIFF" + COMM + SSND

    let mut buf = Vec::with_capacity(8 + form_len);
    buf.extend_from_slice(b"FORM");
    buf.extend_from_slice(&(form_len as u32).to_be_bytes());
    buf.extend_from_slice(b"AIFF");
    // COMM chunk (AIFF is big-endian throughout).
    buf.extend_from_slice(b"COMM");
    buf.extend_from_slice(&(comm_len as u32).to_be_bytes());
    buf.extend_from_slice(&(channels as u16).to_be_bytes());
    buf.extend_from_slice(&(n as u32).to_be_bytes());
    buf.extend_from_slice(&bits.to_be_bytes());
    buf.extend_from_slice(&sample_rate_to_extended(rate));
    // SSND chunk.
    buf.extend_from_slice(b"SSND");
    buf.extend_from_slice(&(ssnd_len as u32).to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes()); // offset
    buf.extend_from_slice(&0u32.to_be_bytes()); // blockSize
    let n_nonzero = n.max(1);
    for i in 0..n {
        for ch in 0..channels {
            let s = decoded.planar[ch][in_f + i];
            let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
            buf.extend_from_slice(&v.to_be_bytes());
        }
        if i % 8192 == 0 || i + 1 == n {
            progress.set(0.8 * (i + 1) as f64 / n_nonzero as f64);
        }
    }

    write_all_chunked(out_path, &buf, progress, 0.8)?;
    progress.set(1.0);
    Ok(())
}

/// Encode an integer sample rate as the 80-bit IEEE-754 extended float the AIFF
/// COMM chunk requires (sign 0, biased exponent, 64-bit mantissa with an explicit
/// integer bit). Exact for all standard rates.
fn sample_rate_to_extended(rate: u32) -> [u8; 10] {
    let mut out = [0u8; 10];
    if rate == 0 {
        return out;
    }
    let bits = 32 - rate.leading_zeros(); // significant bits == exponent
    let mantissa = (rate as u64) << (64 - bits); // top bit is the integer bit
    let biased = (bits as u16) - 1 + 16383; // exponent bias, sign = 0
    out[0] = (biased >> 8) as u8;
    out[1] = biased as u8;
    out[2..10].copy_from_slice(&mantissa.to_be_bytes());
    out
}

// ───────────────────────────── FLAC ──────────────────────────────

/// Lossless FLAC trim. Symphonia is decode-only, so unlike WAV/AIFF/MP3 this
/// cannot byte-copy: it decodes the source to PCM and re-encodes the selected
/// range with the pure-Rust `flacenc`. No generation loss (the FLAC codec is
/// lossless), but the bytes are not identical to the original. Samples are
/// re-quantized to the source word size — for ≤24-bit sources every integer is
/// exactly representable in the intermediate f32, so the round-trip is bit-exact.
pub fn trim_flac(
    input: &Path,
    in_s: f64,
    out_s: f64,
    output: &Path,
    progress: &Progress,
) -> Result<(), String> {
    let decoded = crate::playback::decode_file(input)?;
    let sel = Selection::from_seconds(&decoded, in_s, out_s);
    encode_flac(&decoded, sel, output, progress)
}

/// Encode a selection of already-decoded PCM as FLAC — the body of
/// [`trim_flac`], split out so a tempo-rendered buffer can go through the very
/// same encoder.
pub fn encode_flac(
    decoded: &Decoded,
    sel: Selection,
    output: &Path,
    progress: &Progress,
) -> Result<(), String> {
    use flacenc::bitsink::ByteSink;
    use flacenc::component::BitRepr;
    use flacenc::error::Verify;
    use flacenc::source::MemSource;

    if sel.is_empty() {
        return Err("empty selection".into());
    }
    let in_f = sel.in_frame as usize;
    let out_f = sel.out_frame as usize;
    let channels = decoded.channels.max(1);
    // FLAC carries an integer word size; mirror the source (default 16, capped
    // at 24 — beyond that an f32 intermediate can't represent every integer).
    let bits = decoded.bits_per_sample.unwrap_or(16).clamp(8, 24);
    let scale = (1i64 << (bits - 1)) as f32;
    let max = (1i64 << (bits - 1)) - 1;
    let min = -(1i64 << (bits - 1));

    // Interleave the selected range as i32 at the target bit depth — real,
    // measurable work, reported up to 40% (flacenc's own encode call below is
    // opaque — no chunked/callback API — so it gets a coarse 40%→90% span; the
    // final write covers 90%→100%).
    let total = (out_f - in_f).max(1);
    let mut interleaved = Vec::with_capacity((out_f - in_f) * channels);
    for i in in_f..out_f {
        for ch in 0..channels {
            let s = decoded.planar[ch][i];
            let v = (s * scale).round() as i64;
            interleaved.push(v.clamp(min, max) as i32);
        }
        if (i - in_f) % 8192 == 0 || i + 1 == out_f {
            progress.set(0.4 * (i - in_f + 1) as f64 / total as f64);
        }
    }

    let config = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|(_, e)| format!("FLAC config: {e}"))?;
    let source = MemSource::from_samples(
        &interleaved,
        channels,
        bits as usize,
        decoded.sample_rate as usize,
    );
    let stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size)
        .map_err(|e| format!("FLAC encode: {e}"))?;
    progress.set(0.9); // the encode call itself has no chunked/callback API to report through
    let mut sink = ByteSink::new();
    stream
        .write(&mut sink)
        .map_err(|e| format!("FLAC serialize: {e}"))?;
    let mut data = sink.into_inner();

    // flacenc records the true smallest (last, partial) block in STREAMINFO's
    // `min_blocksize`, leaving min < max. Some strict fixed-blocksize readers —
    // ours, Symphonia, among them — then expect variable-blocksize frame
    // numbering and reject the stream. libFLAC's own convention for a
    // fixed-blocksize stream is min == max == block size, so normalize to that:
    // copy max_blocksize over min_blocksize. (STREAMINFO is the first metadata
    // block, immediately after the "fLaC" marker.)
    if data.len() >= 12 && &data[0..4] == b"fLaC" && data[4] & 0x7f == 0 {
        let (min, max) = data.split_at_mut(10);
        min[8..10].copy_from_slice(&max[0..2]);
    }

    write_all_chunked(output, &data, progress, 0.9)?;
    progress.set(1.0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::{decode_file, Decoded};

    /// A synthetic stereo source written as a real WAV for round-trip tests.
    fn fixture_wav(path: &Path, frames: usize, rate: u32) {
        let planar = vec![
            (0..frames).map(|i| (i as f32 * 0.02).sin() * 0.5).collect(),
            (0..frames).map(|i| (i as f32 * 0.03).sin() * 0.5).collect(),
        ];
        let decoded = Decoded {
            sample_rate: rate,
            channels: 2,
            planar,
            bits_per_sample: Some(16),
        };
        export_wav(&decoded, Selection::whole(&decoded), path, &Progress::new()).unwrap();
    }

    /// Exporting a sub-range of a source file to MP3 must yield a real, decodable
    /// MP3 (the `--decode-check` contract) whose duration matches the selection.
    #[test]
    fn selection_mp3_export_round_trips() {
        let dir = std::env::temp_dir().join(format!("skim-mp3-sel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("source.wav");
        // 2 seconds @ 48k.
        fixture_wav(&src, 96_000, 48_000);

        // Select the middle second [0.5, 1.5).
        let out = dir.join("source-trim.mp3");
        export_selection_mp3_from_file(&src, 0.5, 1.5, 256, &out, &Progress::new())
            .expect("export selection mp3");

        let re = decode_file(&out).expect("decode exported mp3");
        assert_eq!(re.channels, 2);
        assert_eq!(re.sample_rate, 48_000);
        // MP3 adds encoder/decoder delay; allow generous slack but confirm it is
        // ~1s of audio, not the whole 2s source.
        let secs = re.frame_count() as f64 / re.sample_rate as f64;
        assert!(
            (0.85..=1.25).contains(&secs),
            "exported selection was {secs:.3}s, expected ~1.0s"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fresh, empty scratch directory unique to one test.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("skim-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const ALL_FORMATS: [(ExportFormat, &str); 4] = [
        (ExportFormat::Mp3 { kbps: 320 }, "mp3"),
        (ExportFormat::Wav, "wav"),
        (ExportFormat::Aiff, "aiff"),
        (ExportFormat::Flac, "flac"),
    ];

    /// At 1× the tempo-aware entry point must be today's export, bit for bit —
    /// in every format, and for rates inside the "unchanged" tolerance too.
    #[test]
    fn rate_one_export_is_byte_identical_to_plain_path() {
        let dir = scratch("rate1");
        let src = dir.join("source.wav");
        fixture_wav(&src, 96_000, 48_000);
        let (in_s, out_s) = (0.25, 1.75);

        for (format, ext) in ALL_FORMATS {
            let plain = dir.join(format!("plain.{ext}"));
            let p = Progress::new();
            match format {
                ExportFormat::Mp3 { kbps } => {
                    export_selection_mp3_from_file(&src, in_s, out_s, kbps, &plain, &p)
                }
                ExportFormat::Wav => export_selection_wav_from_file(&src, in_s, out_s, &plain, &p),
                ExportFormat::Aiff => export_selection_aiff_from_file(&src, in_s, out_s, &plain, &p),
                ExportFormat::Flac => trim_flac(&src, in_s, out_s, &plain, &p),
            }
            .expect("plain export");
            let want = std::fs::read(&plain).unwrap();
            assert!(!want.is_empty());

            for rate in [1.0f32, 1.0005, 0.9995] {
                let via = dir.join(format!("via-{rate}.{ext}"));
                export_selection_from_file(&src, in_s, out_s, rate, format, &via, &Progress::new())
                    .expect("rate-1 export");
                assert!(
                    std::fs::read(&via).unwrap() == want,
                    "{ext} at rate {rate} differs from the plain export"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A tempo export is a real, decodable file in every format, whose duration
    /// is the selection's divided by the rate — and the bar ends at 100%.
    #[test]
    fn tempo_export_changes_duration_in_every_format() {
        let dir = scratch("tempo");
        let src = dir.join("source.wav");
        fixture_wav(&src, 3 * 48_000, 48_000); // 3 s
        let (in_s, out_s) = (0.5, 2.5); // a 2 s selection

        for rate in [1.25f32, 0.8] {
            let expect_s = 2.0 / rate as f64;
            for (format, ext) in ALL_FORMATS {
                let out = dir.join(format!("tempo-{rate}.{ext}"));
                let progress = Progress::new();
                export_selection_from_file(&src, in_s, out_s, rate, format, &out, &progress)
                    .expect("tempo export");
                assert!((progress.get() - 1.0).abs() < 1e-6);

                let re = decode_file(&out).expect("decode tempo export");
                assert_eq!(re.channels, 2);
                assert_eq!(re.sample_rate, 48_000);
                let secs = re.frame_count() as f64 / re.sample_rate as f64;
                // MP3 pads with encoder/decoder delay; the PCM formats are exact.
                let slack = if ext == "mp3" { 0.15 } else { 0.001 };
                assert!(
                    (secs - expect_s).abs() <= slack,
                    "{ext} at {rate}×: {secs:.4}s, expected {expect_s:.4}s"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A sliced handle drives only its share of the one shared bar.
    #[test]
    fn progress_slices_share_one_bar() {
        let bar = Progress::new();
        let render = bar.slice(0.0, 0.5);
        let encode = bar.slice(0.5, 1.0);
        render.set(0.5);
        assert!((bar.get() - 0.25).abs() < 1e-6);
        render.set(1.0);
        assert!((bar.get() - 0.5).abs() < 1e-6);
        encode.set(0.0);
        assert!((bar.get() - 0.5).abs() < 1e-6);
        encode.set(0.5);
        assert!((bar.get() - 0.75).abs() < 1e-6);
        // Slices nest: the last half of the encode half is 75%–100%.
        encode.slice(0.5, 1.0).set(0.5);
        assert!((bar.get() - 0.875).abs() < 1e-6);
        encode.set(2.0); // clamped
        assert!((bar.get() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn tempo_tags_use_bpm_when_detected_else_ratio() {
        let rate = 160.0 / 144.0; // typing 160 into the BPM field of a 144 track
        assert_eq!(tempo_file_tag(Some(144.0), rate).as_deref(), Some("160 BPM"));
        assert_eq!(tempo_file_tag(None, rate).as_deref(), Some("1.11x"));
        assert_eq!(tempo_menu_tag(Some(144.0), rate).as_deref(), Some("160 BPM"));
        assert_eq!(tempo_menu_tag(None, rate).as_deref(), Some("1.11×"));
        assert_eq!(tempo_file_tag(Some(120.0), 0.5).as_deref(), Some("60 BPM"));
        assert_eq!(tempo_file_tag(None, 0.5).as_deref(), Some("0.50x"));
        assert_eq!(tempo_file_tag(None, 2.0).as_deref(), Some("2.00x"));
        // 1× (within tolerance) carries no tag at all.
        assert_eq!(tempo_file_tag(Some(144.0), 1.0), None);
        assert_eq!(tempo_file_tag(None, 1.0005), None);
        assert_eq!(tempo_menu_tag(Some(144.0), 1.0), None);
    }

    #[test]
    fn edit_file_names_carry_the_tempo_suffix() {
        assert_eq!(edit_file_name("Song", 1, None, "mp3"), "Song [Edit 1].mp3");
        assert_eq!(
            edit_file_name("Song", 2, Some("160 BPM"), "mp3"),
            "Song [Edit 2] [160 BPM].mp3"
        );
        assert_eq!(
            edit_file_name("My Track", 7, Some("1.11x"), "flac"),
            "My Track [Edit 7] [1.11x].flac"
        );
    }

    /// Numbering never lands on an existing file, with or without a tempo tag.
    #[test]
    fn next_edit_path_never_overwrites() {
        let dir = scratch("naming");
        let touch = |name: &str| std::fs::write(dir.join(name), b"x").unwrap();
        let name = |p: PathBuf| p.file_name().unwrap().to_str().unwrap().to_string();

        // Empty directory → Edit 1 either way.
        assert_eq!(name(next_edit_path(&dir, "Song", "mp3", None)), "Song [Edit 1].mp3");
        assert_eq!(
            name(next_edit_path(&dir, "Song", "mp3", Some("160 BPM"))),
            "Song [Edit 1] [160 BPM].mp3"
        );

        // A plain Edit 1 pushes both the next plain and the next tempo copy to 2.
        touch("Song [Edit 1].mp3");
        assert_eq!(name(next_edit_path(&dir, "Song", "mp3", None)), "Song [Edit 2].mp3");
        assert_eq!(
            name(next_edit_path(&dir, "Song", "mp3", Some("160 BPM"))),
            "Song [Edit 2] [160 BPM].mp3"
        );

        // An existing tempo copy is never overwritten by the same tempo again.
        touch("Song [Edit 2] [160 BPM].mp3");
        assert_eq!(
            name(next_edit_path(&dir, "Song", "mp3", Some("160 BPM"))),
            "Song [Edit 3] [160 BPM].mp3"
        );
        // Other extensions are numbered independently, as before.
        assert_eq!(name(next_edit_path(&dir, "Song", "wav", None)), "Song [Edit 1].wav");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
