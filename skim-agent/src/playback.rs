//! Playback — Symphonia decodes to PCM, AVAudioEngine plays it.
//!
//! The locked stack splits responsibility: Symphonia is **decode only** (pure
//! Rust, no encoder), and AVAudioEngine via objc2 does the low-latency output.
//! We decode the whole file to deinterleaved f32, hand it to an
//! `AVAudioPCMBuffer`, and schedule it on an `AVAudioPlayerNode`.
//!
//! Seeking reschedules a fresh buffer from a frame offset, so the playhead is
//! plain Rust state — easy to persist per file (the "persistent playhead").
//!
//! Decoding runs on a background thread for instant, Preview-fast open: `open`
//! spawns the (pure, `Send`) `decode_file` off-thread and returns immediately;
//! `poll_decode` (driven by the panel's main-thread timer) finalizes the engine
//! wiring and starts playback the moment the PCM is ready. Only `decode_file`
//! ever leaves the main thread — every AVFoundation object stays on it.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;

use objc2::rc::Retained;
use objc2::AnyThread;
use objc2_avf_audio::{
    AVAudioEngine, AVAudioFormat, AVAudioPCMBuffer, AVAudioPlayerNode, AVAudioUnitTimePitch,
};

use crate::analysis::{self, TrackInfo};
use crate::editing::Selection;

/// The audio graph, shared between the delegate (which loads files) and the
/// views (panel transport + waveform). Single-threaded — everything that
/// touches it runs on the main thread.
pub type SharedPlayer = Rc<RefCell<Option<Player>>>;

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

// ──────────────────────────── Decode ─────────────────────────────

/// Fully-decoded audio: deinterleaved f32, one `Vec` per channel.
pub struct Decoded {
    pub sample_rate: u32,
    pub channels: usize,
    pub planar: Vec<Vec<f32>>,
    /// Source bit depth, when the codec reports one (e.g. 16/24 for FLAC/PCM).
    /// `None` for codecs without an integer bit depth (most lossy formats).
    /// Used by the FLAC re-encoder to match the original word size.
    pub bits_per_sample: Option<u32>,
}

impl Decoded {
    /// Total frames available (shortest channel — defensive against ragged decode).
    pub fn frame_count(&self) -> u64 {
        self.planar.iter().map(|c| c.len()).min().unwrap_or(0) as u64
    }
}

/// Decode an audio file to PCM using Symphonia.
pub fn decode_file(path: &Path) -> Result<Decoded, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("open: {e}"))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| format!("probe: {e}"))?;
    let mut format = probed.format;

    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or("no decodable audio track")?;
    let track_id = track.id;

    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("decoder: {e}"))?;

    let mut sample_rate = track.codec_params.sample_rate.unwrap_or(44_100);
    let bits_per_sample = track.codec_params.bits_per_sample;
    let mut channels = track.codec_params.channels.map(|c| c.count()).unwrap_or(2);
    let mut planar: Vec<Vec<f32>> = vec![Vec::new(); channels];
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            // Clean end-of-stream.
            Err(SymphoniaError::IoError(ref e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break
            }
            Err(SymphoniaError::ResetRequired) => break,
            Err(e) => return Err(format!("packet: {e}")),
        };
        if packet.track_id() != track_id {
            continue;
        }

        match decoder.decode(&packet) {
            Ok(audio_buf) => {
                let spec = *audio_buf.spec();
                sample_rate = spec.rate;
                let ch = spec.channels.count();
                if planar.len() != ch {
                    planar = vec![Vec::new(); ch];
                    channels = ch;
                    sample_buf = None;
                }
                let sb = sample_buf
                    .get_or_insert_with(|| SampleBuffer::<f32>::new(audio_buf.capacity() as u64, spec));
                sb.copy_interleaved_ref(audio_buf);
                for frame in sb.samples().chunks(ch) {
                    for (c, &s) in frame.iter().enumerate() {
                        planar[c].push(s);
                    }
                }
            }
            // A bad packet is recoverable — skip it.
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(e) => return Err(format!("decode: {e}")),
        }
    }

    if planar.iter().all(|c| c.is_empty()) {
        return Err("decoded zero audio".into());
    }
    Ok(Decoded {
        sample_rate,
        channels,
        planar,
        bits_per_sample,
    })
}

// ──────────────────────────── Player ─────────────────────────────

/// A decode running on a background thread. `decode_file` is pure and its
/// `Decoded` result is `Send`, so it's the one piece of load work that leaves
/// the main thread; the finished `Result` is delivered back over the channel and
/// finalized (engine wiring + buffer) on the main thread by `poll_decode`.
struct PendingDecode {
    rx: mpsc::Receiver<Result<Decoded, String>>,
    /// File display name, carried so finalize can set it without re-deriving.
    name: String,
}

/// Owns the audio graph and the decoded source. Main-thread only.
pub struct Player {
    engine: Retained<AVAudioEngine>,
    node: Retained<AVAudioPlayerNode>,
    /// Pitch-preserving rate unit between the player and the mixer — drives the
    /// playback-speed menu (1×, 1.5×, 2×, …) without changing pitch.
    time_pitch: Retained<AVAudioUnitTimePitch>,
    /// Current playback rate (1.0 = normal), mirrored so the speed menu can tick
    /// the active item.
    rate: f32,
    decoded: Option<Decoded>,
    format: Option<Retained<AVAudioFormat>>,
    /// Display name of the loaded (or loading) file (for the HUD).
    name: Option<String>,
    /// Frame offset of the currently-scheduled segment (the seek anchor).
    seek_frame: u64,
    /// Whether a buffer is scheduled on the node. Distinguishes resume (just
    /// `play`) from a fresh start/seek (schedule, then `play`).
    scheduled: bool,
    /// In-flight background decode, if any. `Some` ⇒ the file is still loading;
    /// drives `is_loading()` and the HUD's "Loading…" state.
    pending: Option<PendingDecode>,
    /// In-flight background key/BPM analysis. Runs on the same thread as the
    /// decode but delivers separately (a beat after the audio is ready), so the
    /// FFT work never delays playback. `None` once consumed or when idle.
    analysis_pending: Option<mpsc::Receiver<TrackInfo>>,
    /// Detected key/BPM for the loaded file, once analysis finishes. `None`
    /// while still analyzing (or if analysis found nothing).
    track_info: Option<TrackInfo>,
    /// Last decode/finalize error, surfaced in the HUD until the next `open`.
    error: Option<String>,
    /// Playhead position (seconds) captured at `pause`. The node stops reporting
    /// a player time while paused, so without this `current_seconds` would fall
    /// back to the seek anchor and the playhead/fill would snap to 0:00. Cleared
    /// on `play`/`seek`.
    frozen_at: Option<f64>,
    /// Playback lower bound (frame) — the trim in-point. 0 when untrimmed.
    play_lo: u64,
    /// Playback upper bound (frame) — the trim out-point. `None` = end of file.
    /// With `play_lo`, constrains playback to the trim region.
    play_hi: Option<u64>,
    /// When `true`, resuming after a pause jumps back to [`resume_anchor`] (where
    /// this playback run began) instead of continuing from the pause point. Off
    /// by default (keep playing from where you paused). Toggled in Settings.
    restart_on_resume: bool,
    /// Frame where the current playback run started — the target a restart-on-
    /// resume jump returns to. Set when a fresh buffer is scheduled (play from
    /// stopped, or after a seek).
    resume_anchor: u64,
    /// Seconds to seek to once the pending decode finishes — used to resume a
    /// track at the position you left it. Applied (then cleared) in `poll_decode`.
    start_at: f64,
}

impl Player {
    pub fn new() -> Self {
        let engine = unsafe { AVAudioEngine::new() };
        let node = unsafe { AVAudioPlayerNode::new() };
        let time_pitch = unsafe { AVAudioUnitTimePitch::new() };
        // Normal speed = time-pitch BYPASSED (see `set_rate` for why).
        unsafe { time_pitch.setBypass(true) };
        unsafe { engine.attachNode(&node) };
        unsafe { engine.attachNode(&time_pitch) };
        Self {
            engine,
            node,
            time_pitch,
            rate: 1.0,
            decoded: None,
            format: None,
            name: None,
            seek_frame: 0,
            scheduled: false,
            pending: None,
            analysis_pending: None,
            track_info: None,
            error: None,
            frozen_at: None,
            start_at: 0.0,
            play_lo: 0,
            play_hi: None,
            restart_on_resume: false,
            resume_anchor: 0,
        }
    }

    /// Settings toggle: whether resuming after a pause restarts from where this
    /// playback run began (`true`) or continues from the pause point (`false`,
    /// the default).
    pub fn set_restart_on_resume(&mut self, on: bool) {
        self.restart_on_resume = on;
    }

    /// Current resume mode (true = restart from where playback began).
    pub fn restart_on_resume(&self) -> bool {
        self.restart_on_resume
    }

    /// Seek here (seconds) once the in-flight decode finishes — used to resume a
    /// track where it was left. No effect if the decode is already done.
    pub fn set_start_position(&mut self, secs: f64) {
        self.start_at = secs.max(0.0);
    }

    /// Constrain playback to `[lo, hi)` frames (the trim region). `play()` will
    /// start at `lo` when the playhead is outside the range, and playback stops
    /// at `hi` and re-arms from `lo`.
    pub fn set_play_range(&mut self, lo: u64, hi: u64) {
        let hi = Some(hi.max(lo + 1));
        if (self.play_lo, self.play_hi) != (lo, hi) {
            // A new trim region — drop any scheduled buffer (it covers the old
            // range) and re-arm from the new in-point, so the next play() starts
            // at the trim start instead of resuming the stale whole-file buffer.
            self.rearm_at(lo);
        }
        self.play_lo = lo;
        self.play_hi = hi;
    }

    /// Lift the trim constraint — play the whole file.
    pub fn clear_play_range(&mut self) {
        if self.play_hi.is_some() {
            self.rearm_at(0);
        }
        self.play_lo = 0;
        self.play_hi = None;
    }

    /// Drop the scheduled buffer and park the seek anchor at `frame` so the next
    /// `play()` re-schedules from there. Used when the play-range changes.
    fn rearm_at(&mut self, frame: u64) {
        if self.scheduled {
            unsafe { self.node.stop() };
            self.scheduled = false;
        }
        self.seek_frame = frame;
        self.frozen_at = None;
    }

    /// The nearest frame to `frame` where the mono-summed signal crosses zero.
    /// Trimming on a zero-crossing avoids the click/pop a mid-waveform cut makes.
    /// Searches a small ± window; returns `frame` unchanged if none is found.
    pub fn nearest_zero_crossing(&self, frame: u64) -> u64 {
        let Some(decoded) = &self.decoded else {
            return frame;
        };
        let total = decoded.frame_count();
        if total == 0 {
            return frame;
        }
        let frame = frame.min(total - 1);
        let mono = |f: usize| -> f32 { decoded.planar.iter().map(|ch| ch[f]).sum() };

        const WINDOW: u64 = 2048; // ± frames searched (~45 ms at 44.1 kHz)
        let lo = frame.saturating_sub(WINDOW);
        let hi = (frame + WINDOW).min(total - 1);
        let mut best = frame;
        let mut best_dist = u64::MAX;
        let mut prev = mono(lo as usize);
        for f in (lo + 1)..=hi {
            let cur = mono(f as usize);
            // A sign change between f-1 and f is a zero crossing at f.
            if (prev <= 0.0 && cur > 0.0) || (prev >= 0.0 && cur < 0.0) {
                let dist = frame.abs_diff(f);
                if dist < best_dist {
                    best_dist = dist;
                    best = f;
                }
            }
            prev = cur;
        }
        best
    }

    /// Begin loading `path` **without blocking**: spawn a background thread to
    /// decode it (the only work that leaves the main thread) and return at once,
    /// so the panel stays responsive while a multi-minute file decodes. The HUD
    /// shows "<file> — Loading…" until `poll_decode` finalizes and starts
    /// playback. A fresh `open` supersedes any in-flight decode.
    pub fn open(&mut self, path: &Path) {
        // Drop the current source so the HUD/waveform reflect the NEW file's
        // loading state (empty waveform + "Loading…") rather than the old one.
        unsafe { self.node.stop() }; // clears any scheduled buffer
        self.decoded = None;
        self.format = None;
        self.seek_frame = 0;
        self.scheduled = false;
        self.error = None;
        self.track_info = None;
        // Fresh file → no trim range and no pending resume until set.
        self.play_lo = 0;
        self.play_hi = None;
        self.start_at = 0.0;

        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string);
        self.name = name.clone();

        let (tx, rx) = mpsc::channel();
        let (info_tx, info_rx) = mpsc::channel();
        let path_buf = path.to_path_buf();
        std::thread::spawn(move || {
            // `decode_file` is pure; the `Result<Decoded, String>` is `Send`. If
            // `self` (and thus the receivers) is dropped first, these sends just
            // error out harmlessly and the thread exits.
            match decode_file(&path_buf) {
                Ok(decoded) => {
                    // Prepare the small decimated-mono analysis buffer FIRST
                    // (cheap, owns ~MBs not the full PCM), hand the full-rate
                    // `Decoded` to playback, THEN run the FFT-heavy key/BPM pass
                    // — so analysis never delays the audio starting.
                    let (mono, rate) =
                        analysis::downmix_decimate(&decoded.planar, decoded.sample_rate);
                    let _ = tx.send(Ok(decoded));
                    let _ = info_tx.send(analysis::analyze_mono(&mono, rate));
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
            }
        });
        self.pending = Some(PendingDecode {
            rx,
            name: name.unwrap_or_else(|| "audio".to_string()),
        });
        self.analysis_pending = Some(info_rx);
    }

    /// Non-blocking check for a finished background decode. Called from the
    /// panel's main-thread timer. When the `Decoded` arrives, finalize on the
    /// main thread (wire the engine + schedule a buffer) and begin playback —
    /// exactly the old synchronous finalize, just deferred. A no-op when no
    /// decode is pending or it hasn't finished yet.
    pub fn poll_decode(&mut self) {
        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        let result = match pending.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return, // still decoding
            Err(mpsc::TryRecvError::Disconnected) => {
                // The decode thread vanished without sending (shouldn't happen).
                self.pending = None;
                self.error = Some("decode thread terminated".into());
                eprintln!("[skim] decode thread terminated unexpectedly");
                return;
            }
        };
        let pending = self.pending.take().expect("pending decode present");
        match result {
            Ok(decoded) => {
                let dur = decoded.frame_count() as f64 / decoded.sample_rate.max(1) as f64;
                match self.finalize(decoded, Some(pending.name.clone())).and_then(|()| {
                    // Resume at the remembered position (set before the decode
                    // finished), then play from there.
                    if self.start_at > 0.05 {
                        let rate = self
                            .decoded
                            .as_ref()
                            .map(|d| d.sample_rate)
                            .unwrap_or(44_100) as f64;
                        self.seek_frame = (self.start_at * rate) as u64;
                    }
                    self.start_at = 0.0;
                    self.play()
                }) {
                    Ok(()) => eprintln!("[skim] playing {} ({dur:.1}s)", pending.name),
                    Err(e) => {
                        eprintln!("[skim] cannot play {}: {e}", pending.name);
                        self.error = Some(e);
                    }
                }
            }
            Err(e) => {
                eprintln!("[skim] cannot decode {}: {e}", pending.name);
                self.name = Some(pending.name);
                self.error = Some(e);
            }
        }
    }

    /// Non-blocking check for a finished background key/BPM analysis. Called
    /// from the panel's main-thread timer alongside [`poll_decode`](Self::poll_decode).
    /// When the [`TrackInfo`] arrives (a beat after the audio is ready), store it
    /// for the HUD. A no-op when no analysis is pending or it hasn't finished.
    pub fn poll_analysis(&mut self) {
        let Some(rx) = self.analysis_pending.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(info) => {
                self.track_info = Some(info);
                self.analysis_pending = None;
            }
            Err(mpsc::TryRecvError::Empty) => {} // still analyzing
            Err(mpsc::TryRecvError::Disconnected) => self.analysis_pending = None,
        }
    }

    /// Detected key/BPM for the loaded file, or `None` while analysis is still
    /// running (or if it found nothing). Read by the HUD on the timer.
    pub fn track_info(&self) -> Option<&TrackInfo> {
        self.track_info.as_ref()
    }

    /// Wire the engine for `decoded`'s format and adopt it as the current
    /// source. Shared finalize step for the background [`poll_decode`](Self::poll_decode)
    /// (and synchronous test setup). Main-thread only — every AVFoundation
    /// object here must be built on the main thread.
    fn finalize(&mut self, decoded: Decoded, name: Option<String>) -> Result<(), String> {
        let format = make_format(decoded.sample_rate, decoded.channels)?;

        // node → time-pitch (speed) → mixer, so the playback-speed menu can
        // rescale without altering pitch.
        let mixer = unsafe { self.engine.mainMixerNode() };
        unsafe {
            self.engine
                .connect_to_format(&self.node, &self.time_pitch, Some(&format));
            self.engine
                .connect_to_format(&self.time_pitch, &mixer, Some(&format));
        }

        self.name = name;
        self.decoded = Some(decoded);
        self.format = Some(format);
        self.seek_frame = 0;
        self.scheduled = false;
        Ok(())
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// True while a background decode is in flight (HUD shows "Loading…").
    pub fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    /// Last load error, if the most recent `open` failed to decode/wire.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Write the whole decoded buffer as a WAV into `dir`, returning the file
    /// path. The DAW drag-out needs a real on-disk file to hand to the drag
    /// pasteboard (`NSFilePromiseProvider` is a dead end — DAWs don't accept promises), and
    /// `decoded` is private, so this is the accessor the drag path goes through.
    /// The filename is derived from the loaded file's stem so a DAW shows a
    /// recognizable name after the drop.
    pub fn export_temp_wav(&self, dir: &Path) -> Result<PathBuf, String> {
        let decoded = self.decoded.as_ref().ok_or("nothing loaded")?;
        let stem = self
            .name
            .as_deref()
            .and_then(|n| Path::new(n).file_stem().and_then(|s| s.to_str()))
            .unwrap_or("skim-audio");
        let path = dir.join(format!("{stem}.wav"));
        // Drag-out writes synchronously before the drag session starts — no UI
        // progress to report to, so a throwaway Progress just satisfies the API.
        crate::export::export_wav(decoded, Selection::whole(decoded), &path, &crate::export::Progress::new())?;
        Ok(path)
    }

    /// Drag-out at a changed tempo: time-stretch `selection` (seconds; `None` =
    /// the whole file) by the current playback rate — pitch preserved, the same
    /// unit playback uses, rendered offline in a private engine so the live one
    /// is never touched — and write it as a WAV into `dir`. Named like
    /// [`export_temp_wav`](Self::export_temp_wav) plus the tempo tag, e.g.
    /// `loop [160 BPM].wav` / `loop-selection [160 BPM].wav`, so the DAW shows
    /// which tempo it was handed.
    pub fn export_temp_wav_at_tempo(
        &self,
        dir: &Path,
        selection: Option<(f64, f64)>,
        tempo_tag: &str,
    ) -> Result<PathBuf, String> {
        let decoded = self.decoded.as_ref().ok_or("nothing loaded")?;
        let stem = self
            .name
            .as_deref()
            .and_then(|n| Path::new(n).file_stem().and_then(|s| s.to_str()))
            .unwrap_or("skim-audio");
        let (sel, part) = match selection {
            Some((in_s, out_s)) => (Selection::from_seconds(decoded, in_s, out_s), "-selection"),
            None => (Selection::whole(decoded), ""),
        };
        // Synchronous, pre-drag-session work — no UI progress to report to.
        let progress = crate::export::Progress::new();
        let stretched = crate::tempo::render(decoded, sel, self.rate, &progress)?;
        let path = dir.join(format!("{stem}{part} [{tempo_tag}].wav"));
        crate::export::export_wav(&stretched, Selection::whole(&stretched), &path, &progress)?;
        Ok(path)
    }

    /// Set the playback speed (pitch-preserving). 1.0 = normal. Takes effect
    /// immediately, even mid-playback. Drives the `>>` speed menu.
    ///
    /// At 1× the time-pitch unit is explicitly **bypassed**, not left running at
    /// rate 1.0. Snapping a live AVAudioUnitTimePitch from a changed rate back to
    /// exactly 1.0 sometimes leaves its phase vocoder wedged: the output stays a
    /// smeared, robotic drone (~8 dB down) for the rest of playback, even though
    /// the rate reads 1.0. Reproduced with a real-time harness (Revert from 2×
    /// stuck in 5/10 runs); bypass-at-1× plus a reset when re-engaging gave 0/30.
    /// Leaving 1× resets the unit first so it never resumes from stale state.
    pub fn set_rate(&mut self, rate: f32) {
        let rate = rate.clamp(0.25, 4.0);
        let unity = (rate - 1.0).abs() < 0.0005;
        unsafe {
            if unity {
                self.time_pitch.setRate(1.0);
                self.time_pitch.setBypass(true);
            } else {
                if self.time_pitch.bypass() {
                    self.time_pitch.reset();
                    self.time_pitch.setBypass(false);
                }
                self.time_pitch.setRate(rate);
            }
        }
        self.rate = if unity { 1.0 } else { rate };
    }

    /// Current playback speed (1.0 = normal) — read by the speed menu to tick the
    /// active item.
    pub fn rate(&self) -> f32 {
        self.rate
    }

    /// Set the engine's master output volume (0.0–1.0). Safe to call any time;
    /// drives the chrome volume slider.
    pub fn set_volume(&self, v: f32) {
        unsafe {
            self.engine
                .mainMixerNode()
                .setOutputVolume(v.clamp(0.0, 1.0));
        }
    }


    /// Start or resume playback. If nothing is scheduled (fresh load or after a
    /// seek), schedule a buffer from the seek anchor first; otherwise this just
    /// resumes a paused node in place.
    pub fn play(&mut self) -> Result<(), String> {
        // Restart-on-resume: when the setting is on and we're resuming a paused
        // node OR re-playing after the clip reached the end (`frozen_at` is set in
        // both cases), jump back to where THIS run began — not the track start.
        if self.restart_on_resume && self.frozen_at.is_some() {
            if self.scheduled {
                unsafe { self.node.stop() };
                self.scheduled = false;
            }
            self.seek_frame = self.resume_anchor;
        }
        self.frozen_at = None; // resuming/starting — report the live clock again
        if !unsafe { self.engine.isRunning() } {
            unsafe { self.engine.prepare() };
            unsafe { self.engine.startAndReturnError() }
                .map_err(|e| format!("engine start: {e:?}"))?;
        }

        if !self.scheduled {
            let decoded = self.decoded.as_ref().ok_or("nothing loaded")?;
            let format = self.format.as_ref().ok_or("no format")?;
            let total = decoded.frame_count();
            // The trim out only decides the START point: if the playhead sits
            // outside the selection (before in, or at/past the out — e.g. spacebar
            // after a natural finish) → (re)start at the in-point.
            let out = self.play_hi.map(|h| h.min(total)).unwrap_or(total);
            if self.seek_frame < self.play_lo || self.seek_frame >= out {
                self.seek_frame = self.play_lo;
            }
            // Remember where this fresh run starts, for restart-on-resume.
            self.resume_anchor = self.seek_frame;
            // Always SCHEDULE to end-of-file, never to the out-point. The live
            // trim-out is enforced frame-by-frame by the panel tick (stop_at_trim),
            // so dragging the out-bracket OUTWARD mid-playback keeps playing to the
            // new end instead of draining at the old (scheduled) one.
            let buffer = make_buffer(format, decoded, self.seek_frame, total)?;
            unsafe {
                // No completion handler — the API takes a raw block pointer.
                self.node
                    .scheduleBuffer_completionHandler(&buffer, std::ptr::null_mut());
            }
            self.scheduled = true;
        }

        unsafe { self.node.play() };
        Ok(())
    }

    pub fn pause(&mut self) {
        // Freeze the playhead where it is, THEN halt — the node won't report a
        // player time while paused, so we report this frozen value (keeping the
        // playhead + the waveform's played-fill steady) until play/seek.
        self.frozen_at = Some(self.live_seconds());
        unsafe { self.node.pause() };
    }

    /// Fully stop playback and the engine — the audio goes silent. Used when the
    /// window closes: the hidden agent stays alive for the next open, but the
    /// sound must not keep going. The next `play()` reschedules from the top.
    pub fn stop(&mut self) {
        unsafe { self.node.stop() };
        if unsafe { self.engine.isRunning() } {
            unsafe { self.engine.stop() };
        }
        self.scheduled = false;
        self.seek_frame = 0;
    }

    pub fn is_playing(&self) -> bool {
        unsafe { self.node.isPlaying() }
    }

    /// Seek to `secs`, reschedule from there, and resume playing.
    pub fn seek_seconds(&mut self, secs: f64) -> Result<(), String> {
        let decoded = self.decoded.as_ref().ok_or("nothing loaded")?;
        let rate = decoded.sample_rate as f64;
        let total = decoded.frame_count();
        let mut frame = (secs.max(0.0) * rate) as u64;
        // Clamp an explicit seek INTO the play range [lo, out). Scrubbing the
        // playhead to the out-bracket must PARK there, not trip play()'s
        // "at/past the end → restart at the in-point" reset (which would snap the
        // playhead back to the front bracket).
        let out = self.play_hi.map(|h| h.min(total)).unwrap_or(total);
        if out > self.play_lo {
            frame = frame.clamp(self.play_lo, out - 1);
        }
        self.seek_frame = frame;
        unsafe { self.node.stop() }; // clears the scheduled buffer
        self.scheduled = false;
        self.play()
    }

    pub fn duration_seconds(&self) -> f64 {
        match &self.decoded {
            Some(d) => d.frame_count() as f64 / d.sample_rate as f64,
            None => 0.0,
        }
    }

    /// Current playhead in seconds = seek anchor + frames rendered since,
    /// clamped to the clip duration (the node's sample clock keeps ticking a
    /// hair past the buffer end, which would otherwise overshoot the HUD).
    pub fn current_seconds(&self) -> f64 {
        // While paused we report the frozen position; otherwise the live clock.
        self.frozen_at.unwrap_or_else(|| self.live_seconds())
    }

    /// The live playhead from the node's render clock = seek anchor + frames
    /// rendered since, clamped to the clip duration.
    fn live_seconds(&self) -> f64 {
        let Some(decoded) = &self.decoded else {
            return 0.0;
        };
        let rate = decoded.sample_rate as f64;
        let anchor = self.seek_frame as f64 / rate;

        let rendered = unsafe { self.node.lastRenderTime() }
            .and_then(|t| unsafe { self.node.playerTimeForNodeTime(&t) })
            .map(|pt| unsafe { pt.sampleTime() } as f64 / rate)
            .unwrap_or(0.0);

        (anchor + rendered.max(0.0)).min(self.duration_seconds())
    }

    /// Detect a buffer that has played out and arm a restart-from-the-top.
    /// `scheduleBuffer` has no completion callback, so without this `scheduled`
    /// would stay `true` after a natural finish and the next `play()` (Spacebar)
    /// would "resume" a drained buffer — producing no audio. Driven by the
    /// panel's main-thread timer.
    pub fn poll_playback_end(&mut self) {
        if !self.scheduled {
            return;
        }
        let Some(decoded) = &self.decoded else { return };
        let total = decoded.frame_count();
        if total == 0 {
            return;
        }
        // Only the NATURAL end (the buffer draining at EOF) is handled here; the
        // live trim out-point is enforced by the panel tick (stop_at_trim), so
        // this uses the full file length, not the (possibly stale) play_hi snapshot.
        let end = total;
        let rate = decoded.sample_rate as f64;
        let rendered = unsafe { self.node.lastRenderTime() }
            .and_then(|t| unsafe { self.node.playerTimeForNodeTime(&t) })
            .map(|pt| unsafe { pt.sampleTime() } as f64 / rate)
            .unwrap_or(0.0);
        let pos_frames = self.seek_frame + (rendered.max(0.0) * rate) as u64;
        if pos_frames >= end {
            unsafe { self.node.stop() };
            self.scheduled = false;
            // Leave the playhead parked AT the stop point (the closing trim bar
            // / clip end) instead of snapping back…
            self.frozen_at = Some(end as f64 / rate);
            // …but re-arm so the next `play()` restarts from the in-point.
            self.seek_frame = self.play_lo;
        }
    }

    /// Halt playback at the LIVE trim out-point and re-arm from `in_frame`. Used
    /// when the out-bracket is dragged inward DURING playback — the scheduled
    /// buffer still runs to its original end, so the panel watches the live
    /// position and calls this to stop at the new out, parking the playhead there.
    pub fn stop_at_trim(&mut self, in_frame: u64, out_s: f64) {
        if self.scheduled {
            unsafe { self.node.stop() };
            self.scheduled = false;
        }
        self.frozen_at = Some(out_s);
        self.seek_frame = in_frame;
    }

    /// Total decoded frames of the loaded source (0 if nothing loaded). Cheap;
    /// the waveform uses it as a content signature to know when to rebin peaks.
    pub fn frame_count(&self) -> u64 {
        self.decoded.as_ref().map(Decoded::frame_count).unwrap_or(0)
    }

    /// Per-bucket `(min, max)` amplitude envelope across the whole decoded
    /// source, mono-summed (channels averaged). Returns `buckets` pairs, or an
    /// empty `Vec` if nothing is loaded. This is the waveform's "overview" tier:
    /// one min/max column per horizontal pixel bucket.
    pub fn peaks(&self, buckets: usize) -> Vec<(f32, f32)> {
        match &self.decoded {
            // Peak+RMS, normalised — shared with the offscreen renderer so the
            // live view and a thumbnail look identical.
            Some(d) => crate::waveform::compute_envelope(d, buckets),
            None => Vec::new(),
        }
    }
}

impl Default for Player {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────── AVFoundation glue ───────────────────────

/// Standard deinterleaved float32 format at the given rate/channels.
pub(crate) fn make_format(rate: u32, channels: usize) -> Result<Retained<AVAudioFormat>, String> {
    unsafe {
        AVAudioFormat::initStandardFormatWithSampleRate_channels(
            AVAudioFormat::alloc(),
            rate as f64,
            channels as u32,
        )
    }
    .ok_or_else(|| "invalid audio format".into())
}

/// Build a PCM buffer holding frames `[start_frame, end)` of the decoded source.
pub(crate) fn make_buffer(
    format: &AVAudioFormat,
    decoded: &Decoded,
    start_frame: u64,
    end_frame: u64,
) -> Result<Retained<AVAudioPCMBuffer>, String> {
    let total = decoded.frame_count();
    let end = end_frame.min(total);
    let start = start_frame.min(end);
    let frames = (end - start) as u32;
    if frames == 0 {
        return Err("nothing to play (at or past end)".into());
    }

    let buffer = unsafe {
        AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(AVAudioPCMBuffer::alloc(), format, frames)
    }
    .ok_or("PCM buffer allocation failed")?;
    unsafe { buffer.setFrameLength(frames) };

    // `float *const *` — array of per-channel pointers (non-interleaved format).
    let base = unsafe { buffer.floatChannelData() };
    if base.is_null() {
        return Err("null float channel data".into());
    }
    let start = start as usize;
    for ch in 0..decoded.channels {
        let src = &decoded.planar[ch][start..start + frames as usize];
        unsafe {
            let dst = (*base.add(ch)).as_ptr();
            std::ptr::copy_nonoverlapping(src.as_ptr(), dst, frames as usize);
        }
    }
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export::export_wav;

    /// Write a tiny synthetic stereo WAV on disk for round-trip tests.
    fn write_fixture(path: &Path, frames: usize, rate: u32) {
        let planar = vec![
            (0..frames).map(|i| (i as f32 * 0.01).sin()).collect(),
            (0..frames).map(|i| (i as f32 * 0.02).sin()).collect(),
        ];
        let decoded = Decoded {
            sample_rate: rate,
            channels: 2,
            planar,
            bits_per_sample: Some(16),
        };
        export_wav(&decoded, Selection::whole(&decoded), path, &crate::export::Progress::new()).unwrap();
    }

    /// The drag-out accessor must write a real, decodable WAV whose name derives
    /// from the source stem and whose frame count round-trips intact.
    /// Regression: Revert-to-1× must BYPASS the time-pitch unit (a live unit
    /// snapped back to rate 1.0 can wedge into a robotic drone), and leaving 1×
    /// must re-engage it at the requested rate.
    #[test]
    fn unity_rate_bypasses_time_pitch() {
        let mut player = Player::new();
        assert!(unsafe { player.time_pitch.bypass() }, "1x at startup should be bypassed");
        player.set_rate(1.5);
        assert!(!unsafe { player.time_pitch.bypass() });
        assert!((unsafe { player.time_pitch.rate() } - 1.5).abs() < 1e-6);
        player.set_rate(1.0);
        assert!(unsafe { player.time_pitch.bypass() });
        assert_eq!(player.rate(), 1.0);
        player.set_rate(1.00001); // float noise from the slider still counts as 1x
        assert!(unsafe { player.time_pitch.bypass() });
        player.set_rate(0.75);
        assert!(!unsafe { player.time_pitch.bypass() });
        assert!((player.rate() - 0.75).abs() < 1e-6);
    }

    #[test]
    fn export_temp_wav_writes_decodable_file() {
        let dir = std::env::temp_dir().join(format!("skim-test-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("fixture_tone.wav");
        write_fixture(&src, 4800, 48_000);

        let mut player = Player::new();
        let decoded = decode_file(&src).expect("decode fixture");
        player
            .finalize(decoded, Some("fixture_tone.wav".to_string()))
            .expect("finalize fixture");

        let out_dir = dir.join("dragout");
        std::fs::create_dir_all(&out_dir).unwrap();
        let out = player.export_temp_wav(&out_dir).expect("export temp wav");

        // Name derives from the source stem.
        assert_eq!(out.file_name().unwrap().to_str().unwrap(), "fixture_tone.wav");
        // Result is a real, decodable WAV with the same shape as the source.
        let re = decode_file(&out).expect("decode exported temp wav");
        assert_eq!(re.channels, 2);
        assert_eq!(re.sample_rate, 48_000);
        assert_eq!(re.frame_count(), 4800);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The tempo drag-out writes a real WAV of just the selection, stretched by
    /// the player's current rate, with the tempo tag in its name.
    #[test]
    fn export_temp_wav_at_tempo_stretches_the_selection() {
        let dir = std::env::temp_dir().join(format!("skim-test-tempo-drag-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("fixture_tone.wav");
        write_fixture(&src, 96_000, 48_000); // 2 s

        let mut player = Player::new();
        let decoded = decode_file(&src).expect("decode fixture");
        player
            .finalize(decoded, Some("fixture_tone.wav".to_string()))
            .expect("finalize fixture");
        player.rate = 1.25; // as the speed control would leave it

        let out_dir = dir.join("dragout");
        std::fs::create_dir_all(&out_dir).unwrap();

        // Selection [0.5 s, 1.5 s) = 48 000 frames → 38 400 at 1.25×.
        let out = player
            .export_temp_wav_at_tempo(&out_dir, Some((0.5, 1.5)), "150 BPM")
            .expect("tempo drag export");
        assert_eq!(
            out.file_name().unwrap().to_str().unwrap(),
            "fixture_tone-selection [150 BPM].wav"
        );
        let re = decode_file(&out).expect("decode tempo drag wav");
        assert_eq!(re.channels, 2);
        assert_eq!(re.sample_rate, 48_000);
        assert_eq!(re.frame_count(), 38_400);

        // Whole file: 96 000 frames → 76 800, and no "-selection" in the name.
        let out = player
            .export_temp_wav_at_tempo(&out_dir, None, "1.25x")
            .expect("tempo drag export (whole)");
        assert_eq!(out.file_name().unwrap().to_str().unwrap(), "fixture_tone [1.25x].wav");
        assert_eq!(decode_file(&out).unwrap().frame_count(), 76_800);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With nothing loaded, the accessor reports an error rather than panicking.
    #[test]
    fn export_temp_wav_without_load_errors() {
        let player = Player::new();
        let dir = std::env::temp_dir();
        assert!(player.export_temp_wav(&dir).is_err());
    }
}
