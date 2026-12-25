//! `avisosctl` end to end: the client against a runtime directory of its
//! own, with no bar running.
//!
//! What the unit tests cannot cover is the plumbing — where the order lands,
//! what the client does when nobody is listening, and that the bar's side
//! can read back what the client wrote. That is this file, and it runs the
//! real binary.

use std::path::{Path, PathBuf};
use std::process::Command;

use lunarbar::avisos::ctl::{self, Cmd, ModeOp, Shown, Snapshot};
use lunarbar::avisos::{Notification, Urgency};

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("avisosctl-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("lunar")).unwrap();
    d
}

fn run(runtime: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_avisosctl"))
        .args(args)
        .env("XDG_RUNTIME_DIR", runtime)
        .output()
        .expect("avisosctl no arranca");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

/// The picture a running bar would have left.
fn state(runtime: &Path, s: &Snapshot) {
    let (_, path) = ctl::dirs(runtime.to_str());
    std::fs::write(path, ctl::encode_state(s)).unwrap();
}

fn note(id: u32, app: &str, summary: &str) -> Notification {
    Notification {
        id,
        app_name: app.into(),
        summary: summary.into(),
        urgency: Urgency::Normal,
        ..Notification::default()
    }
}

/// The orders waiting in the directory, oldest first, as the bar reads them.
fn pending(runtime: &Path) -> Vec<Cmd> {
    let (dir, _) = ctl::dirs(runtime.to_str());
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .filter_map(|t| ctl::decode(&t))
        .collect()
}

#[test]
fn an_order_lands_where_the_bar_reads_it_and_in_the_order_it_was_given() {
    let dir = scratch("send");
    state(&dir, &Snapshot::default());
    assert_eq!(run(&dir, &["dismiss", "-a"]).0, 0);
    assert_eq!(run(&dir, &["mode", "-t", "no-molestar"]).0, 0);
    assert_eq!(run(&dir, &["reload"]).0, 0);
    assert_eq!(
        pending(&dir),
        [
            Cmd::Dismiss {
                all: true,
                group: false,
                no_history: false,
                id: None
            },
            Cmd::Mode(ModeOp {
                toggle: vec!["no-molestar".into()],
                ..ModeOp::default()
            }),
            Cmd::Reload,
        ]
    );
    // Nothing is left half-written: no dot-file behind.
    let (cmds, _) = ctl::dirs(dir.to_str());
    assert!(std::fs::read_dir(cmds)
        .unwrap()
        .flatten()
        .all(|e| !e.file_name().to_string_lossy().starts_with('.')));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn with_no_bar_listening_it_says_so_and_leaves_nothing_behind() {
    let dir = scratch("nobody");
    for args in [
        vec!["dismiss"],
        vec!["restore"],
        vec!["list"],
        vec!["history"],
        vec!["mode"],
    ] {
        let (code, out, err) = run(&dir, &args);
        assert_eq!(code, 2, "{args:?}: {out} {err}");
        assert!(err.contains("no está escuchando"), "{args:?}: {err}");
    }
    let (cmds, _) = ctl::dirs(dir.to_str());
    assert!(!cmds.exists(), "no se crea el buzón si no hay nadie");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_command_line_that_is_not_understood_is_a_one_and_a_usage() {
    let dir = scratch("usage");
    state(&dir, &Snapshot::default());
    let (code, _, err) = run(&dir, &["explota"]);
    assert_eq!(code, 1);
    assert!(err.contains("avisosctl dismiss"), "{err}");
    assert!(pending(&dir).is_empty(), "una orden mala no se envía");
    // And `help` is a zero with the same text on the output.
    let (code, out, _) = run(&dir, &["help"]);
    assert_eq!(code, 0);
    assert!(out.contains("avisosctl mode"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn list_reads_the_picture_the_bar_left() {
    let dir = scratch("list");
    state(
        &dir,
        &Snapshot {
            modes: vec!["no-molestar".into()],
            notes: vec![
                Shown::of(&note(7, "firefox", "Descarga"), true, 1),
                Shown::of(&note(8, "", "Malware"), false, 1),
            ],
        },
    );
    let (code, out, _) = run(&dir, &["list"]);
    assert_eq!(code, 0);
    assert!(out.contains("firefox") && out.contains("Descarga"), "{out}");
    assert!(out.contains("hunter"), "{out}");
    let (_, json, _) = run(&dir, &["list", "-j"]);
    assert!(json.starts_with("{\"data\":[["), "{json}");
    assert!(json.contains("\"id\":7"), "{json}");
    // `mode` with no option is the question, not an order.
    let (_, out, _) = run(&dir, &["mode"]);
    assert_eq!(out.trim(), "no-molestar");
    assert!(pending(&dir).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn history_is_read_off_the_bars_own_file() {
    let dir = scratch("history");
    state(&dir, &Snapshot::default());
    let (notes_path, _) = lunarbar::notes::paths(dir.to_str());
    lunarbar::notes::record(
        &notes_path,
        &lunarbar::notes::Entry {
            when: 10,
            severity: "crit".into(),
            app: "Firefox".into(),
            title: "Descarga".into(),
            body: "informe.pdf".into(),
        },
    )
    .unwrap();
    let (code, out, _) = run(&dir, &["history"]);
    assert_eq!(code, 0);
    assert!(
        out.contains("Descarga") && out.contains("informe.pdf"),
        "{out}"
    );
    let (_, json, _) = run(&dir, &["history", "-j"]);
    assert!(json.contains("\"urgency\":\"critical\""), "{json}");
    let _ = std::fs::remove_dir_all(&dir);
}
