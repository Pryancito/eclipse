//! lunarburner — writes an image to a USB stick: the window Eclipse OS opens
//! for «Grabar ISO en un USB».
//!
//! An image (`.iso`, `.img`) and the sticks that are plugged in; Space marks
//! the ones it goes on, Intro asks once, and then each stick has its own bar
//! while the bytes go down and are read back and compared. Nothing is written
//! before the question is answered.
//!
//! **The list is the kernel's answer, not a guess from the name**: a disk is
//! in it when `/sys/block/<disk>/removable` says 1 (`lunarbar::usb`), which is
//! what a stick says and what the disk the machine boots off does not. `sdb`
//! is a SATA disk as readily as a stick, so the name is never the question.
//!
//! **The writing itself is pop-os/popsicle's** (`popsicle::process`, our fork
//! in `tools/popsicle`): chunked `O_DIRECT` writes, one thread per stick, and
//! the read-back comparison. The window, the list, the texts and the
//! partition-table re-read are ours. The same engine runs behind the
//! `popsicle` CLI of the image, so a stick written from the window and one
//! written from a terminal are written by the same code.
//!
//! Esc closes while nothing is being written, and stops the writing while it
//! is. `--dump PATH:WxH` renders a made-up machine to a raw ARGB8888 file,
//! with no compositor.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunarbar::draw::{Canvas, Rgb, GLYPH_H, GLYPH_W};
use lunarbar::fill_guard;
use lunarbar::glass::{self, ink};
use lunarbar::i18n::{Key, Lang};
use lunarbar::keys::{
    KEY_DOWN_WL, KEY_ENTER_WL, KEY_ESC_WL, KEY_KPENTER_WL, KEY_SPACE_WL, KEY_TAB_WL, KEY_UP_WL,
};
use lunarbar::proc::{self, map_shm_pool};
use lunarbar::usb::{self, Stick};
use wayland_client::{
    protocol::{
        wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    },
    Connection, Dispatch, QueueHandle, WEnum,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

// ── look ─────────────────────────────────────────────────────────────────────

const MARGIN: i32 = 48;
const PANEL_MAX_W: i32 = 860;
const HEAD_H: i32 = 48;
const FOOT_H: i32 = 56;
const PAD: i32 = 16;
const ROW_H: i32 = 52;
const SEC_HEAD_H: i32 = 32;
const FIELD_H: i32 = 32;
const BTN_W: i32 = 140;
const BTN_H: i32 = 32;
/// The square that says whether a stick is marked.
const MARK: i32 = 16;
/// Room kept for the list, in rows: more sticks than this and it scrolls.
const ROWS_MAX: usize = 6;

/// `BLKRRPART`: read this disk's partition table again. The nodes of the
/// partitions a fresh image brought do not exist until something asks for
/// this, because this kernel does not re-read a disk when whoever was
/// writing it closes it (Linux does); without it a stick has to be unplugged
/// and plugged back in before it can be mounted.
///
/// `libc::Ioctl` and not a number of our own: musl types the request as a
/// SIGNED int and glibc as an unsigned long, so a constant typed by hand
/// builds on the machine it was written on and not on the one the image is
/// cross-compiled for.
const BLKRRPART: libc::Ioctl = 0x125f;

type Rect = (i32, i32, i32, i32);

fn hit(r: Rect, x: i32, y: i32) -> bool {
    x >= r.0 && x < r.0 + r.2 && y >= r.1 && y < r.1 + r.3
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

// ── the model ────────────────────────────────────────────────────────────────

/// What the window is doing. Only `Burning` has a thread behind it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Choosing the image and the sticks.
    Pick,
    /// The question, which nothing goes past unanswered.
    Confirm,
    /// Writing, then reading back.
    Burning,
    /// Finished, however it finished.
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Image,
    List,
    Rescan,
    Burn,
}

const ORDER: [Focus; 4] = [Focus::Image, Focus::List, Focus::Rescan, Focus::Burn];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tone {
    Plain,
    Good,
    Bad,
}

/// How one stick's writing is going.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Writing,
    Checking,
    Ok,
    Failed,
}

/// One stick being written, as its row shows it.
#[derive(Clone, Debug)]
struct Job {
    name: String,
    dev: PathBuf,
    /// Bytes of the image done in this step.
    done: u64,
    step: Step,
    /// What went wrong, for the row that failed.
    why: String,
}

impl Job {
    fn frac(&self, total: u64) -> f32 {
        match self.step {
            Step::Ok => 1.0,
            _ if total == 0 => 0.0,
            _ => (self.done as f32 / total as f32).clamp(0.0, 1.0),
        }
    }
}

/// What the writing threads say, each note naming the stick it is about by
/// its place in `jobs`.
#[derive(Debug)]
enum Note {
    /// Bytes done.
    Set(usize, u64),
    /// `popsicle`'s own word for what a stick is doing now: `V` is the
    /// read-back, `E` an error with its text.
    Message(usize, String, String),
    /// Every stick is finished, with the engine's verdict for the run.
    Ended(Option<String>),
    /// A stick's partition table was read again, or could not be.
    Reread(usize, bool),
}

/// What `popsicle::process` writes one stick's progress to: the channel the
/// window reads in its own loop. The engine calls this from the thread that
/// writes that stick, so there is one of these per stick and they never
/// touch each other.
struct Sink {
    which: usize,
    tx: Sender<Note>,
}

impl popsicle::Progress for Sink {
    fn message(&mut self, kind: &str, message: &str) {
        let _ = self.tx.send(Note::Message(
            self.which,
            kind.to_string(),
            message.to_string(),
        ));
    }

    fn finish(&mut self) {
        // The run's end is said once, by the thread that started them all:
        // a stick that finishes is left showing what its last note said.
    }

    fn set(&mut self, value: u64) {
        let _ = self.tx.send(Note::Set(self.which, value));
    }
}

struct Burner {
    lang: Lang,
    /// The image, as it was chosen or given on the command line.
    image: Option<PathBuf>,
    /// Its size now, or 0 when it is not there any more.
    image_size: u64,
    sticks: Vec<Stick>,
    /// One per stick, in the same order.
    marked: Vec<bool>,
    sel: usize,
    focus: Focus,
    phase: Phase,
    status: String,
    tone: Tone,
    jobs: Vec<Job>,
    cancel: Arc<AtomicBool>,
    rx: Option<Receiver<Note>>,
    /// Where the chooser starts, which is where the last image came from.
    at: PathBuf,
    /// The file chooser while it is open, and the file it answers in.
    picking: Option<std::process::Child>,
    pick_out: PathBuf,
}

impl Burner {
    fn new(image: Option<PathBuf>) -> Self {
        let sticks = usb::sticks();
        let marked = vec![false; sticks.len()];
        let at = image
            .as_ref()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| {
                std::env::var("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|_| "/".into())
            });
        let mut b = Burner {
            lang: Lang::current(),
            image,
            image_size: 0,
            sticks,
            marked,
            sel: 0,
            focus: Focus::Image,
            phase: Phase::Pick,
            status: String::new(),
            tone: Tone::Plain,
            jobs: Vec::new(),
            cancel: Arc::new(AtomicBool::new(false)),
            rx: None,
            at,
            picking: None,
            pick_out: std::env::temp_dir().join(format!("lunarburner-pick-{}", std::process::id())),
        };
        b.measure();
        // With an image already named, the sticks are what is left to say.
        if b.image.is_some() && !b.sticks.is_empty() {
            b.focus = Focus::List;
        }
        b
    }

    /// The image's size now. A file that was moved or deleted between being
    /// chosen and being written says so instead of failing halfway.
    fn measure(&mut self) {
        self.image_size = self
            .image
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);
    }

    /// The sticks again, keeping every mark that still has its stick: one
    /// plugged in while the window is open must not move the marks down a
    /// row, and a stick pulled out must not leave its mark on its neighbour.
    fn rescan(&mut self) {
        let fresh = usb::sticks();
        self.take_sticks(fresh);
    }

    /// [`Burner::rescan`] with the list already read, which is what the
    /// tests can hand it: this machine has no stick to plug in.
    fn take_sticks(&mut self, fresh: Vec<Stick>) {
        let was: Vec<(String, bool)> = self
            .sticks
            .iter()
            .zip(&self.marked)
            .map(|(s, m)| (s.name.clone(), *m))
            .collect();
        self.sticks = fresh;
        self.marked = self
            .sticks
            .iter()
            .map(|s| was.iter().any(|(n, m)| *m && *n == s.name))
            .collect();
        self.sel = self.sel.min(self.sticks.len().saturating_sub(1));
    }

    fn marked_sticks(&self) -> Vec<&Stick> {
        self.sticks
            .iter()
            .zip(&self.marked)
            .filter(|(_, m)| **m)
            .map(|(s, _)| s)
            .collect()
    }

    /// Why the writing cannot start, or None when it can.
    fn why_not(&self) -> Option<Key> {
        match &self.image {
            None => return Some(Key::burner_no_image),
            Some(_) if self.image_size == 0 => return Some(Key::burner_image_missing),
            Some(_) => {}
        }
        let marked = self.marked_sticks();
        if marked.is_empty() {
            return Some(Key::burner_pick_sticks);
        }
        if marked.iter().any(|s| !s.fits(self.image_size)) {
            return Some(Key::burner_too_small);
        }
        None
    }

    fn can_burn(&self) -> bool {
        self.why_not().is_none()
    }

    fn say(&mut self, text: String, tone: Tone) {
        self.status = text;
        self.tone = tone;
    }

    fn toggle(&mut self) {
        if let Some(m) = self.marked.get_mut(self.sel) {
            *m = !*m;
            let said = self.why_not().map(|k| self.lang.s(k).to_string());
            match said {
                Some(t) => self.say(t, Tone::Plain),
                None => self.status.clear(),
            }
        }
    }

    fn step_focus(&mut self, back: bool) {
        let at = ORDER.iter().position(|f| *f == self.focus).unwrap_or(0);
        let n = ORDER.len();
        let mut k = at;
        for _ in 0..n {
            k = if back { (k + n - 1) % n } else { (k + 1) % n };
            // An empty list is not a place the focus can be.
            if ORDER[k] != Focus::List || !self.sticks.is_empty() {
                break;
            }
        }
        self.focus = ORDER[k];
    }

    /// A key. False closes the window.
    fn key(&mut self, code: u32, shift: bool) -> bool {
        let enter = code == KEY_ENTER_WL || code == KEY_KPENTER_WL;
        match self.phase {
            Phase::Confirm => {
                if code == KEY_ESC_WL {
                    self.phase = Phase::Pick;
                    self.status.clear();
                } else if enter {
                    self.start();
                }
                return true;
            }
            Phase::Burning => {
                // Esc stops it; nothing else does anything while bytes are
                // going down, so a stray key cannot start a second run.
                if code == KEY_ESC_WL {
                    self.cancel.store(true, Ordering::SeqCst);
                    self.say(self.lang.s(Key::file_cancelled).to_string(), Tone::Bad);
                }
                return true;
            }
            Phase::Done => {
                return !(code == KEY_ESC_WL || enter);
            }
            Phase::Pick => {}
        }
        match code {
            KEY_ESC_WL => return false,
            KEY_TAB_WL => self.step_focus(shift),
            KEY_UP_WL | KEY_DOWN_WL => {
                if self.sticks.is_empty() {
                    return true;
                }
                self.focus = Focus::List;
                let last = self.sticks.len() - 1;
                self.sel = if code == KEY_UP_WL {
                    if self.sel == 0 {
                        last
                    } else {
                        self.sel - 1
                    }
                } else if self.sel >= last {
                    0
                } else {
                    self.sel + 1
                };
            }
            KEY_SPACE_WL => {
                if self.focus == Focus::List {
                    self.toggle();
                }
            }
            _ if enter => match self.focus {
                Focus::Image => self.choose(),
                Focus::List => self.toggle(),
                Focus::Rescan => self.rescan(),
                Focus::Burn => self.ask(),
            },
            _ => {}
        }
        true
    }

    /// A click. False closes the window.
    fn click(&mut self, w: i32, h: i32, x: i32, y: i32) -> bool {
        let l = layout(w, h, self.rows());
        match self.phase {
            Phase::Confirm => {
                if hit(l.right, x, y) {
                    self.start();
                } else if hit(l.left, x, y) || !hit(l.panel, x, y) {
                    self.phase = Phase::Pick;
                    self.status.clear();
                }
                return true;
            }
            Phase::Burning => {
                if hit(l.right, x, y) {
                    self.cancel.store(true, Ordering::SeqCst);
                    self.say(self.lang.s(Key::file_cancelled).to_string(), Tone::Bad);
                }
                return true;
            }
            Phase::Done => return !(hit(l.right, x, y) || !hit(l.panel, x, y)),
            Phase::Pick => {}
        }
        if !hit(l.panel, x, y) {
            return false;
        }
        if hit(l.choose, x, y) {
            self.focus = Focus::Image;
            self.choose();
        } else if hit(l.left, x, y) {
            self.focus = Focus::Rescan;
            self.rescan();
        } else if hit(l.right, x, y) {
            self.focus = Focus::Burn;
            self.ask();
        } else {
            for k in 0..self.rows() {
                if hit(row_rect(&l, k), x, y) {
                    self.focus = Focus::List;
                    self.sel = self.first_row() + k;
                    self.toggle();
                    break;
                }
            }
        }
        true
    }

    /// Open the file chooser, which is another window of its own: this one
    /// stays up and keeps reading its socket while it is open, instead of
    /// stopping in the middle of a dispatch. Its keyboard is handed over by
    /// the caller for as long as `picking` lasts.
    fn choose(&mut self) {
        if self.picking.is_some() {
            return;
        }
        let _ = std::fs::remove_file(&self.pick_out);
        match spawn_chooser(&self.at, &self.pick_out, self.lang) {
            Ok(child) => self.picking = Some(child),
            Err(why) => self.say(format!("lunarfile: {why}"), Tone::Bad),
        }
    }

    /// Has the chooser answered? True when the window has to be drawn again,
    /// which is also what says the keyboard is this window's again.
    fn poll_pick(&mut self) -> bool {
        let Some(child) = self.picking.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => return false,
            Ok(Some(status)) => {
                let answer = std::fs::read_to_string(&self.pick_out).unwrap_or_default();
                let _ = std::fs::remove_file(&self.pick_out);
                self.picked(status.success().then_some(answer).as_deref());
            }
            Err(why) => self.say(format!("lunarfile: {why}"), Tone::Bad),
        }
        self.picking = None;
        true
    }

    /// What the chooser answered: the first path of it, or nothing when it
    /// was cancelled, which leaves the image that was there alone.
    fn picked(&mut self, answer: Option<&str>) {
        let line = answer.unwrap_or("").lines().next().unwrap_or("").trim();
        if line.is_empty() {
            return;
        }
        let path = PathBuf::from(line);
        self.at = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.at.clone());
        self.image = Some(path);
        self.measure();
        let said = self.why_not().map(|k| self.lang.s(k).to_string());
        match said {
            Some(t) => self.say(t, Tone::Plain),
            None => self.status.clear(),
        }
        if self.image_size > 0 && !self.sticks.is_empty() {
            self.focus = Focus::List;
        }
    }

    /// The question, or the reason there is nothing to ask about.
    fn ask(&mut self) {
        match self.why_not() {
            Some(k) => {
                let t = self.lang.s(k).to_string();
                self.say(t, Tone::Bad);
            }
            None => {
                self.phase = Phase::Confirm;
                self.status.clear();
            }
        }
    }

    /// Start writing: one job per marked stick, and one thread of
    /// `popsicle`'s per job.
    fn start(&mut self) {
        self.start_with(open_target, |image, targets, cancel, tx| {
            std::thread::spawn(move || {
                let ended = popsicle::process(&image, targets, &cancel, true)
                    .err()
                    .map(|why| format!("{why:#}"));
                let _ = tx.send(Note::Ended(ended));
            });
        })
    }

    /// [`Burner::start`] with the two things a test cannot have: opening a
    /// real disk, and a thread that writes to it.
    fn start_with(
        &mut self,
        open: impl Fn(&Stick) -> std::io::Result<File>,
        run: impl FnOnce(File, Vec<(File, Sink)>, Arc<AtomicBool>, Sender<Note>),
    ) {
        if self.why_not().is_some() {
            return;
        }
        let Some(image) = self.image.clone() else {
            return;
        };
        let file = match File::open(&image) {
            Ok(f) => f,
            Err(why) => {
                self.phase = Phase::Pick;
                self.say(format!("{}: {why}", image.display()), Tone::Bad);
                return;
            }
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let mut jobs = Vec::new();
        let mut targets = Vec::new();
        for stick in self.marked_sticks() {
            let head = match stick.label() {
                // The same line the question showed, so that what is being
                // written is named as what was agreed to.
                l if l.is_empty() => stick.name.clone(),
                l => format!("{l} ({})", stick.name),
            };
            match open(stick) {
                Ok(f) => {
                    targets.push((
                        f,
                        Sink {
                            which: jobs.len(),
                            tx: tx.clone(),
                        },
                    ));
                    jobs.push(Job {
                        name: head.clone(),
                        dev: stick.dev.clone(),
                        done: 0,
                        step: Step::Writing,
                        why: String::new(),
                    });
                }
                Err(why) => {
                    // A stick that cannot be opened is said in its own row
                    // and the rest are still written: one bad stick of three
                    // is not a reason to write none.
                    jobs.push(Job {
                        name: head,
                        dev: stick.dev.clone(),
                        done: 0,
                        step: Step::Failed,
                        why: why.to_string(),
                    });
                }
            }
        }
        self.jobs = jobs;
        self.cancel = Arc::new(AtomicBool::new(false));
        self.phase = Phase::Burning;
        self.tone = Tone::Plain;
        self.status.clear();
        if targets.is_empty() {
            self.phase = Phase::Done;
            self.say(self.lang.s(Key::burner_failed).to_string(), Tone::Bad);
            return;
        }
        self.rx = Some(rx);
        run(file, targets, self.cancel.clone(), tx);
    }

    /// Take in everything the threads have said. True when the window has to
    /// be drawn again.
    fn pump(&mut self) -> bool {
        let Some(rx) = &self.rx else { return false };
        let notes: Vec<Note> = rx.try_iter().collect();
        if notes.is_empty() {
            return false;
        }
        for note in notes {
            self.note(note);
        }
        true
    }

    fn note(&mut self, note: Note) {
        match note {
            Note::Set(k, value) => {
                if let Some(j) = self.jobs.get_mut(k) {
                    j.done = value;
                }
            }
            Note::Message(k, kind, text) => {
                if let Some(j) = self.jobs.get_mut(k) {
                    match kind.as_str() {
                        // The engine's own words: `V` starts the read-back,
                        // `E` is the reason a stick failed.
                        "V" => {
                            j.step = Step::Checking;
                            j.done = 0;
                        }
                        "E" => {
                            j.step = Step::Failed;
                            j.why = text;
                        }
                        _ => {}
                    }
                }
            }
            Note::Reread(k, ok) => {
                if !ok {
                    if let Some(j) = self.jobs.get_mut(k) {
                        j.why = self.lang.s(Key::burner_reread_failed).to_string();
                    }
                }
            }
            Note::Ended(why) => self.ended(why),
        }
    }

    /// Every thread is done.
    fn ended(&mut self, why: Option<String>) {
        let total = self.image_size;
        for j in self.jobs.iter_mut() {
            if j.step != Step::Failed {
                j.step = Step::Ok;
                j.done = total;
            }
        }
        self.phase = Phase::Done;
        self.rx = None;
        let bad = self.jobs.iter().filter(|j| j.step == Step::Failed).count();
        match (why, bad) {
            (None, 0) => {
                let t = self.lang.s(Key::burner_ok).to_string();
                self.say(t, Tone::Good);
            }
            (why, _) => {
                let head = self.lang.s(Key::burner_failed).to_string();
                let t = match why {
                    Some(w) if !w.is_empty() => format!("{head}: {w}"),
                    _ => head,
                };
                self.say(t, Tone::Bad);
            }
        }
    }

    // ── the list as it is drawn ──────────────────────────────────────────

    /// How many sticks (or jobs) have a row.
    fn len(&self) -> usize {
        match self.phase {
            Phase::Pick | Phase::Confirm => self.sticks.len(),
            Phase::Burning | Phase::Done => self.jobs.len(),
        }
    }

    fn rows(&self) -> usize {
        self.len().min(ROWS_MAX)
    }

    /// The first row shown, so that the selected stick is always one of
    /// them however long the list is.
    fn first_row(&self) -> usize {
        let rows = self.rows();
        if self.len() <= rows {
            return 0;
        }
        self.sel.saturating_sub(rows - 1).min(self.len() - rows)
    }
}

// ── where everything is ──────────────────────────────────────────────────────

struct Layout {
    panel: Rect,
    /// Inside the panel, left and width of everything in it.
    cx: i32,
    cw: i32,
    /// The image's field and the button that opens the chooser.
    field: Rect,
    choose: Rect,
    /// The top of the list's own heading.
    sec: i32,
    /// The two buttons of the foot, whatever they say in each phase.
    left: Rect,
    right: Rect,
}

fn layout(w: i32, h: i32, rows: usize) -> Layout {
    let pw = (w - 2 * MARGIN).clamp(320, PANEL_MAX_W).min(w.max(1));
    let body = SEC_HEAD_H + (rows.max(1) as i32) * ROW_H + PAD;
    let ph = (HEAD_H + PAD + FIELD_H + PAD + body + FOOT_H).min((h - 2 * MARGIN).max(240));
    let px = (w - pw) / 2;
    let py = ((h - ph) / 2).max(0);
    let cx = px + PAD;
    let cw = pw - 2 * PAD;
    let fy = py + HEAD_H + PAD;
    let choose_w = BTN_W.min(cw / 3);
    let field = (cx, fy, cw - choose_w - 8, FIELD_H);
    let choose = (cx + cw - choose_w, fy, choose_w, FIELD_H);
    let foot = py + ph - FOOT_H;
    let bw = BTN_W.min((cw - 8) / 2);
    Layout {
        panel: (px, py, pw, ph),
        cx,
        cw,
        field,
        choose,
        sec: fy + FIELD_H + PAD,
        left: (
            px + pw - PAD - 2 * bw - 8,
            foot + (FOOT_H - BTN_H) / 2,
            bw,
            BTN_H,
        ),
        right: (px + pw - PAD - bw, foot + (FOOT_H - BTN_H) / 2, bw, BTN_H),
    }
}

fn row_rect(l: &Layout, k: usize) -> Rect {
    (l.cx, l.sec + SEC_HEAD_H + k as i32 * ROW_H, l.cw, ROW_H - 4)
}

// ── drawing ──────────────────────────────────────────────────────────────────

fn button(cv: &mut Canvas, r: Rect, label: &str, lit: bool, focused: bool) {
    glass::cell(
        cv,
        r.0,
        r.1,
        r.2,
        r.3,
        if lit { ink().gold } else { ink().well },
        if lit { 0.14 } else { 1.0 },
    );
    frame(cv, r, if lit { ink().gold } else { ink().hairline });
    let t = fit(label, r.2 - 8);
    let tx = r.0 + (r.2 - Canvas::text_width(&t)) / 2;
    let ty = r.1 + (r.3 - GLYPH_H) / 2;
    if lit {
        cv.text_bold(&t, tx, ty, ink().gold);
    } else {
        cv.text(&t, tx, ty, ink().muted);
    }
    if focused {
        cv.brackets(r.0 - 4, r.1 - 4, r.2 + 8, r.3 + 8, 8, 2, ink().cyan);
    }
}

impl Burner {
    fn draw(&self, cv: &mut Canvas, w: i32, h: i32) {
        let l = layout(w, h, self.rows());
        let (px, py, pw, ph) = l.panel;
        cv.fill_rect_a(0, 0, w, h, ink().ground, ink().veil);
        glass::panel(cv, px, py, pw, ph, ink().surface);
        frame(cv, l.panel, ink().hairline);
        cv.brackets(px, py, pw, ph, 16, 2, ink().gold);

        // Head.
        let hy = py + (HEAD_H - GLYPH_H) / 2;
        let tw = cv.text_bold(self.lang.s(Key::burner_title), l.cx, hy, ink().cyan);
        cv.text(
            self.lang.s(Key::burner_subtitle),
            l.cx + tw + 12,
            hy,
            ink().muted,
        );
        let keys = self.lang.s(Key::burner_keys);
        let kw = Canvas::text_width(keys);
        if self.phase == Phase::Pick && kw < l.cw - tw - 160 {
            cv.text(keys, l.cx + l.cw - kw, hy, ink().muted);
        }
        cv.hline(l.cx, py + HEAD_H - 1, l.cw, ink().hairline, 1.0);

        self.draw_image(cv, &l);
        self.draw_list(cv, &l);
        self.draw_foot(cv, &l);
        if self.phase == Phase::Confirm {
            self.draw_question(cv, &l);
        }
    }

    /// The image: its path, its size, and the button that changes it.
    fn draw_image(&self, cv: &mut Canvas, l: &Layout) {
        let r = l.field;
        let ty = r.1 + (FIELD_H - GLYPH_H) / 2;
        let label = self.lang.s(Key::file_kind_image);
        let lw = cv.text(label, r.0, ty, ink().muted) + 12;
        let fr = (r.0 + lw, r.1, (r.2 - lw).max(GLYPH_W * 4), r.3);
        glass::cell(cv, fr.0, fr.1, fr.2, fr.3, ink().well, 1.0);
        let missing = self.image.is_some() && self.image_size == 0;
        let edge = match (
            missing,
            self.focus == Focus::Image && self.phase == Phase::Pick,
        ) {
            (true, _) => ink().warn,
            (false, true) => ink().cyan,
            _ => ink().hairline,
        };
        frame(cv, fr, edge);
        let size = if self.image_size > 0 {
            usb::human_size(self.image_size)
        } else {
            String::new()
        };
        let sw = if size.is_empty() {
            0
        } else {
            Canvas::text_width(&size) + 12
        };
        match &self.image {
            Some(p) => {
                let shown = fit(&p.display().to_string(), fr.2 - 16 - sw);
                cv.text(
                    &shown,
                    fr.0 + 8,
                    ty,
                    if missing { ink().warn } else { ink().text },
                );
            }
            None => {
                let t = fit(self.lang.s(Key::burner_no_image), fr.2 - 16);
                cv.text(&t, fr.0 + 8, ty, ink().dim);
            }
        }
        if !size.is_empty() {
            cv.text(
                &size,
                fr.0 + fr.2 - 8 - Canvas::text_width(&size),
                ty,
                ink().muted,
            );
        }
        button(
            cv,
            l.choose,
            self.lang.s(Key::burner_choose),
            false,
            self.focus == Focus::Image && self.phase == Phase::Pick,
        );
    }

    fn draw_list(&self, cv: &mut Canvas, l: &Layout) {
        let y = l.sec + (SEC_HEAD_H - GLYPH_H) / 2;
        cv.text_bold(self.lang.s(Key::burner_sticks), l.cx, y, ink().cyan);
        let n = self.len();
        if n > 0 {
            let count = format!("{}/{}", self.marked.iter().filter(|m| **m).count(), n);
            let shown = if self.phase == Phase::Pick {
                count
            } else {
                format!("{n}")
            };
            cv.text(
                &shown,
                l.cx + l.cw - Canvas::text_width(&shown),
                y,
                ink().dim,
            );
        }
        cv.hline(l.cx, l.sec + SEC_HEAD_H - 4, l.cw, ink().hairline, 0.6);
        if n == 0 {
            let r = row_rect(l, 0);
            cv.text(self.lang.s(Key::burner_none), r.0, r.1 + 8, ink().muted);
            cv.text(
                self.lang.s(Key::burner_none_how),
                r.0,
                r.1 + 8 + GLYPH_H + 6,
                ink().dim,
            );
            return;
        }
        let first = self.first_row();
        for k in 0..self.rows() {
            let at = first + k;
            let r = row_rect(l, k);
            match self.phase {
                Phase::Pick | Phase::Confirm => self.draw_stick(cv, r, at),
                Phase::Burning | Phase::Done => self.draw_job(cv, r, at),
            }
        }
    }

    fn draw_stick(&self, cv: &mut Canvas, r: Rect, at: usize) {
        let Some(s) = self.sticks.get(at) else { return };
        let on = self.marked.get(at).copied().unwrap_or(false);
        let here = at == self.sel && self.focus == Focus::List && self.phase == Phase::Pick;
        if on {
            glass::cell(cv, r.0, r.1, r.2, r.3, ink().cyan, 0.08);
        }
        if here {
            cv.brackets(r.0 + 2, r.1 + 2, r.2 - 4, r.3 - 4, 8, 1, ink().gold);
        }
        // The mark, which is what says a stick is going to be erased.
        let my = r.1 + (r.3 - MARK) / 2;
        let box_ = (r.0 + 8, my, MARK, MARK);
        glass::cell(
            cv,
            box_.0,
            box_.1,
            MARK,
            MARK,
            if on { ink().cyan } else { ink().well },
            if on { 0.3 } else { 1.0 },
        );
        frame(cv, box_, if on { ink().cyan } else { ink().hairline });
        if on {
            cv.fill_rect_a(box_.0 + 4, box_.1 + 4, MARK - 8, MARK - 8, ink().cyan, 1.0);
        }
        let x = box_.0 + MARK + 12;
        let y1 = r.1 + 8;
        // What the disk SAYS it is goes first, because `sdb` and `sdc` do
        // not answer "which one is mine" and `SanDisk Ultra` does; its node
        // stays underneath, because that is what gets written.
        let label = s.label();
        let head = if label.is_empty() {
            s.name.clone()
        } else {
            label
        };
        let name = cv.text_bold(
            &fit(&head, r.2 - (x - r.0) - 120),
            x,
            y1,
            if on { ink().text } else { ink().muted },
        );
        let size = usb::human_size(s.bytes());
        cv.text(&size, x + name + 16, y1, ink().muted);
        let dev = s.dev.display().to_string();
        cv.text(
            &fit(&dev, r.2 - (x - r.0) - 8),
            x,
            y1 + GLYPH_H + 4,
            ink().dim,
        );
        if !s.mounted.is_empty() {
            let t = format!(
                "{}: {}",
                self.lang.s(Key::burner_mounted),
                s.mounted.join(" ")
            );
            let tw = Canvas::text_width(&t).min(r.2 / 2);
            cv.text(
                &fit(&t, tw),
                r.0 + r.2 - 16 - tw,
                y1 + GLYPH_H + 4,
                ink().gold,
            );
        }
        if !s.fits(self.image_size) && self.image_size > 0 {
            let t = self.lang.s(Key::burner_too_small);
            let tw = Canvas::text_width(t).min(r.2 / 2);
            cv.text(&fit(t, tw), r.0 + r.2 - 16 - tw, y1, ink().warn);
        }
    }

    fn draw_job(&self, cv: &mut Canvas, r: Rect, at: usize) {
        let Some(j) = self.jobs.get(at) else { return };
        let (word, col) = match j.step {
            Step::Writing => (self.lang.s(Key::burner_writing), ink().cyan),
            Step::Checking => (self.lang.s(Key::burner_checking), ink().gold),
            Step::Ok => (self.lang.s(Key::burner_ok), ink().ok),
            Step::Failed => (self.lang.s(Key::burner_failed), ink().warn),
        };
        let y1 = r.1 + 6;
        let x = r.0 + 8;
        let nw = cv.text_bold(&fit(&j.name, r.2 / 2), x, y1, ink().text);
        cv.text(word, x + nw + 16, y1, col);
        let frac = j.frac(self.image_size);
        let pct = format!("{}%", (frac * 100.0).round() as u32);
        cv.text(
            &pct,
            r.0 + r.2 - 8 - Canvas::text_width(&pct),
            y1,
            ink().muted,
        );
        let gy = y1 + GLYPH_H + 6;
        let gw = r.2 - 16;
        if j.step == Step::Failed {
            cv.fill_rect_a(x, gy, gw, 8, ink().warn, 0.35);
            if !j.why.is_empty() {
                let t = fit(&j.why, gw);
                cv.text(&t, x, gy + 10, ink().warn);
            }
        } else {
            cv.gauge(x, gy, gw, 8, frac, ink().well);
        }
    }

    /// The question, over everything else: the panel behind it is the list
    /// of what is about to be erased, which is the thing to read.
    fn draw_question(&self, cv: &mut Canvas, l: &Layout) {
        let (px, py, pw, ph) = l.panel;
        cv.fill_rect_a(px, py, pw, ph, ink().ground, 0.78);
        let marked = self.marked_sticks();
        let qh = (2 * PAD + GLYPH_H + 10 + marked.len() as i32 * (GLYPH_H + 8)).min(ph - 2 * PAD);
        let qw = (pw - 4 * PAD).max(240);
        let (qx, qy) = (px + (pw - qw) / 2, py + (ph - qh) / 2);
        glass::panel(cv, qx, qy, qw, qh, ink().surface);
        frame(cv, (qx, qy, qw, qh), ink().warn);
        cv.brackets(qx, qy, qw, qh, 16, 2, ink().warn);
        let mut y = qy + PAD;
        cv.text_bold(self.lang.s(Key::burner_confirm), qx + PAD, y, ink().warn);
        y += GLYPH_H + 10;
        for s in &marked {
            let label = s.label();
            let head = if label.is_empty() {
                s.name.clone()
            } else {
                label
            };
            let t = format!(
                "{head}  {}  {}",
                s.dev.display(),
                usb::human_size(s.bytes())
            );
            cv.text(&fit(&t, qw - 2 * PAD), qx + PAD, y, ink().text);
            y += GLYPH_H + 8;
        }
    }

    fn draw_foot(&self, cv: &mut Canvas, l: &Layout) {
        let (px, py, _, ph) = l.panel;
        let top = py + ph - FOOT_H;
        cv.hline(l.cx, top, l.cw, ink().hairline, 1.0);
        let (left, right) = match self.phase {
            Phase::Pick => (
                Some(self.lang.s(Key::burner_rescan)),
                Some(self.lang.s(Key::burner_burn)),
            ),
            Phase::Confirm => (
                Some(self.lang.s(Key::file_btn_cancel)),
                Some(self.lang.s(Key::burner_confirm_yes)),
            ),
            Phase::Burning => (None, Some(self.lang.s(Key::file_btn_cancel))),
            Phase::Done => (None, Some(self.lang.s(Key::burner_close))),
        };
        if let Some(t) = left {
            button(
                cv,
                l.left,
                t,
                false,
                self.phase == Phase::Pick && self.focus == Focus::Rescan,
            );
        }
        if let Some(t) = right {
            let lit = match self.phase {
                Phase::Pick => self.can_burn(),
                Phase::Confirm => true,
                _ => false,
            };
            button(
                cv,
                l.right,
                t,
                lit,
                self.phase == Phase::Pick && self.focus == Focus::Burn,
            );
        }
        let col = match self.tone {
            Tone::Plain => ink().muted,
            Tone::Good => ink().ok,
            Tone::Bad => ink().warn,
        };
        let room = l.left.0 - px - 2 * PAD;
        let said = if self.status.is_empty() && self.phase == Phase::Pick {
            self.why_not().map(|k| self.lang.s(k)).unwrap_or("")
        } else {
            &self.status
        };
        if room > 4 * GLYPH_W {
            cv.text(&fit(said, room), l.cx, top + (FOOT_H - GLYPH_H) / 2, col);
        }
    }
}

// ── the machine ──────────────────────────────────────────────────────────────

/// A stick, open for `popsicle` to write: the whole disk, `O_DIRECT`, with
/// whatever it had mounted unmounted first.
///
/// The unmount is `umount`, the same one the CLI runs: a disk is not written
/// under a mounted filesystem, whose cache would then be written back over
/// the fresh image.
fn open_target(stick: &Stick) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    for at in &stick.mounted {
        let out = std::process::Command::new("umount").arg(at).output();
        match out {
            Ok(o) if !o.status.success() => {
                return Err(std::io::Error::other(format!(
                    "umount {at}: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                )));
            }
            Err(why) => return Err(std::io::Error::other(format!("umount {at}: {why}"))),
            _ => {}
        }
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_DIRECT)
        .open(&stick.dev)
}

/// Ask the kernel to read `dev`'s partition table again (see [`BLKRRPART`]).
fn reread_table(dev: &Path) -> bool {
    let Ok(f) = File::open(dev) else { return false };
    // SAFETY: an ioctl with no argument on a descriptor this process owns.
    unsafe { libc::ioctl(f.as_raw_fd(), BLKRRPART, 0) == 0 }
}

/// The file chooser, which is `lunarfile --pick`: the one the whole desktop
/// opens, so the places and the keys are the ones already learnt. It answers
/// in `out` rather than on stdout, because what reads it is a window and not
/// a shell.
fn spawn_chooser(at: &Path, out: &Path, lang: Lang) -> std::io::Result<std::process::Child> {
    std::process::Command::new("lunarfile")
        .args(["--pick", "--title", lang.s(Key::file_kind_image), "--dir"])
        .arg(at)
        .arg("--out")
        .arg(out)
        .spawn()
}

// ── wayland ──────────────────────────────────────────────────────────────────

struct State {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<ZwlrLayerShellV1>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,

    surface: Option<wl_surface::WlSurface>,
    layer: Option<ZwlrLayerSurfaceV1>,
    w: u32,
    h: u32,
    map: *mut u8,
    len: usize,
    buffer: Option<wl_buffer::WlBuffer>,

    b: Burner,
    /// Whether the keyboard has been handed to the file chooser.
    picking: bool,
    shift: bool,
    ptr: (f64, f64),
    done: bool,
}

impl State {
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
        self.b.draw(&mut cv, self.w as i32, self.h as i32);
        // SAFETY: `map` is the `len` bytes mapped for this surface's buffer.
        let data = unsafe { std::slice::from_raw_parts_mut(self.map, self.len) };
        if cv.blit_argb(data) {
            surface.attach(Some(&buf), 0, 0);
            surface.damage_buffer(0, 0, self.w as i32, self.h as i32);
            surface.commit();
        }
    }

    fn configure(&mut self, qh: &QueueHandle<State>, w: u32, h: u32) {
        let Some(shm) = self.shm.clone() else {
            return;
        };
        let (w, h) = (if w == 0 { 1280 } else { w }, if h == 0 { 720 } else { h });
        if fill_guard::check_buffer(w as usize, h as usize).is_err() {
            return;
        }
        if self.w != w || self.h != h {
            let Some(geom) = proc::pool_geometry(w, h) else {
                return;
            };
            let Some((map, fd)) = map_shm_pool(geom.frame_size, "lunarburner") else {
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
                "zwlr_layer_shell_v1" => {
                    st.layer_shell = Some(reg.bind(name, version.min(4), qh, ()))
                }
                "wl_seat" if st.seat.is_none() => {
                    st.seat = Some(reg.bind(name, version.min(5), qh, ()))
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        st: &mut Self,
        l: &ZwlrLayerSurfaceV1,
        ev: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<State>,
    ) {
        match ev {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                l.ack_configure(serial);
                st.configure(qh, width, height);
            }
            zwlr_layer_surface_v1::Event::Closed => st.done = true,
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
            // Shift is the first modifier of every xkb keymap labwc hands out.
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => {
                st.shift = mods_depressed & 1 != 0
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(wl_keyboard::KeyState::Pressed),
                ..
            } => {
                if !st.b.key(key, st.shift) {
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
                if !st.b.click(st.w as i32, st.h as i32, x, y) {
                    st.done = true;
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
wayland_client::delegate_noop!(State: ignore ZwlrLayerShellV1);

// ── main ─────────────────────────────────────────────────────────────────────

/// A made-up machine for `--dump`: two sticks, one of them half written.
fn sample() -> Burner {
    let mut b = Burner {
        lang: Lang::current(),
        image: Some(PathBuf::from("/root/eclipse-0.7.1-x86_64.iso")),
        image_size: 1_843_200_000,
        sticks: vec![
            Stick {
                name: "sdb".into(),
                dev: "/dev/sdb".into(),
                sectors: 30_720_000,
                mounted: vec!["/media/usb".into()],
                maker: "SanDisk".into(),
                model: "Ultra".into(),
            },
            Stick {
                name: "sdc".into(),
                dev: "/dev/sdc".into(),
                sectors: 15_138_816,
                mounted: Vec::new(),
                ..Stick::default()
            },
        ],
        marked: vec![true, false],
        sel: 0,
        focus: Focus::List,
        phase: Phase::Pick,
        status: String::new(),
        tone: Tone::Plain,
        jobs: Vec::new(),
        cancel: Arc::new(AtomicBool::new(false)),
        rx: None,
        at: PathBuf::from("/root"),
        picking: None,
        pick_out: PathBuf::from("/tmp/lunarburner-pick"),
    };
    b.status = b.lang.s(Key::burner_mounted).to_string();
    b.status.clear();
    b
}

fn dump(spec: &str) -> ! {
    let (path, dims) = spec.rsplit_once(':').unwrap_or((spec, "1600x900"));
    let (w, h) = dims
        .split_once('x')
        .and_then(|(a, b)| Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?)))
        .unwrap_or((1600, 900));
    if fill_guard::check_buffer(w, h).is_err() {
        std::process::exit(1);
    }
    let b = sample();
    let mut cv = Canvas::try_new(w, h).unwrap_or_else(|| std::process::exit(1));
    cv.set_square(true);
    b.draw(&mut cv, w as i32, h as i32);
    let mut buf = vec![0u8; w * h * 4];
    if !cv.blit_argb(&mut buf) || std::fs::write(path, &buf).is_err() {
        eprintln!("lunarburner: could not write {path}");
        std::process::exit(1);
    }
    println!("lunarburner: wrote {path} ({w}x{h} ARGB8888)");
    std::process::exit(0);
}

/// A second start closes the first, as the other overlays do.
fn toggle_or_lock() -> Option<std::fs::File> {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
    let path = Path::new(&dir).join("lunarburner.lock");
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .ok()?;
    // SAFETY: flock on a descriptor this process owns.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        if let Some(pid) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
        {
            // Only a process that is this program: the lock can be held by
            // one that has not written its pid yet.
            let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
            if pid > 1 && comm.trim() == "lunarburner" {
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }
        std::process::exit(0);
    }
    let _ = std::fs::write(&path, std::process::id().to_string());
    Some(f)
}

fn usage() -> ! {
    eprintln!(
        "usage: lunarburner [IMAGE] [--dump PATH:WxH]\n\
         \n\
         \x20 IMAGE          the .iso or .img to write; chosen in the window if left out\n\
         \x20 --dump P:WxH   render the window to a raw ARGB8888 file, with no compositor"
    );
    std::process::exit(2)
}

fn main() {
    let mut image = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--dump" => dump(&args.next().unwrap_or_else(|| "lunarburner.raw".into())),
            "--help" | "-h" => usage(),
            _ if a.starts_with('-') => usage(),
            _ if image.is_none() => image = Some(PathBuf::from(a)),
            _ => usage(),
        }
    }
    let _lock = toggle_or_lock();
    let mut st = State {
        compositor: None,
        shm: None,
        layer_shell: None,
        seat: None,
        keyboard: None,
        pointer: None,
        surface: None,
        layer: None,
        w: 0,
        h: 0,
        map: std::ptr::null_mut(),
        len: 0,
        buffer: None,
        b: Burner::new(image),
        picking: false,
        shift: false,
        ptr: (0.0, 0.0),
        done: false,
    };
    let Ok(conn) = lunarbar::wl::connect() else {
        eprintln!("lunarburner: no Wayland compositor found");
        std::process::exit(1);
    };
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    for _ in 0..2 {
        if queue.roundtrip(&mut st).is_err() {
            eprintln!("lunarburner: wayland roundtrip failed");
            std::process::exit(1);
        }
    }
    let (Some(comp), Some(ls)) = (st.compositor.clone(), st.layer_shell.clone()) else {
        eprintln!("lunarburner: compositor lacks wlr-layer-shell");
        std::process::exit(1);
    };
    let surface = comp.create_surface(&qh, ());
    let layer = ls.get_layer_surface(
        &surface,
        None,
        zwlr_layer_shell_v1::Layer::Overlay,
        "usb-writer".into(),
        &qh,
        (),
    );
    layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
    layer.set_size(0, 0);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    surface.commit();
    st.surface = Some(surface);
    st.layer = Some(layer);

    // Events, the writing threads' notes, and a fresh look at the sticks.
    let mut last = Instant::now();
    while !st.done {
        let _ = conn.flush();
        let wait = if st.b.phase == Phase::Burning || st.b.picking.is_some() {
            100
        } else {
            1500
        };
        if let Some(guard) = queue.prepare_read() {
            let mut pfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let n = unsafe { libc::poll(&mut pfd, 1, wait) };
            if n > 0 && pfd.revents & libc::POLLIN != 0 {
                let _ = guard.read();
            } else {
                drop(guard);
            }
        }
        if queue.dispatch_pending(&mut st).is_err() {
            break;
        }
        // The file chooser is a window of its own: while it is up the
        // keyboard is handed over, or two exclusive overlays would be asking
        // the compositor for the same keys and the chooser would be the one
        // that could not be typed into.
        let picking = st.b.picking.is_some();
        if picking != st.picking {
            st.picking = picking;
            if let Some(layer) = &st.layer {
                layer.set_keyboard_interactivity(if picking {
                    KeyboardInteractivity::None
                } else {
                    KeyboardInteractivity::Exclusive
                });
            }
            if let Some(surface) = &st.surface {
                surface.commit();
            }
        }
        if st.b.poll_pick() {
            st.render();
        }
        let was = st.b.phase;
        if st.b.pump() {
            // A run that just ended leaves every written stick with a
            // partition table nobody has read yet.
            if was == Phase::Burning && st.b.phase == Phase::Done {
                let written: Vec<(usize, PathBuf)> =
                    st.b.jobs
                        .iter()
                        .enumerate()
                        .filter(|(_, j)| j.step == Step::Ok)
                        .map(|(k, j)| (k, j.dev.clone()))
                        .collect();
                let mut all = true;
                for (k, dev) in written {
                    let ok = reread_table(&dev);
                    all &= ok;
                    st.b.note(Note::Reread(k, ok));
                }
                if st.b.tone == Tone::Good {
                    let key = if all {
                        Key::burner_reread
                    } else {
                        Key::burner_reread_failed
                    };
                    let t = format!("{} · {}", st.b.lang.s(Key::burner_ok), st.b.lang.s(key));
                    st.b.say(t, if all { Tone::Good } else { Tone::Bad });
                }
            }
            st.render();
        }
        if st.b.phase == Phase::Pick && last.elapsed() >= Duration::from_secs(2) {
            last = Instant::now();
            let before = st.b.sticks.clone();
            st.b.rescan();
            st.b.measure();
            if before != st.b.sticks {
                st.render();
            }
        }
    }
    if let Some(l) = st.layer.take() {
        l.destroy();
    }
    if let Some(s) = st.surface.take() {
        s.destroy();
    }
    let _ = conn.flush();
}

// ── tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[path = "lunarburner/tests.rs"]
mod tests;
