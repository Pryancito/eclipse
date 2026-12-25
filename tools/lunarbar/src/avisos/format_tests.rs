use super::*;
use crate::avisos::{Notification, Style};

fn fields() -> Fields {
    Fields {
        app: "firefox".into(),
        summary: "Descarga terminada".into(),
        body: "eclipse.iso".into(),
        id: 42,
        group: 3,
        hidden: 0,
        total: 0,
    }
}

#[test]
fn every_specifier_is_filled_in() {
    let f = fields();
    assert_eq!(render("%a", &f), "firefox");
    assert_eq!(render("%s", &f), "Descarga terminada");
    assert_eq!(render("%b", &f), "eclipse.iso");
    assert_eq!(render("%i", &f), "42");
    assert_eq!(render("%g", &f), "3");
    assert_eq!(render("%%", &f), "%");
    assert_eq!(
        render("(%g) %s\n%b", &f),
        "(3) Descarga terminada\neclipse.iso"
    );
}

#[test]
fn the_placeholders_two_specifiers_count_what_is_behind_it() {
    let f = Fields::placeholder(4, 7);
    assert_eq!(render("%h de %t", &f), "4 de 7");
    assert_eq!(render("+%h", &f), "+4");
}

#[test]
fn a_specifier_nobody_knows_is_left_as_the_user_wrote_it() {
    let f = fields();
    // A per-cent sign in a body is far more likely than a typo.
    assert_eq!(render("100%", &f), "100%");
    assert_eq!(render("50%z", &f), "50%z");
    assert_eq!(render("%", &f), "%");
}

#[test]
fn the_fields_of_a_notification_are_its_own() {
    let n = Notification {
        id: 9,
        app_name: "udisks".into(),
        summary: "USB".into(),
        body: "montado".into(),
        ..Notification::default()
    };
    let f = Fields::of(&n, 1);
    assert_eq!((f.id, f.group), (9, 1));
    assert_eq!(render("%a %s %b", &f), "udisks USB montado");
}

#[test]
fn markup_is_dropped_and_not_drawn() {
    assert_eq!(strip_markup("<b>negrita</b>"), "negrita");
    assert_eq!(strip_markup("a &amp; b"), "a & b");
    assert_eq!(strip_markup("&lt;etiqueta&gt;"), "<etiqueta>");
    assert_eq!(strip_markup("&quot;x&quot; &apos;y&apos;"), "\"x\" 'y'");
    // An ampersand that is not an entity is the character the client sent.
    assert_eq!(strip_markup("Tom & Jerry"), "Tom & Jerry");
    assert_eq!(strip_markup("100&euro;"), "100&euro;");
    assert_eq!(
        strip_markup("<a href=\"http://x\">enlace</a>"),
        "enlace",
        "el atributo se va con la etiqueta"
    );
}

#[test]
fn markup_zero_keeps_the_tags_the_client_sent() {
    let f = fields();
    let with = Style {
        format: "<b>%s</b>".into(),
        markup: true,
        ..Style::default()
    };
    let without = Style {
        markup: false,
        ..with.clone()
    };
    assert_eq!(card_text(&with, &f), "Descarga terminada");
    assert_eq!(card_text(&without, &f), "<b>Descarga terminada</b>");
}

#[test]
fn the_first_line_of_the_text_is_the_cards_title() {
    assert_eq!(
        title_and_body("Descarga terminada\neclipse.iso\nen /root"),
        (
            "Descarga terminada".to_string(),
            "eclipse.iso\nen /root".to_string()
        )
    );
    assert_eq!(
        title_and_body("solo título"),
        ("solo título".to_string(), String::new())
    );
    // A format ending in \n with an empty body leaves no blank line behind.
    assert_eq!(
        title_and_body("título\n"),
        ("título".to_string(), String::new())
    );
}

#[test]
fn the_default_format_is_the_summary_and_then_the_body() {
    let f = fields();
    let s = Style::default();
    let (title, body) = title_and_body(&card_text(&s, &f));
    assert_eq!(title, "Descarga terminada");
    assert_eq!(body, "eclipse.iso");
}
