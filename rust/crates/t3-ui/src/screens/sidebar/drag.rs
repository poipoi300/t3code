//! The sidebar's pointer gesture over virtualized thread and shelf rows.

use std::{cell::RefCell, collections::BTreeMap, rc::Rc, time::Duration};

use nsh_core::{PointerType, TouchEvent, TouchPhase, element::desktop::current_window, prelude::*};
use t3_client::types::ThreadKey;

use super::selection::{self, Interactions};

use crate::{
    screens::composer::thread_drag::{ThreadContextDrag, thread_drag_payload},
    state::nav::Navigator,
    theme::{palette, tw},
    ui::icon::{Icon, icon},
};

struct DropNode {
    owner: u64,
    element: ElementRef,
    min_height: f32,
}

type Nodes = Rc<RefCell<BTreeMap<String, DropNode>>>;
type CanDrop = Rc<dyn Fn(&str, &str) -> bool>;
type DropHandler = Rc<dyn Fn(String, String)>;
type Targets = Vec<(String, Bounds<Points>)>;

#[derive(Clone)]
struct Source {
    key: ThreadKey,
    title: String,
    row: Option<ElementRef>,
}

#[derive(Clone)]
struct Gesture {
    source: Source,
    point: Point<Points>,
    dragging: bool,
}

#[derive(Clone, Copy)]
pub(super) struct Drag {
    nodes: Stored<Nodes>,
    sequence: Stored<u64>,
    generation: Stored<u64>,
    candidate: Stored<Option<Source>>,
    gesture: Stored<Option<Gesture>>,
    viewport: ElementRef,
    viewport_bounds: Stored<Option<Bounds<Points>>>,
    outside: Signal<bool>,
    held: Signal<bool>,
    active: Signal<bool>,
    over: Signal<Option<String>>,
    can_drop: Stored<CanDrop>,
    drop: Stored<DropHandler>,
    interactions: Interactions,
    nav: Navigator,
    context_drag: Option<ThreadContextDrag>,
}

impl Drag {
    pub fn new(
        viewport: ElementRef,
        interactions: Interactions,
        nav: Navigator,
        can_drop: impl Fn(&str, &str) -> bool + 'static,
        drop: impl Fn(String, String) + 'static,
    ) -> Self {
        Self {
            nodes: stored(Rc::default()),
            sequence: stored(0),
            generation: stored(0),
            candidate: stored(None),
            gesture: stored(None),
            viewport,
            viewport_bounds: stored(None),
            outside: signal(false),
            held: signal(false),
            active: signal(false),
            over: signal(None),
            can_drop: stored(Rc::new(can_drop) as CanDrop),
            drop: stored(Rc::new(drop) as DropHandler),
            interactions,
            nav,
            context_drag: ThreadContextDrag::here(),
        }
    }

    pub fn can_drag_context(self) -> bool {
        self.context_drag.is_some()
    }

    pub fn attach(self, key: Memo<Option<String>>, node: ElementRef, min_height: Memo<u32>) {
        let nodes = self.nodes.get();
        let sequence = self.sequence.with(|next| {
            *next += 1;
            *next
        });
        effect(move || {
            if let Some(key) = key.get() {
                nodes.borrow_mut().insert(
                    key.clone(),
                    DropNode {
                        owner: sequence,
                        element: node,
                        min_height: min_height.get() as f32,
                    },
                );
                let nodes = nodes.clone();
                cleanup(move || {
                    let mut nodes = nodes.borrow_mut();
                    if nodes.get(&key).is_some_and(|node| node.owner == sequence) {
                        nodes.remove(&key);
                    }
                });
            }
        });
    }

    pub fn active(self) -> bool {
        self.active.get() && !self.outside.get()
    }

    pub fn over(self, key: &str) -> bool {
        self.over.with(|over| over.as_deref() == Some(key))
    }

    pub fn clear(self) {
        self.generation.with(|generation| *generation += 1);
        self.candidate.replace(None);
        self.finish();
    }

    fn finish(self) -> Option<Gesture> {
        self.held.set(false);
        self.active.set(false);
        self.over.set(None);
        self.viewport_bounds.replace(None);
        if self.outside.get_untracked() {
            self.outside.set(false);
            if let Some(drag) = self.context_drag {
                drag.end();
            }
        }
        self.gesture.replace(None)
    }

    async fn measure_viewport(self) -> Option<Bounds<Points>> {
        self.viewport.measure().await.map(|viewport| Bounds {
            origin: viewport.page,
            size: viewport.frame.size,
        })
    }

    async fn measure_targets(self, viewport: Bounds<Points>) -> Targets {
        let nodes = self.nodes.get();
        let pending = nodes
            .borrow()
            .iter()
            .map(|(key, node)| (key.clone(), node.min_height, node.element.measure()))
            .collect::<Vec<_>>();
        let mut targets = vec![];
        for (key, min_height, response) in pending {
            if let Some(node) = response.await {
                let bounds = Bounds {
                    origin: node.page,
                    size: size(
                        node.frame.size.width,
                        px(node.frame.size.height.0.max(min_height)),
                    ),
                };
                if let Some(bounds) = intersect(bounds, viewport) {
                    targets.push((key, bounds));
                }
            }
        }
        targets
    }

    fn move_context(self, viewport: Bounds<Points>, source: &Source, point: Point<Points>) {
        let Some(drag) = self.context_drag else {
            return;
        };
        let outside = outside_horizontally(viewport, point);
        if outside != self.outside.get_untracked() {
            self.outside.set(outside);
            self.over.set(None);
            if !outside {
                drag.end();
            }
        }
        if outside {
            let (threads, _) = self.interactions.targets(&source.key);
            drag.move_to(point, source.title.clone(), threads.len());
        }
    }

    async fn track(self, generation: u64) {
        let can_drop = self.can_drop.get();
        let current = || self.generation.get() == generation && self.active.get_untracked();
        let Some(viewport) = self.measure_viewport().await else {
            return;
        };
        if !current() {
            return;
        }
        self.viewport_bounds.replace(Some(viewport));
        if let Some(gesture) = self.gesture.get() {
            self.move_context(viewport, &gesture.source, gesture.point);
        }
        while current() {
            if !self.outside.get_untracked() {
                let targets = self.measure_targets(viewport).await;
                if !current() {
                    return;
                }
                let Some(gesture) = self.gesture.get() else {
                    return;
                };
                if !self.outside.get_untracked() {
                    let source = selection::row_key(&gesture.source.key);
                    let hover = hit(&targets, &source, gesture.point, can_drop.as_ref());
                    if self.over.get_untracked() != hover {
                        self.over.set(hover);
                    }
                    let speed = edge_scroll(viewport, gesture.point);
                    if speed != 0.0 {
                        let pos = self.viewport.measure_scroll_position().await;
                        if let Some(pos) =
                            pos.filter(|_| current() && !self.outside.get_untracked())
                        {
                            self.viewport.scroll_to_index(
                                pos.index,
                                percentage(0.0),
                                -pos.offset + px(speed),
                                false,
                            );
                        }
                    }
                }
            }
            timer(Duration::from_millis(40)).await;
        }
    }

    pub fn cancel_on_interrupt(self) {
        let snapshot = move || {
            (
                window(),
                lifecycle(),
                self.nav.top(),
                self.context_drag.map(ThreadContextDrag::cancellation),
            )
        };
        let previous = stored(snapshot());
        effect(move || {
            let next = snapshot();
            if previous.replace(next.clone()) != next {
                self.clear();
            }
        });
        if let Some(drag) = self.context_drag {
            cleanup(move || drag.end());
        }
        current_window().on_focus_change(move |focused| {
            if !focused {
                self.clear();
            }
        });
        effect(move || {
            if self.held.get() {
                on_key_with(
                    "escape",
                    KeyOptions {
                        when: nsh_core::keymap::When::Always,
                        ..Default::default()
                    },
                    move |_| self.clear(),
                );
            }
        });
    }

    // The row or its grip supplies the source in its touch event. The list claims the same
    // event afterwards, so it keeps the gesture when scrolling recycles the row.
    pub fn listen(self, list: VirtualList) -> VirtualList {
        list.claim_touches(
            TouchClaim::on_start()
                .capture()
                .ask(move |request: &ClaimRequest| {
                    if request.event.gesture.active_touches == 1
                        && self.candidate.with(|candidate| candidate.is_some())
                    {
                        request.claim();
                    }
                }),
        )
        .keep_touches(true)
        .on_responder_grant(move |event: &ResponderEvent| {
            let source = self.candidate.replace(None);
            self.clear();
            if let Some(source) = source {
                self.held.set(true);
                self.gesture.replace(Some(Gesture {
                    source,
                    point: event.page,
                    dragging: false,
                }));
            }
        })
        .on_responder_start(move |event: &ResponderEvent| {
            if event.gesture.active_touches != 1 {
                self.clear();
            }
        })
        .on_responder_move(move |event: &ResponderEvent| {
            let movement = self.gesture.with(|slot| {
                let gesture = slot.as_mut()?;
                gesture.point = event.page;
                if gesture.dragging {
                    let viewport = self.viewport_bounds.get()?;
                    Some((false, Some(viewport), gesture.source.clone()))
                } else if drag_started(event.gesture.delta) {
                    gesture.dragging = true;
                    Some((true, None, gesture.source.clone()))
                } else {
                    None
                }
            });
            if let Some((start, viewport, source)) = movement {
                if start {
                    if let Some(row) = source.row {
                        row.cancel_press();
                    }
                    self.active.set(true);
                    let generation = self.generation.get();
                    self.interactions.tasks.spawn(self.track(generation));
                } else if let Some(viewport) = viewport {
                    self.move_context(viewport, &source, event.page);
                }
            }
        })
        .on_responder_release(move |event: &ResponderEvent| {
            let Some(gesture) = self.finish().filter(|gesture| gesture.dragging) else {
                return;
            };
            let position = event.page;
            let generation = self.generation.get();
            self.interactions.tasks.spawn(async move {
                let Some(viewport) = self.measure_viewport().await else {
                    return;
                };
                if self.generation.get() != generation {
                    return;
                }
                if outside_horizontally(viewport, position) {
                    if let Some(drag) = self.context_drag {
                        let (threads, _) = self.interactions.targets(&gesture.source.key);
                        if let Some(payload) = thread_drag_payload(&threads) {
                            drag.drop_at(position, payload);
                        }
                    }
                    return;
                }
                let source = selection::row_key(&gesture.source.key);
                let targets = self.measure_targets(viewport).await;
                if self.generation.get() == generation
                    && let Some(over) =
                        hit(&targets, &source, position, self.can_drop.get().as_ref())
                {
                    self.drop.get()(source, over);
                }
            });
        })
        .on_responder_terminate(move |_: &ResponderEvent| self.clear())
    }

    pub fn row_touch(
        self,
        event: &TouchEvent,
        row: ElementRef,
        key: impl FnOnce() -> Option<ThreadKey>,
        title: impl FnOnce() -> String,
    ) {
        if self.can_drag_context()
            && event
                .points
                .first()
                .is_some_and(|point| point.pointer_type != PointerType::Touch)
        {
            self.arm(event, Some(row), key, title);
        }
    }

    fn arm(
        self,
        event: &TouchEvent,
        row: Option<ElementRef>,
        key: impl FnOnce() -> Option<ThreadKey>,
        title: impl FnOnce() -> String,
    ) {
        if event.phase == TouchPhase::Start && event.points.len() == 1 {
            self.candidate.replace(key().map(|key| {
                let title = title();
                let title = title.trim();
                Source {
                    key,
                    title: if title.is_empty() { "Thread" } else { title }.into(),
                    row,
                }
            }));
        }
    }

    pub fn grip(self, key: Memo<Option<ThreadKey>>, title: Memo<String>) -> impl IntoElement {
        let id = format!(
            "sidebar-drag-grip-{}",
            key.get_untracked()
                .as_ref()
                .map(selection::row_key)
                .unwrap_or_default()
        );
        // Claiming the whole row would steal touch scrolling and long-press
        // menus from the virtual list. The handle is pointer-only; row menus
        // provide the equivalent pin, settle, and wake actions to other inputs.
        view()
            .test_id(&id)
            .accessible(false)
            .hit_slop(EdgeInsets::all(px(6.0)))
            .app_class(tw("flex w-6 shrink-0 cursor-grab items-center justify-center self-stretch text-sidebar-muted-foreground/60 hover:text-sidebar-foreground"))
            .on_touch(move |event: &TouchEvent| {
                self.arm(event, None, || key.get_untracked(), || title.get_untracked());
            })
            .child(icon(Icon::GripVertical, 13.0, move || palette().muted_foreground))
    }
}

fn outside_horizontally(viewport: Bounds<Points>, point: Point<Points>) -> bool {
    point.x < viewport.origin.x || point.x > viewport.origin.x + viewport.size.width
}

fn drag_started(delta: Point<Points>) -> bool {
    delta.x.0 * delta.x.0 + delta.y.0 * delta.y.0 >= 36.0
}

fn intersect(item: Bounds<Points>, viewport: Bounds<Points>) -> Option<Bounds<Points>> {
    let x = item.origin.x.0.max(viewport.origin.x.0);
    let y = item.origin.y.0.max(viewport.origin.y.0);
    let right =
        (item.origin.x.0 + item.size.width.0).min(viewport.origin.x.0 + viewport.size.width.0);
    let bottom =
        (item.origin.y.0 + item.size.height.0).min(viewport.origin.y.0 + viewport.size.height.0);
    (right > x && bottom > y).then(|| Bounds {
        origin: point(px(x), px(y)),
        size: size(px(right - x), px(bottom - y)),
    })
}

fn contains(bounds: Bounds<Points>, point: Point<Points>) -> bool {
    point.x >= bounds.origin.x
        && point.x < bounds.origin.x + bounds.size.width
        && point.y >= bounds.origin.y
        && point.y < bounds.origin.y + bounds.size.height
}

fn edge_scroll(bounds: Bounds<Points>, point: Point<Points>) -> f32 {
    if !contains(bounds, point) {
        return 0.0;
    }
    let from_top = point.y.0 - bounds.origin.y.0;
    let from_bottom = bounds.size.height.0 - from_top;
    if from_top < 28.0 {
        16.0
    } else if from_bottom < 28.0 {
        -16.0
    } else {
        0.0
    }
}

fn hit(
    targets: &Targets,
    source: &str,
    point: Point<Points>,
    can_drop: &dyn Fn(&str, &str) -> bool,
) -> Option<String> {
    targets
        .iter()
        .filter(|(key, bounds)| key != source && contains(*bounds, point) && can_drop(source, key))
        .min_by(|(_, a), (_, b)| a.size.height.0.total_cmp(&b.size.height.0))
        .map(|(key, _)| key.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_requires_six_points_of_euclidean_motion() {
        assert!(!drag_started(point(px(4.0), px(4.0))));
        assert!(drag_started(point(px(-4.3), px(4.3))));
        assert!(drag_started(point(px(6.0), px(0.0))));
    }
}
