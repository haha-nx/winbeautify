//! Float-valued layout rectangle shared across Direct2D UI surfaces.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Rect {
    pub const ZERO: Rect = Rect {
        left: 0.0,
        top: 0.0,
        right: 0.0,
        bottom: 0.0,
    };

    /// An empty rectangle, for "no such element".
    pub const EMPTY: Rect = Rect::ZERO;

    pub fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn width(&self) -> f32 {
        self.right - self.left
    }

    pub fn height(&self) -> f32 {
        self.bottom - self.top
    }

    pub fn center_y(&self) -> f32 {
        (self.top + self.bottom) * 0.5
    }

    pub fn center_x(&self) -> f32 {
        (self.left + self.right) * 0.5
    }

    /// True when `(x, y)` — in the same coordinate space — is inside.
    ///
    /// Half-open on the right and bottom edges, so two adjacent rectangles never
    /// both claim the pixel between them.
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    pub fn is_empty(&self) -> bool {
        self.width() <= 0.0 || self.height() <= 0.0
    }

    /// Shrink on every side, never turning inside out.
    pub fn inset_by(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(
            self.left + dx,
            self.top + dy,
            (self.right - dx).max(self.left + dx),
            (self.bottom - dy).max(self.top + dy),
        )
    }

    /// Move vertically; negative moves up.
    pub fn shifted(&self, dy: f32) -> Rect {
        Rect::new(self.left, self.top + dy, self.right, self.bottom + dy)
    }

    /// Take `width` off the left edge, returning that strip.
    pub fn take_left(&self, width: f32) -> Rect {
        Rect::new(
            self.left,
            self.top,
            (self.left + width).min(self.right),
            self.bottom,
        )
    }

    /// The right-hand `width` of this rectangle.
    pub fn right_part(&self, width: f32) -> Rect {
        Rect::new(
            (self.right - width).max(self.left),
            self.top,
            self.right,
            self.bottom,
        )
    }

    /// A horizontal slice of `height` from the top.
    pub fn take_top(&self, height: f32) -> Rect {
        Rect::new(
            self.left,
            self.top,
            self.right,
            (self.top + height).min(self.bottom),
        )
    }

    /// The part of this rectangle that is inside `other`.
    pub fn clipped_to(&self, other: Rect) -> Rect {
        Rect::new(
            self.left.max(other.left),
            self.top.max(other.top),
            self.right.min(other.right),
            self.bottom.min(other.bottom),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contains_is_half_open_and_inset_does_not_invert() {
        let r = Rect::new(10.0, 20.0, 50.0, 60.0);
        assert!(r.contains(10.0, 20.0));
        assert!(!r.contains(50.0, 60.0));
        let tiny = r.inset_by(100.0, 100.0);
        assert!(tiny.width() >= 0.0);
        assert!(tiny.height() >= 0.0);
    }
}
