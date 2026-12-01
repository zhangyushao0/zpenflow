//! Input-area → output-area coordinate transform.
//!
//! Replaces the predecessor's naive `left + norm * width` with a 2D affine
//! transform — design.md §6.6 says "Implemented as a single Matrix3x2 so
//! future 'rotate the tablet 90°' is one parameter". Using a hand-rolled
//! 6-float affine instead of pulling in `nalgebra` for one matrix, since
//! v1.0 doesn't ship rotation; the math is identical and the form swaps in
//! cleanly if/when rotation lands.
//!
//! Coordinate convention:
//!   - Pen samples arrive normalized to [0, 1] × [0, 1] over the **input
//!     area** (the Android tablet panel, after dead-zone trimming).
//!   - Output is virtual-screen pixels (after `SetProcessDpiAwarenessContext`
//!     so they're physical pixels, not DIPs — gate-2 finding §4.4b).

#[derive(Clone, Copy, Debug)]
pub struct AffineTransform {
    // 2D affine, row-major:
    //   [ a  c  e ]   [ x ]
    //   [ b  d  f ] * [ y ]
    //   [ 0  0  1 ]   [ 1 ]
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    e: f32,
    f: f32,
}

impl AffineTransform {
    pub fn identity() -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: 0.0,
            f: 0.0,
        }
    }

    /// Build a transform that maps `[0, 1] × [0, 1]` (raw normalized pen
    /// coordinates) onto the output rectangle, with optional rotation in
    /// 90-degree steps applied to the input first.
    ///
    /// `rotation_deg` is one of 0 / 90 / 180 / 270; other values fall back
    /// to 0 (we don't do arbitrary rotation in v1.0 — the tablet ships in
    /// landscape and Krita's portrait path goes through Krita rotation, not
    /// ours).
    pub fn from_normalized_to_rect(
        output_left: i32,
        output_top: i32,
        output_w: u32,
        output_h: u32,
        rotation_deg: u32,
    ) -> Self {
        let ow = output_w as f32;
        let oh = output_h as f32;
        let ol = output_left as f32;
        let ot = output_top as f32;
        match rotation_deg % 360 {
            0 => Self {
                a: ow,
                b: 0.0,
                c: 0.0,
                d: oh,
                e: ol,
                f: ot,
            },
            90 => Self {
                // (x, y) → (oh - y * oh, x * ow) then translate. Equivalent
                // affine: x' = -oh * y + ol + ow ;  y' = ow * x + ot
                a: 0.0,
                b: ow,
                c: -ow,
                d: 0.0,
                e: ol + ow,
                f: ot,
            },
            180 => Self {
                a: -ow,
                b: 0.0,
                c: 0.0,
                d: -oh,
                e: ol + ow,
                f: ot + oh,
            },
            270 => Self {
                a: 0.0,
                b: -oh,
                c: ow,
                d: 0.0,
                e: ol,
                f: ot + oh,
            },
            _ => Self::from_normalized_to_rect(output_left, output_top, output_w, output_h, 0),
        }
    }

    /// Apply the transform to a single point.
    pub fn map(&self, x: f32, y: f32) -> (f32, f32) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    /// Apply and snap to integer pixels (the Win32 / WinRT injection APIs
    /// take `i32` coordinates).
    pub fn map_to_pixel(&self, x: f32, y: f32) -> (i32, i32) {
        let (fx, fy) = self.map(x, y);
        (fx.round() as i32, fy.round() as i32)
    }

    /// Map normalized pen coords `[0,1]²` to VMulti's logical units
    /// `[0, 32767]²`.
    ///
    /// Windows spreads VMulti's logical range over the whole virtual
    /// screen, `vscreen = (left, top, width, height)` from
    /// `SM_{X,Y,CX,CY}VIRTUALSCREEN`. The affine maps into desktop
    /// coordinates, whose origin is the *primary* monitor's top-left;
    /// the virtual screen starts further left/up whenever a monitor sits
    /// left of or above the primary. So the point is rebased onto the
    /// virtual screen's origin before scaling. Without that, the pen
    /// landed on the wrong monitor in such layouts (#45, and a user
    /// report of duplicate mode putting the pen on the left monitor).
    pub fn map_to_vmulti(&self, x: f32, y: f32, vscreen: (i32, i32, u32, u32)) -> (u16, u16) {
        let (fx, fy) = self.map(x, y);
        let (left, top, w, h) = vscreen;
        let tw = w.max(1) as f32;
        let th = h.max(1) as f32;
        let ux = (((fx - left as f32) / tw) * 32767.0)
            .clamp(0.0, 32767.0)
            .round() as u16;
        let uy = (((fy - top as f32) / th) * 32767.0)
            .clamp(0.0, 32767.0)
            .round() as u16;
        (ux, uy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: (f32, f32), b: (f32, f32), eps: f32) -> bool {
        (a.0 - b.0).abs() < eps && (a.1 - b.1).abs() < eps
    }

    #[test]
    fn identity_is_passthrough() {
        let t = AffineTransform::identity();
        assert!(approx(t.map(0.5, 0.7), (0.5, 0.7), 1e-6));
    }

    #[test]
    fn maps_corners_for_rect() {
        let t = AffineTransform::from_normalized_to_rect(100, 200, 1920, 1080, 0);
        assert_eq!(t.map_to_pixel(0.0, 0.0), (100, 200));
        assert_eq!(t.map_to_pixel(1.0, 0.0), (2020, 200));
        assert_eq!(t.map_to_pixel(0.0, 1.0), (100, 1280));
        assert_eq!(t.map_to_pixel(1.0, 1.0), (2020, 1280));
        assert_eq!(t.map_to_pixel(0.5, 0.5), (1060, 740));
    }

    #[test]
    fn map_to_vmulti_spans_full_logical_range() {
        // VDD at origin, 3840x2160; tablet norm [0,1] → VDD pixel [0..3840, 0..2160]
        // → VMulti logical [0..32767].
        let t = AffineTransform::from_normalized_to_rect(0, 0, 3840, 2160, 0);
        assert_eq!(t.map_to_vmulti(0.0, 0.0, (0, 0, 3840, 2160)), (0, 0));
        assert_eq!(
            t.map_to_vmulti(1.0, 1.0, (0, 0, 3840, 2160)),
            (32767, 32767)
        );
        let (mx, my) = t.map_to_vmulti(0.5, 0.5, (0, 0, 3840, 2160));
        assert!(mx.abs_diff(16383) <= 1 && my.abs_diff(16383) <= 1);
    }

    #[test]
    fn map_to_vmulti_offset_rect_lands_proportionally() {
        // VDD at (1920, 0), 1920x1080; on a virtual screen 3840x1080, this
        // covers the right half. Tablet (0,0) → VDD top-left → virtual
        // pixel (1920, 0) → VMulti logical (16383, 0).
        let t = AffineTransform::from_normalized_to_rect(1920, 0, 1920, 1080, 0);
        let (mx, my) = t.map_to_vmulti(0.0, 0.0, (0, 0, 3840, 1080));
        assert!(mx.abs_diff(16383) <= 1, "got {mx}");
        assert_eq!(my, 0);
        // Tablet (1,1) → VDD bottom-right pixel (3840, 1080) → VMulti
        // logical (32767, 32767).
        let (mx, my) = t.map_to_vmulti(1.0, 1.0, (0, 0, 3840, 1080));
        assert_eq!(mx, 32767);
        assert_eq!(my, 32767);
    }

    /// Layout from #45: a 3840-wide monitor at x = -3840 (left of the
    /// primary), primary 2560x1600 at 0, VDD 2880x1800 at x = 2560. The
    /// virtual screen starts at -3840 and is 9280 wide. Streaming the VDD,
    /// the tablet must span VMulti 22598..32767, not 9039..19208 (which
    /// put the pen on the wrong monitor).
    #[test]
    fn vmulti_coords_are_relative_to_the_virtual_screen_origin() {
        let vscreen = (-3840, 0, 9280, 2160);
        let t = AffineTransform::from_normalized_to_rect(2560, 0, 2880, 1800, 0);
        let (x0, _) = t.map_to_vmulti(0.0, 0.0, vscreen);
        let (x1, _) = t.map_to_vmulti(1.0, 1.0, vscreen);
        assert!(x0.abs_diff(22598) <= 1, "left edge at {x0}");
        assert_eq!(x1, 32767);
    }

    /// A user report: duplicate mode streams the primary, but with the
    /// second monitor on the left the pen landed on that monitor.
    #[test]
    fn primary_with_a_monitor_on_its_left() {
        let vscreen = (-1920, 0, 1920 + 2560, 1440);
        let t = AffineTransform::from_normalized_to_rect(0, 0, 2560, 1440, 0);
        let (x0, y0) = t.map_to_vmulti(0.0, 0.0, vscreen);
        // Desktop x = 0 is 1920 px into the virtual screen.
        let want = (1920.0 / 4480.0 * 32767.0_f32).round() as u16;
        assert!(
            x0.abs_diff(want) <= 1,
            "primary's left edge at {x0}, want {want}"
        );
        assert_eq!(y0, 0);
        assert_eq!(t.map_to_vmulti(1.0, 1.0, vscreen), (32767, 32767));
    }

    /// A monitor above the primary shifts the vertical origin the same way.
    #[test]
    fn primary_with_a_monitor_above_it() {
        let vscreen = (0, -1080, 2560, 1080 + 1440);
        let t = AffineTransform::from_normalized_to_rect(0, 0, 2560, 1440, 0);
        let (_, y0) = t.map_to_vmulti(0.0, 0.0, vscreen);
        let want = (1080.0 / 2520.0 * 32767.0_f32).round() as u16;
        assert!(
            y0.abs_diff(want) <= 1,
            "primary's top edge at {y0}, want {want}"
        );
    }

    #[test]
    fn rotates_90_landscape_to_portrait() {
        // Input area [0,1]² rotated 90° onto a 100×200 output rect at origin.
        // Top-left of input (0,0) should land at top-right of output (100,0).
        let t = AffineTransform::from_normalized_to_rect(0, 0, 100, 200, 90);
        assert_eq!(t.map_to_pixel(0.0, 0.0), (100, 0));
        assert_eq!(t.map_to_pixel(1.0, 0.0), (100, 100));
        assert_eq!(t.map_to_pixel(0.0, 1.0), (0, 0));
        assert_eq!(t.map_to_pixel(1.0, 1.0), (0, 100));
    }
}
