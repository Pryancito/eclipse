use super::*;
use crate::avisos::config::parse;
use crate::avisos::{Button, Notification, Urgency};

fn note() -> Notification {
    Notification {
        id: 7,
        app_name: "firefox".into(),
        app_icon: "web-browser".into(),
        summary: "Descarga terminada".into(),
        body: "eclipse.iso en /root/Descargas".into(),
        category: "transfer.complete".into(),
        desktop_entry: "firefox".into(),
        urgency: Urgency::Normal,
        actions: vec![Button {
            key: "default".into(),
            label: "Abrir".into(),
        }],
        progress: None,
        timeout_ms: None,
        when_ms: 1_000,
    }
}

fn crit(header: &str) -> Criteria {
    let cfg = parse(&format!("[{header}]\n"));
    assert_eq!(cfg.problems, vec![], "el criterio «{header}» no se lee");
    cfg.sections.last().unwrap().criteria.clone()
}

#[test]
fn an_empty_criteria_matches_everything() {
    assert!(Criteria::always().matches(&note(), &[], None));
    assert!(Criteria::always().matches(&Notification::default(), &[], None));
}

#[test]
fn a_broken_criteria_matches_nothing_at_all() {
    assert!(!Criteria::never().matches(&note(), &[], None));
    assert!(!Criteria::never().matches_hidden(&[], "", Anchor::TopRight));
}

#[test]
fn every_first_pass_field_matches_what_it_says() {
    let n = note();
    for header in [
        "app-name=firefox",
        "app-icon=web-browser",
        "summary=\"Descarga terminada\"",
        "body=\"eclipse.iso en /root/Descargas\"",
        "category=transfer.complete",
        "desktop-entry=firefox",
        "urgency=normal",
        "actionable",
        "expiring",
    ] {
        assert!(crit(header).matches(&n, &[], None), "{header}");
    }
    for header in [
        "app-name=chromium",
        "summary=Descarga",
        "summary=\"Descarga terminad\"",
        "urgency=critical",
        "!actionable",
        "category=device.added",
    ] {
        assert!(!crit(header).matches(&n, &[], None), "{header}");
    }
}

#[test]
fn a_criteria_with_several_fields_needs_all_of_them() {
    let n = note();
    assert!(crit("app-name=firefox urgency=normal actionable").matches(&n, &[], None));
    assert!(!crit("app-name=firefox urgency=critical").matches(&n, &[], None));
}

#[test]
fn the_tilde_fields_are_regular_expressions_and_the_plain_ones_are_not() {
    let n = note();
    assert!(crit("summary~=^Descarga").matches(&n, &[], None));
    assert!(crit("summary~=terminada$").matches(&n, &[], None));
    assert!(crit("body~=\\.iso").matches(&n, &[], None));
    assert!(!crit("summary~=^terminada").matches(&n, &[], None));
    // The plain field is an exact match, so a prefix does not match it.
    assert!(!crit("summary=^Descarga").matches(&n, &[], None));
}

#[test]
fn expiring_is_read_off_the_notification_and_its_urgency() {
    let mut n = note();
    // No timeout asked for, and a normal urgency has one of its own.
    assert!(expiring(&n));
    n.timeout_ms = Some(0);
    assert!(!expiring(&n), "cero es «hasta que la cierren»");
    n.timeout_ms = Some(5_000);
    assert!(expiring(&n));
    // A critical one with nothing said waits for the user.
    n.timeout_ms = None;
    n.urgency = Urgency::Critical;
    assert!(!expiring(&n));
    assert!(crit("!expiring").matches(&n, &[], None));
}

#[test]
fn a_mode_criteria_only_matches_while_the_mode_is_on() {
    let n = note();
    let c = crit("mode=no-molestar");
    assert!(!c.matches(&n, &[], None));
    assert!(c.matches(&n, &["no-molestar".to_string()], None));
    assert!(c.matches(&n, &["otro".into(), "no-molestar".into()], None));
    assert!(!c.matches(&n, &["otro".to_string()], None));
}

#[test]
fn a_second_pass_criteria_does_not_match_before_the_placement() {
    let n = note();
    for header in [
        "grouped",
        "group-index=0",
        "output=HDMI-A-1",
        "anchor=top-right",
    ] {
        let c = crit(header);
        assert!(c.is_second_pass(), "{header}");
        assert!(
            !c.matches(&n, &[], None),
            "{header} no puede casar en la 1ª pasada"
        );
    }
    let placed = Pass2 {
        grouped: true,
        group_index: 0,
        output: "HDMI-A-1".into(),
        anchor: Anchor::TopRight,
    };
    for header in [
        "grouped",
        "group-index=0",
        "output=HDMI-A-1",
        "anchor=top-right",
    ] {
        assert!(crit(header).matches(&n, &[], Some(&placed)), "{header}");
    }
    assert!(!crit("group-index=1").matches(&n, &[], Some(&placed)));
    assert!(!crit("output=DP-1").matches(&n, &[], Some(&placed)));
}

#[test]
fn an_ungrouped_notification_has_group_index_minus_one() {
    let alone = Pass2 {
        grouped: false,
        group_index: -1,
        output: String::new(),
        anchor: Anchor::TopRight,
    };
    assert!(crit("!grouped").matches(&note(), &[], Some(&alone)));
    assert!(crit("group-index=-1").matches(&note(), &[], Some(&alone)));
    assert!(!crit("group-index=0").matches(&note(), &[], Some(&alone)));
}

#[test]
fn only_the_grouping_fields_forbid_a_move() {
    assert!(crit("grouped").touches_grouping());
    assert!(crit("group-index=0").touches_grouping());
    assert!(!crit("output=HDMI-A-1").touches_grouping());
    assert!(!crit("urgency=low").touches_grouping());
}

#[test]
fn the_placeholder_is_not_a_notification() {
    let hidden = crit("hidden");
    // It never matches a notification, however its other fields read.
    assert!(!hidden.matches(&note(), &[], None));
    assert!(hidden.matches_hidden(&[], "", Anchor::TopRight));
    // And a criteria about a notification never matches the placeholder.
    assert!(!crit("urgency=low").matches_hidden(&[], "", Anchor::TopRight));
    // A placeholder criteria can still be about an output, an anchor or a
    // mode, which is all it has.
    assert!(crit("hidden output=HDMI-A-1").matches_hidden(&[], "HDMI-A-1", Anchor::TopRight));
    assert!(!crit("hidden output=HDMI-A-1").matches_hidden(&[], "DP-1", Anchor::TopRight));
    assert!(!crit("hidden app-name=firefox").matches_hidden(&[], "", Anchor::TopRight));
}

#[test]
fn resolving_applies_the_matching_sections_in_order() {
    let cfg = parse(
        "width=300\n\
         [urgency=critical]\nwidth=400\nborder-size=4\n\
         [app-name=firefox]\nwidth=500\n",
    );
    assert_eq!(cfg.problems, vec![]);
    let mut n = note();
    // Only the app matches.
    assert_eq!(resolve(&cfg, &n, &[], None).width, 500);
    n.urgency = Urgency::Critical;
    // Both match; the later section wins the width and the earlier one still
    // sets what nobody else did.
    let s = resolve(&cfg, &n, &[], None);
    assert_eq!((s.width, s.border_size), (500, 4));
    n.app_name = "chromium".into();
    assert_eq!(resolve(&cfg, &n, &[], None).width, 400);
}

#[test]
fn the_placeholders_style_comes_from_the_global_section_and_its_own() {
    let cfg = parse("width=420\n[hidden]\nbackground-color=#010203\nformat=y %h más\n");
    assert_eq!(cfg.problems, vec![]);
    let s = resolve_hidden(&cfg, &[], "", Anchor::TopRight);
    assert_eq!(s.width, 420, "lo global también vale para el hueco");
    assert_eq!(s.background.unwrap().b, 0x03);
    assert_eq!(s.format, "y %h más", "su formato manda sobre el de serie");
    // With no [hidden] section it gets a format of its own, not a card's.
    let s = resolve_hidden(&parse("format=%s\\n%b"), &[], "", Anchor::TopRight);
    assert_eq!(s.format, "+%h");
    assert!(!s.invisible, "el hueco nunca es invisible");
}

#[test]
fn a_regular_expression_remembers_the_text_it_came_from() {
    let p = regex("^copia de seguridad").unwrap();
    assert_eq!(p.src, "^copia de seguridad");
    assert!(p.is_match("copia de seguridad terminada"));
    assert_eq!(p, regex("^copia de seguridad").unwrap());
    assert_ne!(p, regex("^copia").unwrap());
    assert!(regex("[sin cerrar").is_err());
}
