//! The floating browser preview over a thread's chat (`ThreadPreviewMiniPlayer`).
//!
//! Ports `previewMiniPlayerStore.ts`, `previewMiniPlayerLayout.ts` and the reveal rules of
//! `agentOpenedPreviews.ts` for browser sources. Device sources belong to the device panel.
use std::collections::BTreeMap;

use t3_contracts::preview::{PreviewRuntime, PreviewSessionSnapshot};

pub const EDGE_GAP: f64 = 12.0;
pub const CORNER_RADIUS: f64 = 12.0;
const DEFAULT_BOX: Size = Size {
    width: 320.0,
    height: 320.0,
};
const MIN_SIZE: Size = Size {
    width: 240.0,
    height: 150.0,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Position {
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Size {
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Frame {
    fn at(position: Position, size: Size) -> Self {
        Self {
            x: position.x,
            y: position.y,
            width: size.width,
            height: size.height,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Span {
    pub left: f64,
    pub right: f64,
}

/// The composer at the bottom and the thread details card at the top right.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Obstacles {
    pub composer: Option<(Span, f64)>,
    /// The card's span and its bottom edge.
    pub details_card: Option<(Span, f64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    North,
    South,
    East,
    West,
    NorthEast,
    NorthWest,
    SouthEast,
    SouthWest,
}

impl Direction {
    fn east(self) -> bool {
        matches!(self, Self::East | Self::NorthEast | Self::SouthEast)
    }
    fn west(self) -> bool {
        matches!(self, Self::West | Self::NorthWest | Self::SouthWest)
    }
    fn north(self) -> bool {
        matches!(self, Self::North | Self::NorthEast | Self::NorthWest)
    }
    fn south(self) -> bool {
        matches!(self, Self::South | Self::SouthEast | Self::SouthWest)
    }
}

fn span_of(x: f64, width: f64) -> Span {
    Span {
        left: x,
        right: x + width,
    }
}

fn overlap(a: Span, b: Span) -> bool {
    a.left < b.right && a.right > b.left
}

fn floor_for(span: Span, container: Size, obstacles: &Obstacles) -> f64 {
    match obstacles.composer {
        Some((composer, height)) if overlap(span, composer) => container.height - height.max(0.0),
        _ => container.height,
    }
}

fn ceiling_for(span: Span, obstacles: &Obstacles) -> f64 {
    match obstacles.details_card {
        Some((card, bottom)) if overlap(span, card) => bottom.max(0.0),
        _ => 0.0,
    }
}

fn available_area(container: Size, obstacles: &Obstacles, span: Option<Span>) -> Size {
    let height = match span {
        Some(span) => floor_for(span, container, obstacles) - ceiling_for(span, obstacles),
        None => {
            container.height
                - obstacles
                    .composer
                    .map_or(0.0, |(_, height)| height.max(0.0))
        }
    };
    Size {
        width: container.width - EDGE_GAP * 2.0,
        height: height - EDGE_GAP * 2.0,
    }
}

fn minimum_width(source: Size) -> f64 {
    MIN_SIZE
        .width
        .max(MIN_SIZE.height * source.width / source.height)
}

fn fit_width(desired: f64, source: Size, max: Size, minimum: f64) -> Size {
    let aspect = source.width / source.height;
    let width = desired
        .max(minimum)
        .min(max.width.max(1.0))
        .min((max.height * aspect).max(1.0));
    Size {
        width: width.round(),
        height: (width / aspect).round(),
    }
}

fn default_width(source: Size) -> f64 {
    DEFAULT_BOX
        .width
        .min(DEFAULT_BOX.height * source.width / source.height)
}

fn clamp_to_container(
    position: Position,
    container: Size,
    player: Size,
    minimum_x: f64,
) -> Position {
    Position {
        x: position
            .x
            .max(minimum_x)
            .max(EDGE_GAP)
            .min(EDGE_GAP.max(container.width - player.width - EDGE_GAP)),
        y: position
            .y
            .max(EDGE_GAP)
            .min(EDGE_GAP.max(container.height - player.height - EDGE_GAP)),
    }
}

fn overlaps_obstacle(
    position: Position,
    player: Size,
    container: Size,
    obstacles: &Obstacles,
) -> bool {
    let span = span_of(position.x, player.width);
    position.y + player.height > floor_for(span, container, obstacles)
        || position.y < ceiling_for(span, obstacles)
}

/// `clampPreviewMiniPlayerPosition`: inside the container and clear of the composer and the
/// details card, moving beside them when that is closer than moving above or below.
pub fn clamp_position(
    position: Position,
    container: Size,
    player: Size,
    obstacles: &Obstacles,
) -> Position {
    let inside = clamp_to_container(position, container, player, EDGE_GAP);
    if !overlaps_obstacle(inside, player, container, obstacles) {
        return inside;
    }
    let fit_rows = |x: f64| {
        let span = span_of(x, player.width);
        Position {
            x,
            y: (container.height - EDGE_GAP - player.height).min(
                inside
                    .y
                    .min(floor_for(span, container, obstacles) - EDGE_GAP - player.height)
                    .max(ceiling_for(span, obstacles) + EDGE_GAP)
                    .max(EDGE_GAP),
            ),
        }
    };
    let fallback = fit_rows(inside.x);
    let span = span_of(inside.x, player.width);
    let beside = [obstacles.composer, obstacles.details_card]
        .into_iter()
        .flatten()
        .map(|(obstacle, _)| obstacle)
        .filter(|obstacle| overlap(span, *obstacle))
        .flat_map(|obstacle| {
            [
                obstacle.left - EDGE_GAP - player.width,
                obstacle.right + EDGE_GAP,
            ]
        });
    let mut best = fallback;
    let mut best_distance = if overlaps_obstacle(fallback, player, container, obstacles) {
        f64::INFINITY
    } else {
        (fallback.y - inside.y).abs()
    };
    for x in beside {
        let candidate = fit_rows(x);
        if clamp_to_container(candidate, container, player, EDGE_GAP).x != x
            || overlaps_obstacle(candidate, player, container, obstacles)
        {
            continue;
        }
        let distance = (x - inside.x).abs() + (candidate.y - inside.y).abs();
        if distance < best_distance {
            best = candidate;
            best_distance = distance;
        }
    }
    best
}

/// `resolvePreviewMiniPlayerFrame`: clamped for this layout without changing what is stored, so
/// a narrow window keeps the width the user chose.
pub fn resolve_frame(
    width: Option<f64>,
    position: Option<Position>,
    source: Size,
    container: Size,
    obstacles: &Obstacles,
) -> Frame {
    let stored = position.zip(width);
    let area = match stored {
        Some((position, width)) => available_area(
            container,
            &Obstacles {
                composer: obstacles.composer,
                details_card: None,
            },
            Some(span_of(position.x, width)),
        ),
        None => available_area(container, obstacles, None),
    };
    let size = fit_width(
        width.unwrap_or_else(|| default_width(source)),
        source,
        area,
        width.unwrap_or_else(|| minimum_width(source)),
    );
    let anchored = position.unwrap_or(match obstacles.details_card {
        Some((card, bottom)) => Position {
            x: card.right - size.width,
            y: bottom + EDGE_GAP,
        },
        None => Position {
            x: container.width - EDGE_GAP - size.width,
            y: EDGE_GAP,
        },
    });
    Frame::at(clamp_position(anchored, container, size, obstacles), size)
}

/// `resizePreviewMiniPlayer`: corner drags follow the aspect-ratio diagonal.
pub fn resize(
    start: Frame,
    direction: Direction,
    delta: Position,
    source: Size,
    container: Size,
    obstacles: &Obstacles,
) -> Frame {
    let (east, west, north, south) = (
        direction.east(),
        direction.west(),
        direction.north(),
        direction.south(),
    );
    let right = start.x + start.width;
    let bottom = start.y + start.height;
    let span = span_of(start.x, start.width);
    let floor = floor_for(span, container, obstacles);
    let ceiling = ceiling_for(span, obstacles);
    let max = Size {
        width: if west {
            right - EDGE_GAP
        } else if east {
            container.width - EDGE_GAP - start.x
        } else {
            container.width - EDGE_GAP * 2.0
        },
        height: if north {
            bottom - ceiling - EDGE_GAP
        } else if south {
            floor - EDGE_GAP - start.y
        } else {
            floor - ceiling - EDGE_GAP * 2.0
        },
    };
    let desired_width = start.width
        + if east {
            delta.x
        } else if west {
            -delta.x
        } else {
            0.0
        };
    let desired_height = start.height
        + if south {
            delta.y
        } else if north {
            -delta.y
        } else {
            0.0
        };
    let aspect = source.width / source.height;
    let horizontal = east || west;
    let vertical = north || south;
    let desired = if horizontal && vertical {
        (desired_width + desired_height / aspect) / (1.0 + 1.0 / aspect.powi(2))
    } else if horizontal {
        desired_width
    } else {
        desired_height * aspect
    };
    let size = fit_width(desired, source, max, start.width.min(minimum_width(source)));
    let position = clamp_position(
        Position {
            x: if west { right - size.width } else { start.x },
            y: if north { bottom - size.height } else { start.y },
        },
        container,
        size,
        obstacles,
    );
    Frame::at(position, size)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interaction {
    Drag,
    Resize,
}

/// One thread's floating browser.
#[derive(Clone, Debug, PartialEq)]
pub struct MiniPlayer {
    /// The preview tab it shows.
    pub tab_id: String,
    pub position: Option<Position>,
    pub width: Option<f64>,
    pub last_interaction: Interaction,
}

/// `usePreviewMiniPlayerStore`, keyed by thread. A gesture names the tab it started on, so a drag
/// that outlives its source cannot move the next one.
#[derive(Clone, Debug, PartialEq)]
pub struct MiniPlayers<K: Ord> {
    by_thread: BTreeMap<K, MiniPlayer>,
}

impl<K: Ord> Default for MiniPlayers<K> {
    fn default() -> Self {
        Self {
            by_thread: BTreeMap::new(),
        }
    }
}

impl<K: Ord + Clone> MiniPlayers<K> {
    pub fn get(&self, thread: &K) -> Option<&MiniPlayer> {
        self.by_thread.get(thread)
    }

    /// Opening another tab keeps the place and size the floating browser had.
    pub fn open(&mut self, thread: &K, tab_id: &str) -> bool {
        let current = self.by_thread.get(thread);
        if current.is_some_and(|current| current.tab_id == tab_id) {
            return false;
        }
        let next = MiniPlayer {
            tab_id: tab_id.to_owned(),
            position: current.and_then(|current| current.position),
            width: current.and_then(|current| current.width),
            last_interaction: current.map_or(Interaction::Drag, |current| current.last_interaction),
        };
        self.by_thread.insert(thread.clone(), next);
        true
    }

    pub fn close(&mut self, thread: &K) -> bool {
        self.by_thread.remove(thread).is_some()
    }

    pub fn move_to(&mut self, thread: &K, tab_id: &str, position: Position) -> bool {
        let Some(current) = self.by_thread.get_mut(thread) else {
            return false;
        };
        if current.tab_id != tab_id
            || (current.position == Some(position) && current.last_interaction == Interaction::Drag)
        {
            return false;
        }
        current.position = Some(position);
        current.last_interaction = Interaction::Drag;
        true
    }

    pub fn resize(
        &mut self,
        thread: &K,
        tab_id: &str,
        width: f64,
        position: Option<Position>,
    ) -> bool {
        let Some(current) = self.by_thread.get_mut(thread) else {
            return false;
        };
        if current.tab_id != tab_id
            || (current.width == Some(width)
                && current.last_interaction == Interaction::Resize
                && position.is_none_or(|position| current.position == Some(position)))
        {
            return false;
        }
        current.width = Some(width);
        if position.is_some() {
            current.position = position;
        }
        current.last_interaction = Interaction::Resize;
        true
    }

    /// `followPreviewSessions`: a floating browser whose session ended closes.
    pub fn follow_sessions(&mut self, thread: &K, live: impl Fn(&str) -> bool) -> bool {
        match self.by_thread.get(thread) {
            Some(current) if !live(&current.tab_id) => self.close(thread),
            _ => false,
        }
    }
}

/// What a freshly revealed server tab does (`revealServerTabs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reveal {
    /// Float it over the chat.
    Float(String),
    /// Bring its existing panel tab forward.
    Panel(String),
}

/// `freshlyRevealedServerTabs`: server tabs that are new, or carry a new reveal request, since
/// `previous`. The first list is the baseline, so a reload never reopens dismissed previews.
pub fn freshly_revealed<'a>(
    previous: Option<&'a BTreeMap<String, PreviewSessionSnapshot>>,
    next: &'a BTreeMap<String, PreviewSessionSnapshot>,
    suppressed: impl Fn(&str) -> bool,
) -> Vec<&'a PreviewSessionSnapshot> {
    let Some(previous) = previous else {
        return Vec::new();
    };
    next.values()
        .filter(|session| {
            session.runtime == Some(Some(PreviewRuntime::Server))
                && session.reveal == Some(Some(true))
                && !suppressed(&session.tab_id.0)
        })
        .filter(|session| {
            let before = previous.get(&session.tab_id.0);
            match session.reveal_request.clone().flatten() {
                Some(request) => {
                    before
                        .and_then(|before| before.reveal_request.clone().flatten())
                        .map(|before| before.id)
                        != Some(request.id)
                }
                None => before.is_none(),
            }
        })
        .collect()
}

/// `revealServerTabs` for one session: the floating preference decides unless the agent forced
/// the reveal; a tab that already has a panel tab is only brought forward when forced.
pub fn reveal_action(
    session: &PreviewSessionSnapshot,
    auto_show_floating_preview: bool,
    has_panel_tab: bool,
) -> Option<Reveal> {
    let force = session
        .reveal_request
        .clone()
        .flatten()
        .is_some_and(|request| request.force);
    if !auto_show_floating_preview && !force {
        return None;
    }
    let tab = session.tab_id.0.clone();
    match (has_panel_tab, force) {
        (true, true) => Some(Reveal::Panel(tab)),
        (true, false) => None,
        (false, _) => Some(Reveal::Float(tab)),
    }
}

#[cfg(test)]
mod tests;
