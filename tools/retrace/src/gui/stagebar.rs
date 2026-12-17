/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Shared viewport gestures for the critical-path strip and allocation shares.
//! Counter composition is drawn by detail_ui, not a second unused renderer.

/// The bar's own viewport, kept per open popup so zooming one action and
/// closing it does not zoom the next one.
#[derive(Clone, Debug, Default)]
pub struct BarState {
    /// left edge of the view, in bar units
    pub v0: f64,
    /// view width in bar units; `None` means "the whole bar"
    pub vw: Option<f64>,
}

/// The view never holds less than one part in this many of the bar.
const DEEPEST: f64 = 20_000.0;

impl BarState {
    /// The view as an explicit range, resolving the fitted case.
    pub(crate) fn view(&self, denom: i64) -> (f64, f64) {
        let full = denom.max(1) as f64;
        let w = self.vw.unwrap_or(full).clamp(full / DEEPEST, full);
        let v0 = self.v0.clamp(0.0, (full - w).max(0.0));
        (v0, w)
    }

    /// Zoom by `factor` keeping the bar unit under `frac` (0..1 across
    /// the rect) where it is.
    pub(crate) fn zoom_at(&mut self, factor: f64, frac: f64, denom: i64) {
        let full = denom.max(1) as f64;
        let (v0, w) = self.view(denom);
        let anchor = v0 + w * frac.clamp(0.0, 1.0);
        let nw = (w / factor).clamp(full / DEEPEST, full);
        self.v0 = (anchor - nw * frac.clamp(0.0, 1.0)).clamp(0.0, (full - nw).max(0.0));
        self.vw = Some(nw);
    }

    pub fn fit(&mut self) {
        self.v0 = 0.0;
        self.vw = None;
    }

    /// Whether all of the bar is in view: it was never zoomed, or it was zoomed all the way out
    /// again.
    pub(crate) fn fitted(&self, denom: i64) -> bool {
        self.view(denom).1 >= denom.max(1) as f64
    }

    /// Bring `t0..t0+len` into view without changing the zoom — walking
    /// to something that scrolled off screen is walking to something
    /// nobody can see.
    pub(crate) fn reveal_span(&mut self, t0: i64, len: i64, denom: i64) {
        let full = denom.max(1) as f64;
        let (v0, w) = self.view(denom);
        let (a, b) = (t0 as f64, t0.saturating_add(len.max(0)) as f64);
        let nv0 = if a < v0 {
            a
        } else if b > v0 + w {
            b - w
        } else {
            return;
        };
        self.v0 = nv0.clamp(0.0, (full - w).max(0.0));
        self.vw = Some(w);
    }
}

/// How wide a strip is laid out in `ui`: as wide as there is room for, short of where the
/// scroll bar of the window around it takes the pointer.
///
/// A scroll bar that floats over what it scrolls has no room of its own. The end of a strip
/// that lay under it could not be pointed at, zoomed about or dragged: the scroll bar had
/// the pointer there.
pub(crate) fn width_in(ui: &egui::Ui) -> f32 {
    let scroll = &ui.spacing().scroll;
    let under_the_scroll_bar = (scroll.bar_width - scroll.allocated_width()).max(0.0);
    (ui.available_width() - under_the_scroll_bar).max(0.0)
}

/// How a bar viewport is driven: drag to pan, pinch or wheel to zoom
/// about the pointer, shift-wheel to pan, double-click to fit.
///
/// Any strip laid out along a [`BarState`] calls this, so the gestures
/// cannot drift apart between one and the next. `resp` must have been
/// allocated with `Sense::click_and_drag()`.
///
/// The wheel that moves the view is taken from the input, so that a scroll
/// area around the strip does not scroll by it as well.
pub(crate) fn gestures(
    ui: &egui::Ui,
    resp: &egui::Response,
    rect: egui::Rect,
    denom: i64,
    st: &mut BarState,
) {
    let full = denom.max(1) as f64;
    if resp.double_clicked() {
        st.fit();
    }
    let (v0, vw) = st.view(denom);
    if resp.dragged() {
        st.v0 = (v0 - resp.drag_delta().x as f64 / rect.width().max(1.0) as f64 * vw)
            .clamp(0.0, (full - vw).max(0.0));
        st.vw = Some(vw);
    }
    if resp.hovered() {
        let (scroll, zoom, pos) =
            ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta(), i.pointer.hover_pos()));
        let frac = pos
            .map(|p| ((p.x - rect.left()) / rect.width().max(1.0)) as f64)
            .unwrap_or(0.5);
        // Whether the wheel can still move the view that way. A view that is as far as it goes
        // leaves the wheel to what is around the strip.
        let zooms = if scroll.y > 0.0 {
            vw > full / DEEPEST
        } else {
            scroll.y < 0.0 && vw < full
        };
        if (zoom - 1.0).abs() > 1e-4 {
            st.zoom_at(zoom as f64, frac, denom);
        } else if scroll.y.abs() > 0.5 {
            // a wheel mouse has no pinch to send; over the bar the wheel
            // is the zoom, which is why this is gated on hover
            st.zoom_at((1.0 + scroll.y as f64 / 400.0).clamp(0.2, 5.0), frac, denom);
        }
        let (v0, vw) = st.view(denom);
        let pans = if scroll.x > 0.0 {
            v0 > 0.0
        } else {
            scroll.x < 0.0 && v0 < full - vw
        };
        if scroll.x.abs() > 0.5 {
            st.v0 = (v0 - scroll.x as f64 / rect.width().max(1.0) as f64 * vw)
                .clamp(0.0, (full - vw).max(0.0));
            st.vw = Some(vw);
        }
        // A scroll area scrolls by what is left of the wheel once its content is drawn. The
        // last of a notch is too small to zoom by, and is taken all the same: the strip would
        // creep from under the pointer by it.
        if zooms || pans {
            ui.input_mut(|i| {
                if zooms {
                    i.smooth_scroll_delta.y = 0.0;
                }
                if pans {
                    i.smooth_scroll_delta.x = 0.0;
                }
            });
        }
    }
}

/// A segment that holds time but rounds below one percent reads `<1%`,
/// so it is not confused with one that holds none. Carries its own `%`.
pub(super) fn share(us: i64, dur: i64) -> String {
    let p = 100i128 * i128::from(us.max(0)) / i128::from(dur.max(1));
    if p == 0 && us > 0 {
        "<1%".to_owned()
    } else {
        format!("{p}%")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sliver_that_holds_time_is_not_drawn_as_zero_percent() {
        assert_eq!(share(0, 1_000), "0%");
        assert_eq!(share(1, 1_000), "<1%");
        assert_eq!(share(310, 1_000), "31%");
        assert_eq!(share(0, 0), "0%");
        assert_eq!(share(i64::MAX, i64::MAX), "100%");
        assert_eq!(share(-1, 1), "0%");
    }

    #[test]
    fn zoom_keeps_the_unit_under_the_cursor() {
        let mut st = BarState::default();
        let denom = 1_000_000;
        st.zoom_at(4.0, 0.5, denom);
        let (v0, vw) = st.view(denom);
        assert!((v0 + vw * 0.5 - 500_000.0).abs() < 1.0);
        assert!((vw - 250_000.0).abs() < 1.0);
        st.zoom_at(0.001, 0.0, denom);
        let (v0, vw) = st.view(denom);
        assert_eq!(v0, 0.0);
        assert!((vw - denom as f64).abs() < 1.0);
    }

    #[test]
    fn a_view_is_fitted_until_it_holds_less_than_the_whole_bar() {
        let denom = 1_000;
        let mut st = BarState::default();
        assert!(st.fitted(denom));
        st.zoom_at(2.0, 0.5, denom);
        assert!(!st.fitted(denom));
        st.zoom_at(0.1, 0.5, denom);
        assert!(
            st.fitted(denom),
            "zoomed all the way out, it is fitted again"
        );
    }

    /// A strip at the top of a scroll area that can scroll both ways, with the pointer over the
    /// strip. Gives how far the area has scrolled once `wheel` was turned and has come to rest.
    fn scrolled_by_the_wheel_over_a_strip(st: &mut BarState, wheel: egui::Vec2) -> egui::Vec2 {
        let ctx = egui::Context::default();
        let mut scrolled = egui::Vec2::ZERO;
        let mut pass = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(300.0, 200.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let area = egui::ScrollArea::both().show(ui, |ui| {
                    let (rect, resp) = ui.allocate_exact_size(
                        egui::vec2(200.0, 30.0),
                        egui::Sense::click_and_drag(),
                    );
                    gestures(ui, &resp, rect, 1_000, st);
                    ui.allocate_space(egui::vec2(2_000.0, 2_000.0));
                });
                scrolled = area.state.offset;
            });
            output.textures_delta.clear();
        };
        pass(Vec::new());
        pass(vec![egui::Event::PointerMoved(egui::pos2(100.0, 15.0))]);
        pass(vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: wheel,
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
        }]);
        // the wheel is smoothed over the passes that follow it
        for _ in 0..40 {
            pass(Vec::new());
        }
        scrolled
    }

    #[test]
    fn the_wheel_that_zooms_a_strip_does_not_scroll_what_is_around_it() {
        // Zoomed in, the wheel turned down zooms out, and the area would scroll down by it.
        let mut st = BarState::default();
        st.zoom_at(100.0, 0.5, 1_000);
        let scrolled = scrolled_by_the_wheel_over_a_strip(&mut st, egui::vec2(0.0, -60.0));
        let (_, vw) = st.view(1_000);
        assert!(vw > 10.0, "the wheel should zoom the strip out, not {vw}");
        assert!(!st.fitted(1_000), "this much of the wheel does not fit it");
        assert_eq!(
            scrolled,
            egui::Vec2::ZERO,
            "the area should not scroll by the same wheel"
        );
    }

    #[test]
    fn the_wheel_that_pans_a_strip_does_not_scroll_what_is_around_it() {
        // Zoomed in on the middle, the wheel turned sideways pans, and the area would scroll
        // sideways by it.
        let mut st = BarState::default();
        st.zoom_at(100.0, 0.5, 1_000);
        let (before, _) = st.view(1_000);
        let scrolled = scrolled_by_the_wheel_over_a_strip(&mut st, egui::vec2(-60.0, 0.0));
        let (after, _) = st.view(1_000);
        assert!(after > before, "the wheel should pan the strip: {after}");
        assert_eq!(
            scrolled,
            egui::Vec2::ZERO,
            "the area should not scroll by the same wheel"
        );
    }

    #[test]
    fn a_strip_that_cannot_zoom_further_leaves_the_wheel_to_what_is_around_it() {
        // All of it in view: there is nothing to zoom out to, and the area scrolls.
        let mut st = BarState::default();
        let scrolled = scrolled_by_the_wheel_over_a_strip(&mut st, egui::vec2(0.0, -60.0));
        assert!(st.fitted(1_000));
        assert!(
            scrolled.y > 30.0,
            "the area should scroll by the wheel, not by {scrolled}"
        );
    }

    #[test]
    fn a_strip_is_short_of_a_scroll_bar_that_floats_over_what_it_scrolls() {
        let ctx = egui::Context::default();
        let mut short_by = Vec::new();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(300.0, 200.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            let room = ui.available_width();
            // The scroll bars that a window starts out with float: at their widest they take
            // the pointer over the last ten points of what they scroll.
            assert!(ui.spacing().scroll.floating);
            short_by.push(room - width_in(ui));
            // One that has room of its own takes none from the strip.
            ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
            short_by.push(room - width_in(ui));
            // nor does one that floats over room that is kept for it
            ui.spacing_mut().scroll = egui::style::ScrollStyle {
                floating_allocated_width: 10.0,
                ..egui::style::ScrollStyle::floating()
            };
            short_by.push(room - width_in(ui));
        });
        output.textures_delta.clear();
        assert_eq!(short_by, [10.0, 0.0, 0.0]);
    }

    #[test]
    fn reveal_scrolls_a_selected_span_into_view() {
        let mut st = BarState::default();
        let denom = 1_000_000;
        st.zoom_at(10.0, 0.0, denom);
        st.reveal_span(900_000, 1_000, denom);
        let (v0, vw) = st.view(denom);
        assert!(v0 <= 900_000.0 && 901_000.0 <= v0 + vw + 1.0);
        st.reveal_span(i64::MAX - 1, i64::MAX, i64::MAX);
        let (v0, vw) = st.view(i64::MAX);
        assert!(v0.is_finite() && vw.is_finite());
    }
}
