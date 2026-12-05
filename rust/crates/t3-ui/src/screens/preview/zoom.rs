//! Port of apps/web/src/components/chat/ZoomableImage.tsx: an image in a full-screen viewer that
//! zooms from fit to eight times and pans. A click (or Enter/Space) toggles 200% at that point,
//! `+`/`=` and `-` step by half again, `0` fits, Control + wheel (a trackpad pinch) zooms about
//! the pointer, a mouse drag pans a zoomed image and, through [`ZoomHandle::pan`], the arrow keys
//! pan it before a gallery steps. A new window size fits the image again.
//!
//! NSH scrolls one axis per native view, so the viewport is a horizontal scroll around a vertical
//! one (as the file viewer's image and the PDF pages are).

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use nsh_core::{TouchEvent, TouchPhase, prelude::*};

use crate::i18n::{Value, t, tr};

/// TS `MAX_ZOOM`.
pub(crate) const MAX_ZOOM: f32 = 8.0;
/// TS: an arrow key pans this far.
const PAN_STEP: f32 = 40.0;
/// TS: a pointer that moves this far is a drag, not a click.
const DRAG_SLOP: f32 = 4.0;

/// TS `maxHeight`: the viewport's tallest, below the dialog's caption and controls.
pub(crate) fn max_height(viewer_height: f32) -> f32 {
    (viewer_height * 0.86).min(viewer_height - 160.0).max(1.0)
}

/// TS: the widest the viewport may be (`--media-width`, the fit's width).
pub(crate) fn max_width(viewer_width: f32) -> f32 {
    (viewer_width * 0.92 - if viewer_width >= 640.0 { 96.0 } else { 0.0 }).max(1.0)
}

/// TS `fit`: the scale that shows the whole image in the viewer, never above its own size (a
/// vector may grow). A size that is no number fits nothing (`1`).
pub(crate) fn fit_scale(viewer: (f32, f32), natural: (u32, u32), vector: bool) -> f32 {
    let (width, height) = (natural.0.max(1) as f32, natural.1.max(1) as f32);
    let fit = (if vector { f32::INFINITY } else { 1.0 })
        .min(max_width(viewer.0) / width)
        .min(max_height(viewer.1) / height);
    if fit.is_finite() && fit > 0.0 {
        fit
    } else {
        1.0
    }
}

/// TS `changeZoom`'s clamp to `1..=MAX_ZOOM`; `None` for a zoom that is no number (a wheel delta
/// that is none), which TS would apply as NaN.
pub(crate) fn clamp_zoom(next: f32) -> Option<f32> {
    (!next.is_nan()).then(|| next.clamp(1.0, MAX_ZOOM))
}

/// TS `changeZoom`: the scroll offsets that keep the point under `point` (in the viewport) in
/// place as the zoom goes from `zoom` to `next`.
pub(crate) fn anchored_scroll(
    scroll: (f32, f32),
    point: (f32, f32),
    zoom: f32,
    next: f32,
) -> (f32, f32) {
    let anchor = |offset: f32, at: f32| ((offset + at) / zoom * next - at).max(0.0);
    (anchor(scroll.0, point.0), anchor(scroll.1, point.1))
}

/// TS `onKeyDown`: the zoom a key asks for, if it asks for one.
pub(crate) fn key_zoom(key: &str, zoom: f32) -> Option<f32> {
    match key {
        "Enter" | " " => Some(if zoom > 1.0 { 1.0 } else { 2.0 }),
        "+" | "=" => Some(zoom * 1.5),
        "-" => Some(zoom / 1.5),
        "0" => Some(1.0),
        _ => None,
    }
}

/// TS: Control + wheel (a pinch) by `delta_y` points.
pub(crate) fn wheel_zoom(zoom: f32, delta_y: f32) -> f32 {
    zoom * (-delta_y * 0.01).exp()
}

/// TS `ZoomableImageHandle`: lets the dialog around the image ask it to pan with an arrow key
/// before the key steps through a gallery.
#[derive(Clone, Default)]
pub(crate) struct ZoomHandle(Rc<RefCell<Option<Rc<ZoomViewport>>>>);

struct ZoomViewport {
    focused: Cell<bool>,
    /// Pans the zoomed image along an arrow key, saying whether it took the key.
    pan: Box<dyn Fn(&str) -> bool>,
}

impl ZoomHandle {
    /// Drops the old viewport and reports whether it held keyboard focus.
    pub(crate) fn clear(&self) -> bool {
        self.0
            .borrow_mut()
            .take()
            .is_some_and(|viewport| viewport.focused.get())
    }

    /// TS `pan`: whether the zoomed image took `key` (an arrow it can pan along).
    pub(crate) fn pan(&self, key: &str) -> bool {
        let viewport = self.0.borrow().clone();
        viewport.is_some_and(|viewport| (viewport.pan)(key))
    }
}

/// A mouse drag in progress: where it began and the scroll offsets then.
#[derive(Clone, Copy)]
struct Drag {
    id: u32,
    at: (f32, f32),
    scroll: (f32, f32),
}

/// The zoomable image of `src` (a URL the platform decodes), named `name`. `natural` is its size
/// when known; otherwise the image's load says it.
pub(crate) fn zoomable_image(
    src: String,
    name: String,
    natural: Option<(u32, u32)>,
    vector: bool,
    handle: ZoomHandle,
) -> impl IntoElement {
    let natural = signal(natural);
    let zoom = signal(1.0_f32);
    let offsets = Rc::new(Cell::new((0.0_f32, 0.0_f32)));
    let across = element_ref();
    let down = element_ref();
    let frame = element_ref();
    // The window's size only: the environment it is read from changes for more than that.
    let viewer_size = computed(move || {
        let window = window();
        (window.width.0, window.height.0)
    });
    let viewer = move || viewer_size.get();
    // TS: a resized viewer refits the image.
    effect(move || {
        viewer_size.with(|_| ());
        untracked(|| {
            if zoom.get() != 1.0 {
                zoom.set(1.0);
            }
        });
    });
    let fit = computed(move || natural.get().map(|size| fit_scale(viewer(), size, vector)));
    let image_size = move || {
        let (width, height) = natural.get().unwrap_or((1, 1));
        let scale = fit.get().unwrap_or(1.0) * zoom.get();
        (width as f32 * scale, height as f32 * scale)
    };
    let box_size = move || {
        let (width, height) = image_size();
        let (viewer_width, viewer_height) = viewer();
        if natural.with(Option::is_none) {
            return (max_width(viewer_width), max_height(viewer_height));
        }
        (
            width.min(max_width(viewer_width)),
            height.min(max_height(viewer_height)),
        )
    };
    let scroll_to = {
        let offsets = offsets.clone();
        move |target: (f32, f32)| {
            offsets.set(target);
            after_answer(move || {
                across.scroll_to_offset(px(target.0), false);
                down.scroll_to_offset(px(target.1), false);
            });
        }
    };
    let change = {
        let (offsets, scroll_to) = (offsets.clone(), scroll_to.clone());
        Rc::new(move |next: f32, point: Option<(f32, f32)>| {
            let Some(next) = clamp_zoom(next) else { return };
            let current = zoom.get_untracked();
            if current == next {
                return;
            }
            let (width, height) = untracked(box_size);
            let point = point.unwrap_or((width / 2.0, height / 2.0));
            let target = anchored_scroll(offsets.get(), point, current, next);
            zoom.set(next);
            scroll_to(target);
        })
    };
    // TS `pan`: 40 points along an arrow, only while zoomed, and never a horizontal arrow when
    // nothing overflows that way (it steps the gallery instead).
    let pan = Box::new({
        let (offsets, scroll_to) = (offsets.clone(), scroll_to.clone());
        move |key: &str| {
            if zoom.get_untracked() <= 1.0 {
                return false;
            }
            let (image_width, image_height) = untracked(image_size);
            let (box_width, box_height) = untracked(box_size);
            let (left, top) = offsets.get();
            let target = match key {
                "ArrowLeft" | "ArrowRight" if image_width <= box_width => return false,
                "ArrowLeft" => ((left - PAN_STEP).max(0.0), top),
                "ArrowRight" => ((left + PAN_STEP).min(image_width - box_width), top),
                "ArrowUp" => (left, (top - PAN_STEP).max(0.0)),
                "ArrowDown" => (
                    left,
                    (top + PAN_STEP).min((image_height - box_height).max(0.0)),
                ),
                _ => return false,
            };
            scroll_to(target);
            true
        }
    });
    let viewport = Rc::new(ZoomViewport {
        focused: Cell::new(false),
        pan,
    });
    *handle.0.borrow_mut() = Some(viewport.clone());
    let on_focus = viewport.clone();
    // NSH has no live region (TS `aria-live`): the zoom is announced as it changes.
    effect(move || {
        let percent = (zoom.get() * 100.0).round() as i64;
        if untracked(|| natural.with(Option::is_some)) {
            announce_for_accessibility(tr("{percent}% zoom", &[("percent", Value::Int(percent))]));
        }
    });
    let drag = Rc::new(Cell::new(None::<Drag>));
    let dragged = Rc::new(Cell::new(false));
    let label = SharedString::from(format!("{name}, {}", t("zoomable image")));
    let (on_key, on_click, on_wheel) = (change.clone(), change.clone(), change);
    let (drag_at, dragged_at, click_dragged) = (drag.clone(), dragged.clone(), dragged);
    let scroll_at = offsets.clone();
    let across_scroll = scroll()
        .horizontal()
        .element_ref(&across)
        .w(move || px(box_size().0))
        .h(move || px(box_size().1))
        .on_scroll({
            let offsets = offsets.clone();
            move |event: &ScrollEvent| offsets.set((event.offset.x.0, offsets.get().1))
        });
    view()
        .role(AccessibilityRole::Group)
        .label(label)
        .test_id("zoomable-viewport")
        .element_ref(&frame)
        .focusable(true)
        .on_focus(move || on_focus.focused.set(true))
        .on_blur(move || viewport.focused.set(false))
        .app_class(crate::theme::tw(
            "overflow-hidden rounded-lg bg-background ring-1 ring-border/70",
        ))
        .on_key_down(move |event: &KeyEvent| {
            let modifiers = event.modifiers;
            if modifiers.ctrl || modifiers.cmd || modifiers.alt {
                return;
            }
            let key = event.key.as_ref();
            // TS: a held Enter or Space does not toggle again.
            if matches!(key, "Enter" | " ") && event.repeat {
                return;
            }
            if let Some(next) = key_zoom(key, zoom.get_untracked()) {
                on_key(next, None);
            }
        })
        .on_press(move |event: &PressEvent| {
            // TS: a click focuses the viewport (`tabIndex={0}`), so its keys follow.
            frame.focus();
            // TS: a drag's trailing click and a double click's second keep the zoom.
            if click_dragged.replace(false) || event.clicks > 1 {
                return;
            }
            let next = if zoom.get_untracked() > 1.0 { 1.0 } else { 2.0 };
            on_click(next, Some((event.position.x.0, event.position.y.0)));
        })
        .on_wheel(move |event: &WheelEvent| {
            let delta = event.delta.points(px(16.0)).y.0;
            if !event.modifiers.ctrl || delta == 0.0 {
                return;
            }
            on_wheel(
                wheel_zoom(zoom.get_untracked(), delta),
                Some((event.position.x.0, event.position.y.0)),
            );
        })
        .on_touch(move |event: &TouchEvent| {
            let Some(point) = event.points.iter().find(|point| point.changed) else {
                return;
            };
            let at = (point.page.x.0, point.page.y.0);
            match event.phase {
                TouchPhase::Start => {
                    dragged_at.set(false);
                    if drag_at.get().is_none()
                        && point.pointer_type == PointerType::Mouse
                        && zoom.get_untracked() > 1.0
                    {
                        drag_at.set(Some(Drag {
                            id: point.id,
                            at,
                            scroll: scroll_at.get(),
                        }));
                    }
                }
                TouchPhase::Move => {
                    let Some(drag) = drag_at.get().filter(|drag| drag.id == point.id) else {
                        return;
                    };
                    let (dx, dy) = (at.0 - drag.at.0, at.1 - drag.at.1);
                    if dx.hypot(dy) > DRAG_SLOP {
                        dragged_at.set(true);
                    }
                    let target = ((drag.scroll.0 - dx).max(0.0), (drag.scroll.1 - dy).max(0.0));
                    scroll_at.set(target);
                    across.scroll_to_offset(px(target.0), false);
                    down.scroll_to_offset(px(target.1), false);
                }
                TouchPhase::End | TouchPhase::Cancel => {
                    if drag_at.get().is_some_and(|drag| drag.id == point.id) {
                        drag_at.set(None);
                    }
                }
            }
        })
        .child(
            across_scroll.child(
                scroll()
                    .element_ref(&down)
                    .w(move || px(image_size().0.max(box_size().0)))
                    .h(move || px(box_size().1))
                    .on_scroll({
                        let offsets = offsets.clone();
                        move |event: &ScrollEvent| offsets.set((offsets.get().0, event.offset.y.0))
                    })
                    .child(
                        image(nsh_core::element::ImageSrc::from(src))
                            .test_id("zoomable-image")
                            .role(AccessibilityRole::Image)
                            .label(SharedString::from(name))
                            .w(move || px(image_size().0))
                            .h(move || px(image_size().1))
                            .on_load(move |size: &Size<DevicePixels>| {
                                if natural.with_untracked(Option::is_none) {
                                    let (width, height) =
                                        (size.width.0.unsigned_abs(), size.height.0.unsigned_abs());
                                    if crate::screens::panel::file_formats::bounded_size(
                                        width, height,
                                    ) {
                                        natural.set(Some((width, height)));
                                    }
                                }
                            }),
                    ),
            ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_image_fits_the_viewer_and_never_grows_past_its_own_size_unless_a_vector() {
        // 1280 × 800: 1081.6 wide at most, 640 tall at most.
        assert_eq!(fit_scale((1280.0, 800.0), (100, 100), false), 1.0);
        assert_eq!(fit_scale((1280.0, 800.0), (100, 100), true), 6.4);
        assert_eq!(
            fit_scale((1280.0, 800.0), (6400, 100), false),
            1081.6 / 6400.0
        );
        assert_eq!(fit_scale((1280.0, 800.0), (100, 3200), false), 0.2);
        // A phone has no side margin; a tiny window still fits something.
        assert_eq!(max_width(400.0), 368.0);
        assert_eq!(max_height(100.0), 1.0);
        // No size: fits at its own size.
        assert_eq!(fit_scale((1280.0, 800.0), (0, 0), false), 1.0);
        // A window size that is no number still gives a usable scale.
        let odd = fit_scale((f32::NAN, f32::NAN), (10, 10), false);
        assert!(odd.is_finite() && odd > 0.0, "{odd}");
    }

    #[test]
    fn zoom_stays_between_fit_and_eight_times_whatever_asks() {
        assert_eq!(clamp_zoom(0.2), Some(1.0));
        assert_eq!(clamp_zoom(3.0), Some(3.0));
        assert_eq!(clamp_zoom(f32::INFINITY), Some(MAX_ZOOM));
        assert_eq!(clamp_zoom(f32::NEG_INFINITY), Some(1.0));
        assert_eq!(clamp_zoom(f32::NAN), None);
        // A wheel far past any pinch, either way, or no number at all.
        assert_eq!(clamp_zoom(wheel_zoom(1.0, -1e9)), Some(MAX_ZOOM));
        assert_eq!(clamp_zoom(wheel_zoom(4.0, 1e9)), Some(1.0));
        assert_eq!(clamp_zoom(wheel_zoom(2.0, f32::NAN)), None);
    }

    #[test]
    fn keys_toggle_step_and_fit_as_ts_does() {
        assert_eq!(key_zoom("Enter", 1.0), Some(2.0));
        assert_eq!(key_zoom(" ", 3.0), Some(1.0));
        assert_eq!(key_zoom("+", 2.0), Some(3.0));
        assert_eq!(key_zoom("=", 2.0), Some(3.0));
        assert_eq!(key_zoom("-", 3.0), Some(2.0));
        assert_eq!(key_zoom("0", 5.0), Some(1.0));
        assert_eq!(key_zoom("a", 5.0), None);
    }

    #[test]
    fn zooming_keeps_the_point_under_the_pointer_in_place() {
        // At 1× a point 100 into a viewport scrolled 0 is 200 into the image at 2×.
        assert_eq!(
            anchored_scroll((0.0, 0.0), (100.0, 50.0), 1.0, 2.0),
            (100.0, 50.0)
        );
        assert_eq!(
            anchored_scroll((100.0, 50.0), (100.0, 50.0), 2.0, 1.0),
            (0.0, 0.0)
        );
        // Never a negative offset.
        assert_eq!(
            anchored_scroll((0.0, 0.0), (10.0, 10.0), 4.0, 1.0),
            (0.0, 0.0)
        );
    }
}
