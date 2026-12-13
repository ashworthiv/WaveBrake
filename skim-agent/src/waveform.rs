//! Waveform — a direct `CAMetalLayer` view (no wgpu, no winit).
//!
//! The decision is locked to hand-rolled Metal: we create a `CAMetalLayer`
//! ourselves on the main thread, hand it to a tiny vertex/fragment pipeline
//! (MSL compiled at runtime), and redraw the peak envelope, the QuickTime-style
//! trim brackets, and the playhead every tick. Everything here is main-thread
//! only — the layer/drawable lifecycle must never leave it.
//!
//! Look: rounded-cap bars (Voice-Memos/QuickTime aesthetic) drawn with an SDF
//! fragment shader, the *played* span in the system accent and the rest muted.
//! The layer is **non-opaque** and clears to transparent, so the panel's
//! `NSVisualEffectView` shows through as frosted glass between the bars. All
//! primitives are anti-aliased rounded rectangles emitted by one `push_rrect`
//! helper and composited premultiplied-over.
//!
//! Trim: the live `Trim` selection (shared with the panel) is drawn as a
//! systemYellow rounded frame with grab handles at each end; everything outside
//! the selection is darkened by a translucent overlay.
//!
//! Layout: a `WaveformView` (NSView subclass) is made *layer-hosting* for our
//! `CAMetalLayer`. Backing-scale changes are wired through
//! `viewDidChangeBackingProperties` and `setFrameSize:` so the drawable always
//! matches the panel's points × scale — omitting that renders at the wrong
//! scale when the panel moves between displays.
//!
//! First-frame caveat (wgpu#9430-class): the very first frame can be dropped in
//! a non-activating panel. We sidestep it by redrawing continuously from the
//! panel's timer — even if frame 0 is lost, frame 1 lands within ~33 ms.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;

/// Which trim handle the mouse is over: 0 = none, 1 = in (left), 2 = out (right).
/// Shared between the panel (sets it on mouse-move) and the waveform (highlights
/// the grip).
pub type SharedHover = Rc<Cell<u8>>;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, DefinedClass, MainThreadOnly};

use objc2_app_kit::{NSColor, NSColorSpace, NSEvent, NSView};
use objc2_foundation::{MainThreadMarker, NSRect, NSSize, NSString};
use objc2_metal::{
    MTLBlendFactor, MTLBlendOperation, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder,
    MTLCommandQueue, MTLCreateSystemDefaultDevice, MTLDevice, MTLLibrary, MTLLoadAction, MTLOrigin,
    MTLPixelFormat, MTLPrimitiveType, MTLRegion, MTLRenderCommandEncoder, MTLRenderPassDescriptor,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLResourceOptions, MTLSize,
    MTLStorageMode, MTLStoreAction, MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};

use crate::editing::SharedTrim;
use crate::playback::SharedPlayer;

// ──────────────────────────── Palette ────────────────────────────
// Straight-alpha RGBA. The pipeline blends premultiplied-over a transparent
// clear, so alpha is real: it controls how much frosted glass shows through.

/// Unplayed bars — a cool light grey that reads on the dark HUD material.
const MUTED: [f32; 4] = [0.74, 0.78, 0.84, 0.85];
/// Bars OUTSIDE the trim selection — darker + more transparent, pushed back so
/// the selected span is the focus.
const MUTED_OUT: [f32; 4] = [0.55, 0.58, 0.65, 0.34];
/// Light-mode variants — dark bars / playhead / frame read on a light backdrop.
const MUTED_LIGHT: [f32; 4] = [0.42, 0.45, 0.52, 0.90];
const PLAYHEAD_LIGHT: [f32; 4] = [0.13, 0.13, 0.16, 0.92];
const FRAME_IDLE_LIGHT: [f32; 4] = [0.30, 0.32, 0.38, 0.22];

fn muted(dark: bool) -> [f32; 4] {
    if dark {
        MUTED
    } else {
        MUTED_LIGHT
    }
}
fn playhead_color(dark: bool) -> [f32; 4] {
    if dark {
        PLAYHEAD
    } else {
        PLAYHEAD_LIGHT
    }
}
fn frame_idle(dark: bool) -> [f32; 4] {
    if dark {
        FRAME_IDLE
    } else {
        FRAME_IDLE_LIGHT
    }
}
/// Idle centre line (nothing loaded).
const MUTED_FAINT: [f32; 4] = [0.62, 0.67, 0.74, 0.45];
/// Playhead — bright, distinct from the yellow brackets.
const PLAYHEAD: [f32; 4] = [1.0, 1.0, 1.0, 0.95];
/// Grip handle bar just outside each bracket end, in three states:
/// REST — at the extreme, untrimmed, not hovered: faint grey (like the idle
///   bracket); TRIM — that side pulled in (active) but not hovered: a dimmed
///   yellow; HOVER — hovered or being dragged: full bright yellow.
const GRIP_REST: [f32; 4] = [0.70, 0.73, 0.80, 0.22];
const GRIP_TRIM: [f32; 4] = [0.99, 0.81, 0.17, 0.50];
const GRIP_HOVER: [f32; 4] = [1.0, 0.84, 0.20, 0.98];

/// Fallback accent (macOS default blue) if the system colour won't resolve.
const ACCENT_FALLBACK: [f32; 4] = [0.0, 0.48, 1.0, 1.0];
/// Apple's native trim-bar yellow, measured straight off QuickTime's trimmer
/// (`rgb(254, 207, 45)`). Used verbatim — `systemYellow` is a touch more
/// saturated and reads slightly off next to the real thing.
const TRIM_YELLOW: [f32; 4] = [0.996, 0.812, 0.176, 1.0];
/// Neutral grey for the resting (untrimmed) trim frame — barely-there until the
/// user actually grabs a grip (then it goes solid yellow), matching macOS Quick
/// Look. Kept very faint so the perimeter only whispers "you can trim here".
const FRAME_IDLE: [f32; 4] = [0.66, 0.69, 0.76, 0.16];

/// Vertical headroom: a full-scale peak reaches this fraction of the half-height.
/// Leaves the waveform floating clear of the trim-frame connectors.
const AMP: f32 = 0.68;
/// Bar width and centre-to-centre pitch, in logical points (Voice-Memos scale).
// Sized in DRAWABLE PIXELS (not points) so the bars stay crisp at 1x
// (non-retina) — point-sized 1.3px bars turn to sub-pixel mush there. Fixed px
// means retina simply gets proportionally more bars (denser, SoundCloud-style),
// while 1x gets fewer, clean ones.
const BAR_W_PX: f32 = 1.9; // bar width, drawable px
const BAR_PITCH_PX: f32 = 3.4; // centre-to-centre, drawable px
/// Trim-frame metrics, logical points — a slim yellow rounded border with neat
/// bracket end-caps (Apple's look, but sized for WaveBrake's compact scrubber so the
/// sides stay sleek, not chunky).
const GRIP_W_PT: f32 = 6.0; // bracket end-cap width (slim)
/// Horizontal inset (logical points) of the waveform + selection from each edge,
/// leaving room for the end-caps. PUBLIC so the panel's mouse→fraction mapping
/// can mirror it exactly (else dragging a handle jumps off the cursor).
pub const WAVEFORM_INSET_PT: f32 = GRIP_W_PT + 3.0;
const SEL_EDGE_PT: f32 = 1.6; // top/bottom connector half-thickness (~3.2pt border)
const GRIP_OVERHANG_PT: f32 = 1.0; // end-caps stand just barely proud of the border
const GRIP_CORNER_PT: f32 = 2.5; // rounded-rect end-cap corners
const PLAYHEAD_W_PT: f32 = 2.0;
/// Vertical inset of the trim frame from the view's top/bottom edges — small, so
/// the yellow frame hugs nearly the full height like Apple's.
const SEL_INSET_FRAC: f32 = 0.06;

/// MSL source compiled at runtime. Each primitive is a rounded rectangle: the
/// vertex carries its clip position plus the per-pixel local offset, the rect's
/// half-extents and corner radius (all in drawable px), and a straight-alpha
/// colour. The fragment evaluates a rounded-rect SDF for crisp, resolution-
/// independent anti-aliasing and outputs premultiplied colour.
const SHADER_SRC: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct VertexIn {
    packed_float2 position;   // clip space
    packed_float2 local;      // px offset from rect centre (incl. AA pad)
    packed_float2 halfsize;   // px half-extents of the rect
    float          radius;    // px corner radius
    float          border;    // px border thickness (0 = filled, >0 = outline)
    packed_float4 color;      // straight-alpha rgba
};

struct VertexOut {
    float4 position [[position]];
    float2 local;
    float2 halfsize;
    float  radius;
    float  border;
    float4 color;
};

vertex VertexOut skim_wave_vertex(const device VertexIn* verts [[buffer(0)]],
                                  uint vid [[vertex_id]]) {
    VertexOut out;
    out.position = float4(float2(verts[vid].position), 0.0, 1.0);
    out.local    = float2(verts[vid].local);
    out.halfsize = float2(verts[vid].halfsize);
    out.radius   = verts[vid].radius;
    out.border   = verts[vid].border;
    out.color    = float4(verts[vid].color);
    return out;
}

fragment float4 skim_wave_fragment(VertexOut in [[stage_in]]) {
    float2 q = abs(in.local) - in.halfsize + in.radius;
    float d  = min(max(q.x, q.y), 0.0) + length(max(q, float2(0.0))) - in.radius;
    float aa = max(fwidth(d), 1e-4);
    float cov;
    if (in.border > 0.0) {
        // Outline: the ring between the outer edge (d=0) and the inner edge
        // (d=-border) — one continuous stroked shape, no seams.
        float outer = 1.0 - smoothstep(-aa, aa, d);
        float inner = 1.0 - smoothstep(-aa, aa, d + in.border);
        cov = clamp(outer - inner, 0.0, 1.0);
    } else {
        cov = 1.0 - smoothstep(-aa, aa, d);
    }
    float a = in.color.a * cov;
    return float4(in.color.rgb * a, a); // premultiplied
}
"#;

/// One vertex: clip position + SDF params + colour. `repr(C)` packs to 48 bytes,
/// matched exactly by the `packed_*` MSL struct above (no padding either side).
#[repr(C)]
#[derive(Clone, Copy)]
struct Vertex {
    pos: [f32; 2],
    local: [f32; 2],
    half: [f32; 2],
    radius: f32,
    border: f32,
    color: [f32; 4],
}

/// Append one anti-aliased rounded rect, centred at `(cx, cy)` with half-extents
/// `(hw, hh)` and corner `radius` — all in **drawable px**, origin top-left. The
/// quad is expanded by a small pad so the SDF's AA band isn't clipped at the
/// edge. `w_px`/`h_px` are the drawable size, used to map px → clip space.
#[allow(clippy::too_many_arguments)]
fn push_rrect(
    v: &mut Vec<Vertex>,
    cx: f32,
    cy: f32,
    hw: f32,
    hh: f32,
    radius: f32,
    color: [f32; 4],
    w_px: f32,
    h_px: f32,
) {
    push_rrect_b(v, cx, cy, hw, hh, radius, 0.0, color, w_px, h_px);
}

/// Like [`push_rrect`] but `border > 0` draws only the outline (a single
/// continuous stroked rounded rect — no overlapping pieces, no seams).
#[allow(clippy::too_many_arguments)]
fn push_rrect_b(
    v: &mut Vec<Vertex>,
    cx: f32,
    cy: f32,
    hw: f32,
    hh: f32,
    radius: f32,
    border: f32,
    color: [f32; 4],
    w_px: f32,
    h_px: f32,
) {
    if hw <= 0.0 || hh <= 0.0 {
        return;
    }
    let r = radius.clamp(0.0, hw.min(hh));
    const PAD: f32 = 1.5; // px of AA headroom around the shape
    let ex = hw + PAD;
    let ey = hh + PAD;
    // CCW quad as two triangles; local offsets include the pad.
    let corners = [
        (-ex, -ey),
        (ex, -ey),
        (ex, ey),
        (-ex, -ey),
        (ex, ey),
        (-ex, ey),
    ];
    for (lx, ly) in corners {
        let px = cx + lx;
        let py = cy + ly;
        v.push(Vertex {
            pos: [px / w_px * 2.0 - 1.0, 1.0 - py / h_px * 2.0],
            local: [lx, ly],
            half: [hw, hh],
            radius: r,
            border,
            color,
        });
    }
}

/// Build the rounded-rect primitive list for one frame: bars (played span in
/// `accent`, rest `MUTED`), the dim overlay outside `[in_f, out_f]`, the yellow
/// trim frame + handles, and the playhead. Pure geometry — shared by the live
/// view and the offscreen renderer. `w`/`h` are drawable px; `scale` is px/pt.
#[allow(clippy::too_many_arguments)]
fn build_waveform_vertices(
    peaks: &[(f32, f32)],
    playhead: f32,
    has_audio: bool,
    in_f: f32,
    out_f: f32,
    accent: [f32; 4],
    yellow: [f32; 4],
    w: f32,
    h: f32,
    scale: f32,
    dark: bool,
    hover: u8,
) -> Vec<Vertex> {
    let muted = muted(dark);
    if w <= 1.0 || h <= 1.0 {
        return Vec::new();
    }
    let cy = h * 0.5;
    let usable_half = h * 0.5 * AMP;
    let bar_hw = (BAR_W_PX * 0.5).max(0.6);
    let n = peaks.len();
    let mut v = Vec::with_capacity(n * 6 + 96);

    // Trim-frame metrics up front — needed to inset the bars clear of the caps.
    let frame_top = h * SEL_INSET_FRAC;
    let frame_bot = h * (1.0 - SEL_INSET_FRAC);
    let frame_cy = (frame_top + frame_bot) * 0.5;
    let frame_hh = (frame_bot - frame_top) * 0.5;
    let edge = (SEL_EDGE_PT * scale).max(1.5);
    let grip_hw = (GRIP_W_PT * 0.5 * scale).max(5.0);
    // End-caps stand a touch proud of the connectors (Apple's brackets overhang).
    let cap_hh = frame_hh + GRIP_OVERHANG_PT * scale;

    // Horizontal inset: the waveform + the whole selection live inside
    // `[pad, w-pad]`, so the bracket end-caps sit in the margin and never overlap
    // the first/last bars. A FIXED point inset (so the mouse mapping in the panel
    // can mirror it exactly — see WAVEFORM_INSET_PT).
    let pad = (WAVEFORM_INSET_PT * scale).min(w * 0.25);
    let content_w = (w - 2.0 * pad).max(1.0);

    // ── 1. Bars ──────────────────────────────────────────────────────
    if has_audio && n > 0 {
        let inv_n = 1.0 / n as f32;
        for (i, &(lo, hi)) in peaks.iter().enumerate() {
            let center = (i as f32 + 0.5) * inv_n;
            let x = pad + center * content_w;
            // Symmetric pill: the larger magnitude of the min/max envelope.
            let amp = hi.max(0.0).max((-lo).max(0.0)).min(1.0);
            let half_h = (amp * usable_half).max(bar_hw);
            // Accent (played) only WITHIN the trim selection. Bars OUTSIDE the
            // in/out markers are pushed back further (darker + more transparent)
            // so the selection reads as the focus; never blue out there.
            let within = center >= in_f && center < out_f;
            let color = if !within {
                MUTED_OUT
            } else if center <= playhead {
                accent
            } else {
                muted
            };
            push_rrect(&mut v, x, cy, bar_hw, half_h, bar_hw, color, w, h);
        }
    } else if !has_audio {
        // Idle: a faint centre line so the panel never looks broken.
        push_rrect(&mut v, w * 0.5, cy, w * 0.5, bar_hw, bar_hw, MUTED_FAINT, w, h);
        return v;
    }

    // Selection geometry in px, within the inset content region.
    let in_x = pad + in_f * content_w;
    let out_x = pad + out_f * content_w;

    // Outside the selection is set off purely by the muted (non-blue) bars and
    // the yellow frame — no dark scrim. G never wants a dark-grey box.

    // ── Trim frame — ONE continuous stroked rounded-rect (a single outline, so
    // no overlapping pieces, no seams, no darker corners), wrapping the selection
    // with a grip handle just outside each end. Barely-there grey until trimmed.
    let frame_cx = (in_x + out_x) * 0.5;
    let frame_hw = ((out_x - in_x) * 0.5 + grip_hw).clamp(grip_hw, w * 0.5 - 1.0);
    let border = edge.max(1.0); // slim outline (half the old thickness)
    let frame_corner = (GRIP_CORNER_PT * scale + edge).min(cap_hh).min(frame_hw);
    push_rrect_b(&mut v, frame_cx, frame_cy, frame_hw, cap_hh, frame_corner, border, yellow, w, h);

    // Grip handles — a dark bar just OUTSIDE each end of the frame, ALWAYS shown
    // so the brackets read as grabbable, brightening on hover. `hover`: 1 = left
    // (in), 2 = right (out).
    let g_hw = (1.1 * scale).max(0.8);
    let g_hh = cap_hh * 0.62;
    let g_off = frame_hw + g_hw + 1.0 * scale; // sits past the frame's outer edge
    // When ANY side is trimmed the whole frame is yellow, so BOTH grips go dim
    // yellow (not just the moved one); the hovered/dragged grip is bright yellow;
    // a fully-untrimmed resting grip is faint grey.
    let trimmed = !(in_f <= 0.002 && out_f >= 0.998);
    for (gx, hovered) in [(frame_cx - g_off, hover == 1), (frame_cx + g_off, hover == 2)] {
        let c = if hovered {
            GRIP_HOVER
        } else if trimmed {
            GRIP_TRIM
        } else {
            GRIP_REST
        };
        push_rrect(&mut v, gx, frame_cy, g_hw, g_hh, g_hw, c, w, h);
    }

    // ── 4. Playhead — clamped to the selection's inner edges [in_x, out_x] so it
    // never rides over a cap, only meets its inner edge.
    let ph_hw = (PLAYHEAD_W_PT * 0.5 * scale).max(0.75);
    let ph_x = (pad + playhead * content_w).clamp(in_x, out_x.max(in_x));
    push_rrect(&mut v, ph_x, frame_cy, ph_hw, frame_hh, ph_hw, playhead_color(dark), w, h);

    v
}

/// Resolve an `NSColor` to straight-alpha sRGB components, or `default` if the
/// colour can't be converted (e.g. a pattern/catalog colour off-screen).
fn nscolor_rgba(color: &NSColor, default: [f32; 4]) -> [f32; 4] {
    let srgb = NSColorSpace::sRGBColorSpace();
    let Some(c) = color.colorUsingColorSpace(&srgb) else {
        return default;
    };
    let (mut r, mut g, mut b, mut a) = (0.0f64, 0.0f64, 0.0f64, 1.0f64);
    // SAFETY: `c` is an RGB-space colour, so all four component pointers are valid.
    unsafe { c.getRed_green_blue_alpha(&mut r, &mut g, &mut b, &mut a) };
    [r as f32, g as f32, b as f32, a as f32]
}

// ──────────────────────────── View ───────────────────────────────

pub struct WaveformIvars {
    player: SharedPlayer,
    /// Live trim selection, shared with the panel (which edits it).
    trim: SharedTrim,
    /// Which trim handle the mouse is hovering: 0 none, 1 in (left), 2 out
    /// (right). Set by the panel's `mouseMoved:`, read here to highlight the grip.
    hover: SharedHover,
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    layer: Retained<CAMetalLayer>,
    /// System accent (played span) and systemYellow (trim frame), resolved once.
    accent: [f32; 4],
    yellow: [f32; 4],
    /// Cached min/max envelope, rebinned only when the file or bucket count changes.
    peaks: RefCell<Vec<(f32, f32)>>,
    /// Decoded frame count the cache was built for (content signature).
    cached_frames: Cell<u64>,
    /// Bucket count the cache was built for.
    cached_buckets: Cell<usize>,
    /// Last drawable size (px) we configured — avoids redundant reallocations.
    drawable_px: Cell<(f64, f64)>,
}

define_class!(
    // NSView subclass that hosts our CAMetalLayer. Main-thread only.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "SkimWaveformView"]
    #[ivars = WaveformIvars]
    pub struct WaveformView;

    impl WaveformView {
        // Backing-scale / screen change → re-fit the drawable, then redraw.
        #[unsafe(method(viewDidChangeBackingProperties))]
        fn view_did_change_backing_properties(&self) {
            let _: () = unsafe { msg_send![super(self), viewDidChangeBackingProperties] };
            self.update_drawable_size();
            self.redraw();
        }

        // Panel resize → re-fit the drawable, then redraw.
        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, new_size: NSSize) {
            let _: () = unsafe { msg_send![super(self), setFrameSize: new_size] };
            self.update_drawable_size();
            self.redraw();
        }

        // The window is movable-by-background, but the waveform is interactive:
        // opt out so a click here scrubs / trims (bubbles to the panel's mouseDown)
        // instead of dragging the whole window.
        #[unsafe(method(mouseDownCanMoveWindow))]
        fn mouse_down_can_move_window(&self) -> bool {
            false
        }

        // Act on the FIRST click even when the window isn't active: otherwise the
        // click that would grab a trim bracket is swallowed just activating the
        // window, forcing an annoying second click. Returning true here delivers
        // that first click straight to the trim/scrub handler.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }
    }
);

impl WaveformView {
    /// Build the Metal stack and a layer-hosting view, or `None` if Metal is
    /// unavailable (caller then keeps the text-only HUD). `trim` is the shared
    /// selection the brackets render.
    pub fn new(
        mtm: MainThreadMarker,
        player: SharedPlayer,
        trim: SharedTrim,
        hover: SharedHover,
        frame: NSRect,
    ) -> Option<Retained<WaveformView>> {
        let device = MTLCreateSystemDefaultDevice()?;
        let queue = device.newCommandQueue()?;
        let pixel_format = MTLPixelFormat::BGRA8Unorm;
        let pipeline = build_pipeline(&device, pixel_format)?;

        let layer = CAMetalLayer::new();
        layer.setDevice(Some(&device));
        layer.setPixelFormat(pixel_format);
        layer.setFramebufferOnly(true);
        // Non-opaque so the frosted-glass NSVisualEffectView shows through the
        // transparent clear between bars.
        layer.setOpaque(false);
        // Leave presentsWithTransaction = false and allowsNextDrawableTimeout =
        // true (both defaults). Combining PWT=true with timeout=NO hangs the
        // main thread on sleep/wake — never do it.

        // Resolve system colours once, under the app's current appearance.
        let accent = nscolor_rgba(&NSColor::controlAccentColor(), ACCENT_FALLBACK);
        let yellow = TRIM_YELLOW;

        let ivars = WaveformIvars {
            player,
            trim,
            hover,
            device,
            queue,
            pipeline,
            layer: layer.clone(),
            accent,
            yellow,
            peaks: RefCell::new(Vec::new()),
            cached_frames: Cell::new(u64::MAX), // force the first rebin
            cached_buckets: Cell::new(0),
            drawable_px: Cell::new((0.0, 0.0)),
        };
        let this = WaveformView::alloc(mtm).set_ivars(ivars);
        let view: Retained<WaveformView> = unsafe { msg_send![super(this), initWithFrame: frame] };

        // Layer-hosting: set the layer first, then opt in. AppKit will not
        // manage this layer for us — we own its size/scale/contents.
        view.setLayer(Some(&layer));
        view.setWantsLayer(true);
        view.update_drawable_size();
        Some(view)
    }

    /// Backing scale: window's factor if attached, else the layer's current
    /// scale, else 2.0 (Retina default).
    fn current_scale(&self) -> f64 {
        if let Some(window) = self.window() {
            let s = window.backingScaleFactor();
            if s > 0.0 {
                return s;
            }
        }
        let cs = self.ivars().layer.contentsScale();
        if cs > 0.0 {
            cs
        } else {
            2.0
        }
    }

    /// One peak bucket per `BAR_PITCH_PX` of DRAWABLE width — so a 1x display
    /// gets fewer, crisp bars and a retina display proportionally more.
    fn bucket_count(&self) -> usize {
        let px = self.bounds().size.width * self.current_scale();
        ((px / BAR_PITCH_PX as f64).floor() as usize).clamp(1, 4096)
    }

    /// Re-fit `contentsScale` + `drawableSize` to points × scale, only when it
    /// actually changed. Wrong scale here = blurry/cropped rendering.
    fn update_drawable_size(&self) {
        let iv = self.ivars();
        let scale = self.current_scale();
        let size = self.bounds().size;
        let w = (size.width * scale).max(1.0);
        let h = (size.height * scale).max(1.0);
        if iv.drawable_px.get() != (w, h) {
            iv.layer.setContentsScale(scale);
            iv.layer.setDrawableSize(NSSize::new(w, h));
            iv.drawable_px.set((w, h));
        }
    }

    /// Snapshot transport state, refresh the peak cache if the file changed, and
    /// re-sync the shared trim to the current source length. Returns
    /// `(playhead_fraction, has_audio)`.
    fn snapshot(&self) -> (f32, bool) {
        let iv = self.ivars();
        let buckets = self.bucket_count();
        let guard = iv.player.borrow();
        match guard.as_ref() {
            Some(player) => {
                let frames = player.frame_count();
                if frames != iv.cached_frames.get() || buckets != iv.cached_buckets.get() {
                    *iv.peaks.borrow_mut() = player.peaks(buckets);
                    iv.cached_frames.set(frames);
                    iv.cached_buckets.set(buckets);
                }
                // Keep the trim selection in step with the loaded source. A new
                // file (or an async decode finishing) resets it to the whole file.
                iv.trim.borrow_mut().sync(frames);
                let duration = player.duration_seconds();
                let frac = if duration > 0.0 {
                    (player.current_seconds() / duration).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                (frac, frames > 0)
            }
            None => {
                if iv.cached_frames.get() != 0 {
                    iv.peaks.borrow_mut().clear();
                    iv.cached_frames.set(0);
                    iv.cached_buckets.set(0);
                }
                iv.trim.borrow_mut().sync(0);
                (0.0, false)
            }
        }
    }

    /// Build the primitive list for this view's current state, delegating the
    /// geometry to [`build_waveform_vertices`] (shared with offscreen render).
    fn build_vertices(&self, playhead: f32, has_audio: bool) -> Vec<Vertex> {
        let iv = self.ivars();
        let (w_px, h_px) = iv.drawable_px.get();
        let scale = self.current_scale() as f32;
        let trim = iv.trim.borrow();
        let whole = trim.is_whole();
        // When whole (untrimmed, within tolerance), render as the full clip: no
        // dim, full played-fill range, and a neutral grey frame. systemYellow
        // (and the dim outside the selection) only once actually trimmed.
        let (in_f, out_f) = if whole { (0.0, 1.0) } else { trim.fractions() };
        // The waveform always sits on the (always-dark, contrasting) transport
        // pill, so it stays light-themed in BOTH light and dark window modes.
        let dark = true;
        let frame = if whole { frame_idle(dark) } else { iv.yellow };
        drop(trim);
        let hover = iv.hover.get();
        let peaks = iv.peaks.borrow();
        build_waveform_vertices(
            &peaks, playhead, has_audio, in_f, out_f, iv.accent, frame, w_px as f32,
            h_px as f32, scale, dark, hover,
        )
    }

    /// Render one frame: clear, draw the vertex list, present. Safe to call from
    /// the panel's timer; a dropped drawable just skips this frame.
    pub fn redraw(&self) {
        self.update_drawable_size();
        let iv = self.ivars();

        let (playhead, has_audio) = self.snapshot();
        let verts = self.build_vertices(playhead, has_audio);

        let Some(drawable) = iv.layer.nextDrawable() else {
            return; // timed out — the next tick will draw
        };
        let texture = drawable.texture();

        let pass = MTLRenderPassDescriptor::new();
        let color0 = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        color0.setTexture(Some(&texture));
        color0.setLoadAction(MTLLoadAction::Clear);
        // Fully transparent clear: the Metal layer composites OVER the transport
        // pill behind it, so a transparent clear shows the pill unchanged and the
        // bars float seamlessly inside it — any non-zero tint would stack on the
        // pill's own and read as a lighter box.
        color0.setClearColor(MTLClearColor {
            red: 0.0,
            green: 0.0,
            blue: 0.0,
            alpha: 0.0,
        });
        color0.setStoreAction(MTLStoreAction::Store);

        let Some(command_buffer) = iv.queue.commandBuffer() else {
            return;
        };
        let Some(encoder) = command_buffer.renderCommandEncoderWithDescriptor(&pass) else {
            return;
        };
        encoder.setRenderPipelineState(&iv.pipeline);

        if !verts.is_empty() {
            let byte_len = std::mem::size_of_val(verts.as_slice());
            let ptr = NonNull::new(verts.as_ptr() as *mut c_void).expect("vertex buffer non-null");
            if let Some(buffer) = unsafe {
                iv.device.newBufferWithBytes_length_options(
                    ptr,
                    byte_len,
                    MTLResourceOptions::StorageModeShared,
                )
            } {
                unsafe { encoder.setVertexBuffer_offset_atIndex(Some(&buffer), 0, 0) };
                unsafe {
                    encoder.drawPrimitives_vertexStart_vertexCount(
                        MTLPrimitiveType::Triangle,
                        0,
                        verts.len(),
                    )
                };
            }
        }

        encoder.endEncoding();
        command_buffer.presentDrawable(ProtocolObject::from_ref(&*drawable));
        command_buffer.commit();
    }
}

/// Compile the MSL and build the render pipeline with premultiplied-over
/// blending (so the transparent clear and translucent overlays composite onto
/// the frosted-glass backdrop). `None` if compilation or pipeline creation fails.
fn build_pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
    pixel_format: MTLPixelFormat,
) -> Option<Retained<ProtocolObject<dyn MTLRenderPipelineState>>> {
    let source = NSString::from_str(SHADER_SRC);
    let library = match device.newLibraryWithSource_options_error(&source, None) {
        Ok(library) => library,
        Err(err) => {
            eprintln!("[skim] waveform shader compile failed: {err:?}");
            return None;
        }
    };
    let vertex_fn = library.newFunctionWithName(&NSString::from_str("skim_wave_vertex"))?;
    let fragment_fn = library.newFunctionWithName(&NSString::from_str("skim_wave_fragment"))?;

    let descriptor = MTLRenderPipelineDescriptor::new();
    descriptor.setVertexFunction(Some(&vertex_fn));
    descriptor.setFragmentFunction(Some(&fragment_fn));
    let color0 = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
    color0.setPixelFormat(pixel_format);
    // Premultiplied source-over: src + dst·(1 − src.a).
    color0.setBlendingEnabled(true);
    color0.setRgbBlendOperation(MTLBlendOperation::Add);
    color0.setAlphaBlendOperation(MTLBlendOperation::Add);
    color0.setSourceRGBBlendFactor(MTLBlendFactor::One);
    color0.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
    color0.setSourceAlphaBlendFactor(MTLBlendFactor::One);
    color0.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);

    match device.newRenderPipelineStateWithDescriptor_error(&descriptor) {
        Ok(pipeline) => Some(pipeline),
        Err(err) => {
            eprintln!("[skim] waveform pipeline creation failed: {err:?}");
            None
        }
    }
}

// ─────────────────────── Offscreen render ─────────────────────────
// Renders the waveform to an image without a window — a thumbnail/preview path
// and the way the look is verified headlessly. The on-glass appearance is
// approximated by clearing to a dark HUD-like backdrop (the live layer is
// transparent over the real `NSVisualEffectView`).

/// Per-bucket min/max envelope of a decoded source (mono-summed), mirroring the
/// live `Player::peaks` math.
/// Per-bucket waveform amplitude as `(-amp, +amp)` symmetric pairs in `0..1`.
///
/// Each bucket blends its **peak** (max |sample|) with its **RMS** (energy) and
/// the whole envelope is **normalised** to the loudest bucket. Peak alone goes
/// near-uniform on a limited/compressed master (every bucket clips to ~1.0) and
/// reads as a flat slab; RMS tracks loudness and brings the song's dynamics
/// back, while a little peak keeps transients lively. Shared by the live view
/// (`Player::peaks`) and the offscreen renderer so both look identical.
pub(crate) fn compute_envelope(
    decoded: &crate::playback::Decoded,
    buckets: usize,
) -> Vec<(f32, f32)> {
    let frames = decoded.frame_count() as usize;
    if frames == 0 || buckets == 0 {
        return Vec::new();
    }
    let channels = decoded.channels.max(1);
    let inv_ch = 1.0 / channels as f32;

    let mut peak = Vec::with_capacity(buckets);
    let mut rms = Vec::with_capacity(buckets);
    for b in 0..buckets {
        let start = b * frames / buckets;
        let end = (((b + 1) * frames / buckets).max(start + 1)).min(frames);
        let mut pk = 0.0f32;
        let mut sumsq = 0.0f32;
        for f in start..end {
            let mut s = 0.0;
            for ch in 0..channels {
                s += decoded.planar[ch][f];
            }
            s *= inv_ch;
            pk = pk.max(s.abs());
            sumsq += s * s;
        }
        let count = (end - start).max(1) as f32;
        peak.push(pk);
        rms.push((sumsq / count).sqrt());
    }

    // Normalise each measure to its own maximum so the loudest moment fills the
    // view and everything else is relative to it.
    let max_peak = peak.iter().copied().fold(0.0f32, f32::max).max(1e-6);
    let max_rms = rms.iter().copied().fold(0.0f32, f32::max).max(1e-6);

    peak.iter()
        .zip(rms.iter())
        .map(|(&p, &r)| {
            // RMS carries the dynamics, peak adds the transient snap. A small
            // floor keeps quiet passages visible as a sliver, never zero.
            let amp = (0.45 * (p / max_peak) + 0.55 * (r / max_rms)).clamp(0.05, 1.0);
            (-amp, amp)
        })
        .collect()
}

/// Render `audio`'s waveform with the given playhead + selection to a 32-bit BMP
/// at `out` (BGRA, the texture's native order). `w`/`h` are pixels. Used for
/// thumbnails and headless visual verification.
pub fn render_offscreen_bmp(
    audio: &std::path::Path,
    out: &std::path::Path,
    w: usize,
    h: usize,
    playhead: f32,
    in_f: f32,
    out_f: f32,
) -> Result<(), String> {
    // Metal rejects width/height of 0 or > 16384 with an ObjC assertion that
    // ABORTS the process (not a recoverable Rust error). Validate before
    // allocating the texture so a bad CLI dimension is a clean error instead.
    if !(1..=16384).contains(&w) || !(1..=16384).contains(&h) {
        return Err(format!(
            "render size {w}x{h} out of range (each dimension must be 1..=16384)"
        ));
    }
    let device = MTLCreateSystemDefaultDevice().ok_or("no Metal device")?;
    let queue = device.newCommandQueue().ok_or("no command queue")?;
    let pf = MTLPixelFormat::BGRA8Unorm;
    let pipeline = build_pipeline(&device, pf).ok_or("pipeline build failed")?;

    let decoded = crate::playback::decode_file(audio)?;
    let scale = 2.0f32; // treat the image as a 2× (Retina) render
    let buckets = ((w as f32 / BAR_PITCH_PX).floor() as usize).clamp(1, 4096);
    let peaks = compute_envelope(&decoded, buckets);
    let accent = nscolor_rgba(&NSColor::controlAccentColor(), ACCENT_FALLBACK);
    let yellow = TRIM_YELLOW;
    let frame = if in_f <= 0.0015 && out_f >= 0.9985 {
        FRAME_IDLE
    } else {
        yellow
    };
    let verts = build_waveform_vertices(
        &peaks, playhead, true, in_f, out_f, accent, frame, w as f32, h as f32, scale, true, 0,
    );

    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            pf, w, h, false,
        )
    };
    desc.setStorageMode(MTLStorageMode::Shared);
    desc.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
    let texture = device
        .newTextureWithDescriptor(&desc)
        .ok_or("texture alloc failed")?;

    let pass = MTLRenderPassDescriptor::new();
    let c0 = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
    c0.setTexture(Some(&texture));
    c0.setLoadAction(MTLLoadAction::Clear);
    // Approximate the dark `.hudWindow` frosted glass.
    c0.setClearColor(MTLClearColor {
        red: 0.11,
        green: 0.12,
        blue: 0.14,
        alpha: 1.0,
    });
    c0.setStoreAction(MTLStoreAction::Store);

    let cb = queue.commandBuffer().ok_or("no command buffer")?;
    let enc = cb
        .renderCommandEncoderWithDescriptor(&pass)
        .ok_or("no encoder")?;
    enc.setRenderPipelineState(&pipeline);
    if !verts.is_empty() {
        let byte_len = std::mem::size_of_val(verts.as_slice());
        let ptr = NonNull::new(verts.as_ptr() as *mut c_void).expect("vertex buffer non-null");
        let buf = unsafe {
            device.newBufferWithBytes_length_options(ptr, byte_len, MTLResourceOptions::StorageModeShared)
        }
        .ok_or("vertex buffer alloc failed")?;
        unsafe { enc.setVertexBuffer_offset_atIndex(Some(&buf), 0, 0) };
        unsafe {
            enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, verts.len())
        };
    }
    enc.endEncoding();
    cb.commit();
    cb.waitUntilCompleted();

    let bpr = w * 4;
    let mut pixels = vec![0u8; bpr * h];
    let region = MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width: w,
            height: h,
            depth: 1,
        },
    };
    unsafe {
        let p = NonNull::new(pixels.as_mut_ptr() as *mut c_void).expect("readback buffer non-null");
        texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(p, bpr, region, 0);
    }
    write_bmp(out, &pixels, w, h)
}

/// Write a 32-bit BGRA BMP (bottom-up). BGRA matches both the Metal texture and
/// BMP's native byte order, so rows copy verbatim (only flipped vertically).
fn write_bmp(out: &std::path::Path, bgra: &[u8], w: usize, h: usize) -> Result<(), String> {
    let row = w * 4;
    let img_size = row * h;
    let mut buf = Vec::with_capacity(54 + img_size);
    buf.extend_from_slice(b"BM");
    buf.extend_from_slice(&((54 + img_size) as u32).to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&54u32.to_le_bytes());
    buf.extend_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER size
    buf.extend_from_slice(&(w as i32).to_le_bytes());
    buf.extend_from_slice(&(h as i32).to_le_bytes()); // positive → bottom-up
    buf.extend_from_slice(&1u16.to_le_bytes()); // planes
    buf.extend_from_slice(&32u16.to_le_bytes()); // bpp
    buf.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    buf.extend_from_slice(&(img_size as u32).to_le_bytes());
    buf.extend_from_slice(&2835u32.to_le_bytes()); // 72 dpi
    buf.extend_from_slice(&2835u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..h).rev() {
        buf.extend_from_slice(&bgra[y * row..y * row + row]);
    }
    std::fs::write(out, &buf).map_err(|e| format!("write {}: {e}", out.display()))
}
