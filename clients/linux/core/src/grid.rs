//! Mirrors VoxlProtocol/MachineGrid.swift.

use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// One picture in the overview, measured from the top left. Its caption goes below.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn mid_x(&self) -> f64 {
        self.x + self.width / 2.0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MachineGrid {
    pub pictures: Vec<Rect>,
    pub rows: Vec<Range<usize>>,
    /// Taller than the available space when the overview has to scroll.
    pub height: f64,
}

impl MachineGrid {
    pub const SIDE_MARGIN: f64 = 24.0;
    pub const GAP: f64 = 20.0;
    pub const MIN_HEIGHT: f64 = 72.0;
    const MAX_SHARE: f64 = 0.62;

    /// Each aspect is the width of a desktop divided by its height.
    pub fn new(aspects: &[f64], view_width: f64, view_height: f64, caption: f64) -> Self {
        let aspects: Vec<_> = aspects
            .iter()
            .map(|&a| {
                if a.is_finite() {
                    a.clamp(0.25, 4.0)
                } else {
                    1.6
                }
            })
            .collect();
        let width = (view_width - 2.0 * Self::SIDE_MARGIN).max(1.0);
        let total = |rows: usize, height: f64| {
            rows as f64 * (height + caption) + (rows + 1) as f64 * Self::GAP
        };

        // Find the tallest pictures that fit. At the minimum height we scroll.
        let mut low = Self::MIN_HEIGHT;
        let mut high = (view_height * Self::MAX_SHARE).max(low);
        let mut rows = Vec::new();
        if !aspects.is_empty() && high > low {
            for _ in 0..24 {
                let height = (low + high) / 2.0;
                let fits_width = Self::split(&aspects, height, width, &mut rows);
                if fits_width && total(rows.len(), height) <= view_height {
                    low = height;
                } else {
                    high = height;
                }
            }
        }
        let picture = low.floor();
        // Use the narrowest width that still takes the same number of rows,
        // so the last row doesn't end up nearly empty.
        Self::split(&aspects, picture, width, &mut rows);
        let count = rows.len();
        let (mut narrow, mut wide) = (0.0, width);
        for _ in 0..24 {
            let middle = (narrow + wide) / 2.0;
            Self::split(&aspects, picture, middle, &mut rows);
            if rows.len() <= count {
                wide = middle;
            } else {
                narrow = middle;
            }
        }
        Self::split(&aspects, picture, wide, &mut rows);

        let used = total(rows.len(), picture);
        let height = used.max(view_height);
        let mut y = ((height - used) / 2.0).round() + Self::GAP;
        let mut pictures = Vec::with_capacity(aspects.len());
        for row in &rows {
            let widths = aspects[row.clone()].iter().map(|a| (picture * a).round());
            let row_width = widths.clone().sum::<f64>() + (row.len() - 1) as f64 * Self::GAP;
            let mut x = ((view_width - row_width) / 2.0).round();
            for width in widths {
                pictures.push(Rect {
                    x,
                    y,
                    width,
                    height: picture,
                });
                x += width + Self::GAP;
            }
            y += picture + caption + Self::GAP;
        }
        Self {
            pictures,
            rows,
            height,
        }
    }

    /// Greedily fill rows in order. A picture too wide even on its own gets
    /// its own row and tells the height search to try smaller pictures.
    fn split(aspects: &[f64], height: f64, width: f64, rows: &mut Vec<Range<usize>>) -> bool {
        rows.clear();
        let mut start = 0;
        let mut used = 0.0;
        let mut fits = true;
        for (i, aspect) in aspects.iter().enumerate() {
            let w = (aspect * height).round();
            fits &= w <= width;
            if i > start && used + w > width {
                rows.push(start..i);
                start = i;
                used = 0.0;
            }
            used += w + Self::GAP;
        }
        if start < aspects.len() {
            rows.push(start..aspects.len());
        }
        fits
    }

    /// Left and right follow the order. Up and down find the nearest centre.
    pub fn move_from(&self, index: usize, direction: Direction) -> usize {
        let Some(row) = self.rows.iter().position(|r| r.contains(&index)) else {
            return if self.pictures.is_empty() { index } else { 0 };
        };
        let next = match direction {
            Direction::Left => return index.saturating_sub(1),
            Direction::Right => return (index + 1).min(self.pictures.len() - 1),
            Direction::Up => row.saturating_sub(1),
            Direction::Down => row + 1,
        };
        let Some(range) = self.rows.get(next) else {
            return index;
        };
        let x = self.pictures[index].mid_x();
        let distance = |i: usize| (self.pictures[i].mid_x() - x).abs();
        range
            .clone()
            .min_by(|&a, &b| distance(a).total_cmp(&distance(b)))
            .unwrap_or(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Direction::*;

    const CAPTION: f64 = 40.0;

    fn grid(count: usize) -> MachineGrid {
        MachineGrid::new(&vec![1.6; count], 1200.0, 700.0, CAPTION)
    }

    #[test]
    fn every_machine_has_its_own_place_inside_the_window() {
        let shapes = [16.0 / 9.0, 1.6, 21.0 / 9.0, 0.75];
        for count in [1, 2, 3, 5, 7, 12, 20] {
            let aspects: Vec<_> = shapes.into_iter().cycle().take(count).collect();
            for (w, h) in [(640.0, 400.0), (1200.0, 700.0), (2560.0, 1300.0)] {
                let g = MachineGrid::new(&aspects, w, h, CAPTION);
                assert_eq!(g.pictures.len(), count);
                assert!(g.rows.iter().cloned().flatten().eq(0..count));
                for (i, p) in g.pictures.iter().enumerate() {
                    assert!(p.x >= 0.0 && p.x + p.width <= w);
                    assert!(p.y >= 0.0 && p.y + p.height + CAPTION <= g.height);
                    assert!((p.width / p.height - aspects[i]).abs() < 0.02);
                    assert_eq!(p.height, g.pictures[0].height);
                    for other in &g.pictures[..i] {
                        assert!(
                            other.x + other.width <= p.x || other.y + other.height + CAPTION <= p.y
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn few_machines_leave_space_and_many_fit_without_scrolling() {
        let one = grid(1).pictures[0];
        assert!(one.height > 350.0 && one.height < 450.0 && (one.mid_x() - 600.0).abs() <= 1.0);
        let (three, twelve) = (grid(3), grid(12));
        assert!(three.pictures[0].height > twelve.pictures[0].height);
        assert_eq!((three.height, twelve.height), (700.0, 700.0));
        assert_eq!(twelve.rows, [0..4, 4..8, 8..12]);
    }

    #[test]
    fn rows_are_evenly_filled() {
        for count in 2..=16 {
            let rows = grid(count).rows;
            assert!(
                rows.iter()
                    .all(|row| row.len() <= count.div_ceil(rows.len()))
            );
        }
    }

    #[test]
    fn too_many_machines_scroll_instead_of_vanishing() {
        let g = MachineGrid::new(&[1.6; 60], 640.0, 400.0, CAPTION);
        assert!(g.height > 400.0);
        assert!(
            g.pictures
                .iter()
                .all(|p| p.height == MachineGrid::MIN_HEIGHT)
        );
        let last = g.pictures.last().unwrap();
        assert!(last.y + last.height + CAPTION <= g.height);
    }

    #[test]
    fn no_machines_or_no_space_is_harmless() {
        assert!(grid(0).pictures.is_empty());
        assert_eq!(grid(0).move_from(0, Right), 0);
        let g = MachineGrid::new(&[1.6, f64::NAN, 0.0], 0.0, 0.0, CAPTION);
        assert!(g.pictures.iter().all(|p| p.width > 0.0 && p.height > 0.0));
    }

    #[test]
    fn arrows_follow_order_and_nearest_centre() {
        let g = grid(11);
        assert_eq!(g.rows, [0..4, 4..8, 8..11]);
        assert_eq!(g.move_from(3, Right), 4);
        assert_eq!(g.move_from(4, Left), 3);
        assert_eq!(g.move_from(1, Down), 5);
        assert_eq!(g.move_from(5, Up), 1);
        assert!([8, 9].contains(&g.move_from(5, Down)));
        assert_eq!(g.move_from(7, Down), 10);
        assert_eq!(g.move_from(4, Down), 8);
        assert_eq!(g.move_from(0, Left), 0);
        assert_eq!(g.move_from(10, Right), 10);
        assert_eq!(g.move_from(2, Up), 2);
        assert_eq!(g.move_from(9, Down), 9);
        assert_eq!(g.move_from(100, Left), 0);
    }
}
