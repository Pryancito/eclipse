//! `avisosctl`: the orders the bar takes from outside, and the picture of the
//! stack it leaves behind for anyone to read.
//!
//! mako's client talks to its daemon over D-Bus. The bar cannot: it has no
//! event loop for anything but Wayland and a one-second tick, and a session
//! bus is one more thing that has to be up before a notification can be
//! dismissed. So this goes the way the spool already goes — files under
//! `$XDG_RUNTIME_DIR`:
//!
//! ```text
//!   avisosctl dismiss -a ──► <runtime>/lunar/avisos.cmd/<n>   one file per order
//!                              the bar reads it on its tick, applies it, deletes it
//!   avisosctl list       ──◄ <runtime>/lunar/avisos.state     the bar rewrites it
//! ```
//!
//! An order is a line of text and the state is a table of lines, both read
//! here, so the client and the bar cannot disagree about either. Nothing in
//! this module opens a file: it is the grammar, not the plumbing.

use super::{Notification, Urgency};

/// Where the orders are dropped and where the picture is left.
pub const CMD_DIR: &str = "avisos.cmd";
pub const STATE: &str = "avisos.state";

/// Where the orders and the picture live for this session: the same
/// `$XDG_RUNTIME_DIR/lunar` the notification history is in, so a reboot
/// forgets the lot.
pub fn dirs(runtime_dir: Option<&str>) -> (std::path::PathBuf, std::path::PathBuf) {
    let base = match runtime_dir {
        Some(d) if !d.is_empty() => std::path::PathBuf::from(d),
        _ => std::path::PathBuf::from("/run/user/0"),
    };
    let dir = base.join("lunar");
    (dir.join(CMD_DIR), dir.join(STATE))
}

/// The paths for this session.
pub fn session_dirs() -> (std::path::PathBuf, std::path::PathBuf) {
    dirs(std::env::var("XDG_RUNTIME_DIR").ok().as_deref())
}

/// What `mode` is being asked to do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModeOp {
    /// `-s`: these modes and no others.
    pub set: Option<Vec<String>>,
    /// `-a`, `-r`, `-t`.
    pub add: Vec<String>,
    pub remove: Vec<String>,
    pub toggle: Vec<String>,
}

impl ModeOp {
    /// Whether it asks for nothing, which is "tell me the modes".
    pub fn is_query(&self) -> bool {
        self.set.is_none()
            && self.add.is_empty()
            && self.remove.is_empty()
            && self.toggle.is_empty()
    }

    /// Apply it to the modes that are on. The order is mako's: the
    /// replacement first, then what is added, taken away and toggled.
    pub fn apply(&self, modes: &mut Vec<String>) {
        if let Some(set) = &self.set {
            modes.clear();
            for m in set {
                if !modes.contains(m) {
                    modes.push(m.clone());
                }
            }
        }
        for m in &self.add {
            if !modes.contains(m) {
                modes.push(m.clone());
            }
        }
        modes.retain(|m| !self.remove.contains(m));
        for m in &self.toggle {
            match modes.iter().position(|on| on == m) {
                Some(i) => {
                    modes.remove(i);
                }
                None => modes.push(m.clone()),
            }
        }
    }
}

/// One order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cmd {
    Dismiss {
        all: bool,
        group: bool,
        no_history: bool,
        /// The notification to dismiss; `None` is the first one, as in mako.
        id: Option<u32>,
    },
    /// Put the newest dismissed notification back on screen.
    Restore,
    Invoke {
        id: Option<u32>,
        /// `None` is the default action.
        action: Option<String>,
    },
    Mode(ModeOp),
    /// Read the configuration file again.
    Reload,
}

/// The orders that are answered by reading the state file, not by sending
/// anything to the bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Query {
    List,
    History,
    Modes,
}

/// What a command line asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    Send(Cmd),
    Read(Query, bool),
    Help,
}

/// The usage message, which is also the whole of the client's manual.
pub const USAGE: &str = "\
avisosctl — controla los avisos de lunarbar

  avisosctl dismiss [-a|--all] [-g|--group] [-h|--no-history] [-n <id>]
  avisosctl restore
  avisosctl invoke [-n <id>] [acción]
  avisosctl list [-j]
  avisosctl history [-j]
  avisosctl mode [-s <modo>...] [-a <modo>]... [-r <modo>]... [-t <modo>]...
  avisosctl reload
  avisosctl help
";

/// Reads a command line, without the program's own name.
pub fn from_args(args: &[String]) -> Result<Ask, String> {
    let arg = |i: usize| args.get(i).map(String::as_str);
    let Some(verb) = arg(0) else {
        return Ok(Ask::Help);
    };
    let rest = &args[1..];
    let json = rest.iter().any(|a| a == "-j" || a == "--json");
    match verb {
        "help" | "-h" | "--help" => Ok(Ask::Help),
        "list" => Ok(Ask::Read(Query::List, json)),
        "history" => Ok(Ask::Read(Query::History, json)),
        "restore" => Ok(Ask::Send(Cmd::Restore)),
        "reload" => Ok(Ask::Send(Cmd::Reload)),
        "dismiss" => {
            let mut cmd = Cmd::Dismiss {
                all: false,
                group: false,
                no_history: false,
                id: None,
            };
            let Cmd::Dismiss {
                all,
                group,
                no_history,
                id,
            } = &mut cmd
            else {
                unreachable!()
            };
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "-a" | "--all" => *all = true,
                    "-g" | "--group" => *group = true,
                    "-h" | "--no-history" => *no_history = true,
                    "-n" => {
                        *id = Some(number(rest.get(i + 1))?);
                        i += 1;
                    }
                    other => return Err(format!("«{other}» no es una opción de dismiss")),
                }
                i += 1;
            }
            Ok(Ask::Send(cmd))
        }
        "invoke" => {
            let mut id = None;
            let mut action = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "-n" => {
                        id = Some(number(rest.get(i + 1))?);
                        i += 1;
                    }
                    other if action.is_none() && !other.starts_with('-') => {
                        action = Some(other.to_string())
                    }
                    other => return Err(format!("«{other}» no es una opción de invoke")),
                }
                i += 1;
            }
            Ok(Ask::Send(Cmd::Invoke { id, action }))
        }
        "mode" => {
            let mut op = ModeOp::default();
            let mut i = 0;
            while i < rest.len() {
                let flag = rest[i].as_str();
                let value = || {
                    rest.get(i + 1)
                        .cloned()
                        .ok_or_else(|| format!("«{flag}» quiere un modo detrás"))
                };
                match flag {
                    "-s" => {
                        // Every name after -s, which is how mako replaces the
                        // whole list in one go.
                        let names: Vec<String> = rest[i + 1..]
                            .iter()
                            .take_while(|a| !a.starts_with('-'))
                            .cloned()
                            .collect();
                        if names.is_empty() {
                            return Err("«-s» quiere al menos un modo".to_string());
                        }
                        i += names.len();
                        op.set = Some(names);
                    }
                    "-a" => {
                        op.add.push(value()?);
                        i += 1;
                    }
                    "-r" => {
                        op.remove.push(value()?);
                        i += 1;
                    }
                    "-t" => {
                        op.toggle.push(value()?);
                        i += 1;
                    }
                    other => return Err(format!("«{other}» no es una opción de mode")),
                }
                i += 1;
            }
            if op.is_query() {
                return Ok(Ask::Read(Query::Modes, json));
            }
            Ok(Ask::Send(Cmd::Mode(op)))
        }
        other => Err(format!("«{other}» no es una orden de avisosctl")),
    }
}

fn number(arg: Option<&String>) -> Result<u32, String> {
    arg.ok_or_else(|| "«-n» quiere un número detrás".to_string())?
        .parse()
        .map_err(|_| "«-n» quiere un número".to_string())
}

/// One line of text, which is what the bar reads off the order's file.
pub fn encode(cmd: &Cmd) -> String {
    match cmd {
        Cmd::Dismiss {
            all,
            group,
            no_history,
            id,
        } => format!(
            "dismiss all={} group={} no-history={} id={}\n",
            u8::from(*all),
            u8::from(*group),
            u8::from(*no_history),
            id.map(|i| i.to_string()).unwrap_or_default()
        ),
        Cmd::Restore => "restore\n".to_string(),
        Cmd::Invoke { id, action } => format!(
            "invoke id={} action={}\n",
            id.map(|i| i.to_string()).unwrap_or_default(),
            action.clone().unwrap_or_default()
        ),
        Cmd::Reload => "reload\n".to_string(),
        Cmd::Mode(op) => {
            let list = |name: &str, v: &[String]| {
                if v.is_empty() {
                    String::new()
                } else {
                    format!(" {name}={}", v.join(","))
                }
            };
            format!(
                "mode{}{}{}{}\n",
                op.set
                    .as_ref()
                    .map(|s| format!(" set={}", s.join(",")))
                    .unwrap_or_default(),
                list("add", &op.add),
                list("remove", &op.remove),
                list("toggle", &op.toggle),
            )
        }
    }
}

/// Reads an order's file. `None` when it is not one, which is what a file
/// written by something else looks like.
pub fn decode(line: &str) -> Option<Cmd> {
    let line = line.trim();
    let mut words = line.split_whitespace();
    let verb = words.next()?;
    let field = |name: &str| -> Option<String> {
        line.split_whitespace()
            .filter_map(|w| w.split_once('='))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.to_string())
    };
    let yes = |v: Option<String>| v.as_deref() == Some("1");
    let names = |v: Option<String>| -> Vec<String> {
        v.filter(|s| !s.is_empty())
            .map(|s| s.split(',').map(str::to_string).collect())
            .unwrap_or_default()
    };
    Some(match verb {
        "dismiss" => Cmd::Dismiss {
            all: yes(field("all")),
            group: yes(field("group")),
            no_history: yes(field("no-history")),
            id: field("id").and_then(|v| v.parse().ok()),
        },
        "restore" => Cmd::Restore,
        "reload" => Cmd::Reload,
        "invoke" => Cmd::Invoke {
            id: field("id").and_then(|v| v.parse().ok()),
            action: field("action").filter(|a| !a.is_empty()),
        },
        "mode" => Cmd::Mode(ModeOp {
            set: field("set").map(|s| {
                s.split(',')
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .collect()
            }),
            add: names(field("add")),
            remove: names(field("remove")),
            toggle: names(field("toggle")),
        }),
        _ => return None,
    })
}

// ── the picture of the stack ─────────────────────────────────────────────────

/// One notification as `avisosctl list` shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shown {
    pub id: u32,
    pub app: String,
    pub summary: String,
    pub body: String,
    pub urgency: Urgency,
    /// Whether it is on screen, or waiting behind `max-visible`, a group or
    /// a mode.
    pub visible: bool,
    /// How many notifications are in its group, 1 when it is alone.
    pub group: usize,
    /// `(key, label)` of each button, which is what `invoke` names.
    pub actions: Vec<(String, String)>,
}

impl Shown {
    pub fn of(n: &Notification, visible: bool, group: usize) -> Shown {
        Shown {
            id: n.id,
            app: n.app_name.clone(),
            summary: n.summary.clone(),
            body: n.body.clone(),
            urgency: n.urgency,
            visible,
            group,
            actions: n
                .actions
                .iter()
                .map(|b| (b.key.clone(), b.label.clone()))
                .collect(),
        }
    }
}

/// What the bar leaves in the state file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub modes: Vec<String>,
    pub notes: Vec<Shown>,
}

/// No tab (the separator) and no newline (the record).
fn field_text(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The state file: one `modes` line and one `note` line per notification.
pub fn encode_state(s: &Snapshot) -> String {
    let mut out = format!("modes\t{}\n", s.modes.join(","));
    for n in &s.notes {
        let actions = n
            .actions
            .iter()
            .map(|(k, l)| format!("{}={}", field_text(k), field_text(l).replace(',', " ")))
            .collect::<Vec<_>>()
            .join(",");
        out += &format!(
            "note\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            n.id,
            n.urgency.as_str(),
            u8::from(n.visible),
            n.group,
            field_text(&n.app),
            field_text(&n.summary),
            // The body is last: it is the one field that may hold anything.
            field_text(&n.body),
        );
        if !actions.is_empty() {
            out += &format!("actions\t{}\t{actions}\n", n.id);
        }
    }
    out
}

/// Reads a state file. A line that does not parse is skipped, not the file:
/// the bar may be writing it while this reads.
pub fn decode_state(text: &str) -> Snapshot {
    let mut s = Snapshot::default();
    for line in text.lines() {
        let mut f = line.split('\t');
        match f.next() {
            Some("modes") => {
                s.modes = f
                    .next()
                    .unwrap_or("")
                    .split(',')
                    .filter(|m| !m.is_empty())
                    .map(str::to_string)
                    .collect()
            }
            Some("note") => {
                let fields: Vec<&str> = f.collect();
                let [id, urgency, visible, group, app, summary, body] = fields[..] else {
                    continue;
                };
                let Ok(id) = id.parse() else { continue };
                s.notes.push(Shown {
                    id,
                    app: app.to_string(),
                    summary: summary.to_string(),
                    body: body.to_string(),
                    urgency: Urgency::parse(urgency).unwrap_or_default(),
                    visible: visible == "1",
                    group: group.parse().unwrap_or(1),
                    actions: Vec::new(),
                });
            }
            Some("actions") => {
                let fields: Vec<&str> = f.collect();
                let [id, list] = fields[..] else { continue };
                let Ok(id): Result<u32, _> = id.parse() else {
                    continue;
                };
                if let Some(note) = s.notes.iter_mut().find(|n| n.id == id) {
                    note.actions = list
                        .split(',')
                        .filter_map(|a| a.split_once('='))
                        .map(|(k, l)| (k.to_string(), l.to_string()))
                        .collect();
                }
            }
            _ => {}
        }
    }
    s
}

// ── what the client prints ───────────────────────────────────────────────────

/// A string inside JSON.
pub fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `avisosctl list -j`, which is the shape `makoctl list -j` has.
pub fn to_json(notes: &[Shown]) -> String {
    let mut out = String::from("{\"data\":[[");
    for (i, n) in notes.iter().enumerate() {
        if i > 0 {
            out += ",";
        }
        let actions = n
            .actions
            .iter()
            .map(|(k, l)| format!("{}:{}", json_string(k), json_string(l)))
            .collect::<Vec<_>>()
            .join(",");
        out += &format!(
            "{{\"id\":{},\"app-name\":{},\"summary\":{},\"body\":{},\"urgency\":{},\
             \"visible\":{},\"group\":{},\"actions\":{{{actions}}}}}",
            n.id,
            json_string(&n.app),
            json_string(&n.summary),
            json_string(&n.body),
            json_string(n.urgency.as_str()),
            n.visible,
            n.group,
        );
    }
    out += "]]}\n";
    out
}

/// `avisosctl list` without `-j`: one notification per line, in the shape a
/// person reads and `grep` cuts.
pub fn to_text(notes: &[Shown]) -> String {
    if notes.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for n in notes {
        let who = if n.app.is_empty() { "hunter" } else { &n.app };
        let mark = if n.visible { ' ' } else { '·' };
        let group = if n.group > 1 {
            format!(" ({})", n.group)
        } else {
            String::new()
        };
        out += &format!(
            "{mark}{:>6}  {:<10} {}{group}",
            n.id,
            crop(who, 10),
            n.summary
        );
        if !n.body.is_empty() {
            out += &format!(" — {}", n.body.replace('\n', " "));
        }
        if !n.actions.is_empty() {
            let keys: Vec<&str> = n.actions.iter().map(|(k, _)| k.as_str()).collect();
            out += &format!("  [{}]", keys.join(" "));
        }
        out.push('\n');
    }
    out
}

fn crop(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    s.chars().take(n.saturating_sub(1)).chain(['…']).collect()
}

#[cfg(test)]
#[path = "ctl_tests.rs"]
mod tests;
