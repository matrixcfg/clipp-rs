use crate::{CropFrame, CropGuide, CropSettings, Editor};
use clipp_protocol::{Aspect, Crop, VideoSize};
use slint::{Color, ModelRc};

impl CropSettings {
    pub(super) fn request(&self) -> Option<Crop> {
        Some(Crop {
            aspect: match self.preset {
                1 => Aspect::Portrait,
                2 => Aspect::Square,
                3 => Aspect::Free {
                    width: self.width as u32,
                    height: self.height as u32,
                },
                _ => return None,
            },
            x: self.x,
            y: self.y,
            zoom: self.zoom as u16,
        })
    }
}

pub(super) fn setup(editor: &Editor, size: VideoSize) {
    let (w, h, sar) = size.oriented();
    editor.set_source_width((w & !1) as i32);
    editor.set_source_height((h & !1) as i32);
    editor.set_source_aspect(if w >= 2 && h >= 2 {
        w as f32 * sar / h as f32
    } else {
        0.
    });
    editor.on_crop_guides(guides);
    editor.on_crop_frame(move |settings| {
        let Some(crop) = settings.request() else {
            return CropFrame::default();
        };
        let Some([x, y, width, height]) = crop.rect(&size) else {
            return CropFrame::default();
        };
        CropFrame {
            x: x as f32 / w as f32,
            y: y as f32 / h as f32,
            width: width as f32 / w as f32,
            height: height as f32 / h as f32,
            aspect: crop
                .aspect
                .fixed_ratio()
                .unwrap_or(width as f32 * sar / height as f32),
        }
    });
}

// Both Slint and the native Windows video surface draw these logical rectangles.
fn guides(
    width: f32,
    height: f32,
    frame: CropFrame,
    free: bool,
    accent: Color,
) -> ModelRc<CropGuide> {
    let (x, y) = (width * frame.x, height * frame.y);
    let (w, h) = (width * frame.width, height * frame.height);
    let (right, bottom) = (x + w, y + h);
    let mut parts = Vec::with_capacity(24);
    let mut rect = |x, y, width, height, ink| {
        if width > 0. && height > 0. {
            parts.push(CropGuide {
                x,
                y,
                width,
                height,
                ink,
            });
        }
    };
    let shade = Color::from_argb_u8(160, 0, 0, 0);
    rect(0., 0., x, height, shade);
    rect(right, 0., width - right, height, shade);
    rect(x, 0., w, y, shade);
    rect(x, bottom, w, height - bottom, shade);

    let grid = Color::from_argb_u8(88, 255, 255, 255);
    let white = Color::from_rgb_u8(255, 255, 255);
    for i in [0., 1.] {
        rect(x + (i + 1.) * w / 3., y, 1., h, grid);
        rect(x, y + (i + 1.) * h / 3., w, 1., grid);
        rect(x + i * (w - 2.), y, 2., h, accent);
        rect(x, y + i * (h - 2.), w, 2., accent);
        if free {
            let grip = 16_f32.min(w / 4.).min(h / 4.);
            let edge_x = x + i * (w - 4.);
            let edge_y = y + i * (h - 4.);
            for j in [0., 1.] {
                rect(edge_x, y + j * (h - grip), 4., grip, white);
                rect(x + j * (w - grip), edge_y, grip, 4., white);
            }
            if grip >= 10. {
                rect(edge_x, y + h / 2. - 10., 4., 20., white);
                rect(x + w / 2. - 10., edge_y, 20., 4., white);
            }
        }
    }
    ModelRc::from(parts.as_slice())
}
