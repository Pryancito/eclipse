//! lunarmon — the system monitor: what is running and what it costs, and the
//! services eclipse-init supervises.
//!
//! **Procesos**: the CPU of each core, memory, network and disk throughput
//! (`/proc/diskstats`), then every process with its CPU share, memory,
//! threads and CPU time. The ones with a window (the bar's map of them,
//! `$XDG_RUNTIME_DIR/lunar/desktops`) are listed first, under APLICACIONES.
//! Typing filters by name, command or PID; a click on a column sorts by it.
//! Supr (or TERMINAR) sends SIGTERM, Shift+Supr (or MATAR) SIGKILL.
//!
//! **Servicios**: eclipse-init's state file (`/run/eclipse-init/services`)
//! with each service's state, PID and starts, the detail and the end of its
//! log for the one selected, and INICIAR / REINICIAR / PARAR, which become a
//! request to init (`lunarbar::sysmon::request`). A stop lasts this boot.
//!
//! Ending something the desktop stands on (labwc, the bar, seatd, D-Bus)
//! asks for the same press again within four seconds.
//!
//! **Servidores**: the microkernel's servers, the services that drive a
//! device the kernel left to userspace (`udriver=` on its command line):
//! the program, the device, what the system got from it (`eth0`, `vdb`, or
//! the address of a stack of its own), its driver's PID and how many times
//! it was started again, by init and, under a stack, by the stack
//! (`lunarbar::servers`). The same three buttons act on its service.
//!
//! An ordinary xdg-shell window with a server-side frame, refreshed every
//! second. Tab goes round the three lists, Esc clears the filter or
//! closes. `--dump PATH:WxH[:servicios|:servidores]` renders a made-up
//! machine.

use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd};
use std::path::Path;
use std::time::{Duration, Instant};

use lunarbar::draw::{Canvas, Rgb, GLYPH_H, GLYPH_W};
use lunarbar::eshell::sesion::{self, Suceso};
use lunarbar::fill_guard;
use lunarbar::glass::{self, ink};
use lunarbar::i18n::{Key, Lang};
use lunarbar::keys::{
    key_char, KEY_BACKSPACE_WL, KEY_DOWN_WL, KEY_ESC_WL, KEY_HOME_WL, KEY_PGDN_WL, KEY_PGUP_WL,
    KEY_TAB_WL, KEY_UP_WL,
};
use lunarbar::proc::{self as lproc, map_shm_pool};
use lunarbar::servers::{self, Gives, Said, Server};
use lunarbar::sysinfo;
use lunarbar::sysmon::{self, Mem, ProcStat, Svc, Verb};
use wayland_client::{
    protocol::{
        wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    },
    Connection, Dispatch, QueueHandle, WEnum,
};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
    zxdg_toplevel_decoration_v1::{self, ZxdgToplevelDecorationV1},
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

// ── look ─────────────────────────────────────────────────────────────────────

const DEFAULT_W: u32 = 1180;
const DEFAULT_H: u32 = 760;
const MIN_W: i32 = 800;
const MIN_H: i32 = 560;
const PAD: i32 = 16;
const HEAD_H: i32 = 48;
const STRIP_H: i32 = 120;
const SEARCH_H: i32 = 44;
const COLS_H: i32 = 28;
const ROW_H: i32 = 28;
const FOOT_H: i32 = 56;
const BTN_W: i32 = 120;
const BTN_H: i32 = 32;
const TAB_W: i32 = 120;
const TAB_H: i32 = 28;
const BAR_H: i32 = 8;
const LOG_LINES: usize = 14;
const MAX_FILTER: usize = 32;

/// What the desktop stands on: ending it asks twice.
const CRITICAL: &[&str] = &[
    "labwc",
    "lunarbar",
    "seatd",
    "dbus-daemon",
    "dbus",
    "dbus-system",
    "eclipse-init",
    "Xorg",
    "xorg",
];

// ── what is shown ────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Procs,
    Svcs,
    Servers,
    /// The kernel heap, from `/proc/kheap`.
    Heap,
    /// Who came in by eshell: the sessions open now and the record.
    Accesos,
}

impl Tab {
    const ALL: [Tab; 5] = [Tab::Procs, Tab::Svcs, Tab::Servers, Tab::Heap, Tab::Accesos];

    fn next(self) -> Tab {
        match self {
            Tab::Procs => Tab::Svcs,
            Tab::Svcs => Tab::Servers,
            Tab::Servers => Tab::Heap,
            Tab::Heap => Tab::Accesos,
            Tab::Accesos => Tab::Procs,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sort {
    Pid,
    Name,
    Cpu,
    Mem,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Row {
    pid: i32,
    name: String,
    cmd: String,
    cpu: f32,
    mem_kib: u64,
    threads: u32,
    state: char,
    ticks: u64,
    /// The window's title, for a process that has one.
    window: Option<String>,
}

/// One line of the process list as drawn.
#[derive(Clone, Debug, PartialEq)]
enum Item {
    Section(&'static str),
    Proc(usize),
}

/// A press that is waiting for its second one.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Pending {
    Signal(i32, bool),
    Service(String, Verb),
}

#[derive(Clone, Debug, Default)]
struct Machine {
    cores: Vec<f32>,
    mem: Mem,
    net_down: f64,
    net_up: f64,
    iface: String,
    addr: String,
    disk_read: f64,
    disk_write: f64,
    disk_name: String,
    root_pct: Option<u32>,
    uptime: String,
    load: String,
}

/// The previous sample, for rates.
#[derive(Default)]
struct Prev {
    at: Option<Instant>,
    ticks: HashMap<i32, u64>,
    cpus: Vec<(u64, u64)>,
    disk: (u64, u64),
    net: (u64, u64),
}

struct Mon {
    /// Spanish unless the desktop says English; the tests keep Spanish.
    lang: Lang,
    tab: Tab,
    m: Machine,
    rows: Vec<Row>,
    svcs: Vec<Svc>,
    servers: Vec<Server>,
    kheap: sysmon::Kheap,
    /// `(used, total)` of the kernel heap at each sample, oldest first.
    kheap_hist: std::collections::VecDeque<(u64, u64)>,
    log: Vec<String>,
    /// eshell: the sessions open now, and the record's last lines.
    abiertas: Vec<Suceso>,
    accesos: Vec<Suceso>,
    sort: Sort,
    filter: String,
    /// The process selected, by PID, so a refresh does not move it.
    sel_pid: Option<i32>,
    sel_svc: usize,
    sel_srv: usize,
    top: usize,
    status: String,
    bad: bool,
    pending: Option<(Pending, Instant)>,
    now_wall: u64,
}

impl Mon {
    fn new() -> Self {
        Mon {
            lang: Lang::Es,
            tab: Tab::Procs,
            m: Machine::default(),
            rows: Vec::new(),
            svcs: Vec::new(),
            servers: Vec::new(),
            kheap: sysmon::Kheap::default(),
            kheap_hist: std::collections::VecDeque::new(),
            log: Vec::new(),
            abiertas: Vec::new(),
            accesos: Vec::new(),
            sort: Sort::Cpu,
            filter: String::new(),
            sel_pid: None,
            sel_svc: 0,
            sel_srv: 0,
            top: 0,
            status: String::new(),
            bad: false,
            pending: None,
            now_wall: 0,
        }
    }

    /// The process list as drawn: applications first, then the rest, each
    /// sorted, both filtered.
    fn items(&self) -> Vec<Item> {
        let f = self.filter.to_lowercase();
        let keep = |r: &Row| {
            f.is_empty()
                || r.name.to_lowercase().contains(&f)
                || r.cmd.to_lowercase().contains(&f)
                || r.pid.to_string() == f
        };
        let mut apps: Vec<usize> = Vec::new();
        let mut sys: Vec<usize> = Vec::new();
        for (i, r) in self.rows.iter().enumerate() {
            if keep(r) {
                if r.window.is_some() {
                    apps.push(i);
                } else {
                    sys.push(i);
                }
            }
        }
        let key = |i: &usize| {
            let r = &self.rows[*i];
            r.pid
        };
        let sort = |v: &mut Vec<usize>| match self.sort {
            Sort::Pid => v.sort_by_key(key),
            Sort::Name => v.sort_by(|a, b| {
                self.rows[*a]
                    .name
                    .to_lowercase()
                    .cmp(&self.rows[*b].name.to_lowercase())
            }),
            Sort::Cpu => v.sort_by(|a, b| {
                self.rows[*b]
                    .cpu
                    .total_cmp(&self.rows[*a].cpu)
                    .then(self.rows[*b].ticks.cmp(&self.rows[*a].ticks))
            }),
            Sort::Mem => v.sort_by(|a, b| self.rows[*b].mem_kib.cmp(&self.rows[*a].mem_kib)),
        };
        sort(&mut apps);
        sort(&mut sys);
        let mut out = Vec::new();
        if !apps.is_empty() {
            out.push(Item::Section(
                self.lang.s(Key::mon_applications_with_a_window),
            ));
            out.extend(apps.into_iter().map(Item::Proc));
        }
        if !sys.is_empty() {
            out.push(Item::Section(self.lang.s(Key::mon_system)));
            out.extend(sys.into_iter().map(Item::Proc));
        }
        out
    }

    fn selected_row(&self) -> Option<&Row> {
        let pid = self.sel_pid?;
        self.rows.iter().find(|r| r.pid == pid)
    }

    /// The processes the list shows, in order: what ↑/↓ walk.
    fn shown_pids(&self) -> Vec<i32> {
        self.items()
            .iter()
            .filter_map(|it| match it {
                Item::Proc(i) => Some(self.rows[*i].pid),
                _ => None,
            })
            .collect()
    }

    fn move_sel(&mut self, delta: i32, rows_visible: usize) {
        match self.tab {
            Tab::Procs => {
                let pids = self.shown_pids();
                if pids.is_empty() {
                    return;
                }
                let at = self.sel_pid.and_then(|p| pids.iter().position(|x| *x == p));
                let next = match at {
                    None => 0,
                    Some(a) => (a as i32 + delta).clamp(0, pids.len() as i32 - 1) as usize,
                };
                self.sel_pid = Some(pids[next]);
                self.keep_visible(rows_visible);
            }
            Tab::Svcs => {
                if !self.svcs.is_empty() {
                    self.sel_svc =
                        (self.sel_svc as i32 + delta).clamp(0, self.svcs.len() as i32 - 1) as usize;
                    self.reload_log();
                }
            }
            Tab::Servers => {
                if !self.servers.is_empty() {
                    self.sel_srv = (self.sel_srv as i32 + delta)
                        .clamp(0, self.servers.len() as i32 - 1)
                        as usize;
                    self.reload_log();
                }
            }
            Tab::Heap | Tab::Accesos => {}
        }
    }

    /// The service the buttons and the log are about: the one selected, or
    /// on SERVIDORES the selected server's.
    fn chosen_svc(&self) -> Option<&Svc> {
        match self.tab {
            Tab::Servers => {
                let name = &self.servers.get(self.sel_srv)?.service;
                self.svcs.iter().find(|s| &s.name == name)
            }
            _ => self.svcs.get(self.sel_svc),
        }
    }

    /// Scroll so the selected process is on screen.
    fn keep_visible(&mut self, n: usize) {
        let items = self.items();
        let Some(pos) = items
            .iter()
            .position(|it| matches!(it, Item::Proc(i) if Some(self.rows[*i].pid) == self.sel_pid))
        else {
            return;
        };
        if pos < self.top {
            self.top = pos.saturating_sub(1);
        } else if pos >= self.top + n {
            self.top = pos + 1 - n;
        }
    }

    fn scroll(&mut self, delta: i32, n: usize) {
        let max = self.items().len().saturating_sub(n);
        self.top = (self.top as i32 + delta).clamp(0, max as i32) as usize;
    }

    fn reload_log(&mut self) {
        self.log = self
            .chosen_svc()
            .and_then(|s| s.log.clone())
            .map(|p| sysmon::log_tail(Path::new(&p), LOG_LINES))
            .unwrap_or_default();
    }

    /// Ask for `what`; a critical target needs it asked twice within four
    /// seconds. `act` does it, passed in so the tests do nothing real.
    fn confirm_then(
        &mut self,
        what: Pending,
        critical: bool,
        act: &mut dyn FnMut(&Pending) -> std::io::Result<()>,
    ) {
        let fresh = self
            .pending
            .as_ref()
            .is_some_and(|(p, at)| *p == what && at.elapsed() < Duration::from_secs(4));
        if critical && !fresh {
            let who = target_name(self, &what);
            self.status = format!("{who} {}", self.lang.s(Key::mon_part_of_the_desktop));
            self.bad = true;
            self.pending = Some((what, Instant::now()));
            return;
        }
        self.pending = None;
        match act(&what) {
            Ok(()) => {
                self.status = done_text(self, &what);
                self.bad = false;
            }
            Err(e) => {
                self.status = format!("{}: {e}", self.lang.s(Key::mon_could_not));
                self.bad = true;
            }
        }
    }

    fn signal_selected(
        &mut self,
        kill: bool,
        act: &mut dyn FnMut(&Pending) -> std::io::Result<()>,
    ) {
        let Some(r) = self.selected_row().cloned() else {
            self.status = self.lang.s(Key::mon_pick_a_process_from_the_list).into();
            self.bad = true;
            return;
        };
        if r.pid == 1 {
            self.status = self.lang.s(Key::mon_eclipse_init_is_not_ended_here).into();
            self.bad = true;
            return;
        }
        let critical = CRITICAL.contains(&r.name.as_str());
        self.confirm_then(Pending::Signal(r.pid, kill), critical, act);
    }

    fn service_verb(&mut self, verb: Verb, act: &mut dyn FnMut(&Pending) -> std::io::Result<()>) {
        let Some(s) = self.chosen_svc().cloned() else {
            return;
        };
        if s.kind != "respawn" {
            self.status = format!("{} {}", s.name, self.lang.s(Key::mon_runs_once_at_boot));
            self.bad = true;
            return;
        }
        // Stopping or restarting what the desktop stands on asks twice;
        // starting it does not.
        let critical = verb != Verb::Start && CRITICAL.contains(&s.name.as_str());
        self.confirm_then(Pending::Service(s.name.clone(), verb), critical, act);
    }

    // ── sampling ──

    /// Fold one sample of the machine in. Texts, not paths, so a test and the
    /// dump can feed it a machine of their own.
    #[allow(clippy::too_many_arguments)]
    fn sample(
        &mut self,
        prev: &mut Prev,
        now: Instant,
        stat: &str,
        meminfo: &str,
        netdev: &str,
        diskstats: &str,
        procs: Vec<(ProcStat, String)>,
        windows: &[(String, String)],
        services: &str,
    ) {
        let dt = prev
            .at
            .map(|t| now.saturating_duration_since(t).as_secs_f64())
            .unwrap_or(0.0);
        let cpus = sysmon::parse_cpus(stat);
        self.m.cores = if prev.cpus.len() == cpus.len() {
            sysmon::core_load(&prev.cpus, &cpus)
        } else {
            vec![0.0; cpus.len()]
        };
        let ncpu = cpus.len().max(1);
        prev.cpus = cpus;
        self.m.mem = sysmon::parse_meminfo(meminfo);

        let net = sysinfo::net_totals_from(netdev);
        let disks = sysmon::parse_diskstats(diskstats);
        let disk = disks.iter().fold((0, 0), |a, d| (a.0 + d.1, a.1 + d.2));
        if dt > 0.0 {
            self.m.net_down = net.0.saturating_sub(prev.net.0) as f64 / dt;
            self.m.net_up = net.1.saturating_sub(prev.net.1) as f64 / dt;
            self.m.disk_read = disk.0.saturating_sub(prev.disk.0) as f64 * 512.0 / dt;
            self.m.disk_write = disk.1.saturating_sub(prev.disk.1) as f64 * 512.0 / dt;
        }
        prev.net = net;
        prev.disk = disk;
        self.m.disk_name = match disks.len() {
            0 => String::new(),
            1 => disks[0].0.clone(),
            n => format!("{} {}", n, self.lang.s(Key::mon_disks)),
        };

        let mut ticks = HashMap::with_capacity(procs.len());
        self.rows = procs
            .into_iter()
            .map(|(p, cmd)| {
                let d = prev
                    .ticks
                    .get(&p.pid)
                    .map(|t| p.ticks.saturating_sub(*t))
                    .unwrap_or(0);
                ticks.insert(p.pid, p.ticks);
                let window = windows
                    .iter()
                    .find(|(a, _)| sysmon::app_matches(a, &p.comm))
                    .map(|(_, t)| t.clone());
                Row {
                    pid: p.pid,
                    name: p.comm,
                    cmd,
                    cpu: if dt > 0.0 {
                        sysmon::cpu_share(d, dt, ncpu)
                    } else {
                        0.0
                    },
                    mem_kib: p.rss * sysmon::PAGE_KIB,
                    threads: p.threads,
                    state: p.state,
                    ticks: p.ticks,
                    window,
                }
            })
            .collect();
        prev.ticks = ticks;
        prev.at = Some(now);
        if self
            .sel_pid
            .is_some_and(|p| !self.rows.iter().any(|r| r.pid == p))
        {
            self.sel_pid = None;
        }

        let name = self.svcs.get(self.sel_svc).map(|s| s.name.clone());
        self.svcs = sysmon::parse_services(services);
        if let Some(n) = name {
            self.sel_svc = self.svcs.iter().position(|s| s.name == n).unwrap_or(0);
        }
        self.sel_svc = self.sel_svc.min(self.svcs.len().saturating_sub(1));
    }

    /// Put the servers together from the services just read, what the
    /// servers said of themselves and what the kernel shows. A server's
    /// file counts while its PID is among the processes just read.
    fn fold_servers(&mut self, said: &[Said], kernel: &servers::Kernel) {
        let name = self.servers.get(self.sel_srv).map(|s| s.service.clone());
        let rows = &self.rows;
        self.servers = servers::servers(&self.svcs, said, kernel, &|pid| {
            rows.iter().any(|r| r.pid == pid)
        });
        if let Some(n) = name {
            self.sel_srv = self
                .servers
                .iter()
                .position(|s| s.service == n)
                .unwrap_or(0);
        }
        self.sel_srv = self.sel_srv.min(self.servers.len().saturating_sub(1));
    }

    fn sample_live(&mut self, prev: &mut Prev) {
        let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
        let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run/user/0".into());
        let windows = sysmon::parse_windows(&read(&format!("{dir}/lunar/desktops")));
        self.sample(
            prev,
            Instant::now(),
            &read("/proc/stat"),
            &read("/proc/meminfo"),
            &read("/proc/net/dev"),
            &read("/proc/diskstats"),
            sysmon::processes(Path::new("/proc")),
            &windows,
            &read(sysmon::SERVICES_FILE),
        );
        self.fold_servers(
            &servers::read_dir(Path::new(servers::DIR)),
            &servers::Kernel::read(),
        );
        self.fold_kheap(sysmon::parse_kheap(&read("/proc/kheap")));
        self.read_accesos(Path::new(sesion::REGISTRO), Path::new(sesion::SESIONES));
        self.m.root_pct = sysinfo::disk_root_percent();
        self.m.uptime = read("/proc/uptime")
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .map(|s| sysmon::fmt_secs(s as u64))
            .unwrap_or_default();
        self.m.load = self.lang.decimals(
            read("/proc/loadavg")
                .split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" "),
        );
        let (iface, addr) = first_iface();
        self.m.iface = iface;
        self.m.addr = addr;
        self.now_wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.reload_log();
    }
}

/// Lines of the eshell record read back.
const ACCESOS_LINES: usize = 200;

impl Mon {
    /// The eshell record's last lines, and one file per open session.
    fn read_accesos(&mut self, registro: &Path, sesiones: &Path) {
        self.accesos = sesion::lee_registro(&sysmon::log_tail(registro, ACCESOS_LINES).join("\n"));
        let mut abiertas: Vec<Suceso> = std::fs::read_dir(sesiones)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| std::fs::read_to_string(e.path()).ok())
            .flat_map(|t| sesion::lee_registro(&t))
            .collect();
        abiertas.sort_by_key(|s| s.cuando);
        self.abiertas = abiertas;
    }
}

/// Samples of the heap history kept: two minutes at one a second.
const KHEAP_HIST: usize = 120;

impl Mon {
    fn fold_kheap(&mut self, k: sysmon::Kheap) {
        if !k.is_empty() {
            self.kheap_hist.push_back((k.used, k.total));
            while self.kheap_hist.len() > KHEAP_HIST {
                self.kheap_hist.pop_front();
            }
        }
        self.kheap = k;
    }
}

fn target_name(m: &Mon, p: &Pending) -> String {
    match p {
        Pending::Signal(pid, _) => m
            .rows
            .iter()
            .find(|r| r.pid == *pid)
            .map(|r| r.name.clone())
            .unwrap_or(pid.to_string()),
        Pending::Service(n, _) => n.clone(),
    }
}

fn done_text(m: &Mon, p: &Pending) -> String {
    let who = target_name(m, p);
    let l = m.lang;
    match p {
        Pending::Signal(pid, false) => format!("{who} ({pid}): {}", l.s(Key::mon_asked_to_end)),
        Pending::Signal(pid, true) => format!("{who} ({pid}): {}", l.s(Key::mon_killed)),
        Pending::Service(_, Verb::Start) => {
            format!("{who}: {}", l.s(Key::mon_eclipse_init_asked_to_start_it))
        }
        Pending::Service(_, Verb::Stop) => {
            format!("{who}: {}", l.s(Key::mon_stopped_until_next_boot))
        }
        Pending::Service(_, Verb::Restart) => format!("{who}: {}", l.s(Key::mon_restarting)),
    }
}

fn act_for_real(p: &Pending) -> std::io::Result<()> {
    match p {
        Pending::Signal(pid, kill) => sysmon::signal(*pid, *kill),
        Pending::Service(name, verb) => sysmon::request(*verb, name),
    }
}

/// The first interface that is up and has an address, for the RED plate.
fn first_iface() -> (String, String) {
    let out = std::process::Command::new("ip")
        .args(["-o", "-4", "addr"])
        .stderr(std::process::Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    lunarbar::netconf::parse_ip_addr(&out)
        .into_iter()
        .find(|(n, _, _)| n != "lo")
        .map(|(n, _, a)| (n, a))
        .unwrap_or_default()
}

// ── layout ───────────────────────────────────────────────────────────────────

type Rect = (i32, i32, i32, i32);

fn hit(r: Rect, x: i32, y: i32) -> bool {
    x >= r.0 && x < r.0 + r.2 && y >= r.1 && y < r.1 + r.3
}

fn tabs(w: i32) -> [Rect; 5] {
    let _ = w;
    let x = PAD + 96;
    let y = (HEAD_H - TAB_H) / 2;
    core::array::from_fn(|k| (x + k as i32 * TAB_W, y, TAB_W, TAB_H))
}

/// The top of the process rows, and how many fit.
fn proc_rows(h: i32) -> (i32, usize) {
    let top = HEAD_H + STRIP_H + SEARCH_H + COLS_H;
    let room = h - top - FOOT_H;
    (top, (room / ROW_H).max(1) as usize)
}

/// Column right edges of the process table, from the right: TIEMPO, ESTADO,
/// HILOS, MEMORIA, CPU. The name takes what is left after PID.
fn columns(w: i32) -> [i32; 5] {
    let r = w - PAD;
    [
        r,
        r - 112,
        r - 112 - 72,
        r - 112 - 72 - 80,
        r - 112 - 72 - 80 - 112,
    ]
}

const PID_W: i32 = 72;

fn foot_buttons(w: i32, h: i32) -> [Rect; 3] {
    let y = h - FOOT_H + (FOOT_H - BTN_H) / 2;
    let x3 = w - PAD - BTN_W;
    [
        (x3 - 2 * (BTN_W + 8), y, BTN_W, BTN_H),
        (x3 - BTN_W - 8, y, BTN_W, BTN_H),
        (x3, y, BTN_W, BTN_H),
    ]
}

fn svc_list_w(w: i32) -> i32 {
    ((w - 2 * PAD) * 56 / 100).clamp(520, 720)
}

// ── drawing ──────────────────────────────────────────────────────────────────

/// `14,2 %` en castellano y `14.2 %` en inglés. La coma estaba fija, así que
/// una sesión en inglés leía los decimales de todo el panel --- la CPU por
/// proceso, la media de carga y los GiB de memoria --- escritos a la
/// castellana.
fn pct(v: f32, lang: Lang) -> String {
    lang.decimals(format!("{v:.1} %"))
}

fn fit(s: &str, px: i32) -> String {
    let cols = (px / GLYPH_W).max(1) as usize;
    if s.chars().count() <= cols {
        return s.to_string();
    }
    let mut t: String = s.chars().take(cols.saturating_sub(1)).collect();
    t.push('…');
    t
}

fn frame(cv: &mut Canvas, r: Rect, c: Rgb) {
    glass::outline(cv, r.0, r.1, r.2, r.3, c);
}

fn text_right(cv: &mut Canvas, s: &str, right: i32, y: i32, c: Rgb) {
    cv.text(s, right - Canvas::text_width(s), y, c);
}

fn button(cv: &mut Canvas, r: Rect, label: &str, col: Rgb, lit: bool) {
    glass::cell(
        cv,
        r.0,
        r.1,
        r.2,
        r.3,
        if lit { col } else { ink().well },
        if lit { 0.14 } else { 1.0 },
    );
    frame(
        cv,
        r,
        if lit || col != ink().muted {
            col
        } else {
            ink().hairline
        },
    );
    let tx = r.0 + (r.2 - Canvas::text_width(label)) / 2;
    let ty = r.1 + (r.3 - GLYPH_H) / 2;
    if lit {
        cv.text_bold(label, tx, ty, col);
    } else {
        cv.text(label, tx, ty, col);
    }
}

fn bar(cv: &mut Canvas, x: i32, y: i32, w: i32, frac: f32, c: Rgb) {
    cv.fill_rect_a(x, y, w, BAR_H, ink().well, 1.0);
    frame(cv, (x, y, w, BAR_H), ink().hairline);
    let f = ((w - 2) as f32 * frac.clamp(0.0, 1.0)) as i32;
    if f > 0 {
        cv.fill_rect_a(x + 1, y + 1, f, BAR_H - 2, c, 1.0);
    }
}

fn draw(cv: &mut Canvas, w: i32, h: i32, m: &Mon) {
    cv.fill_rect_a(0, 0, w, h, ink().surface, 1.0);
    // Head.
    let hy = (HEAD_H - GLYPH_H) / 2;
    cv.text_bold("MONITOR", PAD, hy, ink().cyan);
    let labels = [
        m.lang.s(Key::mon_processes),
        m.lang.s(Key::mon_services),
        m.lang.s(Key::mon_servers),
        m.lang.s(Key::mon_heap),
        m.lang.s(Key::mon_access),
    ];
    for ((r, label), tab) in tabs(w).iter().zip(labels).zip(Tab::ALL) {
        let on = tab == m.tab;
        glass::cell(
            cv,
            r.0,
            r.1,
            r.2,
            r.3,
            if on { ink().cyan } else { ink().well },
            if on { 0.16 } else { 1.0 },
        );
        frame(cv, *r, if on { ink().cyan } else { ink().hairline });
        let tx = r.0 + (r.2 - Canvas::text_width(label)) / 2;
        let ty = r.1 + (r.3 - GLYPH_H) / 2;
        if on {
            cv.text_bold(label, tx, ty, ink().cyan);
        } else {
            cv.text(label, tx, ty, ink().muted);
        }
    }
    let summary = match m.tab {
        Tab::Procs => {
            let mut s = format!("{} {}", m.lang.s(Key::mon_up), m.m.uptime);
            if !m.m.load.is_empty() {
                s += &format!(" · {} {}", m.lang.s(Key::mon_load), m.m.load);
            }
            s
        }
        Tab::Svcs => {
            let run = m.svcs.iter().filter(|s| s.state == "running").count();
            let bad = m
                .svcs
                .iter()
                .filter(|s| sysmon::state_word(&s.state, m.lang).1)
                .count();
            let mut s = format!(
                "eclipse-init · {} {} · {run} {}",
                m.svcs.len(),
                m.lang.s(Key::mon_services_2),
                m.lang.s(Key::mon_running)
            );
            if bad > 0 {
                s += &format!(" · {bad} {}", m.lang.s(Key::mon_in_trouble));
            }
            s
        }
        Tab::Servers => {
            let run = m.servers.iter().filter(|s| s.state == "running").count();
            let restarts: u32 = m.servers.iter().map(Server::restarts).sum();
            format!(
                "{} {} · {run} {} · {restarts} {}",
                m.servers.len(),
                m.lang.s(Key::mon_servers_2),
                m.lang.s(Key::mon_running),
                m.lang.s(Key::mon_restarts).to_lowercase()
            )
        }
        Tab::Heap if m.kheap.is_empty() => String::new(),
        Tab::Heap => format!(
            "{} · {} / {}",
            m.lang.s(Key::mon_kernel_heap),
            sysmon::fmt_kib(m.kheap.used, m.lang),
            sysmon::fmt_kib(m.kheap.total, m.lang)
        ),
        Tab::Accesos => {
            let hoy = |q: &str| {
                m.accesos
                    .iter()
                    .filter(|s| s.que == q && m.now_wall.saturating_sub(s.cuando) < 86_400)
                    .count()
            };
            format!(
                "{} {} · {} {} · {} {}",
                m.abiertas.len(),
                m.lang.s(Key::mon_access_open_2),
                hoy("entra"),
                m.lang.s(Key::mon_access_in_today),
                hoy("rechazada"),
                m.lang.s(Key::mon_access_refused_today)
            )
        }
    };
    let room = w - (tabs(w)[4].0 + TAB_W) - 2 * PAD;
    let summary = fit(&summary, room);
    text_right(cv, &summary, w - PAD, hy, ink().muted);
    cv.hline(0, HEAD_H - 1, w, ink().hairline, 1.0);

    match m.tab {
        Tab::Procs => draw_procs(cv, w, h, m),
        Tab::Svcs => draw_svcs(cv, w, h, m),
        Tab::Servers => draw_servers(cv, w, h, m),
        Tab::Heap => draw_heap(cv, w, h, m),
        Tab::Accesos => draw_accesos(cv, w, h, m),
    }
}

/// The ACCESOS tab: the eshell sessions open now, then the record, the
/// newest first. Who came in, who was refused and why, who was cut.
fn draw_accesos(cv: &mut Canvas, w: i32, h: i32, m: &Mon) {
    let l = m.lang;
    let line = GLYPH_H + 8;
    let c_name = PAD + 10 * GLYPH_W;
    let c_code = c_name + 18 * GLYPH_W;
    let c_ip = c_code + 12 * GLYPH_W;
    let c_rest = c_ip + 18 * GLYPH_W;
    let ago = |t: u64| {
        l.s(Key::mon_death_ago)
            .replace("{}", &sysmon::fmt_secs(m.now_wall.saturating_sub(t)))
    };
    let row = |cv: &mut Canvas, y: i32, first: &str, s: &Suceso, col: Rgb, rest: &str| {
        cv.text(&fit(first, c_name - PAD - GLYPH_W), PAD, y, col);
        cv.text(
            &fit(&s.nombre, c_code - c_name - GLYPH_W),
            c_name,
            y,
            ink().text,
        );
        cv.text(
            &fit(&s.codigo, c_ip - c_code - GLYPH_W),
            c_code,
            y,
            ink().gold,
        );
        cv.text(&fit(&s.ip, c_rest - c_ip - GLYPH_W), c_ip, y, ink().dim);
        cv.text(&fit(rest, w - PAD - c_rest), c_rest, y, ink().muted);
    };
    let mut y = HEAD_H + PAD;
    plate_head(
        cv,
        PAD,
        y,
        w - 2 * PAD,
        l.s(Key::mon_access_open),
        &format!("{:02}", m.abiertas.len()),
    );
    y += line;
    if m.abiertas.is_empty() {
        cv.text(
            &fit(l.s(Key::mon_access_none_open), w - 2 * PAD),
            PAD,
            y,
            ink().dim,
        );
        y += line;
    }
    for s in m.abiertas.iter().take(sesion::MAX_SESIONES) {
        let since = format!("{} · {}", s.resto, ago(s.cuando));
        row(cv, y, l.s(Key::mon_access_open_word), s, ink().ok, &since);
        y += line;
    }
    y += PAD / 2;
    cv.hline(0, y, w, ink().hairline, 1.0);
    y += PAD;
    plate_head(
        cv,
        PAD,
        y,
        w - 2 * PAD,
        l.s(Key::mon_access_record),
        sesion::REGISTRO,
    );
    y += line;
    if m.accesos.is_empty() {
        cv.text(
            &fit(l.s(Key::mon_access_none), w - 2 * PAD),
            PAD,
            y,
            ink().dim,
        );
        return;
    }
    let rows = ((h - y - PAD) / line).max(0) as usize;
    for s in m.accesos.iter().rev().take(rows) {
        let (word, col) = match s.que.as_str() {
            "entra" => (l.s(Key::mon_access_in), ink().ok),
            "sale" => (l.s(Key::mon_access_out), ink().muted),
            "rechazada" => (l.s(Key::mon_access_refused), ink().warn),
            "cortada" => (l.s(Key::mon_access_cut), ink().gold),
            q => (q, ink().muted),
        };
        let rest = if s.resto.is_empty() {
            ago(s.cuando)
        } else {
            format!("{} · {}", s.resto, ago(s.cuando))
        };
        row(cv, y, word, s, col, &rest);
        y += line;
    }
}

/// `4096 B`, `64 KiB`, `4 MiB`: a power-of-two block size.
fn fmt_block(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{} GiB", bytes >> 30)
    } else if bytes >= 1 << 20 {
        format!("{} MiB", bytes >> 20)
    } else if bytes >= 1 << 10 {
        format!("{} KiB", bytes >> 10)
    } else {
        format!("{bytes} B")
    }
}

/// The HEAP tab: four plates (use, growth, fragmentation, history), then
/// the free blocks by size, the regions and the live blocks by size.
fn draw_heap(cv: &mut Canvas, w: i32, h: i32, m: &Mon) {
    let k = &m.kheap;
    let l = m.lang;
    let top = HEAD_H + PAD;
    if k.is_empty() {
        cv.text(
            &fit(l.s(Key::mon_heap_none), w - 2 * PAD),
            PAD,
            top + 8,
            ink().muted,
        );
        return;
    }
    let gap = PAD;
    let pw = (w - 2 * PAD - 3 * gap) / 4;
    let xs: Vec<i32> = (0..4).map(|i| PAD + i * (pw + gap)).collect();
    let line = GLYPH_H + 8;
    let kib = |v: u64| sysmon::fmt_kib(v, l);

    // In use.
    plate_head(
        cv,
        xs[0],
        top,
        pw,
        l.s(Key::mon_heap_in_use),
        &format!("{} / {}", kib(k.used), kib(k.total)),
    );
    let frac = if k.total > 0 {
        k.used as f32 / k.total as f32
    } else {
        0.0
    };
    bar(
        cv,
        xs[0],
        top + line + (GLYPH_H - BAR_H) / 2,
        pw,
        frac,
        ink().cyan,
    );
    let rounded = match k.rounded {
        Some(r) => format!(
            "{} {} ({} %)",
            l.s(Key::mon_heap_rounded),
            kib(r),
            k.rounding_pct()
        ),
        None => format!("{} —", l.s(Key::mon_heap_rounded)),
    };
    cv.text(&fit(&rounded, pw), xs[0], top + 2 * line, ink().muted);
    cv.text(
        &fit(
            &format!("{} {}", l.s(Key::mon_heap_front_cache), kib(k.front_cache)),
            pw,
        ),
        xs[0],
        top + 3 * line,
        ink().muted,
    );

    // Growth.
    plate_head(cv, xs[1], top, pw, l.s(Key::mon_heap_growth), &kib(k.grown));
    let frac = if k.limit > 0 {
        k.total as f32 / k.limit as f32
    } else {
        0.0
    };
    bar(
        cv,
        xs[1],
        top + line + (GLYPH_H - BAR_H) / 2,
        pw,
        frac,
        ink().cyan,
    );
    cv.text(
        &fit(
            &format!(
                "{} {} · {} {}",
                l.s(Key::mon_heap_limit),
                kib(k.limit),
                l.s(Key::mon_heap_given_back),
                kib(k.given_back)
            ),
            pw,
        ),
        xs[1],
        top + 2 * line,
        ink().muted,
    );
    // The kernel's reason is English; none to give when nothing was refused.
    let refusals = if k.grow_refusals.starts_with("0 ") {
        "0"
    } else {
        k.grow_refusals.as_str()
    };
    cv.text(
        &fit(&format!("{} {}", l.s(Key::mon_heap_refusals), refusals), pw),
        xs[1],
        top + 3 * line,
        ink().muted,
    );

    // Fragmentation.
    plate_head(cv, xs[2], top, pw, l.s(Key::mon_heap_fragmentation), "");
    cv.text(
        l.s(Key::mon_heap_largest_free),
        xs[2],
        top + line,
        ink().muted,
    );
    text_right(
        cv,
        &k.largest_free.map_or("—".into(), kib),
        xs[2] + pw,
        top + line,
        ink().text,
    );
    cv.text(
        l.s(Key::mon_heap_releasable),
        xs[2],
        top + 2 * line,
        ink().muted,
    );
    text_right(
        cv,
        &kib(k.releasable),
        xs[2] + pw,
        top + 2 * line,
        ink().text,
    );
    let free_blocks: u64 = k.free_by_size.iter().map(|(_, n)| n).sum();
    cv.text(
        &fit(
            &format!(
                "{free_blocks} {}",
                l.s(Key::mon_heap_free_by_size).to_lowercase()
            ),
            pw,
        ),
        xs[2],
        top + 3 * line,
        ink().muted,
    );

    // History: one column per sample, total in the well, used in cyan.
    plate_head(cv, xs[3], top, pw, l.s(Key::mon_heap_history), "");
    let gh = 3 * line - 8;
    let gy = top + line;
    let peak = m
        .kheap_hist
        .iter()
        .map(|&(_, t)| t)
        .max()
        .unwrap_or(1)
        .max(1);
    let n = m.kheap_hist.len().max(1) as i32;
    let cw = (pw / KHEAP_HIST as i32).max(1);
    let x0 = xs[3] + pw - n * cw;
    for (i, &(used, total)) in m.kheap_hist.iter().enumerate() {
        let x = x0 + i as i32 * cw;
        let th = (total as f64 / peak as f64 * gh as f64) as i32;
        let uh = (used as f64 / peak as f64 * gh as f64) as i32;
        cv.fill_rect_a(x, gy + gh - th, cw, th, ink().hairline, 1.0);
        cv.fill_rect_a(x, gy + gh - uh, cw, uh, ink().cyan, 0.8);
    }
    cv.hline(0, HEAD_H + STRIP_H - 1, w, ink().hairline, 1.0);

    // Lists: free blocks by size | regions | live blocks by size.
    let ly = HEAD_H + STRIP_H + PAD;
    let cw = (w - 2 * PAD - 2 * gap) / 3;
    let rows = ((h - ly - FOOT_H) / (GLYPH_H + 6) - 1).max(0) as usize;
    let list = |cv: &mut Canvas, x: i32, title: &str, items: Vec<(String, String)>| {
        cv.text_bold(title, x, ly, ink().cyan);
        for (i, (a, b)) in items.iter().take(rows).enumerate() {
            let y = ly + (i as i32 + 1) * (GLYPH_H + 6);
            cv.text(&fit(a, cw - 12 * GLYPH_W), x, y, ink().muted);
            text_right(cv, b, x + cw, y, ink().text);
        }
    };
    let free: Vec<_> = k
        .free_by_size
        .iter()
        .rev()
        .map(|&(size, n)| (fmt_block(size), format!("{n} · {}", kib(size * n / 1024))))
        .collect();
    list(cv, PAD, l.s(Key::mon_heap_free_by_size), free);
    // The middle column answers the question the other two raise. A heap
    // with millions of live blocks is a heap someone is holding, and the
    // addresses of its regions cannot say who; the kernel's sampled
    // call-site table can, so show that whenever it has anything. The
    // regions are what is left when it does not -- they are only evidence
    // for a `[heap-wild]` verdict, which is a rarer read than a leak.
    if k.holders.is_empty() {
        let regions: Vec<_> = k
            .regions
            .iter()
            .enumerate()
            .map(|(i, &(s, e))| {
                let name = if i == 0 {
                    l.s(Key::mon_heap_arena).to_string()
                } else {
                    format!("#{i} {s:#x}")
                };
                (name, kib((e - s) / 1024))
            })
            .collect();
        list(cv, PAD + cw + gap, l.s(Key::mon_heap_regions), regions);
    } else {
        let holders: Vec<_> = k
            .holders
            .iter()
            .map(|(site, kib_, blocks)| (holder_name(site), format!("{blocks} · {}", kib(*kib_))))
            .collect();
        list(cv, PAD + cw + gap, l.s(Key::mon_heap_holders), holders);
    }
    let mut live: Vec<_> = k.live_by_size.clone();
    live.sort_by_key(|&(size, n)| std::cmp::Reverse(size * n));
    let live: Vec<_> = live
        .iter()
        .map(|&(size, n)| {
            (
                format!("≤ {}", fmt_block(size)),
                format!("{n} · {}", kib(size * n / 1024)),
            )
        })
        .collect();
    list(
        cv,
        PAD + 2 * (cw + gap),
        l.s(Key::mon_heap_live_by_size),
        live,
    );
}

/// One column's worth of a call site: the innermost frame that is not the
/// allocator's own plumbing, without its address and without its module
/// path. `0xffff.. <<alloc::raw_vec::RawVecInner>::finish_grow+0x69>
/// 0xffff.. <..::LinearScrollbackBuffer>::present+0xbcc>` becomes
/// `present+0xbcc`.
///
/// `alloc::` and `core::` frames are skipped, not shortened: every `Vec`
/// that grows goes through `finish_grow`, so a column of them names nothing.
/// The offset stays, because it is what tells two call sites in one function
/// apart; the address goes, because it only means anything against the build
/// that printed it.
fn holder_name(site: &str) -> String {
    // Frames are separated by " 0x" -- the offsets inside one ("+0x9a") have
    // no space before them.
    for frame in site.split(" 0x") {
        let (Some(a), Some(b)) = (frame.find('<'), frame.rfind('>')) else {
            continue;
        };
        if b <= a {
            continue;
        }
        let sym = &frame[a + 1..b];
        let bare = sym.trim_start_matches('<');
        if bare.is_empty() {
            continue;
        }
        if bare.starts_with("alloc::") || bare.starts_with("core::") {
            continue;
        }
        let sym = sym.trim_end_matches("::{{closure}}");
        return match sym.rsplit_once("::") {
            Some((_, tail)) if !tail.is_empty() => tail.to_string(),
            _ => sym.to_string(),
        };
    }
    // No symbol in the chain: all the kernel could print were addresses.
    site.split_whitespace().next().unwrap_or("?").to_string()
}

fn plate_head(cv: &mut Canvas, x: i32, y: i32, w: i32, title: &str, value: &str) {
    cv.text_bold(title, x, y, ink().cyan);
    text_right(cv, value, x + w, y, ink().text);
}

fn draw_strip(cv: &mut Canvas, w: i32, m: &Mon) {
    let top = HEAD_H + PAD;
    let gap = PAD;
    let pw = (w - 2 * PAD - 3 * gap) / 4;
    let xs: Vec<i32> = (0..4).map(|k| PAD + k * (pw + gap)).collect();
    let line = GLYPH_H + 8;

    // CPU: one bar per core, up to four rows; more cores share a row.
    let total = if m.m.cores.is_empty() {
        0.0
    } else {
        m.m.cores.iter().sum::<f32>() / m.m.cores.len() as f32
    };
    plate_head(
        cv,
        xs[0],
        top,
        pw,
        "CPU",
        &format!("{} %", total.round() as u32),
    );
    let rows = m.m.cores.len().clamp(1, 4);
    let per = m.m.cores.len().div_ceil(rows).max(1);
    for r in 0..rows {
        let y = top + line + r as i32 * (line - 4);
        let cores: Vec<f32> = m.m.cores.iter().skip(r * per).take(per).copied().collect();
        if cores.is_empty() {
            break;
        }
        let avg = cores.iter().sum::<f32>() / cores.len() as f32;
        let label = if per == 1 {
            format!("c{}", r)
        } else {
            format!("c{}-{}", r * per, r * per + cores.len() - 1)
        };
        cv.text(&label, xs[0], y, ink().muted);
        let lw = 6 * GLYPH_W;
        bar(
            cv,
            xs[0] + lw,
            y + (GLYPH_H - BAR_H) / 2,
            pw - lw - 6 * GLYPH_W,
            avg / 100.0,
            ink().cyan,
        );
        text_right(
            cv,
            &format!("{} %", avg.round() as u32),
            xs[0] + pw,
            y,
            ink().muted,
        );
    }

    // Memory.
    let mem = &m.m.mem;
    plate_head(
        cv,
        xs[1],
        top,
        pw,
        m.lang.s(Key::mon_memory),
        &format!(
            "{} / {}",
            sysmon::fmt_kib(mem.used(), m.lang),
            sysmon::fmt_kib(mem.total, m.lang)
        ),
    );
    let frac = if mem.total > 0 {
        mem.used() as f32 / mem.total as f32
    } else {
        0.0
    };
    bar(
        cv,
        xs[1],
        top + line + (GLYPH_H - BAR_H) / 2,
        pw,
        frac,
        ink().cyan,
    );
    cv.text(
        &fit(
            &format!(
                "{} {} · {} {}",
                m.lang.s(Key::mon_cached),
                sysmon::fmt_kib(mem.cached, m.lang),
                m.lang.s(Key::mon_free),
                sysmon::fmt_kib(mem.free, m.lang)
            ),
            pw,
        ),
        xs[1],
        top + 2 * line,
        ink().muted,
    );
    let swap = if mem.swap_total > 0 {
        format!(
            "{} {} / {}",
            m.lang.s(Key::mon_swap),
            sysmon::fmt_kib(mem.swap_total - mem.swap_free, m.lang),
            sysmon::fmt_kib(mem.swap_total, m.lang)
        )
    } else {
        m.lang.s(Key::mon_no_swap).into()
    };
    cv.text(&fit(&swap, pw), xs[1], top + 3 * line, ink().muted);

    // Network.
    plate_head(
        cv,
        xs[2],
        top,
        pw,
        m.lang.s(Key::net_title),
        if m.m.iface.is_empty() {
            "—"
        } else {
            &m.m.iface
        },
    );
    cv.text(m.lang.s(Key::mon_in), xs[2], top + line, ink().muted);
    text_right(
        cv,
        &format!("{}/s", sysinfo::fmt_rate(m.m.net_down)),
        xs[2] + pw,
        top + line,
        ink().text,
    );
    cv.text(m.lang.s(Key::mon_out), xs[2], top + 2 * line, ink().muted);
    text_right(
        cv,
        &format!("{}/s", sysinfo::fmt_rate(m.m.net_up)),
        xs[2] + pw,
        top + 2 * line,
        ink().text,
    );
    cv.text(
        &fit(
            if m.m.addr.is_empty() {
                m.lang.s(Key::mon_no_ipv4_address)
            } else {
                &m.m.addr
            },
            pw,
        ),
        xs[2],
        top + 3 * line,
        ink().muted,
    );

    // Disk.
    let root = m.m.root_pct.map(|p| format!("/ {p} %")).unwrap_or_default();
    plate_head(cv, xs[3], top, pw, m.lang.s(Key::mon_disk), &root);
    if m.m.disk_name.is_empty() {
        cv.text(
            &fit(m.lang.s(Key::mon_no_proc_diskstats), pw),
            xs[3],
            top + line,
            ink().dim,
        );
    } else {
        cv.text(m.lang.s(Key::mon_read), xs[3], top + line, ink().muted);
        text_right(
            cv,
            &format!("{}/s", sysinfo::fmt_rate(m.m.disk_read)),
            xs[3] + pw,
            top + line,
            ink().text,
        );
        cv.text(m.lang.s(Key::mon_write), xs[3], top + 2 * line, ink().muted);
        text_right(
            cv,
            &format!("{}/s", sysinfo::fmt_rate(m.m.disk_write)),
            xs[3] + pw,
            top + 2 * line,
            ink().text,
        );
        cv.text(&fit(&m.m.disk_name, pw), xs[3], top + 3 * line, ink().muted);
    }
    cv.hline(0, HEAD_H + STRIP_H - 1, w, ink().hairline, 1.0);
}

fn draw_procs(cv: &mut Canvas, w: i32, h: i32, m: &Mon) {
    draw_strip(cv, w, m);
    // Search.
    let sy = HEAD_H + STRIP_H;
    let ty = sy + (SEARCH_H - GLYPH_H) / 2;
    let lw = cv.text(m.lang.s(Key::mon_search), PAD, ty, ink().muted);
    let field = (PAD + lw + 12, sy + (SEARCH_H - 28) / 2, 264, 28);
    glass::cell(cv, field.0, field.1, field.2, field.3, ink().well, 1.0);
    frame(
        cv,
        field,
        if m.filter.is_empty() {
            ink().hairline
        } else {
            ink().cyan
        },
    );
    if m.filter.is_empty() {
        cv.text(
            m.lang.s(Key::mon_type_a_name_or_a_pid),
            field.0 + 8,
            ty,
            ink().dim,
        );
    } else {
        let adv = cv.text(&m.filter, field.0 + 8, ty, ink().text);
        cv.fill_rect_a(field.0 + 8 + adv + 1, field.1 + 6, 2, 16, ink().cyan, 1.0);
    }
    let sort = match m.sort {
        Sort::Pid => "PID",
        Sort::Name => m.lang.s(Key::mon_name),
        Sort::Cpu => "CPU",
        Sort::Mem => m.lang.s(Key::mon_memory_2),
    };
    cv.text(
        &format!("{}: {sort}", m.lang.s(Key::mon_sort)),
        field.0 + field.2 + 16,
        ty,
        ink().muted,
    );
    let apps = m.rows.iter().filter(|r| r.window.is_some()).count();
    text_right(
        cv,
        &format!(
            "{} {} · {apps} {}",
            m.rows.len(),
            m.lang.s(Key::mon_processes_2),
            m.lang.s(Key::mon_with_a_window)
        ),
        w - PAD,
        ty,
        ink().muted,
    );

    // Column heads.
    let cy = sy + SEARCH_H;
    let c = columns(w);
    let hy = cy + (COLS_H - GLYPH_H) / 2;
    let head = |s: Sort| if m.sort == s { ink().cyan } else { ink().muted };
    cv.text("PID", PAD, hy, head(Sort::Pid));
    cv.text(m.lang.s(Key::mon_name_2), PAD + PID_W, hy, head(Sort::Name));
    text_right(cv, "CPU", c[4], hy, head(Sort::Cpu));
    text_right(cv, m.lang.s(Key::mon_memory), c[3], hy, head(Sort::Mem));
    text_right(cv, m.lang.s(Key::mon_threads), c[2], hy, ink().muted);
    text_right(cv, m.lang.s(Key::mon_state), c[1], hy, ink().muted);
    text_right(cv, m.lang.s(Key::mon_time), c[0], hy, ink().muted);
    cv.hline(PAD, cy + COLS_H - 1, w - 2 * PAD, ink().hairline, 1.0);

    // Rows.
    let (top, n) = proc_rows(h);
    let items = m.items();
    let name_w = c[4] - 112 + 40 - (PAD + PID_W) - 16;
    for (k, it) in items.iter().skip(m.top).take(n).enumerate() {
        let y = top + k as i32 * ROW_H;
        let ty = y + (ROW_H - GLYPH_H) / 2;
        match it {
            Item::Section(s) => {
                cv.text(s, PAD, ty + 2, ink().gold);
            }
            Item::Proc(i) => {
                let r = &m.rows[*i];
                let sel = m.sel_pid == Some(r.pid);
                if sel {
                    cv.fill_rect_a(0, y, w, ROW_H, ink().cyan, 0.08);
                    cv.fill_rect_a(0, y + 4, 2, ROW_H - 8, ink().cyan, 1.0);
                }
                cv.text(&r.pid.to_string(), PAD, ty, ink().muted);
                let name_c = ink().text;
                let adv = cv.text(&fit(&r.name, name_w), PAD + PID_W, ty, name_c);
                if let Some(t) = &r.window {
                    let room = name_w - adv - 16;
                    if room > 4 * GLYPH_W && !t.is_empty() {
                        cv.text(
                            &fit(&format!("· {t}"), room),
                            PAD + PID_W + adv + 8,
                            ty,
                            ink().dim,
                        );
                    }
                }
                let cpu = pct(r.cpu, m.lang);
                text_right(
                    cv,
                    &cpu,
                    c[4],
                    ty,
                    if r.cpu >= 50.0 {
                        ink().gold
                    } else {
                        ink().text
                    },
                );
                text_right(
                    cv,
                    &sysmon::fmt_kib(r.mem_kib, m.lang),
                    c[3],
                    ty,
                    ink().text,
                );
                text_right(cv, &r.threads.to_string(), c[2], ty, ink().muted);
                text_right(
                    cv,
                    &r.state.to_string(),
                    c[1],
                    ty,
                    if r.state == 'Z' || r.state == 'D' {
                        ink().warn
                    } else {
                        ink().muted
                    },
                );
                text_right(cv, &sysmon::fmt_ticks(r.ticks), c[0], ty, ink().muted);
            }
        }
    }
    if items.is_empty() {
        cv.text(
            m.lang.s(Key::mon_no_process_matches),
            PAD,
            top + 8,
            ink().muted,
        );
    }

    // Foot.
    let fy = h - FOOT_H;
    cv.hline(0, fy, w, ink().hairline, 1.0);
    let b = foot_buttons(w, h);
    let info = match m.selected_row() {
        Some(r) => format!(
            "{} · PID {} · {}",
            r.name,
            r.pid,
            if r.cmd.is_empty() { "—" } else { &r.cmd }
        ),
        None => m.lang.s(Key::mon_footer_processes_keys).into(),
    };
    let text = if m.status.is_empty() {
        info
    } else {
        m.status.clone()
    };
    let col = if m.status.is_empty() {
        ink().muted
    } else if m.bad {
        ink().warn
    } else {
        ink().cyan
    };
    cv.text(
        &fit(&text, b[0].0 - 2 * PAD),
        PAD,
        fy + (FOOT_H - GLYPH_H) / 2,
        col,
    );
    let sel = m.selected_row().is_some();
    button(
        cv,
        b[1],
        m.lang.s(Key::mon_end),
        if sel { ink().gold } else { ink().muted },
        sel,
    );
    button(
        cv,
        b[2],
        m.lang.s(Key::mon_kill),
        if sel { ink().warn } else { ink().muted },
        false,
    );
}

fn draw_svcs(cv: &mut Canvas, w: i32, h: i32, m: &Mon) {
    let lw = svc_list_w(w);
    let top = HEAD_H;
    let body_h = h - HEAD_H - FOOT_H;
    cv.fill_rect_a(PAD + lw, top, 1, body_h, ink().hairline, 1.0);
    // Columns: SERVICIO, TIPO, ESTADO, PID, ARRANQUES, DESDE.
    let x0 = PAD;
    let cols = [
        x0,
        x0 + 168,
        x0 + 168 + 104,
        x0 + lw - 216,
        x0 + lw - 120,
        x0 + lw - 8,
    ];
    let hy = top + (COLS_H - GLYPH_H) / 2 + 4;
    cv.text(m.lang.s(Key::mon_service), cols[0], hy, ink().muted);
    cv.text(m.lang.s(Key::mon_kind), cols[1], hy, ink().muted);
    cv.text(m.lang.s(Key::mon_state), cols[2], hy, ink().muted);
    text_right(cv, "PID", cols[3], hy, ink().muted);
    text_right(cv, m.lang.s(Key::mon_starts), cols[4], hy, ink().muted);
    text_right(cv, m.lang.s(Key::mon_for), cols[5], hy, ink().muted);
    let ry = top + COLS_H + 8;
    cv.hline(PAD, ry - 1, lw - 8, ink().hairline, 1.0);
    let n = ((body_h - COLS_H - 8) / ROW_H).max(1) as usize;
    let first = m.sel_svc.saturating_sub(n.saturating_sub(1));
    if m.svcs.is_empty() {
        cv.text(
            &fit(m.lang.s(Key::mon_no_services_file_yet), lw - 16),
            PAD,
            ry + 8,
            ink().muted,
        );
    }
    for (k, s) in m.svcs.iter().enumerate().skip(first).take(n) {
        let y = ry + (k - first) as i32 * ROW_H;
        let ty = y + (ROW_H - GLYPH_H) / 2;
        if k == m.sel_svc {
            cv.fill_rect_a(0, y, PAD + lw, ROW_H, ink().cyan, 0.08);
            cv.fill_rect_a(0, y + 4, 2, ROW_H - 8, ink().cyan, 1.0);
        }
        cv.text(&fit(&s.name, 160), cols[0], ty, ink().text);
        cv.text(
            if s.kind == "respawn" {
                m.lang.s(Key::mon_respawn)
            } else {
                m.lang.s(Key::mon_once)
            },
            cols[1],
            ty,
            ink().muted,
        );
        let (word, bad) = sysmon::state_word(&s.state, m.lang);
        let col = state_col(&s.state, bad);
        cv.fill_rect_a(cols[2], ty + (GLYPH_H - 6) / 2, 6, 6, col, 1.0);
        cv.text(word, cols[2] + 12, ty, col);
        text_right(
            cv,
            &s.pid.map(|p| p.to_string()).unwrap_or("—".into()),
            cols[3],
            ty,
            ink().muted,
        );
        text_right(cv, &s.starts.to_string(), cols[4], ty, ink().muted);
        let since = s
            .started
            .map(|t| sysmon::fmt_secs(m.now_wall.saturating_sub(t)))
            .unwrap_or("—".into());
        text_right(cv, &since, cols[5], ty, ink().muted);
    }

    // Detail.
    let dx = PAD + lw + PAD;
    let dw = w - dx - PAD;
    if let Some(s) = m.svcs.get(m.sel_svc) {
        let y = top + PAD;
        cv.text_bold(&s.name.to_uppercase(), dx, y, ink().cyan);
        let (word, bad) = sysmon::state_word(&s.state, m.lang);
        let st = match s.pid {
            Some(p) => format!("{word} · PID {p}"),
            None => word.to_string(),
        };
        text_right(cv, &st, dx + dw, y, state_col(&s.state, bad));
        let line = GLYPH_H + 8;
        let lab = 14 * GLYPH_W;
        let proc_cost = s
            .pid
            .and_then(|p| m.rows.iter().find(|r| r.pid == p))
            .map(|r| {
                format!(
                    "{} · {}",
                    pct(r.cpu, m.lang),
                    sysmon::fmt_kib(r.mem_kib, m.lang)
                )
            })
            .unwrap_or("—".into());
        let kind = if s.kind == "respawn" {
            m.lang.s(Key::mon_respawn_restarted_when_it_ends)
        } else {
            m.lang.s(Key::mon_once_at_boot)
        };
        let death = sysmon::last_death(s.died, s.cause.as_deref(), m.now_wall, m.lang);
        let mut lines = vec![
            (m.lang.s(Key::mon_runs), s.exec.as_str()),
            (m.lang.s(Key::mon_kind_2), kind),
            (m.lang.s(Key::mon_log), s.log.as_deref().unwrap_or("—")),
            (m.lang.s(Key::mon_cpu_memory), proc_cost.as_str()),
        ];
        if let Some(d) = &death {
            lines.push((m.lang.s(Key::mon_last_death), d.as_str()));
        }
        for (k, (a, b)) in lines.iter().enumerate() {
            let ly = y + (k as i32 + 1) * line + 4;
            cv.text(a, dx, ly, ink().muted);
            cv.text(&fit(b, dw - lab), dx + lab, ly, ink().text);
        }
        let ly = y + (lines.len() as i32 + 1) * line + 12;
        cv.text(
            m.lang.s(Key::mon_last_lines_of_the_log),
            dx,
            ly,
            ink().muted,
        );
        cv.hline(dx, ly + GLYPH_H + 4, dw, ink().hairline, 1.0);
        let lb = (
            dx,
            ly + GLYPH_H + 12,
            dw,
            h - FOOT_H - PAD - (ly + GLYPH_H + 12),
        );
        cv.fill_rect_a(lb.0, lb.1, lb.2, lb.3, ink().well, 1.0);
        frame(cv, lb, ink().hairline);
        let fits = ((lb.3 - 16) / (GLYPH_H + 4)).max(0) as usize;
        if m.log.is_empty() {
            let why = if s.log.is_none() {
                m.lang.s(Key::mon_this_service_keeps_no_log)
            } else {
                m.lang.s(Key::mon_the_log_is_empty)
            };
            cv.text(why, lb.0 + 8, lb.1 + 8, ink().dim);
        }
        for (k, l) in m
            .log
            .iter()
            .skip(m.log.len().saturating_sub(fits))
            .enumerate()
        {
            cv.text(
                &fit(l, lb.2 - 16),
                lb.0 + 8,
                lb.1 + 8 + k as i32 * (GLYPH_H + 4),
                ink().muted,
            );
        }
    }

    // Foot.
    let fy = h - FOOT_H;
    cv.hline(0, fy, w, ink().hairline, 1.0);
    let b = foot_buttons(w, h);
    let text = if m.status.is_empty() {
        m.lang.s(Key::mon_footer_services_keys).to_string()
    } else {
        m.status.clone()
    };
    let col = if m.status.is_empty() {
        ink().muted
    } else if m.bad {
        ink().warn
    } else {
        ink().cyan
    };
    cv.text(
        &fit(&text, b[0].0 - 2 * PAD),
        PAD,
        fy + (FOOT_H - GLYPH_H) / 2,
        col,
    );
    service_buttons(cv, b, m);
}

/// INICIAR / REINICIAR / PARAR, lit as the chosen service allows.
fn service_buttons(cv: &mut Canvas, b: [Rect; 3], m: &Mon) {
    let s = m.chosen_svc();
    let ctl = s.is_some_and(|s| s.kind == "respawn");
    let running = s.is_some_and(|s| s.pid.is_some());
    button(
        cv,
        b[0],
        m.lang.s(Key::mon_start),
        if ctl && !running {
            ink().cyan
        } else {
            ink().muted
        },
        false,
    );
    button(
        cv,
        b[1],
        m.lang.s(Key::mon_restart),
        if ctl { ink().gold } else { ink().muted },
        ctl,
    );
    button(
        cv,
        b[2],
        m.lang.s(Key::mon_stop),
        if ctl && running {
            ink().warn
        } else {
            ink().muted
        },
        false,
    );
}

/// What the system got from a server, in a few words.
fn gives_text(g: &Gives, lang: Lang) -> String {
    match g {
        Gives::Iface(Some(n), _) => n.clone(),
        Gives::Iface(None, _) => lang.s(Key::mon_no_interface_yet).into(),
        Gives::Stack(addr, _) => format!("{} {addr}", lang.s(Key::mon_stack)),
        Gives::Disk(Some(n), _) => format!("/dev/{n}"),
        Gives::Disk(None, _) => lang.s(Key::mon_no_disk_node).into(),
        Gives::Unknown => "—".into(),
    }
}

/// The same, with the card's MAC or the disk's size.
fn gives_long(g: &Gives, lang: Lang) -> String {
    let short = gives_text(g, lang);
    match g {
        Gives::Stack(addr, mac) => {
            let own = format!("{} {addr}", lang.s(Key::mon_own_stack));
            if mac.is_empty() {
                own
            } else {
                format!("{own} · {mac}")
            }
        }
        Gives::Iface(_, mac) if !mac.is_empty() => format!("{short} · {mac}"),
        Gives::Disk(_, sectors) => format!("{short} · {}", sysmon::fmt_kib(sectors / 2, lang)),
        Gives::Unknown => lang.s(Key::mon_not_said_yet).into(),
        _ => short,
    }
}

fn draw_servers(cv: &mut Canvas, w: i32, h: i32, m: &Mon) {
    let lw = svc_list_w(w);
    let top = HEAD_H;
    let body_h = h - HEAD_H - FOOT_H;
    cv.fill_rect_a(PAD + lw, top, 1, body_h, ink().hairline, 1.0);
    // Columns: SERVIDOR, DISPOSITIVO, DA, ESTADO, REINICIOS.
    let x0 = PAD;
    let cols = [x0, x0 + 96, x0 + 96 + 128, x0 + lw - 224, x0 + lw - 8];
    let hy = top + (COLS_H - GLYPH_H) / 2 + 4;
    cv.text(m.lang.s(Key::mon_server), cols[0], hy, ink().muted);
    cv.text(m.lang.s(Key::mon_device), cols[1], hy, ink().muted);
    cv.text(m.lang.s(Key::mon_gives), cols[2], hy, ink().muted);
    cv.text(m.lang.s(Key::mon_state), cols[3], hy, ink().muted);
    text_right(cv, m.lang.s(Key::mon_restarts), cols[4], hy, ink().muted);
    let ry = top + COLS_H + 8;
    cv.hline(PAD, ry - 1, lw - 8, ink().hairline, 1.0);
    let n = ((body_h - COLS_H - 8) / ROW_H).max(1) as usize;
    let first = m.sel_srv.saturating_sub(n.saturating_sub(1));
    if m.servers.is_empty() {
        // Two lines: the reason is long.
        let why = m.lang.s(Key::mon_no_servers);
        let (a, b) = why
            .split_once(" (")
            .map(|(a, b)| (a.to_string(), format!("({b}")))
            .unwrap_or((why.into(), String::new()));
        cv.text(&fit(&a, lw - 16), PAD, ry + 8, ink().muted);
        cv.text(&fit(&b, lw - 16), PAD, ry + 8 + GLYPH_H + 6, ink().dim);
    }
    for (k, s) in m.servers.iter().enumerate().skip(first).take(n) {
        let y = ry + (k - first) as i32 * ROW_H;
        let ty = y + (ROW_H - GLYPH_H) / 2;
        if k == m.sel_srv {
            cv.fill_rect_a(0, y, PAD + lw, ROW_H, ink().cyan, 0.08);
            cv.fill_rect_a(0, y + 4, 2, ROW_H - 8, ink().cyan, 1.0);
        }
        cv.text(
            &fit(&s.service, cols[1] - cols[0] - 8),
            cols[0],
            ty,
            ink().text,
        );
        cv.text(
            &fit(&s.device, cols[2] - cols[1] - 8),
            cols[1],
            ty,
            ink().muted,
        );
        cv.text(
            &fit(&gives_text(&s.gives, m.lang), cols[3] - cols[2] - 8),
            cols[2],
            ty,
            ink().text,
        );
        let (word, bad) = sysmon::state_word(&s.state, m.lang);
        let col = state_col(&s.state, bad);
        cv.fill_rect_a(cols[3], ty + (GLYPH_H - 6) / 2, 6, 6, col, 1.0);
        cv.text(word, cols[3] + 12, ty, col);
        let r = s.restarts();
        text_right(
            cv,
            &r.to_string(),
            cols[4],
            ty,
            if r > 0 { ink().gold } else { ink().muted },
        );
    }

    // Detail.
    let dx = PAD + lw + PAD;
    let dw = w - dx - PAD;
    if let Some(s) = m.servers.get(m.sel_srv) {
        let y = top + PAD;
        let (word, bad) = sysmon::state_word(&s.state, m.lang);
        let st = match s.pid {
            Some(p) => format!("{word} · PID {p}"),
            None => word.to_string(),
        };
        text_right(cv, &st, dx + dw, y, state_col(&s.state, bad));
        let room = dw - Canvas::text_width(&st) - 16;
        cv.text_bold(&fit(&s.program.to_uppercase(), room), dx, y, ink().cyan);
        let line = GLYPH_H + 8;
        let lab = 18 * GLYPH_W;
        let cost = |pid: Option<i32>| {
            pid.and_then(|p| m.rows.iter().find(|r| r.pid == p))
                .map(|r| {
                    format!(
                        "{} · {}",
                        pct(r.cpu, m.lang),
                        sysmon::fmt_kib(r.mem_kib, m.lang)
                    )
                })
        };
        let mut lines: Vec<(&str, String)> = vec![
            (m.lang.s(Key::mon_service_2), s.service.clone()),
            (m.lang.s(Key::mon_device_2), s.device.clone()),
            (m.lang.s(Key::mon_gives_2), gives_long(&s.gives, m.lang)),
            (
                m.lang.s(Key::mon_cpu_memory),
                cost(s.pid).unwrap_or("—".into()),
            ),
        ];
        if let Some(d) = s.driver_pid {
            let what = match cost(Some(d)) {
                Some(c) => format!("PID {d} · {c}"),
                None => format!("PID {d}"),
            };
            lines.push((m.lang.s(Key::mon_driver), what));
        }
        lines.push((
            m.lang.s(Key::mon_restarts_by_init),
            s.init_restarts.to_string(),
        ));
        if matches!(s.gives, Gives::Stack(..)) {
            lines.push((
                m.lang.s(Key::mon_restarts_by_stack),
                s.driver_restarts.to_string(),
            ));
        }
        if let Some(d) = sysmon::last_death(s.died, s.cause.as_deref(), m.now_wall, m.lang) {
            lines.push((m.lang.s(Key::mon_last_death), d));
        }
        for (k, (a, b)) in lines.iter().enumerate() {
            let ly = y + (k as i32 + 1) * line + 4;
            cv.text(a, dx, ly, ink().muted);
            cv.text(&fit(b, dw - lab), dx + lab, ly, ink().text);
        }
        let ly = y + (lines.len() as i32 + 1) * line + 12;
        cv.text(
            m.lang.s(Key::mon_last_lines_of_the_log),
            dx,
            ly,
            ink().muted,
        );
        cv.hline(dx, ly + GLYPH_H + 4, dw, ink().hairline, 1.0);
        let lb = (
            dx,
            ly + GLYPH_H + 12,
            dw,
            (h - FOOT_H - PAD - (ly + GLYPH_H + 12)).max(0),
        );
        cv.fill_rect_a(lb.0, lb.1, lb.2, lb.3, ink().well, 1.0);
        frame(cv, lb, ink().hairline);
        let fits = ((lb.3 - 16) / (GLYPH_H + 4)).max(0) as usize;
        if m.log.is_empty() {
            let keeps = m.chosen_svc().is_some_and(|s| s.log.is_some());
            let why = if keeps {
                m.lang.s(Key::mon_the_log_is_empty)
            } else {
                m.lang.s(Key::mon_this_service_keeps_no_log)
            };
            cv.text(why, lb.0 + 8, lb.1 + 8, ink().dim);
        }
        for (k, l) in m
            .log
            .iter()
            .skip(m.log.len().saturating_sub(fits))
            .enumerate()
        {
            cv.text(
                &fit(l, lb.2 - 16),
                lb.0 + 8,
                lb.1 + 8 + k as i32 * (GLYPH_H + 4),
                ink().muted,
            );
        }
    }

    // Foot.
    let fy = h - FOOT_H;
    cv.hline(0, fy, w, ink().hairline, 1.0);
    let b = foot_buttons(w, h);
    let text = if m.status.is_empty() {
        m.lang.s(Key::mon_footer_servers_keys).to_string()
    } else {
        m.status.clone()
    };
    let col = if m.status.is_empty() {
        ink().muted
    } else if m.bad {
        ink().warn
    } else {
        ink().cyan
    };
    cv.text(
        &fit(&text, b[0].0 - 2 * PAD),
        PAD,
        fy + (FOOT_H - GLYPH_H) / 2,
        col,
    );
    service_buttons(cv, b, m);
}

fn state_col(state: &str, bad: bool) -> Rgb {
    match state {
        "running" => ink().cyan,
        "waiting" => ink().gold,
        _ if bad => ink().warn,
        "idle" => ink().ok,
        _ => ink().muted,
    }
}

// ── input ────────────────────────────────────────────────────────────────────

/// Evdev code of Delete (Supr).
const KEY_DELETE: u32 = 111;
const KEY_END: u32 = 107;

impl Mon {
    /// One key. Returns false when the window should close.
    fn key(
        &mut self,
        code: u32,
        shift: bool,
        rows_visible: usize,
        act: &mut dyn FnMut(&Pending) -> std::io::Result<()>,
    ) -> bool {
        if code != KEY_DELETE {
            self.pending = None;
        }
        match code {
            KEY_ESC_WL => {
                if self.tab == Tab::Procs && !self.filter.is_empty() {
                    self.filter.clear();
                    self.top = 0;
                } else {
                    return false;
                }
            }
            KEY_TAB_WL => {
                self.tab = self.tab.next();
                self.status.clear();
                self.reload_log();
            }
            KEY_UP_WL => self.move_sel(-1, rows_visible),
            KEY_DOWN_WL => self.move_sel(1, rows_visible),
            KEY_PGUP_WL => self.move_sel(-(rows_visible as i32), rows_visible),
            KEY_PGDN_WL => self.move_sel(rows_visible as i32, rows_visible),
            KEY_HOME_WL => self.move_sel(-100_000, rows_visible),
            KEY_END => self.move_sel(100_000, rows_visible),
            KEY_DELETE if self.tab == Tab::Procs => self.signal_selected(shift, act),
            KEY_BACKSPACE_WL if self.tab == Tab::Procs => {
                self.filter.pop();
                self.top = 0;
            }
            _ => match (self.tab, key_char(code)) {
                (Tab::Procs, Some(c)) if self.filter.chars().count() < MAX_FILTER => {
                    self.filter.push(c);
                    self.top = 0;
                }
                (Tab::Svcs | Tab::Servers, Some('i')) => self.service_verb(Verb::Start, act),
                (Tab::Svcs | Tab::Servers, Some('r')) => self.service_verb(Verb::Restart, act),
                (Tab::Svcs | Tab::Servers, Some('p')) => self.service_verb(Verb::Stop, act),
                _ => {}
            },
        }
        true
    }

    fn click(
        &mut self,
        w: i32,
        h: i32,
        x: i32,
        y: i32,
        act: &mut dyn FnMut(&Pending) -> std::io::Result<()>,
    ) {
        for (r, tab) in tabs(w).into_iter().zip(Tab::ALL) {
            if hit(r, x, y) {
                self.tab = tab;
                self.status.clear();
                self.reload_log();
                return;
            }
        }
        let b = foot_buttons(w, h);
        match self.tab {
            Tab::Procs => {
                if hit(b[1], x, y) {
                    return self.signal_selected(false, act);
                }
                if hit(b[2], x, y) {
                    return self.signal_selected(true, act);
                }
                let cy = HEAD_H + STRIP_H + SEARCH_H;
                if y >= cy && y < cy + COLS_H {
                    let c = columns(w);
                    self.sort = if x < PAD + PID_W {
                        Sort::Pid
                    } else if x < c[4] - 112 + 40 {
                        Sort::Name
                    } else if x < c[4] + 8 {
                        Sort::Cpu
                    } else if x < c[3] + 8 {
                        Sort::Mem
                    } else {
                        self.sort
                    };
                    self.top = 0;
                    return;
                }
                let (top, n) = proc_rows(h);
                if y >= top && y < top + n as i32 * ROW_H {
                    let k = self.top + ((y - top) / ROW_H) as usize;
                    if let Some(Item::Proc(i)) = self.items().get(k) {
                        self.sel_pid = Some(self.rows[*i].pid);
                        self.pending = None;
                    }
                }
            }
            Tab::Svcs => {
                for (r, v) in b.iter().zip([Verb::Start, Verb::Restart, Verb::Stop]) {
                    if hit(*r, x, y) {
                        return self.service_verb(v, act);
                    }
                }
                let lw = svc_list_w(w);
                let ry = HEAD_H + COLS_H + 8;
                let n = ((h - HEAD_H - FOOT_H - COLS_H - 8) / ROW_H).max(1) as usize;
                let first = self.sel_svc.saturating_sub(n.saturating_sub(1));
                if x < PAD + lw && y >= ry {
                    let k = first + ((y - ry) / ROW_H) as usize;
                    if k < self.svcs.len() {
                        self.sel_svc = k;
                        self.pending = None;
                        self.reload_log();
                    }
                }
            }
            Tab::Heap | Tab::Accesos => {}
            Tab::Servers => {
                for (r, v) in b.iter().zip([Verb::Start, Verb::Restart, Verb::Stop]) {
                    if hit(*r, x, y) {
                        return self.service_verb(v, act);
                    }
                }
                let lw = svc_list_w(w);
                let ry = HEAD_H + COLS_H + 8;
                let n = ((h - HEAD_H - FOOT_H - COLS_H - 8) / ROW_H).max(1) as usize;
                let first = self.sel_srv.saturating_sub(n.saturating_sub(1));
                if x < PAD + lw && y >= ry {
                    let k = first + ((y - ry) / ROW_H) as usize;
                    if k < self.servers.len() {
                        self.sel_srv = k;
                        self.pending = None;
                        self.reload_log();
                    }
                }
            }
        }
    }
}

// ── wayland ──────────────────────────────────────────────────────────────────

struct State {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    deco_mgr: Option<ZxdgDecorationManagerV1>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    surface: Option<wl_surface::WlSurface>,
    xdg_surface: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    decoration: Option<ZxdgToplevelDecorationV1>,
    pending: (i32, i32),
    w: u32,
    h: u32,
    map: *mut u8,
    len: usize,
    buffer: Option<wl_buffer::WlBuffer>,
    mon: Mon,
    prev: Prev,
    shift: bool,
    ptr: (f64, f64),
    done: bool,
}

impl State {
    fn rows_visible(&self) -> usize {
        proc_rows(self.h as i32).1
    }

    fn render(&mut self) {
        let (Some(surface), Some(buf)) = (self.surface.clone(), self.buffer.clone()) else {
            return;
        };
        if self.map.is_null() {
            return;
        }
        let Some(mut cv) = Canvas::try_new(self.w as usize, self.h as usize) else {
            return;
        };
        cv.set_square(true);
        draw(&mut cv, self.w as i32, self.h as i32, &self.mon);
        // SAFETY: `map` is the `len` bytes mapped for this surface's buffer.
        let data = unsafe { std::slice::from_raw_parts_mut(self.map, self.len) };
        if cv.blit_argb(data) {
            surface.attach(Some(&buf), 0, 0);
            surface.damage_buffer(0, 0, self.w as i32, self.h as i32);
            surface.commit();
        }
    }

    fn configure(&mut self, qh: &QueueHandle<State>) {
        let Some(shm) = self.shm.clone() else { return };
        let (pw, ph) = self.pending;
        let w = if pw > 0 { pw as u32 } else { DEFAULT_W };
        let h = if ph > 0 { ph as u32 } else { DEFAULT_H };
        if fill_guard::check_buffer(w as usize, h as usize).is_err() {
            return;
        }
        if self.w != w || self.h != h {
            let Some(geom) = lproc::pool_geometry(w, h) else {
                return;
            };
            let Some((map, fd)) = map_shm_pool(geom.frame_size, "lunarmon") else {
                return;
            };
            if let Some(b) = self.buffer.take() {
                b.destroy();
            }
            if !self.map.is_null() {
                unsafe { libc::munmap(self.map as *mut libc::c_void, self.len) };
            }
            let pool = shm.create_pool(fd.as_fd(), geom.frame_size as i32, qh, ());
            self.buffer = Some(pool.create_buffer(
                0,
                w as i32,
                h as i32,
                geom.stride as i32,
                wl_shm::Format::Argb8888,
                qh,
                (),
            ));
            pool.destroy();
            self.map = map;
            self.len = geom.frame_size;
            self.w = w;
            self.h = h;
            let n = self.rows_visible();
            self.mon.keep_visible(n);
        }
        self.render();
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        st: &mut Self,
        reg: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<State>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = ev
        {
            match interface.as_str() {
                "wl_compositor" => st.compositor = Some(reg.bind(name, version.min(4), qh, ())),
                "wl_shm" => st.shm = Some(reg.bind(name, 1, qh, ())),
                "xdg_wm_base" => st.wm_base = Some(reg.bind(name, version.min(2), qh, ())),
                "zxdg_decoration_manager_v1" => st.deco_mgr = Some(reg.bind(name, 1, qh, ())),
                "wl_seat" if st.seat.is_none() => {
                    st.seat = Some(reg.bind(name, version.min(5), qh, ()))
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        ev: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = ev {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for State {
    fn event(
        st: &mut Self,
        xs: &xdg_surface::XdgSurface,
        ev: xdg_surface::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<State>,
    ) {
        if let xdg_surface::Event::Configure { serial } = ev {
            xs.ack_configure(serial);
            st.configure(qh);
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for State {
    fn event(
        st: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        ev: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        match ev {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                st.pending = (
                    if width > 0 { width.max(MIN_W) } else { 0 },
                    if height > 0 { height.max(MIN_H) } else { 0 },
                );
            }
            xdg_toplevel::Event::Close => st.done = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        st: &mut Self,
        seat: &wl_seat::WlSeat,
        ev: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<State>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = ev
        {
            if caps.contains(wl_seat::Capability::Keyboard) && st.keyboard.is_none() {
                st.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Pointer) && st.pointer.is_none() {
                st.pointer = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(
        st: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        ev: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        match ev {
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => {
                st.shift = mods_depressed & 1 != 0
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(wl_keyboard::KeyState::Pressed),
                ..
            } => {
                let n = st.rows_visible();
                if !st.mon.key(key, st.shift, n, &mut act_for_real) {
                    st.done = true;
                }
                st.render();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        st: &mut Self,
        _: &wl_pointer::WlPointer,
        ev: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        match ev {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            }
            | wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => st.ptr = (surface_x, surface_y),
            wl_pointer::Event::Button {
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } => {
                let (x, y) = (st.ptr.0 as i32, st.ptr.1 as i32);
                st.mon
                    .click(st.w as i32, st.h as i32, x, y, &mut act_for_real);
                st.render();
            }
            wl_pointer::Event::Axis { value, .. } => {
                let n = st.rows_visible();
                match st.mon.tab {
                    Tab::Procs => st.mon.scroll(if value > 0.0 { 3 } else { -3 }, n),
                    Tab::Svcs | Tab::Servers => {
                        st.mon.move_sel(if value > 0.0 { 1 } else { -1 }, n)
                    }
                    Tab::Heap | Tab::Accesos => {}
                }
                st.render();
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(State: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(State: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(State: ignore wl_buffer::WlBuffer);
wayland_client::delegate_noop!(State: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(State: ignore ZxdgDecorationManagerV1);
wayland_client::delegate_noop!(State: ignore ZxdgToplevelDecorationV1);

// ── main ─────────────────────────────────────────────────────────────────────

/// A made-up machine, for `--dump` and the tests: two samples a second apart.
///
/// The language is an argument and not `Lang::current()` so that a test says
/// which language it is reading: the host's `/etc/eclipse/locale` decides what
/// `Lang::current()` answers, and a fixture that asked it would make every
/// test here depend on the machine it runs on. `--dump` passes the real one.
fn sample_mon(lang: Lang) -> Mon {
    let mut m = Mon::new();
    m.lang = lang;
    let mut prev = Prev::default();
    let p = |pid: i32, comm: &str, ticks: u64, threads: u32, rss_mib: u64, cmd: &str| {
        (
            ProcStat {
                pid,
                comm: comm.into(),
                state: 'S',
                ppid: 1,
                ticks,
                threads,
                rss: rss_mib * 256,
                start: 0,
            },
            cmd.to_string(),
        )
    };
    let procs = |k: u64| {
        vec![
            p(1, "eclipse-init", 100, 1, 2, "/sbin/init"),
            p(401, "lunarnet", 20, 1, 3, "/usr/bin/lunarnet --service"),
            p(433, "hunterd", 3300 + k, 6, 41, "/sbin/hunterd"),
            p(455, "ntpd", 50, 1, 1, "ntpd -n -p pool.ntp.org"),
            p(
                598,
                "pulseaudio",
                1900 + k * 2,
                3,
                14,
                "pulseaudio --system",
            ),
            p(612, "labwc", 16000 + k * 15, 4, 96, "labwc"),
            p(640, "lunarbar", 4700 + k * 4, 2, 22, "lunarbar"),
            p(1388, "foot", 200, 3, 24, "foot"),
            p(
                1412,
                "firefox",
                25_100 + k * 57,
                58,
                612,
                "/usr/lib/firefox/firefox",
            ),
            p(
                1450,
                "Web Content",
                9000 + k * 30,
                22,
                310,
                "/usr/lib/firefox/firefox -contentproc",
            ),
            p(1520, "lunarfile", 100, 2, 18, "lunarfile"),
            p(1601, "lunarnet", 2, 1, 9, "lunarnet"),
            p(
                231,
                "udrv-virtio-blk",
                900 + k * 3,
                3,
                4,
                "/bin/udrv-virtio-blk 1",
            ),
            p(
                240,
                "eclipse-netstack",
                700 + k * 2,
                1,
                6,
                "/bin/eclipse-netstack 0 10.0.9.15/24",
            ),
            p(
                263,
                "udrv-virtio-net",
                400 + k,
                3,
                3,
                "/bin/udrv-virtio-net 0 stack=3",
            ),
        ]
    };
    let stat = |k: u64| {
        format!(
            "cpu  0 0 0 0 0\ncpu0 {} 0 0 {} 0\ncpu1 {} 0 0 {} 0\ncpu2 {} 0 0 {} 0\ncpu3 {} 0 0 {} 0\n",
            k * 31, 1000 + k * 69, k * 18, 1000 + k * 82, k * 27, 1000 + k * 73, k * 14, 1000 + k * 86
        )
    };
    let mem = "MemTotal: 8178432 kB\nMemFree: 4508876 kB\nMemAvailable: 5976883 kB\nCached: 1468006 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n";
    let net = |k: u64| {
        format!("Inter-|\n face |\n    lo: 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n  eth0: {} 0 0 0 0 0 0 0 {} 0 0 0 0 0 0 0\n", k * 1_258_291, k * 86_016)
    };
    let disk = |k: u64| {
        format!(
            "   3       0 sda {} 0 {} 0 {} 0 {} 0 0 0 0\n",
            k * 10,
            k * 6963,
            k * 3,
            k * 440
        )
    };
    let windows = vec![
        (
            "firefox".to_string(),
            "Inicio — Mozilla Firefox".to_string(),
        ),
        ("foot".to_string(), "~".to_string()),
        ("lunarfile".to_string(), "/root".to_string()),
    ];
    let svcs = "# x\nmounts\toneshot\tidle\t-\t1\t-\t-\t/usr/local/bin/eclipse-mounts\nudhcpc\trespawn\trunning\t401\t1\t1793854000\t-\t/usr/local/bin/eclipse-udhcpc\nntpd\trespawn\trunning\t455\t1\t1793854060\t/tmp/ntpd.log\t/usr/local/bin/eclipse-ntpd\ndbus\trespawn\trunning\t470\t1\t1793854000\t-\t/usr/local/bin/eclipse-dbus\nnotify\trespawn\trunning\t488\t1\t1793854000\t-\t/usr/local/bin/eclipse-notify\nseatd\trespawn\trunning\t502\t1\t1793854000\t-\t/usr/local/bin/eclipse-seatd\nlabwc\trespawn\trunning\t612\t1\t1793854000\t/tmp/labwc.log\t/usr/local/bin/labwc\npulseaudio\trespawn\trunning\t598\t2\t1793856000\t-\t/usr/local/bin/eclipse-pulseaudio\nhunterd\trespawn\trunning\t433\t1\t1793854000\t-\t/sbin/hunterd\nportal\trespawn\twaiting\t-\t4\t-\t-\t/usr/local/bin/eclipse-portal\nollama\trespawn\tgiven-up\t-\t20\t-\t/tmp/ollama.log\t/usr/local/bin/eclipse-ollama\nsshd\trespawn\tstopped\t-\t1\t-\t-\t/usr/sbin/sshd -D\nublk\trespawn\trunning\t231\t2\t1793865100\t/tmp/ublk.log\t/usr/local/bin/eclipse-ublk\tvirtio-blk@1\nunet\trespawn\trunning\t240\t1\t1793854000\t/tmp/unet.log\t/usr/local/bin/eclipse-unet\tvirtio-net@0\n";
    let t0 = Instant::now();
    m.sample(
        &mut prev,
        t0,
        &stat(0),
        mem,
        &net(0),
        &disk(0),
        procs(0),
        &windows,
        svcs,
    );
    m.sample(
        &mut prev,
        t0 + Duration::from_secs(1),
        &stat(1),
        mem,
        &net(1),
        &disk(1),
        procs(1),
        &windows,
        svcs,
    );
    let said = [
        Said::parse("driver.virtio-blk@1", "pid=231\nprogram=udrv-virtio-blk\ndevice=virtio-blk@1\nserves=kernel\nsectors=1048576\n"),
        Said::parse(
            "stack.virtio-net@0",
            "pid=240\nprogram=eclipse-netstack\ndevice=virtio-net@0\nmac=52:54:00:12:34:57\naddr=10.0.9.15/24\ndriver_pid=263\ndriver_starts=3\n",
        ),
        Said::parse("driver.virtio-net@0", "pid=263\nprogram=udrv-virtio-net\ndevice=virtio-net@0\nserves=stack\nmac=52:54:00:12:34:57\n"),
    ];
    let kernel = servers::Kernel {
        ifaces: vec![("eth0".into(), "52:54:00:12:34:56".into())],
        disks: vec![
            ("sda".into(), "67108864".into()),
            ("vdb".into(), "1048576".into()),
        ],
    };
    m.fold_servers(&said, &kernel);
    m.m.iface = "eth0".into();
    m.m.addr = "10.0.2.15/24".into();
    m.m.root_pct = Some(41);
    m.m.uptime = "3 h 12 min".into();
    // Los decimales del volcado se escriben como los escribe el idioma, igual
    // que los de la máquina de verdad: si no, el volcado en inglés enseña una
    // coma castellana que el panel ya no pinta.
    m.m.load = m.lang.decimals("0.84 0.61 0.52".to_string());
    m.now_wall = 1_793_865_520;
    m.sel_pid = Some(1412);
    m.sel_svc = 2;
    m.log = vec![
        "ntpd: setting time to 2026-11-05 07:41:02".into(),
        "ntpd: reply from 162.159.200.1: offset:+0.0031".into(),
        "ntpd: reply from 162.159.200.123: offset:+0.0029".into(),
        "ntpd: adjusting clock by 0.003s".into(),
    ];
    // eshell: one session open, and a morning's record.
    let t = m.now_wall;
    let ip = "192.168.1.23".parse().unwrap();
    let h = |s: u8| lunarbar::identidad::Identidad::de_semilla(&[s; 32]).huella();
    let (rtx, lab, x) = (h(0x31), h(0x42), h(0x77));
    m.abiertas = sesion::lee_registro(&sesion::linea_registro(
        t - 134,
        "abierta",
        "taller-rtx",
        Some(&rtx),
        ip,
        "terminal",
    ));
    m.accesos = sesion::lee_registro(
        &[
            sesion::linea_registro(
                t - 5400,
                "entra",
                "taller-rtx",
                Some(&rtx),
                ip,
                "orden: df -h /",
            ),
            sesion::linea_registro(t - 5399, "sale", "taller-rtx", Some(&rtx), ip, "1 s"),
            sesion::linea_registro(
                t - 3000,
                "rechazada",
                "-",
                None,
                "192.168.1.77".parse().unwrap(),
                "saludo: no es la máquina que se buscaba",
            ),
            sesion::linea_registro(
                t - 2400,
                "rechazada",
                "visita",
                Some(&x),
                "192.168.1.77".parse().unwrap(),
                "no conocida",
            ),
            sesion::linea_registro(
                t - 1900,
                "entra",
                "portatil-lab",
                Some(&lab),
                "192.168.1.41".parse().unwrap(),
                "terminal",
            ),
            sesion::linea_registro(
                t - 700,
                "cortada",
                "portatil-lab",
                Some(&lab),
                "192.168.1.41".parse().unwrap(),
                "sin «puede entrar» · 20 min",
            ),
            sesion::linea_registro(t - 134, "entra", "taller-rtx", Some(&rtx), ip, "terminal"),
        ]
        .concat(),
    );
    // The heap as a desktop that grew once and gave most of it back.
    for k in 0..30u64 {
        m.fold_kheap(sysmon::parse_kheap(&format!(
            "KernelHeapUsed: {} kB\nKernelHeapTotal: {} kB\nKernelHeapGivenBack: 32768 kB\n\
             KernelHeapRounded: 61440 kB\nKernelHeapFrontCache: 812 kB\nKernelHeapGrown: 32768 kB\n\
             KernelHeapReleasable: 16384 kB\nKernelHeapLimit: 2097152 kB\nKernelHeapLargestFree: 262144 kB\n\
             KernelHeapGrowRefusals: 0 (never refused)\nfree blocks by size:\n        16B x 310\n      4096B x 21\n  \
             268435456B x 1\nheap regions: 2 on record\n  #0   [0xffffff0000200000, 0xffffff0020200000)  512 MiB\n  \
             #1   [0xffff800100000000, 0xffff800102000000)  32 MiB\nlive by size class:\n  <=        64B x 120000   (<= 7 MiB)\n  \
             <=      4096B x 3000     (<= 11 MiB)\n",
            40_000 + k * 300,
            if k < 12 { 524_288 } else { 557_056 },
        )));
    }
    m
}

fn dump(spec: &str) -> ! {
    let mut parts = spec.split(':');
    let path = parts.next().unwrap_or("lunarmon.raw");
    let (w, h) = parts
        .next()
        .and_then(|d| d.split_once('x'))
        .and_then(|(a, b)| Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?)))
        .unwrap_or((DEFAULT_W as usize, DEFAULT_H as usize));
    if fill_guard::check_buffer(w, h).is_err() {
        std::process::exit(1);
    }
    let mut m = sample_mon(Lang::current());
    match parts.next() {
        Some("servicios") => m.tab = Tab::Svcs,
        Some("heap") => m.tab = Tab::Heap,
        Some("accesos") => m.tab = Tab::Accesos,
        Some("servidores") => {
            m.tab = Tab::Servers;
            m.sel_srv = m
                .servers
                .iter()
                .position(|s| s.service == "unet")
                .unwrap_or(0);
            m.log = vec![
                "eclipse-netstack: card 0 (52-54-00-12-34-57) is 10.0.9.15/24".into(),
                "eclipse-netstack: the driver is gone (PEER_CLOSED, signal: 9 (SIGKILL)); starting another".into(),
                "eclipse-netstack: the driver is gone (PEER_CLOSED, signal: 9 (SIGKILL)); starting another".into(),
            ];
        }
        _ => {}
    }
    let mut cv = Canvas::try_new(w, h).unwrap_or_else(|| std::process::exit(1));
    cv.set_square(true);
    draw(&mut cv, w as i32, h as i32, &m);
    let mut buf = vec![0u8; w * h * 4];
    if !cv.blit_argb(&mut buf) || std::fs::write(path, &buf).is_err() {
        eprintln!("lunarmon: could not write {path}");
        std::process::exit(1);
    }
    println!("lunarmon: wrote {path} ({w}x{h} ARGB8888)");
    std::process::exit(0);
}

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        None => {}
        Some("--dump") => dump(&args.next().unwrap_or_else(|| "lunarmon.raw".into())),
        Some("--servicios" | "--servidores" | "--heap" | "--accesos") => {}
        Some(_) => {
            eprintln!("usage: lunarmon [--servicios | --servidores | --heap | --accesos | --dump PATH:WxH[:servicios|:servidores|:heap|:accesos]]");
            std::process::exit(2);
        }
    }
    let mut mon = Mon::new();
    mon.lang = Lang::current();
    match std::env::args().nth(1).as_deref() {
        Some("--servicios") => mon.tab = Tab::Svcs,
        Some("--servidores") => mon.tab = Tab::Servers,
        Some("--heap") => mon.tab = Tab::Heap,
        Some("--accesos") => mon.tab = Tab::Accesos,
        _ => {}
    }
    let mut prev = Prev::default();
    mon.sample_live(&mut prev);
    let mut st = State {
        compositor: None,
        shm: None,
        wm_base: None,
        deco_mgr: None,
        seat: None,
        keyboard: None,
        pointer: None,
        surface: None,
        xdg_surface: None,
        toplevel: None,
        decoration: None,
        pending: (0, 0),
        w: 0,
        h: 0,
        map: std::ptr::null_mut(),
        len: 0,
        buffer: None,
        mon,
        prev,
        shift: false,
        ptr: (0.0, 0.0),
        done: false,
    };
    let Ok(conn) = lunarbar::wl::connect() else {
        eprintln!("lunarmon: no Wayland compositor found");
        std::process::exit(1);
    };
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    if queue.roundtrip(&mut st).is_err() {
        std::process::exit(1);
    }
    let (Some(comp), Some(wm)) = (st.compositor.clone(), st.wm_base.clone()) else {
        eprintln!("lunarmon: compositor lacks xdg-shell");
        std::process::exit(1);
    };
    let surface = comp.create_surface(&qh, ());
    let xs = wm.get_xdg_surface(&surface, &qh, ());
    let top = xs.get_toplevel(&qh, ());
    top.set_title(Lang::current().s(Key::mon_system_monitor).into());
    top.set_app_id("lunarmon".into());
    top.set_min_size(MIN_W, MIN_H);
    if let Some(mgr) = &st.deco_mgr {
        let d = mgr.get_toplevel_decoration(&top, &qh, ());
        d.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        st.decoration = Some(d);
    }
    surface.commit();
    st.surface = Some(surface);
    st.xdg_surface = Some(xs);
    st.toplevel = Some(top);
    if queue.roundtrip(&mut st).is_err() {
        std::process::exit(1);
    }

    // Events, and a fresh sample every second.
    let mut last = Instant::now();
    while !st.done {
        let _ = conn.flush();
        let wait = Duration::from_secs(1)
            .saturating_sub(last.elapsed())
            .as_millis() as i32;
        if let Some(guard) = queue.prepare_read() {
            let mut pfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let n = unsafe { libc::poll(&mut pfd, 1, wait.max(1)) };
            if n > 0 && pfd.revents & libc::POLLIN != 0 {
                let _ = guard.read();
            } else {
                drop(guard);
            }
        }
        if queue.dispatch_pending(&mut st).is_err() {
            break;
        }
        if last.elapsed() >= Duration::from_secs(1) {
            last = Instant::now();
            let mut prev = std::mem::take(&mut st.prev);
            st.mon.sample_live(&mut prev);
            st.prev = prev;
            // A status line is news for a few seconds, not for ever.
            if st
                .mon
                .pending
                .as_ref()
                .is_none_or(|(_, at)| at.elapsed() > Duration::from_secs(4))
            {
                st.mon.pending = None;
            }
            st.render();
        }
    }
    if let Some(d) = st.decoration.take() {
        d.destroy();
    }
    if let Some(t) = st.toplevel.take() {
        t.destroy();
    }
    if let Some(x) = st.xdg_surface.take() {
        x.destroy();
    }
    if let Some(s) = st.surface.take() {
        s.destroy();
    }
    let _ = conn.flush();
}

// ── tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn nothing(_: &Pending) -> std::io::Result<()> {
        Ok(())
    }

    /// Lines copied from a `/proc/kheap` of the hardware (2026-12-21).
    #[test]
    fn a_holder_is_named_by_the_frame_that_is_not_the_allocator() {
        // The allocator's own plumbing is skipped: `finish_grow` is where
        // every `Vec` that grows ends up and names nothing.
        assert_eq!(
            holder_name(
                "0xffffff000072e3f9 <<alloc::raw_vec::RawVecInner>::finish_grow+0x69> \
                 0xffffff00007335d2 <<alloc::raw_vec::RawVecInner<_>>::reserve::\
                 do_reserve_and_handle::<alloc::alloc::Global>+0x52> \
                 0xffffff000081593c <<zcore_drivers::utils::graphic_console::\
                 LinearScrollbackBuffer>::present+0xbcc>"
            ),
            "present+0xbcc"
        );
        // A plain function, with its module path dropped and its offset kept.
        assert_eq!(
            holder_name(
                "0xffffff0000254135 <kernel_hal::common::console::vt_write_str_impl+0x175>"
            ),
            "vt_write_str_impl+0x175"
        );
        // Nothing the kernel could symbolise: show the address rather than
        // an empty row, and never panic on it.
        assert_eq!(
            holder_name("0xffffff0000254135 0xffffff0000254140"),
            "0xffffff0000254135"
        );
        assert_eq!(holder_name(""), "?");
        assert_eq!(holder_name("<>"), "<>");
    }

    #[test]
    fn two_samples_give_shares_rates_and_the_windows_first() {
        let m = sample_mon(Lang::Es);
        // labwc: 15 ticks in a second, 15 % of one CPU.
        let labwc = m.rows.iter().find(|r| r.name == "labwc").unwrap();
        assert!((labwc.cpu - 15.0).abs() < 0.01, "{}", labwc.cpu);
        assert_eq!(m.m.cores.len(), 4);
        assert!((m.m.cores[0] - 31.0).abs() < 0.01);
        assert!((m.m.net_down - 1_258_291.0).abs() < 1.0);
        assert!((m.m.disk_read - 6963.0 * 512.0).abs() < 1.0);
        let items = m.items();
        assert_eq!(
            items[0],
            Item::Section(m.lang.s(Key::mon_applications_with_a_window))
        );
        let first = match &items[1] {
            Item::Proc(i) => &m.rows[*i],
            _ => panic!(),
        };
        assert_eq!(first.name, "firefox", "the busiest application first");
        assert!(first.window.as_deref().unwrap().contains("Firefox"));
        assert!(items.contains(&Item::Section(m.lang.s(Key::mon_system))));
        assert_eq!(m.svcs.len(), 14);
    }

    #[test]
    fn typing_filters_and_esc_clears_then_closes() {
        let mut m = sample_mon(Lang::Es);
        for c in "hunt".chars() {
            m.filter.push(c);
        }
        let pids = m.shown_pids();
        assert_eq!(pids, vec![433]);
        assert!(m.key(KEY_ESC_WL, false, 10, &mut nothing));
        assert!(m.filter.is_empty());
        assert!(!m.key(KEY_ESC_WL, false, 10, &mut nothing));
        // A PID is a filter too.
        m.filter = "612".into();
        assert_eq!(m.shown_pids(), vec![612]);
    }

    #[test]
    fn ending_what_the_desktop_stands_on_asks_twice() {
        let mut m = sample_mon(Lang::Es);
        let mut done = Vec::new();
        m.sel_pid = Some(612); // labwc
        m.signal_selected(false, &mut |p| {
            done.push(p.clone());
            Ok(())
        });
        assert!(done.is_empty() && m.bad, "{}", m.status);
        m.signal_selected(false, &mut |p| {
            done.push(p.clone());
            Ok(())
        });
        assert_eq!(done, vec![Pending::Signal(612, false)]);
        // Anything else goes at once, and init is never signalled.
        m.sel_pid = Some(1388);
        m.signal_selected(true, &mut |p| {
            done.push(p.clone());
            Ok(())
        });
        assert_eq!(done.last(), Some(&Pending::Signal(1388, true)));
        m.sel_pid = Some(1);
        let n = done.len();
        m.signal_selected(true, &mut |p| {
            done.push(p.clone());
            Ok(())
        });
        assert_eq!(done.len(), n);
    }

    #[test]
    fn services_take_start_stop_restart_and_a_oneshot_none() {
        let mut m = sample_mon(Lang::Es);
        m.tab = Tab::Svcs;
        let mut asked = Vec::new();
        m.sel_svc = m.svcs.iter().position(|s| s.name == "ntpd").unwrap();
        m.key(25, false, 10, &mut |p| {
            asked.push(p.clone());
            Ok(())
        }); // P
        assert_eq!(asked, vec![Pending::Service("ntpd".into(), Verb::Stop)]);
        m.sel_svc = 0; // mounts, a oneshot
        m.service_verb(Verb::Restart, &mut |p| {
            asked.push(p.clone());
            Ok(())
        });
        assert_eq!(asked.len(), 1);
        assert!(m.bad);
        // Starting labwc needs no second press; stopping it does.
        m.sel_svc = m.svcs.iter().position(|s| s.name == "labwc").unwrap();
        m.service_verb(Verb::Start, &mut |p| {
            asked.push(p.clone());
            Ok(())
        });
        m.service_verb(Verb::Stop, &mut |p| {
            asked.push(p.clone());
            Ok(())
        });
        assert_eq!(asked.len(), 2);
        // A failure says so.
        m.sel_svc = m.svcs.iter().position(|s| s.name == "ntpd").unwrap();
        m.service_verb(Verb::Restart, &mut |_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });
        assert!(m.bad && m.status.starts_with(m.lang.s(Key::mon_could_not)));
    }

    #[test]
    fn the_servers_are_the_services_with_a_device_and_their_buttons_act_on_the_service() {
        let mut m = sample_mon(Lang::Es);
        assert_eq!(
            m.servers
                .iter()
                .map(|s| s.service.as_str())
                .collect::<Vec<_>>(),
            ["ublk", "unet"]
        );
        let blk = &m.servers[0];
        assert_eq!(blk.gives, Gives::Disk(Some("vdb".into()), 1_048_576));
        assert_eq!(blk.restarts(), 1);
        let net = &m.servers[1];
        assert_eq!(net.program, "eclipse-netstack");
        assert_eq!((net.driver_pid, net.driver_restarts), (Some(263), 2));
        assert_eq!(
            gives_long(&net.gives, Lang::Es),
            "pila propia 10.0.9.15/24 · 52:54:00:12:34:57"
        );
        // Tab goes round all four views.
        m.key(KEY_TAB_WL, false, 10, &mut nothing);
        assert_eq!(m.tab, Tab::Svcs);
        m.key(KEY_TAB_WL, false, 10, &mut nothing);
        assert_eq!(m.tab, Tab::Servers);
        m.move_sel(1, 10);
        let mut asked = Vec::new();
        m.key(19, false, 10, &mut |p| {
            asked.push(p.clone());
            Ok(())
        }); // R
        assert_eq!(asked, vec![Pending::Service("unet".into(), Verb::Restart)]);
        m.key(KEY_TAB_WL, false, 10, &mut nothing);
        assert_eq!(m.tab, Tab::Heap);
        m.key(KEY_TAB_WL, false, 10, &mut nothing);
        assert_eq!(m.tab, Tab::Accesos);
        m.key(KEY_TAB_WL, false, 10, &mut nothing);
        assert_eq!(m.tab, Tab::Procs);
    }

    #[test]
    fn a_click_picks_the_tab_the_sort_and_the_row() {
        let (w, h) = (1180, 760);
        let mut m = sample_mon(Lang::Es);
        let t = tabs(w);
        m.click(w, h, t[1].0 + 4, t[1].1 + 4, &mut nothing);
        assert_eq!(m.tab, Tab::Svcs);
        m.click(w, h, t[0].0 + 4, t[0].1 + 4, &mut nothing);
        let cy = HEAD_H + STRIP_H + SEARCH_H + 4;
        m.click(w, h, columns(w)[3] - 10, cy, &mut nothing);
        assert_eq!(m.sort, Sort::Mem);
        m.click(w, h, PAD + 4, cy, &mut nothing);
        assert_eq!(m.sort, Sort::Pid);
        let (top, _) = proc_rows(h);
        // Row 0 is the section; row 1 the first application.
        m.click(w, h, 300, top + ROW_H + 4, &mut nothing);
        assert_eq!(
            m.selected_row().map(|r| r.name.as_str()),
            Some("foot"),
            "by PID, foot (1388) is the first app"
        );
    }

    #[test]
    fn arrows_walk_the_list_and_keep_the_selection_on_screen() {
        let mut m = sample_mon(Lang::Es);
        m.sel_pid = None;
        m.move_sel(1, 3);
        let first = m.sel_pid;
        assert!(first.is_some());
        for _ in 0..20 {
            m.move_sel(1, 3);
        }
        let pids = m.shown_pids();
        assert_eq!(m.sel_pid, pids.last().copied());
        assert!(m.top > 0, "scrolled to follow it");
    }

    #[test]
    fn every_size_and_tab_draws_without_a_panic() {
        let mut m = sample_mon(Lang::Es);
        for tab in Tab::ALL {
            m.tab = tab;
            for (w, h) in [(1180, 760), (800, 560), (1920, 1080)] {
                draw(&mut Canvas::new(w as usize, h as usize), w, h, &m);
            }
        }
        let mut empty = Mon::new();
        for tab in Tab::ALL {
            empty.tab = tab;
            draw(&mut Canvas::new(800, 560), 800, 560, &empty);
        }
    }

    #[test]
    fn english_is_the_same_monitor_in_other_words() {
        let mut m = sample_mon(Lang::Es);
        m.lang = Lang::En;
        let sections: Vec<_> = m
            .items()
            .into_iter()
            .filter_map(|i| {
                if let Item::Section(s) = i {
                    Some(s)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(sections, ["APPLICATIONS · with a window", "SYSTEM"]);
        m.sel_pid = None;
        m.signal_selected(false, &mut |_| Ok(()));
        assert_eq!(m.status, "pick a process from the list");
        for tab in Tab::ALL {
            m.tab = tab;
            draw(&mut Canvas::new(1180, 760), 1180, 760, &m);
        }
    }

    /// Los decimales del panel llevaban la coma castellana fija, así que una
    /// sesión en inglés leía `2,1 GiB` y `14,2 %`. Es el mismo reparto que ya
    /// hace lunarfile con los tamaños de fichero.
    #[test]
    fn the_numbers_are_written_the_way_the_language_writes_them() {
        assert_eq!(pct(14.25, Lang::Es), "14,2 %");
        assert_eq!(pct(14.25, Lang::En), "14.2 %");
        assert_eq!(sysmon::fmt_kib(2_202_009, Lang::Es), "2,1 GiB");
        assert_eq!(sysmon::fmt_kib(2_202_009, Lang::En), "2.1 GiB");

        // Y el volcado se arma con el idioma ya puesto, porque si no enseña
        // una coma que el panel de verdad ya no pinta. Se comprueban los dos
        // idiomas aquí mismo, que es lo que el `Lang::current()` de antes no
        // podía: solo medía el idioma de la máquina que corre el test.
        for lang in [Lang::Es, Lang::En] {
            let m = sample_mon(lang);
            let point = lang.decimal_point();
            assert!(
                m.m.load.contains(point),
                "la media de carga {:?} no usa el separador {point:?}",
                m.m.load
            );
        }
    }
}
