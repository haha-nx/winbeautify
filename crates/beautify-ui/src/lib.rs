//! Shared Direct2D / DirectWrite / layered-window UI building blocks.

pub mod canvas;
pub mod geom;
pub mod images;
pub mod scrollbar;
pub mod surface;
pub mod theme;

pub use canvas::{Canvas, TextEngine};
pub use geom::Rect;
pub use images::{bitmap_from_bytes, create_wic_factory, ArtworkCache, ImageCache};
pub use scrollbar::ScrollDrag;
pub use surface::LayeredSurface;
pub use theme::{follows_light_theme_with, Rgba, Theme};
