//! Lay out whole folder groups without changing their locations or list order.
//! Each section keeps its own scroll handle, drop target and cover requests.
use super::*;

#[derive(Default)]
pub(super) struct Packing {
    pub stacks: Vec<Vec<usize>>,
    pub heights: Vec<f32>,
    pub track: Vec<usize>,
}

// A dedicated group (including a collapsed rail) cannot take another group.
// Start by using the visible width. After that, fill the shortest stack with
// enough room for the whole next group. Ties follow folder order.
fn pack(height: f32, width: f32, groups: impl Iterator<Item = (f32, Option<f32>)>) -> Packing {
    let mut plan = Packing::default();
    let mut used = Vec::<f32>::new();
    let mut occupied = 0.;
    for (k, (w, desired)) in groups.enumerate() {
        let h = desired.unwrap_or(height).min(height);
        let available = if h < height && occupied + w > width {
            used.iter()
                .enumerate()
                .filter(|(_, filled)| **filled + h <= height)
                .min_by(|a, b| a.1.total_cmp(b.1))
                .map(|(i, _)| i)
        } else {
            None
        };
        let i = available.unwrap_or_else(|| {
            occupied += w;
            used.push(0.);
            plan.stacks.push(Vec::new());
            used.len() - 1
        });
        plan.stacks[i].push(k);
        plan.track.push(i);
        plan.heights.push(h);
        used[i] += h;
    }
    plan
}

pub(super) fn header_height(scale: crate::sizes::Scale, subtitle: bool) -> f32 {
    scale.f(if subtitle { 52. } else { 34. })
}

impl SwimlanesView {
    pub(super) fn repack(&self, columns: &[Column], show_paths: bool) -> Packing {
        let size = self.row.bounds().size;
        let groups = columns.iter().zip(self.drawn.iter()).map(|(c, drawn)| {
            if drawn.collapsed {
                return (self.scale.f(COLLAPSED_W), None);
            }
            let height = (self.captions.is_some() && c.path.is_some()).then(|| {
                let header = header_height(self.scale, show_paths && c.subtitle.is_some());
                let rows = self.rows_of(c).len().max(1);
                header + rows as f32 * (self.metrics.card_h + 4.) + 1.
            });
            (self.metrics.column_w, height)
        });
        pack(f32::from(size.height).floor(), size.width.into(), groups)
    }

    pub(super) fn adjacent_group(&self, k: usize, down: bool) -> Option<EntryId> {
        let stack = self.packing.stacks.get(*self.packing.track.get(k)?)?;
        let pos = stack.iter().position(|&i| i == k)?;
        if down {
            stack[pos + 1..]
                .iter()
                .find_map(|&i| self.drawn[i].ids.first().copied().or(self.drawn[i].at))
        } else {
            stack[..pos]
                .iter()
                .rev()
                .find_map(|&i| self.drawn[i].ids.last().copied().or(self.drawn[i].at))
        }
    }

    pub(super) fn beside(&self, k: usize, card: usize, left: bool) -> Option<EntryId> {
        let plan = &self.packing;
        let mut track = *plan.track.get(k)?;
        let top: f32 = plan.stacks[track]
            .iter()
            .take_while(|&&i| i != k)
            .map(|&i| plan.heights[i])
            .sum();
        let row_h = self.metrics.card_h + 4.;
        let y = top + card as f32 * row_h;
        loop {
            track = track.checked_add_signed(if left { -1 } else { 1 })?;
            let mut start = 0.;
            let mut best = None;
            let mut distance = f32::INFINITY;
            for &i in plan.stacks.get(track)? {
                let col = &self.drawn[i];
                if !col.collapsed {
                    let row = (((y - start) / row_h).round() as usize)
                        .min(col.ids.len().saturating_sub(1));
                    let delta = (start + row as f32 * row_h - y).abs();
                    if delta < distance
                        && let Some(id) = col.ids.get(row).copied().or(col.at)
                    {
                        distance = delta;
                        best = Some(id);
                    }
                }
                start += plan.heights[i];
            }
            if best.is_some() {
                return best;
            }
        }
    }
}

/// ScrollHandle bounds reflect the last layout. After a resize (including
/// the initial zero-sized frame) reflow once with the measured viewport.
pub(super) fn measure(row: ScrollHandle) -> AnyElement {
    gpui::canvas(
        move |bounds, window, _| {
            if row.bounds().size != bounds.size {
                window.on_next_frame(|window, _| window.refresh());
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_visible_columns_then_stacks_whole_short_groups_around_tall_groups_and_rails() {
        let plan = pack(
            600.,
            620.,
            [
                (200., Some(210.)),
                (200., Some(990.)),
                (200., Some(250.)),
                (38., None),
                (200., Some(250.)),
                (200., Some(210.)),
                (200., Some(200.)),
            ]
            .into_iter(),
        );
        assert_eq!(
            plan.stacks,
            [vec![0, 4], vec![1], vec![2, 5], vec![3], vec![6]]
        );
        assert_eq!(plan.track, [0, 1, 2, 3, 0, 2, 4]);
        assert_eq!(plan.heights[1], 600.);
    }

    #[test]
    fn captions_zoom_and_bounds_change_capacity_without_splitting_folders() {
        use crate::sizes::Scale;
        use crate::views::grid::GridView;
        let layout = |zoom, captions, height, width| {
            let m =
                CardMetrics::with_captions(SwimlanesCardStyle::Gallery, zoom, Scale::ONE, captions);
            assert_eq!(
                m.card_h,
                GridView::tile_height(m.pic_size as u32, 2, captions, Scale::ONE)
            );
            let h = header_height(Scale::ONE, true) + m.card_h + 5.;
            pack(height, width, std::iter::repeat_n((m.column_w, Some(h)), 4))
                .stacks
                .len()
        };
        assert_eq!(layout(96, 0, 530., 440.), 2);
        assert_eq!(layout(96, 3, 530., 440.), 4);
        assert_eq!(layout(128, 0, 530., 440.), 4);
        assert_eq!(layout(96, 0, 530., 980.), 4);
        assert_eq!(layout(96, 0, 0., 0.), 4);
        assert_eq!(layout(96, 0, 530., 200.), 2);
    }

    #[test]
    fn arrows_follow_stacked_groups_and_skip_collapsed_rails() {
        let id = |ino| EntryId {
            file: skwir_core::FileId::new(1, ino),
            at: ino,
        };
        let view = SwimlanesView {
            packing: pack(
                600.,
                440.,
                [
                    (200., Some(250.)),
                    (38., None),
                    (200., Some(250.)),
                    (200., Some(250.)),
                    (200., Some(250.)),
                ]
                .into_iter(),
            ),
            drawn: (0..5)
                .map(|n| DrawnColumn {
                    at: None,
                    location: Location::from_path(Path::new("/data").join(n.to_string())),
                    ids: Arc::from([id(n)]),
                    collapsed: n == 1,
                })
                .collect(),
            ..Default::default()
        };
        assert_eq!(view.adjacent_group(0, true), Some(id(3)));
        assert_eq!(view.adjacent_group(3, false), Some(id(0)));
        assert_eq!(view.beside(3, 0, false), Some(id(4)));
        assert_eq!(view.beside(4, 0, true), Some(id(3)));
        assert_eq!(view.beside(0, 0, true), None);
    }
}
