//! Vectors from `previewMiniPlayerLayout.test.ts` and `previewMiniPlayerStore.test.ts`.
use super::*;
use serde_json::json;

const CONTAINER: Size = Size {
    width: 1_000.0,
    height: 700.0,
};
const SOURCE: Size = Size {
    width: 1_600.0,
    height: 1_000.0,
};
const PHONE: Size = Size {
    width: 390.0,
    height: 844.0,
};

fn composer(height: f64) -> Obstacles {
    Obstacles {
        composer: Some((
            Span {
                left: 100.0,
                right: 900.0,
            },
            height,
        )),
        details_card: None,
    }
}

fn frame(x: f64, y: f64, width: f64, height: f64) -> Frame {
    Frame {
        x,
        y,
        width,
        height,
    }
}

#[test]
fn a_stored_width_shrinks_to_the_space_above_the_composer_without_being_lost() {
    let resolved = resolve_frame(
        Some(800.0),
        Some(Position { x: 100.0, y: 80.0 }),
        SOURCE,
        CONTAINER,
        &composer(300.0),
    );
    assert_eq!(resolved, frame(100.0, EDGE_GAP, 602.0, 376.0));
}

#[test]
fn a_new_player_sits_in_the_top_right_corner_at_the_default_size() {
    let resolved = resolve_frame(None, None, SOURCE, CONTAINER, &Obstacles::default());
    assert_eq!(
        resolved,
        frame(1_000.0 - EDGE_GAP - 320.0, EDGE_GAP, 320.0, 200.0)
    );
}

#[test]
fn a_tall_frame_parked_beside_the_composer_stays_put_across_layout_passes() {
    let beside = Obstacles {
        composer: Some((
            Span {
                left: 300.0,
                right: 900.0,
            },
            300.0,
        )),
        details_card: None,
    };
    let resized = resize(
        frame(12.0, 100.0, 240.0, 519.0),
        Direction::East,
        Position { x: 10.0, y: 0.0 },
        PHONE,
        CONTAINER,
        &beside,
    );
    assert_eq!(resized, frame(12.0, 100.0, 250.0, 541.0));
    assert_eq!(
        resolve_frame(
            Some(resized.width),
            Some(Position {
                x: resized.x,
                y: resized.y
            }),
            PHONE,
            CONTAINER,
            &beside
        ),
        resized
    );
}

#[test]
fn corner_resizes_follow_the_aspect_ratio_diagonal_without_jumping() {
    let start = frame(300.0, 200.0, 320.0, 200.0);
    let none = Obstacles::default();
    assert_eq!(
        resize(
            start,
            Direction::SouthEast,
            Position { x: 20.0, y: 100.0 },
            SOURCE,
            CONTAINER,
            &none
        ),
        frame(300.0, 200.0, 379.0, 237.0)
    );
    let widths: Vec<f64> = [-99.0, -100.0, -101.0]
        .into_iter()
        .map(|y| {
            resize(
                start,
                Direction::SouthEast,
                Position { x: 160.0, y },
                SOURCE,
                CONTAINER,
                &none,
            )
            .width
        })
        .collect();
    assert!((widths[0] - widths[2]).abs() <= 2.0, "{widths:?}");
}

#[test]
fn edge_resizes_stop_at_the_container_or_shift_the_free_axis() {
    let none = Obstacles::default();
    assert_eq!(
        resize(
            frame(600.0, 12.0, 320.0, 200.0),
            Direction::East,
            Position { x: 500.0, y: 0.0 },
            SOURCE,
            CONTAINER,
            &none
        ),
        frame(600.0, 12.0, 388.0, 243.0)
    );
    assert_eq!(
        resize(
            frame(12.0, 400.0, 320.0, 200.0),
            Direction::East,
            Position { x: 300.0, y: 0.0 },
            SOURCE,
            CONTAINER,
            &none
        ),
        frame(12.0, 300.0, 620.0, 388.0)
    );
}

#[test]
fn a_drag_into_the_composer_lands_above_it() {
    let player = Size {
        width: 320.0,
        height: 200.0,
    };
    let clamped = clamp_position(
        Position { x: 300.0, y: 600.0 },
        CONTAINER,
        player,
        &composer(150.0),
    );
    assert_eq!(
        clamped,
        Position {
            x: 300.0,
            y: 700.0 - 150.0 - EDGE_GAP - 200.0
        }
    );
    assert!(clamped.y + player.height <= 700.0 - 150.0);
}

#[test]
fn the_store_keeps_place_and_size_across_tabs_and_ignores_stale_gestures() {
    let mut store = MiniPlayers::<&str>::default();
    assert!(store.open(&"thread", "one"));
    assert!(
        !store.open(&"thread", "one"),
        "the same tab is not reopened"
    );
    assert!(store.move_to(&"thread", "one", Position { x: 40.0, y: 50.0 }));
    assert!(store.resize(&"thread", "one", 400.0, None));
    assert!(
        !store.move_to(&"thread", "two", Position { x: 1.0, y: 1.0 }),
        "stale source"
    );
    assert!(store.open(&"thread", "two"));
    let player = store.get(&"thread").expect("open");
    assert_eq!(player.tab_id, "two");
    assert_eq!(player.position, Some(Position { x: 40.0, y: 50.0 }));
    assert_eq!(player.width, Some(400.0));
    assert_eq!(player.last_interaction, Interaction::Resize);
    assert!(
        store.follow_sessions(&"thread", |tab| tab == "one"),
        "its session ended"
    );
    assert!(store.get(&"thread").is_none());
}

fn session(tab: &str, reveal: bool, request: Option<(&str, bool)>) -> PreviewSessionSnapshot {
    serde_json::from_value(json!({
        "threadId":"thread","tabId":tab,"navStatus":{"_tag":"Idle"},
        "canGoBack":false,"canGoForward":false,"runtime":"server",
        "reveal":reveal,
        "revealRequest":request.map(|(id, force)| json!({"id":id,"force":force})),
        "updatedAt":"2026-12-03T00:00:00Z"
    }))
    .expect("snapshot")
}

fn sessions(list: &[PreviewSessionSnapshot]) -> BTreeMap<String, PreviewSessionSnapshot> {
    list.iter()
        .map(|session| (session.tab_id.0.clone(), session.clone()))
        .collect()
}

#[test]
fn only_tabs_revealed_after_the_first_list_float() {
    let first = sessions(&[session("old", true, None)]);
    assert!(
        freshly_revealed(None, &first, |_| false).is_empty(),
        "the first list is a baseline"
    );
    let next = sessions(&[
        session("old", true, None),
        session("new", true, None),
        session("hidden", false, None),
    ]);
    let fresh: Vec<_> = freshly_revealed(Some(&first), &next, |_| false)
        .into_iter()
        .map(|session| session.tab_id.0.clone())
        .collect();
    assert_eq!(fresh, vec!["new".to_owned()]);
    let again = sessions(&[session("old", true, Some(("r1", false)))]);
    assert_eq!(
        freshly_revealed(Some(&first), &again, |_| false).len(),
        1,
        "a new request"
    );
    assert!(freshly_revealed(Some(&again), &again, |_| false).is_empty());
    assert!(
        freshly_revealed(Some(&first), &next, |tab| tab == "new").is_empty(),
        "suppressed"
    );
}

#[test]
fn the_floating_preference_decides_unless_the_agent_forces_the_reveal() {
    let plain = session("tab", true, None);
    let forced = session("tab", true, Some(("r", true)));
    assert_eq!(
        reveal_action(&plain, true, false),
        Some(Reveal::Float("tab".into()))
    );
    assert_eq!(reveal_action(&plain, false, false), None);
    assert_eq!(
        reveal_action(&forced, false, false),
        Some(Reveal::Float("tab".into()))
    );
    assert_eq!(
        reveal_action(&forced, false, true),
        Some(Reveal::Panel("tab".into()))
    );
    assert_eq!(reveal_action(&plain, true, true), None);
}
