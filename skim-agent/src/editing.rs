//! Editing — trim / crop only. A `Selection` is a half-open frame range
//! `[in_frame, out_frame)` over a decoded source. Nothing fancier: WaveBrake is a
//! previewer + trim, not a DAW.
//!
//! `Trim` is the *live* selection the QuickTime-style brackets edit. It lives
//! here (not in `Player`) so the panel mouse handlers and the waveform renderer
//! can share one source of truth without reaching into playback state.

use std::cell::RefCell;
use std::rc::Rc;

use crate::playback::Decoded;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub in_frame: u64,
    /// Exclusive end.
    pub out_frame: u64,
}

impl Selection {
    /// The whole source.
    pub fn whole(decoded: &Decoded) -> Self {
        Self {
            in_frame: 0,
            out_frame: decoded.frame_count(),
        }
    }

    /// Build from in/out points in seconds, clamped to the source bounds.
    pub fn from_seconds(decoded: &Decoded, in_s: f64, out_s: f64) -> Self {
        let total = decoded.frame_count();
        let rate = decoded.sample_rate as f64;
        let to_frame = |s: f64| ((s.max(0.0) * rate) as u64).min(total);
        let a = to_frame(in_s);
        let b = to_frame(out_s);
        Self {
            in_frame: a.min(b),
            out_frame: a.max(b),
        }
    }

    /// Frame count in the selection.
    pub fn frames(&self) -> u64 {
        self.out_frame.saturating_sub(self.in_frame)
    }

    pub fn is_empty(&self) -> bool {
        self.frames() == 0
    }
}

// ───────────────────────────── Live trim ─────────────────────────────

/// The live trim selection, shared between the panel (which edits it from the
/// bracket handles) and the waveform view (which renders it). Frames are
/// absolute over the loaded source; `total == 0` means "no file yet". Held
/// behind `Rc<RefCell<…>>` because both the panel and the view need a handle to
/// the *same* selection — see [`SharedTrim`].
#[derive(Clone, Copy, Debug)]
pub struct Trim {
    /// Frame count the selection is valid against. 0 until a file is loaded.
    total: u64,
    sel: Selection,
}

/// One trim selection shared by reference across the panel and the waveform.
pub type SharedTrim = Rc<RefCell<Trim>>;

impl Trim {
    pub fn new() -> Self {
        Self {
            total: 0,
            sel: Selection {
                in_frame: 0,
                out_frame: 0,
            },
        }
    }

    /// A fresh shared handle, both ends selected once a file loads.
    pub fn shared() -> SharedTrim {
        Rc::new(RefCell::new(Self::new()))
    }

    /// Re-sync to the loaded source. A change in the source frame count means a
    /// new file (or an async decode finishing) — reset the selection to the
    /// whole file so the brackets sit at both ends. A steady frame count leaves
    /// the user's selection untouched.
    pub fn sync(&mut self, total: u64) {
        if total != self.total {
            self.total = total;
            self.sel = Selection {
                in_frame: 0,
                out_frame: total,
            };
        }
    }

    /// In/out as fractions in `[0, 1]` for rendering. `(0, 1)` when unset.
    pub fn fractions(&self) -> (f32, f32) {
        if self.total == 0 {
            return (0.0, 1.0);
        }
        let t = self.total as f32;
        (
            self.sel.in_frame as f32 / t,
            self.sel.out_frame as f32 / t,
        )
    }

    /// True when the selection still spans the entire source (nothing trimmed).
    pub fn is_whole(&self) -> bool {
        // Tolerance (~0.5%) so a grip dragged back near an extreme — which the
        // zero-crossing snap won't land exactly on 0 / total — counts as whole
        // and the trim UI deactivates (goes grey).
        let eps = (self.total / 200).max(1);
        self.sel.in_frame <= eps && self.sel.out_frame + eps >= self.total
    }

    /// Move the in-point to `frame`, clamped so `in ≤ out` and within bounds.
    pub fn set_in_frame(&mut self, frame: u64) {
        self.sel.in_frame = frame.min(self.sel.out_frame);
    }

    /// Move the out-point to `frame`, clamped so `out ≥ in` and `out ≤ total`.
    pub fn set_out_frame(&mut self, frame: u64) {
        self.sel.out_frame = frame.clamp(self.sel.in_frame, self.total);
    }
}

impl Default for Trim {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_resets_to_whole_on_file_change() {
        let mut t = Trim::new();
        assert_eq!(t.fractions(), (0.0, 1.0)); // unset → whole
        t.sync(1000);
        assert!(t.is_whole());

        // Trim in, then a same-size sync must NOT clobber the user's edit.
        t.set_in_frame(250);
        t.sync(1000);
        assert!((t.fractions().0 - 0.25).abs() < 1e-6);
        assert!(!t.is_whole());

        // A new file (different length) resets back to whole.
        t.sync(2000);
        assert!(t.is_whole());
        assert_eq!(t.fractions(), (0.0, 1.0));
    }

    #[test]
    fn brackets_cannot_cross() {
        let mut t = Trim::new();
        t.sync(1000);
        // in cannot pass out
        t.set_in_frame(900);
        t.set_in_frame(1200); // clamps to out (1000)
        assert_eq!(t.fractions().0, 1.0);
        // out cannot pass in, nor exceed total
        t.set_out_frame(0); // clamps up to in (1000)
        assert_eq!(t.fractions().1, 1.0);
        t.set_out_frame(5000); // clamps down to total
        assert_eq!(t.fractions().1, 1.0);
    }

    #[test]
    fn fractions_track_selection() {
        let mut t = Trim::new();
        t.sync(1000);
        t.set_in_frame(250);
        t.set_out_frame(750);
        let (a, b) = t.fractions();
        assert!((a - 0.25).abs() < 1e-6);
        assert!((b - 0.75).abs() < 1e-6);
    }
}
