use super::*;
use crate::avisos::{Button, Notification};

fn args(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_string).collect()
}

fn ask(line: &str) -> Ask {
    from_args(&args(line)).unwrap_or_else(|e| panic!("«{line}»: {e}"))
}

#[test]
fn every_order_of_makoctl_is_read_off_the_command_line() {
    assert_eq!(
        ask("dismiss"),
        Ask::Send(Cmd::Dismiss {
            all: false,
            group: false,
            no_history: false,
            id: None
        })
    );
    assert_eq!(
        ask("dismiss --all"),
        Ask::Send(Cmd::Dismiss {
            all: true,
            group: false,
            no_history: false,
            id: None
        })
    );
    assert_eq!(
        ask("dismiss -g -h -n 42"),
        Ask::Send(Cmd::Dismiss {
            all: false,
            group: true,
            no_history: true,
            id: Some(42)
        })
    );
    assert_eq!(ask("restore"), Ask::Send(Cmd::Restore));
    assert_eq!(ask("reload"), Ask::Send(Cmd::Reload));
    assert_eq!(
        ask("invoke"),
        Ask::Send(Cmd::Invoke {
            id: None,
            action: None
        })
    );
    assert_eq!(
        ask("invoke -n 7 abrir"),
        Ask::Send(Cmd::Invoke {
            id: Some(7),
            action: Some("abrir".into())
        })
    );
    assert_eq!(ask("list"), Ask::Read(Query::List, false));
    assert_eq!(ask("list -j"), Ask::Read(Query::List, true));
    assert_eq!(ask("history"), Ask::Read(Query::History, false));
    assert_eq!(ask("mode"), Ask::Read(Query::Modes, false));
    assert_eq!(ask("help"), Ask::Help);
    assert_eq!(from_args(&[]).unwrap(), Ask::Help);
}

#[test]
fn a_command_line_nobody_understands_says_so_instead_of_doing_something() {
    for bad in [
        "explode",
        "dismiss --todo",
        "dismiss -n",
        "dismiss -n siete",
        "invoke --wat",
        "mode -a",
        "mode -s",
        "mode -x dnd",
    ] {
        assert!(from_args(&args(bad)).is_err(), "«{bad}»");
    }
}

#[test]
fn the_four_ways_of_asking_for_a_mode() {
    let Ask::Send(Cmd::Mode(op)) = ask("mode -a no-molestar") else {
        panic!()
    };
    assert_eq!(op.add, ["no-molestar"]);
    let Ask::Send(Cmd::Mode(op)) = ask("mode -s uno dos -a tres") else {
        panic!()
    };
    assert_eq!(op.set, Some(vec!["uno".into(), "dos".into()]));
    assert_eq!(op.add, ["tres"]);
    let Ask::Send(Cmd::Mode(op)) = ask("mode -r uno -t dos") else {
        panic!()
    };
    assert_eq!(
        (op.remove, op.toggle),
        (vec!["uno".to_string()], vec!["dos".to_string()])
    );
}

#[test]
fn applying_a_mode_operation_leaves_the_modes_mako_would() {
    let mut modes = vec!["uno".to_string()];
    ModeOp {
        add: vec!["dos".into()],
        ..ModeOp::default()
    }
    .apply(&mut modes);
    assert_eq!(modes, ["uno", "dos"]);
    // Adding one that is already on changes nothing.
    ModeOp {
        add: vec!["dos".into()],
        ..ModeOp::default()
    }
    .apply(&mut modes);
    assert_eq!(modes, ["uno", "dos"]);
    ModeOp {
        remove: vec!["uno".into()],
        ..ModeOp::default()
    }
    .apply(&mut modes);
    assert_eq!(modes, ["dos"]);
    // Toggling takes off what is on and puts on what is not.
    ModeOp {
        toggle: vec!["dos".into(), "tres".into()],
        ..ModeOp::default()
    }
    .apply(&mut modes);
    assert_eq!(modes, ["tres"]);
    // And -s replaces the lot.
    ModeOp {
        set: Some(vec!["solo".into()]),
        ..ModeOp::default()
    }
    .apply(&mut modes);
    assert_eq!(modes, ["solo"]);
    // Removing one that is not on is not an error.
    ModeOp {
        remove: vec!["nada".into()],
        ..ModeOp::default()
    }
    .apply(&mut modes);
    assert_eq!(modes, ["solo"]);
}

#[test]
fn an_order_survives_the_trip_through_its_file() {
    for cmd in [
        Cmd::Dismiss {
            all: true,
            group: false,
            no_history: true,
            id: None,
        },
        Cmd::Dismiss {
            all: false,
            group: true,
            no_history: false,
            id: Some(9),
        },
        Cmd::Restore,
        Cmd::Reload,
        Cmd::Invoke {
            id: Some(3),
            action: Some("abrir".into()),
        },
        Cmd::Invoke {
            id: None,
            action: None,
        },
        Cmd::Mode(ModeOp {
            set: Some(vec!["uno".into(), "dos".into()]),
            add: vec!["tres".into()],
            remove: vec!["cuatro".into()],
            toggle: vec!["cinco".into()],
        }),
        Cmd::Mode(ModeOp::default()),
    ] {
        assert_eq!(decode(&encode(&cmd)), Some(cmd.clone()), "{cmd:?}");
    }
}

#[test]
fn a_file_that_is_not_an_order_is_not_obeyed() {
    assert_eq!(decode(""), None);
    assert_eq!(decode("rm -rf /"), None);
    assert_eq!(decode("# un comentario"), None);
}

fn note(id: u32, app: &str, summary: &str) -> Notification {
    Notification {
        id,
        app_name: app.into(),
        summary: summary.into(),
        body: "cuerpo".into(),
        urgency: Urgency::Critical,
        actions: vec![Button {
            key: "default".into(),
            label: "Abrir".into(),
        }],
        ..Notification::default()
    }
}

#[test]
fn the_state_file_survives_the_trip_too() {
    let s = Snapshot {
        modes: vec!["no-molestar".into()],
        notes: vec![
            Shown::of(&note(1, "firefox", "Descarga"), true, 2),
            Shown::of(&note(2, "", "Malware"), false, 1),
        ],
    };
    let back = decode_state(&encode_state(&s));
    assert_eq!(back, s);
}

#[test]
fn a_body_with_tabs_and_newlines_does_not_break_the_table() {
    let mut n = note(1, "firefox", "título\tcon tabulador");
    n.body = "una\nlínea\ty otra".into();
    let s = Snapshot {
        modes: Vec::new(),
        notes: vec![Shown::of(&n, true, 1)],
    };
    let back = decode_state(&encode_state(&s));
    assert_eq!(back.notes.len(), 1);
    assert!(!back.notes[0].body.contains('\t'));
    assert!(!back.notes[0].summary.contains('\t'));
    assert_eq!(back.notes[0].id, 1);
}

#[test]
fn half_a_state_file_is_read_as_far_as_it_goes() {
    // The bar may be writing it while this reads: what parsed, parsed.
    let text = "modes\tdnd\nnote\t1\tcritical\t1\t1\tfirefox\tDescarga\tcuerpo\nnote\t2\tbasura";
    let s = decode_state(text);
    assert_eq!(s.modes, ["dnd"]);
    assert_eq!(s.notes.len(), 1);
    assert_eq!(s.notes[0].summary, "Descarga");
    assert_eq!(decode_state("").notes.len(), 0);
}

#[test]
fn the_list_a_person_reads_names_the_actions_invoke_takes() {
    let notes = [
        Shown::of(&note(1, "firefox", "Descarga"), true, 2),
        Shown::of(&note(2, "", "Malware"), false, 1),
    ];
    let text = to_text(&notes);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].contains("firefox") && lines[0].contains("Descarga"));
    assert!(
        lines[0].contains("(2)"),
        "dice que son dos del grupo: {}",
        lines[0]
    );
    assert!(
        lines[0].contains("[default]"),
        "nombra la acción: {}",
        lines[0]
    );
    // The one that is not on screen is marked, and hunter's own says so.
    assert!(lines[1].starts_with('·'), "{}", lines[1]);
    assert!(lines[1].contains("hunter"));
    assert_eq!(to_text(&[]), "");
}

#[test]
fn the_json_is_json_even_with_quotes_in_the_body() {
    let mut n = note(1, "fire\"fox", "di \"hola\"");
    n.body = "con \\barra y\nsalto".into();
    let out = to_json(&[Shown::of(&n, true, 1)]);
    assert!(out.starts_with("{\"data\":[["), "{out}");
    assert!(out.contains("\\\"hola\\\""), "{out}");
    assert!(out.contains("\\\\barra"), "{out}");
    assert!(out.contains("\\n"), "{out}");
    assert!(out.contains("\"urgency\":\"critical\""), "{out}");
    assert!(out.contains("\"visible\":true"), "{out}");
    assert_eq!(to_json(&[]), "{\"data\":[[]]}\n");
}

#[test]
fn json_escapes_what_json_has_to_escape() {
    assert_eq!(json_string("a\tb"), "\"a\\tb\"");
    assert_eq!(json_string("a\u{1}b"), "\"a\\u0001b\"");
    assert_eq!(json_string("limpio"), "\"limpio\"");
}

#[test]
fn the_orders_and_the_picture_live_beside_the_history() {
    let (cmd, state) = dirs(Some("/run/user/1000"));
    assert_eq!(cmd.display().to_string(), "/run/user/1000/lunar/avisos.cmd");
    assert_eq!(
        state.display().to_string(),
        "/run/user/1000/lunar/avisos.state"
    );
    // The same place `lunarbar::notes` keeps its own file.
    let (notes, _) = crate::notes::paths(Some("/run/user/1000"));
    assert_eq!(notes.parent(), state.parent());
    // With no runtime directory, root's.
    let (cmd, _) = dirs(None);
    assert!(cmd.starts_with("/run/user/0"), "{cmd:?}");
}
