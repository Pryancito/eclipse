//! eshell's two ends over TCP: the server (`lunarpanel --eshell-servidor`,
//! the `eshell` service) and the client (`eshell NAME [-- ORDER]`).
//!
//! The server lets in a machine that is both known (`/etc/eclipse/conocidas`)
//! and marked "puede entrar" (`/etc/eclipse/entran`), opens a terminal on a
//! pty or runs one command, and cuts the session the moment the mark goes,
//! after [`INACTIVIDAD`] with nothing either way, or when its keys stop
//! holding. Every entry, refusal, exit and cut goes to [`REGISTRO`]; the
//! sessions open are files in [`SESIONES`], for lunarmon.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::*;
use crate::faro;

/// Who may come in, besides being known: one code (and a name) per line.
pub const ENTRAN: &str = "/etc/eclipse/entran";
/// One line per entry, refusal, exit and cut.
pub const REGISTRO: &str = "/var/log/eshell.log";
/// One file per open session.
pub const SESIONES: &str = "/run/eclipse/eshell";
/// Sessions at once, at most.
pub const MAX_SESIONES: usize = 8;
/// Sessions of one machine at once, at most.
pub const MAX_POR_MAQUINA: usize = 2;
/// A session with nothing either way for this long is cut.
pub const INACTIVIDAD: Duration = Duration::from_secs(30 * 60);

/// Why the server said no, as the client is told (after the handshake,
/// inside the channel: nobody who has not proven who they are learns it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum No {
    Desconocida = 1,
    NoEntra = 2,
    Llena = 3,
    NoAbre = 4,
}

impl No {
    fn de(b: u8) -> No {
        match b {
            1 => No::Desconocida,
            2 => No::NoEntra,
            3 => No::Llena,
            _ => No::NoAbre,
        }
    }

    pub fn texto(self, nombre: &str) -> String {
        match self {
            No::Desconocida => format!("{nombre} no conoce a esta máquina"),
            No::NoEntra => format!("{nombre} no te deja entrar"),
            No::Llena => format!("{nombre} tiene todas sus sesiones ocupadas"),
            No::NoAbre => format!("{nombre} no pudo abrir la terminal"),
        }
    }

    fn motivo(self) -> &'static str {
        match self {
            No::Desconocida => "no conocida",
            No::NoEntra => "sin «puede entrar»",
            No::Llena => "sesiones llenas",
            No::NoAbre => "no se abrió",
        }
    }
}

// ── the lists ────────────────────────────────────────────────────────────────

/// The fingerprints in [`ENTRAN`], same format as [`faro::CONOCIDAS`].
pub fn entran(path: &Path) -> Vec<Huella> {
    faro::conocidas(path).into_iter().map(|(h, _)| h).collect()
}

/// Whether `h` may come in: known and marked.
pub fn admitida(h: &Huella, conocidas: &Path, entran_f: &Path) -> Option<No> {
    if !faro::conocidas(conocidas).iter().any(|(k, _)| k == h) {
        return Some(No::Desconocida);
    }
    if !entran(entran_f).contains(h) {
        return Some(No::NoEntra);
    }
    None
}

/// Marks `h` (`nombre`) as "puede entrar", or takes the mark off. Returns
/// whether it is marked now.
pub fn alterna_entra(path: &Path, h: &Huella, nombre: &str) -> io::Result<bool> {
    let texto = std::fs::read_to_string(path).unwrap_or_default();
    let es = |l: &str| l.split_whitespace().next().and_then(Huella::de_codigo).is_some_and(|k| k == *h);
    let estaba = texto.lines().any(es);
    let mut out: String = texto.lines().filter(|l| !es(l)).map(|l| format!("{l}\n")).collect();
    if out.is_empty() {
        out.push_str("# Eclipse OS: las máquinas que pueden entrar por eshell (y ser conocidas).\n");
    }
    if !estaba {
        out += &format!("{} {}\n", h.codigo(), faro::nombre_limpio(nombre));
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension(format!("nuevo.{}", std::process::id()));
    std::fs::write(&tmp, out)?;
    std::fs::rename(&tmp, path)?;
    Ok(!estaba)
}

// ── the record of who came in ────────────────────────────────────────────────

/// One line of [`REGISTRO`]: when, what, name, code, ip, and the rest.
pub fn linea_registro(cuando: u64, que: &str, nombre: &str, h: Option<&Huella>, ip: IpAddr, resto: &str) -> String {
    let codigo = h.map(|h| h.corta()).unwrap_or_else(|| "-".into());
    format!("{cuando}\t{que}\t{}\t{codigo}\t{ip}\t{}\n", faro::nombre_limpio(nombre), resto.replace(['\t', '\n'], " "))
}

/// The files the server reads and writes: the real ones, or a test's.
#[derive(Clone, Debug)]
pub struct Rutas {
    pub conocidas: PathBuf,
    pub entran: PathBuf,
    pub registro: PathBuf,
    pub sesiones: PathBuf,
}

impl Default for Rutas {
    fn default() -> Self {
        Rutas {
            conocidas: faro::CONOCIDAS.into(),
            entran: ENTRAN.into(),
            registro: REGISTRO.into(),
            sesiones: SESIONES.into(),
        }
    }
}

fn registra(rutas: &Rutas, linea: &str) {
    let _ = std::fs::create_dir_all(rutas.registro.parent().unwrap_or(Path::new("/")));
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&rutas.registro) {
        let _ = f.write_all(linea.as_bytes());
    }
    eprint!("eshell: {linea}");
}

/// A line of [`REGISTRO`] as read back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suceso {
    pub cuando: u64,
    pub que: String,
    pub nombre: String,
    pub codigo: String,
    pub ip: String,
    pub resto: String,
}

pub fn lee_registro(texto: &str) -> Vec<Suceso> {
    texto
        .lines()
        .filter_map(|l| {
            let mut c = l.splitn(6, '\t');
            Some(Suceso {
                cuando: c.next()?.parse().ok()?,
                que: c.next()?.into(),
                nombre: c.next()?.into(),
                codigo: c.next()?.into(),
                ip: c.next()?.into(),
                resto: c.next().unwrap_or("").into(),
            })
        })
        .collect()
}

// ── the stream, with a deadline for the handshake ────────────────────────────

/// A TCP stream whose reads stop at `fin`, for the handshake.
struct ConFin<'a> {
    s: &'a TcpStream,
    fin: Instant,
}

impl Read for ConFin<'_> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let queda = self
            .fin
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))?;
        self.s.set_read_timeout(Some(queda))?;
        (&*self.s).read(b)
    }
}

impl Write for ConFin<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        (&*self.s).write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What the client asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Abre {
    /// `None`: a terminal. `Some`: this command, through `sh -c`.
    pub orden: Option<String>,
    pub filas: u16,
    pub columnas: u16,
    pub term: String,
}

impl Abre {
    pub fn bytes(&self) -> Vec<u8> {
        let mut b = vec![self.orden.is_some() as u8];
        b.extend_from_slice(&self.filas.to_be_bytes());
        b.extend_from_slice(&self.columnas.to_be_bytes());
        let term = &self.term.as_bytes()[..self.term.len().min(64)];
        b.push(term.len() as u8);
        b.extend_from_slice(term);
        if let Some(o) = &self.orden {
            b.extend_from_slice(o.as_bytes());
        }
        b
    }

    pub fn de(b: &[u8]) -> Option<Abre> {
        let modo = *b.first()?;
        let filas = u16::from_be_bytes(b.get(1..3)?.try_into().ok()?);
        let columnas = u16::from_be_bytes(b.get(3..5)?.try_into().ok()?);
        let l = *b.get(5)? as usize;
        let term = std::str::from_utf8(b.get(6..6 + l)?).ok()?;
        // Only what a TERM name is made of: it becomes an environment
        // variable on the other side.
        if !term.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.+".contains(&c)) {
            return None;
        }
        let resto = b.get(6 + l..)?;
        let orden = match modo {
            0 if resto.is_empty() => None,
            1 => Some(String::from_utf8(resto.to_vec()).ok()?),
            _ => return None,
        };
        Some(Abre { orden, filas, columnas, term: term.into() })
    }
}

fn tamano(filas: u16, columnas: u16) -> Vec<u8> {
    [filas.to_be_bytes(), columnas.to_be_bytes()].concat()
}

// ── the server ───────────────────────────────────────────────────────────────

/// Sessions open, in all and per machine.
#[derive(Default)]
struct Cuenta {
    por_maquina: HashMap<Huella, usize>,
    total: usize,
}

/// The server: never returns.
pub fn sirve(dir: &Path) -> ! {
    let cuenta = Arc::new(Mutex::new(Cuenta::default()));
    let saludos = Arc::new(AtomicUsize::new(0));
    let ids = Arc::new(AtomicU64::new(1));
    let rutas = Rutas::default();
    let _ = std::fs::create_dir_all(&rutas.sesiones);
    // Sessions of a run before this one are gone.
    if let Ok(rd) = std::fs::read_dir(&rutas.sesiones) {
        for e in rd.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }
    loop {
        let l = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, PUERTO)) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("eshell: tcp {PUERTO}: {e}; otra vez en 10 s");
                std::thread::sleep(Duration::from_secs(10));
                continue;
            }
        };
        for s in l.incoming() {
            let Ok(s) = s else { continue };
            // Handshakes at once: the expensive part, before anyone has
            // proven anything.
            if saludos.load(Ordering::Acquire) >= MAX_SESIONES {
                continue;
            }
            saludos.fetch_add(1, Ordering::AcqRel);
            let (dir, cuenta, saludos, ids, rutas) = (dir.to_path_buf(), cuenta.clone(), saludos.clone(), ids.clone(), rutas.clone());
            std::thread::spawn(move || {
                let id = ids.fetch_add(1, Ordering::Relaxed);
                atiende(s, &dir, &cuenta, &saludos, id, &rutas);
            });
        }
    }
}

/// Takes one connection from the handshake to the end of its session.
fn atiende(s: TcpStream, dir: &Path, cuenta: &Mutex<Cuenta>, saludos: &AtomicUsize, id: u64, rutas: &Rutas) {
    let (conocidas, entran_f) = (rutas.conocidas.as_path(), rutas.entran.as_path());
    let ip = s.peer_addr().map(|a| a.ip()).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let _ = s.set_write_timeout(Some(PLAZO_SALUDO));
    let hecho = (|| {
        let mias = Mias::de(dir).map_err(Fallo::Red)?.ok_or(Fallo::SinLlaves)?;
        let series = llaves::lee_series(&std::fs::read_to_string(dir.join(llaves::SERIES)).unwrap_or_default());
        let mut c = ConFin { s: &s, fin: Instant::now() + PLAZO_SALUDO };
        acoge(&mut c, &mias, faro::ahora(), &series, &mut Urandom)
    })();
    saludos.fetch_sub(1, Ordering::AcqRel);
    let hecho = match hecho {
        Ok(h) => h,
        Err(e) => {
            registra(rutas, &linea_registro(faro::ahora(), "rechazada", "-", None, ip, &format!("saludo: {e}")));
            let _ = s.shutdown(Shutdown::Both);
            return;
        }
    };
    let _ = s.set_read_timeout(None);
    let _ = s.set_write_timeout(Some(Duration::from_secs(30)));
    let h = hecho.otra.raiz.huella();
    let nombre = faro::conocidas(conocidas)
        .into_iter()
        .find(|(k, _)| *k == h)
        .map(|(_, n)| n)
        .unwrap_or_else(|| h.corta());
    let (envia, mut recibe) = hecho.canal.parte();
    let envia = Arc::new(Mutex::new(envia));
    let di_no = |no: No| {
        let _ = envia.lock().map(|mut e| e.envia(&mut &s, Tipo::Respuesta, &[no as u8]));
        registra(rutas, &linea_registro(faro::ahora(), "rechazada", &nombre, Some(&h), ip, no.motivo()));
        let _ = s.shutdown(Shutdown::Both);
    };
    if let Some(no) = admitida(&h, conocidas, entran_f) {
        return di_no(no);
    }
    {
        let mut c = cuenta.lock().unwrap();
        let mia = c.por_maquina.get(&h).copied().unwrap_or(0);
        if c.total >= MAX_SESIONES || mia >= MAX_POR_MAQUINA {
            drop(c);
            return di_no(No::Llena);
        }
        c.total += 1;
        *c.por_maquina.entry(h).or_default() += 1;
    }
    let libera = || {
        let mut c = cuenta.lock().unwrap();
        c.total -= 1;
        if let Some(n) = c.por_maquina.get_mut(&h) {
            *n -= 1;
            if *n == 0 {
                c.por_maquina.remove(&h);
            }
        }
    };
    let mut leido = &s;
    let abre = match recibe.recibe(&mut leido) {
        Ok((Tipo::Abre, b)) => Abre::de(&b),
        _ => None,
    };
    let Some(abre) = abre else {
        libera();
        let _ = s.shutdown(Shutdown::Both);
        return;
    };
    let hijo = match lanza(&abre) {
        Ok(h) => h,
        Err(e) => {
            libera();
            registra(rutas, &linea_registro(faro::ahora(), "rechazada", &nombre, Some(&h), ip, &format!("no se abrió: {e}")));
            let _ = envia.lock().map(|mut e| e.envia(&mut &s, Tipo::Respuesta, &[No::NoAbre as u8]));
            let _ = s.shutdown(Shutdown::Both);
            return;
        }
    };
    let _ = envia.lock().map(|mut e| e.envia(&mut &s, Tipo::Respuesta, &[0]));
    let desde = faro::ahora();
    let que = abre.orden.as_deref().map_or("terminal".to_string(), |o| format!("orden: {o}"));
    registra(rutas, &linea_registro(desde, "entra", &nombre, Some(&h), ip, &que));
    let fichero = rutas.sesiones.join(id.to_string());
    let _ = std::fs::write(&fichero, linea_registro(desde, "abierta", &nombre, Some(&h), ip, &que));

    let motivo = sesion(&s, envia, &mut recibe, hijo, &h, conocidas, entran_f);
    let _ = std::fs::remove_file(&fichero);
    libera();
    let dura = faro::ahora().saturating_sub(desde);
    let (que, resto) = match &motivo {
        None => ("sale", format!("{dura} s")),
        Some(m) => ("cortada", format!("{m} · {dura} s")),
    };
    registra(rutas, &linea_registro(faro::ahora(), que, &nombre, Some(&h), ip, &resto));
    let _ = s.shutdown(Shutdown::Both);
}

/// What runs for a session: a shell on a pty, or a command on pipes.
struct Hijo {
    child: Child,
    /// The pty's master, for a terminal.
    pty: Option<OwnedFd>,
    entrada: Option<Box<dyn Write + Send>>,
    salidas: Vec<(Tipo, Box<dyn Read + Send>)>,
}

/// The shell root logs in with, from /etc/passwd; `/bin/sh` otherwise.
fn shell() -> String {
    std::fs::read_to_string("/etc/passwd")
        .unwrap_or_default()
        .lines()
        .find(|l| l.starts_with("root:"))
        .and_then(|l| l.rsplit(':').next())
        .filter(|s| Path::new(s).is_file())
        .unwrap_or("/bin/sh")
        .to_string()
}

fn lanza(abre: &Abre) -> io::Result<Hijo> {
    let term = if abre.term.is_empty() { "xterm-256color" } else { &abre.term };
    match &abre.orden {
        Some(orden) => {
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c")
                .arg(orden)
                .env("TERM", term)
                .current_dir(std::env::var("HOME").unwrap_or_else(|_| "/root".into()))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            // Its own group, so cutting the session reaches what it started.
            // SAFETY: only async-signal-safe calls between fork and exec.
            unsafe {
                use std::os::unix::process::CommandExt;
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
            let mut child = cmd.spawn()?;
            let entrada = child.stdin.take().map(|w| Box::new(w) as Box<dyn Write + Send>);
            let out = child.stdout.take().map(|r| (Tipo::Datos, Box::new(r) as Box<dyn Read + Send>));
            let err = child.stderr.take().map(|r| (Tipo::Error, Box::new(r) as Box<dyn Read + Send>));
            Ok(Hijo { child, pty: None, entrada, salidas: out.into_iter().chain(err).collect() })
        }
        None => {
            let (mut m, mut e) = (0, 0);
            let ws = libc::winsize { ws_row: abre.filas.max(1), ws_col: abre.columnas.max(1), ws_xpixel: 0, ws_ypixel: 0 };
            // SAFETY: openpty fills two descriptors it opened.
            if unsafe { libc::openpty(&mut m, &mut e, std::ptr::null_mut(), std::ptr::null(), &ws) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let (maestro, esclavo) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(e)) };
            let sh = shell();
            let mut cmd = Command::new(&sh);
            cmd.arg("-l")
                .env("TERM", term)
                .current_dir(std::env::var("HOME").unwrap_or_else(|_| "/root".into()))
                .stdin(Stdio::from(esclavo.try_clone()?))
                .stdout(Stdio::from(esclavo.try_clone()?))
                .stderr(Stdio::from(esclavo));
            // SAFETY: only async-signal-safe calls between fork and exec.
            unsafe {
                use std::os::unix::process::CommandExt;
                cmd.pre_exec(|| {
                    if libc::setsid() < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = cmd.spawn()?;
            let lee = std::fs::File::from(maestro.try_clone()?);
            let escribe = std::fs::File::from(maestro.try_clone()?);
            Ok(Hijo {
                child,
                pty: Some(maestro),
                entrada: Some(Box::new(escribe)),
                salidas: vec![(Tipo::Datos, Box::new(lee))],
            })
        }
    }
}

/// Sends `sig` to the child and to its process group (it leads one: the
/// session or the command was started with `setsid`).
fn senal(pid: i32, sig: i32) {
    // SAFETY: signals to the process this session started and its group.
    unsafe {
        libc::kill(-pid, sig);
        libc::kill(pid, sig);
    }
}

/// Runs a session to its end; `Some(why)` when it was cut.
fn sesion(
    s: &TcpStream,
    envia: Arc<Mutex<Envia>>,
    recibe: &mut Recibe,
    mut hijo: Hijo,
    h: &Huella,
    conocidas: &Path,
    entran_f: &Path,
) -> Option<String> {
    let actividad = Arc::new(Mutex::new(Instant::now()));
    let acabado = Arc::new(AtomicBool::new(false));
    let corte: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let pid = hijo.child.id() as i32;
    // What the child says goes out as it comes.
    let mut salidas = Vec::new();
    for (tipo, mut r) in std::mem::take(&mut hijo.salidas) {
        let (envia, s, actividad) = (envia.clone(), s.try_clone().ok(), actividad.clone());
        salidas.push(std::thread::spawn(move || {
            let Some(s) = s else { return };
            let mut b = [0u8; 8192];
            loop {
                match r.read(&mut b) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        *actividad.lock().unwrap() = Instant::now();
                        if envia.lock().map(|mut e| e.envia(&mut &s, tipo, &b[..n])).is_err() {
                            break;
                        }
                    }
                }
            }
        }));
    }
    // The child's end ends the session: the reading below is woken by
    // shutting the socket's read side, and the code still goes out.
    let mut child = hijo.child;
    let espera = {
        let (s, acabado) = (s.try_clone().ok(), acabado.clone());
        std::thread::spawn(move || {
            let st = child.wait().ok();
            acabado.store(true, Ordering::Release);
            if let Some(s) = &s {
                let _ = s.shutdown(Shutdown::Read);
            }
            st
        })
    };
    // The watch: the mark taken off, or idle too long.
    let vigia = {
        let (s, actividad, acabado, corte) = (s.try_clone().ok(), actividad.clone(), acabado.clone(), corte.clone());
        let (h, conocidas, entran_f) = (*h, conocidas.to_path_buf(), entran_f.to_path_buf());
        std::thread::spawn(move || {
            while !acabado.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(250));
                let por = if let Some(no) = admitida(&h, &conocidas, &entran_f) {
                    Some(no.motivo().to_string())
                } else if actividad.lock().unwrap().elapsed() >= INACTIVIDAD {
                    Some("inactiva".to_string())
                } else {
                    None
                };
                if let Some(por) = por {
                    *corte.lock().unwrap() = Some(por);
                    if let Some(s) = &s {
                        let _ = s.shutdown(Shutdown::Both);
                    }
                    break;
                }
            }
        })
    };
    // What the client says goes in.
    let mut leido = s;
    let mut entrada = hijo.entrada.take();
    loop {
        match recibe.recibe(&mut leido) {
            Ok((Tipo::Datos, d)) => {
                *actividad.lock().unwrap() = Instant::now();
                if let Some(w) = entrada.as_mut() {
                    if w.write_all(&d).and_then(|_| w.flush()).is_err() {
                        entrada = None;
                    }
                }
            }
            Ok((Tipo::Tamano, d)) if d.len() == 4 => {
                if let Some(m) = &hijo.pty {
                    let ws = libc::winsize {
                        ws_row: u16::from_be_bytes([d[0], d[1]]),
                        ws_col: u16::from_be_bytes([d[2], d[3]]),
                        ws_xpixel: 0,
                        ws_ypixel: 0,
                    };
                    // SAFETY: the pty's master, owned by this session.
                    unsafe { libc::ioctl(m.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };
                }
            }
            // stdin ended: the command's, not a terminal's (^D is a byte).
            Ok((Tipo::Fin, _)) => {
                if hijo.pty.is_none() {
                    entrada = None;
                }
            }
            // Anything else, or the socket closed or cut: the end.
            _ => break,
        }
    }
    drop(entrada);
    // The client went, or the session was cut: the child goes too, by
    // force if it does not listen.
    if !acabado.load(Ordering::Acquire) {
        senal(pid, libc::SIGHUP);
        let t = Instant::now();
        while !acabado.load(Ordering::Acquire) && t.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(20));
        }
        if !acabado.load(Ordering::Acquire) {
            senal(pid, libc::SIGKILL);
        }
    }
    let estado = espera.join().ok().flatten();
    // Whatever is left of the group holds a pipe or the pty: gone too.
    senal(pid, libc::SIGKILL);
    drop(hijo.pty.take());
    for t in salidas {
        let _ = t.join();
    }
    let codigo = estado.and_then(|e| e.code()).unwrap_or(255);
    let _ = envia.lock().map(|mut e| e.envia(&mut &*s, Tipo::Fin, &codigo.to_be_bytes()));
    let _ = vigia.join();
    let c = corte.lock().unwrap().clone();
    c
}

// ── the client ───────────────────────────────────────────────────────────────

/// Where to go: the machine's name, ip and fingerprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destino {
    pub nombre: String,
    pub ip: Ipv4Addr,
    pub huella: Huella,
}

/// `quien` (a name or an IP) among the machines the beacon proved, if it is
/// a known one.
pub fn busca(quien: &str, cerca: &[faro::Visto], conocidas: &[(Huella, String)]) -> Result<Destino, String> {
    let v = cerca
        .iter()
        .find(|v| v.nombre == quien || v.ip.to_string() == quien)
        .ok_or_else(|| format!("{quien} no está en la red (el faro no la ha visto)"))?;
    if !conocidas.iter().any(|(h, _)| *h == v.huella) {
        return Err(format!("{quien} ({}) no es una máquina conocida\n  márcala en Panel › Identidad › Máquinas cerca", v.huella.corta()));
    }
    if v.revocada {
        return Err(format!("{quien} ({}) usa una llave revocada", v.huella.corta()));
    }
    Ok(Destino { nombre: v.nombre.clone(), ip: v.ip, huella: v.huella })
}

/// The terminal in raw mode while it lives.
struct Crudo {
    antes: libc::termios,
}

impl Crudo {
    fn pon() -> Option<Crudo> {
        // SAFETY: termios calls on stdin.
        unsafe {
            if libc::isatty(0) == 0 {
                return None;
            }
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return None;
            }
            let antes = t;
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(0, libc::TCSANOW, &t);
            Some(Crudo { antes })
        }
    }
}

impl Drop for Crudo {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.antes) };
    }
}

fn tamano_terminal() -> (u16, u16) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(1, libc::TIOCGWINSZ as _, &mut ws) } == 0 && ws.ws_row > 0 {
        (ws.ws_row, ws.ws_col)
    } else {
        (24, 80)
    }
}

/// `eshell NAME` or `eshell NAME -- ORDER...`: returns the exit code.
pub fn cliente(args: &[String]) -> i32 {
    let Some(quien) = args.first() else {
        eprintln!("uso: eshell MÁQUINA [-- ORDEN...]");
        return 2;
    };
    let orden = args.iter().position(|a| a == "--").map(|k| args[k + 1..].join(" ")).filter(|o| !o.is_empty());
    let cerca = faro::cerca(Path::new(faro::CERCA), faro::ahora());
    let conocidas = faro::conocidas(Path::new(faro::CONOCIDAS));
    let destino = match busca(quien, &cerca, &conocidas) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("✗ eshell {e}");
            return 1;
        }
    };
    let dir = identidad::carpeta();
    let mias = match Mias::de(&dir) {
        Ok(Some(m)) => m,
        _ => {
            eprintln!("✗ eshell: faltan las llaves de esta máquina (Panel › Identidad)");
            return 1;
        }
    };
    let series = llaves::lee_series(&std::fs::read_to_string(dir.join(llaves::SERIES)).unwrap_or_default());
    let (filas, columnas) = tamano_terminal();
    let abre = Abre { orden, filas, columnas, term: std::env::var("TERM").unwrap_or_default() };
    match conecta(&destino, &mias, &series, &abre) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("✗ eshell {}  {}\n  {e}", destino.nombre, destino.huella.corta());
            1
        }
    }
}

fn conecta(d: &Destino, mias: &Mias, series: &HashMap<Huella, u32>, abre: &Abre) -> Result<i32, String> {
    let s = TcpStream::connect_timeout(&SocketAddr::from((d.ip, PUERTO)), PLAZO_SALUDO).map_err(|e| e.to_string())?;
    s.set_write_timeout(Some(PLAZO_SALUDO)).map_err(|e| e.to_string())?;
    let hecho = {
        let mut c = ConFin { s: &s, fin: Instant::now() + PLAZO_SALUDO };
        saluda(&mut c, mias, &d.huella, faro::ahora(), series, &mut Urandom).map_err(|e| e.to_string())?
    };
    s.set_read_timeout(Some(PLAZO_SALUDO)).map_err(|e| e.to_string())?;
    let (mut envia, mut recibe) = hecho.canal.parte();
    envia.envia(&mut &s, Tipo::Abre, &abre.bytes()).map_err(|e| e.to_string())?;
    match recibe.recibe(&mut &s) {
        Ok((Tipo::Respuesta, b)) if b == [0] => {}
        Ok((Tipo::Respuesta, b)) => return Err(No::de(*b.first().unwrap_or(&4)).texto(&d.nombre)),
        Ok(_) => return Err("respuesta inesperada".into()),
        Err(_) => return Err(format!("{} cerró la conexión", d.nombre)),
    }
    s.set_read_timeout(None).map_err(|e| e.to_string())?;
    let otra = &hecho.otra;
    eprintln!(
        "\x1b[33m◆ eshell\x1b[0m \x1b[1m{}\x1b[0m  \x1b[33m{}\x1b[0m  {}:{PUERTO}\r\n  \
         firma ML-DSA-87 serie {} · cifrado ML-KEM-1024 serie {}\r\n  \
         sesión 3×ML-KEM-1024 · HKDF-SHA-384 · AES-256-GCM · CNSA 2.0\r",
        d.nombre,
        d.huella.corta(),
        d.ip,
        otra.firma.serie,
        otra.cifrado.serie
    );
    let crudo = if abre.orden.is_none() { Crudo::pon() } else { None };
    let envia = Arc::new(Mutex::new(envia));
    // stdin and the terminal's size go out from their own thread.
    {
        let (envia_in, s_in) = (envia.clone(), s.try_clone().map_err(|e| e.to_string())?);
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            let mut stdin = io::stdin().lock();
            loop {
                match stdin.read(&mut b) {
                    Ok(0) | Err(_) => {
                        let _ = envia_in.lock().map(|mut e| e.envia(&mut &s_in, Tipo::Fin, &[]));
                        break;
                    }
                    Ok(n) => {
                        if envia_in.lock().map(|mut e| e.envia(&mut &s_in, Tipo::Datos, &b[..n])).map_or(true, |r| r.is_err()) {
                            break;
                        }
                    }
                }
            }
        });
        if abre.orden.is_none() {
            let (envia, s) = (envia.clone(), s.try_clone().map_err(|e| e.to_string())?);
            std::thread::spawn(move || {
                let mut antes = tamano_terminal();
                loop {
                    std::thread::sleep(Duration::from_millis(250));
                    let ahora = tamano_terminal();
                    if ahora != antes {
                        antes = ahora;
                        if envia.lock().map(|mut e| e.envia(&mut &s, Tipo::Tamano, &tamano(ahora.0, ahora.1))).map_or(true, |r| r.is_err()) {
                            break;
                        }
                    }
                }
            });
        }
    }
    let desde = Instant::now();
    let mut bytes = 0u64;
    let codigo = loop {
        match recibe.recibe(&mut &s) {
            Ok((Tipo::Datos, d)) => {
                bytes += d.len() as u64;
                let mut o = io::stdout().lock();
                let _ = o.write_all(&d);
                let _ = o.flush();
            }
            Ok((Tipo::Error, d)) => {
                bytes += d.len() as u64;
                let _ = io::stderr().write_all(&d);
            }
            Ok((Tipo::Fin, d)) if d.len() == 4 => break i32::from_be_bytes([d[0], d[1], d[2], d[3]]),
            Ok(_) => {}
            Err(_) => break 255,
        }
    };
    drop(crudo);
    if abre.orden.is_none() {
        let t = desde.elapsed().as_secs();
        eprintln!("\x1b[33m◆ eshell\x1b[0m cerrada · {} min {} s · {} KiB", t / 60, t % 60, bytes / 1024);
    }
    Ok(codigo)
}

#[cfg(test)]
#[path = "sesion_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "par_tests.rs"]
mod par_tests;
