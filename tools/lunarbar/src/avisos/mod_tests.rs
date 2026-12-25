use super::*;

fn style() -> Style {
    Style::default()
}

#[test]
fn an_urgency_reads_both_ways_and_keeps_its_number() {
    for (text, u, byte) in [
        ("low", Urgency::Low, 0u8),
        ("normal", Urgency::Normal, 1),
        ("critical", Urgency::Critical, 2),
    ] {
        assert_eq!(Urgency::parse(text), Some(u));
        assert_eq!(u.as_str(), text);
        assert_eq!(u.as_byte(), byte);
    }
    // `crit` is what the spool's files have always said.
    assert_eq!(Urgency::parse("crit"), Some(Urgency::Critical));
    assert_eq!(Urgency::parse("loud"), None);
}

#[test]
fn a_critical_notification_has_no_default_timeout() {
    assert_eq!(Urgency::Critical.default_timeout_ms(), None);
    assert!(
        Urgency::Low.default_timeout_ms().unwrap() < Urgency::Normal.default_timeout_ms().unwrap()
    );
}

/// The one piece of arithmetic every card depends on: how long it stays.
#[test]
fn the_client_the_config_and_the_urgency_decide_the_lifetime_in_that_order() {
    let mut n = Notification {
        urgency: Urgency::Normal,
        ..Notification::default()
    };

    // Nobody said anything: the urgency's own default.
    assert_eq!(
        n.lifetime_ms(&style()),
        Urgency::Normal.default_timeout_ms()
    );

    // The client said: the client wins.
    n.timeout_ms = Some(3_000);
    assert_eq!(n.lifetime_ms(&style()), Some(3_000));

    // ... unless the config asked for its timeout to be ignored.
    let ignoring = Style {
        ignore_timeout: true,
        default_timeout_ms: Some(9_000),
        ..style()
    };
    assert_eq!(n.lifetime_ms(&ignoring), Some(9_000));

    // A client asking for zero asks for a card that waits for them.
    n.timeout_ms = Some(0);
    assert_eq!(n.lifetime_ms(&style()), None);

    // With no client timeout the config's default is what is left.
    n.timeout_ms = None;
    let configured = Style {
        default_timeout_ms: Some(5_000),
        ..style()
    };
    assert_eq!(n.lifetime_ms(&configured), Some(5_000));

    // `default-timeout=0` is mako's "no timeout at all".
    let never = Style {
        default_timeout_ms: Some(0),
        ..style()
    };
    assert_eq!(n.lifetime_ms(&never), None);

    // And a critical one with nothing said stays until it is dealt with.
    n.urgency = Urgency::Critical;
    assert_eq!(n.lifetime_ms(&style()), None);
}

#[test]
fn ignore_timeout_without_a_default_falls_back_to_the_urgency() {
    let n = Notification {
        timeout_ms: Some(1_000),
        urgency: Urgency::Low,
        ..Notification::default()
    };
    let s = Style {
        ignore_timeout: true,
        ..style()
    };
    assert_eq!(n.lifetime_ms(&s), Urgency::Low.default_timeout_ms());
}

#[test]
fn a_sort_reads_both_ways() {
    for text in ["-time", "+time", "-priority", "+priority"] {
        assert_eq!(Sort::parse(text).unwrap().as_str(), text);
    }
    // No sign is ascending, as mako reads it, and the default is newest
    // first.
    assert_eq!(
        Sort::parse("time"),
        Some(Sort {
            by_priority: false,
            descending: false
        })
    );
    assert_eq!(Sort::default().as_str(), "-time");
    assert_eq!(Sort::parse("whenever"), None);
}

#[test]
fn every_binding_action_reads_back() {
    assert_eq!(Act::parse("none"), Some(Act::None));
    assert_eq!(
        Act::parse("dismiss"),
        Some(Act::Dismiss { no_history: false })
    );
    assert_eq!(
        Act::parse("dismiss --no-history"),
        Some(Act::Dismiss { no_history: true })
    );
    assert_eq!(Act::parse("dismiss-all"), Some(Act::DismissAll));
    assert_eq!(Act::parse("dismiss-group"), Some(Act::DismissGroup));
    assert_eq!(
        Act::parse("invoke-action mail-reply-sender"),
        Some(Act::InvokeAction("mail-reply-sender".into()))
    );
    assert_eq!(
        Act::parse("invoke-default-action"),
        Some(Act::InvokeDefaultAction)
    );
    assert_eq!(
        Act::parse("exec wavplay /usr/share/sounds/aviso.wav"),
        Some(Act::Exec("wavplay /usr/share/sounds/aviso.wav".into()))
    );
    // An action that needs an argument and has none is not an action.
    assert_eq!(Act::parse("invoke-action"), None);
    assert_eq!(Act::parse("exec"), None);
    assert_eq!(Act::parse("explode"), None);
}

#[test]
fn the_default_bindings_are_makos() {
    let s = style();
    assert_eq!(s.on_button_left, Act::InvokeDefaultAction);
    assert_eq!(s.on_button_right, Act::Dismiss { no_history: false });
    assert_eq!(s.on_touch, Act::Dismiss { no_history: false });
    assert_eq!(s.on_button_middle, Act::None);
    assert_eq!(s.on_notify, Act::None);
}

#[test]
fn the_default_style_is_the_card_the_bar_already_drew() {
    let s = style();
    assert_eq!(s.width, 360, "el ancho de la tarjeta de hunter_toast");
    assert_eq!(s.max_visible, 3, "las tres que la barra ya mostraba");
    assert_eq!(s.padding, Edges::all(12));
    assert_eq!(
        s.height, 0,
        "cero es «las tres líneas de cuerpo de la barra»"
    );
    assert_eq!(s.layer, Layer::Overlay);
    assert_eq!(
        s.outer_margin,
        Edges::all(4),
        "los 4 px al borde de la pantalla"
    );
    assert_eq!(s.anchor, Anchor::BottomRight, "la barra está abajo");
    assert_eq!(gap_of(&s), 8, "los 8 px entre dos tarjetas");
    // No colour of its own: the look's palette is what paints it.
    assert_eq!(
        (s.background, s.text, s.border, s.progress),
        (None, None, None, None)
    );
    assert!(s.group_by.is_empty(), "sin agrupar, como mako");
}

/// What two cards leave between them: the bottom margin of one and the top
/// margin of the next.
fn gap_of(s: &Style) -> i32 {
    s.margin.top + s.margin.bottom
}

#[test]
fn an_anchor_and_a_layer_read_both_ways() {
    for text in [
        "top-left",
        "top-center",
        "top-right",
        "bottom-left",
        "bottom-center",
        "bottom-right",
        "center-left",
        "center-right",
        "center",
    ] {
        assert_eq!(Anchor::parse(text).unwrap().as_str(), text);
    }
    for text in ["background", "bottom", "top", "overlay"] {
        assert_eq!(Layer::parse(text).unwrap().as_str(), text);
    }
    assert_eq!(Anchor::parse("top-middle"), None);
    assert_eq!(Layer::parse("above"), None);
}

#[test]
fn a_bottom_anchor_stacks_the_newest_nearest_the_edge() {
    assert!(!Anchor::TopRight.from_bottom());
    assert!(Anchor::BottomRight.from_bottom());
    assert!(!Anchor::Center.from_bottom());
    // Which edges the surface is pinned to, which is what the layer
    // surface is told.
    assert_eq!(Anchor::TopLeft.sides(), (true, false));
    assert_eq!(Anchor::BottomRight.sides(), (false, true));
    assert_eq!(Anchor::TopCenter.sides(), (false, false));
    assert_eq!(Anchor::TopCenter.ends(), (true, false));
    assert_eq!(Anchor::BottomCenter.ends(), (false, true));
    assert_eq!(Anchor::CenterLeft.ends(), (false, false));
}

#[test]
fn an_icon_location_and_an_alignment_read_both_ways() {
    for text in ["left", "right", "top", "bottom"] {
        assert_eq!(IconLocation::parse(text).unwrap().as_str(), text);
    }
    for text in ["left", "center", "right"] {
        assert_eq!(Align::parse(text).unwrap().as_str(), text);
    }
}

#[test]
fn edges_add_up_the_way_a_layout_needs_them() {
    let e = Edges {
        top: 1,
        right: 2,
        bottom: 3,
        left: 4,
    };
    assert_eq!(e.horizontal(), 6);
    assert_eq!(e.vertical(), 4);
    assert_eq!(Edges::all(5).horizontal(), 10);
}

#[test]
fn a_colour_keeps_its_alpha_apart_for_the_canvas() {
    let c = Color {
        r: 0x10,
        g: 0x20,
        b: 0x30,
        a: 0x80,
    };
    assert_eq!(c.as_rgb(), (0x10, 0x20, 0x30));
    assert!((c.alpha() - 0.502).abs() < 0.01);
    assert_eq!(Color::rgb(1, 2, 3).a, 0xff);
}

#[test]
fn a_group_field_reads_its_value_off_the_notification() {
    let n = Notification {
        app_name: "firefox".into(),
        category: "transfer.complete".into(),
        urgency: Urgency::Critical,
        ..Notification::default()
    };
    assert_eq!(GroupField::parse("app-name").unwrap().of(&n), "firefox");
    assert_eq!(
        GroupField::parse("category").unwrap().of(&n),
        "transfer.complete"
    );
    assert_eq!(GroupField::parse("urgency").unwrap().of(&n), "critical");
    assert_eq!(GroupField::parse("hostname"), None);
    for f in [
        GroupField::AppName,
        GroupField::AppIcon,
        GroupField::Summary,
        GroupField::Body,
        GroupField::Category,
        GroupField::DesktopEntry,
        GroupField::Urgency,
    ] {
        assert_eq!(GroupField::parse(f.as_str()), Some(f));
    }
}

#[test]
fn actionable_is_what_a_criteria_asks_about() {
    let mut n = Notification::default();
    assert!(!n.actionable());
    n.actions.push(Button {
        key: "default".into(),
        label: "Abrir".into(),
    });
    assert!(n.actionable());
}
