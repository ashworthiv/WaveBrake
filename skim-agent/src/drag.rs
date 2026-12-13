//! DAW drag-out — drag the current audio out of the panel and drop it into a
//! DAW (Ableton, Logic, …) as a real audio file.
//!
//! Hard-won constraints; each one fails
//! *silently* if ignored:
//!   * `NSFilePromiseProvider` does NOT work — DAWs don't implement
//!     `NSFilePromiseReceiver`. We write a REAL temp file and drag it as an
//!     `NSPasteboardTypeFileURL`. A file `NSURL` is itself a pasteboard writer
//!     that emits exactly that type, so handing the URL to an `NSDraggingItem`
//!     is the whole story.
//!   * We start the drag with `beginDraggingSessionWithItems:event:source:`
//!     via an `NSDraggingItem` — never by writing to the pasteboard directly.
//!   * The drag *source* must advertise `.copy` for the external
//!     (`forLocal: false` / `OutsideApplication`) context or the DAW refuses
//!     the drop (it defaults to `NSDragOperationNone`). That conformance lives
//!     on `SkimPanel` in `main.rs`.
//!   * We NEVER delete the temp file in the drag completion handler — Ableton
//!     reads it asynchronously *after* the drop returns. The previous drag's
//!     temp is removed when the NEXT drag starts (and at graceful quit).

use std::path::{Path, PathBuf};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::AnyThread;
use objc2_app_kit::{
    NSDraggingItem, NSDraggingSource, NSEvent, NSPasteboardWriting, NSView, NSWorkspace,
};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSString, NSURL};

/// Side of the (square) drag image, in points.
const DRAG_IMAGE_SIDE: f64 = 48.0;

/// Create a fresh, unique temp directory to hold one drag's payload file.
///
/// Each drag gets its own directory so the file inside can keep a clean name
/// (the DAW sees e.g. `demo_tone_30s.wav`) while never colliding with the
/// previous drag's still-being-read file.
pub fn new_drag_dir() -> Result<PathBuf, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("skim-drag-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| format!("create temp dir: {e}"))?;
    Ok(dir)
}

/// Remove a previous drag's temp directory (and the file inside it).
/// Best-effort: on macOS `unlink` succeeds even if a DAW still has the file
/// open — the inode survives until that reader closes it.
pub fn remove_drag_dir(path: &Path) {
    let dir = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    let _ = std::fs::remove_dir_all(dir);
}

/// Begin a copy drag carrying `file` (a real on-disk WAV) out of `view`.
/// `source` is the panel, which conforms to `NSDraggingSource`.
pub fn begin_file_drag(
    view: &NSView,
    event: &NSEvent,
    source: &ProtocolObject<dyn NSDraggingSource>,
    file: &Path,
) {
    let path_str = NSString::from_str(&file.to_string_lossy());
    let url = NSURL::fileURLWithPath(&path_str);

    // A file `NSURL` is an `NSPasteboardWriting`; for a file URL it writes the
    // `NSPasteboardTypeFileURL` flavor the DAW expects.
    let writer: &ProtocolObject<dyn NSPasteboardWriting> = ProtocolObject::from_ref(&*url);
    let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), writer);

    // Place the drag image under the cursor (in the view's coordinate space).
    let loc_view = view.convertPoint_fromView(event.locationInWindow(), None);
    let frame = NSRect::new(
        NSPoint::new(
            loc_view.x - DRAG_IMAGE_SIDE / 2.0,
            loc_view.y - DRAG_IMAGE_SIDE / 2.0,
        ),
        NSSize::new(DRAG_IMAGE_SIDE, DRAG_IMAGE_SIDE),
    );
    let icon: Retained<_> = NSWorkspace::sharedWorkspace().iconForFile(&path_str);
    let contents: &AnyObject = &icon;
    // SAFETY: `contents` is an `NSImage`, the type `setDraggingFrame:contents:`
    // expects for a drag-item image.
    unsafe { item.setDraggingFrame_contents(frame, Some(contents)) };

    let items = NSArray::from_retained_slice(&[item]);
    let session = view.beginDraggingSessionWithItems_event_source(&items, event, source);
    // On a cancelled/failed drop, slide the image home instead of vanishing.
    session.setAnimatesToStartingPositionsOnCancelOrFail(true);
}
