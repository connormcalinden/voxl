//! Mirrors VoxlProtocol/DesktopFit.swift.

/// The largest centred, undistorted picture of the desktop, in whole view pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DesktopFit {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    desktop_width: u32,
    desktop_height: u32,
}

impl DesktopFit {
    pub fn new(
        desktop_width: u32,
        desktop_height: u32,
        view_width: f64,
        view_height: f64,
    ) -> Option<Self> {
        if desktop_width == 0
            || desktop_height == 0
            || !view_width.is_finite()
            || !view_height.is_finite()
        {
            return None;
        }
        let scale = (view_width / desktop_width as f64).min(view_height / desktop_height as f64);
        let width = (desktop_width as f64 * scale).round();
        let height = (desktop_height as f64 * scale).round();
        if width <= 0.0 || height <= 0.0 {
            return None;
        }
        Some(Self {
            x: ((view_width - width) / 2.0).floor(),
            y: ((view_height - height) / 2.0).floor(),
            width,
            height,
            desktop_width,
            desktop_height,
        })
    }

    pub fn desktop_per_view(&self) -> f64 {
        self.desktop_width as f64 / self.width
    }

    /// Origin at top left. A drag outside the picture stays on its nearest edge.
    pub fn desktop_point(&self, x: f64, y: f64) -> (i32, i32) {
        let pixel = |offset: f64, size: f64, pixels: u32| {
            (offset * pixels as f64 / size)
                .floor()
                .clamp(0.0, (pixels - 1) as f64) as i32
        };
        (
            pixel(x - self.x, self.width, self.desktop_width),
            pixel(y - self.y, self.height, self.desktop_height),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn points_map_through_the_letterbox() {
        let f = DesktopFit::new(1280, 800, 1000.0, 1000.0).unwrap();
        assert_eq!((f.x, f.y, f.width, f.height), (0.0, 187.0, 1000.0, 625.0));
        assert_eq!(f.desktop_per_view(), 1.28);
        assert_eq!(f.desktop_point(500.0, 187.0), (640, 0));
        assert_eq!(f.desktop_point(999.9, 811.9), (1279, 799));
        assert_eq!(f.desktop_point(-50.0, 0.0), (0, 0));
        assert_eq!(f.desktop_point(5000.0, 5000.0), (1279, 799));
    }

    #[test]
    fn native_size_and_empty_views() {
        let f = DesktopFit::new(800, 1000, 1001.0, 1000.0).unwrap();
        assert_eq!((f.x, f.y, f.desktop_per_view()), (100.0, 0.0, 1.0));
        assert_eq!(f.desktop_point(101.5, 22.5), (1, 22));
        assert!(DesktopFit::new(0, 0, 10.0, 10.0).is_none());
        assert!(DesktopFit::new(800, 600, 0.0, 10.0).is_none());
        assert!(DesktopFit::new(800, 100, 1.0, 1.0).is_none());
    }
}
