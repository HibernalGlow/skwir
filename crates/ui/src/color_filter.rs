//! Ephemeral current-folder dominant color filter reusing decoded thumbnails.
//!
//! Classifies each already-decoded thumbnail (`skwir_core::thumbs::Image`) into
//! one of 8 perceptual HSV color buckets in microseconds without touching disk
//! or TagSpaces `.ts/` sidecars. All state is strictly per-folder in memory and
//! discarded on directory change.

use std::collections::HashMap;
use std::sync::Arc;

use skwir_core::EntryId;
use skwir_core::thumbs::Image;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColorBucket {
    Red,
    Orange,
    Yellow,
    Green,
    Cyan,
    Blue,
    Purple,
    Neutral,
}

impl ColorBucket {
    pub const ALL: [ColorBucket; 8] = [
        ColorBucket::Red,
        ColorBucket::Orange,
        ColorBucket::Yellow,
        ColorBucket::Green,
        ColorBucket::Cyan,
        ColorBucket::Blue,
        ColorBucket::Purple,
        ColorBucket::Neutral,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            ColorBucket::Red => "Red",
            ColorBucket::Orange => "Orange",
            ColorBucket::Yellow => "Yellow",
            ColorBucket::Green => "Green",
            ColorBucket::Cyan => "Cyan",
            ColorBucket::Blue => "Blue",
            ColorBucket::Purple => "Purple",
            ColorBucket::Neutral => "Neutral",
        }
    }

    /// Representative sRGB hex swatch for Quick filter pills.
    pub const fn swatch_hex(self) -> u32 {
        match self {
            ColorBucket::Red => 0xe05252,
            ColorBucket::Orange => 0xe68a38,
            ColorBucket::Yellow => 0xe0c543,
            ColorBucket::Green => 0x4fad67,
            ColorBucket::Cyan => 0x3eb0b8,
            ColorBucket::Blue => 0x4b7be5,
            ColorBucket::Purple => 0x9b62d9,
            ColorBucket::Neutral => 0x8a8f98,
        }
    }
}

/// Classify a decoded RGBA8 thumbnail into its dominant perceptual color bucket.
/// Samples at most ~256 evenly strided pixels for constant-time overhead.
pub fn classify_rgba(rgba: &[u8], width: u32, height: u32) -> Option<ColorBucket> {
    let pixels = (width as usize).saturating_mul(height as usize);
    if pixels == 0 || rgba.len() < pixels * 4 {
        return None;
    }
    let stride = (pixels / 256).max(1);
    let mut chromatic = [0.0f32; 7];
    let mut neutral_weight = 0.0f32;
    let mut total_weight = 0.0f32;

    for idx in (0..pixels).step_by(stride) {
        let base = idx * 4;
        let a = rgba[base + 3];
        if a < 128 {
            continue;
        }
        let r = rgba[base] as f32 / 255.0;
        let g = rgba[base + 1] as f32 / 255.0;
        let b = rgba[base + 2] as f32 / 255.0;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let delta = max - min;
        let sat = if max > 0.0 { delta / max } else { 0.0 };
        total_weight += 1.0;

        if sat < 0.16 || max < 0.12 {
            neutral_weight += 1.0;
            continue;
        }
        let hue = if delta == 0.0 {
            0.0
        } else if (max - r).abs() < f32::EPSILON {
            60.0 * (((g - b) / delta).rem_euclid(6.0))
        } else if (max - g).abs() < f32::EPSILON {
            60.0 * (((b - r) / delta) + 2.0)
        } else {
            60.0 * (((r - g) / delta) + 4.0)
        };
        let bucket_idx = match hue {
            h if h < 18.0 || h >= 335.0 => 0, // Red
            h if h < 45.0 => 1,               // Orange
            h if h < 72.0 => 2,               // Yellow
            h if h < 165.0 => 3,              // Green
            h if h < 200.0 => 4,              // Cyan
            h if h < 260.0 => 5,              // Blue
            _ => 6,                           // Purple
        };
        // Weight chromatic pixels by saturation so vivid accents outweigh pale tints.
        chromatic[bucket_idx] += 0.5 + sat;
    }

    if total_weight == 0.0 {
        return None;
    }
    let (best_idx, best_score) = chromatic
        .iter()
        .copied()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap_or((0, 0.0));
    let chromatic_sum: f32 = chromatic.iter().sum();
    if chromatic_sum < total_weight * 0.12 || best_score <= 0.0 {
        return Some(ColorBucket::Neutral);
    }
    let _ = neutral_weight;
    Some(match best_idx {
        0 => ColorBucket::Red,
        1 => ColorBucket::Orange,
        2 => ColorBucket::Yellow,
        3 => ColorBucket::Green,
        4 => ColorBucket::Cyan,
        5 => ColorBucket::Blue,
        _ => ColorBucket::Purple,
    })
}

/// Ephemeral per-pane dominant color filter state. Discarded on directory change.
#[derive(Clone, Debug, Default)]
pub struct ColorFilterState {
    pub active: Option<ColorBucket>,
    pub version: u64,
    buckets: HashMap<EntryId, ColorBucket>,
}

impl ColorFilterState {
    pub fn state_key(&self) -> (Option<ColorBucket>, u64) {
        (self.active, self.version)
    }

    /// Record the dominant color of a decoded thumbnail for `id`.
    /// Returns `true` if a new bucket was inserted while a color filter is active.
    pub fn record_rgba(&mut self, id: EntryId, img: &Image) -> bool {
        if self.buckets.contains_key(&id) {
            return false;
        }
        let Some(bucket) = classify_rgba(&img.rgba, img.width, img.height) else {
            return false;
        };
        self.buckets.insert(id, bucket);
        if self.active.is_some() {
            self.version = self.version.wrapping_add(1);
            return true;
        }
        false
    }

    pub fn toggle(&mut self, bucket: ColorBucket) {
        if self.active == Some(bucket) {
            self.active = None;
        } else {
            self.active = Some(bucket);
        }
        self.version = self.version.wrapping_add(1);
    }

    pub fn clear_folder(&mut self) {
        self.active = None;
        self.buckets.clear();
        self.version = self.version.wrapping_add(1);
    }

    /// Non-zero bucket counts across thumbnails decoded so far in this folder.
    pub fn counts(&self) -> Vec<(ColorBucket, usize)> {
        let mut out = Vec::new();
        for bucket in ColorBucket::ALL {
            let n = self.buckets.values().filter(|&&b| b == bucket).count();
            if n > 0 {
                out.push((bucket, n));
            }
        }
        out
    }

    /// Filter `sorted` to entries matching `self.active` (keeping directories).
    pub fn apply(
        &self,
        pane: &skwir_core::workspace::Pane,
        sorted: Arc<[EntryId]>,
    ) -> Arc<[EntryId]> {
        let Some(target) = self.active else {
            return sorted;
        };
        let filtered: Vec<EntryId> = sorted
            .iter()
            .copied()
            .filter(|&id| {
                if pane.entry(id).is_some_and(|e| e.is_dir() || e.is_place()) {
                    return true;
                }
                self.buckets.get(&id) == Some(&target)
            })
            .collect();
        Arc::from(filtered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(r: u8, g: u8, b: u8) -> Image {
        let mut rgba = Vec::with_capacity(4 * 16);
        for _ in 0..16 {
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
        Image {
            width: 4,
            height: 4,
            rgba: Arc::from(rgba),
        }
    }

    #[test]
    fn classifies_primary_and_neutral_colors() {
        let cases = [
            ((220, 40, 40), ColorBucket::Red),
            ((235, 130, 30), ColorBucket::Orange),
            ((230, 210, 40), ColorBucket::Yellow),
            ((40, 190, 80), ColorBucket::Green),
            ((40, 190, 210), ColorBucket::Cyan),
            ((45, 95, 225), ColorBucket::Blue),
            ((160, 70, 220), ColorBucket::Purple),
            ((128, 128, 128), ColorBucket::Neutral),
        ];
        for ((r, g, b), expected) in cases {
            let img = solid(r, g, b);
            assert_eq!(
                classify_rgba(&img.rgba, img.width, img.height),
                Some(expected),
                "rgb({r},{g},{b})"
            );
        }
    }

    #[test]
    fn ephemeral_state_counts_toggles_and_clears() {
        let mut state = ColorFilterState::default();
        state.record_rgba(EntryId::place(1), &solid(45, 95, 225));
        state.record_rgba(EntryId::place(2), &solid(220, 40, 40));
        assert_eq!(
            state.counts(),
            vec![(ColorBucket::Red, 1), (ColorBucket::Blue, 1)]
        );
        state.toggle(ColorBucket::Blue);
        assert_eq!(state.active, Some(ColorBucket::Blue));
        state.toggle(ColorBucket::Blue);
        assert_eq!(state.active, None);
        state.clear_folder();
        assert!(state.counts().is_empty());
    }
}
