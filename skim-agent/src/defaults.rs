//! "Make WaveBrake the default audio player" — register WaveBrake as the system handler
//! for audio file types via LaunchServices, replacing Music/QuickTime.
//!
//! Uses the classic `LSSetDefaultRoleHandlerForContentType` API. It's marked
//! deprecated (macOS 12+ points at the async `NSWorkspace` variant) but it's the
//! simplest synchronous "set by bundle id" call and still works — exactly what a
//! Settings button needs. The handler is identified by bundle id, so this only
//! takes effect when WaveBrake runs from its installed `.app` bundle (LaunchServices
//! has to know where `com.skim.agent` lives); from a bare dev binary it returns
//! an error, which the UI surfaces.

use objc2::rc::Retained;
use objc2_foundation::NSString;

// LaunchServices lives in the CoreServices umbrella framework. NSString is
// toll-free bridged with CFString, so we pass `&NSString` where the C API wants
// a `CFStringRef`.
#[link(name = "CoreServices", kind = "framework")]
extern "C" {
    fn LSSetDefaultRoleHandlerForContentType(
        in_content_type: *const NSString,
        in_role: u32,
        in_handler_bundle_id: *const NSString,
    ) -> i32;
    fn LSCopyDefaultRoleHandlerForContentType(
        in_content_type: *const NSString,
        in_role: u32,
    ) -> *mut NSString;
}

/// `kLSRolesAll` — claim every role (viewer/editor/shell) for the type.
const KLS_ROLES_ALL: u32 = 0xFFFF_FFFF;

/// WaveBrake's bundle identifier (must match Info.plist `CFBundleIdentifier`).
const BUNDLE_ID: &str = "com.wavebrake.agent";

/// Audio UTIs WaveBrake claims — kept in lockstep with Info.plist
/// `CFBundleDocumentTypes`. The REAL UTIs macOS assigns (WAV is
/// `com.microsoft.waveform-audio`, m4a is `com.apple.m4a-audio`), verified with
/// `mdls`, not the ones you'd guess.
const AUDIO_UTIS: &[&str] = &[
    "public.mp3",
    "com.microsoft.waveform-audio",
    "public.aiff-audio",
    "com.apple.m4a-audio",
    "public.mpeg-4-audio",
    "org.xiph.flac",
    "org.xiph.ogg-audio",
];

/// Make WaveBrake the default handler for every audio type it claims. Returns the
/// count set, or an error string if LaunchServices refused them all (typically
/// because the running binary isn't the registered `.app` bundle).
pub fn set_default_audio_handler() -> Result<usize, String> {
    let bundle = NSString::from_str(BUNDLE_ID);
    let mut ok = 0usize;
    let mut last_err = 0i32;
    for uti in AUDIO_UTIS {
        let ct = NSString::from_str(uti);
        let status =
            unsafe { LSSetDefaultRoleHandlerForContentType(&*ct, KLS_ROLES_ALL, &*bundle) };
        if status == 0 {
            ok += 1;
        } else {
            last_err = status;
        }
    }
    if ok == 0 {
        Err(format!(
            "LaunchServices refused (OSStatus {last_err}). Install WaveBrake to /Applications and launch it once, then try again."
        ))
    } else {
        Ok(ok)
    }
}

/// Whether WaveBrake is already the default handler (checks the representative `mp3`
/// type). Used to label the Settings button.
pub fn is_default_audio_handler() -> bool {
    let ct = NSString::from_str("public.mp3");
    let raw = unsafe { LSCopyDefaultRoleHandlerForContentType(&*ct, KLS_ROLES_ALL) };
    if raw.is_null() {
        return false;
    }
    // Copy API returns +1 — adopt it so it's released on drop.
    let handler = unsafe { Retained::from_raw(raw) };
    handler
        .map(|h| h.to_string().eq_ignore_ascii_case(BUNDLE_ID))
        .unwrap_or(false)
}
