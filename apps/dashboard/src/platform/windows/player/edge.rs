use super::{OverlayCutout, PlaybackView, Surface, hwnd};
use anyhow::{Result, ensure};
use slint::Model;
use windows::{
    Win32::{
        Foundation::{POINT, SIZE},
        Graphics::Gdi::{
            AC_SRC_ALPHA, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
            CreateDIBSection, DIB_RGB_COLORS, DeleteDC, SelectObject,
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, HWND_TOP, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos, ULW_ALPHA,
            UpdateLayeredWindow, WS_CHILD, WS_DISABLED, WS_EX_LAYERED, WS_EX_NOACTIVATE,
            WS_EX_TRANSPARENT,
        },
    },
    core::{Owned, w},
};

const INSET: i32 = 2;

impl OverlayCutout {
    pub(super) fn inset(mut self) -> Self {
        self.bounds.left += INSET;
        self.bounds.top += INSET;
        self.bounds.right -= INSET;
        self.bounds.bottom -= INSET;
        self.diameter -= 2 * INSET;
        self
    }
}

// Render only a narrow rim. Leave the middle empty for the real controls.
fn rim(width: i32, height: i32, radius: f32, color: slint::Color) -> Vec<[u8; 4]> {
    const BAND: usize = INSET as usize + 2;
    let (width, height) = (width as usize, height as usize);
    let mut pixels = vec![[0; 4]; width * height];
    let opaque = [color.blue(), color.green(), color.red(), 255];

    // Outside the corners, distance is just the distance to the nearest side.
    // Include the full band in the corner calculation when the radius is small.
    let extent = (radius.ceil() as usize).max(BAND);
    let corner_width = extent.min(width.div_ceil(2));
    let corner_height = extent.min(height.div_ceil(2));
    for y in 0..corner_height {
        let start = y * width;
        let row = &mut pixels[start..start + width];
        if y < BAND && width > 2 * corner_width {
            row[corner_width..width - corner_width].fill(opaque);
        }
        let dy = radius - y as f32 - 0.5;
        for x in 0..corner_width {
            let dx = radius - x as f32 - 0.5;
            let distance = dx.max(0.).hypot(dy.max(0.)) + dx.max(dy).min(0.) - radius;
            if distance > 0.5 || distance < -(BAND as f32) {
                continue;
            }
            let coverage = (0.5 - distance).clamp(0., 1.);
            let pixel = opaque.map(|channel| (channel as f32 * coverage).round() as u8);
            row[x] = pixel;
            row[width - 1 - x] = pixel;
        }
        pixels.copy_within(start..start + width, (height - 1 - y) * width);
    }
    let side = BAND.min(width);
    for y in corner_height..height - corner_height {
        let row = &mut pixels[y * width..(y + 1) * width];
        row[..side].fill(opaque);
        row[width - side..].fill(opaque);
    }
    pixels
}

// A click-through sibling above the native video. No per-frame work.
pub(super) fn create(
    ui: &impl PlaybackView,
    panel: OverlayCutout,
    x: i32,
    y: i32,
) -> Result<Surface> {
    let r = panel.bounds;
    let (width, height) = (r.right - r.left, r.bottom - r.top);
    ensure!(
        panel.diameter > 2 * INSET && width >= panel.diameter && height >= panel.diameter,
        "Invalid controls geometry"
    );
    let pixels = rim(
        width,
        height,
        panel.diameter as f32 / 2.,
        ui.theme().get_surface(),
    );
    layer(ui, None, [x + r.left, y + r.top, width, height], |dst| {
        dst.copy_from_slice(&pixels)
    })
}

pub(super) struct Guides {
    surface: Surface,
    frame: crate::CropFrame,
    free: bool,
    scale: f32,
    accent: slint::Color,
}

impl Guides {
    pub(super) fn update(
        previous: Option<Self>,
        ui: &impl PlaybackView,
        bounds: [i32; 4],
        cutouts: [Option<OverlayCutout>; 2],
        changed: bool,
    ) -> Result<Self> {
        let scale = ui.window().scale_factor();
        let editor = ui.editor();
        let frame = editor.get_frame();
        let free = editor.get_free_crop();
        let accent = ui.theme().get_accent();
        let previous = match previous {
            Some(old)
                if !changed
                    && old.frame == frame
                    && old.free == free
                    && old.scale == scale
                    && old.accent == accent =>
            {
                return Ok(old);
            }
            other => other.map(|old| old.surface),
        };
        let [_, _, width, height] = bounds;
        let guides = editor.invoke_crop_guides(
            width as f32 / scale,
            height as f32 / scale,
            frame.clone(),
            free,
            accent,
        );
        let clip = changed || previous.is_none();
        let surface = layer(ui, previous, bounds, |pixels| {
            pixels.fill([0; 4]);
            let px = |n: f32, max: i32| (n * scale).round().clamp(0., max as f32) as usize;
            for g in guides.iter() {
                let left = px(g.x, width);
                let right = px(g.x + g.width, width);
                let ink = g.ink;
                let alpha = ink.alpha();
                let channel = |c: u8| (u16::from(c) * u16::from(alpha) / 255) as u8;
                let bgra = [
                    channel(ink.blue()),
                    channel(ink.green()),
                    channel(ink.red()),
                    alpha,
                ];
                for y in px(g.y, height)..px(g.y + g.height, height) {
                    let row = y * width as usize;
                    pixels[row + left..row + right].fill(bgra);
                }
            }
        })?;
        if clip {
            surface.set_cutouts(width, height, cutouts)?;
        }
        Ok(Self {
            surface,
            frame,
            free,
            scale,
            accent,
        })
    }
}

// Reuse the click-through window during a drag. A top-down 32-bit DIB uses
// the same origin as the editor and accepts premultiplied BGRA pixels.
fn layer(
    ui: &impl PlaybackView,
    previous: Option<Surface>,
    [x, y, width, height]: [i32; 4],
    paint: impl FnOnce(&mut [[u8; 4]]),
) -> Result<Surface> {
    let parent = hwnd(ui)?;
    unsafe {
        let window = match previous {
            Some(window) => window,
            None => Surface(CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
                w!("Static"),
                w!("Playback overlay"),
                WS_CHILD | WS_DISABLED,
                x,
                y,
                width,
                height,
                Some(parent),
                None,
                None,
                None,
            )?),
        };
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bitmap = Owned::new(CreateDIBSection(
            None,
            &info,
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )?);
        ensure!(!bits.is_null(), "Create playback overlay");
        // Each scanline is exactly width * 4 bytes. The bitmap owns the slice until deselected.
        paint(std::slice::from_raw_parts_mut(
            bits.cast(),
            width as usize * height as usize,
        ));
        let dc = CreateCompatibleDC(None);
        ensure!(!dc.is_invalid(), "Create playback overlay context");
        let old = SelectObject(dc, (*bitmap).into());
        let blend = BLENDFUNCTION {
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
            ..Default::default()
        };
        let result = UpdateLayeredWindow(
            window.0,
            None,
            None,
            Some(&SIZE {
                cx: width,
                cy: height,
            }),
            Some(dc),
            Some(&POINT::default()),
            Default::default(),
            Some(&blend),
            ULW_ALPHA,
        );
        SelectObject(dc, old);
        let _ = DeleteDC(dc);
        result?;
        SetWindowPos(
            window.0,
            Some(HWND_TOP),
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )?;
        Ok(window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rim_matches_per_pixel_coverage_even_when_corners_meet() {
        let color = slint::Color::from_argb_u8(91, 13, 61, 242);
        for (width, height, radius) in [
            (5, 5, 2.5),
            (6, 21, 3.),
            (19, 7, 3.5),
            (9, 9, 4.),
            (21, 17, 8.5),
            (59, 93, 10.5),
            (825, 60, 30.),
        ] {
            let pixels = rim(width, height, radius, color);
            assert_eq!(pixels.len(), (width * height) as usize);
            for y in 0..height {
                let dy = radius - y.min(height - 1 - y) as f32 - 0.5;
                for x in 0..width {
                    let dx = radius - x.min(width - 1 - x) as f32 - 0.5;
                    let distance = dx.max(0.).hypot(dy.max(0.)) + dx.max(dy).min(0.) - radius;
                    let coverage = if distance < -(INSET as f32 + 2.) {
                        0.
                    } else {
                        (0.5 - distance).clamp(0., 1.)
                    };
                    let expected =
                        [242, 61, 13, 255].map(|channel| (channel as f32 * coverage).round() as u8);
                    assert_eq!(
                        pixels[(y * width + x) as usize],
                        expected,
                        "{width}x{height} r={radius} at ({x}, {y})"
                    );
                }
            }
        }
    }

    #[test]
    fn pill_blends_only_the_outer_curve_and_leaves_controls_uncovered() {
        for scale in [1., 1.25, 1.5, 2.] {
            let width = (660. * scale) as usize;
            let height = (48. * scale) as usize;
            let pixels = rim(
                width as i32,
                height as i32,
                24. * scale,
                slint::Color::from_rgb_u8(30, 30, 30),
            );
            assert_eq!(pixels[0], [0; 4]);
            assert_eq!(pixels[width / 2], [30, 30, 30, 255]);
            assert_eq!(pixels[height / 2 * width + height / 2], [0; 4]);
            assert!(
                pixels[..height / 2]
                    .iter()
                    .any(|p| (1..255).contains(&p[3]))
            );
            assert!(pixels.iter().eq(pixels.iter().rev()));
        }
    }
}
