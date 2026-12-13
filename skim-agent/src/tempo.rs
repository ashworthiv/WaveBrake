//! Tempo render — bake the playback speed into exported audio.
//!
//! The `>>` speed control time-stretches playback with an `AVAudioUnitTimePitch`
//! (pitch preserved). "If you change the tempo and export, it exports the
//! changed tempo" — so an export at a rate other than 1× has to run the audio
//! through the SAME unit, or what you hear and what you get would differ.
//!
//! [`render`] builds a second, completely private `AVAudioEngine` in **offline
//! manual rendering mode** (no audio device, faster than realtime), wires it the
//! way playback is wired — player → `AVAudioUnitTimePitch(rate)` → output — and
//! pulls the stretched audio out with `renderOffline:toBuffer:error:`. It never
//! touches the live playback engine, and every AVFoundation object it creates
//! lives and dies inside the call, so it is safe on the background export thread
//! (and needs no audio hardware, which is what lets the tests run headless).
//!
//! Behaviour of the unit this file relies on, measured on macOS 26 (the tests
//! below pin the parts that matter — length, pitch, continuity, tempo): it
//! reports zero latency and its output is aligned to frame 0, input frame `i`
//! lands at output frame `i / rate`, and it pulls its input a few thousand
//! frames AHEAD of what it has emitted. Past the end of the input it rings on
//! for a few thousand frames (the analysis window smearing the cut) — that tail
//! is deliberately not exported, so the result is exactly
//! `selection_frames / rate` long and a loop stays a loop.

use objc2::msg_send;
use objc2::rc::{autoreleasepool, Retained};
use objc2::AnyThread;
use objc2_avf_audio::{
    AVAudioEngine, AVAudioEngineManualRenderingMode, AVAudioEngineManualRenderingStatus,
    AVAudioPCMBuffer, AVAudioPlayerNode, AVAudioUnitTimePitch,
};
use objc2_foundation::NSError;

use crate::editing::Selection;
use crate::export::Progress;
use crate::playback::{make_buffer, make_format, Decoded};

/// Frames asked of the engine per `renderOffline` call (also the engine's
/// declared maximum). Small enough for smooth real progress.
const RENDER_FRAMES: u32 = 4096;

/// Input is handed to the player node in pieces of this many frames rather
/// than as one selection-sized buffer, so a long export doesn't hold a second
/// full copy of the selection in memory.
const FEED_CHUNK: u64 = 1 << 16;

/// How far ahead of the player node's read position input is kept scheduled.
/// One render call pulls at most `RENDER_FRAMES × rate` plus the unit's
/// look-ahead (a few thousand frames) — well under a tenth of this — so the
/// node can never run dry mid-selection. [`render`] still checks, and fails
/// loudly rather than export a gap.
const FEED_AHEAD: u64 = 1 << 18;

/// `AVAudioUnitTimePitch`'s own documented rate range.
const UNIT_RATE_RANGE: (f32, f32) = (1.0 / 32.0, 32.0);

/// True when `rate` is a real tempo change — the threshold every export path
/// uses to decide between today's untouched pipeline (1×) and a tempo render.
pub fn is_changed(rate: f32) -> bool {
    (rate - 1.0).abs() > 0.001
}

/// Output length, in frames, of `frames` of input played at `rate`.
pub fn stretched_frames(frames: u64, rate: f32) -> u64 {
    ((frames as f64 / rate as f64).round() as u64).max(1)
}

/// Time-stretch `sel` of `decoded` by `rate` (pitch preserved) and return it as
/// a new [`Decoded`] of the same sample rate / channel count, exactly
/// [`stretched_frames`] long. `progress` is driven 0→1 by frames actually
/// rendered. Runs on the calling thread; no audio device involved.
pub fn render(
    decoded: &Decoded,
    sel: Selection,
    rate: f32,
    progress: &Progress,
) -> Result<Decoded, String> {
    if sel.is_empty() {
        return Err("empty selection".into());
    }
    if !rate.is_finite() || rate <= 0.0 {
        return Err(format!("invalid tempo rate {rate}"));
    }
    let rate = rate.clamp(UNIT_RATE_RANGE.0, UNIT_RATE_RANGE.1);
    let total_in = sel.frames();
    let channels = decoded.channels.max(1);
    let sample_rate = decoded.sample_rate;

    // The export thread has no run loop draining autoreleased objects.
    autoreleasepool(|_| {
        let format = make_format(sample_rate, channels)?;

        let engine = unsafe { AVAudioEngine::new() };
        let node = unsafe { AVAudioPlayerNode::new() };
        let time_pitch = unsafe { AVAudioUnitTimePitch::new() };
        unsafe {
            engine.attachNode(&node);
            engine.attachNode(&time_pitch);
        }
        // Manual rendering must be enabled BEFORE the output node is touched,
        // or the engine configures itself for the hardware device instead.
        unsafe {
            engine.enableManualRenderingMode_format_maximumFrameCount_error(
                AVAudioEngineManualRenderingMode::Offline,
                &format,
                RENDER_FRAMES,
            )
        }
        .map_err(|e| format!("offline render mode: {e:?}"))?;
        unsafe {
            engine.connect_to_format(&node, &time_pitch, Some(&format));
            engine.connect_to_format(&time_pitch, &engine.outputNode(), Some(&format));
            time_pitch.setRate(rate);
        }
        unsafe { engine.startAndReturnError() }.map_err(|e| format!("offline engine start: {e:?}"))?;

        // Honour whatever latency the unit reports (0 today) so the output
        // stays aligned to the selection start if that ever changes.
        let latency = (unsafe { time_pitch.latency() }.max(0.0) * sample_rate as f64).round() as u64;
        let want = stretched_frames(total_in, rate);
        let target = latency + want;

        let out_buf = unsafe {
            AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(
                AVAudioPCMBuffer::alloc(),
                &engine.manualRenderingFormat(),
                RENDER_FRAMES,
            )
        }
        .ok_or("offline render buffer allocation failed")?;

        // Schedule input `FEED_AHEAD` frames past the node's read position.
        let mut fed = 0u64;
        let feed = |fed: &mut u64, consumed: u64| -> Result<(), String> {
            while *fed < total_in && *fed < consumed + FEED_AHEAD {
                let lo = sel.in_frame + *fed;
                let hi = (lo + FEED_CHUNK).min(sel.out_frame);
                let chunk = make_buffer(&format, decoded, lo, hi)?;
                // No completion handler — the API takes a raw block pointer.
                unsafe { node.scheduleBuffer_completionHandler(&chunk, std::ptr::null_mut()) };
                *fed += hi - lo;
            }
            Ok(())
        };
        feed(&mut fed, 0)?;
        unsafe { node.play() };

        let mut out: Vec<Vec<f32>> = vec![Vec::with_capacity(target as usize); channels];
        let mut rendered = 0u64;
        let mut stalls = 0u32;
        while rendered < target {
            let ask = (target - rendered).min(RENDER_FRAMES as u64) as u32;
            let mut err: Option<Retained<NSError>> = None;
            // `renderOffline:toBuffer:error:` is skipped by objc2-avf-audio's
            // generated bindings (it returns a status enum, not a BOOL, next to
            // its NSError out-param), so it's sent by hand.
            let status: AVAudioEngineManualRenderingStatus = unsafe {
                msg_send![&*engine, renderOffline: ask, toBuffer: &*out_buf, error: &mut err]
            };
            if status == AVAudioEngineManualRenderingStatus::Error {
                return Err(format!("offline render failed: {err:?}"));
            }
            let got = if status == AVAudioEngineManualRenderingStatus::Success {
                unsafe { out_buf.frameLength() as usize }
            } else {
                0 // "cannot do in current context" — nothing rendered, retry
            };
            if got == 0 {
                stalls += 1;
                if stalls > 1000 {
                    return Err("offline render stalled".into());
                }
                continue;
            }
            stalls = 0;

            let data = unsafe { out_buf.floatChannelData() };
            if data.is_null() {
                return Err("null float channel data".into());
            }
            for (ch, dst) in out.iter_mut().enumerate() {
                // SAFETY: the engine just wrote `got` frames to each channel.
                let src = unsafe { std::slice::from_raw_parts((*data.add(ch)).as_ptr(), got) };
                dst.extend_from_slice(src);
            }
            rendered += got as u64;

            // The node's own sample clock = input frames it has handed on.
            let consumed = unsafe { node.lastRenderTime() }
                .and_then(|t| unsafe { node.playerTimeForNodeTime(&t) })
                .map(|pt| unsafe { pt.sampleTime() }.max(0) as u64)
                // No clock (never seen in practice) → assume the worst case.
                .unwrap_or(fed);
            if consumed > fed && fed < total_in {
                return Err("tempo render outran its input".into());
            }
            feed(&mut fed, consumed)?;
            progress.set(rendered as f64 / target as f64);
        }

        unsafe {
            node.stop();
            engine.stop();
        }

        // Drop the leading latency; `want` frames of real audio remain.
        let skip = latency as usize;
        for ch in out.iter_mut() {
            ch.drain(..skip.min(ch.len()));
            ch.truncate(want as usize);
        }
        progress.set(1.0);
        Ok(Decoded {
            sample_rate,
            channels,
            planar: out,
            bits_per_sample: decoded.bits_per_sample,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustfft::num_complex::Complex;
    use rustfft::FftPlanner;

    const SR: u32 = 44_100;
    const TONE_HZ: f32 = 440.0;

    /// A stereo sine, hard-edged (no fades), `secs` long.
    fn sine(secs: f32) -> Decoded {
        let n = (secs * SR as f32) as usize;
        let ch: Vec<f32> = (0..n)
            .map(|i| (2.0 * std::f32::consts::PI * TONE_HZ * i as f32 / SR as f32).sin() * 0.5)
            .collect();
        Decoded {
            sample_rate: SR,
            channels: 2,
            planar: vec![ch.clone(), ch],
            bits_per_sample: Some(16),
        }
    }

    /// Frequency (Hz) of the strongest FFT bin in a Hann-windowed slice.
    fn peak_hz(samples: &[f32], sample_rate: u32) -> f32 {
        let n = samples.len();
        let mut buf: Vec<Complex<f32>> = samples
            .iter()
            .enumerate()
            .map(|(i, &s)| {
                let w = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / n as f32).cos();
                Complex::new(s * w, 0.0)
            })
            .collect();
        FftPlanner::new().plan_fft_forward(n).process(&mut buf);
        let (bin, _) = buf[..n / 2]
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.norm().total_cmp(&b.1.norm()))
            .unwrap();
        bin as f32 * sample_rate as f32 / n as f32
    }

    /// Render a 10 s tone at `rate` and check: the length is input/rate, the
    /// pitch is unchanged, and the audio is continuous end to end (10 s is long
    /// enough to exercise several rounds of chunked input feeding, so a gap
    /// from the feeder running dry would show up as a quiet window).
    fn check_rate(rate: f32) {
        let src = sine(10.0);
        let n_in = src.frame_count();
        let progress = Progress::new();
        let out = render(&src, Selection::whole(&src), rate, &progress).expect("offline render");

        assert_eq!(out.sample_rate, SR);
        assert_eq!(out.channels, 2);
        assert_eq!(out.planar.len(), 2);
        assert!((progress.get() - 1.0).abs() < 1e-6, "progress must finish at 100%");

        let expected = n_in as f64 / rate as f64;
        let got = out.frame_count() as f64;
        assert!(
            (got - expected).abs() / expected < 0.02,
            "rate {rate}: {got} frames, expected ~{expected:.0}"
        );

        for (c, ch) in out.planar.iter().enumerate() {
            // Pitch preserved: still 440 Hz (bin width at this size ≈ 0.67 Hz).
            let mid = ch.len() / 2;
            let hz = peak_hz(&ch[mid - 32_768..mid + 32_768], SR);
            assert!(
                (hz - TONE_HZ).abs() < 3.0,
                "rate {rate} ch {c}: spectral peak at {hz:.1} Hz, expected {TONE_HZ}"
            );

            // Continuous: every 50 ms window carries the tone at roughly its
            // input level (0.5 peak → 0.354 RMS), right up to the last one —
            // i.e. no gaps, and no silence left on either end.
            let win = SR as usize / 20;
            for (w, chunk) in ch.chunks_exact(win).enumerate() {
                let rms = (chunk.iter().map(|s| s * s).sum::<f32>() / win as f32).sqrt();
                assert!(
                    (0.25..0.45).contains(&rms),
                    "rate {rate} ch {c}: window {w} RMS {rms:.3} — gap or level change"
                );
            }
        }
    }

    #[test]
    fn render_faster_keeps_pitch_and_shortens() {
        check_rate(1.5);
    }

    #[test]
    fn render_slower_keeps_pitch_and_lengthens() {
        check_rate(0.75);
    }

    /// A sub-range render covers only the selection, and a tiny selection
    /// (shorter than one render call) still comes out the right length.
    #[test]
    fn render_respects_selection_bounds() {
        let src = sine(4.0);
        let sel = Selection::from_seconds(&src, 1.0, 3.0);
        let out = render(&src, sel, 2.0, &Progress::new()).unwrap();
        assert_eq!(out.frame_count(), stretched_frames(sel.frames(), 2.0));
        assert_eq!(out.frame_count(), SR as u64); // 2 s at 2× = 1 s

        let tiny = Selection { in_frame: 100, out_frame: 600 };
        let out = render(&src, tiny, 2.0, &Progress::new()).unwrap();
        assert_eq!(out.frame_count(), 250);
    }

    /// Mono sources render as mono (the engine format follows the source).
    #[test]
    fn render_handles_mono() {
        let mut src = sine(2.0);
        src.planar.truncate(1);
        src.channels = 1;
        let out = render(&src, Selection::whole(&src), 0.5, &Progress::new()).unwrap();
        assert_eq!(out.channels, 1);
        assert_eq!(out.planar.len(), 1);
        assert_eq!(out.frame_count(), 4 * SR as u64);
        let mid = out.planar[0].len() / 2;
        let hz = peak_hz(&out.planar[0][mid - 16_384..mid + 16_384], SR);
        assert!((hz - TONE_HZ).abs() < 3.0, "mono peak at {hz:.1} Hz");
    }

    /// The owner's requirement, end to end: a 144 BPM track sped up to 160 BPM
    /// (what typing 160 into the BPM field does) renders as a 160 BPM track —
    /// measured by the app's own tempo detector, not inferred from the length.
    #[test]
    fn render_changes_the_detected_tempo() {
        // 30 s of a pitched click on every beat at 144 BPM.
        let beat = 60.0 / 144.0 * SR as f64;
        let n = 30 * SR as usize;
        let mut ch = vec![0.0f32; n];
        let mut k = 0usize;
        loop {
            let start = (k as f64 * beat).round() as usize;
            if start >= n {
                break;
            }
            for i in 0..2_000.min(n - start) {
                let t = i as f32 / SR as f32;
                ch[start + i] += (2.0 * std::f32::consts::PI * 220.0 * t).sin() * (-t * 60.0).exp() * 0.8;
            }
            k += 1;
        }
        let src = Decoded {
            sample_rate: SR,
            channels: 2,
            planar: vec![ch.clone(), ch],
            bits_per_sample: Some(16),
        };
        let before = crate::analysis::analyze(&src.planar, SR).bpm.expect("source BPM");
        assert!((before - 144.0).abs() <= 1.0, "fixture detected as {before} BPM");

        let rate = 160.0 / 144.0;
        let out = render(&src, Selection::whole(&src), rate, &Progress::new()).unwrap();
        let after = crate::analysis::analyze(&out.planar, SR).bpm.expect("rendered BPM");
        assert!((after - 160.0).abs() <= 1.0, "rendered track detected as {after} BPM");
    }

    #[test]
    fn render_rejects_bad_input() {
        let src = sine(0.1);
        let empty = Selection { in_frame: 10, out_frame: 10 };
        assert!(render(&src, empty, 1.5, &Progress::new()).is_err());
        assert!(render(&src, Selection::whole(&src), 0.0, &Progress::new()).is_err());
        assert!(render(&src, Selection::whole(&src), f32::NAN, &Progress::new()).is_err());
    }

    #[test]
    fn is_changed_threshold() {
        assert!(!is_changed(1.0));
        assert!(!is_changed(1.0005));
        assert!(is_changed(1.002));
        assert!(is_changed(0.75));
        assert!(is_changed(160.0 / 144.0));
    }
}
