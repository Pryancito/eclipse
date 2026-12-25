use super::*;
use crate::avisos::criteria::Field;
use crate::avisos::{Act, Align, Anchor, GroupField, IconLocation, Layer, ProgressMode, Sort};

fn style_of(cfg: &Config) -> crate::avisos::Style {
    cfg.base_style()
}

#[test]
fn a_colour_is_six_or_eight_hexadecimal_digits() {
    assert_eq!(
        color("#285577"),
        Ok(Color {
            r: 0x28,
            g: 0x55,
            b: 0x77,
            a: 0xff
        })
    );
    assert_eq!(color("#0a0b0c80").unwrap().a, 0x80);
    for bad in ["285577", "#285", "#28557", "#285577ffff", "#2855zz"] {
        assert!(color(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_directional_value_fans_out_the_way_mako_documents() {
    assert_eq!(edges("4"), Ok(Edges::all(4)));
    assert_eq!(
        edges("10,20"),
        Ok(Edges {
            top: 10,
            right: 20,
            bottom: 10,
            left: 20
        })
    );
    // The example from mako(5): top 10, sides 20, bottom 5.
    assert_eq!(
        edges("10,20,5"),
        Ok(Edges {
            top: 10,
            right: 20,
            bottom: 5,
            left: 20
        })
    );
    assert_eq!(
        edges("1,2,3,4"),
        Ok(Edges {
            top: 1,
            right: 2,
            bottom: 3,
            left: 4
        })
    );
    assert!(edges("1,2,3,4,5").is_err());
    assert!(edges("uno").is_err());
    // Spaces around the commas are the user's, not a mistake.
    assert_eq!(
        edges(" 2 , 3 "),
        Ok(Edges {
            top: 2,
            right: 3,
            bottom: 2,
            left: 3
        })
    );
}

#[test]
fn a_boolean_takes_all_three_spellings() {
    for yes in ["1", "true", "yes"] {
        assert_eq!(boolean(yes), Ok(true));
    }
    for no in ["0", "false", "no"] {
        assert_eq!(boolean(no), Ok(false));
    }
    assert!(boolean("quizá").is_err());
}

#[test]
fn a_progress_colour_carries_whether_it_covers_the_background() {
    let mut p = Patch::default();
    set(&mut p, "progress-color", "over #5588aaff").unwrap();
    assert_eq!(p.progress.unwrap().0, ProgressMode::Over);
    set(&mut p, "progress-color", "source #112233").unwrap();
    assert_eq!(p.progress.unwrap().0, ProgressMode::Source);
    // No attribute at all is "over", mako's default.
    set(&mut p, "progress-color", "#112233").unwrap();
    assert_eq!(p.progress.unwrap().0, ProgressMode::Over);
    assert!(set(&mut Patch::default(), "progress-color", "under #112233").is_err());
}

#[test]
fn a_criteria_header_splits_on_spaces_outside_quotes() {
    assert_eq!(
        split_fields("app-name=\"Google Chrome\" actionable"),
        Ok(vec![
            "app-name=Google Chrome".to_string(),
            "actionable".to_string()
        ])
    );
    assert_eq!(
        split_fields("app-name=Google\\ Chrome"),
        Ok(vec!["app-name=Google Chrome".to_string()])
    );
    // A literal backslash, and a quote inside quotes.
    assert_eq!(
        split_fields("body=\\\\ summary=\"di \\\"hola\\\"\""),
        Ok(vec![
            "body=\\".to_string(),
            "summary=di \"hola\"".to_string()
        ])
    );
    assert!(split_fields("app-name=\"sin cerrar").is_err());
    assert!(split_fields("app-name=algo\\").is_err());
    assert_eq!(split_fields("   "), Ok(vec![]));
}

#[test]
fn every_criteria_field_is_understood() {
    assert_eq!(
        field("app-name=firefox"),
        Ok(Field::AppName("firefox".into()))
    );
    assert_eq!(
        field("urgency=critical"),
        Ok(Field::Urgency(crate::avisos::Urgency::Critical))
    );
    assert_eq!(field("group-index=0"), Ok(Field::GroupIndex(0)));
    assert_eq!(field("group-index=-1"), Ok(Field::GroupIndex(-1)));
    assert_eq!(
        field("anchor=bottom-left"),
        Ok(Field::Anchor(Anchor::BottomLeft))
    );
    assert_eq!(
        field("mode=no-molestar"),
        Ok(Field::Mode("no-molestar".into()))
    );
    // Bare words and their negation.
    assert_eq!(field("actionable"), Ok(Field::Actionable(true)));
    assert_eq!(field("!actionable"), Ok(Field::Actionable(false)));
    assert_eq!(field("actionable=0"), Ok(Field::Actionable(false)));
    assert_eq!(field("grouped"), Ok(Field::Grouped(true)));
    assert_eq!(field("hidden"), Ok(Field::Hidden(true)));
    assert_eq!(field("expiring=true"), Ok(Field::Expiring(true)));
    // A regular expression is compiled when it is read, not at the first
    // notification: a broken one is a problem the user can see.
    assert!(matches!(field("summary~=^copia"), Ok(Field::SummaryRe(_))));
    assert!(field("summary~=^(sin cerrar").is_err());
    assert!(field("urgency=loud").is_err());
    assert!(field("hostname=x").is_err());
    assert!(
        field("!app-name").is_err(),
        "un campo de texto no es de sí o no"
    );
}

#[test]
fn the_global_options_land_on_the_style_every_notification_starts_from() {
    let cfg = parse(
        "# una línea de comentario\n\
         \n\
         width=420\n\
         margin = 10,20,5\n\
         border-size=3\n\
         background-color=#101820ee\n\
         format=<b>%s</b>\\n%b\n\
         max-visible=5\n\
         default-timeout=8000\n\
         anchor=bottom-right\n\
         layer=top\n\
         icon-location=right\n\
         text-alignment=center\n\
         group-by=app-name,urgency\n\
         on-button-middle=exec avisosctl dismiss -a\n",
    );
    assert_eq!(cfg.problems, vec![], "ninguna línea debería dar problema");
    let s = style_of(&cfg);
    assert_eq!(s.width, 420);
    assert_eq!(
        s.margin,
        Edges {
            top: 10,
            right: 20,
            bottom: 5,
            left: 20
        }
    );
    assert_eq!(s.border_size, 3);
    assert_eq!(s.background.unwrap().a, 0xee);
    assert_eq!(s.format, "<b>%s</b>\n%b", "el \\n de la línea es un salto");
    assert_eq!(s.max_visible, 5);
    assert_eq!(s.default_timeout_ms, Some(Some(8_000)).flatten());
    assert_eq!(s.anchor, Anchor::BottomRight);
    assert_eq!(s.layer, Layer::Top);
    assert_eq!(s.icon_location, IconLocation::Right);
    assert_eq!(s.text_alignment, Align::Center);
    assert_eq!(s.group_by, vec![GroupField::AppName, GroupField::Urgency]);
    assert_eq!(s.on_button_middle, Act::Exec("avisosctl dismiss -a".into()));
}

#[test]
fn a_config_starts_with_makos_three_implicit_sections() {
    let cfg = Config::default();
    assert_eq!(cfg.sections.len(), 3);
    assert!(cfg.sections[0].criteria.fields.is_empty());
    assert_eq!(cfg.sections[1].criteria.fields, vec![Field::Grouped(true)]);
    assert_eq!(cfg.sections[1].patch.invisible, Some(true));
    assert_eq!(
        cfg.sections[1].patch.format.as_deref(),
        Some(crate::avisos::GROUPED_FORMAT)
    );
    assert_eq!(cfg.sections[2].criteria.fields, vec![Field::GroupIndex(0)]);
    assert_eq!(cfg.sections[2].patch.invisible, Some(false));
}

#[test]
fn a_section_only_sets_what_it_names() {
    let cfg = parse("width=400\n\n[urgency=critical]\nborder-color=#ff5555\n");
    assert_eq!(cfg.problems, vec![]);
    let section = cfg.sections.last().unwrap();
    assert_eq!(
        section.criteria.fields,
        vec![Field::Urgency(crate::avisos::Urgency::Critical)]
    );
    assert_eq!(section.patch.border.unwrap().r, 0xff);
    // Everything else is still the global section's.
    assert_eq!(section.patch.width, None);
    assert_eq!(style_of(&cfg).width, 400);
}

#[test]
fn a_bad_line_is_a_problem_with_its_number_and_the_rest_is_kept() {
    let cfg = parse("width=400\nvelocidad=rápida\nheight=120\n");
    assert_eq!(cfg.problems.len(), 1);
    assert_eq!(cfg.problems[0].line, 2);
    assert!(cfg.problems[0].text.contains("velocidad"));
    let s = style_of(&cfg);
    assert_eq!((s.width, s.height), (400, 120), "las dos buenas siguen ahí");
    // And a problem says where it was, so the card can point at it.
    assert_eq!(
        cfg.problems[0].to_string(),
        "avisos:2: «velocidad» no es una opción de avisos"
    );
}

#[test]
fn a_header_that_does_not_parse_takes_its_own_options_with_it() {
    let cfg = parse("width=400\n[app-name=\"sin cerrar]\nwidth=999\n");
    assert_eq!(cfg.problems.len(), 1);
    assert_eq!(cfg.problems[0].line, 2);
    // The 999 must not land on the global section: it would style every
    // notification with a width nobody asked for.
    assert_eq!(style_of(&cfg).width, 400);
    assert!(cfg.sections.last().unwrap().criteria.broken);
    let n = crate::avisos::Notification::default();
    assert!(!cfg.sections.last().unwrap().criteria.matches(&n, &[], None));
}

#[test]
fn an_unclosed_bracket_is_a_problem_and_not_a_key() {
    let cfg = parse("[urgency=critical\nwidth=500\n");
    assert_eq!(cfg.problems.len(), 1);
    assert!(cfg.problems[0].text.contains("corchete"));
}

#[test]
fn the_three_whole_config_options_are_not_style() {
    let cfg = parse("max-history=50\nsort=+priority\n");
    assert_eq!(cfg.problems, vec![]);
    assert_eq!(cfg.max_history, 50);
    assert_eq!(cfg.sort, Sort::parse("+priority").unwrap());
    // Inside a criteria they mean nothing, and saying so is better than
    // quietly doing nothing.
    let cfg = parse("[urgency=low]\nmax-history=1\nsort=-time\n");
    assert_eq!(cfg.problems.len(), 2);
    assert!(cfg.problems[0].text.contains("fuera de un criterio"));
    assert_eq!(cfg.max_history, Config::default().max_history);
}

#[test]
fn a_criteria_on_the_grouping_may_not_move_the_notification() {
    // mako's rule: the placement was already decided when these match.
    let cfg = parse("[group-index=0]\nanchor=top-left\nbackground-color=#112233\n");
    assert_eq!(cfg.problems.len(), 1);
    assert!(cfg.problems[0].text.contains("agrupación"));
    let s = cfg.sections.last().unwrap();
    assert_eq!(s.patch.anchor, None, "el anchor se descarta");
    assert!(s.patch.background.is_some(), "el color sí se queda");
    for (key, val) in [("output", "HDMI-A-1"), ("group-by", "app-name")] {
        let cfg = parse(&format!("[grouped]\n{key}={val}\n"));
        assert_eq!(cfg.problems.len(), 1, "{key}");
    }
    // Without a grouping field it is an ordinary criteria and may anchor.
    let cfg = parse("[urgency=low]\nanchor=top-left\n");
    assert_eq!(cfg.problems, vec![]);
    assert_eq!(
        cfg.sections.last().unwrap().patch.anchor,
        Some(Anchor::TopLeft)
    );
}

#[test]
fn an_include_is_read_in_place_and_its_sections_come_with_it() {
    let mut open = |name: &str| match name {
        "~/.config/lunar/avisos.d/firefox" => Some("[app-name=firefox]\nwidth=500\n".to_string()),
        _ => None,
    };
    let cfg = parse_with(
        "avisos",
        "width=300\ninclude=~/.config/lunar/avisos.d/firefox\nheight=90\n",
        &mut open,
    );
    assert_eq!(cfg.problems, vec![]);
    let s = style_of(&cfg);
    // The line after the include is global again, not part of the included
    // file's last section.
    assert_eq!((s.width, s.height), (300, 90));
    let last = cfg.sections.last().unwrap();
    assert_eq!(last.criteria.fields, vec![Field::AppName("firefox".into())]);
    assert_eq!(last.patch.width, Some(500));
}

#[test]
fn an_include_that_cannot_be_read_says_so_and_one_that_loops_stops() {
    let cfg = parse_with("avisos", "include=/no/existe\n", &mut |_| None);
    assert_eq!(cfg.problems.len(), 1);
    assert!(cfg.problems[0].text.contains("no se puede leer"));

    // A file that includes itself: the depth cap is what ends it.
    let mut open = |_: &str| Some("include=bucle\n".to_string());
    let cfg = parse_with("avisos", "include=bucle\n", &mut open);
    assert_eq!(cfg.problems.len(), 1);
    assert!(cfg.problems[0].text.contains("anidados"));
    assert_eq!(cfg.problems[0].file, "bucle");
}

#[test]
fn the_last_section_to_set_an_option_wins() {
    let cfg = parse(
        "[urgency=critical]\nbackground-color=#111111\n\
         [urgency=critical]\nbackground-color=#222222\n",
    );
    let n = crate::avisos::Notification {
        urgency: crate::avisos::Urgency::Critical,
        ..crate::avisos::Notification::default()
    };
    let s = crate::avisos::criteria::resolve(&cfg, &n, &[], None);
    assert_eq!(s.background.unwrap().r, 0x22);
}

#[test]
fn the_config_is_looked_for_in_lunars_path_and_then_in_makos() {
    let found = paths("/root", None);
    let shown: Vec<String> = found.iter().map(|p| p.display().to_string()).collect();
    assert_eq!(shown[0], "/root/.config/lunar/avisos");
    assert!(
        shown.iter().any(|p| p.ends_with("mako/config")),
        "{shown:?}"
    );
    // XDG_CONFIG_HOME wins over $HOME/.config, as every other reader here.
    let xdg = paths("/root", Some("/tmp/cfg"));
    assert_eq!(xdg[0].display().to_string(), "/tmp/cfg/lunar/avisos");
}

#[test]
fn a_format_keeps_a_backslash_the_user_meant_to_write() {
    assert_eq!(unescape("a\\nb"), "a\nb");
    assert_eq!(unescape("a\\\\n"), "a\\n");
    assert_eq!(unescape("C:\\x"), "C:\\x", "lo que no es escape se queda");
    assert_eq!(unescape("final\\"), "final\\");
}

#[test]
fn an_empty_config_is_a_working_desktop() {
    let cfg = parse("");
    assert_eq!(cfg.problems, vec![]);
    assert_eq!(cfg.sections.len(), 3, "solo las implícitas");
    assert_eq!(style_of(&cfg), crate::avisos::Style::default());
}
