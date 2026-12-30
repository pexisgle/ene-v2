//! A rectangle of the desktop, in physical pixels.

/// A rectangle of the virtual screen.
///
/// A monitor left of or above the primary one has a negative origin. The right
/// and bottom edges are outside, so two rectangles that share an edge never both
/// claim a pixel on it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Bounds {
    #[must_use]
    pub const fn right(self) -> i32 {
        self.x.saturating_add_unsigned(self.width)
    }

    #[must_use]
    pub const fn bottom(self) -> i32 {
        self.y.saturating_add_unsigned(self.height)
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    #[must_use]
    pub const fn contains(self, (x, y): (i32, i32)) -> bool {
        x >= self.x && y >= self.y && x < self.right() && y < self.bottom()
    }

    /// Whether `other` lies wholly inside.
    #[must_use]
    pub const fn covers(self, other: Self) -> bool {
        self.x <= other.x
            && self.y <= other.y
            && self.right() >= other.right()
            && self.bottom() >= other.bottom()
    }

    /// The same size, moved so its bottom edge sits at `bottom`.
    #[must_use]
    pub const fn resting_on(self, bottom: i32) -> Self {
        Self {
            y: bottom.saturating_sub_unsigned(self.height),
            ..self
        }
    }

    /// The same size, moved no further than it takes to fit in `area`. One that
    /// is larger than the area starts at its top-left corner.
    #[must_use]
    pub fn kept_in(self, area: Self) -> Self {
        let furthest_x = area.right().saturating_sub_unsigned(self.width);
        let furthest_y = area.bottom().saturating_sub_unsigned(self.height);
        Self {
            x: self.x.min(furthest_x).max(area.x),
            y: self.y.min(furthest_y).max(area.y),
            ..self
        }
    }
}

#[cfg(windows)]
impl From<windows::Win32::Foundation::RECT> for Bounds {
    fn from(rect: windows::Win32::Foundation::RECT) -> Self {
        Self {
            x: rect.left,
            y: rect.top,
            width: u32::try_from(rect.right.saturating_sub(rect.left)).unwrap_or(0),
            height: u32::try_from(rect.bottom.saturating_sub(rect.top)).unwrap_or(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn bounds(x: i32, y: i32, width: u32, height: u32) -> Bounds {
        Bounds {
            x,
            y,
            width,
            height,
        }
    }

    const SCREEN: Bounds = bounds(0, 0, 1600, 1000);
    /// The work area of a monitor left of the primary one.
    const LEFT: Bounds = bounds(-1920, 0, 1890, 1040);

    /// A window put somewhere comes to rest there as far as its screen reaches.
    #[test]
    fn a_window_that_is_put_somewhere_stays_on_its_screen() {
        for (grown, bottom, area, placed) in [
            (bounds(1092, 704, 444, 560), 936, SCREEN, (1092, 376)),
            // Taller than the screen: it starts at the top.
            (bounds(1092, 0, 444, 1200), 936, SCREEN, (1092, 0)),
            // Partly off the screen: it comes back inside.
            (bounds(1400, 900, 444, 232), 1132, SCREEN, (1156, 768)),
            (bounds(-470, 780, 460, 576), 1016, LEFT, (-490, 440)),
            (bounds(-470, 780, 460, 576), 350, LEFT, (-490, 0)),
        ] {
            let moved = grown.resting_on(bottom).kept_in(area);
            assert_eq!((moved.x, moved.y), placed, "{grown:?}");
            assert_eq!((moved.width, moved.height), (grown.width, grown.height));
        }
    }

    #[test]
    fn a_shared_edge_belongs_to_one_side_only() {
        let left = bounds(0, 0, 10, 10);
        let right = bounds(10, 0, 10, 10);
        assert!(left.contains((9, 5)) && !right.contains((9, 5)));
        assert!(!left.contains((10, 5)) && right.contains((10, 5)));
    }

    #[test]
    fn a_rectangle_half_off_the_screen_is_not_covered() {
        assert!(SCREEN.covers(bounds(0, 900, 50, 100)));
        assert!(!SCREEN.covers(bounds(-50, 900, 100, 100)));
    }
}
