use super::*;
use crate::hunter_notify::Action;

#[test]
fn a_severity_and_an_urgency_mean_the_same_time_on_screen() {
    for (s, u) in [
        (Severity::Info, Urgency::Low),
        (Severity::Warn, Urgency::Normal),
        (Severity::Crit, Urgency::Critical),
    ] {
        assert_eq!(urgency_of(s), u);
        assert_eq!(severity_of(u), s);
        // The point of the mapping: a card lasts exactly as long as it did
        // before the engine existed.
        assert_eq!(
            s.default_timeout().map(|secs| secs * 1_000),
            u.default_timeout_ms(),
            "{s:?}"
        );
    }
}

#[test]
fn an_alert_becomes_the_notification_a_criteria_matches_on() {
    let a = Alert {
        severity: Severity::Crit,
        app: "Firefox".into(),
        title: "Descarga completada".into(),
        body: "informe.pdf".into(),
        actions: vec![
            Action {
                id: "a0".into(),
                label: "Abrir".into(),
                run: None,
            },
            Action {
                id: "a1".into(),
                label: "Abrir carpeta".into(),
                run: Some("lunarfile /root".into()),
            },
        ],
        timeout: Some(30),
        reply: true,
        ..Alert::default()
    };
    let n = notification(7, &a, 1_700_000_000_000);
    assert_eq!(n.id, 7);
    assert_eq!(n.app_name, "Firefox");
    assert_eq!(n.summary, "Descarga completada");
    assert_eq!(n.body, "informe.pdf");
    assert_eq!(n.urgency, Urgency::Critical);
    assert_eq!(
        n.timeout_ms,
        Some(30_000),
        "los segundos del fichero son ms"
    );
    assert_eq!(n.when_ms, 1_700_000_000_000);
    assert!(n.actionable());
    assert_eq!(n.actions[1].key, "a1");
    assert_eq!(n.actions[1].label, "Abrir carpeta");
}

#[test]
fn an_alert_that_waits_for_the_user_still_waits() {
    let a = Alert {
        title: "x".into(),
        timeout: Some(0),
        ..Alert::default()
    };
    let n = notification(1, &a, 0);
    assert_eq!(n.timeout_ms, Some(0));
    assert_eq!(n.lifetime_ms(&crate::avisos::Style::default()), None);
    // And one that says nothing takes its urgency's time.
    let a = Alert {
        title: "x".into(),
        severity: Severity::Warn,
        ..Alert::default()
    };
    let n = notification(1, &a, 0);
    assert_eq!(
        n.lifetime_ms(&crate::avisos::Style::default()),
        Urgency::Normal.default_timeout_ms()
    );
}

#[test]
fn an_alert_with_no_program_is_hunters_own() {
    let a = Alert {
        title: "Malware detectado".into(),
        ..Alert::default()
    };
    let n = notification(1, &a, 0);
    assert!(n.app_name.is_empty(), "el hueco es lo que dibuja el escudo");
    assert!(!n.actionable());
}
