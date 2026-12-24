//! Virtualized list state (`ScrollListState`) with O(1) fixed-height and O(log N)
//! prefix-sum variable-height visible-range queries, hit testing, wheel clamping,
//! and Fluent thin-scrollbar geometry helpers shared across list dialogs.

use crate::ui::win32_util::{drag_scroll_px, drag_scroll_px_with_offset};
use std::ops::Range;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;

/// Backing row height model for [`ScrollListState`].
#[derive(Debug, Clone)]
enum RowLayout {
    /// Uniform row height: O(1) visible range, row offset, total height, and hit testing.
    Fixed { count: usize, row_h: f32 },
    /// Variable row heights stored as a monotonically non-decreasing prefix-sum array
    /// (`prefix_y.len() == count + 1`, `prefix_y[0] == 0.0`): O(log N) visible range and
    /// hit testing via binary search, O(1) row offset and total height.
    Variable { prefix_y: Vec<f32> },
}

impl Default for RowLayout {
    fn default() -> Self {
        Self::Fixed {
            count: 0,
            row_h: 36.0,
        }
    }
}

/// Precomputed Fluent overlay scrollbar geometry matching `Canvas::draw_fluent_scrollbar`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollbarMetrics {
    pub track: D2D_RECT_F,
    pub hit_rect: D2D_RECT_F,
    pub thumb_top: f32,
    pub thumb_height: f32,
    pub travel: f32,
    pub ratio_top: f32,
    pub ratio_size: f32,
}

/// Lightweight zero-dependency virtualized vertical list state.
///
/// Tracks either uniform fixed row heights (`O(1)` queries) or arbitrary per-row heights
/// via a sorted prefix-sum array (`O(log N)` binary-search queries), along with viewport
/// bounds, clamped vertical scroll offset, wheel stepping, point/Y hit testing, and
/// Fluent scrollbar thumb metrics.
#[derive(Debug, Clone, Default)]
pub struct ScrollListState {
    layout: RowLayout,
    viewport: D2D_RECT_F,
    viewport_h: f32,
    scroll_y: f32,
    max_scroll: f32,
}

#[inline]
fn sanitize_height(h: f32) -> f32 {
    if h.is_finite() && h > 0.0 {
        h
    } else {
        0.0
    }
}

#[inline]
fn sanitize_fixed_row_h(row_h: f32) -> f32 {
    if row_h.is_finite() && row_h > 0.0 {
        row_h
    } else {
        1.0
    }
}

impl ScrollListState {
    /// Create an empty virtualized list state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a list state with `count` uniform-height rows (`O(1)` queries).
    pub fn with_fixed_rows(count: usize, row_h: f32) -> Self {
        let mut s = Self::new();
        s.set_fixed_rows(count, row_h);
        s
    }

    /// Create a list state with variable per-row heights backed by a prefix-sum array
    /// (`O(log N)` visible-range and hit-test queries).
    pub fn with_variable_heights(heights: &[f32]) -> Self {
        let mut s = Self::new();
        s.set_variable_heights(heights);
        s
    }

    /// Switch to (or update) uniform fixed-height mode (`O(1)`).
    pub fn set_fixed_rows(&mut self, count: usize, row_h: f32) {
        self.layout = RowLayout::Fixed {
            count,
            row_h: sanitize_fixed_row_h(row_h),
        };
        self.recompute_bounds();
    }

    /// Switch to (or update) variable-height mode using a monotonically non-decreasing
    /// prefix-sum array (`O(N)` build, `O(log N)` queries).
    pub fn set_variable_heights(&mut self, heights: &[f32]) {
        let mut prefix_y = match std::mem::take(&mut self.layout) {
            RowLayout::Variable { mut prefix_y } => {
                prefix_y.clear();
                prefix_y.reserve(heights.len().saturating_add(1).saturating_sub(prefix_y.capacity()));
                prefix_y
            }
            RowLayout::Fixed { .. } => Vec::with_capacity(heights.len().saturating_add(1)),
        };
        prefix_y.push(0.0);
        let mut acc = 0.0f32;
        for &h in heights {
            acc += sanitize_height(h);
            prefix_y.push(acc);
        }
        self.layout = RowLayout::Variable { prefix_y };
        self.recompute_bounds();
    }

    /// Update the visible viewport rectangle in client coordinates and clamp `scroll_y`.
    pub fn set_viewport(&mut self, viewport: D2D_RECT_F) {
        self.viewport = viewport;
        let h = viewport.bottom - viewport.top;
        self.viewport_h = if h.is_finite() && h > 0.0 { h } else { 0.0 };
        self.recompute_bounds();
    }

    /// Update only the viewport height (useful before layout geometry is known) and clamp `scroll_y`.
    pub fn set_viewport_height(&mut self, viewport_h: f32) {
        let h = if viewport_h.is_finite() && viewport_h > 0.0 {
            viewport_h
        } else {
            0.0
        };
        self.viewport_h = h;
        self.viewport.bottom = self.viewport.top + h;
        self.recompute_bounds();
    }

    #[inline]
    pub fn viewport(&self) -> D2D_RECT_F {
        self.viewport
    }

    #[inline]
    pub fn viewport_height(&self) -> f32 {
        self.viewport_h
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.layout {
            RowLayout::Fixed { count, .. } => *count,
            RowLayout::Variable { prefix_y } => prefix_y.len().saturating_sub(1),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn fixed_row_height(&self) -> Option<f32> {
        match self.layout {
            RowLayout::Fixed { row_h, .. } => Some(row_h),
            RowLayout::Variable { .. } => None,
        }
    }

    /// Total logical height of all rows (`O(1)`).
    #[inline]
    pub fn total_height(&self) -> f32 {
        match &self.layout {
            RowLayout::Fixed { count, row_h } => (*count as f32) * *row_h,
            RowLayout::Variable { prefix_y } => prefix_y.last().copied().unwrap_or(0.0),
        }
    }

    /// Maximum valid vertical scroll offset (`(total_height - viewport_h).max(0.0)`).
    #[inline]
    pub fn max_scroll(&self) -> f32 {
        self.max_scroll
    }

    /// Current clamped vertical scroll offset in pixels.
    #[inline]
    pub fn scroll_y(&self) -> f32 {
        self.scroll_y
    }

    /// Set and clamp `scroll_y` into `[0.0, max_scroll]`, returning the clamped value.
    #[inline]
    pub fn set_scroll_y(&mut self, scroll_y: f32) -> f32 {
        let s = if scroll_y.is_finite() { scroll_y } else { 0.0 };
        self.scroll_y = s.clamp(0.0, self.max_scroll);
        self.scroll_y
    }

    /// Re-clamp the current `scroll_y` into `[0.0, max_scroll]`.
    #[inline]
    pub fn clamp_scroll(&mut self) -> f32 {
        self.set_scroll_y(self.scroll_y)
    }

    /// Shift `scroll_y` by `delta_px` (positive scrolls down) with clamping.
    /// Returns `true` if `scroll_y` changed noticeably.
    pub fn scroll_by(&mut self, delta_px: f32) -> bool {
        if !delta_px.is_finite() || self.max_scroll <= 0.0 {
            self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll);
            return false;
        }
        let prev = self.scroll_y;
        let next = (prev + delta_px).clamp(0.0, self.max_scroll);
        self.scroll_y = next;
        (next - prev).abs() > 0.001
    }

    /// Apply a Win32 `WM_MOUSEWHEEL` delta using a direct pixel multiplier
    /// (`delta_px = -(wheel_delta as f32) * px_per_unit`).
    pub fn scroll_wheel_px(&mut self, wheel_delta: i32, px_per_unit: f32) -> bool {
        if !px_per_unit.is_finite() || px_per_unit <= 0.0 {
            return false;
        }
        self.scroll_by(-(wheel_delta as f32) * px_per_unit)
    }

    /// Apply a Win32 `WM_MOUSEWHEEL` delta stepping `rows_per_notch` rows per 120-unit notch.
    pub fn scroll_wheel_rows(
        &mut self,
        wheel_delta: i32,
        rows_per_notch: f32,
        fallback_row_h: f32,
    ) -> bool {
        let notches = (wheel_delta as f32) / 120.0;
        let row_h = self
            .fixed_row_height()
            .unwrap_or_else(|| sanitize_fixed_row_h(fallback_row_h));
        let step = row_h.max(1.0) * rows_per_notch.max(0.1);
        self.scroll_by(-notches * step)
    }

    /// Adjust `scroll_y` minimally so row `index` is fully visible inside the viewport.
    /// Returns `true` if `scroll_y` changed.
    pub fn scroll_to_keep_visible(&mut self, index: usize) -> bool {
        let (Some(top), Some(h)) = (self.row_top(index), self.row_height(index)) else {
            return false;
        };
        let bot = top + h;
        let prev = self.scroll_y;
        let mut next = prev;
        if top < next {
            next = top;
        } else if bot > next + self.viewport_h {
            next = (bot - self.viewport_h).max(0.0);
        }
        self.scroll_y = next.clamp(0.0, self.max_scroll);
        (self.scroll_y - prev).abs() > 0.001
    }

    /// Center row `index` vertically inside the viewport, clamped to `[0.0, max_scroll]`.
    pub fn scroll_centered_on(&mut self, index: usize) -> bool {
        let (Some(top), Some(h)) = (self.row_top(index), self.row_height(index)) else {
            return false;
        };
        let prev = self.scroll_y;
        let target = top - (self.viewport_h - h).max(0.0) * 0.5;
        self.scroll_y = target.clamp(0.0, self.max_scroll);
        (self.scroll_y - prev).abs() > 0.001
    }

    /// Exact range of rows overlapping `[scroll_y, scroll_y + viewport_h)` for the current state.
    ///
    /// Complexity: `O(1)` for fixed row height, `O(log N)` for variable row heights.
    #[inline]
    pub fn visible_range(&self) -> Range<usize> {
        self.visible_range_for(self.scroll_y, self.viewport_h)
    }

    /// Exact range of rows overlapping `[scroll_y, scroll_y + viewport_h)`.
    ///
    /// A row `i` with vertical span `[y0, y1)` is included iff `y1 > top` and `y0 < bottom`.
    /// Complexity: `O(1)` for fixed row height, `O(log N)` for variable row heights.
    pub fn visible_range_for(&self, scroll_y: f32, viewport_h: f32) -> Range<usize> {
        let count = self.len();
        if count == 0 || !viewport_h.is_finite() || viewport_h <= 0.0 {
            return 0..0;
        }
        let top = if scroll_y.is_finite() {
            scroll_y.max(0.0)
        } else {
            0.0
        };
        let bottom = top + viewport_h;
        if !bottom.is_finite() || bottom <= top {
            return 0..0;
        }

        match &self.layout {
            RowLayout::Fixed { count, row_h } => {
                let count = *count;
                let row_h = *row_h;
                let mut first = ((top / row_h).floor().max(0.0) as usize).min(count);
                // Guard against IEEE-754 rounding at exact row boundaries.
                while first > 0 && (first as f32) * row_h > top {
                    first -= 1;
                }
                while first < count && ((first + 1) as f32) * row_h <= top {
                    first += 1;
                }

                let mut end = ((bottom / row_h).ceil().max(0.0) as usize).min(count);
                while end < count && (end as f32) * row_h < bottom {
                    end += 1;
                }
                while end > first && ((end - 1) as f32) * row_h >= bottom {
                    end -= 1;
                }
                first..end
            }
            RowLayout::Variable { prefix_y } => {
                // First index `i` with `prefix_y[i + 1] > top`.
                let first = prefix_y[1..].partition_point(|&row_bot| row_bot <= top);
                if first >= count {
                    return count..count;
                }
                // First index `j` with `prefix_y[j] >= bottom`.
                let end = prefix_y[..count].partition_point(|&row_top| row_top < bottom);
                first..end.max(first)
            }
        }
    }

    /// Top Y offset of row `index` in content coordinates (`0.0` = top of row 0), `O(1)`.
    #[inline]
    pub fn row_top(&self, index: usize) -> Option<f32> {
        match &self.layout {
            RowLayout::Fixed { count, row_h } => {
                (index < *count).then_some((index as f32) * *row_h)
            }
            RowLayout::Variable { prefix_y } => {
                let count = prefix_y.len().saturating_sub(1);
                (index < count).then(|| prefix_y[index])
            }
        }
    }

    /// Height of row `index` in pixels (`O(1)`).
    #[inline]
    pub fn row_height(&self, index: usize) -> Option<f32> {
        match &self.layout {
            RowLayout::Fixed { count, row_h } => (index < *count).then_some(*row_h),
            RowLayout::Variable { prefix_y } => {
                let count = prefix_y.len().saturating_sub(1);
                (index < count).then(|| (prefix_y[index + 1] - prefix_y[index]).max(0.0))
            }
        }
    }

    /// Top Y coordinate of row `index` in viewport/client coordinates (`O(1)`).
    #[inline]
    pub fn row_y_in_viewport(&self, index: usize) -> Option<f32> {
        Some(self.viewport.top + self.row_top(index)? - self.scroll_y)
    }

    /// Full (unclipped) client-coordinate rect of row `index`, inset vertically by `inset_y`.
    #[inline]
    pub fn row_rect(&self, index: usize, inset_y: f32) -> Option<D2D_RECT_F> {
        let ry = self.row_y_in_viewport(index)?;
        let rh = self.row_height(index)?;
        Some(D2D_RECT_F {
            left: self.viewport.left,
            top: ry + inset_y,
            right: self.viewport.right,
            bottom: ry + rh - inset_y,
        })
    }

    /// Clipped hit-test rect of row `index` inside the viewport (returns `None` if clipped
    /// to `<= 2.0` pixels high).
    #[inline]
    pub fn row_hit_rect(&self, index: usize, inset_y: f32) -> Option<D2D_RECT_F> {
        let r = self.row_rect(index, inset_y)?;
        let hit = D2D_RECT_F {
            left: r.left,
            top: r.top.max(self.viewport.top),
            right: r.right,
            bottom: r.bottom.min(self.viewport.bottom),
        };
        (hit.bottom > hit.top + 2.0).then_some(hit)
    }

    /// Hit-test a client-coordinate vertical position `y` against visible rows inside `viewport`.
    ///
    /// Complexity: `O(1)` for fixed row height, `O(log N)` for variable row heights.
    pub fn hit_test(&self, y_in_viewport: f32) -> Option<usize> {
        if !y_in_viewport.is_finite()
            || y_in_viewport < self.viewport.top
            || y_in_viewport >= self.viewport.bottom
        {
            return None;
        }
        let content_y = (y_in_viewport - self.viewport.top) + self.scroll_y;
        self.hit_test_content_y(content_y)
    }

    /// Hit-test a client-coordinate `(x, y)` point against `viewport` bounds and visible rows.
    pub fn hit_test_point(&self, x: f32, y: f32) -> Option<usize> {
        if !x.is_finite() || x < self.viewport.left || x > self.viewport.right {
            return None;
        }
        self.hit_test(y)
    }

    /// Hit-test a content-space vertical offset `content_y` (`0.0` = top of row 0).
    ///
    /// Complexity: `O(1)` for fixed row height, `O(log N)` for variable row heights.
    pub fn hit_test_content_y(&self, content_y: f32) -> Option<usize> {
        let count = self.len();
        let total = self.total_height();
        if count == 0 || !content_y.is_finite() || content_y < 0.0 || content_y >= total {
            return None;
        }
        match &self.layout {
            RowLayout::Fixed { count, row_h } => {
                let mut idx = (content_y / *row_h).floor() as usize;
                while idx > 0 && (idx as f32) * *row_h > content_y {
                    idx -= 1;
                }
                while idx + 1 < *count && ((idx + 1) as f32) * *row_h <= content_y {
                    idx += 1;
                }
                (idx < *count).then_some(idx)
            }
            RowLayout::Variable { prefix_y } => {
                let idx = prefix_y[1..].partition_point(|&row_bot| row_bot <= content_y);
                (idx < count && content_y >= prefix_y[idx] && content_y < prefix_y[idx + 1])
                    .then_some(idx)
            }
        }
    }

    /// Return `true` when `(x, y)` lies over the list viewport or its right-hand scrollbar gutter.
    #[inline]
    pub fn contains_wheel_point(&self, x: f32, y: f32, right_gutter_px: f32) -> bool {
        x >= self.viewport.left
            && x <= self.viewport.right + right_gutter_px
            && y >= self.viewport.top
            && y <= self.viewport.bottom
    }

    /// Return `true` when content overflows the viewport enough to show a Fluent scrollbar.
    #[inline]
    pub fn has_scrollbar(&self) -> bool {
        self.max_scroll > 1.0
    }

    /// Compute Fluent thin-scrollbar metrics matching `Canvas::draw_fluent_scrollbar`.
    /// Returns `None` when the list does not overflow (`max_scroll <= 1.0`).
    pub fn scrollbar_metrics(
        &self,
        track: D2D_RECT_F,
        hit_rect: D2D_RECT_F,
        sc: f32,
    ) -> Option<ScrollbarMetrics> {
        if !self.has_scrollbar() {
            return None;
        }
        let sc = if sc.is_finite() && sc > 0.0 { sc } else { 1.0 };
        let track_h = (track.bottom - track.top).max(1.0);
        let total_h = self.total_height().max(1.0);
        let ratio_size = (self.viewport_h / total_h).clamp(0.14, 0.92);
        let thumb_height = (track_h * ratio_size).clamp(24.0 * sc, track_h);
        let travel = (track_h - thumb_height).max(0.0);
        let ratio_top = (self.scroll_y / self.max_scroll).clamp(0.0, 1.0);
        let thumb_top = track.top + travel * ratio_top;
        Some(ScrollbarMetrics {
            track,
            hit_rect,
            thumb_top,
            thumb_height,
            travel,
            ratio_top,
            ratio_size,
        })
    }

    /// Apply a direct scrollbar track drag (maps pointer Y linearly across `track`).
    pub fn drag_scrollbar_direct(&mut self, track: D2D_RECT_F, y: f32) -> bool {
        drag_scroll_px(Some(track), y, self.max_scroll, &mut self.scroll_y)
    }

    /// Start a thumb drag at pointer coordinate `y`: preserves cursor grab offset when pressing
    /// on the thumb, or jumps the thumb center onto `y` when clicking the track gutter.
    /// Returns the `grab_offset` to pass to [`Self::drag_scrollbar_with_offset`].
    pub fn begin_thumb_drag(&mut self, metrics: ScrollbarMetrics, y: f32) -> f32 {
        if y >= metrics.thumb_top && y <= metrics.thumb_top + metrics.thumb_height {
            y - metrics.thumb_top
        } else {
            let grab = metrics.thumb_height * 0.5;
            let _ = self.drag_scrollbar_with_offset(metrics, y, grab);
            grab
        }
    }

    /// Continue a grab-offset thumb drag using the `grab_offset` returned by [`Self::begin_thumb_drag`].
    pub fn drag_scrollbar_with_offset(
        &mut self,
        metrics: ScrollbarMetrics,
        y: f32,
        grab_offset: f32,
    ) -> bool {
        drag_scroll_px_with_offset(
            Some(metrics.track),
            y,
            grab_offset,
            metrics.travel,
            self.max_scroll,
            &mut self.scroll_y,
        )
    }

    #[inline]
    fn recompute_bounds(&mut self) {
        let total = self.total_height();
        let vis = self.viewport_h.max(0.0);
        self.max_scroll = (total - vis).max(0.0);
        if !self.scroll_y.is_finite() {
            self.scroll_y = 0.0;
        }
        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
        D2D_RECT_F {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn empty_and_single_row_boundaries() {
        // Zero rows (fixed)
        let mut empty = ScrollListState::with_fixed_rows(0, 36.0);
        empty.set_viewport(rect(10.0, 20.0, 310.0, 220.0));
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.total_height(), 0.0);
        assert_eq!(empty.max_scroll(), 0.0);
        assert_eq!(empty.visible_range(), 0..0);
        assert_eq!(empty.row_top(0), None);
        assert_eq!(empty.hit_test(50.0), None);
        assert!(!empty.has_scrollbar());
        assert!(empty
            .scrollbar_metrics(rect(300.0, 20.0, 310.0, 220.0), rect(300.0, 20.0, 310.0, 220.0), 1.0)
            .is_none());
        assert!(!empty.scroll_wheel_px(-120, 0.45));

        // Zero rows (variable)
        let mut empty_var = ScrollListState::with_variable_heights(&[]);
        empty_var.set_viewport(rect(0.0, 0.0, 200.0, 200.0));
        assert_eq!(empty_var.visible_range(), 0..0);
        assert_eq!(empty_var.hit_test(10.0), None);

        // Single row shorter than viewport
        let mut single = ScrollListState::with_fixed_rows(1, 36.0);
        single.set_viewport(rect(10.0, 100.0, 310.0, 300.0));
        assert_eq!(single.len(), 1);
        assert_eq!(single.total_height(), 36.0);
        assert_eq!(single.max_scroll(), 0.0);
        assert_eq!(single.visible_range(), 0..1);
        assert_eq!(single.row_top(0), Some(0.0));
        assert_eq!(single.row_y_in_viewport(0), Some(100.0));
        assert_eq!(single.hit_test(99.9), None);
        assert_eq!(single.hit_test(100.0), Some(0));
        assert_eq!(single.hit_test(135.5), Some(0));
        assert_eq!(single.hit_test(136.0), None);
        assert!(!single.has_scrollbar());

        // Single row taller than viewport (scrollable single row)
        let mut tall = ScrollListState::with_variable_heights(&[420.0]);
        tall.set_viewport(rect(0.0, 0.0, 200.0, 150.0));
        assert_eq!(tall.max_scroll(), 270.0);
        assert!(tall.has_scrollbar());
        assert_eq!(tall.visible_range(), 0..1);
        tall.set_scroll_y(200.0);
        assert_eq!(tall.visible_range(), 0..1);
        assert_eq!(tall.hit_test(100.0), Some(0));

        // Non-finite inputs are sanitized cleanly
        tall.set_scroll_y(f32::NAN);
        assert_eq!(tall.scroll_y(), 0.0);
        tall.set_scroll_y(f32::INFINITY);
        assert_eq!(tall.scroll_y(), 0.0);
        assert_eq!(tall.visible_range_for(f32::NAN, 100.0), 0..1);
        assert_eq!(tall.visible_range_for(0.0, f32::NAN), 0..0);
        assert_eq!(tall.hit_test(f32::NAN), None);
    }

    #[test]
    fn ten_thousand_fixed_rows_o1_visible_range_hit_test_and_clamping() {
        let count = 10_000usize;
        let row_h = 36.0f32;
        let vp_top = 100.0f32;
        let vp_h = 216.0f32; // exactly 6 rows visible
        let mut list = ScrollListState::with_fixed_rows(count, row_h);
        list.set_viewport(rect(24.0, vp_top, 824.0, vp_top + vp_h));

        assert_eq!(list.total_height(), 360_000.0);
        assert_eq!(list.max_scroll(), 360_000.0 - 216.0);

        // Top of list: rows 0..6
        assert_eq!(list.visible_range(), 0..6);
        assert_eq!(list.hit_test(vp_top + 1.0), Some(0));
        assert_eq!(list.hit_test(vp_top + 35.9), Some(0));
        assert_eq!(list.hit_test(vp_top + 36.0), Some(1));
        assert_eq!(list.hit_test(vp_top + vp_h - 0.1), Some(5));
        assert_eq!(list.hit_test(vp_top + vp_h), None); // outside viewport bottom

        // Deep in list (row 7,500 at half-row offset = 7500 * 36 + 18 = 270_018)
        list.set_scroll_y(7500.0 * row_h + 18.0);
        let vis = list.visible_range();
        // Partially visible row 7500 (18px) + 5 full rows + partially visible row 7506 (18px) = 7 rows
        assert_eq!(vis, 7500..7507);
        assert_eq!(list.row_top(7500), Some(270_000.0));
        assert_eq!(list.row_y_in_viewport(7500), Some(vp_top - 18.0));
        assert_eq!(list.hit_test(vp_top + 17.5), Some(7500));
        assert_eq!(list.hit_test(vp_top + 18.5), Some(7501));
        assert_eq!(list.hit_test_point(10.0, vp_top + 18.5), None); // left of viewport
        assert_eq!(list.hit_test_point(100.0, vp_top + 18.5), Some(7501));

        // Bottom clamping beyond max_scroll
        list.set_scroll_y(999_999.0);
        assert_eq!(list.scroll_y(), list.max_scroll());
        assert_eq!(list.visible_range(), 9994..10_000);
        assert_eq!(list.hit_test(vp_top + vp_h - 1.0), Some(9999));

        // Wheel clamping at bottom and top
        assert!(!list.scroll_wheel_px(-120, 0.45)); // already at bottom
        assert!(list.scroll_wheel_px(120, 0.45)); // scroll up
        list.set_scroll_y(0.0);
        assert!(!list.scroll_wheel_px(120, 0.45)); // already at top
        assert!(list.scroll_wheel_px(-120, 0.45)); // scroll down 54px
        assert!((list.scroll_y() - 54.0).abs() < 0.01);
    }

    #[test]
    fn ten_thousand_variable_rows_prefix_sum_matches_brute_force() {
        let count = 10_000usize;
        // Deterministic varied heights: 24, 36, 48, 60, 72, 28, 44, ...
        let heights: Vec<f32> = (0..count)
            .map(|i| match i % 5 {
                0 => 24.0,
                1 => 36.0,
                2 => 52.0,
                3 => 40.0,
                _ => 68.0,
            })
            .collect();
        let mut list = ScrollListState::with_variable_heights(&heights);
        let vp_top = 50.0f32;
        let vp_h = 300.0f32;
        list.set_viewport(rect(0.0, vp_top, 400.0, vp_top + vp_h));

        // Expected total height: 2000 * (24 + 36 + 52 + 40 + 68) = 2000 * 220 = 440_000
        assert!((list.total_height() - 440_000.0).abs() < 1e-2);

        // Compare O(log N) visible_range & hit_test against brute-force reference at multiple offsets
        let test_scrolls = [
            0.0,
            13.0,
            24.0,
            220.0,
            110_017.5,
            250_000.0,
            list.max_scroll() - 50.0,
            list.max_scroll(),
        ];
        for scroll in test_scrolls {
            list.set_scroll_y(scroll);
            let got = list.visible_range();

            // Brute-force visible range
            let top = list.scroll_y();
            let bot = top + vp_h;
            let mut acc = 0.0f32;
            let mut ref_start = count;
            let mut ref_end = 0usize;
            for (i, &h) in heights.iter().enumerate() {
                let r0 = acc;
                let r1 = acc + h;
                if r1 > top && r0 < bot {
                    ref_start = ref_start.min(i);
                    ref_end = i + 1;
                }
                acc = r1;
            }
            let expected = if ref_start < ref_end {
                ref_start..ref_end
            } else {
                0..0
            };
            assert_eq!(got, expected, "mismatch at scroll={scroll}");
            assert!(got.len() <= 15, "only visible rows should be returned");

            // Hit-test every visible row midpoint
            for i in got {
                let r_top = list.row_top(i).unwrap();
                let r_h = list.row_height(i).unwrap();
                assert_eq!(r_h, heights[i]);
                let mid_content = r_top + r_h * 0.5;
                assert_eq!(list.hit_test_content_y(mid_content), Some(i));
                let mid_vp = vp_top + (mid_content - list.scroll_y());
                if mid_vp >= vp_top && mid_vp < vp_top + vp_h {
                    assert_eq!(list.hit_test(mid_vp), Some(i));
                }
            }
        }
    }

    #[test]
    fn scrollbar_metrics_thumb_drag_and_keep_visible() {
        // 40 rows * 34px = 1360px total, 272px viewport => max_scroll = 1088px
        let mut list = ScrollListState::with_fixed_rows(40, 34.0);
        list.set_viewport(rect(20.0, 100.0, 460.0, 372.0));
        assert!((list.max_scroll() - 1088.0).abs() < 0.01);

        // Center row 20 => 680 - 119 = 561
        assert!(list.scroll_centered_on(20));
        assert!((list.scroll_y() - 561.0).abs() < 0.01);

        // Wheel down by 1 notch (3 rows = 102px) from 0
        list.set_scroll_y(0.0);
        assert!(list.scroll_wheel_rows(-120, 3.0, 34.0));
        assert!((list.scroll_y() - 102.0).abs() < 0.01);

        // Keep row 10 visible from scroll=0 -> 102
        list.set_scroll_y(0.0);
        assert!(list.scroll_to_keep_visible(10));
        assert!((list.scroll_y() - 102.0).abs() < 0.01);
        // Keep row 2 visible from scroll=102 -> 68
        assert!(list.scroll_to_keep_visible(2));
        assert!((list.scroll_y() - 68.0).abs() < 0.01);

        // Scrollbar metrics & thumb drag
        let track = rect(468.0, 102.0, 477.0, 370.0);
        let hit = rect(465.0, 102.0, 479.0, 370.0);
        let sb = list
            .scrollbar_metrics(track, hit, 1.0)
            .expect("overflowing list must produce scrollbar metrics");
        assert!((sb.ratio_size - (272.0 / 1360.0)).abs() < 0.001);
        assert!((sb.ratio_top - (68.0 / 1088.0)).abs() < 0.001);
        assert!(sb.thumb_height >= 24.0);
        assert!(sb.travel > 0.0);

        // Grab thumb near its top and drag down to bottom of track
        let grab = list.begin_thumb_drag(sb, sb.thumb_top + 4.0);
        assert!((grab - 4.0).abs() < 0.01);
        assert!(list.drag_scrollbar_with_offset(sb, track.bottom, grab));
        assert!((list.scroll_y() - list.max_scroll()).abs() < 0.01);

        // Direct track drag to midpoint
        assert!(list.drag_scrollbar_direct(track, (track.top + track.bottom) * 0.5));
        assert!((list.scroll_y() - list.max_scroll() * 0.5).abs() < 0.5);
    }
}
