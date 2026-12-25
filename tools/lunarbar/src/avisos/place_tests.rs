use super::*;
use crate::avisos::config::{parse, Config};
use crate::avisos::{Button, Urgency};

/// A notification is identified in these tests by its summary, which is what
/// the assertions read back.
fn note(summary: &str, when_ms: u64) -> Notification {
    Notification {
        id: when_ms as u32,
        app_name: "firefox".into(),
        summary: summary.into(),
        when_ms,
        ..Notification::default()
    }
}

fn shown(laid: &Laid, notes: &[Notification]) -> Vec<String> {
    laid.visible()
        .map(|i| notes[i.index].summary.clone())
        .collect()
}

#[test]
fn with_no_group_by_every_notification_is_its_own_card() {
    let notes = vec![note("a", 1), note("b", 2)];
    let laid = lay_out(&Config::default(), &notes, &[]);
    assert_eq!(laid.total, 2);
    assert_eq!(laid.hidden, 0);
    assert!(laid.placeholder.is_none());
    for item in &laid.items {
        assert_eq!(item.group_index, -1, "sin agrupar no hay índice de grupo");
        assert_eq!(item.group_len, 1);
        assert!(item.visible);
    }
    // -time is the default: the newest first.
    assert_eq!(shown(&laid, &notes), ["b", "a"]);
}

#[test]
fn sort_decides_which_end_the_newest_goes() {
    let notes = vec![note("vieja", 1), note("nueva", 2)];
    let laid = lay_out(&parse("sort=+time"), &notes, &[]);
    assert_eq!(shown(&laid, &notes), ["vieja", "nueva"]);
    let laid = lay_out(&parse("sort=-time"), &notes, &[]);
    assert_eq!(shown(&laid, &notes), ["nueva", "vieja"]);
}

#[test]
fn sorting_by_priority_puts_the_critical_one_first_and_orders_by_time_inside() {
    let mut notes = vec![
        note("info vieja", 1),
        note("info nueva", 3),
        note("grave", 2),
    ];
    notes[2].urgency = Urgency::Critical;
    let laid = lay_out(&parse("sort=-priority\nmax-visible=-1"), &notes, &[]);
    assert_eq!(shown(&laid, &notes), ["grave", "info nueva", "info vieja"]);
    let laid = lay_out(&parse("sort=+priority\nmax-visible=-1"), &notes, &[]);
    assert_eq!(shown(&laid, &notes), ["info vieja", "info nueva", "grave"]);
}

#[test]
fn group_by_puts_one_card_on_screen_for_the_whole_group() {
    let mut notes = vec![note("una", 1), note("otra", 2), note("ajena", 3)];
    notes[2].app_name = "chromium".into();
    let cfg = parse("group-by=app-name\nsort=+time");
    assert_eq!(cfg.problems, vec![]);
    let laid = lay_out(&cfg, &notes, &[]);
    // Three notifications, two cards: the two firefox ones are one group.
    assert_eq!(laid.total, 3);
    assert_eq!(shown(&laid, &notes), ["una", "ajena"]);
    assert_eq!(laid.hidden, 0, "un miembro de grupo no es un aviso oculto");
    let first = laid
        .items
        .iter()
        .find(|i| notes[i.index].summary == "una")
        .unwrap();
    assert_eq!((first.group_index, first.group_len), (0, 2));
    let second = laid
        .items
        .iter()
        .find(|i| notes[i.index].summary == "otra")
        .unwrap();
    assert_eq!((second.group_index, second.group_len), (1, 2));
    assert!(!second.visible, "la implícita [grouped] lo esconde");
    // `%g` on the group's card says how many there are.
    let text = crate::avisos::format::card_text(
        &first.style,
        &crate::avisos::format::Fields::of(&notes[first.index], first.group_len),
    );
    assert!(text.starts_with("(2) una"), "{text}");
}

#[test]
fn a_group_only_forms_when_every_group_by_field_is_equal() {
    let mut notes = vec![note("una", 1), note("otra", 2)];
    notes[1].urgency = Urgency::Critical;
    let laid = lay_out(&parse("group-by=app-name,urgency"), &notes, &[]);
    assert_eq!(shown(&laid, &notes).len(), 2, "la urgencia los separa");
    let laid = lay_out(&parse("group-by=app-name"), &notes, &[]);
    assert_eq!(shown(&laid, &notes).len(), 1);
}

#[test]
fn turning_off_the_implicit_grouped_criteria_shows_every_member() {
    let notes = vec![note("una", 1), note("otra", 2)];
    let cfg = parse("group-by=app-name\n[grouped]\ninvisible=0\n");
    assert_eq!(cfg.problems, vec![]);
    let laid = lay_out(&cfg, &notes, &[]);
    assert_eq!(shown(&laid, &notes).len(), 2);
}

#[test]
fn max_visible_cuts_the_stack_and_the_placeholder_counts_the_rest() {
    let notes: Vec<Notification> = (1..=5).map(|i| note(&format!("n{i}"), i as u64)).collect();
    let laid = lay_out(&parse("max-visible=2\nsort=-time"), &notes, &[]);
    assert_eq!(shown(&laid, &notes), ["n5", "n4"]);
    assert_eq!(laid.hidden, 3);
    assert_eq!(laid.total, 5);
    let style = laid.placeholder.clone().unwrap();
    let text = crate::avisos::format::card_text(
        &style,
        &crate::avisos::format::Fields::placeholder(laid.hidden, laid.total),
    );
    assert_eq!(text, "+3");
}

#[test]
fn max_visible_minus_one_shows_them_all() {
    let notes: Vec<Notification> = (1..=9).map(|i| note(&format!("n{i}"), i as u64)).collect();
    let laid = lay_out(&parse("max-visible=-1"), &notes, &[]);
    assert_eq!(laid.visible().count(), 9);
    assert_eq!(laid.hidden, 0);
    assert!(laid.placeholder.is_none());
}

#[test]
fn the_cards_a_group_hides_do_not_count_against_max_visible() {
    // Four notifications in two groups of two, with room for two cards: both
    // group cards fit and nothing is hidden.
    let mut notes = vec![note("a1", 1), note("a2", 2), note("b1", 3), note("b2", 4)];
    notes[2].app_name = "chromium".into();
    notes[3].app_name = "chromium".into();
    let laid = lay_out(
        &parse("group-by=app-name\nmax-visible=2\nsort=+time"),
        &notes,
        &[],
    );
    assert_eq!(shown(&laid, &notes), ["a1", "b1"]);
    assert_eq!(laid.hidden, 0);
    assert!(laid.placeholder.is_none());
}

#[test]
fn a_mode_that_hides_everything_leaves_nothing_on_screen() {
    let notes = vec![note("a", 1), note("b", 2)];
    let cfg = parse("[mode=no-molestar]\ninvisible=1\n");
    assert_eq!(cfg.problems, vec![]);
    let laid = lay_out(&cfg, &notes, &["no-molestar".to_string()]);
    assert_eq!(laid.visible().count(), 0);
    assert_eq!(
        laid.hidden, 0,
        "nada que contar: no las esconde max-visible"
    );
    assert!(silent(&laid), "no molestar es no molestar");
    // And with the mode off they are back.
    let laid = lay_out(&cfg, &notes, &[]);
    assert_eq!(laid.visible().count(), 2);
    assert!(!silent(&laid));
}

#[test]
fn a_mode_can_let_the_critical_ones_through() {
    let mut notes = vec![note("info", 1), note("grave", 2)];
    notes[1].urgency = Urgency::Critical;
    let cfg = parse(
        "[mode=no-molestar]\ninvisible=1\n\
         [mode=no-molestar urgency=critical]\ninvisible=0\n",
    );
    assert_eq!(cfg.problems, vec![]);
    let laid = lay_out(&cfg, &notes, &["no-molestar".to_string()]);
    assert_eq!(shown(&laid, &notes), ["grave"]);
    assert_eq!(loudest(&laid, &notes), Some(Urgency::Critical));
}

#[test]
fn a_second_pass_criteria_can_restyle_the_card_a_group_shows() {
    let notes = vec![note("una", 1), note("otra", 2)];
    let cfg = parse("group-by=app-name\n[group-index=0]\nborder-size=5\n");
    assert_eq!(cfg.problems, vec![]);
    let laid = lay_out(&cfg, &notes, &[]);
    let head = laid.visible().next().unwrap();
    assert_eq!(head.style.border_size, 5);
    assert!(head.visible, "y sigue siendo la visible del grupo");
}

#[test]
fn the_loudest_on_screen_is_what_the_chip_shows() {
    let mut notes = vec![note("info", 1), note("baja", 2)];
    notes[1].urgency = Urgency::Low;
    let laid = lay_out(&Config::default(), &notes, &[]);
    assert_eq!(loudest(&laid, &notes), Some(Urgency::Normal));
    let empty = lay_out(&Config::default(), &[], &[]);
    assert_eq!(loudest(&empty, &[]), None);
    assert!(silent(&empty));
    assert_eq!(empty.total, 0);
}

#[test]
fn an_actionable_criteria_reaches_the_card_it_was_written_for() {
    let mut notes = vec![note("con botón", 1)];
    notes[0].actions.push(Button {
        key: "default".into(),
        label: "Abrir".into(),
    });
    let cfg = parse("[actionable]\non-button-left=invoke-action default\n");
    assert_eq!(cfg.problems, vec![]);
    let laid = lay_out(&cfg, &notes, &[]);
    assert_eq!(
        laid.items[0].style.on_button_left,
        crate::avisos::Act::InvokeAction("default".into())
    );
}
