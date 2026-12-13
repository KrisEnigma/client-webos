//! The host's forwarded cursor (shape + per-frame state), drawn on the stream
//! overlay in either mouse mode while the TV's arrow cannot be the cursor:
//! a grabbed HID mouse (which starves the compositor), a pointer moved
//! outside this client (a LAN trackpad on the host, [`external_pointer`]),
//! or a captured Magic Remote on a TV that takes a hidden cursor — there
//! the arrow is gone and the forwarded cursor is the only one left. Where
//! the arrow stays visible, it stays the cursor and this stands down.
//!
//! The render stays with the client in both modes: the cap is advertised
//! unconditionally at connect, the host excludes its pointer and forwards
//! it, and nothing flips it back to compositing a second copy in the video.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use pf_console_ui::theme;
use punktfunk_core::client::NativeClient;
use punktfunk_core::quic::{CursorShape, CursorState, HOST_CAP_CURSOR};
use skia_safe::{AlphaType, Color4f, ColorType, Data, FilterMode, Image, ImageInfo, Rect, SamplingOptions};

use crate::runtime::overlay;

/// Stops a runaway host from growing the cache without bound; live shapes re-arrive by serial.
const SHAPE_CACHE_MAX: usize = 64;

/// How long after the last local motion a host-side move still reads as the echo of it
/// (a LAN round trip is far below this; an external pointer keeps moving well past it).
const ECHO_WINDOW: Duration = Duration::from_millis(250);

/// What is on screen this tick, in host frame pixels: shape serial + hotspot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Visual {
    serial: u32,
    x: i32,
    y: i32,
}

struct Shape {
    w: u16,
    h: u16,
    hot_x: u16,
    hot_y: u16,
    image: Image,
}

/// The forwarded cursor's latest shape cache and state, plus what was last drawn.
#[derive(Default)]
pub(super) struct HostCursor {
    shapes: HashMap<u32, Shape>,
    state: Option<CursorState>,
    /// Local drawing is on only while a HID mouse drives the host, or the host
    /// pointer moves externally — see [`external_pointer`].
    enabled: bool,
    drawn: Option<Visual>,
    /// Last forwarded local (SDL) motion, and last host-side position change.
    last_local_motion: Option<Instant>,
    last_state_change: Option<Instant>,
}

impl HostCursor {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Whether a HID mouse currently drives the host, or the host pointer is
    /// being moved externally (Desktop only; see the module docs).
    pub(super) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Forwarded local pointer motion (the Magic Remote via SDL): the TV's arrow
    /// drives then, so an external move has to re-earn the local draw.
    pub(super) fn note_local_motion(&mut self) {
        self.last_local_motion = Some(Instant::now());
    }

    /// Drain the client cursor channel: shapes into the cache, state latest-wins.
    pub(super) fn pump(&mut self, client: &NativeClient) {
        if client.host_caps() & HOST_CAP_CURSOR == 0 {
            return;
        }
        while let Ok(shape) = client.next_cursor_shape(Duration::ZERO) {
            self.insert(&shape);
        }
        let before = self.state.map(|s| (s.x, s.y));
        while let Ok(state) = client.next_cursor_state(Duration::ZERO) {
            self.state = Some(state);
        }
        if self.state.is_some_and(|s| before != Some((s.x, s.y))) {
            self.last_state_change = Some(Instant::now());
        }
    }

    /// The host pointer moved without a local cause — a LAN trackpad on the host.
    pub(super) fn external_active(&self) -> bool {
        external_pointer(self.last_local_motion, self.last_state_change)
    }

    fn insert(&mut self, shape: &CursorShape) {
        let Some(image) = raster(shape) else {
            tracing::warn!(
                serial = shape.serial,
                w = shape.w,
                h = shape.h,
                "host cursor shape rejected — not drawn"
            );
            return;
        };
        if !self.shapes.contains_key(&shape.serial) && self.shapes.len() >= SHAPE_CACHE_MAX {
            self.shapes.clear();
            self.drawn = None;
        }
        self.shapes.insert(
            shape.serial,
            Shape {
                w: shape.w,
                h: shape.h,
                hot_x: shape.hot_x,
                hot_y: shape.hot_y,
                image,
            },
        );
    }

    /// The cursor to show now: enabled, host-visible, and its shape already cached.
    pub(super) fn visual(&self) -> Option<Visual> {
        let state = self.state.filter(|s| self.enabled && s.visible())?;
        self.shapes.get(&state.serial)?;
        Some(Visual {
            serial: state.serial,
            x: state.x,
            y: state.y,
        })
    }

    /// Whether `visual` differs from what the last frame drew.
    pub(super) fn changed(&self, visual: Visual) -> bool {
        self.drawn != Some(visual)
    }

    /// Whether a drawn cursor still needs clearing (it stopped being `visual`).
    pub(super) fn was_drawn(&self) -> bool {
        self.drawn.is_some()
    }

    /// Draw `visual` on top of the frame, mapped from `frame` pixels into display units.
    pub(super) fn draw(&mut self, f: &overlay::Frame<'_>, visual: Visual, frame: (u32, u32)) {
        let Some(shape) = self.shapes.get(&visual.serial) else {
            return;
        };
        let Some(dst) = dst_rect(visual, shape, frame, (f.w as u32, f.h as u32)) else {
            return;
        };
        f.canvas.draw_image_rect_with_sampling_options(
            &shape.image,
            None,
            dst,
            SamplingOptions::from(FilterMode::Linear),
            &theme::fill(Color4f::new(1.0, 1.0, 1.0, 1.0)),
        );
        self.drawn = Some(visual);
    }
}

/// Straight-alpha RGBA off the wire as a Skia image; `None` on a shape Skia refuses.
fn raster(shape: &CursorShape) -> Option<Image> {
    let info = ImageInfo::new(
        (i32::from(shape.w), i32::from(shape.h)),
        ColorType::RGBA8888,
        AlphaType::Unpremul,
        None,
    );
    let row_bytes = usize::from(shape.w) * 4;
    skia_safe::images::raster_from_data(&info, Data::new_copy(&shape.rgba), row_bytes)
}

/// Whether the forwarded cursor draws locally this tick. `hid_active` gates
/// everything (the dialog, the dial and focus loss hand the pointer to the
/// TV's arrow). A captured remote on a TV that hides its arrow draws too:
/// there the arrow is gone, so the forwarded cursor is the only one left.
pub(super) fn local_draw(hid_active: bool, hid_drives: bool, external: bool, captured: bool, may_hide: bool) -> bool {
    hid_active && (hid_drives || external || (captured && may_hide))
}

/// Whether the host pointer's last move had no local cause: it changed after
/// [`ECHO_WINDOW`] past the last forwarded local motion (its own echo lands
/// within a round trip), or there never was local motion at all.
fn external_pointer(last_local_motion: Option<Instant>, last_state_change: Option<Instant>) -> bool {
    let Some(changed) = last_state_change else {
        return false;
    };
    match last_local_motion {
        None => true,
        Some(local) => changed.checked_duration_since(local).is_some_and(|d| d > ECHO_WINDOW),
    }
}

/// Panel-space rect of the shape bitmap: the hotspot lands where the state puts it,
/// through the same fit the picture is placed with.
fn dst_rect(visual: Visual, shape: &Shape, frame: (u32, u32), view: (u32, u32)) -> Option<Rect> {
    let placement = punktfunk_core::video_fit::place(punktfunk_core::video_fit::VideoFit::Fit, view, frame);
    if placement.is_empty() {
        return None;
    }
    let (hx, hy) = placement.to_view(f64::from(visual.x), f64::from(visual.y));
    Some(Rect::from_xywh(
        (hx - f64::from(shape.hot_x) * placement.scale_x) as f32,
        (hy - f64::from(shape.hot_y) * placement.scale_y) as f32,
        (f64::from(shape.w) * placement.scale_x.max(0.01)) as f32,
        (f64::from(shape.h) * placement.scale_y.max(0.01)) as f32,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(w: u16, h: u16, hot_x: u16, hot_y: u16) -> Shape {
        let rgba = CursorShape {
            serial: 7,
            w,
            h,
            hot_x,
            hot_y,
            rgba: vec![255; usize::from(w) * usize::from(h) * 4],
        };
        Shape {
            w,
            h,
            hot_x,
            hot_y,
            image: raster(&rgba).expect("a solid shape rasterizes"),
        }
    }

    #[test]
    fn rect_maps_the_hotspot_through_the_fit() {
        let shape = shape(32, 48, 4, 6);
        let visual = Visual {
            serial: 7,
            x: 960,
            y: 540,
        };
        // A 1080p frame on a 4K panel doubles: hotspot at centre, bitmap doubled behind it.
        let dst = dst_rect(visual, &shape, (1920, 1080), (3840, 2160)).unwrap();
        assert_eq!(
            (dst.x(), dst.y(), dst.width(), dst.height()),
            (1920.0 - 8.0, 1080.0 - 12.0, 64.0, 96.0)
        );
        // A 1080p panel letterboxes the same frame by 60px top/bottom, scale 1.
        let dst = dst_rect(visual, &shape, (1920, 1080), (1920, 1200)).unwrap();
        assert_eq!(
            (dst.x(), dst.y(), dst.width(), dst.height()),
            (956.0, 594.0, 32.0, 48.0)
        );
    }

    #[test]
    fn nothing_draws_until_enabled_visible_and_cached() {
        let mut cursor = HostCursor::new();
        let state = CursorState {
            serial: 7,
            flags: punktfunk_core::quic::CURSOR_VISIBLE,
            x: 10,
            y: 20,
        };
        cursor.state = Some(state);
        assert_eq!(cursor.visual(), None, "disabled");
        cursor.set_enabled(true);
        assert_eq!(cursor.visual(), None, "shape not cached yet");
        cursor.insert(&CursorShape {
            serial: 7,
            w: 8,
            h: 8,
            hot_x: 0,
            hot_y: 0,
            rgba: vec![255; 8 * 8 * 4],
        });
        let visual = Visual {
            serial: 7,
            x: 10,
            y: 20,
        };
        assert_eq!(cursor.visual(), Some(visual));
        assert!(cursor.changed(visual));
        cursor.drawn = Some(visual);
        assert!(!cursor.changed(visual));
        assert!(cursor.changed(Visual { x: 11, ..visual }));
        cursor.state = Some(CursorState { flags: 0, ..state });
        assert_eq!(cursor.visual(), None, "host hid its pointer");
    }

    #[test]
    fn external_pointer_ignores_the_echo_of_local_motion() {
        let local = Instant::now();
        assert!(!external_pointer(None, None));
        assert!(!external_pointer(Some(local), None));
        assert!(
            external_pointer(None, Some(local)),
            "no local motion ever: external by definition"
        );
        assert!(!external_pointer(Some(local), Some(local)), "same instant: the echo");
        assert!(
            !external_pointer(Some(local), Some(local + Duration::from_millis(50))),
            "a LAN round trip later is still the echo"
        );
        assert!(
            external_pointer(Some(local), Some(local + Duration::from_millis(300))),
            "well past the echo window: something else moved it"
        );
        assert!(
            !external_pointer(Some(local + Duration::from_millis(300)), Some(local)),
            "local motion after the last host change: the remote has the pointer"
        );
    }

    #[test]
    fn local_draw_follows_who_drives() {
        // Desktop + Magic Remote: the TV's arrow, nothing drawn locally.
        assert!(!local_draw(true, false, false, false, true));
        assert!(local_draw(true, false, true, false, true), "external pointer draws");
        // Capture + remote on webOS 24+: the arrow stays, no second cursor.
        assert!(!local_draw(true, false, false, true, false));
        // Capture where the arrow hides: the forwarded cursor is the only one left.
        assert!(local_draw(true, false, false, true, true));
        assert!(
            local_draw(true, true, false, false, false),
            "a HID mouse draws in either mode"
        );
        assert!(!local_draw(false, true, true, true, true), "inactive gates everything");
    }
}
