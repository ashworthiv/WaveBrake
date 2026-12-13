//! Analysis — lightweight, from-scratch musical **key + BPM** detection.
//!
//! Pure DSP: the only dependency is `rustfft`. Nothing here touches objc2 or the
//! main thread — `analyze` takes `Send` PCM in and returns a `Send` [`TrackInfo`]
//! out, so the live path runs it on a background thread (mirroring the decode
//! pattern in `playback.rs`) and the window never waits on it.
//!
//! The pipeline is deliberately cheap (sub-200 ms for a 3–5 min track):
//!
//!   1. **Downmix + decimate** the source to mono at ~11 kHz (box-filter
//!      anti-alias). Everything downstream works on this small buffer, so the
//!      full-rate PCM can start playing the instant it's decoded.
//!   2. **BPM** — a spectral-flux onset envelope (STFT, half-wave-rectified
//!      magnitude difference), autocorrelated; a harmonic *comb* picks the beat
//!      period over its sub-/multiples (the ½×/2× octave guard), and a parabolic
//!      fit on the autocorrelation peak recovers sub-lag precision so steady
//!      tracks land near-exact. The result is folded into a 70–180 BPM band.
//!   3. **KEY** — a 12-bin chromagram (FFT magnitude folded onto pitch classes),
//!      averaged and normalized, correlated against the 24 Krumhansl-Schmuckler
//!      profiles (12 major + 12 minor). Argmax → tonic + mode. Hint-grade
//!      (~70–80 %), as expected for this class of estimator.

use rustfft::num_complex::Complex;
use rustfft::FftPlanner;

/// Detected musical attributes of a track. Both fields are optional — short or
/// silent input yields `None` rather than a bogus guess. `Send` so it can be
/// delivered over an `mpsc` channel from the analysis thread.
pub struct TrackInfo {
    /// Tempo in beats per minute, rounded, folded into 70–180. `None` when the
    /// onset envelope is too short/flat to find a periodicity.
    pub bpm: Option<f32>,
    /// Key as `"A min"` / `"F# maj"`. `None` when the spectrum carries no usable
    /// pitch energy.
    pub key: Option<String>,
}

/// Minimum comb autocorrelation score for a BPM to be reported. This is also the
/// "is this music?" gate: a steady beat clears it easily, while speech / ambient
/// / no-tempo material is flat and falls below — so we report neither tempo nor
/// key for those (see [`analyze_mono`]).
const BPM_CONF_MIN: f32 = 0.20;
/// Minimum Pearson correlation with a Krumhansl-Schmuckler profile for a key to
/// be reported once we've decided the track is music. Low — just enough to drop
/// a key on a beat-only / atonal track; chromagram-vs-K-S fits run modest.
const KEY_CONF_MIN: f32 = 0.25;

/// Mono sample rate the analysis runs at. Low enough to keep the buffers and
/// FFTs tiny; its Nyquist (~5.5 kHz) still covers every musical fundamental and
/// the lower harmonics that drive both onset detection and the chromagram.
pub const ANALYSIS_SR: f32 = 11_025.0;

/// Pitch-class names, index 0 = C … 11 = B (12-TET, sharps).
pub const PITCH_NAMES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];

// Krumhansl-Kessler key profiles — the canonical perceived-stability weights for
// the twelve scale degrees of a C-rooted major / minor key. Rotated per tonic in
// `correlate_key`.
const KS_MAJOR: [f32; 12] = [
    6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88,
];
const KS_MINOR: [f32; 12] = [
    6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17,
];

/// Analyze decoded PCM. Downmixes + decimates to mono, then runs BPM and key
/// detection. Pure: `planar`/`sample_rate` in, [`TrackInfo`] out.
pub fn analyze(planar: &[Vec<f32>], sample_rate: u32) -> TrackInfo {
    let (mono, rate) = downmix_decimate(planar, sample_rate);
    analyze_mono(&mono, rate)
}

/// Run BPM + key on an already-prepared mono buffer at `rate` Hz. The live path
/// splits [`downmix_decimate`] (cheap, runs before the PCM is handed to
/// playback) from this (the FFT-heavy part, runs after playback has started).
pub fn analyze_mono(mono: &[f32], rate: f32) -> TrackInfo {
    let mut planner = FftPlanner::<f32>::new();
    let bpm = detect_bpm(mono, rate, &mut planner);
    // A clear tempo means it's music — only then do we report a key. With no
    // tempo (spoken word, ambient) we suppress both, so the preview line stays
    // empty rather than showing a bogus key/BPM.
    let key = if bpm.is_some() {
        detect_key(mono, rate, &mut planner)
    } else {
        None
    };
    TrackInfo { bpm, key }
}

/// Downmix to mono and decimate to ~[`ANALYSIS_SR`] with a box-filter average
/// (cheap anti-aliasing). Returns the mono buffer and its effective rate.
///
/// Done as one pass so analysis owns only the small decimated buffer — the
/// full-rate `Decoded` is never cloned.
pub fn downmix_decimate(planar: &[Vec<f32>], sample_rate: u32) -> (Vec<f32>, f32) {
    let channels = planar.len();
    let n = planar.iter().map(Vec::len).min().unwrap_or(0);
    if channels == 0 || n == 0 {
        return (Vec::new(), ANALYSIS_SR);
    }

    // ≥1 — never upsample; an already-low-rate source is left as-is.
    let ratio = (sample_rate as f32 / ANALYSIS_SR).max(1.0);
    let out_len = (n as f32 / ratio).floor() as usize;
    let inv_ch = 1.0 / channels as f32;
    let mut out = Vec::with_capacity(out_len);

    for i in 0..out_len {
        let start = (i as f32 * ratio) as usize;
        let end = (((i + 1) as f32 * ratio) as usize).min(n).max(start + 1);
        let mut acc = 0.0f32;
        for s in start..end {
            let mut frame = 0.0f32;
            for ch in planar {
                frame += ch[s];
            }
            acc += frame * inv_ch;
        }
        out.push(acc / (end - start) as f32);
    }

    (out, sample_rate as f32 / ratio)
}

// ─────────────────────────────── BPM ─────────────────────────────────

/// Estimate tempo (BPM) from a spectral-flux onset envelope.
///
/// The envelope is autocorrelated; a harmonic comb scores each candidate beat
/// period by summing the autocorrelation at the lag *and its integer multiples*
/// — this favours the true beat period over a half-period (subdivision) or a
/// double-period (bar), which is the ½×/2× octave guard. A parabolic fit on the
/// chosen peak recovers fractional-lag precision, then the BPM is folded into
/// 70–180 as a final safety net.
fn detect_bpm(mono: &[f32], rate: f32, planner: &mut FftPlanner<f32>) -> Option<f32> {
    const FRAME: usize = 1024;
    const HOP: usize = 128;
    const MIN_BPM: f32 = 70.0;
    const MAX_BPM: f32 = 180.0;

    if mono.len() < FRAME * 8 {
        return None;
    }
    let mut env = onset_envelope(mono, FRAME, HOP, planner);
    if env.len() < 16 {
        return None;
    }

    // Detrend — subtract the mean so the envelope's DC level doesn't dominate
    // the autocorrelation.
    let mean = env.iter().sum::<f32>() / env.len() as f32;
    for v in env.iter_mut() {
        *v -= mean;
    }

    let env_rate = rate / HOP as f32; // envelope samples per second
    let min_lag = (60.0 * env_rate / MAX_BPM).floor().max(1.0) as usize; // fastest tempo
    let max_lag = (60.0 * env_rate / MIN_BPM).ceil() as usize; // slowest tempo
    if max_lag >= env.len() {
        return None;
    }

    // Autocorrelate out to the 4th harmonic of the slowest period for the comb.
    let max_comb = (4 * max_lag).min(env.len() - 1);
    let ac = autocorrelate(&env, max_comb);

    let mut best_lag = min_lag;
    let mut best_score = f32::MIN;
    for lag in min_lag..=max_lag {
        let mut score = 0.0;
        let mut weight = 0.0;
        for h in 1..=4 {
            let l = lag * h;
            if l < ac.len() {
                let w = 1.0 / h as f32; // higher harmonics contribute less
                score += w * ac[l];
                weight += w;
            }
        }
        score /= weight.max(1e-9);
        if score > best_score {
            best_score = score;
            best_lag = lag;
        }
    }

    // Confidence: the winning comb score must clear a floor. Steady music gives
    // a prominent autocorrelation peak; speech / ambient / no-tempo material is
    // flat, so we report no BPM rather than a bogus number.
    if best_score < BPM_CONF_MIN {
        return None;
    }

    let lag = parabolic_peak(&ac, best_lag);
    if lag <= 0.0 {
        return None;
    }
    let mut bpm = 60.0 * env_rate / lag;
    // Octave fold — keep the reported tempo in-band whatever the comb chose.
    while bpm < MIN_BPM {
        bpm *= 2.0;
    }
    while bpm > MAX_BPM {
        bpm /= 2.0;
    }
    Some(bpm.round())
}

/// Half-wave-rectified spectral-flux onset envelope: per STFT frame, sum the
/// positive magnitude changes across all bins (energy *appearing* = an onset).
fn onset_envelope(
    mono: &[f32],
    frame: usize,
    hop: usize,
    planner: &mut FftPlanner<f32>,
) -> Vec<f32> {
    let fft = planner.plan_fft_forward(frame);
    let window = hann(frame);
    let bins = frame / 2 + 1;
    let mut prev = vec![0.0f32; bins];
    let mut buf = vec![Complex::new(0.0f32, 0.0); frame];
    let mut env = Vec::new();

    let mut pos = 0;
    while pos + frame <= mono.len() {
        for i in 0..frame {
            buf[i] = Complex::new(mono[pos + i] * window[i], 0.0);
        }
        fft.process(&mut buf);

        let mut flux = 0.0f32;
        for k in 0..bins {
            let mag = buf[k].norm();
            let diff = mag - prev[k];
            if diff > 0.0 {
                flux += diff;
            }
            prev[k] = mag;
        }
        env.push(flux);
        pos += hop;
    }
    env
}

/// Unbiased-ish autocorrelation of `x` for lags `0..=max_lag`, normalized so
/// `ac[0] == 1`.
fn autocorrelate(x: &[f32], max_lag: usize) -> Vec<f32> {
    let n = x.len();
    let mut ac = vec![0.0f32; max_lag + 1];
    for (lag, slot) in ac.iter_mut().enumerate() {
        let mut sum = 0.0f32;
        for i in 0..n - lag {
            sum += x[i] * x[i + lag];
        }
        *slot = sum;
    }
    let norm = ac[0].max(1e-9);
    for v in ac.iter_mut() {
        *v /= norm;
    }
    ac
}

/// Sub-sample peak location around integer index `lag`, via a parabola through
/// the three samples `ac[lag-1], ac[lag], ac[lag+1]`.
fn parabolic_peak(ac: &[f32], lag: usize) -> f32 {
    if lag == 0 || lag + 1 >= ac.len() {
        return lag as f32;
    }
    let a = ac[lag - 1];
    let b = ac[lag];
    let c = ac[lag + 1];
    let denom = a - 2.0 * b + c;
    if denom.abs() < 1e-9 {
        return lag as f32;
    }
    let delta = 0.5 * (a - c) / denom;
    lag as f32 + delta.clamp(-1.0, 1.0)
}

// ─────────────────────────────── KEY ─────────────────────────────────

/// Estimate the musical key via a chromagram correlated against the
/// Krumhansl-Schmuckler profiles. Returns e.g. `"A min"` / `"F# maj"`.
fn detect_key(mono: &[f32], rate: f32, planner: &mut FftPlanner<f32>) -> Option<String> {
    const FRAME: usize = 8192; // long window → fine low-end frequency resolution
    const HOP: usize = 4096;

    if mono.len() < FRAME {
        return None;
    }
    let chroma = chromagram(mono, rate, FRAME, HOP, planner)?;
    let (tonic, is_major) = correlate_key(&chroma)?;
    Some(format!(
        "{} {}",
        PITCH_NAMES[tonic],
        if is_major { "maj" } else { "min" }
    ))
}

/// Build a normalized 12-bin pitch-class profile: FFT magnitude in the musical
/// range (C2..≈C7) folded onto pitch classes (octaves collapsed), summed across
/// frames. `None` if there's no usable energy.
fn chromagram(
    mono: &[f32],
    rate: f32,
    frame: usize,
    hop: usize,
    planner: &mut FftPlanner<f32>,
) -> Option<[f32; 12]> {
    let fft = planner.plan_fft_forward(frame);
    let window = hann(frame);
    let bin_hz = rate / frame as f32;

    // Restrict to fundamentals' range: C2 (~65 Hz) .. C7 (~2093 Hz).
    let k_min = ((65.0 / bin_hz).floor() as usize).max(1);
    let k_max = ((2093.0 / bin_hz).ceil() as usize).min(frame / 2);
    if k_min >= k_max {
        return None;
    }

    let mut buf = vec![Complex::new(0.0f32, 0.0); frame];
    let mut chroma = [0.0f32; 12];
    let mut frames = 0u32;

    let mut pos = 0;
    while pos + frame <= mono.len() {
        for i in 0..frame {
            buf[i] = Complex::new(mono[pos + i] * window[i], 0.0);
        }
        fft.process(&mut buf);

        for k in k_min..=k_max {
            let mag = buf[k].norm();
            if mag <= 0.0 {
                continue;
            }
            let freq = k as f32 * bin_hz;
            // MIDI pitch → pitch class (A4 = 440 Hz = MIDI 69).
            let pitch = 69.0 + 12.0 * (freq / 440.0).log2();
            let pc = (pitch.round() as i32).rem_euclid(12) as usize;
            chroma[pc] += mag;
        }
        frames += 1;
        pos += hop;
    }

    if frames == 0 {
        return None;
    }
    let sum: f32 = chroma.iter().sum();
    if sum <= 0.0 {
        return None;
    }
    for c in chroma.iter_mut() {
        *c /= sum;
    }
    Some(chroma)
}

/// Correlate the chroma against all 24 rotated Krumhansl-Schmuckler profiles
/// (Pearson) and return the best `(tonic, is_major)`.
fn correlate_key(chroma: &[f32; 12]) -> Option<(usize, bool)> {
    let mut best: Option<(usize, bool)> = None;
    let mut best_r = f32::MIN;
    for (is_major, profile) in [(true, &KS_MAJOR), (false, &KS_MINOR)] {
        for tonic in 0..12 {
            // Align the C-rooted profile to this tonic: pitch class `p` takes the
            // profile's scale degree `(p - tonic) mod 12`.
            let mut rotated = [0.0f32; 12];
            for (p, slot) in rotated.iter_mut().enumerate() {
                *slot = profile[(p + 12 - tonic) % 12];
            }
            let r = pearson(chroma, &rotated);
            if r > best_r {
                best_r = r;
                best = Some((tonic, is_major));
            }
        }
    }
    // Confidence: a clear key correlates strongly with one K-S profile. Speech /
    // atonal / percussive material gives a flat chromagram and a weak best fit,
    // so below the floor we report no key rather than a bogus guess.
    best.filter(|_| best_r >= KEY_CONF_MIN)
}

/// Pearson correlation coefficient of two equal-length 12-vectors.
fn pearson(a: &[f32; 12], b: &[f32; 12]) -> f32 {
    let n = 12.0f32;
    let mean_a = a.iter().sum::<f32>() / n;
    let mean_b = b.iter().sum::<f32>() / n;
    let mut cov = 0.0f32;
    let mut var_a = 0.0f32;
    let mut var_b = 0.0f32;
    for i in 0..12 {
        let da = a[i] - mean_a;
        let db = b[i] - mean_b;
        cov += da * db;
        var_a += da * da;
        var_b += db * db;
    }
    let denom = (var_a * var_b).sqrt();
    if denom < 1e-9 {
        0.0
    } else {
        cov / denom
    }
}

/// Periodic Hann window of length `n`.
fn hann(n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| {
            let x = std::f32::consts::PI * i as f32 / n as f32;
            x.sin().powi(2)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chroma peaked on an A-major triad (A / C# / E) resolves to an A key.
    #[test]
    fn krumhansl_picks_tonic() {
        let mut chroma = [0.05f32; 12];
        chroma[9] = 1.0; // A
        chroma[1] = 0.5; // C#  (major third)
        chroma[4] = 0.4; // E   (perfect fifth)
        let (tonic, _is_major) = correlate_key(&chroma).expect("a key");
        assert_eq!(PITCH_NAMES[tonic], "A");
    }

    /// The key path on a synthetic single-pitch signal: 3 s of a 440 Hz sine
    /// (concert A) should land on an A tonic. Calls `detect_key` directly — a
    /// pure tone has no tempo, so the full `analyze` pipeline now (correctly)
    /// gates its key off; this still exercises the chromagram + correlation.
    #[test]
    fn detects_pitch_class_of_sine() {
        let sr = 44_100u32;
        let n = sr as usize * 3;
        let mut ch = Vec::with_capacity(n);
        for i in 0..n {
            let t = i as f32 / sr as f32;
            ch.push((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.5);
        }
        let (mono, rate) = downmix_decimate(&[ch], sr);
        let mut planner = FftPlanner::<f32>::new();
        let key = detect_key(&mono, rate, &mut planner).expect("a key");
        assert!(key.starts_with("A "), "expected an A tonic, got {key}");
    }

    /// A box-filter decimation of a 44.1 kHz source lands near 11.025 kHz and
    /// collapses stereo to one channel.
    #[test]
    fn decimates_to_analysis_rate() {
        let sr = 44_100u32;
        let n = sr as usize; // 1 s
        let left: Vec<f32> = (0..n).map(|i| (i as f32 * 0.01).sin()).collect();
        let right: Vec<f32> = (0..n).map(|i| (i as f32 * 0.02).sin()).collect();
        let (mono, rate) = downmix_decimate(&[left, right], sr);
        assert!((rate - ANALYSIS_SR).abs() < 1.0, "rate was {rate}");
        // ~1 s of audio at the analysis rate, within a frame of 11_025.
        assert!(
            (mono.len() as i32 - ANALYSIS_SR as i32).abs() < 1024,
            "len was {}",
            mono.len()
        );
    }
}
