//! SB-SNOOZE: headless tests of Snooze menu and presets. Start the app with `crate::support`.

use crate::support::{DESKTOP, PHONE};

#[test]
fn live_sidebar_uses_a_configured_snooze_preset_desktop() {
    uses_a_configured_snooze_preset(DESKTOP);
}

#[test]
fn live_sidebar_uses_a_configured_snooze_preset_phone() {
    uses_a_configured_snooze_preset(PHONE);
}

fn uses_a_configured_snooze_preset(window: (f32, f32)) {
    use super::sb_actions_1::{assert_commands, open_row_menu, start_live_sidebar};

    let mut app = start_live_sidebar(window);
    if window == DESKTOP {
        let row = "role:button[Alpha thread, Project]";
        app.hover(row).expect("show the row's snooze control");
        app.press(&format!("{row} >> role:button[Snooze thread]"))
            .expect("open inline snooze presets");
    } else {
        open_row_menu(&mut app, window, "Alpha thread");
        app.press("role:menuitem[Snooze]")
            .expect("open snooze submenu");
    }
    app.press("role:menuitem[In 17 minutes]")
        .expect("choose snooze preset");
    assert_commands(&mut app, "thread.snooze:alpha");
    super::sb_actions_1::wait_for_undo_summary(&mut app, "Snoozed,");
}

#[test]
fn live_sidebar_custom_snooze_desktop() {
    custom_snooze(DESKTOP);
}

#[test]
fn live_sidebar_custom_snooze_phone() {
    custom_snooze(PHONE);
}

fn custom_snooze(window: (f32, f32)) {
    use super::sb_actions_1::{assert_commands, open_row_menu, start_live_sidebar};

    let mut app = start_live_sidebar(window);
    open_row_menu(&mut app, window, "Alpha thread");
    app.press("role:menuitem[Snooze]")
        .expect("open snooze submenu");
    app.press("role:menuitem[Custom…]")
        .expect("open custom snooze");
    app.wait_for("Custom snooze").expect("dialog is mounted");
    app.press("role:button[Duration]")
        .expect("choose a duration");
    app.clear("label:Snooze for").expect("replace duration");
    app.type_text("label:Snooze for", "0")
        .expect("enter invalid duration");
    app.press("role:button[Snooze]").expect("try to snooze");
    app.wait_for("role:alert[Enter a positive duration.]")
        .expect("invalid duration is rejected");
    app.clear("label:Snooze for")
        .expect("replace invalid duration");
    app.type_text("label:Snooze for", "2.5")
        .expect("enter duration");
    app.press("role:button[Snooze]")
        .expect("snooze for the custom duration");
    assert_commands(&mut app, "thread.snooze:alpha");
}

#[test]
fn live_sidebar_custom_snooze_can_choose_a_calendar_day() {
    use super::sb_actions_1::{assert_commands, open_row_menu, start_live_sidebar};

    let mut app = start_live_sidebar(DESKTOP);
    open_row_menu(&mut app, DESKTOP, "Alpha thread");
    app.press("role:menuitem[Snooze]")
        .expect("open snooze submenu");
    app.press("role:menuitem[Custom…]")
        .expect("open custom snooze");
    app.press("role:button[Choose snooze date]")
        .expect("open calendar");
    app.press("role:button[Go to the Next Month]")
        .expect("advance one month");
    app.press("id:calendar >> text:15")
        .expect("choose the 15th of the next month");
    app.wait_for_gone("id:calendar", std::time::Duration::from_secs(5))
        .expect("calendar closes on selection");
    app.press("role:button[Snooze]")
        .expect("use future calendar date and time");
    assert_commands(&mut app, "thread.snooze:alpha");
}

#[test]
fn live_sidebar_snooze_calendar_matches_javascript_at_offset_transitions() {
    use nsh_core::prelude::*;
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::Headless;
    use t3_client::time::{epoch_ms, iso_from_epoch_ms};
    use t3_contracts::settings::TimestampFormat;
    use t3_ui::screens::settings::snooze::with_snooze_calendar;

    #[component]
    fn WakeTomorrow() -> impl IntoElement {
        let epoch = match locale_settings().time_zone.as_str() {
            "America/Los_Angeles" => "2027-03-13T20:00:00Z",
            "Pacific/Auckland" => "2027-04-03T00:00:00Z",
            zone => panic!("unexpected test zone {zone}"),
        };
        let now = epoch_ms(epoch).expect("fixture epoch");
        let wake = with_snooze_calendar(now, &TimestampFormat::Locale, |calendar| {
            (calendar.local_wake)(1, 2, 30).expect("resolve tomorrow at 02:30")
        });
        text(iso_from_epoch_ms(wake as u64))
    }

    for (zone, wake) in [
        ("America/Los_Angeles", "2027-03-14T10:30:00.000Z"),
        ("Pacific/Auckland", "2027-04-03T13:30:00.000Z"),
    ] {
        let mut config = EngineConfig {
            viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
            ..EngineConfig::new(Root::of::<WakeTomorrow>())
        };
        config.pinned.time_zone = nsh_core::platform::TimeZone::parse(zone);
        let mut app = Headless::start(config).expect("calendar fixture starts");
        app.wait_for(wake).expect("JavaScript-compatible wall time");
    }
}

#[test]
fn live_sidebar_snoozed_row_displays_a_wake_countdown_and_can_wake_now() {
    use super::sb_actions_1::{assert_commands, open_row_menu, start_live_sidebar};

    let mut app = start_live_sidebar(DESKTOP);
    open_row_menu(&mut app, DESKTOP, "Alpha thread");
    app.press("role:menuitem[Snooze]")
        .expect("open snooze submenu");
    app.press("role:menuitem[In 17 minutes]")
        .expect("choose snooze preset");
    assert_commands(&mut app, "thread.snooze:alpha");
    app.press_key("shift+f8")
        .expect("publish the server's snoozed shell");
    app.press("role:button[Snoozed]")
        .expect("expand snoozed shelf");
    app.wait_for("17m")
        .expect("wake countdown on the snoozed row");
    app.press("role:button[Wake thread now]")
        .expect("wake from the row");
    assert_commands(&mut app, "thread.snooze:alpha thread.unsnooze:alpha");
}

fn open_custom_snooze(bulk: bool) -> nsh_testing::Headless {
    use super::sb_actions_1::{open_row_menu, start_live_sidebar};
    let mut app = start_live_sidebar(DESKTOP);
    if bulk {
        super::sb_select::select_two(&mut app);
        app.press("role:button[Selected thread actions]")
            .expect("open batch actions");
    } else {
        open_row_menu(&mut app, DESKTOP, "Alpha thread");
    }
    app.press(if bulk {
        "role:menuitem[Snooze (2)]"
    } else {
        "role:menuitem[Snooze]"
    })
    .expect("open snooze submenu");
    app.press("role:menuitem[Custom…]")
        .expect("choose custom snooze");
    app.wait_for("Custom snooze").expect("dialog open");
    app
}

#[test]
fn live_sidebar_custom_snooze_refuses_a_reconnected_session() {
    for bulk in [false, true] {
        let mut app = open_custom_snooze(bulk);
        app.press_key("ctrl+f8")
            .expect("replace the environment session");
        app.wait_for("Replacement session ready")
            .expect("replacement shell and grants");
        submit_custom_snooze(&mut app);
    }
}

#[test]
fn live_sidebar_custom_snooze_refuses_a_removed_batch_target() {
    let mut app = open_custom_snooze(true);
    app.press_key("f8")
        .expect("remove Beta while the dialog is open");
    app.wait_for("Selection 1").expect("Beta is gone");
    submit_custom_snooze(&mut app);
}

fn submit_custom_snooze(app: &mut nsh_testing::Headless) {
    app.press("role:button[Duration]")
        .expect("choose a valid duration");
    app.press("role:button[Snooze]")
        .expect("submit custom snooze");
    app.wait_for_gone("Custom snooze", std::time::Duration::from_secs(5))
        .expect("dialog closed");
    super::sb_actions_1::assert_commands(app, "");
    assert!(!app.shows("Failed to snooze thread"));
}

#[test]
fn live_sidebar_escape_closes_custom_snooze_and_preserves_selection() {
    let mut app = open_custom_snooze(true);
    app.press_key("escape").expect("dismiss custom snooze");
    app.wait_for_gone("Custom snooze", std::time::Duration::from_secs(5))
        .expect("Escape closed the dialog");
    assert!(app.shows("Selection 2"));
    super::sb_actions_1::assert_commands(&mut app, "");
}

#[test]
fn live_sidebar_custom_snooze_exposes_schedule_type_and_pressed_state() {
    use nsh_core::Checked;

    let mut app = open_custom_snooze(false);
    let date = "role:group[Schedule type] >> role:button[Date and time]";
    let duration = "role:group[Schedule type] >> role:button[Duration]";
    app.wait_for(date).expect("named schedule group");
    assert_eq!(
        app.screen().accessibility_state(date).unwrap().pressed,
        Some(Checked::True)
    );
    assert_eq!(
        app.screen().accessibility_state(duration).unwrap().pressed,
        Some(Checked::False)
    );
    app.press(duration).expect("change schedule type");
    assert_eq!(
        app.screen().accessibility_state(date).unwrap().pressed,
        Some(Checked::False)
    );
    assert_eq!(
        app.screen().accessibility_state(duration).unwrap().pressed,
        Some(Checked::True)
    );
}

#[test]
fn editable_focus_snooze_time() {
    use super::sb_actions_1::{open_row_menu, start_editable_focus_sidebar};

    let mut app = start_editable_focus_sidebar();
    open_row_menu(&mut app, DESKTOP, "Alpha thread");
    app.press("role:menuitem[Snooze]")
        .expect("open snooze menu");
    app.press("role:menuitem[Custom…]")
        .expect("open custom snooze");
    let selector = "label:Time";
    app.type_text(selector, "").expect("focus time field");
    app.press_key("1").expect("type the first hour digit");
    app.press_key("2").expect("type the second hour digit");
    let value = app.screen().input_text(selector).expect("time field value");
    assert_eq!(
        value.and_then(|s| s.split_once(':')).map(|(hour, _)| hour),
        Some("12")
    );
}

#[test]
fn woke_badge_and_snooze_control_are_side_by_side_on_hover() {
    let _fixture = super::sh_keys::NSH_FIXTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut app = super::sb_actions_1::start_woke_sidebar();
    app.wait_for("text:Woke").expect("expired snooze badge");
    let row = "role:button[Beta thread, Woke, Project]";
    app.hover(row).expect("reveal inline Snooze");
    let button = app
        .screen()
        .press_target(&format!("{row} >> role:button[Snooze thread]"))
        .expect("inline Snooze selector")
        .expect("inline Snooze");
    let nodes = app.screen().layout_nodes();
    let snooze = nodes
        .iter()
        .find(|node| node.id == button)
        .expect("laid-out Snooze");
    let woke = nodes
        .iter()
        .find(|node| {
            node.text
                .as_ref()
                .is_some_and(|text| text.text.text == "Woke")
        })
        .expect("laid-out badge");
    assert!(
        woke.bounds.origin.x.0 + woke.bounds.size.width.0 <= snooze.bounds.origin.x.0,
        "the badge must end before the Snooze control begins"
    );
}

#[test]
fn a_mouse_focused_row_does_not_keep_its_snooze_control_revealed() {
    let _fixture = super::sh_keys::NSH_FIXTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut app = super::sb_actions_1::start_live_sidebar(DESKTOP);
    let row = "role:button[Alpha thread, Project]";
    let snooze = format!("{row} >> role:button[Snooze thread]");
    app.press(row).expect("focus and open the row with a mouse");
    app.hover("role:button[Beta thread, Project]")
        .expect("move the pointer away");
    let _ = app.press(&snooze);
    assert_eq!(
        app.screen().matches("role:menuitem[In 17 minutes]"),
        Ok(false)
    );
    app.hover(row).expect("reveal the control");
    app.press(&snooze).expect("press the revealed control");
    app.wait_for("role:menuitem[In 17 minutes]")
        .expect("snooze menu opens on hover");
}

#[test]
fn the_inline_snooze_control_stays_visible_when_tabbed_to() {
    let _fixture = super::sh_keys::NSH_FIXTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut app = super::sb_actions_1::start_live_sidebar(DESKTOP);
    let row = "role:button[Alpha thread, Project]";
    app.press(row).expect("focus the row");
    app.hover("role:button[Beta thread, Project]")
        .expect("take hover off the control");
    let snooze = app
        .screen()
        .id(&format!("{row} >> role:button[Snooze thread]"))
        .expect("inline Snooze");
    let opacity = std::sync::Arc::new(std::sync::Mutex::new(None));
    let observed = opacity.clone();
    app.observe(move |_, batch| {
        for item in &batch.items {
            if let nsh_core::MountItem::ViewStyle { id, style } = item
                && *id == snooze
            {
                *observed.lock().expect("observed style") = Some(style.opacity);
            }
        }
    });
    app.press_key("tab").expect("focus the inline Snooze");
    assert_eq!(
        *opacity.lock().expect("observed style"),
        Some(1.0),
        "the renderer receives a visible Snooze control when it gains keyboard focus"
    );
    app.press_key("enter")
        .expect("activate the keyboard-focused Snooze");
    app.wait_for("role:menuitem[In 17 minutes]")
        .expect("snooze menu opens");
}

#[test]
fn keyboard_focus_on_the_row_does_not_reveal_the_snooze_trigger() {
    let _fixture = super::sh_keys::NSH_FIXTURES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut app = super::sb_actions_1::start_live_sidebar(DESKTOP);
    let row = "role:button[Alpha thread, Project]";
    app.press(row).expect("focus the row");
    app.hover("role:button[Beta thread, Project]")
        .expect("move the pointer away");
    let trigger = app
        .screen()
        .id(&format!("{row} >> role:button[Snooze thread]"))
        .expect("inline Snooze");
    let opacity = std::sync::Arc::new(std::sync::Mutex::new(None));
    let observed = opacity.clone();
    app.observe(move |_, batch| {
        for item in &batch.items {
            if let nsh_core::MountItem::ViewStyle { id, style } = item
                && *id == trigger
            {
                *observed.lock().expect("observed style") = Some(style.opacity);
            }
        }
    });
    app.press_key("tab").expect("focus the trigger by keyboard");
    assert_eq!(*opacity.lock().expect("observed style"), Some(1.0));
    app.press_key("shift+tab")
        .expect("return keyboard focus to the row");
    assert_eq!(*opacity.lock().expect("observed style"), Some(0.0));
}
