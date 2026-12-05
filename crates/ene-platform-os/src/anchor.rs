//! Where the growing pod window goes, shared by the Windows and X11 adapters.
//!
//! The pod grows upward from a fixed bottom edge, so a resize must restore that
//! edge instead of letting the window grow downward, and the window must stay
//! inside its work area.

/// A rectangle in desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rect {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

/// Where the window goes so its bottom sits at `bottom` and it fits in `area`.
pub(crate) fn anchored_origin(frame: Rect, bottom: i32, area: Rect) -> (i32, i32) {
    let right = area.left + area.width;
    let lowest = area.top + area.height;
    (
        frame
            .left
            .clamp(area.left, (right - frame.width).max(area.left)),
        (bottom - frame.height).clamp(area.top, (lowest - frame.height).max(area.top)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Rect = Rect {
        left: 0,
        top: 0,
        width: 1600,
        height: 1000,
    };

    #[test]
    fn a_taller_pod_keeps_its_bottom_edge() {
        let grown = Rect {
            left: 1092,
            top: 704,
            width: 444,
            height: 560,
        };
        assert_eq!(anchored_origin(grown, 936, AREA), (1092, 376));
    }

    #[test]
    fn a_pod_taller_than_the_screen_starts_at_the_top() {
        let grown = Rect {
            left: 1092,
            top: 0,
            width: 444,
            height: 1200,
        };
        assert_eq!(anchored_origin(grown, 936, AREA), (1092, 0));
    }

    #[test]
    fn a_pod_dragged_off_screen_comes_back_inside() {
        let dragged = Rect {
            left: 1400,
            top: 900,
            width: 444,
            height: 232,
        };
        assert_eq!(anchored_origin(dragged, 1132, AREA), (1156, 768));
    }

    #[test]
    fn growing_pod_keeps_its_bottom_and_fits_a_monitor_left_of_the_primary() {
        let frame = Rect {
            left: -470,
            top: 780,
            width: 460,
            height: 576,
        };
        let area = Rect {
            left: -1920,
            top: 0,
            width: 1890,
            height: 1040,
        };
        assert_eq!(anchored_origin(frame, 1016, area), (-490, 440));
        assert_eq!(anchored_origin(frame, 350, area), (-490, 0));
    }
}
