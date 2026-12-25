//! `avisosctl` — the control client of AVISOS, lunarbar's notifier.
//!
//! What `makoctl`(1) is to mako, this is to the bar: dismiss a notification
//! or all of them, put the last one back, press one of its buttons, list
//! what is on screen, read the history, turn a mode on and off, and make the
//! bar read its configuration again.
//!
//! ```text
//! avisosctl dismiss -a            # quita todas
//! avisosctl mode -t no-molestar   # enciende o apaga «no molestar»
//! avisosctl list -j               # lo que hay, en JSON
//! ```
//!
//! It talks to the bar through files under `$XDG_RUNTIME_DIR/lunar`, not a
//! bus: an order is a file in `avisos.cmd/` that the bar reads on its next
//! tick, and `list`, `history` and `mode` are read straight off the picture
//! the bar leaves in `avisos.state`. The grammar of both is
//! `lunarbar::avisos::ctl`, which is also where the tests are: this file is
//! the plumbing, and there is as little of it as the job allows.
//!
//! Exit status: 0 when the order was left or the question answered, 1 when
//! the command line was not understood, and 2 when the bar is not running
//! (or has not written its state yet), so a script can tell the two apart.

use std::io::Write;

use lunarbar::avisos::ctl::{self, Ask, Cmd, Query};
use lunarbar::notes;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let ask = match ctl::from_args(&args) {
        Ok(ask) => ask,
        Err(e) => {
            eprintln!("avisosctl: {e}");
            eprint!("{}", ctl::USAGE);
            std::process::exit(1);
        }
    };
    let code = match ask {
        Ask::Help => {
            print!("{}", ctl::USAGE);
            0
        }
        Ask::Send(cmd) => send(&cmd),
        Ask::Read(query, json) => read(query, json),
    };
    std::process::exit(code);
}

/// Leave the order where the bar will find it, under a dot-name renamed into
/// place so the bar never reads half of one.
fn send(cmd: &Cmd) -> i32 {
    let (dir, state) = ctl::session_dirs();
    if !state.exists() {
        eprintln!(
            "avisosctl: lunarbar no está escuchando ({})",
            state.display()
        );
        return 2;
    }
    use std::os::unix::fs::DirBuilderExt;
    if let Err(e) = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
    {
        eprintln!("avisosctl: {}: {e}", dir.display());
        return 2;
    }
    // The name orders the queue: the bar applies them oldest first.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let name = format!("{stamp:032}-{}", std::process::id());
    let tmp = dir.join(format!(".{name}"));
    let Ok(mut f) = std::fs::File::create(&tmp) else {
        eprintln!("avisosctl: no se puede escribir en {}", dir.display());
        return 2;
    };
    if f.write_all(ctl::encode(cmd).as_bytes()).is_err()
        || std::fs::rename(&tmp, dir.join(&name)).is_err()
    {
        let _ = std::fs::remove_file(&tmp);
        eprintln!("avisosctl: no se puede escribir en {}", dir.display());
        return 2;
    }
    0
}

/// Answer out of the picture the bar leaves behind.
fn read(query: Query, json: bool) -> i32 {
    let (_, path) = ctl::session_dirs();
    let Ok(text) = std::fs::read_to_string(&path) else {
        eprintln!(
            "avisosctl: lunarbar no está escuchando ({})",
            path.display()
        );
        return 2;
    };
    let state = ctl::decode_state(&text);
    match query {
        Query::List => print(&state.notes, json),
        Query::Modes => {
            if json {
                let names: Vec<String> = state.modes.iter().map(|m| ctl::json_string(m)).collect();
                println!("{{\"data\":[[{}]]}}", names.join(","));
            } else {
                for m in &state.modes {
                    println!("{m}");
                }
            }
        }
        Query::History => {
            // The history is the bar's own file, the one `lunarnotes` shows.
            let (notes_path, _) = notes::session_paths();
            let shown: Vec<ctl::Shown> = notes::load(&notes_path)
                .iter()
                .enumerate()
                .map(|(i, e)| ctl::Shown {
                    id: i as u32,
                    app: e.app.clone(),
                    summary: e.title.clone(),
                    body: e.body.clone(),
                    urgency: severity_urgency(&e.severity),
                    visible: false,
                    group: 1,
                    actions: Vec::new(),
                })
                .collect();
            print(&shown, json);
        }
    }
    0
}

fn print(notes: &[ctl::Shown], json: bool) {
    if json {
        print!("{}", ctl::to_json(notes));
    } else {
        print!("{}", ctl::to_text(notes));
    }
}

/// The history file speaks in severities; the client speaks in urgencies.
fn severity_urgency(severity: &str) -> lunarbar::avisos::Urgency {
    lunarbar::avisos::alerta::urgency_of(
        lunarbar::hunter_notify::Severity::parse(severity).unwrap_or_default(),
    )
}
