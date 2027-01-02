//! A small back card made from an already decoded thumbnail. GPUI's image
//! primitive has no rotation. Cache this derived frame in the same byte LRU
//! and retire it with the other textures. Never modify the archive thumbnail.
use super::*;

impl ThumbCache {
    pub(crate) fn tilted(&mut self, picture: &Picture) -> Option<Arc<RenderImage>> {
        let source = &picture.image;
        let key = skwir_core::thumbs::key(
            skwir_core::FileId {
                dev: 0,
                ino: source.id.0 as u64,
            },
            Some("skwir/tilted-card"),
            ThumbSize::Normal,
            None,
        );
        if let Some(cached) = self.get(&key) {
            return Some(cached.image);
        }
        let size = source.size(0);
        let (width, height) = (
            usize::try_from(size.width.0).ok()?,
            usize::try_from(size.height.0).ok()?,
        );
        let (side, bytes) = rotate(source.as_bytes(0)?, width, height)?;
        let cost = bytes.len();
        let image = bgra_render_image(side, side, bytes)?;
        self.insert(
            key,
            Picture {
                image: Arc::clone(&image),
                ink: None,
            },
            cost,
        );
        Some(image)
    }
}

/// Inverse map the card once. The 12-degree tilt leaves the bottom left
/// corner exposed. The back texture is at most 144 KiB including padding.
fn rotate(source: &[u8], width: usize, height: usize) -> Option<(u32, Vec<u8>)> {
    let pixels = source.as_chunks::<4>().0;
    if width == 0 || height == 0 || width.checked_mul(height)? != pixels.len() {
        return None;
    }
    let side = width.max(height).clamp(32, 192);
    let mut target = vec![0; 4 * side * side];
    let (sin, cos) = 12_f32.to_radians().sin_cos();
    let scale = (cos + sin) * width.max(height) as f32 / side as f32;
    let center = (side as f32 - 1.) * 0.5;
    for (y, row) in target.chunks_exact_mut(4 * side).enumerate() {
        let dy = (y as f32 - center) * scale;
        for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
            let dx = (x as f32 - center) * scale;
            let u = cos * dx - sin * dy + width as f32 * 0.5;
            let v = sin * dx + cos * dy + height as f32 * 0.5;
            if u >= 0. && v >= 0. && u < width as f32 && v < height as f32 {
                pixel.copy_from_slice(&pixels[v as usize * width + u as usize]);
            }
        }
    }
    Some((side as u32, target))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tilted_card_is_bounded_and_reuses_one_atlas_image() {
        let mut cache = ThumbCache::default();
        let picture = Picture {
            image: bgra_render_image(256, 512, vec![255; 256 * 512 * 4]).unwrap(),
            ink: None,
        };
        let card = cache.tilted(&picture).unwrap();
        let bytes = card.as_bytes(0).unwrap();
        assert_eq!(bytes.len(), 192 * 192 * 4);
        assert_eq!(bytes[3], 0);
        assert_eq!(bytes[4 * (96 * 192 + 96) + 3], 255);
        let left = |y: usize| {
            bytes[y * 192 * 4..(y + 1) * 192 * 4]
                .chunks_exact(4)
                .position(|p| p[3] != 0)
                .unwrap()
        };
        assert!(left(40) < left(150));
        for _ in 0..1_000 {
            assert!(Arc::ptr_eq(&card, &cache.tilted(&picture).unwrap()));
        }
        assert_eq!(cache.bytes(), bytes.len());
    }
}
