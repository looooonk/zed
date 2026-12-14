use std::ops::Range;

use crate::pdfium_worker::PageSize;

pub const PAGE_GAP: f32 = 12.0;
pub const PADDING: f32 = 16.0;
pub const MIN_ZOOM: f32 = 0.1;
pub const MAX_ZOOM: f32 = 10.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// A position within the document that is independent of zoom, used to keep the same
/// content under the cursor (or at the top of the viewport) when the layout changes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anchor {
    pub page_index: usize,
    pub fraction_x: f32,
    pub fraction_y: f32,
}

/// Pages stacked vertically and centered horizontally, in logical pixels relative to the
/// top-left corner of the scrollable content.
#[derive(Clone, Debug, PartialEq)]
pub struct PageLayout {
    pub zoom: f32,
    pub pages: Vec<PageRect>,
    pub content_width: f32,
    pub content_height: f32,
}

impl PageLayout {
    pub fn new(page_sizes: &[PageSize], zoom: f32, viewport_width: f32) -> Self {
        let widest_page = page_sizes
            .iter()
            .map(|size| size.width * zoom)
            .fold(0.0f32, f32::max);
        let content_width = (widest_page + 2.0 * PADDING).max(viewport_width);
        let mut pages = Vec::with_capacity(page_sizes.len());
        let mut y = PADDING;
        for (index, size) in page_sizes.iter().enumerate() {
            if index > 0 {
                y += PAGE_GAP;
            }
            let width = size.width * zoom;
            let height = size.height * zoom;
            pages.push(PageRect {
                x: (content_width - width) / 2.0,
                y,
                width,
                height,
            });
            y += height;
        }
        Self {
            zoom,
            pages,
            content_width,
            content_height: y + PADDING,
        }
    }

    pub fn max_scroll(&self, viewport_width: f32, viewport_height: f32) -> (f32, f32) {
        (
            (self.content_width - viewport_width).max(0.0),
            (self.content_height - viewport_height).max(0.0),
        )
    }

    pub fn clamp_scroll(
        &self,
        (x, y): (f32, f32),
        viewport_width: f32,
        viewport_height: f32,
    ) -> (f32, f32) {
        let (max_x, max_y) = self.max_scroll(viewport_width, viewport_height);
        (x.clamp(0.0, max_x), y.clamp(0.0, max_y))
    }

    /// Pages that intersect the vertical span `top..bottom`.
    pub fn pages_in_span(&self, top: f32, bottom: f32) -> Range<usize> {
        let start = self
            .pages
            .partition_point(|page| page.y + page.height < top);
        let end = self.pages.partition_point(|page| page.y <= bottom);
        start..end.max(start)
    }

    /// The page containing `y`, or the nearest page when `y` falls in a gap or the padding.
    pub fn page_at(&self, y: f32) -> Option<usize> {
        if self.pages.is_empty() {
            return None;
        }
        let index = self
            .pages
            .partition_point(|page| page.y + page.height + PAGE_GAP / 2.0 < y);
        Some(index.min(self.pages.len() - 1))
    }

    pub fn anchor_at(&self, x: f32, y: f32) -> Option<Anchor> {
        let page_index = self.page_at(y)?;
        let page = self.pages.get(page_index)?;
        Some(Anchor {
            page_index,
            fraction_x: if page.width > 0.0 {
                (x - page.x) / page.width
            } else {
                0.0
            },
            fraction_y: if page.height > 0.0 {
                (y - page.y) / page.height
            } else {
                0.0
            },
        })
    }

    pub fn position_of(&self, anchor: Anchor) -> Option<(f32, f32)> {
        let page = self.pages.get(anchor.page_index)?;
        Some((
            page.x + anchor.fraction_x * page.width,
            page.y + anchor.fraction_y * page.height,
        ))
    }

    /// The scroll offset that puts the top of the given page at the top of the viewport.
    pub fn scroll_to_page(&self, page_index: usize) -> Option<f32> {
        let page = self.pages.get(page_index)?;
        Some((page.y - PADDING).max(0.0))
    }
}

pub fn clamp_zoom(zoom: f32) -> f32 {
    if zoom.is_finite() {
        zoom.clamp(MIN_ZOOM, MAX_ZOOM)
    } else {
        1.0
    }
}

pub fn fit_width_zoom(page_sizes: &[PageSize], viewport_width: f32) -> f32 {
    let widest_page = page_sizes
        .iter()
        .map(|size| size.width)
        .fold(0.0f32, f32::max);
    if widest_page <= 0.0 {
        return 1.0;
    }
    clamp_zoom((viewport_width - 2.0 * PADDING) / widest_page)
}

pub fn fit_page_zoom(page_sizes: &[PageSize], viewport_width: f32, viewport_height: f32) -> f32 {
    let tallest_page = page_sizes
        .iter()
        .map(|size| size.height)
        .fold(0.0f32, f32::max);
    let width_zoom = fit_width_zoom(page_sizes, viewport_width);
    if tallest_page <= 0.0 {
        return width_zoom;
    }
    clamp_zoom(width_zoom.min((viewport_height - 2.0 * PADDING) / tallest_page))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LETTER: PageSize = PageSize {
        width: 612.0,
        height: 792.0,
    };
    const LANDSCAPE: PageSize = PageSize {
        width: 792.0,
        height: 612.0,
    };

    #[test]
    fn test_layout_stacks_and_centers_pages() {
        let layout = PageLayout::new(&[LETTER, LANDSCAPE, LETTER], 1.0, 1000.0);
        assert_eq!(layout.content_width, 1000.0);
        assert_eq!(layout.pages[0].y, PADDING);
        assert_eq!(layout.pages[1].y, PADDING + 792.0 + PAGE_GAP);
        assert_eq!(layout.pages[0].x, (1000.0 - 612.0) / 2.0);
        assert_eq!(layout.pages[1].x, (1000.0 - 792.0) / 2.0);
        assert_eq!(
            layout.content_height,
            PADDING * 2.0 + 792.0 * 2.0 + 612.0 + PAGE_GAP * 2.0
        );

        let zoomed = PageLayout::new(&[LETTER], 2.0, 500.0);
        assert_eq!(zoomed.content_width, 612.0 * 2.0 + 2.0 * PADDING);
        assert_eq!(zoomed.pages[0].x, PADDING);
    }

    #[test]
    fn test_empty_layout() {
        let layout = PageLayout::new(&[], 1.0, 800.0);
        assert_eq!(layout.page_at(100.0), None);
        assert_eq!(layout.pages_in_span(0.0, 100.0), 0..0);
        assert_eq!(layout.max_scroll(800.0, 600.0), (0.0, 0.0));
    }

    #[test]
    fn test_pages_in_span() {
        let layout = PageLayout::new(&[LETTER; 10], 1.0, 800.0);
        assert_eq!(layout.pages_in_span(0.0, 600.0), 0..1);
        assert_eq!(layout.pages_in_span(700.0, 900.0), 0..2);
        let third_page_top = layout.pages[2].y;
        assert_eq!(
            layout.pages_in_span(third_page_top + 1.0, third_page_top + 10.0),
            2..3
        );
        assert_eq!(layout.pages_in_span(1e9, 2e9), 10..10);
    }

    #[test]
    fn test_page_at_and_anchor_round_trip() {
        let layout = PageLayout::new(&[LETTER, LANDSCAPE, LETTER], 1.0, 1000.0);
        assert_eq!(layout.page_at(0.0), Some(0));
        assert_eq!(layout.page_at(layout.pages[1].y + 10.0), Some(1));
        assert_eq!(layout.page_at(1e9), Some(2));

        let point = (layout.pages[1].x + 100.0, layout.pages[1].y + 50.0);
        let anchor = layout.anchor_at(point.0, point.1);
        assert_eq!(layout.position_of(anchor.unwrap()), Some(point));

        let zoomed = PageLayout::new(&[LETTER, LANDSCAPE, LETTER], 2.0, 1000.0);
        let (x, y) = zoomed.position_of(anchor.unwrap()).unwrap();
        assert!((x - (zoomed.pages[1].x + 200.0)).abs() < 1e-3);
        assert!((y - (zoomed.pages[1].y + 100.0)).abs() < 1e-3);
    }

    #[test]
    fn test_clamp_scroll() {
        let layout = PageLayout::new(&[LETTER; 2], 1.0, 800.0);
        assert_eq!(layout.clamp_scroll((-5.0, -5.0), 800.0, 600.0), (0.0, 0.0));
        let (_, max_y) = layout.max_scroll(800.0, 600.0);
        assert_eq!(layout.clamp_scroll((0.0, 1e9), 800.0, 600.0), (0.0, max_y));
    }

    #[test]
    fn test_fit_zoom() {
        let width_zoom = fit_width_zoom(&[LETTER, LANDSCAPE], 792.0 + 2.0 * PADDING);
        assert!((width_zoom - 1.0).abs() < 1e-6);
        let page_zoom = fit_page_zoom(&[LETTER], 2000.0, 792.0 / 2.0 + 2.0 * PADDING);
        assert!((page_zoom - 0.5).abs() < 1e-6);
        assert_eq!(fit_width_zoom(&[], 800.0), 1.0);
        assert_eq!(fit_width_zoom(&[LETTER], 0.0), MIN_ZOOM);
        assert_eq!(clamp_zoom(f32::NAN), 1.0);
    }
}
