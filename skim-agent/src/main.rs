//! WaveBrake agent — the permanent hidden background process.
//!
//! Owns all playback, editing, and export. Launches as an accessory: no Dock
//! icon, no Cmd+Tab entry. In a shipped `.app` this is enforced by
//! `LSUIElement = YES`; at dev time the same effect comes from setting the
//! activation policy to `.accessory` programmatically.
//!
//! Non-negotiables encoded here:
//!   * `.prohibited` in `applicationWillFinishLaunching`, then `.accessory` in
//!     `applicationDidFinishLaunching` — so launch never steals focus.
//!   * The window is an `NSPanel` with the `.nonactivatingPanel` style mask.
//!   * `canBecomeKeyWindow` MUST return `true`, or all keyboard input dies
//!     silently on a borderless/non-activating panel.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadOnly, Message};

mod albumart;
mod analysis;
mod defaults;
mod drag;
mod editing;
mod export;
mod finder;
mod playback;
mod tempo;
mod updater;
mod waveform;
use editing::{SharedTrim, Trim};
use playback::{Player, SharedPlayer};
use waveform::WaveformView;

use objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
    NSApplication,
    NSApplicationActivationPolicy, NSApplicationDelegate, NSAutoresizingMaskOptions,
    NSBackingStoreType, NSBezelStyle, NSBezierPath, NSButton, NSButtonType, NSCellImagePosition,
    NSColor, NSLineCapStyle,
    NSControlStateValueOff, NSControlStateValueOn, NSDraggingContext,
    NSDraggingSession, NSDraggingSource, NSDragOperation, NSEvent, NSEventModifierFlags, NSFont,
    NSAlert, NSImage, NSImageScaling, NSImageSymbolConfiguration, NSImageSymbolScale, NSImageView,
    NSLineBreakMode, NSPanel, NSPopUpButton, NSPopover, NSPopoverBehavior,
    NSProgressIndicator, NSProgressIndicatorStyle, NSScreen,
    NSSlider, NSTextAlignment, NSTextField, NSTrackingArea, NSTrackingAreaOptions, NSView,
    NSViewController,
    NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView,
    NSWindowButton, NSWindowDelegate, NSWindowStyleMask, NSWindowTitleVisibility, NSWorkspace,
};
use objc2_foundation::{
    MainThreadMarker, NSArray, NSData, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect,
    NSSize, NSString, NSTimer, NSURL, NSUserDefaults,
};
use objc2_quartz_core::kCACornerCurveContinuous;

// macOS virtual key codes (US layout, but these are physical/layout-independent
// for the transport keys we care about).
const KEY_SPACE: u16 = 49;
const KEY_LEFT: u16 = 123;
const KEY_RIGHT: u16 = 124;
const KEY_ESCAPE: u16 = 53;
/// Seconds to jump on an arrow-key seek.
const SEEK_STEP: f64 = 5.0;
/// Seconds to jump on the transport skip-back / skip-forward buttons
/// (`gobackward.15` / `goforward.15`).
const SKIP_STEP: f64 = 15.0;
/// SF-Symbol point size for the play/pause glyph (a touch larger — it's the
/// primary control).
const PLAY_SYMBOL_PT: f64 = 16.0;
/// SF-Symbol point size for the skip-back / skip-forward glyphs.
const SKIP_SYMBOL_PT: f64 = 15.0;
/// Corner radius for the album-art tile (both the clip and the shadow shape).
const ART_CORNER: f64 = 0.0;
/// Window corner radius. Apple's QL corner measures ~18px reach (alpha
/// silhouette); on this setup a layer cornerRadius renders at HALF its value, so
/// 36 → ~18px to match. Tuned empirically against the QL window, not guessed.
const WINDOW_CORNER: f64 = 28.0;
/// Window-server backdrop blur radius (px), on top of the vibrancy frost — dials
/// up the "blur behind" beyond NSVisualEffectView's fixed radius.
const BACKDROP_BLUR: i32 = 60;

// ── Appearance (light / dark) ────────────────────────────────────────
// 0 = follow system (default), 1 = light, 2 = dark. Global because the waveform
// renderer (a separate view) needs to read it each frame too.
static APPEARANCE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// The stored Appearance preference (0=follow, 1=light, 2=dark).
fn appearance_pref() -> u8 {
    APPEARANCE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set the Appearance preference.
fn set_appearance_pref(v: u8) {
    APPEARANCE.store(v, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the UI should render dark right now — honouring the preference, or
/// the system's effective appearance when set to "follow".
pub fn is_dark_appearance() -> bool {
    match appearance_pref() {
        1 => false,
        2 => true,
        _ => MainThreadMarker::new()
            .map(|mtm| {
                let app = NSApplication::sharedApplication(mtm);
                app.effectiveAppearance()
                    .name()
                    .to_string()
                    .to_lowercase()
                    .contains("dark")
            })
            .unwrap_or(true),
    }
}

// ── Recent tracks (the `>>` dropdown) ────────────────────────────────
// Persisted in NSUserDefaults as newline-joined "volume\tspeed\tposition\tpath"
// lines, newest first, capped at 5. Each track reopens at the volume, speed, and
// playhead position you left it at — even across launches. (Older 2-/3-field
// lines still parse; the missing fields default.)
const RECENT_MAX: usize = 5;
const RECENT_KEY: &str = "WaveBrakeRecent";

#[derive(Clone)]
struct RecentEntry {
    path: PathBuf,
    volume: f32,
    speed: f32,
    position: f64,
}

fn recent_entries() -> Vec<RecentEntry> {
    let d = NSUserDefaults::standardUserDefaults();
    let Some(s) = d.stringForKey(&NSString::from_str(RECENT_KEY)) else {
        return Vec::new();
    };
    s.to_string()
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.splitn(4, '\t').collect();
            let (vol_s, speed_s, pos_s, path) = match parts.as_slice() {
                [v, sp, po, p] => (*v, *sp, *po, *p),
                [v, sp, p] => (*v, *sp, "0", *p),
                [v, p] => (*v, "1.0", "0", *p),
                _ => return None,
            };
            (!path.is_empty()).then(|| RecentEntry {
                path: PathBuf::from(path),
                volume: vol_s.parse().unwrap_or(1.0f32).clamp(0.0, 1.0),
                speed: speed_s.parse().unwrap_or(1.0f32).clamp(0.5, 2.0),
                position: pos_s.parse().unwrap_or(0.0f64).max(0.0),
            })
        })
        .collect()
}

fn save_recent_entries(entries: &[RecentEntry]) {
    let s = entries
        .iter()
        .map(|e| {
            format!(
                "{}\t{}\t{}\t{}",
                e.volume,
                e.speed,
                e.position,
                e.path.to_string_lossy()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let d = NSUserDefaults::standardUserDefaults();
    unsafe { d.setObject_forKey(Some(&NSString::from_str(&s)), &NSString::from_str(RECENT_KEY)) };
}

/// Record `path` as the most-recent track (keeping its remembered settings).
fn push_recent(path: &Path) {
    let mut e = recent_entries();
    let prior = e.iter().find(|en| en.path == path).cloned();
    e.retain(|en| en.path != path);
    e.insert(
        0,
        prior.unwrap_or(RecentEntry {
            path: path.to_path_buf(),
            volume: 1.0,
            speed: 1.0,
            position: 0.0,
        }),
    );
    e.truncate(RECENT_MAX);
    save_recent_entries(&e);
}

/// Look up a recent track's remembered settings (defaults if not present).
fn recent_settings(path: &Path) -> (f32, f32, f64) {
    recent_entries()
        .iter()
        .find(|en| en.path == path)
        .map(|en| (en.volume, en.speed, en.position))
        .unwrap_or((1.0, 1.0, 0.0))
}

/// Remember a per-track volume (no-op if the track isn't in the recent list).
fn set_recent_volume(path: &Path, vol: f32) {
    let mut e = recent_entries();
    if let Some(en) = e.iter_mut().find(|en| en.path == path) {
        en.volume = vol.clamp(0.0, 1.0);
        save_recent_entries(&e);
    }
}

/// Remember a per-track playhead position in seconds.
fn set_recent_position(path: &Path, pos: f64) {
    let mut e = recent_entries();
    if let Some(en) = e.iter_mut().find(|en| en.path == path) {
        en.position = pos.max(0.0);
        save_recent_entries(&e);
    }
}

/// Volume detent: a small dead-zone at the bottom so a slider snaps cleanly to
/// 0 (mute), and one at unity so it catches at 1.0.
fn volume_detent(v: f64) -> f64 {
    if v <= 0.03 {
        0.0
    } else if (v - 1.0).abs() <= 0.03 {
        1.0
    } else {
        v
    }
}

/// Remember a per-track playback speed (no-op if not in the recent list).
fn set_recent_speed(path: &Path, speed: f32) {
    let mut e = recent_entries();
    if let Some(en) = e.iter_mut().find(|en| en.path == path) {
        en.speed = speed.clamp(0.5, 2.0);
        save_recent_entries(&e);
    }
}

/// Squared pointer travel (points²) before an Option-press becomes a drag-out.
/// Keeps a plain Option-click from accidentally exporting + dragging a file.
const DRAG_THRESHOLD_SQ: f64 = 16.0;
/// Trim-grab hit zone, biased to the OUTSIDE of each bracket (that's where the
/// grips are drawn). Generous buffer on the outer side; tight on the inside so a
/// click just within the selection scrubs instead of grabbing the handle.
const HANDLE_HIT_OUT: f64 = 15.0;
const HANDLE_HIT_IN: f64 = 1.0;

/// Which trim grip the local x `x_pt` is over: 1 = in (left), 2 = out (right),
/// 0 = none. `in_x`/`out_x` are the drawn handle x positions.
fn trim_grip_at(x_pt: f64, in_x: f64, out_x: f64) -> u8 {
    let over_in = x_pt >= in_x - HANDLE_HIT_OUT && x_pt <= in_x + HANDLE_HIT_IN;
    let over_out = x_pt >= out_x - HANDLE_HIT_IN && x_pt <= out_x + HANDLE_HIT_OUT;
    if over_in && (!over_out || (x_pt - in_x).abs() <= (x_pt - out_x).abs()) {
        1
    } else if over_out {
        2
    } else {
        0
    }
}
/// MP3 bitrate for export — max-quality CBR (LAME's ceiling).
const EXPORT_KBPS: u16 = 320;

/// What the in-flight mouse gesture is doing. Set on `mouseDown`, dispatched on
/// `mouseDragged`, cleared on `mouseUp`.
#[derive(Clone, Copy, Default, PartialEq)]
enum DragMode {
    /// No gesture, or a click outside the waveform.
    #[default]
    Idle,
    /// Click/drag in the waveform body — moves the playhead.
    Scrub,
    /// Dragging the left bracket — moves the in-point.
    TrimIn,
    /// Dragging the right bracket — moves the out-point.
    TrimOut,
    /// Option held — a drag past the threshold exports + drags the selection out.
    PendingDragOut,
}

// ───────────────────────────── Panel ─────────────────────────────

#[derive(Default)]
struct PanelIvars {
    player: SharedPlayer,
    /// Filename label (top bar, bold, left of the share button), refreshed on
    /// the timer.
    name_label: RefCell<Option<Retained<NSTextField>>>,
    /// Album-art view (left of the content row). Shows the file's embedded cover
    /// art, or Apple's grey `music.note` placeholder tile when there is none.
    /// Updated when the source file changes.
    art_view: RefCell<Option<Retained<NSImageView>>>,
    /// Big centered "Time:" value (right of the art) — the bold `M:SS` next to
    /// the static "Time:" caption. Refreshed on the timer.
    time_value_label: RefCell<Option<Retained<NSTextField>>>,
    /// Dim secondary line under the big "Time:" value — the detected key/BPM
    /// (e.g. `96 BPM · A min`). Empty until the background analysis finishes, so
    /// it fades in a beat after open without ever delaying the window. Refreshed
    /// on the timer.
    info_label: RefCell<Option<Retained<NSTextField>>>,
    /// Master output-volume slider (right of the art). User-driven (pushes into
    /// the engine); held so it stays alive in the view hierarchy.
    volume_slider: RefCell<Option<Retained<NSSlider>>>,
    /// Current-time readout (bottom transport bar, left of the scrubber). Also
    /// carries the selection length once a trim is active. Refreshed on the timer.
    cur_time_label: RefCell<Option<Retained<NSTextField>>>,
    /// Total-duration readout (bottom transport bar, right). Refreshed on the
    /// timer.
    total_time_label: RefCell<Option<Retained<NSTextField>>>,
    /// The play/pause transport button — its SF-Symbol image is swapped between
    /// `play.fill` and `pause.fill` on the timer as the player state changes.
    play_button: RefCell<Option<Retained<NSButton>>>,
    /// Whether the play button currently shows `pause.fill` (i.e. last-known
    /// playing state). Lets `tick:` swap the symbol only on an actual change
    /// instead of rebuilding the image 30×/sec.
    showing_pause: Cell<bool>,
    /// Temp directory of the PREVIOUS drag-out, removed when the next drag
    /// starts (never in the completion handler — DAWs read the file async).
    last_drag_dir: RefCell<Option<PathBuf>>,
    /// Pointer location (window coords) at `mouseDown`; the drag-threshold
    /// anchor for the Option drag-out. `None` once consumed or the gesture ends.
    drag_anchor: Cell<Option<NSPoint>>,
    /// What the current mouse gesture is doing.
    drag_mode: Cell<DragMode>,
    /// The GPU waveform view, redrawn on the same timer. `None` only if Metal
    /// is unavailable, in which case the label HUD stands alone.
    waveform: RefCell<Option<Retained<WaveformView>>>,
    /// Live trim selection — shared with the waveform view, edited by the
    /// brackets. Lives here (not in `Player`) so playback state stays separate.
    trim: SharedTrim,
    /// Which trim handle the mouse is hovering (0/1/2) — shared with the waveform
    /// so it can highlight the grip. Set in `mouseMoved:`.
    hover: waveform::SharedHover,
    /// Fraction offset between the grabbed bracket edge and the cursor at
    /// mouse-down, kept through the drag so the handle stays under the cursor
    /// (the grip is drawn just outside the edge, so a raw map would jump).
    drag_offset: Cell<f64>,
    /// True while dragging the IN bracket paused playback: playback resumes from
    /// the new in-point on release. (Dragging in mid-play pauses for a clean
    /// preview, then continues from where the bracket landed.)
    drag_was_playing: Cell<bool>,
    /// Path of the loaded source file, for selection export / lossless trim.
    source_path: RefCell<Option<PathBuf>>,
    /// Snapshot of every content subview and its frame at the design size
    /// (575×309). On `windowDidResize:` each frame is scaled by the current
    /// width / 575 so the whole UI zooms proportionally with the window —
    /// Apple-style resize — instead of leaving fixed-size elements stranded.
    scaled_views: RefCell<Vec<(Retained<NSView>, NSRect)>>,
    /// The Settings window (⌘,), built lazily and reused. Holds the
    /// "default audio player" control.
    settings_panel: RefCell<Option<Retained<NSPanel>>>,
    /// Status line inside Settings, updated after a "make default" attempt.
    settings_status: RefCell<Option<Retained<NSTextField>>>,
    /// The "make default" button inside Settings, retitled to reflect state.
    settings_button: RefCell<Option<Retained<NSButton>>>,
    /// The two resume-mode radio checkboxes in Settings (continue / restart).
    /// Held so clicking one can deselect the other (they're mutually exclusive).
    resume_continue_check: RefCell<Option<Retained<NSButton>>>,
    resume_restart_check: RefCell<Option<Retained<NSButton>>>,
    /// Playback-speed popover (the `>>` control) and the live controls inside it:
    /// a rate slider, the "1.00×" readout, and the editable BPM field. Held so the
    /// slider and the field can keep each other (and the readout) in sync.
    speed_popover: RefCell<Option<Retained<NSPopover>>>,
    /// The `>>` button the dropdown is anchored to — kept so a live refresh (new
    /// song opened while it's showing) can re-present it in the same spot.
    speed_anchor: RefCell<Option<Retained<NSButton>>>,
    /// Export dropdown as an opaque popover (a native NSMenu is translucent and
    /// discolours the volume pill it overlaps). Held so its actions can close it.
    export_popover: RefCell<Option<Retained<NSPopover>>>,
    speed_slider: RefCell<Option<Retained<NSSlider>>>,
    speed_rate_label: RefCell<Option<Retained<NSTextField>>>,
    speed_bpm_field: RefCell<Option<Retained<NSTextField>>>,
    /// The "Revert" button in the speed popover — greyed out at 1× (nothing to
    /// revert), enabled once the speed moves.
    speed_reset: RefCell<Option<Retained<NSButton>>>,
    /// Recent-track paths currently shown in the `>>` dropdown, indexed by the
    /// row buttons'/sliders' tags so their actions know which track they mean.
    recent_paths: RefCell<Vec<PathBuf>>,
    /// The per-row volume sliders in the dropdown, same index order as
    /// `recent_paths` — so the MAIN volume slider can push a live update into
    /// the matching row (if the dropdown is open) without a full rebuild, the
    /// same way a dropdown row's slider already updates the main one.
    recent_volume_sliders: RefCell<Vec<Retained<NSSlider>>>,
    /// The vibrancy backdrop view — its material switches light/dark on an
    /// appearance change.
    vibrancy: RefCell<Option<Retained<NSVisualEffectView>>>,
    /// The charcoal/white tint over the frost — recoloured on appearance change.
    tint_view: RefCell<Option<Retained<NSView>>>,
    /// The volume + transport pills — recoloured on appearance change (light in
    /// dark mode, dark in light mode, like Apple's QL).
    pills: RefCell<Vec<Retained<NSView>>>,
    /// Background update check, polled on the tick timer (mirrors the decode /
    /// analysis poll pattern). `None` once consumed or if no check is running.
    update_check: RefCell<Option<mpsc::Receiver<Option<updater::UpdateInfo>>>>,
    /// The update found by the last check, if any — read by the "Update Now"
    /// alert action and the Settings "Check for Updates" button.
    pending_update: RefCell<Option<updater::UpdateInfo>>,
    /// Settings → update status line ("You're up to date" / "vX available").
    update_status: RefCell<Option<Retained<NSTextField>>>,
    /// In-flight "download + install the update" background job, polled on the
    /// tick timer. `Ok(())` means the swap-and-relaunch helper was started
    /// successfully (about to quit); `Err` carries a message for an alert.
    update_install: RefCell<Option<mpsc::Receiver<Result<(), String>>>>,
    /// The top-bar "Export" button — hidden (not just disabled) while a
    /// background export job runs, replaced by the status row below. A text
    /// swap to "Exporting…" truncated in the button's 78pt width, and an
    /// overlaid spinner read as sloppy — hence swapping the whole region out.
    export_button: RefCell<Option<Retained<NSButton>>>,
    /// The gear/settings button — hidden alongside `export_button` while
    /// exporting (see export_status_label).
    gear_button: RefCell<Option<Retained<NSButton>>>,
    /// Small indeterminate spinner in the export status row (see
    /// export_status_label) — shown only while a background job runs.
    export_spinner: RefCell<Option<Retained<NSProgressIndicator>>>,
    /// "Exporting MP3…" / "Replacing Original…" label next to the spinner —
    /// real context, not a bare spinner. Text is set from `run_export`'s own
    /// `kind` argument so it always names the actual format.
    export_status_label: RefCell<Option<Retained<NSTextField>>>,
    /// In-flight "Export as …" background job (MP3/WAV/AIFF/FLAC + lossless
    /// trim), polled on the tick timer. `Some(path)` on success (revealed in
    /// Finder); `None` if every candidate location failed (already logged).
    export_job: RefCell<Option<mpsc::Receiver<Option<PathBuf>>>>,
    /// In-flight "Replace Original" background job. On success the main thread
    /// still has to reload the player and reset the trim (AVFoundation/UI work
    /// that must stay on the main thread), so this carries the source path back
    /// instead of doing that from the background thread.
    replace_job: RefCell<Option<mpsc::Receiver<Result<PathBuf, String>>>>,
    /// REAL progress (0.0–1.0) of the in-flight export/replace job, shared with
    /// the background thread and polled every tick to drive the determinate
    /// progress bar. `None` when no job is running.
    export_progress: RefCell<Option<export::Progress>>,
}

/// Design (default) content size — the 1:1 Apple QL measurement. The window
/// always opens at this size and scales proportionally from it.
const DESIGN_W: f64 = 575.0;
#[allow(dead_code)]
const DESIGN_H: f64 = 309.0;
/// Height of the bottom transport pill (back/play/fwd, times, waveform, `>>`),
/// measured from y=0. Shared between layout (build_panel) and mouseDown (to
/// tell "click inside the pill" from "click anywhere else in the app" — the
/// tempo/recents dropdown closes on the latter, stays open on the former).
const BOTTOM_PILL_H: f64 = 56.0;

define_class!(
    // Non-activating panel. Borderless/utility panels default `canBecomeKey`
    // to `false`, which silently kills keyboard input — we override it.
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    #[name = "SkimPanel"]
    #[ivars = PanelIvars]
    struct SkimPanel;

    // Inherited from NSPanel, but the Rust-level `NSDraggingSource` bound needs
    // it stated explicitly.
    unsafe impl NSObjectProtocol for SkimPanel {}

    impl SkimPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            // A utility panel should never become the app's main window.
            false
        }

        // Closing the window (red X / Cmd+W) stops the audio. The panel is set
        // `releasedWhenClosed = false`, so this just hides it — the hidden agent
        // stays alive and a later open re-shows it — but the sound must not keep
        // playing once the user has dismissed the window.
        #[unsafe(method(close))]
        fn close(&self) {
            self.save_current_position(); // resume here next time
            if let Some(player) = self.ivars().player.borrow_mut().as_mut() {
                player.stop();
            }
            let _: () = unsafe { msg_send![super(self), close] };
        }

        // Transport: space toggles play/pause, left/right seek by SEEK_STEP.
        // Export: E / ⌘E writes the selection as MP3 (at the playback tempo, if
        // the speed was changed); ⇧E / ⇧⌘E losslessly trims it in the source
        // format, always at the original tempo. Handled before the player borrow
        // so the export path (which reads the player) can't re-borrow into a panic.
        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            // Escape or ⌘Q quits the app entirely (not just hide the window).
            if event.keyCode() == KEY_ESCAPE {
                NSApplication::sharedApplication(self.mtm()).terminate(None);
                return;
            }
            if let Some(chars) = event.charactersIgnoringModifiers() {
                if chars.to_string().eq_ignore_ascii_case("q")
                    && event.modifierFlags().contains(NSEventModifierFlags::Command)
                {
                    NSApplication::sharedApplication(self.mtm()).terminate(None);
                    return;
                }
                // ⌘, — toggle Settings (the macOS-standard Preferences shortcut).
                if chars.to_string() == ","
                    && event.modifierFlags().contains(NSEventModifierFlags::Command)
                {
                    self.toggle_settings();
                    return;
                }
                if chars.to_string().eq_ignore_ascii_case("e") {
                    if event.modifierFlags().contains(NSEventModifierFlags::Shift) {
                        self.export_selection_lossless();
                    } else {
                        self.export_selection_mp3();
                    }
                    return;
                }
            }

            let key_code = event.keyCode();
            let mut guard = self.ivars().player.borrow_mut();
            let Some(player) = guard.as_mut() else {
                return;
            };
            match key_code {
                KEY_SPACE => {
                    if player.is_playing() {
                        player.pause();
                    } else {
                        self.sync_play_range(player);
                        let _ = player.play();
                    }
                }
                KEY_LEFT => {
                    let t = (player.current_seconds() - SEEK_STEP).max(0.0);
                    let _ = player.seek_seconds(t);
                }
                KEY_RIGHT => {
                    let t = player.current_seconds() + SEEK_STEP;
                    let _ = player.seek_seconds(t);
                }
                _ => {}
            }
        }

        // ── Transport bar actions ────────────────────────────────────────
        // The bottom-bar buttons drive the same shared `Player` as the
        // keyboard. Each mirrors `keyDown:`: the AVFoundation calls inside are
        // synchronous and never pump the run loop, so holding the player borrow
        // across them can't re-enter. Every button sets `refusesFirstResponder`
        // = true, so the panel stays first responder and Spacebar/arrows live.

        /// `play.fill` / `pause.fill` — toggle playback (same as Spacebar).
        #[unsafe(method(togglePlay:))]
        fn toggle_play(&self, _sender: Option<&AnyObject>) {
            let mut guard = self.ivars().player.borrow_mut();
            if let Some(player) = guard.as_mut() {
                if player.is_playing() {
                    player.pause();
                } else {
                    self.sync_play_range(player);
                    let _ = player.play();
                }
            }
        }

        /// `gobackward.15` — jump back SKIP_STEP seconds.
        #[unsafe(method(skipBack:))]
        fn skip_back(&self, _sender: Option<&AnyObject>) {
            self.skip_by(-SKIP_STEP);
        }

        /// `goforward.15` — jump forward SKIP_STEP seconds.
        #[unsafe(method(skipFwd:))]
        fn skip_fwd(&self, _sender: Option<&AnyObject>) {
            self.skip_by(SKIP_STEP);
        }

        /// Playback-speed menu (`>>`) — pop the rate choices beneath the button.
        #[unsafe(method(speedMenu:))]
        fn speed_menu(&self, sender: &NSButton) {
            self.show_speed_menu(sender);
        }

        /// Speed popover — rate slider moved: set the playback rate from it.
        #[unsafe(method(setSpeedSlider:))]
        fn set_speed_slider(&self, sender: &NSSlider) {
            self.apply_speed(sender.doubleValue() as f32);
        }

        /// Speed popover — a BPM was typed: set rate = typed ÷ detected BPM. With
        /// no detected BPM (non-rhythmic track) the field is disabled, so this just
        /// restores the current value on a stray fire.
        #[unsafe(method(setSpeedBpm:))]
        fn set_speed_bpm(&self, sender: &NSTextField) {
            let cur = self
                .ivars()
                .player
                .borrow()
                .as_ref()
                .map(|p| p.rate())
                .unwrap_or(1.0);
            let typed: Option<f32> = sender.stringValue().to_string().trim().parse().ok();
            // The field re-emits its action on focus loss (e.g. the instant you
            // click Revert). If it still shows the CURRENT effective BPM, that's
            // not a real edit — do nothing, so we don't kick the time-pitch unit
            // with a rounding-off rate right before Revert sets 1× (that double
            // change is what glitched the audio).
            if let (Some(t), Some(det)) = (typed, self.detected_bpm()) {
                if (t - (det * cur).round()).abs() < 0.5 {
                    return;
                }
            }
            match (typed, self.detected_bpm()) {
                (Some(t), Some(det)) if t > 0.0 && det > 0.0 => self.apply_speed(t / det),
                _ => self.apply_speed(cur), // unparseable / unknown → revert display
            }
        }

        /// Speed popover — "1×" reset to normal speed.
        #[unsafe(method(resetSpeed:))]
        fn reset_speed(&self, _sender: &NSButton) {
            self.apply_speed(1.0);
        }

        /// Volume slider → engine master output volume. Mirrors into the
        /// dropdown's per-track memory and its live row slider (if open), the
        /// same way dragging a dropdown row's slider already updates this one.
        #[unsafe(method(setVolume:))]
        fn set_volume(&self, sender: &NSSlider) {
            let v = volume_detent(sender.doubleValue());
            sender.setDoubleValue(v);
            if let Some(player) = self.ivars().player.borrow().as_ref() {
                player.set_volume(v as f32);
            }
            if let Some(src) = self.source_path() {
                set_recent_volume(&src, v as f32);
                if let Some(idx) = self
                    .ivars()
                    .recent_paths
                    .borrow()
                    .iter()
                    .position(|p| p == &src)
                {
                    if let Some(row) = self.ivars().recent_volume_sliders.borrow().get(idx) {
                        row.setDoubleValue(v);
                    }
                }
            }
        }

        /// Dropdown → a recent-track row was clicked: load and play it.
        #[unsafe(method(playRecent:))]
        fn play_recent(&self, sender: &NSButton) {
            self.load_recent(sender.tag().max(0) as usize);
        }

        /// Dropdown → a recent track's volume slider moved: remember it (and apply
        /// live if that track is the one currently loaded).
        #[unsafe(method(setRecentVolume:))]
        fn set_recent_volume_action(&self, sender: &NSSlider) {
            let v = volume_detent(sender.doubleValue());
            sender.setDoubleValue(v);
            self.set_recent_volume_at(sender.tag().max(0) as usize, v as f32);
        }

        // ── Top-bar actions ──────────────────────────────────────────────
        // These hold no player borrow across their work (the export/replace
        // routines read the player themselves), mirroring the `E`-key path.

        /// Top-bar share button — reveal the source file in Finder (the share
        /// surface; `NSSharingServicePicker` isn't in objc2-app-kit 0.3).
        #[unsafe(method(shareClip:))]
        fn share_clip(&self, _sender: Option<&AnyObject>) {
            self.reveal_in_finder();
        }

        /// Top-bar "Export" pill — build the format/trim menu from the current
        /// trim state and pop it up beneath the button.
        #[unsafe(method(exportMenu:))]
        fn export_menu(&self, sender: &NSButton) {
            self.show_export_menu(sender);
        }

        /// Export-menu item — export the current selection (whole file when not
        /// trimmed) in the format encoded by the item's tag (0=MP3 1=WAV 2=AIFF
        /// 3=FLAC).
        #[unsafe(method(exportFormat:))]
        fn export_format(&self, sender: &NSButton) {
            let tag = sender.tag();
            self.close_export_popover();
            self.export_selection_format(tag);
        }

        /// Export-menu "Replace Original" — overwrite the source in place with the
        /// losslessly-trimmed selection. Destructive.
        #[unsafe(method(replaceOriginal:))]
        fn replace_original_action(&self, _sender: Option<&AnyObject>) {
            self.close_export_popover();
            self.replace_original();
        }

        /// Settings → "Make WaveBrake the default audio player": register WaveBrake as the
        /// system handler for the audio types, then reflect the result.
        #[unsafe(method(makeDefaultPlayer:))]
        fn make_default_player(&self, _sender: Option<&AnyObject>) {
            self.set_default_player();
        }

        /// Settings → resume-mode radios. The two checkboxes are mutually
        /// exclusive: picking either one sets the mode and re-syncs BOTH boxes
        /// (so a radio can't be left unchecked / both checked).
        #[unsafe(method(setResumeContinue:))]
        fn set_resume_continue(&self, _sender: &NSButton) {
            self.set_resume_mode(false);
        }

        #[unsafe(method(setResumeRestart:))]
        fn set_resume_restart(&self, _sender: &NSButton) {
            self.set_resume_mode(true);
        }

        /// Settings → Appearance popup: 0 = Follow System, 1 = Light, 2 = Dark.
        #[unsafe(method(setAppearanceMode:))]
        fn set_appearance_mode(&self, sender: &NSPopUpButton) {
            let idx = sender.indexOfSelectedItem().clamp(0, 2) as u8;
            set_appearance_pref(idx);
            self.apply_appearance();
        }

        /// Settings → "Check for Updates" button.
        #[unsafe(method(checkForUpdates:))]
        fn check_for_updates(&self, _sender: Option<&AnyObject>) {
            self.check_for_updates_now();
        }

        /// The top-bar settings cog — toggle the Settings window.
        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            self.toggle_settings();
        }

        /// Called by DragRegion's mouseDown: (the top-bar window-drag strip) —
        /// dragging the window from the top bar counts as "a click anywhere
        /// else in the app", so the tempo/recents dropdown closes for that too.
        #[unsafe(method(closeDropdownForTopBarDrag))]
        fn close_dropdown_for_top_bar_drag(&self) {
            self.close_dropdown_if_outside_pill(NSPoint::new(0.0, DESIGN_H)); // above the pill, always
        }

        // ── Mouse gesture map (trim is the only edit, by design):
        //   • drag a bracket handle      → move the trim in/out point
        //   • click / drag the body      → seek/scrub the playhead
        //   • Option(⌥)-drag             → export + drag the SELECTION out (DAW)
        // The mode is decided here and dispatched in `mouseDragged:`. ──
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let p = event.locationInWindow();
            self.ivars().drag_anchor.set(None);

            // Tempo/recents dropdown: close it on a click ANYWHERE else in the
            // app (top bar, art, Time/BPM) — but NOT on the bottom transport
            // pill itself, so scrubbing/trimming or hitting `>>` again while
            // it's open doesn't fight the dropdown's own close/re-open logic.
            self.close_dropdown_if_outside_pill(p);

            // Option-drag is the only drag-out gesture now; arm it (it fires past
            // a small threshold so a plain Option-click stays a click).
            if event.modifierFlags().contains(NSEventModifierFlags::Option) {
                self.ivars().drag_mode.set(DragMode::PendingDragOut);
                self.ivars().drag_anchor.set(Some(p));
                return;
            }

            // Only act inside the waveform; clicks elsewhere (HUD strip) do nothing.
            let frames = self.player_frames();
            if frames == 0 || !self.point_in_waveform(p) {
                self.ivars().drag_mode.set(DragMode::Idle);
                return;
            }
            self.ivars().trim.borrow_mut().sync(frames);

            let Some((x_pt, width_pt)) = self.waveform_metrics(p) else {
                self.ivars().drag_mode.set(DragMode::Idle);
                return;
            };
            if width_pt <= 0.0 {
                self.ivars().drag_mode.set(DragMode::Idle);
                return;
            }
            let frac = wave_frac(x_pt, width_pt);

            // Decide bracket-grab vs. body-scrub — the grab zone sits mostly
            // OUTSIDE each bracket (over the grip), so clicks inside the selection
            // scrub instead of grabbing.
            let (in_f, out_f) = self.ivars().trim.borrow().fractions();
            let in_x = wave_handle_x(in_f, width_pt);
            let out_x = wave_handle_x(out_f, width_pt);
            let mode = match trim_grip_at(x_pt, in_x, out_x) {
                1 => DragMode::TrimIn,
                2 => DragMode::TrimOut,
                _ => DragMode::Scrub,
            };
            self.ivars().drag_mode.set(mode);
            match mode {
                DragMode::Scrub => {
                    // Click-to-seek. Sync the play-range to the LIVE trim first,
                    // so the seek uses current bounds — otherwise a click inside a
                    // freshly-moved selection snaps back to the stale in-point
                    // instead of landing where you clicked.
                    if let Some(pl) = self.ivars().player.borrow_mut().as_mut() {
                        self.sync_play_range(pl);
                    }
                    self.seek_fraction(frac);
                }
                DragMode::TrimIn | DragMode::TrimOut => {
                    // Keep the cursor's offset from the bracket edge so the handle
                    // doesn't jump to the cursor; light up that grip.
                    let handle = if mode == DragMode::TrimIn { in_f } else { out_f } as f64;
                    self.ivars().drag_offset.set(handle - frac);
                    self.ivars()
                        .hover
                        .set(if mode == DragMode::TrimIn { 1 } else { 2 });
                    // Grabbing the IN bracket mid-play: pause for a clean preview;
                    // playback resumes from the new in-point on release (mouseUp).
                    if mode == DragMode::TrimIn {
                        if let Some(pl) = self.ivars().player.borrow_mut().as_mut() {
                            if pl.is_playing() {
                                pl.pause();
                                self.ivars().drag_was_playing.set(true);
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            match self.ivars().drag_mode.get() {
                DragMode::PendingDragOut => {
                    let Some(anchor) = self.ivars().drag_anchor.get() else {
                        return;
                    };
                    let p = event.locationInWindow();
                    let (dx, dy) = (p.x - anchor.x, p.y - anchor.y);
                    if dx * dx + dy * dy < DRAG_THRESHOLD_SQ {
                        return; // not far enough to be a drag yet
                    }
                    // Consume the gesture so exactly one session starts.
                    self.ivars().drag_anchor.set(None);
                    self.ivars().drag_mode.set(DragMode::Idle);
                    self.start_selection_drag(event);
                }
                DragMode::Scrub => {
                    if let Some((x_pt, width_pt)) = self.waveform_metrics(event.locationInWindow()) {
                        if width_pt > 0.0 {
                            self.seek_fraction(wave_frac(x_pt, width_pt));
                        }
                    }
                }
                mode @ (DragMode::TrimIn | DragMode::TrimOut) => {
                    let frames = self.player_frames();
                    if let Some((x_pt, width_pt)) = self.waveform_metrics(event.locationInWindow()) {
                        if width_pt > 0.0 {
                            // Apply the grab offset so the grip tracks the cursor.
                            let target = wave_frac(x_pt, width_pt) + self.ivars().drag_offset.get();
                            self.apply_trim_drag(mode, target.clamp(0.0, 1.0), frames);
                            self.ivars()
                                .hover
                                .set(if mode == DragMode::TrimIn { 1 } else { 2 });
                        }
                    }
                }
                DragMode::Idle => {}
            }
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _event: &NSEvent) {
            self.ivars().drag_anchor.set(None);
            self.ivars().drag_mode.set(DragMode::Idle);
            // Dragging the IN bracket paused playback — resume from the new
            // in-point where the bracket landed ("continue playing there").
            if self.ivars().drag_was_playing.replace(false) {
                let in_f = self.ivars().trim.borrow().fractions().0 as f64;
                if let Some(pl) = self.ivars().player.borrow_mut().as_mut() {
                    let dur = pl.duration_seconds();
                    if dur > 0.0 {
                        self.sync_play_range(pl);
                        let _ = pl.seek_seconds(in_f * dur);
                    }
                }
            }
        }

        // Hover detection — light up the trim grip the pointer is over (0 none,
        // 1 in/left, 2 out/right). Shared with the waveform via `hover`.
        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            let p = event.locationInWindow();
            let h = if self.point_in_waveform(p) {
                match self.waveform_metrics(p) {
                    Some((x_pt, width_pt)) if width_pt > 0.0 => {
                        let (in_f, out_f) = self.ivars().trim.borrow().fractions();
                        let in_x = wave_handle_x(in_f, width_pt);
                        let out_x = wave_handle_x(out_f, width_pt);
                        trim_grip_at(x_pt, in_x, out_x)
                    }
                    _ => 0,
                }
            } else {
                0
            };
            self.ivars().hover.set(h);
        }

        // Refresh the transport HUD and repaint the waveform ~30×/sec. The
        // continuous repaint also covers the non-activating-panel first-frame
        // drop (wgpu#9430-class): frame 0 may be lost, frame 1 lands next tick.
        #[unsafe(method(tick:))]
        fn tick(&self, _timer: &NSTimer) {
            // Poll the background update check (started at launch) — fires once,
            // then the receiver is dropped so this is a no-op every tick after.
            let update_result = self
                .ivars()
                .update_check
                .borrow()
                .as_ref()
                .and_then(|rx| rx.try_recv().ok());
            if let Some(found) = update_result {
                *self.ivars().update_check.borrow_mut() = None; // stop polling
                match found {
                    Some(info) => {
                        *self.ivars().pending_update.borrow_mut() = Some(info.clone());
                        if let Some(s) = self.ivars().update_status.borrow().as_ref() {
                            s.setStringValue(&NSString::from_str(&format!(
                                "{} is available.",
                                info.version
                            )));
                        }
                        self.show_update_alert(&info);
                    }
                    None => {
                        if let Some(s) = self.ivars().update_status.borrow().as_ref() {
                            s.setStringValue(&NSString::from_str(&format!(
                                "You're up to date (v{}).",
                                env!("CARGO_PKG_VERSION")
                            )));
                        }
                    }
                }
            }
            // Poll an in-flight download+install job.
            let install_result = self
                .ivars()
                .update_install
                .borrow()
                .as_ref()
                .and_then(|rx| rx.try_recv().ok());
            if let Some(result) = install_result {
                *self.ivars().update_install.borrow_mut() = None;
                match result {
                    // The swap-and-relaunch helper is armed and waiting for us to
                    // exit — quitting now hands off cleanly.
                    Ok(()) => NSApplication::sharedApplication(self.mtm()).terminate(None),
                    Err(e) => self.show_update_error(&e),
                }
            }

            // Drive the REAL determinate progress bar every tick while an
            // export/replace job is in flight — `export_progress` is updated by
            // the background thread with genuine frames-encoded/bytes-written
            // fractions (see export.rs's `Progress`), not a fake animation.
            if let Some(progress) = self.ivars().export_progress.borrow().as_ref() {
                if let Some(bar) = self.ivars().export_spinner.borrow().as_ref() {
                    bar.setDoubleValue(progress.get());
                }
            }

            // Poll an in-flight "Export as …" job (see run_export).
            let export_result = self
                .ivars()
                .export_job
                .borrow()
                .as_ref()
                .and_then(|rx| rx.try_recv().ok());
            if let Some(result) = export_result {
                *self.ivars().export_job.borrow_mut() = None;
                *self.ivars().export_progress.borrow_mut() = None;
                self.set_export_busy(None);
                // Reveal it in Finder so the export is visibly confirmed and its
                // location (next to the original) is obvious. `None` means every
                // candidate location failed — already logged in the thread.
                if let Some(path) = result {
                    reveal_path_in_finder(&path);
                }
            }

            // Poll an in-flight "Replace Original" job (see replace_original).
            // Unlike a plain export, success still needs main-thread follow-up:
            // reload the player with the now-trimmed file and drop the selection
            // back to whole (both touch live AVFoundation/UI state).
            let replace_result = self
                .ivars()
                .replace_job
                .borrow()
                .as_ref()
                .and_then(|rx| rx.try_recv().ok());
            if let Some(result) = replace_result {
                *self.ivars().replace_job.borrow_mut() = None;
                *self.ivars().export_progress.borrow_mut() = None;
                self.set_export_busy(None);
                match result {
                    Ok(src) => {
                        eprintln!("[skim] replaced original → {}", src.display());
                        if let Some(player) = self.ivars().player.borrow_mut().as_mut() {
                            player.open(&src);
                        }
                        self.reset_trim_whole();
                    }
                    Err(e) => eprintln!("[skim] replace: {e}"),
                }
            }

            // Finalize any background decode that finished since the last tick
            // (wire engine + buffer, start playback), and detect end-of-playback
            // so Spacebar restarts a drained clip. Scoped so this mutable player
            // borrow is released before the HUD/waveform read it again — and the
            // only AVFoundation calls inside (engine start / node stop) are
            // synchronous and never pump the run loop, so the timer can't re-enter.
            if let Some(player) = self.ivars().player.borrow_mut().as_mut() {
                player.poll_decode();
                player.poll_playback_end();
                player.poll_analysis();
                // Enforce the LIVE trim out-point: if the out-bracket was dragged
                // inward while playing, halt at the new out (poll_playback_end only
                // knows the scheduled buffer's original end).
                if player.is_playing() {
                    let dur = player.duration_seconds();
                    let trim = self.ivars().trim.borrow();
                    if dur > 0.0 && !trim.is_whole() {
                        let frames = player.frame_count();
                        let (in_f, out_f) = trim.fractions();
                        let out_s = out_f as f64 * dur;
                        if player.current_seconds() >= out_s {
                            let in_frame = (in_f as f64 * frames as f64) as u64;
                            player.stop_at_trim(in_frame, out_s);
                        }
                    }
                }
            }

            // Build HUD strings in their own scope so the player borrow is
            // released before the waveform redraw (which borrows it again).
            // `cur` is the bottom-bar current time (plus selection length once
            // trimmed); `total` is the duration; `time_val` is the big centered
            // "Time:" value (bare M:SS); `playing` drives the play/pause glyph.
            let (name, cur, total, time_val, playing) = match self.ivars().player.borrow().as_ref() {
                // Still decoding (or the decode failed) — show a loading/error
                // line in the current-time field; transport times aren't
                // meaningful yet, so the total reads blank.
                Some(p) if p.is_loading() || p.error().is_some() => {
                    let status = match p.error() {
                        Some(e) => format!("decode failed: {e}"),
                        None => "Loading…".to_string(),
                    };
                    (
                        p.name().unwrap_or("WaveBrake").to_string(),
                        status,
                        String::new(),
                        "0:00".to_string(),
                        false,
                    )
                }
                Some(p) => {
                    // Bottom-bar current time stays just the elapsed time; the
                    // big "Time:" value shows the FULL duration (like Apple's QL).
                    // The RIGHT-hand transport time shows the SELECTION's length
                    // once trimmed (what you'd export), else the full duration.
                    let dur = p.duration_seconds();
                    let sel = {
                        let trim = self.ivars().trim.borrow();
                        if trim.is_whole() {
                            dur
                        } else {
                            let (in_f, out_f) = trim.fractions();
                            ((out_f - in_f) as f64 * dur).max(0.0)
                        }
                    };
                    (
                        p.name().unwrap_or("Untitled").to_string(),
                        fmt_time(p.current_seconds()),
                        fmt_time(sel),
                        fmt_time(dur),
                        p.is_playing(),
                    )
                }
                None => (
                    "WaveBrake".to_string(),
                    "Open an audio file".to_string(),
                    String::new(),
                    "0:00".to_string(),
                    false,
                ),
            };
            if let Some(label) = self.ivars().name_label.borrow().as_ref() {
                label.setStringValue(&NSString::from_str(&name));
            }
            if let Some(label) = self.ivars().cur_time_label.borrow().as_ref() {
                label.setStringValue(&NSString::from_str(&cur));
            }
            if let Some(label) = self.ivars().total_time_label.borrow().as_ref() {
                label.setStringValue(&NSString::from_str(&total));
            }
            if let Some(label) = self.ivars().time_value_label.borrow().as_ref() {
                label.setStringValue(&NSString::from_str(&time_val));
            }
            // Detected key/BPM (empty until the background analysis finishes). The
            // BPM is scaled by the current playback rate so it tracks the speed
            // slider live (e.g. 95 BPM at 1.2× shows 114 BPM).
            let info_str = match self.ivars().player.borrow().as_ref() {
                Some(p) => p
                    .track_info()
                    .map(|ti| format_track_info_scaled(ti, p.rate()))
                    .unwrap_or_default(),
                None => String::new(),
            };
            if let Some(label) = self.ivars().info_label.borrow().as_ref() {
                label.setStringValue(&NSString::from_str(&info_str));
            }
            // Key/BPM analysis often finishes AFTER the speed popover was built
            // (e.g. right after a recents switch), which left its BPM field stuck
            // on "—" and disabled. Keep it in step — but never while the user is
            // typing in it (a live field editor means an edit is in progress).
            self.sync_bpm_field();
            // Swap the play/pause symbol only when the state actually flips —
            // building the SF-Symbol image every frame would be wasteful.
            if playing != self.ivars().showing_pause.get() {
                if let Some(button) = self.ivars().play_button.borrow().as_ref() {
                    let sym = if playing { "pause.fill" } else { "play.fill" };
                    if let Some(img) = symbol_image(sym, PLAY_SYMBOL_PT) {
                        button.setImage(Some(&img));
                    }
                }
                self.ivars().showing_pause.set(playing);
            }
            if let Some(waveform) = self.ivars().waveform.borrow().as_ref() {
                waveform.redraw();
            }
        }
    }

    // The panel is its own drag source. External (out-of-app) drags MUST
    // advertise `.copy`, or the DAW silently refuses the drop.
    unsafe impl NSDraggingSource for SkimPanel {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn dragging_session_source_operation_mask(
            &self,
            _session: &NSDraggingSession,
            _context: NSDraggingContext,
        ) -> NSDragOperation {
            // `.copy` for every context — and crucially for `OutsideApplication`
            // (`forLocal: false`), which is the one the DAW evaluates.
            NSDragOperation::Copy
        }
    }

    // Resize delegate — the panel is its own delegate (set at build).
    unsafe impl NSWindowDelegate for SkimPanel {
        // Proportional resize (Apple-style): scale every content subview from its
        // design frame by the current width / DESIGN_W so the whole UI zooms with
        // the window as one. The content aspect ratio is locked at build, so
        // width and height scale together and nothing distorts.
        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _n: &NSNotification) {
            let Some(content) = self.contentView() else {
                return;
            };
            let scale = content.bounds().size.width / DESIGN_W;
            for (view, df) in self.ivars().scaled_views.borrow().iter() {
                view.setFrame(NSRect::new(
                    NSPoint::new(df.origin.x * scale, df.origin.y * scale),
                    NSSize::new(df.size.width * scale, df.size.height * scale),
                ));
            }
        }
    }
);

impl SkimPanel {
    // ── Geometry / transport helpers ─────────────────────────────────

    /// Jump the playhead by `delta` seconds, clamped within the clip (so a 15s
    /// jump on a short file lands at an edge instead of overshooting and
    /// restarting), then resume from there.
    fn skip_by(&self, delta: f64) {
        let mut guard = self.ivars().player.borrow_mut();
        if let Some(player) = guard.as_mut() {
            let dur = player.duration_seconds();
            if dur <= 0.05 {
                return;
            }
            // Preserve the play/pause state — skipping while paused must NOT start
            // playback (seek_seconds resumes, so re-pause if we were paused).
            let was_playing = player.is_playing();
            let t = (player.current_seconds() + delta).clamp(0.0, (dur - 0.1).max(0.0));
            let _ = player.seek_seconds(t);
            if !was_playing {
                player.pause();
            }
        }
    }

    /// Pop the playback-speed menu beneath the `>>` button — QuickTime's rate
    /// choices, with the active rate ticked.
    fn show_speed_menu(&self, button: &NSButton) {
        // Toggle: a second click on the `>>` control dismisses an open popover.
        if let Some(pop) = self.ivars().speed_popover.borrow().as_ref() {
            if pop.isShown() {
                unsafe { pop.performClose(None) };
                return;
            }
        }
        self.present_dropdown(button, true);
    }

    /// Rebuild the `>>` dropdown in place if it's currently open — so opening a
    /// new song updates the recent list live instead of showing a stale one.
    fn refresh_dropdown(&self) {
        let shown = self
            .ivars()
            .speed_popover
            .borrow()
            .as_ref()
            .map_or(false, |p| p.isShown());
        if !shown {
            return;
        }
        let Some(btn) = self.ivars().speed_anchor.borrow().clone() else {
            return;
        };
        // Close the old one without animation, then re-present (fresh recents).
        if let Some(p) = self.ivars().speed_popover.borrow().as_ref() {
            p.setAnimates(false);
            unsafe { p.performClose(None) };
        }
        self.present_dropdown(&btn, false);
    }

    /// Close the tempo/recents dropdown if it's open and `p` (window/content
    /// coords) falls OUTSIDE the bottom transport pill — a click anywhere else
    /// in the app dismisses it, but scrubbing/trimming/`>>` inside the pill
    /// doesn't fight the dropdown's own open state. No-op if it's not showing.
    fn close_dropdown_if_outside_pill(&self, p: NSPoint) {
        if p.y >= BOTTOM_PILL_H {
            if let Some(pop) = self.ivars().speed_popover.borrow().as_ref() {
                if pop.isShown() {
                    unsafe { pop.performClose(None) };
                }
            }
        }
    }

    /// Build + show the dropdown anchored to `button`. `animate` is false for a
    /// live refresh so the list swaps in place without a re-open flourish.
    fn present_dropdown(&self, button: &NSButton, animate: bool) {
        let mtm = self.mtm();
        *self.ivars().speed_anchor.borrow_mut() = Some(button.retain());
        let cur = self
            .ivars()
            .player
            .borrow()
            .as_ref()
            .map(|p| p.rate())
            .unwrap_or(1.0);

        // The dropdown has two stacked sections: a Playback-Speed panel on top
        // (rate slider + live "1.00×" readout + editable BPM + Revert) and a
        // Recent-tracks mini-player below (up to 5 rows, each a clickable name +
        // its own remembered volume slider). Layout is bottom-up (y=0 at bottom):
        // the recent rows fill the lower band, the speed panel sits above them.
        let recent = recent_entries();
        *self.ivars().recent_paths.borrow_mut() = recent.iter().map(|e| e.path.clone()).collect();
        self.ivars().recent_volume_sliders.borrow_mut().clear();
        let n = recent.len();

        let cw = 328.0_f64;
        let speed_h = 116.0_f64;
        let (row_h, hdr_h) = (34.0_f64, 28.0_f64);
        let recent_h = if n == 0 { 0.0 } else { 10.0 + hdr_h + n as f64 * row_h };
        let ch = speed_h + recent_h;
        let sb = recent_h; // boundary: top of the recent band / bottom of speed

        let view = NSView::new(mtm);
        view.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(cw, ch)));

        // ── Speed panel (top) ──────────────────────────────────────────
        let title = make_hud_label(mtm);
        title.setStringValue(&NSString::from_str("Playback Speed"));
        title.setFont(Some(&NSFont::systemFontOfSize_weight(12.5, 0.4)));
        title.setTextColor(Some(&NSColor::labelColor()));
        title.setFrame(NSRect::new(NSPoint::new(16.0, ch - 32.0), NSSize::new(150.0, 18.0)));
        view.addSubview(&title);

        let rate_label = make_hud_label(mtm);
        rate_label.setStringValue(&NSString::from_str(&format!("{cur:.2}×")));
        rate_label.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(12.5, 0.3)));
        rate_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        rate_label.setAlignment(NSTextAlignment::Right);
        rate_label.setFrame(NSRect::new(NSPoint::new(cw - 16.0 - 70.0, ch - 32.0), NSSize::new(70.0, 18.0)));
        view.addSubview(&rate_label);

        let slider = unsafe {
            NSSlider::sliderWithValue_minValue_maxValue_target_action(
                cur as f64,
                0.5,
                2.0,
                Some(self),
                Some(sel!(setSpeedSlider:)),
                mtm,
            )
        };
        slider.setRefusesFirstResponder(true);
        slider.setFrame(NSRect::new(NSPoint::new(16.0, ch - 60.0), NSSize::new(cw - 32.0, 20.0)));
        view.addSubview(&slider);

        let bpm_cap = make_hud_label(mtm);
        bpm_cap.setStringValue(&NSString::from_str("BPM"));
        bpm_cap.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, 0.0)));
        bpm_cap.setTextColor(Some(&NSColor::secondaryLabelColor()));
        bpm_cap.setFrame(NSRect::new(NSPoint::new(16.0, sb + 16.0), NSSize::new(40.0, 20.0)));
        view.addSubview(&bpm_cap);

        let bpm_field = NSTextField::new(mtm);
        bpm_field.setEditable(true);
        bpm_field.setSelectable(true);
        bpm_field.setBezeled(true);
        bpm_field.setDrawsBackground(true);
        bpm_field.setAlignment(NSTextAlignment::Center);
        bpm_field.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(12.5, 0.3)));
        bpm_field.setStringValue(&NSString::from_str(&self.bpm_display(cur)));
        bpm_field.setEnabled(self.detected_bpm().is_some());
        unsafe {
            bpm_field.setTarget(Some(self));
            bpm_field.setAction(Some(sel!(setSpeedBpm:)));
        }
        bpm_field.setFrame(NSRect::new(NSPoint::new(56.0, sb + 14.0), NSSize::new(78.0, 24.0)));
        view.addSubview(&bpm_field);

        // A "Revert" button (→ 1× normal speed) on the right of the BPM row.
        let reset = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Revert"),
                Some(self),
                Some(sel!(resetSpeed:)),
                mtm,
            )
        };
        reset.setBezelStyle(NSBezelStyle::Push);
        reset.setRefusesFirstResponder(true);
        // Greyed out at normal speed — nothing to revert until the tempo moves.
        reset.setEnabled((cur - 1.0).abs() > 0.005);
        let rw = 66.0;
        reset.setFrame(NSRect::new(NSPoint::new(cw - 16.0 - rw, sb + 12.0), NSSize::new(rw, 26.0)));
        view.addSubview(&reset);
        *self.ivars().speed_reset.borrow_mut() = Some(reset);

        *self.ivars().speed_slider.borrow_mut() = Some(slider);
        *self.ivars().speed_rate_label.borrow_mut() = Some(rate_label);
        *self.ivars().speed_bpm_field.borrow_mut() = Some(bpm_field);

        // ── Recent tracks (bottom) ─────────────────────────────────────
        if n > 0 {
            // Hairline separator between the two sections.
            let sep = NSView::new(mtm);
            sep.setWantsLayer(true);
            sep.setFrame(NSRect::new(NSPoint::new(16.0, sb - 1.0), NSSize::new(cw - 32.0, 1.0)));
            if let Some(l) = sep.layer() {
                l.setBackgroundColor(Some(&NSColor::separatorColor().CGColor()));
            }
            view.addSubview(&sep);

            let hdr = make_hud_label(mtm);
            hdr.setStringValue(&NSString::from_str("Recent"));
            hdr.setFont(Some(&NSFont::systemFontOfSize_weight(11.0, 0.4)));
            hdr.setTextColor(Some(&NSColor::secondaryLabelColor()));
            hdr.setFrame(NSRect::new(NSPoint::new(16.0, sb - 22.0), NSSize::new(150.0, 16.0)));
            view.addSubview(&hdr);

            let (vol_w, spk_w, spk_gap) = (84.0_f64, 15.0_f64, 6.0_f64);
            let spk_x = cw - 14.0 - spk_w;
            let slider_x = spk_x - spk_gap - vol_w;
            let cur_src = self.source_path();
            for (i, entry) in recent.iter().enumerate() {
                let (path, vol) = (&entry.path, entry.volume);
                let y = recent_h - hdr_h - (i as f64 + 1.0) * row_h;
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("audio")
                    .to_string();

                // Every row plays on click, but the ▶ glyph only marks the
                // track that's actually loaded right now — the others get
                // matching indentation (no arrow) so the names still align.
                let is_cur = cur_src.as_deref() == Some(path.as_path());
                let marker = if is_cur { "▶" } else { " " };
                let btn: Retained<HoverButton> = unsafe { msg_send![HoverButton::alloc(mtm), init] };
                btn.setTitle(&NSString::from_str(&format!("   {marker}  {name}")));
                unsafe {
                    btn.setTarget(Some(self));
                    btn.setAction(Some(sel!(playRecent:)));
                }
                btn.setBordered(false);
                btn.setTag(i as isize);
                btn.setRefusesFirstResponder(true);
                btn.setAlignment(NSTextAlignment::Left);
                btn.setFont(Some(&NSFont::systemFontOfSize_weight(12.5, 0.0)));
                btn.setContentTintColor(Some(&NSColor::labelColor()));
                btn.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
                btn.setFrame(NSRect::new(
                    NSPoint::new(10.0, y + 3.0),
                    NSSize::new((slider_x - 18.0).max(40.0), row_h - 6.0),
                ));
                view.addSubview(&btn);

                // Per-track volume slider.
                let vs = unsafe {
                    NSSlider::sliderWithValue_minValue_maxValue_target_action(
                        vol as f64,
                        0.0,
                        1.0,
                        Some(self),
                        Some(sel!(setRecentVolume:)),
                        mtm,
                    )
                };
                vs.setRefusesFirstResponder(true);
                vs.setTrackFillColor(Some(&NSColor::colorWithWhite_alpha(0.95, 1.0)));
                vs.setTag(i as isize);
                vs.setFrame(NSRect::new(
                    NSPoint::new(slider_x, y + (row_h - 18.0) / 2.0),
                    NSSize::new(vol_w, 18.0),
                ));
                view.addSubview(&vs);
                self.ivars().recent_volume_sliders.borrow_mut().push(vs);

                // Speaker glyph to the RIGHT of the slider (like the main volume
                // pill), so each recent row reads as a volume control.
                let spk_img =
                    symbol_image("speaker.wave.2.fill", 11.0).unwrap_or_else(NSImage::new);
                let spk = NSImageView::imageViewWithImage(&spk_img, mtm);
                spk.setImageScaling(NSImageScaling::ScaleProportionallyDown);
                spk.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
                spk.setFrame(NSRect::new(
                    NSPoint::new(spk_x, y + (row_h - 15.0) / 2.0),
                    NSSize::new(spk_w, 15.0),
                ));
                view.addSubview(&spk);
            }
        }

        let vc = NSViewController::new(mtm);
        vc.setView(&view);
        let pop = NSPopover::new(mtm);
        {
            pop.setContentViewController(Some(&vc));
            pop.setContentSize(NSSize::new(cw, ch));
            pop.setAnimates(animate);
            // ApplicationDefined: it stays open until the `>>` is clicked again
            // (the toggle at the top of this fn closes it) — outside clicks don't
            // dismiss it, so you can scrub / pick recents without it vanishing.
            pop.setBehavior(NSPopoverBehavior::ApplicationDefined);
            pop.setAppearance(Some(&self.effectiveAppearance()));
            pop.showRelativeToRect_ofView_preferredEdge(
                button.bounds(),
                button,
                objc2_foundation::NSRectEdge::MaxX, // open to the RIGHT of the button
            );
        }
        // Clear the auto-focus the popover puts on the editable BPM field.
        // Otherwise the first click on a button (Revert) is swallowed just ending
        // the field's editing instead of firing the button. The user can click the
        // field to type; buttons then respond on the first click.
        if let Some(win) = view.window() {
            win.makeFirstResponder(None);
        }
        *self.ivars().speed_popover.borrow_mut() = Some(pop);
    }

    /// The detected BPM of the loaded track, if analysis found one.
    fn detected_bpm(&self) -> Option<f32> {
        self.ivars()
            .player
            .borrow()
            .as_ref()
            .and_then(|p| p.track_info().and_then(|ti| ti.bpm))
    }

    /// Bring the speed popover's BPM field (text + enabled) in line with the
    /// current detected BPM and rate. No-op while the field is being edited or
    /// when nothing changed, so it is cheap to call from the panel tick.
    fn sync_bpm_field(&self) {
        let rate = self
            .ivars()
            .player
            .borrow()
            .as_ref()
            .map(|p| p.rate())
            .unwrap_or(1.0);
        let want = self.bpm_display(rate);
        let enabled = self.detected_bpm().is_some();
        if let Some(f) = self.ivars().speed_bpm_field.borrow().as_ref() {
            if f.currentEditor().is_some() {
                return;
            }
            if f.stringValue().to_string() != want {
                f.setStringValue(&NSString::from_str(&want));
            }
            if f.isEnabled() != enabled {
                f.setEnabled(enabled);
            }
        }
    }

    /// BPM text for the popover field = detected BPM × `rate`, or "—" if unknown.
    fn bpm_display(&self, rate: f32) -> String {
        match self.detected_bpm() {
            Some(b) => format!("{}", (b * rate).round() as i32),
            None => "—".to_string(),
        }
    }

    /// Apply a playback rate (clamped 0.5×–2×) and re-sync the popover controls
    /// (slider, "1.00×" readout, BPM field). The live "Time:" key/BPM line picks
    /// up the new rate on the next tick.
    fn apply_speed(&self, rate: f32) {
        let rate = rate.clamp(0.5, 2.0);
        // Only touch the time-pitch unit when the rate actually changes. The BPM
        // field re-emits its action on focus loss (e.g. right before Revert fires),
        // which would otherwise re-apply the same rate — two rapid changes glitch
        // the audio. Skipping the no-op keeps Revert a single clean change to 1×.
        let changed = {
            let g = self.ivars().player.borrow();
            g.as_ref().map_or(true, |p| (p.rate() - rate).abs() > 0.001)
        };
        if changed {
            if let Some(p) = self.ivars().player.borrow_mut().as_mut() {
                p.set_rate(rate);
            }
        }
        if let Some(s) = self.ivars().speed_slider.borrow().as_ref() {
            s.setDoubleValue(rate as f64);
        }
        if let Some(l) = self.ivars().speed_rate_label.borrow().as_ref() {
            l.setStringValue(&NSString::from_str(&format!("{rate:.2}×")));
        }
        let bpm = self.bpm_display(rate);
        if let Some(f) = self.ivars().speed_bpm_field.borrow().as_ref() {
            f.setStringValue(&NSString::from_str(&bpm));
        }
        // Revert is only meaningful away from 1× — grey it out at normal speed.
        if let Some(r) = self.ivars().speed_reset.borrow().as_ref() {
            r.setEnabled((rate - 1.0).abs() > 0.005);
        }
        // Remember this speed for the current track (per-recent, like volume).
        if let Some(src) = self.source_path() {
            set_recent_speed(&src, rate);
        }
    }

    /// Dropdown → load and play a recent track by row index, applying its
    /// remembered volume, speed, and playhead position. Leaves the dropdown open.
    fn load_recent(&self, idx: usize) {
        let Some(path) = self.ivars().recent_paths.borrow().get(idx).cloned() else {
            return;
        };
        // Same track already loaded → nothing to do (don't restart it).
        if self.source_path().as_deref() == Some(path.as_path()) {
            return;
        }
        // Save where we left off in the OUTGOING track before switching.
        self.save_current_position();

        play_into(&self.ivars().player, &path);
        self.set_source_path(&path);
        self.set_album_art(&path);
        // Deliberately NOT push_recent here — the track is already in the list
        // (that's where this click came from). Reordering it to the top would
        // yank the row out from under the cursor mid-click; the list only
        // reorders when a genuinely new file is opened (see open_path).

        let (vol, speed, pos) = recent_settings(&path);
        if let Some(pl) = self.ivars().player.borrow_mut().as_mut() {
            pl.set_volume(vol);
            // The decode is async — record the resume position so playback starts
            // there once it's ready (an immediate seek would race the decode).
            pl.set_start_position(pos);
        }
        if let Some(s) = self.ivars().volume_slider.borrow().as_ref() {
            s.setDoubleValue(vol as f64);
        }
        // apply_speed sets the rate AND refreshes the dropdown speed controls.
        self.apply_speed(speed);
        // Rebuild in place so the ▶ marker moves to the row that's now actually
        // loaded — the list order itself is untouched (see the note above).
        self.refresh_dropdown();
    }

    /// Persist the current track's playhead position (for resume-where-you-left-off).
    fn save_current_position(&self) {
        if let Some(src) = self.source_path() {
            let pos = self
                .ivars()
                .player
                .borrow()
                .as_ref()
                .map(|p| p.current_seconds())
                .unwrap_or(0.0);
            set_recent_position(&src, pos);
        }
    }

    /// Dropdown → remember a recent track's volume; apply live if it's current.
    fn set_recent_volume_at(&self, idx: usize, vol: f32) {
        let Some(path) = self.ivars().recent_paths.borrow().get(idx).cloned() else {
            return;
        };
        set_recent_volume(&path, vol);
        if self.source_path().as_deref() == Some(path.as_path()) {
            if let Some(pl) = self.ivars().player.borrow().as_ref() {
                pl.set_volume(vol);
            }
            if let Some(s) = self.ivars().volume_slider.borrow().as_ref() {
                s.setDoubleValue(vol as f64);
            }
        }
    }

    /// Sync the player's play-range to the current trim before playing: a
    /// trimmed selection constrains playback to `[in, out)` (so Spacebar starts
    /// from the in-point and stops at the out-point); the whole file clears it.
    fn sync_play_range(&self, player: &mut Player) {
        let trim = self.ivars().trim.borrow();
        let total = player.frame_count();
        if trim.is_whole() || total == 0 {
            player.clear_play_range();
        } else {
            let (a, b) = trim.fractions();
            let lo = (a as f64 * total as f64) as u64;
            let hi = (b as f64 * total as f64) as u64;
            player.set_play_range(lo, hi);
        }
    }

    /// Decoded frame count of the loaded source (0 if nothing loaded).
    fn player_frames(&self) -> u64 {
        self.ivars()
            .player
            .borrow()
            .as_ref()
            .map(|p| p.frame_count())
            .unwrap_or(0)
    }

    /// True if `window_pt` lands within the waveform view's bounds.
    fn point_in_waveform(&self, window_pt: NSPoint) -> bool {
        let guard = self.ivars().waveform.borrow();
        let Some(wf) = guard.as_ref() else {
            return false;
        };
        let local = wf.convertPoint_fromView(window_pt, None);
        let b = wf.bounds().size;
        local.x >= 0.0 && local.x <= b.width && local.y >= 0.0 && local.y <= b.height
    }

    // wave_frac / wave_handle_x are free functions (below) — they mirror the
    // renderer's edge inset so handle hit-testing and dragging track the cursor.

    /// Convert a window point to the waveform's local `(x, width)` in points, or
    /// `None` if there's no waveform view. (No bounds check — used mid-drag,
    /// where the cursor may roam outside the view.)
    fn waveform_metrics(&self, window_pt: NSPoint) -> Option<(f64, f64)> {
        let guard = self.ivars().waveform.borrow();
        let wf = guard.as_ref()?;
        let local = wf.convertPoint_fromView(window_pt, None);
        Some((local.x, wf.bounds().size.width))
    }

    /// Seek to `frac` of the duration, preserving the play/pause state so a
    /// scrub doesn't surprise-start playback when paused.
    fn seek_fraction(&self, frac: f64) {
        let mut guard = self.ivars().player.borrow_mut();
        let Some(player) = guard.as_mut() else {
            return;
        };
        let dur = player.duration_seconds();
        if dur <= 0.0 {
            return;
        }
        let was_playing = player.is_playing();
        let _ = player.seek_seconds(frac.clamp(0.0, 1.0) * dur);
        if !was_playing {
            player.pause();
        }
    }

    /// Move the dragged bracket to `frac` (clamped so the handles can't cross).
    fn apply_trim_drag(&self, mode: DragMode, frac: f64, frames: u64) {
        if frames == 0 {
            return;
        }
        let raw = (frac.clamp(0.0, 1.0) * frames as f64).round() as u64;
        // Snap the bracket to the nearest zero-crossing so the cut is click-free.
        let frame = self
            .ivars()
            .player
            .borrow()
            .as_ref()
            .map(|p| p.nearest_zero_crossing(raw))
            .unwrap_or(raw);
        let mut trim = self.ivars().trim.borrow_mut();
        match mode {
            DragMode::TrimIn => trim.set_in_frame(frame),
            DragMode::TrimOut => trim.set_out_frame(frame),
            _ => {}
        }
    }

    // ── Source path + selection export ───────────────────────────────

    fn source_path(&self) -> Option<PathBuf> {
        self.ivars().source_path.borrow().clone()
    }

    /// Record the loaded source file so selection export / lossless trim can
    /// reach the original on disk.
    fn set_source_path(&self, path: &Path) {
        *self.ivars().source_path.borrow_mut() = Some(path.to_path_buf());
    }

    /// The current selection as `(in_s, out_s)` seconds, or `None` if nothing
    /// is loaded.
    fn selection_seconds(&self) -> Option<(f64, f64)> {
        let guard = self.ivars().player.borrow();
        let dur = guard.as_ref()?.duration_seconds();
        if dur <= 0.0 {
            return None;
        }
        let (in_f, out_f) = self.ivars().trim.borrow().fractions();
        Some((in_f as f64 * dur, out_f as f64 * dur))
    }

    /// The playback speed an export should bake in, and the track's detected
    /// BPM (for naming it). Snapshotted when the export is triggered, so the
    /// file matches what was playing at that moment even if the speed is
    /// changed while the background job runs. `(1.0, None)` when nothing is
    /// loaded.
    fn export_tempo(&self) -> (f32, Option<f32>) {
        match self.ivars().player.borrow().as_ref() {
            Some(p) => (p.rate(), p.track_info().and_then(|ti| ti.bpm)),
            None => (1.0, None),
        }
    }

    /// Run `write(out)` on a BACKGROUND THREAD, trying each candidate path next
    /// to the source (preferred) or in `~/Downloads` until one writes. The
    /// encode/copy itself is fast, but running it synchronously on the main
    /// thread still froze the whole app for its duration — click, wait,
    /// everything unresponsive, then it's suddenly done. That reads as a hang
    /// even at sub-second durations. `write` must be self-contained (no `Player`/
    /// AVFoundation state — those aren't `Send`); the path-based functions in
    /// export.rs decode fresh from disk instead of touching the live player.
    /// Result is polled on the tick timer (`export_job`), which also restores
    /// the Export button from its "Exporting…" busy state. `tempo` is the
    /// filename tag of a tempo-changed export (`160 BPM` / `1.11x`), `None` for
    /// one at the original tempo.
    fn run_export<F>(
        &self,
        kind: &'static str,
        src: &Path,
        tag: &'static str,
        ext: &'static str,
        tempo: Option<String>,
        write: F,
    ) where
        F: Fn(&Path, &export::Progress) -> Result<(), String> + Send + 'static,
    {
        let candidates = export_candidates(src, tag, ext, tempo.as_deref());
        let progress = export::Progress::new();
        let progress2 = progress.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for out in candidates {
                progress2.set(0.0); // reset — a prior candidate may have failed partway
                match write(&out, &progress2) {
                    Ok(()) => {
                        eprintln!("[skim] exported {kind} → {}", out.display());
                        let _ = tx.send(Some(out));
                        return;
                    }
                    Err(e) => eprintln!("[skim] export {kind} to {} failed: {e}", out.display()),
                }
            }
            eprintln!("[skim] export {kind} failed: no writable location");
            let _ = tx.send(None);
        });
        *self.ivars().export_job.borrow_mut() = Some(rx);
        *self.ivars().export_progress.borrow_mut() = Some(progress);
        self.set_export_busy(Some(&format!("Exporting {kind}…")));
    }

    /// `Some(status)` swaps the gear + Export button out for a REAL determinate
    /// progress bar + status label reading `status` (e.g. "Exporting MP3…");
    /// `None` swaps them back. Nothing overlaps — the button/gear are fully
    /// hidden, not dimmed under anything. The bar's value is driven by
    /// `export_progress` on the tick timer, not animated here.
    fn set_export_busy(&self, status: Option<&str>) {
        let busy = status.is_some();
        if let Some(btn) = self.ivars().export_button.borrow().as_ref() {
            btn.setHidden(busy);
        }
        if let Some(g) = self.ivars().gear_button.borrow().as_ref() {
            g.setHidden(busy);
        }
        if let Some(bar) = self.ivars().export_spinner.borrow().as_ref() {
            bar.setHidden(!busy);
            bar.setDoubleValue(0.0);
        }
        if let Some(label) = self.ivars().export_status_label.borrow().as_ref() {
            label.setHidden(!busy);
            if let Some(s) = status {
                label.setStringValue(&NSString::from_str(s));
            }
        }
    }

    /// `E` / `⌘E` — encode the selection to a max-quality MP3 (the differentiator),
    /// at the current playback tempo.
    fn export_selection_mp3(&self) {
        let Some(src) = self.source_path() else {
            eprintln!("[skim] export: no source file loaded");
            return;
        };
        let Some((in_s, out_s)) = self.selection_seconds() else {
            eprintln!("[skim] export: nothing loaded");
            return;
        };
        if out_s - in_s < 1e-3 {
            eprintln!("[skim] export: empty selection");
            return;
        }
        let (rate, bpm) = self.export_tempo();
        let tempo = export::tempo_file_tag(bpm, rate);
        let format = export::ExportFormat::Mp3 { kbps: EXPORT_KBPS };
        let src2 = src.clone();
        self.run_export("MP3", &src, "WaveBrake 256k", "mp3", tempo, move |out, progress| {
            export::export_selection_from_file(&src2, in_s, out_s, rate, format, out, progress)
        });
    }

    /// Build the Export pill's dropdown from the current trim state and pop it up
    /// beneath `button`. Whole file → four whole-file format items. Trimmed → the
    /// four items become selection-aware, plus Replace Original / Revert.
    /// While the playback speed isn't 1× every format item names the tempo it
    /// will export ("… as MP3 · 160 BPM"), and Replace Original is withheld.
    fn show_export_menu(&self, button: &NSButton) {
        let mtm = self.mtm();
        let trimmed = match self.ivars().player.borrow().as_ref() {
            Some(p) => p.duration_seconds() > 0.0 && !self.ivars().trim.borrow().is_whole(),
            None => false,
        };
        // Toggle: a second Export click dismisses an open popover.
        if let Some(pop) = self.ivars().export_popover.borrow().as_ref() {
            if pop.isShown() {
                unsafe { pop.performClose(None) };
                return;
            }
        }

        // Exports bake in the playback speed, so say so on every format row
        // ("· 160 BPM", or "· 1.11×" when no BPM was detected). `None` at 1×.
        let (rate, bpm) = self.export_tempo();
        let tempo = export::tempo_menu_tag(bpm, rate);

        // Build the rows: "Replace Original" (only when trimmed) then the four
        // formats. Each row is a flat full-width button.
        let prefix = if trimmed { "Export Selection as " } else { "Export as " };
        let mut rows: Vec<(String, Sel, isize)> = Vec::new();
        // Replace Original is a lossless in-place trim — it cannot express a
        // tempo change, so it is not offered at all while one is in effect
        // rather than overwrite the source with something other than what's
        // playing.
        if trimmed && tempo.is_none() {
            rows.push(("Replace Original".into(), sel!(replaceOriginal:), 0));
        }
        for (tag, fmt) in ["MP3", "WAV", "AIFF", "FLAC"].iter().enumerate() {
            let title = match &tempo {
                Some(t) => format!("{prefix}{fmt} · {t}"),
                None => format!("{prefix}{fmt}"),
            };
            rows.push((title, sel!(exportFormat:), tag as isize));
        }

        // Near-opaque fill so nothing behind (the volume pill) shows through, and
        // it MUST follow light/dark — a hardcoded dark box gave black text on
        // NO opaque fill — let the popover's own frosted material show through
        // (translucent + blurred, like the rest of the app and the speed popover).
        // Text is semantic so it stays legible in both light and dark.
        let (row_h, pad_v, pad_h) = (28.0_f64, 7.0_f64, 7.0_f64);
        let mut cw = 216.0_f64;
        let ch = pad_v * 2.0 + row_h * rows.len() as f64;

        let mut buttons: Vec<Retained<HoverButton>> = Vec::with_capacity(rows.len());
        for (title, action, tag) in rows.iter() {
            let btn: Retained<HoverButton> = unsafe { msg_send![HoverButton::alloc(mtm), init] };
            // Leading pad so the accent highlight has blue to the LEFT of the
            // text (like a native menu item), not text jammed against the edge.
            btn.setTitle(&NSString::from_str(&format!("    {title}")));
            unsafe {
                btn.setTarget(Some(self));
                btn.setAction(Some(*action));
            }
            btn.setBordered(false);
            btn.setTag(*tag);
            btn.setRefusesFirstResponder(true);
            btn.setAlignment(NSTextAlignment::Left);
            btn.setContentTintColor(Some(&NSColor::labelColor()));
            // The tempo suffix makes the titles longer than the standard
            // popover fits — widen it to the longest one instead of truncating
            // the very part that says the export is tempo-changed. (At 1× the
            // width stays exactly the fixed 216.)
            if tempo.is_some() {
                btn.sizeToFit();
                cw = cw.max(btn.frame().size.width.ceil() + 2.0 * pad_h + 12.0);
            }
            buttons.push(btn);
        }

        let view = NSView::new(mtm);
        view.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(cw, ch)));
        for (i, btn) in buttons.iter().enumerate() {
            // Rows fill top-to-bottom; the view is unflipped so invert the index.
            let y = ch - pad_v - row_h * (i as f64 + 1.0);
            btn.setFrame(NSRect::new(
                NSPoint::new(pad_h, y),
                NSSize::new(cw - 2.0 * pad_h, row_h),
            ));
            view.addSubview(btn);
        }

        let vc = NSViewController::new(mtm);
        vc.setView(&view);
        let pop = NSPopover::new(mtm);
        {
            pop.setContentViewController(Some(&vc));
            pop.setContentSize(NSSize::new(cw, ch));
            pop.setBehavior(NSPopoverBehavior::Transient);
            pop.setAppearance(Some(&self.effectiveAppearance()));
            pop.showRelativeToRect_ofView_preferredEdge(
                button.bounds(),
                button,
                objc2_foundation::NSRectEdge::MinY, // drop below the top-bar button
            );
        }
        *self.ivars().export_popover.borrow_mut() = Some(pop);
    }

    /// Dismiss the export popover (called after a format/replace action fires).
    fn close_export_popover(&self) {
        if let Some(pop) = self.ivars().export_popover.borrow().as_ref() {
            unsafe { pop.performClose(None) };
        }
    }

    /// Export the current selection (whole file when not trimmed) in `tag`'s
    /// format: 0=MP3, 1=WAV, 2=AIFF, 3=FLAC, at the current playback tempo.
    /// Writes next to the source or to `~/Downloads` (see `run_export`).
    fn export_selection_format(&self, tag: isize) {
        let Some(src) = self.source_path() else {
            eprintln!("[skim] export: no source file loaded");
            return;
        };
        let Some((in_s, out_s)) = self.selection_seconds() else {
            eprintln!("[skim] export: nothing loaded");
            return;
        };
        if out_s - in_s < 1e-3 {
            eprintln!("[skim] export: empty selection");
            return;
        }
        let (kind, ext, format) = match tag {
            0 => ("MP3", "mp3", export::ExportFormat::Mp3 { kbps: EXPORT_KBPS }),
            1 => ("WAV", "wav", export::ExportFormat::Wav),
            2 => ("AIFF", "aiff", export::ExportFormat::Aiff),
            3 => ("FLAC", "flac", export::ExportFormat::Flac),
            _ => return,
        };
        // Bake in the playback speed: at 1× this is the plain per-format export
        // it always was; at any other rate the selection is time-stretched
        // offline first (see `export::export_selection_from_file`).
        let (rate, bpm) = self.export_tempo();
        let tempo = export::tempo_file_tag(bpm, rate);
        // The job decodes fresh from `src` on the background thread rather than
        // reading the live Player's cached PCM — AVFoundation state isn't
        // `Send`, and this keeps all four formats uniformly self-contained.
        let src2 = src.clone();
        self.run_export(kind, &src, "WaveBrake", ext, tempo, move |o, progress| {
            export::export_selection_from_file(&src2, in_s, out_s, rate, format, o, progress)
        });
    }

    /// `⇧E` / `⇧⌘E` — losslessly trim the selection in the SOURCE format, to a
    /// new file next to the source.
    ///
    /// This deliberately IGNORES the playback speed, unlike every other export.
    /// "Lossless" is the whole point of the shortcut: the trimmers byte-copy
    /// sample ranges / whole MPEG frames out of the source, and a tempo change
    /// cannot be expressed that way — time-stretching resynthesizes every
    /// sample, which for an MP3 would also mean a re-encode (a generation loss
    /// the frame-aligned trim exists to avoid). So ⇧E always yields the
    /// original audio at the original tempo, and its filename carries no tempo
    /// tag; `E` / the Export menu are the tempo-rendered paths.
    fn export_selection_lossless(&self) {
        let Some(src) = self.source_path() else {
            eprintln!("[skim] trim: no source file loaded");
            return;
        };
        let Some((in_s, out_s)) = self.selection_seconds() else {
            eprintln!("[skim] trim: nothing loaded");
            return;
        };
        if out_s - in_s < 1e-3 {
            eprintln!("[skim] trim: empty selection");
            return;
        }
        let ext = src
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        // Keep the source container's extension; reject formats with no lossless
        // writer (the user can press E / "Export as New…" for MP3 instead).
        // Written out per-literal (not `ext.as_str()`) so each arm is `&'static
        // str`, as `run_export`'s background thread requires.
        let out_ext: &'static str = match ext.as_str() {
            "wav" => "wav",
            "aif" => "aif",
            "aiff" => "aiff",
            "aifc" => "aifc",
            "mp3" => "mp3",
            "flac" => "flac",
            other => {
                eprintln!("[skim] no lossless trimmer for .{other}; press E for MP3");
                return;
            }
        };
        let src2 = src.clone();
        self.run_export("Lossless Trim", &src, "WaveBrake trim", out_ext, None, move |o, progress| {
            lossless_trim_to(&src2, in_s, out_s, o, progress)
        });
    }

    // ── Album art ────────────────────────────────────────────────────

    /// Refresh the album-art view for `path`: the file's embedded cover if it
    /// has one, else Apple's grey `music.note` placeholder tile.
    fn set_album_art(&self, path: &Path) {
        let guard = self.ivars().art_view.borrow();
        let Some(view) = guard.as_ref() else {
            return;
        };
        match albumart::extract_cover(path).and_then(|bytes| image_from_bytes(&bytes)) {
            Some(cover) => apply_cover_art(view, &cover),
            None => apply_placeholder_art(view),
        }
    }

    // ── Trim-save flow ───────────────────────────────────────────────

    /// Reset the live selection to span the whole file (the "Revert" action and
    /// the post-replace cleanup). Writes nothing.
    fn reset_trim_whole(&self) {
        let frames = self.player_frames();
        let mut trim = self.ivars().trim.borrow_mut();
        trim.set_in_frame(0);
        trim.set_out_frame(frames);
    }

    /// "Replace Original" — overwrite the source file in place with the
    /// losslessly-trimmed selection, then re-decode it and reset the selection.
    /// Destructive. Writes a sibling temp on the same filesystem and renames it
    /// over the original (atomic), so a failed write never corrupts the source.
    /// The write+rename run on a background thread (same reasoning as
    /// `run_export` — even a fast trim froze the whole app for its duration);
    /// the player reload + trim reset happen back on the main thread, via the
    /// tick poll, since those touch live AVFoundation/UI state.
    fn replace_original(&self) {
        // Lossless-only, so it cannot carry a tempo change — and silently
        // writing the ORIGINAL tempo over the source while the user is hearing
        // another one would be destructive in the worst way. The menu hides the
        // row while the speed isn't 1× (see `show_export_menu`); this guards the
        // action itself.
        if tempo::is_changed(self.export_tempo().0) {
            eprintln!("[skim] replace: unavailable while the tempo is changed");
            return;
        }
        let Some(src) = self.source_path() else {
            eprintln!("[skim] replace: no source file loaded");
            return;
        };
        let Some((in_s, out_s)) = self.selection_seconds() else {
            eprintln!("[skim] replace: nothing loaded");
            return;
        };
        if out_s - in_s < 1e-3 {
            eprintln!("[skim] replace: empty selection");
            return;
        }
        let ext = src
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let dir = src
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir);
        let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("audio");
        let tmp = dir.join(format!(".skim-replace-{stem}.{ext}"));

        let progress = export::Progress::new();
        let progress2 = progress.clone();
        let (tx, rx) = mpsc::channel();
        let src2 = src.clone();
        std::thread::spawn(move || {
            let result = (|| {
                lossless_trim_to(&src2, in_s, out_s, &tmp, &progress2).map_err(|e| {
                    let _ = std::fs::remove_file(&tmp);
                    e
                })?;
                // The trim writer already reported 0→100% for its own work; the
                // rename is a metadata-only syscall (no bytes to move — same
                // filesystem), so there's nothing further to chunk here.
                std::fs::rename(&tmp, &src2).map_err(|e| {
                    let _ = std::fs::remove_file(&tmp);
                    format!("rename over original failed: {e}")
                })?;
                Ok(src2)
            })();
            let _ = tx.send(result);
        });
        *self.ivars().replace_job.borrow_mut() = Some(rx);
        *self.ivars().export_progress.borrow_mut() = Some(progress);
        self.set_export_busy(Some("Replacing Original…"));
    }

    /// Reveal the source file in Finder — the share button's action.
    fn reveal_in_finder(&self) {
        let Some(src) = self.source_path() else {
            return;
        };
        let full = NSString::from_str(&src.to_string_lossy());
        let root = NSString::from_str(
            &src.parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        let _ = NSWorkspace::sharedWorkspace().selectFile_inFileViewerRootedAtPath(Some(&full), &root);
    }

    // ── Settings (⌘,) ────────────────────────────────────────────────

    /// Show the Settings window (built lazily, reused). Reflects the current
    /// default-handler state each time it opens, and activates the app so the
    /// Set the resume mode (true = restart from where playback began) and sync
    /// both Settings radio checkboxes so exactly one stays checked.
    fn set_resume_mode(&self, restart: bool) {
        if let Some(player) = self.ivars().player.borrow_mut().as_mut() {
            player.set_restart_on_resume(restart);
        }
        let (cont_on, restart_on) = if restart {
            (NSControlStateValueOff, NSControlStateValueOn)
        } else {
            (NSControlStateValueOn, NSControlStateValueOff)
        };
        if let Some(c) = self.ivars().resume_continue_check.borrow().as_ref() {
            c.setState(cont_on);
        }
        if let Some(r) = self.ivars().resume_restart_check.borrow().as_ref() {
            r.setState(restart_on);
        }
    }

    // ── Self-update (see updater.rs) ───────────────────────────────────

    /// An update was found (background check or the Settings button) — offer
    /// to install it.
    fn show_update_alert(&self, info: &updater::UpdateInfo) {
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(&format!(
            "WaveBrake {} is available",
            info.version
        )));
        alert.setInformativeText(&NSString::from_str(&format!(
            "You have {}. Installing will download the update, then relaunch WaveBrake automatically.",
            env!("CARGO_PKG_VERSION"),
        )));
        alert.addButtonWithTitle(&NSString::from_str("Update & Relaunch"));
        alert.addButtonWithTitle(&NSString::from_str("Later"));
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        if alert.runModal() == 1000 {
            self.begin_update(info.clone());
        }
    }

    /// Kick off the download + swap-into-Applications on a background thread
    /// (network + disk I/O — must not block the run loop); the result is
    /// polled on the tick timer.
    fn begin_update(&self, info: updater::UpdateInfo) {
        // Save the current playhead position before we quit, and carry the
        // source path through the relaunch so the update reopens the SAME
        // track (resuming via the existing per-recent-track memory) instead of
        // coming back to an empty window.
        self.save_current_position();
        let resume_path = self.source_path();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(updater::download_and_install(&info, resume_path.as_deref()));
        });
        *self.ivars().update_install.borrow_mut() = Some(rx);
        if let Some(s) = self.ivars().update_status.borrow().as_ref() {
            s.setStringValue(&NSString::from_str("Downloading update — WaveBrake will relaunch automatically…"));
        }
    }

    fn show_update_error(&self, message: &str) {
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str("Update failed"));
        alert.setInformativeText(&NSString::from_str(message));
        alert.addButtonWithTitle(&NSString::from_str("OK"));
        alert.runModal();
        if let Some(s) = self.ivars().update_status.borrow().as_ref() {
            s.setStringValue(&NSString::from_str("Update failed — try again later."));
        }
    }

    /// Confirms a just-completed self-update (see the `--just-updated` launch
    /// flag in updater.rs). The relaunched process otherwise has no file open
    /// and its window stays hidden by design — without this, a successful
    /// update looks identical to the app just quitting.
    fn show_update_success(&self, mtm: MainThreadMarker, version: &str, resuming: bool) {
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(&format!("Updated to WaveBrake {version}")));
        alert.setInformativeText(&NSString::from_str(if resuming {
            "You're all set — picking up right where you left off."
        } else {
            "You're all set — open an audio file to keep going."
        }));
        alert.addButtonWithTitle(&NSString::from_str("OK"));
        alert.runModal();
        if let Some(s) = self.ivars().update_status.borrow().as_ref() {
            s.setStringValue(&NSString::from_str(&format!("You're up to date (v{version}).")));
        }
    }

    /// Settings → "Check for Updates" button: run the check right now (not on
    /// the launch-only background pass) and report the result in the status line.
    fn check_for_updates_now(&self) {
        if let Some(s) = self.ivars().update_status.borrow().as_ref() {
            s.setStringValue(&NSString::from_str("Checking…"));
        }
        let rx = updater::check_in_background(env!("CARGO_PKG_VERSION").to_string());
        *self.ivars().update_check.borrow_mut() = Some(rx);
    }

    /// Toggle Settings: if it's already on screen, close it; otherwise open it.
    /// Backs both ⌘, and the top-bar cog so either one flips the window.
    fn toggle_settings(&self) {
        let visible = self
            .ivars()
            .settings_panel
            .borrow()
            .as_ref()
            .map_or(false, |p| p.isVisible());
        if visible {
            if let Some(p) = self.ivars().settings_panel.borrow().as_ref() {
                p.orderOut(None);
            }
        } else {
            self.show_settings();
        }
    }

    /// window is interactive (the main panel is intentionally non-activating).
    fn show_settings(&self) {
        let mtm = MainThreadMarker::from(self);
        // Rebuild every time so it always matches the current light/dark mode.
        let panel = self.build_settings_panel(mtm);
        *self.ivars().settings_panel.borrow_mut() = Some(panel);
        self.refresh_settings_state();
        if let Some(panel) = self.ivars().settings_panel.borrow().as_ref() {
            // Centre the Settings window over the MAIN window (not the screen).
            let main = self.frame();
            let s = panel.frame().size;
            let x = main.origin.x + (main.size.width - s.width) / 2.0;
            let y = main.origin.y + (main.size.height - s.height) / 2.0;
            panel.setFrameOrigin(NSPoint::new(x, y));
            let app = NSApplication::sharedApplication(mtm);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
            // orderFront (not makeKey): the MAIN panel keeps key focus so ⌘,
            // still routes to its keyDown and can toggle Settings back closed.
            // The popup + buttons here are click-driven, so non-key is fine.
            panel.orderFront(None);
        }
    }

    /// Sync the Settings button title + status line to whether WaveBrake is currently
    /// the default audio handler.
    fn refresh_settings_state(&self) {
        let is_default = defaults::is_default_audio_handler();
        if let Some(btn) = self.ivars().settings_button.borrow().as_ref() {
            let title = if is_default {
                "WaveBrake is your default audio player"
            } else {
                "Make WaveBrake the Default Audio Player"
            };
            btn.setTitle(&NSString::from_str(title));
            btn.setEnabled(!is_default);
        }
        if let Some(status) = self.ivars().settings_status.borrow().as_ref() {
            let msg = if is_default {
                "Audio files now open in WaveBrake."
            } else {
                "Currently opens in the system default (e.g. Apple Music)."
            };
            status.setStringValue(&NSString::from_str(msg));
        }
    }

    /// "Make WaveBrake the default" button action — register the handler, then
    /// reflect success or the error.
    fn set_default_player(&self) {
        match defaults::set_default_audio_handler() {
            Ok(_) => self.refresh_settings_state(),
            Err(e) => {
                if let Some(status) = self.ivars().settings_status.borrow().as_ref() {
                    status.setStringValue(&NSString::from_str(&e));
                }
            }
        }
    }

    /// Apply the current Appearance preference: window light/dark, the vibrancy
    /// material, and the tint. Text uses semantic colours so it adapts on its
    /// own; the waveform reads `is_dark_appearance()` each frame.
    fn apply_appearance(&self) {
        let dark = is_dark_appearance();
        let named: Option<&objc2_app_kit::NSAppearanceName> = match appearance_pref() {
            1 => Some(unsafe { NSAppearanceNameAqua }),
            2 => Some(unsafe { NSAppearanceNameDarkAqua }),
            _ => None, // follow system
        };
        let appearance = named.and_then(NSAppearance::appearanceNamed);
        self.setAppearance(appearance.as_deref());
        if let Some(panel) = self.ivars().settings_panel.borrow().as_ref() {
            panel.setAppearance(appearance.as_deref());
        }
        if let Some(vev) = self.ivars().vibrancy.borrow().as_ref() {
            vev.setMaterial(if dark {
                NSVisualEffectMaterial::HUDWindow
            } else {
                // `Menu` is the thinnest, most see-through *light* vibrancy — the
                // closest light-mode analogue to the dark HUD. WindowBackground /
                // UnderWindowBackground are near-solid frosts and read as opaque.
                NSVisualEffectMaterial::Menu
            });
            // Light vibrancy is a milky frost with no see-through analogue to the
            // dark HUD. Thinning the *frost view's* alpha (NOT the window's) lets
            // the CGS-blurred backdrop behind the clear window bleed through — so
            // we get transparency AND keep the blur. Window alpha would instead
            // reveal a SHARP backdrop. Dark's HUD is already see-through → full.
            vev.setAlphaValue(if dark { 1.0 } else { 0.5 });
        }
        if let Some(tint) = self.ivars().tint_view.borrow().as_ref() {
            if let Some(layer) = tint.layer() {
                let c = if dark {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.11, 0.11, 0.12, 0.18)
                } else {
                    // Barely-there white wash — anything heavier kills the glass.
                    NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.04)
                };
                layer.setBackgroundColor(Some(&c.CGColor()));
            }
        }
        // Pills: dark recessed wells like Apple's QL — a darker translucent fill,
        // not a faint light tint. Black at moderate alpha reads as a sunken well
        // on the frosted glass in both modes.
        let pill = if dark {
            NSColor::colorWithWhite_alpha(0.0, 0.32)
        } else {
            NSColor::colorWithWhite_alpha(0.12, 0.70)
        };
        for v in self.ivars().pills.borrow().iter() {
            if let Some(layer) = v.layer() {
                layer.setBackgroundColor(Some(&pill.CGColor()));
            }
        }
    }

    /// Build the Settings window: a small dark, translucent panel matching the
    /// main window's chrome — same custom grey close disc, no system traffic
    /// lights. Holds the "default audio player" control and playback options.
    fn build_settings_panel(&self, mtm: MainThreadMarker) -> Retained<NSPanel> {
        // +92pt over the original 372 to fit the "Updates" section below
        // Appearance with a real gap above it AND a bottom margin — every other
        // element is positioned `h - offset` (i.e. relative to the TOP), so
        // growing h opens new room at the bottom without touching any existing
        // section's layout.
        let (w, h) = (420.0, 464.0);
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h));
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::NonactivatingPanel
            | NSWindowStyleMask::FullSizeContentView;
        let panel: Retained<NSPanel> = unsafe {
            msg_send![
                NSPanel::alloc(mtm),
                initWithContentRect: rect,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false,
            ]
        };
        let dark = is_dark_appearance();
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setTitle(&NSString::from_str("Settings"));
        panel.setTitlebarAppearsTransparent(true);
        panel.setTitleVisibility(NSWindowTitleVisibility::Hidden);
        panel.setMovableByWindowBackground(true);
        // Float above the main panel (which is itself a floating panel).
        panel.setFloatingPanel(true);
        unsafe {
            let name = if dark {
                NSAppearanceNameDarkAqua
            } else {
                NSAppearanceNameAqua
            };
            panel.setAppearance(NSAppearance::appearanceNamed(name).as_deref());
        }
        // Hide the coloured traffic lights — use our own grey close disc, like
        // the main window.
        for b in [
            NSWindowButton::CloseButton,
            NSWindowButton::MiniaturizeButton,
            NSWindowButton::ZoomButton,
        ] {
            if let Some(btn) = panel.standardWindowButton(b) {
                btn.setHidden(true);
            }
        }
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));

        if let Some(content) = panel.contentView() {
            let bounds = content.bounds();
            // Frosted backdrop that follows the light/dark mode, like the window.
            let vev = NSVisualEffectView::new(mtm);
            vev.setMaterial(if dark {
                NSVisualEffectMaterial::HUDWindow
            } else {
                NSVisualEffectMaterial::Menu
            });
            vev.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
            vev.setState(NSVisualEffectState::Active);
            vev.setFrame(bounds);
            vev.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewWidthSizable
                    | NSAutoresizingMaskOptions::ViewHeightSizable,
            );
            content.addSubview(&vev);
            let tint = NSView::new(mtm);
            tint.setWantsLayer(true);
            tint.setFrame(bounds);
            tint.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewWidthSizable
                    | NSAutoresizingMaskOptions::ViewHeightSizable,
            );
            if let Some(layer) = tint.layer() {
                let c = if dark {
                    NSColor::colorWithSRGBRed_green_blue_alpha(0.11, 0.11, 0.12, 0.30)
                } else {
                    NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.12)
                };
                layer.setBackgroundColor(Some(&c.CGColor()));
            }
            content.addSubview(&tint);

            // Custom close disc (top-left), matching the main window.
            let close = make_window_control(mtm, "xmark", 16.0);
            close.setFrame(NSRect::new(NSPoint::new(16.0, h - 30.0), NSSize::new(16.0, 16.0)));
            unsafe {
                close.setTarget(Some(&*panel));
                close.setAction(Some(sel!(performClose:)));
            }
            content.addSubview(&close);

            // Everything below lives in one left column, aligned to the
            // "Settings" title's margin.
            let lx = 42.0;
            let cw = w - lx - 22.0;

            // Header (right of the close disc).
            let title = make_hud_label(mtm);
            title.setStringValue(&NSString::from_str("Settings"));
            title.setFont(Some(&NSFont::systemFontOfSize_weight(16.0, 0.4)));
            title.setTextColor(Some(&NSColor::labelColor()));
            title.setFrame(NSRect::new(NSPoint::new(lx, h - 38.0), NSSize::new(cw, 24.0)));
            content.addSubview(&title);

            // ── Section 1: Default audio player ──────────────────────────
            let section = make_hud_label(mtm);
            section.setStringValue(&NSString::from_str("Default audio player"));
            section.setFont(Some(&NSFont::systemFontOfSize_weight(13.0, 0.3)));
            section.setTextColor(Some(&NSColor::labelColor()));
            section.setFrame(NSRect::new(NSPoint::new(lx, h - 78.0), NSSize::new(cw, 20.0)));
            content.addSubview(&section);

            let desc = make_hud_label(mtm);
            desc.setStringValue(&NSString::from_str(
                "Open audio files (MP3, WAV, AIFF, M4A, FLAC…) with WaveBrake\ninstead of the current audio app (e.g. Apple Music).",
            ));
            desc.setFont(Some(&NSFont::systemFontOfSize_weight(11.5, 0.0)));
            desc.setTextColor(Some(&NSColor::secondaryLabelColor()));
            desc.setFrame(NSRect::new(NSPoint::new(lx, h - 116.0), NSSize::new(cw, 32.0)));
            content.addSubview(&desc);

            let btn = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str("Make WaveBrake the Default Audio Player"),
                    Some(self),
                    Some(sel!(makeDefaultPlayer:)),
                    mtm,
                )
            };
            btn.setBezelStyle(NSBezelStyle::Push);
            btn.setRefusesFirstResponder(true);
            btn.setFrame(NSRect::new(NSPoint::new(lx, h - 160.0), NSSize::new(280.0, 30.0)));
            content.addSubview(&btn);
            *self.ivars().settings_button.borrow_mut() = Some(btn);

            let status = make_hud_label(mtm);
            status.setStringValue(&NSString::from_str(""));
            status.setFont(Some(&NSFont::systemFontOfSize_weight(11.0, 0.0)));
            status.setTextColor(Some(&NSColor::secondaryLabelColor()));
            status.setFrame(NSRect::new(NSPoint::new(lx, h - 184.0), NSSize::new(cw, 18.0)));
            content.addSubview(&status);
            *self.ivars().settings_status.borrow_mut() = Some(status);

            // ── Section 2: Playback ──────────────────────────────────────
            let play_section = make_hud_label(mtm);
            play_section.setStringValue(&NSString::from_str("Playback"));
            play_section.setFont(Some(&NSFont::systemFontOfSize_weight(13.0, 0.3)));
            play_section.setTextColor(Some(&NSColor::labelColor()));
            play_section.setFrame(NSRect::new(NSPoint::new(lx, h - 226.0), NSSize::new(cw, 20.0)));
            content.addSubview(&play_section);

            // Resume mode — two mutually-exclusive checkboxes (radio behaviour),
            // each LEFT-ALIGNED to the section margin (lx) like the "Playback"
            // header above. Initial state reflects the player's current setting.
            let restart_now = self
                .ivars()
                .player
                .borrow()
                .as_ref()
                .map_or(false, |p| p.restart_on_resume());

            let resume_continue = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str("Resume from where you paused  (default)"),
                    Some(self),
                    Some(sel!(setResumeContinue:)),
                    mtm,
                )
            };
            resume_continue.setButtonType(NSButtonType::Switch);
            resume_continue.setState(if restart_now {
                NSControlStateValueOff
            } else {
                NSControlStateValueOn
            });
            resume_continue.setRefusesFirstResponder(true);
            resume_continue.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, 0.0)));
            resume_continue.setFrame(NSRect::new(NSPoint::new(lx, h - 254.0), NSSize::new(cw, 22.0)));
            content.addSubview(&resume_continue);
            *self.ivars().resume_continue_check.borrow_mut() = Some(resume_continue);

            let resume_restart = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str("Restart from where playback began"),
                    Some(self),
                    Some(sel!(setResumeRestart:)),
                    mtm,
                )
            };
            resume_restart.setButtonType(NSButtonType::Switch);
            resume_restart.setState(if restart_now {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            });
            resume_restart.setRefusesFirstResponder(true);
            resume_restart.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, 0.0)));
            resume_restart.setFrame(NSRect::new(NSPoint::new(lx, h - 280.0), NSSize::new(cw, 22.0)));
            content.addSubview(&resume_restart);
            *self.ivars().resume_restart_check.borrow_mut() = Some(resume_restart);

            // ── Section 3: Appearance ────────────────────────────────────
            let appear_section = make_hud_label(mtm);
            appear_section.setStringValue(&NSString::from_str("Appearance"));
            appear_section.setFont(Some(&NSFont::systemFontOfSize_weight(13.0, 0.3)));
            appear_section.setTextColor(Some(&NSColor::labelColor()));
            appear_section.setFrame(NSRect::new(NSPoint::new(lx, h - 320.0), NSSize::new(cw, 20.0)));
            content.addSubview(&appear_section);

            let popup: Retained<NSPopUpButton> = unsafe {
                msg_send![
                    NSPopUpButton::alloc(mtm),
                    initWithFrame: NSRect::new(NSPoint::new(lx - 2.0, h - 354.0), NSSize::new(180.0, 26.0)),
                    pullsDown: false,
                ]
            };
            for title in ["Follow System", "Light", "Dark"] {
                popup.addItemWithTitle(&NSString::from_str(title));
            }
            popup.selectItemAtIndex(appearance_pref() as isize);
            unsafe {
                popup.setTarget(Some(self));
                popup.setAction(Some(sel!(setAppearanceMode:)));
            }
            popup.setRefusesFirstResponder(true);
            content.addSubview(&popup);

            // ── Section 4: Updates ───────────────────────────────────────
            // 20pt gap from the Appearance popup above (matches the gap every
            // other section uses), plus a real bottom margin below the status
            // line instead of crowding the window edge.
            let update_section = make_hud_label(mtm);
            update_section.setStringValue(&NSString::from_str("Updates"));
            update_section.setFont(Some(&NSFont::systemFontOfSize_weight(13.0, 0.3)));
            update_section.setTextColor(Some(&NSColor::labelColor()));
            update_section.setFrame(NSRect::new(NSPoint::new(lx, 70.0), NSSize::new(cw, 20.0)));
            content.addSubview(&update_section);

            let check_btn = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str("Check for Updates"),
                    Some(self),
                    Some(sel!(checkForUpdates:)),
                    mtm,
                )
            };
            check_btn.setBezelStyle(NSBezelStyle::Push);
            check_btn.setRefusesFirstResponder(true);
            check_btn.setFrame(NSRect::new(NSPoint::new(lx - 2.0, 36.0), NSSize::new(160.0, 26.0)));
            content.addSubview(&check_btn);

            let status = make_hud_label(mtm);
            status.setStringValue(&NSString::from_str(&format!(
                "WaveBrake v{}",
                env!("CARGO_PKG_VERSION")
            )));
            status.setFont(Some(&NSFont::systemFontOfSize_weight(11.0, 0.0)));
            status.setTextColor(Some(&NSColor::secondaryLabelColor()));
            status.setFrame(NSRect::new(NSPoint::new(lx, 10.0), NSSize::new(cw, 16.0)));
            content.addSubview(&status);
            *self.ivars().update_status.borrow_mut() = Some(status);
        }
        panel
    }

    // ── DAW drag-out (selection-aware) ───────────────────────────────

    /// Option-drag: write the SELECTION to a real temp WAV and drag it out as a
    /// copyable file URL (for DAWs). The full WAV is exported from the cached
    /// decode (no re-decode), then byte-exactly trimmed to the selection; a
    /// whole-file selection drags the full WAV directly. While the playback
    /// speed isn't 1× the selection is instead rendered at that tempo (same as
    /// the Export menu), so what lands in the DAW is what was playing. The
    /// previous drag's temp is cleaned up here (the next-drag rule), never in
    /// the completion handler — Ableton reads the file asynchronously after the
    /// drop.
    fn start_selection_drag(&self, event: &NSEvent) {
        let temp_path = {
            let guard = self.ivars().player.borrow();
            let Some(player) = guard.as_ref() else {
                return; // nothing loaded — nothing to drag
            };
            if let Some(prev) = self.ivars().last_drag_dir.borrow_mut().take() {
                drag::remove_drag_dir(&prev);
            }
            let dir = match drag::new_drag_dir() {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("[skim] drag: {e}");
                    return;
                }
            };

            let trim = self.ivars().trim.borrow();
            // The selection in seconds, or `None` when it spans the whole file.
            let selection = (!trim.is_whole()).then(|| {
                let dur = player.duration_seconds();
                let (in_f, out_f) = trim.fractions();
                (in_f as f64 * dur, out_f as f64 * dur)
            });
            let rate = player.rate();
            let tempo_tag =
                export::tempo_file_tag(player.track_info().and_then(|ti| ti.bpm), rate);

            let path = if let Some(tag) = tempo_tag {
                // Tempo-changed: time-stretch just the selection (offline, in a
                // private engine — the live one keeps playing) and write that.
                // Synchronous like the 1× path below, so a long selection takes
                // a moment before the drag begins.
                match player.export_temp_wav_at_tempo(&dir, selection, &tag) {
                    Ok(p) => p,
                    Err(e) => {
                        // No fallback to the original tempo — a file that
                        // silently isn't what was playing is worse than no drag.
                        eprintln!("[skim] tempo drag export failed: {e}");
                        drag::remove_drag_dir(&dir);
                        return;
                    }
                }
            } else {
                let full = match player.export_temp_wav(&dir) {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("[skim] drag export failed: {e}");
                        drag::remove_drag_dir(&dir);
                        return;
                    }
                };
                // Trim the just-written WAV to the selection unless it's the whole file.
                match selection {
                    None => full,
                    Some((in_s, out_s)) => {
                        let trimmed = dir.join(selection_drag_name(&full));
                        // Synchronous, pre-drag-session write — no UI progress to report to.
                        match export::lossless_trim_wav(&full, in_s, out_s, &trimmed, &export::Progress::new()) {
                            Ok(()) => {
                                let _ = std::fs::remove_file(&full);
                                trimmed
                            }
                            Err(e) => {
                                eprintln!("[skim] selection trim failed: {e}; dragging full file");
                                full
                            }
                        }
                    }
                }
            };
            *self.ivars().last_drag_dir.borrow_mut() = Some(dir);
            path
        };

        let Some(view) = self.contentView() else {
            return;
        };
        let source: &ProtocolObject<dyn NSDraggingSource> = ProtocolObject::from_ref(self);
        drag::begin_file_drag(&view, event, source, &temp_path);
    }

    /// Remove any outstanding drag temp — called at graceful quit.
    fn cleanup_drag_temp(&self) {
        if let Some(dir) = self.ivars().last_drag_dir.borrow_mut().take() {
            drag::remove_drag_dir(&dir);
        }
    }
}

/// Candidate export paths, in preference order: next to the source, then
/// `~/Downloads`. Each is uniquified so an existing file is never clobbered.
/// Filenames read like `Track [Edit 1].mp3`, or `Track [Edit 1] [160 BPM].mp3`
/// for a tempo-changed export (`tempo` = its tag).
fn export_candidates(src: &Path, _tag: &str, ext: &str, tempo: Option<&str>) -> Vec<PathBuf> {
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("audio");
    // Primary location is right next to the original; Downloads / temp are only
    // fallbacks if that directory isn't writable.
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(parent) = src.parent().filter(|p| !p.as_os_str().is_empty()) {
        dirs.push(parent.to_path_buf());
    }
    if let Some(dl) = downloads_dir() {
        if !dirs.contains(&dl) {
            dirs.push(dl);
        }
    }
    if dirs.is_empty() {
        dirs.push(std::env::temp_dir());
    }
    dirs.into_iter()
        .map(|d| export::next_edit_path(&d, stem, ext, tempo))
        .collect()
}

// ── Window backdrop blur ─────────────────────────────────────────────
// CoreGraphics' private window-server SPI for an adjustable background blur —
// the same knob terminal apps use for "blur behind". NSVisualEffectView's own
// blur radius is fixed, so this is the only way to dial it up. WaveBrake ships
// direct-download (non-MAS), so a stable private SPI is acceptable here.
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGSDefaultConnectionForThread() -> i32;
    fn CGSSetWindowBackgroundBlurRadius(cid: i32, wid: u32, radius: i32) -> i32;
}

/// First-launch only: offer to make WaveBrake the default audio player. Records
/// a flag in NSUserDefaults so it's asked exactly once; skips if already default.
fn prompt_default_on_first_launch(mtm: MainThreadMarker) {
    // WAVEBRAKE_FORCE_PROMPT=1 shows the prompt regardless of state (testing/demo).
    let force = std::env::var_os("WAVEBRAKE_FORCE_PROMPT").is_some();
    let defaults = NSUserDefaults::standardUserDefaults();
    let key = NSString::from_str("WaveBrakeDidPromptDefault");
    if !force {
        if defaults.boolForKey(&key) {
            return; // already asked once
        }
        defaults.setBool_forKey(true, &key);
        if defaults::is_default_audio_handler() {
            return; // already the default — nothing to ask
        }
    }

    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str("Open audio files with WaveBrake?"));
    alert.setInformativeText(&NSString::from_str(
        "Set WaveBrake as your default audio player and files like MP3, WAV, AIFF, M4A, and FLAC will open here when you double-click them — for instant preview, trimming, and MP3 export. You can change this anytime in Settings (⌘,).",
    ));
    alert.addButtonWithTitle(&NSString::from_str("Make WaveBrake the Default"));
    alert.addButtonWithTitle(&NSString::from_str("Not Now"));

    let app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    // NSAlertFirstButtonReturn == 1000 (the leftmost / default button).
    if alert.runModal() != 1000 {
        return;
    }

    // Confirm the result so it's clear what changed.
    let done = NSAlert::new(mtm);
    match defaults::set_default_audio_handler() {
        Ok(_) => {
            done.setMessageText(&NSString::from_str("You're all set"));
            done.setInformativeText(&NSString::from_str(
                "WaveBrake is now your default audio player. Double-click any audio file to open it here — preview, trim, and export in seconds.",
            ));
        }
        Err(_) => {
            done.setMessageText(&NSString::from_str("Couldn't set the default"));
            done.setInformativeText(&NSString::from_str(
                "Make sure WaveBrake is in your Applications folder, then try again from Settings (⌘,) — or right-click any audio file → Open With → WaveBrake.",
            ));
        }
    }
    done.addButtonWithTitle(&NSString::from_str("Done"));
    done.runModal();
}

/// Set the window-server backdrop blur radius (px) for a window, on top of the
/// vibrancy view's own frost. No-op until the window has a real number (on
/// screen). Higher = blurrier backdrop.
fn set_window_background_blur(window_number: isize, radius: i32) {
    if window_number <= 0 {
        return;
    }
    unsafe {
        let cid = CGSDefaultConnectionForThread();
        let _ = CGSSetWindowBackgroundBlurRadius(cid, window_number as u32, radius);
    }
}

/// Local waveform x (pt) → selection fraction [0,1], mirroring the renderer's
/// `WAVEFORM_INSET_PT` edge margin so a grabbed handle stays under the cursor.
fn wave_frac(x_pt: f64, width_pt: f64) -> f64 {
    let inset = waveform::WAVEFORM_INSET_PT as f64;
    let content = (width_pt - 2.0 * inset).max(1.0);
    ((x_pt - inset) / content).clamp(0.0, 1.0)
}

/// Inverse of [`wave_frac`]: the local x (pt) where the handle at `frac` is drawn.
fn wave_handle_x(frac: f32, width_pt: f64) -> f64 {
    let inset = waveform::WAVEFORM_INSET_PT as f64;
    let content = (width_pt - 2.0 * inset).max(1.0);
    inset + frac as f64 * content
}

/// Reveal `path` in Finder (selects it in its folder) — export feedback.
fn reveal_path_in_finder(path: &Path) {
    let full = NSString::from_str(&path.to_string_lossy());
    let root = NSString::from_str(
        &path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    let _ = NSWorkspace::sharedWorkspace().selectFile_inFileViewerRootedAtPath(Some(&full), &root);
}

/// `~/Downloads` if it exists.
fn downloads_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join("Downloads"))
        .filter(|d| d.is_dir())
}

/// Temp filename for a trimmed drag payload, derived from the full WAV's stem.
fn selection_drag_name(full: &Path) -> String {
    let stem = full.file_stem().and_then(|s| s.to_str()).unwrap_or("audio");
    format!("{stem}-selection.wav")
}

// ──────────────────────────── Delegate ───────────────────────────

#[derive(Default)]
struct AppDelegateIvars {
    /// Held strong so the panel outlives the launch closure.
    panel: RefCell<Option<Retained<SkimPanel>>>,
    /// The audio graph — created lazily on first load. Shared with the panel so
    /// key events can drive transport.
    player: SharedPlayer,
    /// A file that arrived (via openURLs) BEFORE the panel was built — so
    /// `applicationDidFinishLaunching` can reveal the window once it exists.
    pending_open: RefCell<Option<PathBuf>>,
}

define_class!(
    // A top-bar strip that drags the whole window. The title bar is hidden
    // (Quick-Look look), so this gives a big grab margin to move the window —
    // it sits behind the top-bar controls, which stay clickable on top.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "SkimDragRegion"]
    struct DragRegion;

    impl DragRegion {
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if let Some(win) = self.window() {
                // Dynamic dispatch: `win` is generically NSWindow-typed, but the
                // actual runtime object is a SkimPanel, which responds to this
                // selector. Closes the tempo/recents dropdown if it's open.
                let _: () = unsafe { msg_send![&*win, closeDropdownForTopBarDrag] };
                win.performWindowDragWithEvent(event);
            }
        }
    }
);

define_class!(
    // An export-menu row: an NSButton that fills with the accent colour on hover,
    // like a native macOS menu item.
    #[unsafe(super(NSButton))]
    #[thread_kind = MainThreadOnly]
    #[name = "WBHoverButton"]
    struct HoverButton;

    impl HoverButton {
        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            let _: () = unsafe { msg_send![super(self), updateTrackingAreas] };
            for ta in self.trackingAreas().iter() {
                self.removeTrackingArea(&ta);
            }
            let opts = NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::ActiveAlways
                | NSTrackingAreaOptions::InVisibleRect;
            let ta = unsafe {
                NSTrackingArea::initWithRect_options_owner_userInfo(
                    NSTrackingArea::alloc(),
                    self.bounds(),
                    opts,
                    Some(self),
                    None,
                )
            };
            self.addTrackingArea(&ta);
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {
            self.setWantsLayer(true);
            if let Some(l) = self.layer() {
                l.setCornerRadius(6.0);
                unsafe { l.setCornerCurve(kCACornerCurveContinuous) };
                l.setMasksToBounds(true); // clean, non-janky rounded corners
                l.setBackgroundColor(Some(&NSColor::selectedContentBackgroundColor().CGColor()));
            }
            self.setContentTintColor(Some(&NSColor::alternateSelectedControlTextColor()));
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            if let Some(l) = self.layer() {
                l.setBackgroundColor(None);
            }
            self.setContentTintColor(Some(&NSColor::labelColor()));
        }
    }
);

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "SkimAppDelegate"]
    #[ivars = AppDelegateIvars]
    struct AppDelegate;

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl NSApplicationDelegate for AppDelegate {
        // Hide first: `.prohibited` before the app finishes launching means it
        // never claims the menu bar or steals focus.
        #[unsafe(method(applicationWillFinishLaunching:))]
        fn application_will_finish_launching(&self, _notification: &NSNotification) {
            let app = NSApplication::sharedApplication(self.mtm());
            app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
        }

        // Then become an accessory (no Dock icon, no Cmd+Tab) and show the panel.
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn application_did_finish_launching(&self, _notification: &NSNotification) {
            let mtm = self.mtm();
            let app = NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

            // Optional appearance override (also testable from the shell):
            // SKIM_APPEARANCE=light|dark|follow.
            if let Ok(v) = std::env::var("SKIM_APPEARANCE") {
                set_appearance_pref(match v.as_str() {
                    "light" => 1,
                    "dark" => 2,
                    _ => 0,
                });
            }

            // Build the panel but DON'T show it yet — an empty window on a bare
            // launch (e.g. just after install) is confusing. The window appears
            // only when an audio file opens (open_path shows it). A bare launch
            // shows just the first-run "make default" prompt below.
            let panel = self.build_panel(mtm);
            // Kick off the update check now — it runs on a background thread and
            // is polled from the panel's existing tick timer, so it never blocks
            // launch (including the first-run alert below, which DOES block).
            let rx = updater::check_in_background(env!("CARGO_PKG_VERSION").to_string());
            *panel.ivars().update_check.borrow_mut() = Some(rx);
            *self.ivars().panel.borrow_mut() = Some(panel);

            eprintln!("[skim] agent up — window hidden until an audio file opens");

            // Optional: follow the Finder selection and auto-preview audio files.
            // Off by default — mere selection shouldn't surprise-play audio, and
            // an unsigned dev binary can't send Apple Events anyway (-1743). Flip
            // SKIM_WATCH_FINDER=1 once running from the signed, Automation-
            // authorized app. The watcher only acts on decodable audio files.
            if std::env::var_os("SKIM_WATCH_FINDER").is_some() {
                let player = Rc::clone(&self.ivars().player);
                finder::watch(mtm, 0.5, move |path| {
                    if finder::is_audio_path(&path) {
                        play_into(&player, &path);
                    }
                });
                eprintln!("[skim] watching Finder selection (SKIM_WATCH_FINDER)");
            }

            // A file may have arrived via openURLs before the panel existed —
            // reveal the window for it now that the panel is built.
            if let Some(path) = self.ivars().pending_open.borrow_mut().take() {
                self.reveal_for_path(&path);
            }

            let launch_args: Vec<String> = std::env::args().collect();

            // We just relaunched ourselves after installing an update (see
            // updater.rs) — the new process otherwise starts with no file open
            // and its window stays hidden by design, so without this the whole
            // update looks like the app just quit. Announce it, then reopen
            // whatever was playing (`--resume <path>`, carried through by
            // begin_update) so the user lands back where they were.
            let flag_value = |flag: &str| {
                launch_args
                    .iter()
                    .position(|a| a == flag)
                    .and_then(|i| launch_args.get(i + 1).cloned())
            };
            let just_updated = flag_value("--just-updated");
            let resume = flag_value("--resume");
            if let Some(version) = just_updated {
                if let Some(panel) = self.ivars().panel.borrow().as_ref() {
                    panel.show_update_success(mtm, &version, resume.is_some());
                }
                if let Some(path) = resume {
                    self.open_path(Path::new(&path));
                }
            } else if let Some(arg) = launch_args.get(1).filter(|a| !a.starts_with("--")) {
                // Dev entry point: a filesystem path as the first launch argument
                // (skip anything that looks like a flag, e.g. --just-updated).
                self.open_path(Path::new(arg));
            }

            // On the very first launch, offer to become the default audio player.
            prompt_default_on_first_launch(mtm);
        }

        // The `wavebrake://` entry point — the file to preview arrives as an NSURL.
        // Accepts `file://` URLs and `wavebrake://` URLs whose path is a real file.
        #[unsafe(method(application:openURLs:))]
        fn application_open_urls(&self, _app: &NSApplication, urls: &NSArray<NSURL>) {
            for url in urls.iter() {
                if let Some(path) = url_to_path(&url) {
                    self.open_path(&path);
                } else {
                    eprintln!("[skim] ignoring unresolvable url");
                }
            }
        }

        // Graceful quit: remove the outstanding drag temp (the at-quit half of
        // the never-in-the-completion-handler rule). A hard kill skips this, but
        // the OS reaps the per-user temp dir anyway.
        #[unsafe(method(applicationWillTerminate:))]
        fn application_will_terminate(&self, _notification: &NSNotification) {
            if let Some(panel) = self.ivars().panel.borrow().as_ref() {
                panel.save_current_position(); // resume here on next launch
                panel.cleanup_drag_temp();
            }
        }
    }
);

impl AppDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(AppDelegateIvars::default());
        unsafe { msg_send![super(this), init] }
    }

    /// Decode and start playing `path`, creating the audio graph on first use.
    /// Also records the source on the panel so selection export / lossless trim
    /// can reach the original file.
    fn open_path(&self, path: &Path) {
        play_into(&self.ivars().player, path);
        push_recent(path);
        // Reopen at the remembered volume / speed / position for this file.
        let (vol, speed, pos) = recent_settings(path);
        if let Some(pl) = self.ivars().player.borrow_mut().as_mut() {
            pl.set_volume(vol);
            pl.set_rate(speed);
            pl.set_start_position(pos);
        }
        if self.ivars().panel.borrow().is_some() {
            self.reveal_for_path(path);
        } else {
            // openURLs can fire BEFORE the panel is built — defer the reveal to
            // applicationDidFinishLaunching so the window still appears.
            *self.ivars().pending_open.borrow_mut() = Some(path.to_path_buf());
        }
    }

    /// Show the window for `path`: wire the source + album art, then bring it to
    /// the front. Opening a file always reveals WaveBrake (the window is hidden
    /// until there's audio to show).
    fn reveal_for_path(&self, path: &Path) {
        if let Some(panel) = self.ivars().panel.borrow().as_ref() {
            panel.set_source_path(path);
            panel.set_album_art(path);
            panel.makeKeyAndOrderFront(None);
            set_window_background_blur(panel.windowNumber(), BACKDROP_BLUR);
            // If the `>>` dropdown is open, refresh it so the newly-opened song
            // shows in the recent list without closing/reopening the menu.
            panel.refresh_dropdown();
        }
    }

    fn build_panel(&self, mtm: MainThreadMarker) -> Retained<SkimPanel> {
        // Sized 1:1 to Apple's QuickLook audio window (measured 575×309 pt from
        // the live `qlmanage` preview): a top bar with the close/minimise
        // controls + share/Export, an album-art + Time/volume content row, and a
        // transport bar whose middle is the waveform scrubber.
        let content_rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(575.0, 309.0));
        // Full-size content view so the frosted glass spans edge to edge,
        // including under the (transparent, title-less) title bar.
        // Fixed-size (no Resizable): the proportional-scaling resize was the
        // source of square-corner buttons, misaligned controls and a collapsing
        // layout. A clean fixed window — like Quick Look at its default — avoids
        // all of that.
        // Titled (so performClose:/performMiniaturize: work — borderless broke the
        // X + minimise buttons). Native corner here is only ~6pt but Apple's QL is
        // ~18pt (measured from the alpha silhouettes), so we mask the content to a
        // larger radius. setOpaque(false) below means the window shadow follows the
        // masked content's alpha, so there's no square shadow "ear".
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::NonactivatingPanel
            | NSWindowStyleMask::FullSizeContentView;

        // One trim selection, shared between the panel (edits) and the waveform
        // (renders). Created here so both hold the same `Rc`.
        let trim = Trim::shared();
        let hover: waveform::SharedHover = Rc::new(Cell::new(0));

        // Share the same player Rc with the panel so key events drive transport.
        let panel_alloc = SkimPanel::alloc(mtm).set_ivars(PanelIvars {
            player: Rc::clone(&self.ivars().player),
            name_label: RefCell::new(None),
            art_view: RefCell::new(None),
            time_value_label: RefCell::new(None),
            info_label: RefCell::new(None),
            volume_slider: RefCell::new(None),
            cur_time_label: RefCell::new(None),
            total_time_label: RefCell::new(None),
            play_button: RefCell::new(None),
            showing_pause: Cell::new(false),
            last_drag_dir: RefCell::new(None),
            drag_anchor: Cell::new(None),
            drag_mode: Cell::new(DragMode::Idle),
            waveform: RefCell::new(None),
            trim: Rc::clone(&trim),
            hover: Rc::clone(&hover),
            drag_offset: Cell::new(0.0),
            drag_was_playing: Cell::new(false),
            source_path: RefCell::new(None),
            scaled_views: RefCell::new(Vec::new()),
            settings_panel: RefCell::new(None),
            settings_status: RefCell::new(None),
            resume_continue_check: RefCell::new(None),
            resume_restart_check: RefCell::new(None),
            speed_popover: RefCell::new(None),
            speed_anchor: RefCell::new(None),
            export_popover: RefCell::new(None),
            speed_slider: RefCell::new(None),
            speed_rate_label: RefCell::new(None),
            speed_bpm_field: RefCell::new(None),
            speed_reset: RefCell::new(None),
            recent_paths: RefCell::new(Vec::new()),
            recent_volume_sliders: RefCell::new(Vec::new()),
            settings_button: RefCell::new(None),
            vibrancy: RefCell::new(None),
            tint_view: RefCell::new(None),
            pills: RefCell::new(Vec::new()),
            update_check: RefCell::new(None),
            pending_update: RefCell::new(None),
            update_status: RefCell::new(None),
            update_install: RefCell::new(None),
            export_button: RefCell::new(None),
            gear_button: RefCell::new(None),
            export_status_label: RefCell::new(None),
            export_spinner: RefCell::new(None),
            export_job: RefCell::new(None),
            replace_job: RefCell::new(None),
            export_progress: RefCell::new(None),
        });
        let panel: Retained<SkimPanel> = unsafe {
            msg_send![
                super(panel_alloc),
                initWithContentRect: content_rect,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false,
            ]
        };

        // Closing must not free the panel — we own the strong reference.
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setTitle(&NSString::from_str("WaveBrake"));
        // Clean utility look: hide the title text and let the title bar vanish
        // into the frosted glass; the panel itself is non-opaque so the
        // NSVisualEffectView shows through.
        panel.setTitleVisibility(NSWindowTitleVisibility::Hidden);
        panel.setTitlebarAppearsTransparent(true);
        // Force dark appearance so the vibrancy + controls render in the deep
        // dark Quick Look uses, regardless of the system light/dark setting.
        unsafe {
            let dark = NSAppearance::appearanceNamed(NSAppearanceNameDarkAqua);
            panel.setAppearance(dark.as_deref());
        }
        // Hide the colored traffic lights — Quick Look uses its own subtle
        // round close / minimise controls, which we add to the top bar below.
        for b in [
            NSWindowButton::CloseButton,
            NSWindowButton::MiniaturizeButton,
            NSWindowButton::ZoomButton,
        ] {
            if let Some(btn) = panel.standardWindowButton(b) {
                btn.setHidden(true);
            }
        }
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        // No window-level alpha: the vibrancy view supplies translucency + blur
        // together (frosted glass), like Quick Look. A window alpha hole would
        // instead show a SHARP backdrop, which reads as "not blurred".
        panel.setFloatingPanel(true);
        // Drag the window from ANY background area (the whole top bar / filename,
        // the art, empty space) — like Apple's QL. Interactive views opt out via
        // `mouseDownCanMoveWindow = NO` (buttons/sliders already do; the waveform
        // overrides it so clicks there still scrub/trim instead of moving).
        panel.setMovableByWindowBackground(true);
        panel.setAcceptsMouseMovedEvents(true); // for trim-grip hover highlighting
        // Always reopen at the default size — never restore the last resized
        // frame (Apple's QL does the same).
        panel.setRestorable(false);
        // Center on the PRIMARY (menu-bar) screen's visible area. Neither
        // `NSWindow.center()` nor `NSScreen.mainScreen` is reliable here: both
        // follow the key/active screen, which for a background agent can be an
        // inactive or asleep secondary display — landing the panel off-screen.
        // `screens()[0]` is always the primary display (origin 0,0, the menu
        // bar), the conventional, predictable home for a utility panel.
        if let Some(screen) = NSScreen::screens(mtm).firstObject() {
            let vf = screen.visibleFrame();
            let win = panel.frame().size;
            let x = vf.origin.x + (vf.size.width - win.width) / 2.0;
            // Slightly above vertical center — the standard macOS resting spot.
            let y = vf.origin.y + (vf.size.height - win.height) * 0.62;
            panel.setFrameOrigin(NSPoint::new(x, y));
        } else {
            panel.center();
        }
        // Optional deterministic placement for the hidden panel — handy when a
        // script or screenshot harness drives the agent. `SKIM_PANEL_ORIGIN="x,y"`
        // is an AppKit screen point (bottom-left origin of the main display).
        if let Some(spec) = std::env::var_os("SKIM_PANEL_ORIGIN") {
            if let Some((x, y)) = parse_origin(&spec) {
                panel.setFrameOrigin(NSPoint::new(x, y));
            }
        }

        // Subviews, back to front: vibrancy → waveform → HUD labels.
        if let Some(content) = panel.contentView() {
            let bounds = content.bounds();
            let (w, h) = (bounds.size.width, bounds.size.height);

            // Round the borderless content to Apple's ~18pt with a CONTINUOUS
            // squircle. On a borderless window we own the shape: masksToBounds
            // clips the vibrancy + every subview, and the window shadow follows
            // this rounded alpha (no frame fighting it).
            content.setWantsLayer(true);
            if let Some(layer) = content.layer() {
                // CONTINUOUS squircle: Apple's QL corner eases into the straight
                // edge with a long gradual tail (its alpha keeps a 1px inset for
                // several rows before meeting the edge). The default circular curve
                // meets the edge too abruptly. Continuous renders a tighter reach
                // per unit radius, so WINDOW_CORNER is sized up to compensate.
                layer.setCornerRadius(WINDOW_CORNER);
                unsafe { layer.setCornerCurve(kCACornerCurveContinuous) };
                layer.setMasksToBounds(true);
            }

            // Frosted-glass backdrop — exactly what Quick Look uses: an
            // NSVisualEffectView vibrancy view gives the heavy system blur (the
            // backdrop melts into smooth bands) AND the translucency, together,
            // so the blurred desktop shows THROUGH the window. This is the real
            // QL look; a plain alpha hole would show a sharp backdrop instead.
            let vev = NSVisualEffectView::new(mtm);
            vev.setMaterial(NSVisualEffectMaterial::HUDWindow);
            vev.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
            vev.setState(NSVisualEffectState::Active);
            vev.setFrame(bounds);
            vev.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewWidthSizable
                    | NSAutoresizingMaskOptions::ViewHeightSizable,
            );
            content.addSubview(&vev);

            // Thin charcoal tint over the frost for QL's dark cast — kept LOW so
            // the heavily-blurred colour behind still reads through it.
            let tint = NSView::new(mtm);
            tint.setWantsLayer(true);
            tint.setFrame(bounds);
            tint.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewWidthSizable
                    | NSAutoresizingMaskOptions::ViewHeightSizable,
            );
            content.addSubview(&tint);
            // Held so the appearance switch can recolour the frost + tint.
            *panel.ivars().vibrancy.borrow_mut() = Some(vev);
            *panel.ivars().tint_view.borrow_mut() = Some(tint);

            // Geometry (AppKit coords, bottom-left origin):
            //   • top bar       — filename (left) + share + Export pill (right)
            //   • content row   — album art (left) + volume + big Time (right)
            //   • bottom bar    — transport + times + waveform scrubber + to-end
            let side = 18.0;
            let gap = 22.0;
            let top_bar = 46.0;
            let bot_bar = BOTTOM_PILL_H;
            let content_y = bot_bar;
            let content_h = (h - top_bar - bot_bar).max(1.0);

            // ── Album art (left, vertically centered) ────────────────────
            // 188² square set in from the left — Apple's QL art is ~190pt in the
            // 575-wide window, inset well off the edge with the Time/filename
            // block to its right. The art view clips to a rounded rect; a parent
            // container (unclipped) carries the soft drop shadow so the rounding
            // and the shadow don't fight.
            let art = 194.0;
            let art_left = 60.0;
            let art_y = content_y + (content_h - art) / 2.0;
            let art_container = NSView::new(mtm);
            art_container.setFrame(NSRect::new(NSPoint::new(art_left, art_y), NSSize::new(art, art)));
            art_container.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewMaxXMargin
                    | NSAutoresizingMaskOptions::ViewMinYMargin
                    | NSAutoresizingMaskOptions::ViewMaxYMargin,
            );
            art_container.setWantsLayer(true);
            if let Some(layer) = art_container.layer() {
                // Background matches the placeholder tile (light grey), NOT black:
                // if the rounded art view's corner ever exposes the container, it
                // blends in instead of showing a dark notch (visible in light
                // mode). The shadow is still cast dark via shadowColor.
                let black = NSColor::colorWithWhite_alpha(0.0, 1.0);
                layer.setCornerRadius(ART_CORNER);
                unsafe { layer.setCornerCurve(kCACornerCurveContinuous) };
                layer.setBackgroundColor(Some(&NSColor::colorWithWhite_alpha(0.93, 1.0).CGColor()));
                layer.setShadowColor(Some(&black.CGColor()));
                layer.setShadowOpacity(0.30);
                layer.setShadowRadius(11.0);
                layer.setShadowOffset(NSSize::new(0.0, -3.0));
            }
            let art_view = NSImageView::imageViewWithImage(&NSImage::new(), mtm);
            art_view.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(art, art)));
            art_view.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewWidthSizable
                    | NSAutoresizingMaskOptions::ViewHeightSizable,
            );
            art_view.setWantsLayer(true);
            if let Some(layer) = art_view.layer() {
                layer.setCornerRadius(ART_CORNER);
                unsafe { layer.setCornerCurve(kCACornerCurveContinuous) };
                layer.setMasksToBounds(true);
            }
            apply_placeholder_art(&art_view); // until a file with cover art loads
            art_container.addSubview(&art_view);
            content.addSubview(&art_container);
            *panel.ivars().art_view.borrow_mut() = Some(art_view);

            // ── Right of the art: big filename + Time (left-aligned) and the
            // volume pill (top-right). Apple left-aligns the text block right
            // after the art — it does NOT centre it.
            let right_x = art_left + art + gap; // left edge of the content-right area

            // Volume: a rounded frosted capsule holding the slider with the
            // speaker glyph on its RIGHT — Quick Look's volume pill (measured
            // ~180×36pt, ~12pt off the right edge, sitting just under the top bar).
            let slider_w = 116.0;
            let ctrl_h = 18.0;
            let v_pad = 13.0;
            let spk_w = 17.0;
            let v_gap = 8.0;
            let cap_w = v_pad + slider_w + v_gap + spk_w + v_pad;
            let cap_h = 32.0;
            let cap_x = w - side - cap_w;
            let cap_y = h - top_bar - 4.0 - cap_h; // just below the top bar
            let vol_y = cap_y + (cap_h - ctrl_h) / 2.0;
            let v_top_right = NSAutoresizingMaskOptions::ViewMinXMargin
                | NSAutoresizingMaskOptions::ViewMinYMargin;

            let vol_cap = make_capsule(
                mtm,
                NSRect::new(NSPoint::new(cap_x, cap_y), NSSize::new(cap_w, cap_h)),
                cap_h / 2.0,
            );
            vol_cap.setAutoresizingMask(v_top_right);
            content.addSubview(&vol_cap);
            panel.ivars().pills.borrow_mut().push(vol_cap.clone());

            let slider_x = cap_x + v_pad;
            let slider = unsafe {
                NSSlider::sliderWithValue_minValue_maxValue_target_action(
                    1.0,
                    0.0,
                    1.0,
                    Some(&*panel),
                    Some(sel!(setVolume:)),
                    mtm,
                )
            };
            slider.setRefusesFirstResponder(true);
            // Apple's QL volume track fills WHITE, not the system-accent blue.
            slider.setTrackFillColor(Some(&NSColor::colorWithWhite_alpha(0.95, 1.0)));
            slider.setFrame(NSRect::new(
                NSPoint::new(slider_x, vol_y),
                NSSize::new(slider_w, ctrl_h),
            ));
            slider.setAutoresizingMask(v_top_right);
            content.addSubview(&slider);
            *panel.ivars().volume_slider.borrow_mut() = Some(slider);

            let spk_img = symbol_image("speaker.wave.2.fill", 13.0).unwrap_or_else(NSImage::new);
            let speaker = NSImageView::imageViewWithImage(&spk_img, mtm);
            speaker.setImageScaling(NSImageScaling::ScaleProportionallyDown);
            speaker.setContentTintColor(Some(&NSColor::colorWithWhite_alpha(0.92, 1.0)));
            speaker.setFrame(NSRect::new(
                NSPoint::new(slider_x + slider_w + v_gap, vol_y),
                NSSize::new(spk_w, ctrl_h),
            ));
            speaker.setAutoresizingMask(v_top_right);
            content.addSubview(&speaker);

            // Left-aligned text block right of the art (Apple's layout): the
            // bold filename on top, "Time: M:SS" beneath it, then the dim
            // key/BPM line. Anchored to the left content edge, vertically centred
            // in the content row, and left-anchored so it doesn't drift on
            // resize.
            let block_x = right_x;
            let block_w = (w - side - block_x).max(80.0);
            let left_anchor = NSAutoresizingMaskOptions::ViewMaxXMargin
                | NSAutoresizingMaskOptions::ViewMinYMargin
                | NSAutoresizingMaskOptions::ViewMaxYMargin;

            // Stack metrics — "Time:" over the dim key/BPM line, centred as a
            // group in the content row. The filename now lives in the TOP BAR
            // (like Apple's Quick Look), so it isn't in this block anymore.
            let time_h = 26.0;
            let info_h = 17.0;
            let line_gap = 3.0;
            let block_h = time_h + line_gap + info_h;
            let block_top = content_y + (content_h + block_h) / 2.0;
            let time_y = block_top - time_h;
            let info_y = time_y - line_gap - info_h;

            // "Time:  M:SS" — dim caption + bold value on one left-aligned row.
            let caption = make_hud_label(mtm);
            caption.setStringValue(&NSString::from_str("Time:"));
            caption.setFont(Some(&NSFont::systemFontOfSize_weight(15.0, 0.0)));
            caption.setTextColor(Some(&NSColor::secondaryLabelColor()));
            caption.setAlignment(NSTextAlignment::Left);
            caption.setFrame(NSRect::new(
                NSPoint::new(block_x, time_y),
                NSSize::new(48.0, time_h),
            ));
            caption.setAutoresizingMask(left_anchor);
            content.addSubview(&caption);

            let time_value = make_hud_label(mtm);
            time_value.setStringValue(&NSString::from_str("0:00"));
            time_value.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(15.0, 0.3)));
            time_value.setTextColor(Some(&NSColor::labelColor()));
            time_value.setAlignment(NSTextAlignment::Left);
            time_value.setFrame(NSRect::new(
                NSPoint::new(block_x + 50.0, time_y),
                NSSize::new(block_w - 50.0, time_h),
            ));
            time_value.setAutoresizingMask(left_anchor);
            content.addSubview(&time_value);
            *panel.ivars().time_value_label.borrow_mut() = Some(time_value);

            // Dim secondary line under "Time:": detected key/BPM. Empty (invisible)
            // until the background analysis lands, so it fades in a beat after open.
            let info = make_hud_label(mtm);
            info.setStringValue(&NSString::from_str(""));
            info.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(11.5, 0.0)));
            info.setTextColor(Some(&NSColor::tertiaryLabelColor()));
            info.setAlignment(NSTextAlignment::Left);
            info.setFrame(NSRect::new(
                NSPoint::new(block_x, info_y),
                NSSize::new(block_w, info_h),
            ));
            info.setAutoresizingMask(left_anchor);
            content.addSubview(&info);
            *panel.ivars().info_label.borrow_mut() = Some(info);

            // Draggable top strip — a big grab margin to move the window (the
            // title bar is hidden). Added before the top-bar controls so they
            // stay clickable on top of it.
            let drag_frame = NSRect::new(NSPoint::new(0.0, h - top_bar), NSSize::new(w, top_bar));
            let drag_region: Retained<DragRegion> =
                unsafe { msg_send![DragRegion::alloc(mtm), initWithFrame: drag_frame] };
            drag_region.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin,
            );
            content.addSubview(&drag_region);

            // ── Top bar: Quick-Look close / minimise controls (top-left) ──
            // Small grey discs (~14pt) like Apple's QL close button, near the
            // top-left corner.
            let ctrl_d = 16.0;
            let ctrl_y = h - top_bar + (top_bar - ctrl_d) / 2.0;
            let top_left = NSAutoresizingMaskOptions::ViewMinYMargin;

            let close_btn = make_window_control(mtm, "xmark", ctrl_d);
            close_btn.setFrame(NSRect::new(NSPoint::new(16.0, ctrl_y), NSSize::new(ctrl_d, ctrl_d)));
            unsafe {
                close_btn.setTarget(Some(&*panel));
                close_btn.setAction(Some(sel!(performClose:)));
            }
            close_btn.setAutoresizingMask(top_left);
            content.addSubview(&close_btn);

            let min_btn = make_window_control(mtm, "minus", ctrl_d);
            min_btn.setFrame(NSRect::new(
                NSPoint::new(16.0 + ctrl_d + 8.0, ctrl_y),
                NSSize::new(ctrl_d, ctrl_d),
            ));
            unsafe {
                min_btn.setTarget(Some(&*panel));
                min_btn.setAction(Some(sel!(performMiniaturize:)));
            }
            min_btn.setAutoresizingMask(top_left);
            content.addSubview(&min_btn);

            // ── Top bar: share + Export pill (right) ──────────────────────
            let export_w = 78.0;
            let export_h = 26.0;
            let export_x = w - side - export_w;
            let export = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str("Export"),
                    Some(&*panel),
                    Some(sel!(exportMenu:)),
                    mtm,
                )
            };
            export.setBezelStyle(NSBezelStyle::Push);
            export.setRefusesFirstResponder(true);
            export.setFrame(NSRect::new(
                NSPoint::new(export_x, h - top_bar + (top_bar - export_h) / 2.0),
                NSSize::new(export_w, export_h),
            ));
            export.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewMinXMargin
                    | NSAutoresizingMaskOptions::ViewMinYMargin,
            );
            content.addSubview(&export);
            *panel.ivars().export_button.borrow_mut() = Some(export);

            let gear_sz = 26.0;
            let gear_x = export_x - 9.0 - gear_sz;
            // Thin, dim cog — Apple's settings glyph is light-weight and quiet, not
            // a heavy semibold gear. Light weight + secondary colour keeps it subtle.
            let gear = symbol_button_weight(mtm, "gearshape", 15.0, -0.3, &*panel, sel!(openSettings:));
            gear.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
            gear.setFrame(NSRect::new(
                NSPoint::new(gear_x, h - top_bar + (top_bar - gear_sz) / 2.0),
                NSSize::new(gear_sz, gear_sz),
            ));
            gear.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewMinXMargin
                    | NSAutoresizingMaskOptions::ViewMinYMargin,
            );
            content.addSubview(&gear);
            *panel.ivars().gear_button.borrow_mut() = Some(gear);

            // ── Export status row (REAL determinate bar + "Exporting MP3…") ─
            // Shown ONLY while a background export/replace job runs, replacing
            // the gear + Export button + filename entirely (setHidden, not
            // overlapped) so nothing double-draws. Right-aligned to the Export
            // button's edge. The bar's `doubleValue` is driven every tick from
            // `export_progress` — genuine frames-encoded/bytes-written progress
            // (see export.rs's `Progress`), not an indeterminate spinner.
            let status_w = 190.0;
            let status_x = (export_x + export_w) - status_w;
            let row_h = 26.0;
            let row_y = h - top_bar + (top_bar - row_h) / 2.0;
            let label_h = 14.0;
            let bar_h = 6.0;
            let gap = 3.0;
            // Label on top, bar beneath it — stacked so the bar reads as
            // belonging to the label above it, not a separate control.
            let bar_y = row_y;
            let label_y = row_y + bar_h + gap;

            let bar = NSProgressIndicator::new(mtm);
            bar.setStyle(NSProgressIndicatorStyle::Bar);
            bar.setIndeterminate(false);
            bar.setMinValue(0.0);
            bar.setMaxValue(1.0);
            bar.setDoubleValue(0.0);
            bar.setFrame(NSRect::new(
                NSPoint::new(status_x, bar_y),
                NSSize::new(status_w, bar_h),
            ));
            bar.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewMinXMargin
                    | NSAutoresizingMaskOptions::ViewMinYMargin,
            );
            bar.setHidden(true);
            content.addSubview(&bar);
            *panel.ivars().export_spinner.borrow_mut() = Some(bar);

            let status_label = make_hud_label(mtm);
            status_label.setFont(Some(&NSFont::systemFontOfSize_weight(11.0, 0.0)));
            status_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
            status_label.setAlignment(NSTextAlignment::Left);
            status_label.setFrame(NSRect::new(
                NSPoint::new(status_x, label_y),
                NSSize::new(status_w, label_h),
            ));
            status_label.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewMinXMargin
                    | NSAutoresizingMaskOptions::ViewMinYMargin,
            );
            status_label.setHidden(true);
            content.addSubview(&status_label);
            *panel.ivars().export_status_label.borrow_mut() = Some(status_label);

            // ── Top bar: filename (centre-left, like Apple's QL title) ────────
            // Bold, just right of the close/minimise discs, truncating before the
            // gear so it never collides with the right-hand controls. The tick
            // keeps it in sync with the loaded file via the `name_label` ivar.
            let title_x = 16.0 + ctrl_d + 8.0 + ctrl_d + 14.0;
            let title_h = 20.0;
            let title_w = (gear_x - 12.0 - title_x).max(40.0);
            let name = make_hud_label(mtm);
            name.setStringValue(&NSString::from_str("WaveBrake"));
            name.setFont(Some(&NSFont::systemFontOfSize_weight(13.5, 0.3)));
            name.setTextColor(Some(&NSColor::labelColor()));
            name.setAlignment(NSTextAlignment::Left);
            name.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            // NSTextField sits its single line high in the frame, so a frame
            // centred on the disc row renders the text ~2pt above the disc glyphs.
            // Nudge the frame down to optically centre the title with the discs.
            name.setFrame(NSRect::new(
                NSPoint::new(title_x, h - top_bar + (top_bar - title_h) / 2.0 - 2.0),
                NSSize::new(title_w, title_h),
            ));
            name.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewWidthSizable
                    | NSAutoresizingMaskOptions::ViewMinYMargin,
            );
            content.addSubview(&name);
            *panel.ivars().name_label.borrow_mut() = Some(name);

            // ── Bottom transport bar ─────────────────────────────────────
            // Skip-back / play-pause / skip-forward (left), current time, the
            // waveform scrubber (middle), total time, then the speed menu — all
            // wrapped in one large encapsulating frosted pill, like Apple's QL.
            // Lift the whole transport pill off the bottom edge for a clear margin
            // (Apple leaves a comfortable gap under the pill). Inner controls are
            // centred on the PILL (pill_cy), not on the bar, so they ride up with it.
            let bar_bottom = 11.0;
            let bar_cap_h = bot_bar - bar_bottom - 3.0;
            let pill_cy = bar_bottom + bar_cap_h / 2.0;
            let bar_cap = make_capsule(
                mtm,
                NSRect::new(NSPoint::new(8.0, bar_bottom), NSSize::new((w - 16.0).max(1.0), bar_cap_h)),
                bar_cap_h / 2.0,
            );
            bar_cap.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMaxYMargin,
            );
            content.addSubview(&bar_cap);
            panel.ivars().pills.borrow_mut().push(bar_cap.clone());

            let btn = 30.0;
            let btn_y = pill_cy - btn / 2.0;
            let back_x = side;
            let play_x = back_x + btn + 6.0;
            let fwd_x = play_x + btn + 6.0;
            let bottom_left = NSAutoresizingMaskOptions::ViewMaxYMargin;
            let bottom_right =
                NSAutoresizingMaskOptions::ViewMinXMargin | NSAutoresizingMaskOptions::ViewMaxYMargin;

            let back =
                symbol_button(mtm, "gobackward.15", SKIP_SYMBOL_PT, &*panel, sel!(skipBack:));
            back.setFrame(NSRect::new(NSPoint::new(back_x, btn_y), NSSize::new(btn, btn)));
            back.setAutoresizingMask(bottom_left);
            content.addSubview(&back);

            let play =
                symbol_button(mtm, "play.fill", PLAY_SYMBOL_PT, &*panel, sel!(togglePlay:));
            play.setFrame(NSRect::new(NSPoint::new(play_x, btn_y), NSSize::new(btn, btn)));
            play.setAutoresizingMask(bottom_left);
            content.addSubview(&play);
            *panel.ivars().play_button.borrow_mut() = Some(play);

            let fwd =
                symbol_button(mtm, "goforward.15", SKIP_SYMBOL_PT, &*panel, sel!(skipFwd:));
            fwd.setFrame(NSRect::new(NSPoint::new(fwd_x, btn_y), NSSize::new(btn, btn)));
            fwd.setAutoresizingMask(bottom_left);
            content.addSubview(&fwd);

            // Playback-speed menu (far right, the `>>` glyph).
            let to_end = symbol_button(mtm, "chevron.forward.2", SKIP_SYMBOL_PT, &*panel, sel!(speedMenu:));
            let to_end_x = w - side - btn;
            to_end.setFrame(NSRect::new(NSPoint::new(to_end_x, btn_y), NSSize::new(btn, btn)));
            to_end.setAutoresizingMask(bottom_right);
            content.addSubview(&to_end);

            // Current time (after the buttons) — plus selection length when a
            // trim is active. Tabular digits.
            let label_h = 18.0;
            // NSTextField top-aligns its single line, so a frame-centered label
            // renders the glyphs ~3pt high; nudge down to optically center the
            // time text with the button glyphs.
            let label_y = pill_cy - label_h / 2.0 - 2.0;
            let cur_w = 44.0; // just the M:SS / MM:SS time — keeps it tight
            let cur_x = fwd_x + btn + 9.0;
            let cur = make_hud_label(mtm);
            cur.setStringValue(&NSString::from_str("0:00"));
            cur.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(11.0, 0.0)));
            cur.setTextColor(Some(&NSColor::colorWithWhite_alpha(0.96, 0.85)));
            cur.setAlignment(NSTextAlignment::Left);
            cur.setFrame(NSRect::new(NSPoint::new(cur_x, label_y), NSSize::new(cur_w, label_h)));
            cur.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMaxYMargin);
            content.addSubview(&cur);
            *panel.ivars().cur_time_label.borrow_mut() = Some(cur);

            // Total duration — right-aligned, just left of the skip-to-end button.
            let total_w = 48.0;
            let total_x = to_end_x - 7.0 - total_w;
            let total = make_hud_label(mtm);
            total.setStringValue(&NSString::from_str("0:00"));
            total.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(11.0, 0.0)));
            total.setTextColor(Some(&NSColor::colorWithWhite_alpha(0.96, 0.85)));
            total.setAlignment(NSTextAlignment::Right);
            total.setFrame(NSRect::new(NSPoint::new(total_x, label_y), NSSize::new(total_w, label_h)));
            total.setAutoresizingMask(bottom_right);
            content.addSubview(&total);
            *panel.ivars().total_time_label.borrow_mut() = Some(total);

            // Waveform — the SMALL horizontal scrubber filling the middle of the
            // transport bar (the existing view: click/drag seeks, end grips trim).
            let wf_x = cur_x + cur_w + 7.0;
            let wf_h = 30.0;
            let wf_frame = NSRect::new(
                NSPoint::new(wf_x, pill_cy - wf_h / 2.0),
                NSSize::new((total_x - 8.0 - wf_x).max(1.0), wf_h),
            );
            if let Some(waveform) = WaveformView::new(
                mtm,
                Rc::clone(&self.ivars().player),
                Rc::clone(&trim),
                Rc::clone(&hover),
                wf_frame,
            ) {
                waveform.setAutoresizingMask(
                    NSAutoresizingMaskOptions::ViewWidthSizable
                        | NSAutoresizingMaskOptions::ViewMaxYMargin,
                );
                content.addSubview(&waveform);
                *panel.ivars().waveform.borrow_mut() = Some(waveform);
            }

            // Take over resize layout ourselves: snapshot each subview's design
            // frame (at 575×309) and disable AppKit's per-element autoresizing.
            // `windowDidResize:` scales these frames as one so the UI zooms with
            // the window instead of leaving fixed-size pieces stranded.
            content.setAutoresizesSubviews(false);
            let mut snapshot = panel.ivars().scaled_views.borrow_mut();
            let subs = content.subviews();
            for view in subs.iter() {
                let frame = view.frame();
                snapshot.push((view, frame));
            }
            drop(snapshot);
        }

        // Drive the HUD + waveform refresh at ~30 fps.
        unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                1.0 / 30.0,
                &panel,
                sel!(tick:),
                None,
                true,
            );
        }
        panel.apply_appearance();
        panel
    }
}

/// Parse a `"x,y"` origin spec (e.g. from `SKIM_PANEL_ORIGIN`) into a point.
fn parse_origin(spec: &std::ffi::OsStr) -> Option<(f64, f64)> {
    let s = spec.to_str()?;
    let (x, y) = s.split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}

/// A non-editable, transparent-background HUD label. Font/colour/frame are set
/// by the caller.
fn make_hud_label(mtm: MainThreadMarker) -> Retained<NSTextField> {
    let l = NSTextField::new(mtm);
    l.setEditable(false);
    l.setSelectable(false);
    l.setBezeled(false);
    l.setDrawsBackground(false);
    l
}

/// An SF-Symbol image at `point` size (semibold, medium scale). White tinting is
/// applied at the button level via `contentTintColor`. `None` only if the symbol
/// name isn't available on this OS — callers fall back gracefully.
fn symbol_image(name: &str, point: f64) -> Option<Retained<NSImage>> {
    symbol_image_weight(name, point, 0.4) // ≈ semibold (transport glyphs)
}

/// Like `symbol_image` but with an explicit SF-Symbol weight (NSFont weight
/// scale: regular = 0.0, light = -0.4, semibold = 0.4).
fn symbol_image_weight(name: &str, point: f64, weight: f64) -> Option<Retained<NSImage>> {
    let base =
        NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(name), None)?;
    let cfg = NSImageSymbolConfiguration::configurationWithPointSize_weight_scale(
        point,
        weight,
        NSImageSymbolScale::Medium,
    );
    // Keep the unconfigured image if the configuration somehow can't apply.
    base.imageWithSymbolConfiguration(&cfg).or(Some(base))
}

/// A borderless, image-only SF-Symbol button wired to `action` on `target`,
/// white-tinted. Refuses first responder so the panel keeps the keyboard
/// (Spacebar / arrows). If the symbol is unavailable, falls back to a titled
/// button so the control still exists and fires its action.
fn symbol_button(
    mtm: MainThreadMarker,
    sym: &str,
    point: f64,
    target: &AnyObject,
    action: Sel,
) -> Retained<NSButton> {
    let button = match symbol_image(sym, point) {
        Some(img) => unsafe {
            NSButton::buttonWithImage_target_action(&img, Some(target), Some(action), mtm)
        },
        None => unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(sym),
                Some(target),
                Some(action),
                mtm,
            )
        },
    };
    button.setBordered(false);
    button.setImagePosition(NSCellImagePosition::ImageOnly);
    // Default: light glyph (transport controls live on the always-dark pill).
    // The share button, which sits on the window backdrop, overrides this with a
    // semantic colour so it adapts to light/dark.
    button.setContentTintColor(Some(&NSColor::colorWithWhite_alpha(0.96, 1.0)));
    button.setRefusesFirstResponder(true);
    button
}

/// A borderless SF-Symbol button at an explicit weight — used for the quiet,
/// thin top-bar cog (the default `symbol_button` is semibold, too heavy here).
fn symbol_button_weight(
    mtm: MainThreadMarker,
    sym: &str,
    point: f64,
    weight: f64,
    target: &AnyObject,
    action: Sel,
) -> Retained<NSButton> {
    let button = match symbol_image_weight(sym, point, weight) {
        Some(img) => unsafe {
            NSButton::buttonWithImage_target_action(&img, Some(target), Some(action), mtm)
        },
        None => unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(sym),
                Some(target),
                Some(action),
                mtm,
            )
        },
    };
    button.setBordered(false);
    button.setImagePosition(NSCellImagePosition::ImageOnly);
    button.setRefusesFirstResponder(true);
    button
}

// ── Album-art rendering helpers ──────────────────────────────────────

/// Build an `NSImage` from encoded image bytes (JPEG/PNG/…). `None` if the bytes
/// don't decode to a valid image.
fn image_from_bytes(bytes: &[u8]) -> Option<Retained<NSImage>> {
    let data = NSData::with_bytes(bytes);
    NSImage::initWithData(NSImage::alloc(), &data)
}

/// Show `cover` filling the rounded art view (no placeholder tile/tint).
/// A rounded translucent "capsule" — Quick Look groups the volume control and
/// the transport row inside these frosted pills. A subtle lighter fill on the
/// dark window; `radius` = height/2 makes it a pill.
fn make_capsule(mtm: MainThreadMarker, frame: NSRect, radius: f64) -> Retained<NSView> {
    let v = NSView::new(mtm);
    v.setFrame(frame);
    v.setWantsLayer(true);
    if let Some(layer) = v.layer() {
        layer.setCornerRadius(radius);
        layer.setBackgroundColor(Some(&NSColor::colorWithWhite_alpha(0.0, 0.32).CGColor()));
    }
    v
}

/// A Quick-Look-style round window control. The whole thing — grey disc + thin
/// dark glyph — is DRAWN into one image so the X / − are perfectly centred and
/// thin (SF Symbols were off-centre and clunky). The caller sets the
/// frame + target/action.
fn make_window_control(mtm: MainThreadMarker, symbol: &str, diameter: f64) -> Retained<NSButton> {
    let btn = NSButton::new(mtm);
    if let Some(img) = disc_control_image(symbol, diameter) {
        btn.setImage(Some(&img));
    }
    btn.setImagePosition(NSCellImagePosition::ImageOnly);
    btn.setBordered(false);
    btn.setRefusesFirstResponder(true);
    btn
}

/// Draw a `diameter`² image: a medium-grey filled disc with a thin, round-capped
/// dark glyph (`xmark` → ×, `minus` → −) centred dead-on by construction.
#[allow(deprecated)] // lockFocus is fine for a fixed-size single-display control
fn disc_control_image(symbol: &str, d: f64) -> Option<Retained<NSImage>> {
    let img = NSImage::initWithSize(NSImage::alloc(), NSSize::new(d, d));
    img.lockFocus();
    let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(d, d));
    NSColor::colorWithWhite_alpha(0.62, 1.0).set();
    NSBezierPath::bezierPathWithOvalInRect(rect).fill();

    NSColor::colorWithWhite_alpha(0.22, 1.0).set();
    let p = NSBezierPath::new();
    p.setLineWidth((d * 0.085).max(1.1));
    p.setLineCapStyle(NSLineCapStyle::Round);
    let c = d / 2.0;
    if symbol == "minus" {
        let m = d * 0.27;
        p.moveToPoint(NSPoint::new(c - m, c));
        p.lineToPoint(NSPoint::new(c + m, c));
    } else {
        let s = d * 0.19;
        p.moveToPoint(NSPoint::new(c - s, c - s));
        p.lineToPoint(NSPoint::new(c + s, c + s));
        p.moveToPoint(NSPoint::new(c - s, c + s));
        p.lineToPoint(NSPoint::new(c + s, c - s));
    }
    p.stroke();
    img.unlockFocus();
    Some(img)
}

fn apply_cover_art(view: &NSImageView, cover: &NSImage) {
    view.setImage(Some(cover));
    view.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
    view.setContentTintColor(None);
    if let Some(layer) = view.layer() {
        layer.setBackgroundColor(None);
    }
}

/// Render the beamed-eighth-notes glyph (♫, U+266B) to a grey image — Apple's
/// generic "no artwork" mark. SF Symbols only ships the SINGLE `music.note`, so
/// we draw the real beamed-pair glyph via a detached label cached to a bitmap.
fn beamed_note_image(point: f64) -> Option<Retained<NSImage>> {
    let mtm = MainThreadMarker::new()?;
    let tf = NSTextField::new(mtm);
    tf.setStringValue(&NSString::from_str("\u{266B}"));
    tf.setFont(Some(&NSFont::systemFontOfSize_weight(point, 0.0)));
    tf.setTextColor(Some(&NSColor::colorWithWhite_alpha(0.70, 1.0)));
    tf.setBezeled(false);
    tf.setDrawsBackground(false);
    tf.setEditable(false);
    tf.sizeToFit();
    let size = tf.frame().size;
    if size.width < 1.0 || size.height < 1.0 {
        return None;
    }
    let bounds = NSRect::new(NSPoint::new(0.0, 0.0), size);
    let rep = tf.bitmapImageRepForCachingDisplayInRect(bounds)?;
    tf.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
    let img = NSImage::new();
    img.setSize(size);
    img.addRepresentation(&rep);
    Some(img)
}

/// Draw Apple's placeholder: a LIGHT near-white rounded tile with the centered
/// medium-grey **beamed-note** glyph — exactly how Quick Look shows an audio
/// file with no embedded artwork (a light square that stands out on the dark
/// window).
fn apply_placeholder_art(view: &NSImageView) {
    view.setImage(beamed_note_image(150.0).as_deref());
    view.setImageScaling(NSImageScaling::ScaleProportionallyDown);
    // The glyph colour is baked into the rendered bitmap, so no tint.
    view.setContentTintColor(None);
    if let Some(layer) = view.layer() {
        let tile = NSColor::colorWithWhite_alpha(0.93, 1.0);
        layer.setBackgroundColor(Some(&tile.CGColor()));
    }
}

/// Losslessly trim `src`'s selection `[in_s, out_s]` to `out`, dispatching on the
/// source container. Err if the format has no lossless writer (the caller should
/// fall back to MP3). Shared by the ⇧E export and the Replace-Original flow.
fn lossless_trim_to(
    src: &Path,
    in_s: f64,
    out_s: f64,
    out: &Path,
    progress: &export::Progress,
) -> Result<(), String> {
    match src
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "wav" => export::lossless_trim_wav(src, in_s, out_s, out, progress),
        "aif" | "aiff" | "aifc" => export::lossless_trim_aiff(src, in_s, out_s, out, progress),
        "mp3" => export::lossless_trim_mp3(src, in_s, out_s, out, progress),
        "flac" => export::trim_flac(src, in_s, out_s, out, progress),
        other => Err(format!("no lossless trimmer for .{other}")),
    }
}

/// Print the current Finder selection's POSIX path, for scripting and testing.
/// Exits 0 with the path on success; exits 1 (with a diagnostic on stderr) when
/// nothing is selected or Apple Events are not authorized — see `finder.rs` on
/// the silent -1743 case. Never hangs or panics.
fn finder_selection_cli() -> i32 {
    match finder::current_finder_selection() {
        Some(path) => {
            println!("{}", path.display());
            0
        }
        None => {
            eprintln!(
                "no Finder selection (or Apple Events not authorized — -1743; \
                 expected from an unsigned `cargo run` binary, see finder.rs)"
            );
            1
        }
    }
}

/// Silent decode self-check. Returns a process exit code.
fn decode_check(path: Option<&str>) -> i32 {
    let Some(path) = path else {
        eprintln!("usage: skim-agent --decode-check <file>");
        return 2;
    };
    match playback::decode_file(Path::new(path)) {
        Ok(d) => {
            let frames = d.planar.iter().map(Vec::len).min().unwrap_or(0);
            println!(
                "ok  rate={} ch={} frames={} dur={:.3}s  {}",
                d.sample_rate,
                d.channels,
                frames,
                frames as f64 / d.sample_rate as f64,
                path,
            );
            0
        }
        Err(e) => {
            eprintln!("FAIL {path}: {e}");
            1
        }
    }
}

/// Headless key/BPM analysis: decode a file, analyze it, print the result, exit.
/// `--analyze <file>` → e.g. `120 BPM  ·  A min   <file>`.
fn analyze_cli(path: Option<&str>) -> i32 {
    let Some(path) = path else {
        eprintln!("usage: skim-agent --analyze <file>");
        return 2;
    };
    let decoded = match playback::decode_file(Path::new(path)) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("decode {path}: {e}");
            return 1;
        }
    };
    let info = analysis::analyze(&decoded.planar, decoded.sample_rate);
    let bpm = info
        .bpm
        .map(|b| format!("{} BPM", b.round() as i32))
        .unwrap_or_else(|| "— BPM".to_string());
    let key = info.key.unwrap_or_else(|| "—".to_string());
    println!("{bpm}  ·  {key}   {path}");
    0
}

enum ExportKind {
    Mp3,
    Wav,
}

/// Headless export: decode a file and write a selection (or the whole thing) as
/// MP3 or WAV. `--export-mp3 <in> <out> [kbps] [in_s] [out_s]`.
fn export_cli(args: &[String], kind: ExportKind) -> i32 {
    let (Some(input), Some(output)) = (args.get(2), args.get(3)) else {
        eprintln!("usage: skim-agent --export-mp3|--export-wav <in> <out> [kbps] [in_s] [out_s]");
        return 2;
    };

    let decoded = match playback::decode_file(Path::new(input)) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("decode {input}: {e}");
            return 1;
        }
    };

    let kbps: u16 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(192);
    let sel = match (
        args.get(5).and_then(|s| s.parse::<f64>().ok()),
        args.get(6).and_then(|s| s.parse::<f64>().ok()),
    ) {
        (Some(a), Some(b)) => {
            if !(a >= 0.0 && b > a + 1e-3) {
                eprintln!("invalid selection: need 0 ≤ in_s < out_s (got {a} .. {b})");
                return 2;
            }
            editing::Selection::from_seconds(&decoded, a, b)
        }
        _ => editing::Selection::whole(&decoded),
    };

    let progress = export::Progress::new(); // headless CLI — nothing polls this
    let result = match kind {
        ExportKind::Mp3 => export::encode_mp3(&decoded, sel, kbps, Path::new(output), &progress),
        ExportKind::Wav => export::export_wav(&decoded, sel, Path::new(output), &progress),
    };

    match result {
        Ok(()) => {
            println!(
                "wrote {output}  ({} frames, {:.3}s)",
                sel.frames(),
                sel.frames() as f64 / decoded.sample_rate as f64,
            );
            0
        }
        Err(e) => {
            eprintln!("export failed: {e}");
            1
        }
    }
}

enum TrimKind {
    Wav,
    Aiff,
    Mp3,
    Flac,
}

impl TrimKind {
    fn flag(&self) -> &'static str {
        match self {
            TrimKind::Wav => "--trim-wav",
            TrimKind::Aiff => "--trim-aiff",
            TrimKind::Mp3 => "--trim-mp3",
            TrimKind::Flac => "--trim-flac",
        }
    }
    /// How the cut is achieved — for the success line.
    fn method(&self) -> &'static str {
        match self {
            TrimKind::Wav => "lossless byte-copy",
            TrimKind::Aiff => "lossless byte-copy",
            TrimKind::Mp3 => "frame-aligned, no re-encode",
            TrimKind::Flac => "lossless re-encode",
        }
    }
}

/// Headless lossless trim, one entry point per format:
/// `--trim-{wav,aiff,mp3,flac} <in> <out> <in_s> <out_s>`. Each writer keeps the
/// audio bit-exact where the container allows it (WAV/AIFF byte-copy, MP3 whole
/// frames); FLAC decodes and re-encodes (no generation loss, not byte-identical).
fn trim_cli(args: &[String], kind: TrimKind) -> i32 {
    let (Some(input), Some(output), Some(a), Some(b)) = (
        args.get(2),
        args.get(3),
        args.get(4).and_then(|s| s.parse::<f64>().ok()),
        args.get(5).and_then(|s| s.parse::<f64>().ok()),
    ) else {
        eprintln!("usage: skim-agent {} <in> <out> <in_s> <out_s>", kind.flag());
        return 2;
    };
    if !(a >= 0.0 && b > a + 1e-3) {
        eprintln!("invalid selection: need 0 ≤ in_s < out_s (got {a} .. {b})");
        return 2;
    }
    let (inp, outp) = (Path::new(input), Path::new(output));
    let progress = export::Progress::new(); // headless CLI — nothing polls this
    let result = match kind {
        TrimKind::Wav => export::lossless_trim_wav(inp, a, b, outp, &progress),
        TrimKind::Aiff => export::lossless_trim_aiff(inp, a, b, outp, &progress),
        TrimKind::Mp3 => export::lossless_trim_mp3(inp, a, b, outp, &progress),
        TrimKind::Flac => export::trim_flac(inp, a, b, outp, &progress),
    };
    match result {
        Ok(()) => {
            println!("trimmed {output}  ({a:.3}s..{b:.3}s, {})", kind.method());
            0
        }
        Err(e) => {
            eprintln!("trim failed: {e}");
            1
        }
    }
}

/// Headless waveform render (thumbnail / visual check):
/// `--render-shot <audio> <out.bmp> [w h playhead in out]`. Fractions in 0..1.
fn render_shot_cli(args: &[String]) -> i32 {
    let (Some(audio), Some(out)) = (args.get(2), args.get(3)) else {
        eprintln!("usage: skim-agent --render-shot <audio> <out.bmp> [w h playhead in out]");
        return 2;
    };
    let w = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(1208usize);
    let h = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(364usize);
    let playhead = args.get(6).and_then(|s| s.parse().ok()).unwrap_or(0.42f32);
    let in_f = args.get(7).and_then(|s| s.parse().ok()).unwrap_or(0.18f32);
    let out_f = args.get(8).and_then(|s| s.parse().ok()).unwrap_or(0.72f32);
    match waveform::render_offscreen_bmp(Path::new(audio), Path::new(out), w, h, playhead, in_f, out_f)
    {
        Ok(()) => {
            println!("wrote {out}  ({w}x{h})");
            0
        }
        Err(e) => {
            eprintln!("render failed: {e}");
            1
        }
    }
}

/// Begin loading `path` into the shared player **without blocking** — the decode
/// runs on a background thread and playback starts (from the panel's timer, via
/// `poll_decode`) the moment the PCM is ready. The single place an open begins —
/// shared by the launch-arg / `wavebrake://` entry points and the Finder watcher.
fn play_into(player: &SharedPlayer, path: &Path) {
    let mut guard = player.borrow_mut();
    let p = guard.get_or_insert_with(Player::new);
    p.open(path);
    eprintln!("[skim] opening {} (decoding in background)", path.display());
}

/// Resolve an incoming URL to a local file path. `file://` URLs resolve
/// directly; a `wavebrake://…` URL is treated as carrying the file path.
fn url_to_path(url: &NSURL) -> Option<PathBuf> {
    let path = url.path()?;
    let s = path.to_string();
    if s.is_empty() {
        None
    } else {
        Some(PathBuf::from(s))
    }
}

/// Format seconds as `M:SS`.
fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// Render detected key/BPM for the HUD, e.g. `96 BPM · A min`. Shows whichever
/// of the two was found; empty when neither is.
/// Format the detected key/BPM line, scaling the BPM by the playback `rate` so
/// it tracks the speed control live (the pitch-preserving key is unchanged by
/// speed, so only the BPM moves). Pass `rate = 1.0` for the unscaled value.
fn format_track_info_scaled(info: &analysis::TrackInfo, rate: f32) -> String {
    let bpm = info.bpm.map(|b| (b * rate).round() as i32);
    match (bpm, info.key.as_deref()) {
        (Some(b), Some(k)) => format!("{b} BPM · {k}"),
        (Some(b), None) => format!("{b} BPM"),
        (None, Some(k)) => k.to_string(),
        (None, None) => String::new(),
    }
}

// ────────────────────────────── main ─────────────────────────────

fn main() {
    // Headless sub-commands — no GUI, no audio output. Useful for testing the
    // decode/export pipeline and for scripting.
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--decode-check") => {
            std::process::exit(decode_check(args.get(2).map(String::as_str)))
        }
        Some("--analyze") => std::process::exit(analyze_cli(args.get(2).map(String::as_str))),
        Some("--finder-selection") => std::process::exit(finder_selection_cli()),
        Some("--export-mp3") => std::process::exit(export_cli(&args, ExportKind::Mp3)),
        Some("--export-wav") => std::process::exit(export_cli(&args, ExportKind::Wav)),
        Some("--trim-wav") => std::process::exit(trim_cli(&args, TrimKind::Wav)),
        Some("--trim-aiff") => std::process::exit(trim_cli(&args, TrimKind::Aiff)),
        Some("--trim-mp3") => std::process::exit(trim_cli(&args, TrimKind::Mp3)),
        Some("--trim-flac") => std::process::exit(trim_cli(&args, TrimKind::Flac)),
        Some("--render-shot") => std::process::exit(render_shot_cli(&args)),
        Some("--check-updates") => {
            // Headless test hook for the self-updater's JSON parsing against the
            // real GitHub API — no GUI needed.
            match updater::fetch_latest() {
                Some(info) => {
                    println!("latest: v{} -> {}", info.version, info.download_url);
                    std::process::exit(0);
                }
                None => {
                    eprintln!("no update info (offline, no releases, or parse failure)");
                    std::process::exit(1);
                }
            }
        }
        _ => {}
    }

    let mtm = MainThreadMarker::new().expect("skim-agent must start on the main thread");
    let app = NSApplication::sharedApplication(mtm);

    let delegate = AppDelegate::new(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));

    // `setDelegate:` holds the delegate weakly — keep our strong ref alive across
    // the entire run loop, then drop it once `run()` returns at termination.
    app.run();
    drop(delegate);
}
