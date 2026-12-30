use serde::{Deserialize, Serialize};

/// Position is a fraction of the available travel on each axis.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Crop {
    pub aspect: Aspect,
    pub x: f32,
    pub y: f32,
    pub zoom: u16,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Aspect {
    Portrait,
    Square,
}

impl Aspect {
    pub fn ratio(self) -> f32 {
        match self {
            Self::Portrait => 9. / 16.,
            Self::Square => 1.,
        }
    }
}

/// Fields from the first non-cover video stream in FFprobe.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct VideoSize {
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    sample_aspect_ratio: Option<String>,
    #[serde(default)]
    side_data_list: Vec<SideData>,
}

#[derive(Clone, Debug, Deserialize)]
struct SideData {
    rotation: Option<i32>,
}

impl VideoSize {
    // FFmpeg autorotates before applying video filters.
    pub fn oriented(&self) -> (u32, u32, f32) {
        let sar = self
            .sample_aspect_ratio
            .as_deref()
            .and_then(|s| {
                let (n, d) = s.split_once(':')?;
                let ratio = n.parse::<u32>().ok()? as f32 / d.parse::<u32>().ok()? as f32;
                (ratio.is_finite() && ratio > 0.).then_some(ratio)
            })
            .unwrap_or(1.);
        if self
            .side_data_list
            .iter()
            .any(|side| side.rotation.is_some_and(|r| r.rem_euclid(180) == 90))
        {
            (self.height, self.width, 1. / sar)
        } else {
            (self.width, self.height, sar)
        }
    }
}

impl Crop {
    /// Chroma-aligned x, y, width and height in the oriented source.
    pub fn rect(self, size: &VideoSize) -> Option<[u32; 4]> {
        if !(100..=300).contains(&self.zoom)
            || ![self.x, self.y].iter().all(|v| (0.0..=1.0).contains(v))
        {
            return None;
        }
        let (w, h, sar) = size.oriented();
        if w < 2 || h < 2 {
            return None;
        }
        let ratio = self.aspect.ratio() / sar;
        let scale = 100. / f32::from(self.zoom);
        let even = |n: f32| (n / 2.).round() as u32 * 2;
        let width = even((w as f32).min(h as f32 * ratio) * scale).clamp(2, w & !1);
        let height = even((h as f32).min(w as f32 / ratio) * scale).clamp(2, h & !1);
        let offset = |span: u32, pos: f32| even(span as f32 * pos).min(span & !1);
        Some([
            offset(w - width, self.x),
            offset(h - height, self.y),
            width,
            height,
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn framing_tracks_display_rotation_and_pixel_aspect() {
        let size = |value| serde_json::from_value::<VideoSize>(value).unwrap();
        let landscape = size(json!({"width":1920, "height":1080}));
        let rotated =
            size(json!({"width":1920, "height":1080, "side_data_list":[{"rotation":-90}]}));
        let wide = size(json!({"width":720, "height":576, "sample_aspect_ratio":"16:15"}));
        let mut crop = Crop {
            aspect: Aspect::Portrait,
            x: 0.5,
            y: 0.5,
            zoom: 100,
        };
        assert_eq!(crop.rect(&landscape), Some([656, 0, 608, 1080]));
        assert_eq!(crop.rect(&rotated), Some([0, 0, 1080, 1920]));
        crop.aspect = Aspect::Square;
        assert_eq!(crop.rect(&wide), Some([90, 0, 540, 576]));
        crop.y = 1.;
        assert_eq!(crop.rect(&rotated), Some([0, 840, 1080, 1080]));
        crop.x = 0.;
        crop.zoom = 200;
        assert_eq!(crop.rect(&landscape), Some([0, 540, 540, 540]));
        crop.zoom = 0;
        assert!(crop.rect(&landscape).is_none());
        crop.zoom = 100;
        crop.x = 1.01;
        assert!(crop.rect(&landscape).is_none());
    }
}
