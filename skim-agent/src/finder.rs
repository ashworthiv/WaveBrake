//! Finder integration — resolve and watch the user's current Finder selection.
//!
//! WaveBrake is a *previewer*: it wants the file the user has highlighted in Finder.
//! macOS exposes no public, sandbox-safe "what is selected in Finder" API, so we
//! go through Finder's scripting interface via **Scripting Bridge**
//! (`SBApplication`) — never `NSAppleScript`, which is main-thread-only and >2×
//! slower. objc2 ships no generated Finder/Scripting-Bridge
//! bindings, so every call here is an untyped `msg_send!` against a
//! runtime-looked-up class. The `ScriptingBridge` framework is linked in
//! `build.rs`.
//!
//! ## Permissions — the silent -1743 trap
//! The Hardened Runtime (mandatory for notarization) blocks Apple Events unless
//! the app carries the `com.apple.security.automation.apple-events` entitlement
//! plus an `NSAppleEventsUsageDescription` string. Those live in
//! `Skim.entitlements` / `Info.plist`, but they only take effect in the **signed
//! `.app` bundle**. A bare `cargo run` binary is unsigned, so Apple Events fail
//! with **-1743** ("not allowed to send Apple events"). Scripting Bridge
//! swallows that failure and hands us `nil`, which we map to `None`. So at dev
//! time this returns `None`; from the installed, signed app (after the one-time
//! Automation TCC prompt) it returns the real path. Either way it never hangs or
//! panics — a clean `None` is the failure mode.
//!
//! ## Why polling, not AXObserver
//! The lowest-latency design is an `AXObserver` push trigger on Finder plus
//! Scripting Bridge to resolve the path — but AX needs the higher-friction
//! Accessibility permission, can fail right after Finder launches, and ties us
//! to CoreFoundation run-loop plumbing. A Scripting-Bridge-only polling mode
//! avoids all of that, so that is what [`watch`] ships: a calm NSTimer
//! poll that can never hang and needs no extra permission. An AX push trigger is
//! a future latency optimization layered on the same `current_finder_selection`.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyClass, AnyObject, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_foundation::{MainThreadMarker, NSObject, NSObjectProtocol, NSString, NSTimer, NSURL};

/// Resolve the file the user currently has selected in Finder, if any.
///
/// Returns the first selected item's POSIX path. AppleScript's
/// `POSIX path of (selection as alias)` errors on 0 or >1 selections because
/// `alias` is singular; going through the Scripting Bridge array and
/// taking index 0 is the safe equivalent — 0 selections yield `None`, and a
/// multi-selection simply previews the first item.
///
/// Returns `None` (never panics, never blocks) when nothing is selected or when
/// Apple Events are not authorized — see the module docs on -1743.
pub fn current_finder_selection() -> Option<PathBuf> {
    // Everything Scripting Bridge hands back is +0/autoreleased. Bound those
    // objects to one drain with an explicit pool: a synchronous Apple Event can
    // pump the run loop while it waits for Finder's reply, and our own pool keeps
    // these proxies valid across that pumping until we've copied out a PathBuf.
    autoreleasepool(|_pool| unsafe {
        // True iff `obj` (non-null) implements `selector`. `respondsToSelector:`
        // is a real NSObject method, so this `msg_send!` is always well-formed —
        // it's how we keep the dynamic SB calls below from faulting.
        let responds_to = |obj: *mut AnyObject, selector: Sel| -> bool {
            !obj.is_null() && msg_send![obj, respondsToSelector: selector]
        };
        // Materialize a Scripting Bridge value: an `SBObject` *specifier* is
        // resolved to its real value with `-get` (which sends the Apple Event);
        // anything already concrete (or nil) passes through. Returns nil when the
        // Apple Event fails (e.g. -1743) or there is nothing to resolve.
        let materialize = |obj: *mut AnyObject| -> *mut AnyObject {
            if responds_to(obj, sel!(get)) {
                msg_send![obj, get]
            } else {
                obj
            }
        };

        // Linked via build.rs, so the class is registered; absence => no Finder.
        let sb_class = AnyClass::get(c"SBApplication")?;
        let bundle_id = NSString::from_str("com.apple.Finder");
        let finder: *mut AnyObject =
            msg_send![sb_class, applicationWithBundleIdentifier: &*bundle_id];
        if finder.is_null() {
            return None;
        }

        // Scripting Bridge resolves accessors like `selection`/`URL` *dynamically*
        // — the receiver is a generic SBScriptableApplication proxy, so they are
        // not real methods. A direct `msg_send![finder, selection]` trips objc2's
        // debug message check ("method not found"), and the result is an untyped
        // `SBObject` *specifier* (lacking the `SBElementArray` typing a generated
        // header would give it). So: dispatch the accessors via the genuine
        // NSObject `performSelector:`, then materialize the specifier into a real
        // value with `-get` (a real `SBObject` method) before touching it as an
        // array. `respondsToSelector:` guards keep every `msg_send!` aimed at a
        // method that actually exists, so neither objc2's debug check nor the
        // runtime can fault — in dev the `-get` Apple Event fails with -1743 and
        // returns nil, which falls through to `None`.

        // `selection` → an SBObject specifier; `-get` materializes it to an NSArray.
        let selection: *mut AnyObject = msg_send![finder, performSelector: sel!(selection)];
        let items = materialize(selection);
        if items.is_null() {
            return None;
        }
        // SBElementArray / NSArray respond to `count`/`objectAtIndex:`. 0 selections
        // → None; for a multi-selection we preview the first (`as alias` is
        // singular, so taking item 1 is the safe equivalent).
        if !responds_to(items, sel!(count)) {
            return None;
        }
        let count: usize = msg_send![items, count];
        if count == 0 {
            return None;
        }
        let item: *mut AnyObject = msg_send![items, objectAtIndex: 0usize];
        if item.is_null() {
            return None;
        }

        // Finder's `item.URL` is an NSString like "file:///Users/…/clip.mp3" —
        // dynamically resolved too, and possibly itself a specifier, so `-get` it.
        let url_obj: *mut AnyObject = msg_send![item, performSelector: sel!(URL)];
        let url_str = materialize(url_obj) as *mut NSString;
        if url_str.is_null() {
            return None;
        }
        let url_str: &NSString = &*url_str;

        // NSURL resolves the "file://…" form (and any percent-encoding) to POSIX.
        let url = NSURL::URLWithString(url_str)?;
        let path = url.path()?.to_string();
        (!path.is_empty()).then(|| PathBuf::from(path))
    })
}

/// Extensions WaveBrake can decode (the Symphonia formats it's built with). Used to
/// filter the [`watch`] callback so highlighting a PDF or a folder in Finder
/// never kicks off audio playback.
pub fn is_audio_path(path: &Path) -> bool {
    const AUDIO_EXTS: &[&str] = &[
        "mp3", "wav", "aif", "aiff", "aifc", "m4a", "aac", "flac", "ogg", "oga",
    ];
    path.extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|e| AUDIO_EXTS.contains(&e.as_str()))
}

// ─────────────────────────── Polling watcher ──────────────────────────

/// Callback fired when the Finder selection changes to a new path.
type SelectionCallback = Box<dyn Fn(PathBuf)>;

struct WatcherIvars {
    /// Last path we reported, so we fire only on an actual change.
    last: RefCell<Option<PathBuf>>,
    on_change: SelectionCallback,
}

define_class!(
    // Plain NSObject — it exists only to be the NSTimer's target. Main-thread
    // only: it's driven by the main run loop and touches main-thread state.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "SkimFinderWatcher"]
    #[ivars = WatcherIvars]
    struct FinderWatcher;

    unsafe impl NSObjectProtocol for FinderWatcher {}

    impl FinderWatcher {
        // NSTimer tick: read the selection, and on a real change report it once.
        #[unsafe(method(poll:))]
        fn poll(&self, _timer: &NSTimer) {
            let Some(path) = current_finder_selection() else {
                return;
            };
            let changed = self.ivars().last.borrow().as_deref() != Some(path.as_path());
            if !changed {
                return;
            }
            *self.ivars().last.borrow_mut() = Some(path.clone());
            (self.ivars().on_change)(path);
        }
    }
);

impl FinderWatcher {
    fn new(mtm: MainThreadMarker, on_change: SelectionCallback) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(WatcherIvars {
            last: RefCell::new(None),
            on_change,
        });
        unsafe { msg_send![super(this), init] }
    }
}

/// Start polling the Finder selection every `interval_secs`, invoking
/// `on_change` whenever it changes to a new path.
///
/// Fire-and-forget: the scheduled NSTimer is retained by the run loop and in turn
/// retains the watcher, so both live for the rest of the process — there is
/// nothing to keep alive at the call site. Must be called on the main thread
/// (NSTimer schedules onto the current run loop).
pub fn watch<F>(mtm: MainThreadMarker, interval_secs: f64, on_change: F)
where
    F: Fn(PathBuf) + 'static,
{
    let watcher = FinderWatcher::new(mtm, Box::new(on_change));
    unsafe {
        NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
            interval_secs,
            &watcher,
            sel!(poll:),
            None,
            true,
        );
    }
}
