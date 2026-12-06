//! The beacon: how Eclipse machines on the same network find each other.
//!
//! It speaks multicast DNS (RFC 6762, DNS-SD names of RFC 6763) on
//! 224.0.0.251:5353, under the service `_eclipse._udp.local`. A visible
//! machine announces itself every [`PERIODO`] and whenever it is asked:
//!
//! ```text
//! PTR  _eclipse._udp.local          → AFD77756._eclipse._udp.local
//! TXT  AFD77756._eclipse._udp.local   v=2 k=<key> n=<name> a=<IPv4> t=<time> s=<signature>
//! ```
//!
//! The instance is the short fingerprint without its dash; `k` is the
//! public key in base32; `t` the sender's clock, in seconds since the
//! epoch; `s` the Ed25519 signature of [`Anuncio::mensaje`] (key, name,
//! address and time) with the machine's own key. A TTL of 0 is a goodbye:
//! the machine stopped announcing itself there, or changed its key.
//!
//! What a listener takes ([`Oyente::oye`]):
//!
//! - only from an address of a network this machine is on, and only when
//!   the address signed is the one it came from: nothing from beyond the
//!   router, and nobody announces a key that is not theirs nor replays
//!   someone else's from another address;
//! - only when the time signed is within [`VENTANA`] of this machine's
//!   clock and later than the last one taken for that key: an announcement
//!   copied off the network cannot be sent again;
//! - at most [`MAX_POR_IP`] packets a second from one address, at most
//!   [`MAX_POR_PAQUETE`] announcements checked in one packet, and at most
//!   [`MAX_MAQUINAS`] machines: generating keys costs nothing, so a flood
//!   of valid announcements is capped before it costs memory or CPU.
//!
//! What is heard goes to [`CERCA`], one line per machine, which the control
//! panel's "Identidad" page lists; a machine not heard for [`CADUCA`] drops
//! out. Whether this machine announces itself is [`CONF`]: `visible = si`
//! and `red = 192.168.1.0/24`, the network it was turned on in. It is off
//! until the panel turns it on, and it stays in that network: a laptop made
//! visible at home does not announce its key and name on a café's network,
//! where they would let it be followed from one network to another. It
//! announces itself once per network card that is in that network, each
//! time signing that card's address. Listening needs no setting, and
//! asking who is there says nothing about who asks.
//!
//! The daemon is `lunarpanel --faro`, run by eclipse-init (`faro.service`).

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4, UdpSocket};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::identidad::{self, base32, de_base32, Identidad};

/// The mDNS group and port.
pub const GRUPO: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub const PUERTO: u16 = 5353;
/// The service's name, in labels.
pub const SERVICIO: [&str; 3] = ["_eclipse", "_udp", "local"];
/// How often a visible machine announces itself.
pub const PERIODO: Duration = Duration::from_secs(30);
/// How long an announcement holds: four periods, its TTL.
pub const CADUCA: u64 = 120;
/// How far the time signed may be from this machine's clock, s.
pub const VENTANA: u64 = 24 * 3600;
/// Packets a second taken from one address.
pub const MAX_POR_IP: u32 = 5;
/// Announcements checked in one packet.
pub const MAX_POR_PAQUETE: usize = 4;
/// Machines kept.
pub const MAX_MAQUINAS: usize = 64;
/// At most this many keys' last times, and this many addresses counted in
/// one second: past it, what is new waits.
pub const MAX_RECUERDO: usize = 1024;
/// Whether, and in which network, this machine announces itself.
pub const CONF: &str = "/etc/eclipse/faro";
/// The machines heard, for the panel.
pub const CERCA: &str = "/run/eclipse/faro";
/// The machines the user said they know.
pub const CONOCIDAS: &str = "/etc/eclipse/conocidas";

const T_PTR: u16 = 12;
const T_TXT: u16 = 16;
const C_IN: u16 = 1;
/// The class of a record only its owner answers (RFC 6762 §10.2).
const C_IN_UNICA: u16 = 0x8001;

/// What a machine says of itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Anuncio {
    pub id: Identidad,
    pub nombre: String,
    pub ip: Ipv4Addr,
    /// When it was signed, seconds since the epoch.
    pub t: u64,
}

impl Anuncio {
    /// What is signed: the key, the name, the address, the time and
    /// whether it is a goodbye, one per line. The goodbye is signed so that
    /// an announcement replayed with its TTL set to 0 takes nobody off.
    pub fn mensaje(&self, adios: bool) -> Vec<u8> {
        format!(
            "eclipse-faro-3\n{}\n{}\n{}\n{}\n{}",
            base32(&self.id.publica),
            self.nombre,
            self.ip,
            self.t,
            if adios { "adios" } else { "hola" }
        )
        .into_bytes()
    }

    /// The DNS-SD instance: the short fingerprint without its dash.
    pub fn instancia(&self) -> String {
        self.id.huella().replace('-', "")
    }
}

/// A name a TXT string can carry and the panel can draw: letters, digits,
/// `-`, `_` and `.`, at most 63 of them.
pub fn nombre_limpio(s: &str) -> String {
    let t: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c))
        .take(63)
        .collect();
    if t.is_empty() {
        "eclipse".into()
    } else {
        t
    }
}

/// An IPv4 network: an address of it and its prefix length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Red {
    pub ip: Ipv4Addr,
    pub prefijo: u8,
}

impl Red {
    fn mascara(&self) -> u32 {
        if self.prefijo == 0 {
            0
        } else {
            u32::MAX << (32 - self.prefijo.min(32) as u32)
        }
    }

    pub fn contiene(&self, ip: Ipv4Addr) -> bool {
        u32::from(ip) & self.mascara() == u32::from(self.ip) & self.mascara()
    }

    /// The same network, whatever address of it each names.
    pub fn misma(&self, otra: &Red) -> bool {
        self.prefijo == otra.prefijo && self.contiene(otra.ip)
    }

    /// `192.168.1.0/24`.
    pub fn texto(&self) -> String {
        let base = Ipv4Addr::from(u32::from(self.ip) & self.mascara());
        format!("{base}/{}", self.prefijo)
    }

    pub fn de_texto(s: &str) -> Option<Red> {
        let (ip, p) = s.trim().split_once('/')?;
        let prefijo: u8 = p.parse().ok()?;
        (prefijo <= 32).then_some(Red {
            ip: ip.parse().ok()?,
            prefijo,
        })
    }
}

// ── the wire ─────────────────────────────────────────────────────────────────

fn nombre_dns(out: &mut Vec<u8>, labels: &[&str]) {
    for l in labels {
        out.push(l.len() as u8);
        out.extend_from_slice(l.as_bytes());
    }
    out.push(0);
}

fn registro(out: &mut Vec<u8>, nombre: &[&str], tipo: u16, clase: u16, ttl: u32, datos: &[u8]) {
    nombre_dns(out, nombre);
    out.extend_from_slice(&tipo.to_be_bytes());
    out.extend_from_slice(&clase.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    out.extend_from_slice(&(datos.len() as u16).to_be_bytes());
    out.extend_from_slice(datos);
}

/// The announcement of `a`, signed `firma`, as an mDNS response. A TTL of
/// 0 says the machine is leaving, and `firma` must sign that too.
pub fn paquete_anuncio(a: &Anuncio, firma: &[u8; 64], ttl: u32) -> Vec<u8> {
    let inst = a.instancia();
    let nombre_inst = [inst.as_str(), SERVICIO[0], SERVICIO[1], SERVICIO[2]];
    let mut p = vec![0, 0, 0x84, 0, 0, 0, 0, 2, 0, 0, 0, 0];
    let mut ptr = Vec::new();
    nombre_dns(&mut ptr, &nombre_inst);
    registro(&mut p, &SERVICIO, T_PTR, C_IN, ttl, &ptr);
    let mut txt = Vec::new();
    for s in [
        "v=3".to_string(),
        format!("k={}", base32(&a.id.publica)),
        format!("n={}", a.nombre),
        format!("a={}", a.ip),
        format!("t={}", a.t),
        format!("s={}", base32(firma)),
    ] {
        txt.push(s.len() as u8);
        txt.extend_from_slice(s.as_bytes());
    }
    registro(&mut p, &nombre_inst, T_TXT, C_IN_UNICA, ttl, &txt);
    p
}

/// "Who offers `_eclipse._udp.local`?", as an mDNS query.
pub fn paquete_pregunta() -> Vec<u8> {
    let mut p = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    nombre_dns(&mut p, &SERVICIO);
    p.extend_from_slice(&T_PTR.to_be_bytes());
    p.extend_from_slice(&C_IN.to_be_bytes());
    p
}

/// A name at `*pos` in `p`, compression followed (RFC 1035 §4.1.4), as its
/// labels; `pos` ends after it.
fn lee_nombre(p: &[u8], pos: &mut usize) -> Option<Vec<String>> {
    let mut labels = Vec::new();
    let mut i = *pos;
    let mut saltos = 0;
    let mut fin = None;
    loop {
        let len = *p.get(i)? as usize;
        if len & 0xc0 == 0xc0 {
            let off = ((len & 0x3f) << 8) | *p.get(i + 1)? as usize;
            fin.get_or_insert(i + 2);
            saltos += 1;
            if saltos > 16 {
                return None;
            }
            i = off;
            continue;
        }
        if len == 0 {
            *pos = fin.unwrap_or(i + 1);
            return Some(labels);
        }
        let l = p.get(i + 1..i + 1 + len)?;
        labels.push(String::from_utf8_lossy(l).into_owned());
        i += 1 + len;
    }
}

fn u16_en(p: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*p.get(i)?, *p.get(i + 1)?]))
}

fn u32_en(p: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_be_bytes(p.get(i..i + 4)?.try_into().ok()?))
}

fn es_servicio(labels: &[String]) -> bool {
    labels.len() == SERVICIO.len()
        && labels
            .iter()
            .zip(SERVICIO)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// What a packet holds for the beacon.
#[derive(Debug, Default, PartialEq)]
pub struct Lectura {
    /// Somebody asked who offers the service.
    pub pregunta: bool,
    /// The announcements in it whose signature holds, with their TTL.
    pub anuncios: Vec<(Anuncio, u32)>,
}

/// The announcement in a TXT record's data, if it is one and it is signed
/// by the key it carries, as a goodbye when `ttl` is 0.
fn anuncio_de_txt(d: &[u8], ttl: u32) -> Option<Anuncio> {
    let mut campos: HashMap<&str, &str> = HashMap::new();
    let mut i = 0;
    while i < d.len() {
        let len = d[i] as usize;
        let t = std::str::from_utf8(d.get(i + 1..i + 1 + len)?).ok()?;
        i += 1 + len;
        if let Some((k, v)) = t.split_once('=') {
            campos.insert(k, v);
        }
    }
    if campos.get("v") != Some(&"3") {
        return None;
    }
    let publica: [u8; 32] = de_base32(campos.get("k")?)?.try_into().ok()?;
    let firma: [u8; 64] = de_base32(campos.get("s")?)?.try_into().ok()?;
    let an = Anuncio {
        id: Identidad { publica },
        nombre: campos.get("n")?.to_string(),
        ip: campos.get("a")?.parse().ok()?,
        t: campos.get("t")?.parse().ok()?,
    };
    (an.nombre == nombre_limpio(&an.nombre) && identidad::verifica(&an.id, &an.mensaje(ttl == 0), &firma))
        .then_some(an)
}

/// What packet `p` holds for the beacon; `None` when it is not DNS. At
/// most [`MAX_POR_PAQUETE`] signatures are checked.
pub fn lee(p: &[u8]) -> Option<Lectura> {
    let qd = u16_en(p, 4)?;
    let registros = u16_en(p, 6)? as usize + u16_en(p, 8)? as usize + u16_en(p, 10)? as usize;
    let respuesta = p.get(2)? & 0x80 != 0;
    let mut pos = 12;
    let mut out = Lectura::default();
    for _ in 0..qd {
        let n = lee_nombre(p, &mut pos)?;
        let tipo = u16_en(p, pos)?;
        pos += 4;
        if !respuesta && es_servicio(&n) && (tipo == T_PTR || tipo == 255) {
            out.pregunta = true;
        }
    }
    let mut comprobados = 0;
    for _ in 0..registros {
        let n = lee_nombre(p, &mut pos)?;
        let tipo = u16_en(p, pos)?;
        let ttl = u32_en(p, pos + 4)?;
        let len = u16_en(p, pos + 8)? as usize;
        let datos = p.get(pos + 10..pos + 10 + len)?;
        pos += 10 + len;
        let del_servicio = n.len() == SERVICIO.len() + 1 && es_servicio(&n[1..]);
        if tipo == T_TXT && del_servicio && comprobados < MAX_POR_PAQUETE {
            comprobados += 1;
            if let Some(a) = anuncio_de_txt(datos, ttl) {
                if n[0].eq_ignore_ascii_case(&a.instancia()) {
                    out.anuncios.push((a, ttl));
                }
            }
        }
    }
    Some(out)
}

// ── what is taken ────────────────────────────────────────────────────────────

/// A machine heard, and when (seconds since the epoch).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Visto {
    pub anuncio: Anuncio,
    pub visto: u64,
}

/// What the beacon has heard, and the counts that keep a flood out.
#[derive(Default)]
pub struct Oyente {
    pub vistos: Vec<Visto>,
    /// The last time signed taken, per key: what makes a replay fail. Kept
    /// while that time is still inside [`VENTANA`], at most [`MAX_RECUERDO`].
    ultimo_t: HashMap<[u8; 32], u64>,
    /// Packets taken this second, per address.
    cupo: HashMap<Ipv4Addr, (u64, u32)>,
}

impl Oyente {
    /// Whether a packet from `from` may be read at all: [`MAX_POR_IP`] a
    /// second from each address of a network this machine is on.
    pub fn admite(&mut self, from: Ipv4Addr, ahora: u64, redes: &[Red]) -> bool {
        if !redes.iter().any(|r| r.contiene(from)) {
            return false;
        }
        if self.cupo.len() >= MAX_RECUERDO && !self.cupo.contains_key(&from) {
            // Only the counts of seconds gone may go: forgetting this
            // second's would let an address past its limit.
            self.cupo.retain(|_, c| c.0 == ahora);
            if self.cupo.len() >= MAX_RECUERDO {
                return false;
            }
        }
        let c = self.cupo.entry(from).or_insert((ahora, 0));
        if c.0 != ahora {
            *c = (ahora, 0);
        }
        c.1 += 1;
        c.1 <= MAX_POR_IP
    }

    /// Takes an announcement heard from `from`, signature already checked.
    /// Returns whether the list changed.
    pub fn oye(&mut self, a: Anuncio, ttl: u32, from: Ipv4Addr, ahora: u64, propia: Option<Identidad>) -> bool {
        if a.ip != from || Some(a.id) == propia || a.t.abs_diff(ahora) > VENTANA {
            return false;
        }
        let ultimo = self.ultimo_t.get(&a.id.publica).copied();
        let adios = ttl == 0;
        // A goodbye may come in the same second as the announcement before
        // it; an announcement must be later than the last one.
        if ultimo.is_some_and(|u| if adios { a.t < u } else { a.t <= u }) {
            return false;
        }
        let estaba = self.vistos.iter().any(|v| v.anuncio.id == a.id);
        if !estaba && !adios && self.vistos.len() >= MAX_MAQUINAS {
            return false;
        }
        if ultimo.is_none() && self.ultimo_t.len() >= MAX_RECUERDO {
            // A time can be forgotten once it is outside the window: a
            // replay of it is refused by the window itself.
            self.ultimo_t.retain(|_, t| t.saturating_add(VENTANA) >= ahora);
            if self.ultimo_t.len() >= MAX_RECUERDO {
                return false;
            }
        }
        self.ultimo_t.insert(a.id.publica, a.t);
        self.vistos.retain(|v| v.anuncio.id != a.id);
        if !adios {
            self.vistos.push(Visto { anuncio: a, visto: ahora });
        }
        true
    }

    /// Drops what was not heard for [`CADUCA`].
    pub fn caduca(&mut self, ahora: u64) {
        self.vistos.retain(|v| v.visto + CADUCA >= ahora);
        self.vistos.sort_by(|a, b| a.anuncio.nombre.cmp(&b.anuncio.nombre));
    }
}

// ── what is kept ─────────────────────────────────────────────────────────────

/// [`CERCA`]'s text: `CÓDIGO<TAB>nombre<TAB>ip<TAB>firmado<TAB>oído`, one
/// per line.
pub fn texto_cerca(vistos: &[Visto]) -> String {
    let mut s = String::from("# lunarpanel --faro: las máquinas Eclipse oídas en la red.\n");
    for v in vistos {
        s += &format!(
            "{}\t{}\t{}\t{}\t{}\n",
            v.anuncio.id.codigo(),
            v.anuncio.nombre,
            v.anuncio.ip,
            v.anuncio.t,
            v.visto
        );
    }
    s
}

pub fn lee_cerca(texto: &str) -> Vec<Visto> {
    texto
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let mut c = l.split('\t');
            let id = Identidad::de_codigo(c.next()?)?;
            let nombre = nombre_limpio(c.next()?);
            let ip = c.next()?.parse().ok()?;
            let t = c.next()?.parse().ok()?;
            let visto = c.next()?.parse().ok()?;
            Some(Visto {
                anuncio: Anuncio { id, nombre, ip, t },
                visto,
            })
        })
        .take(MAX_MAQUINAS)
        .collect()
}

/// The machines in [`CERCA`] heard within [`CADUCA`] of `ahora`.
pub fn cerca(path: &Path, ahora: u64) -> Vec<Visto> {
    let mut v = lee_cerca(&std::fs::read_to_string(path).unwrap_or_default());
    v.retain(|x| x.visto + CADUCA >= ahora);
    v
}

pub fn ahora() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn escribe_atomico(path: &Path, texto: &str) -> io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension(format!("nuevo.{}", std::process::id()));
    std::fs::write(&tmp, texto)?;
    std::fs::rename(&tmp, path)
}

/// What [`CONF`] says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Conf {
    pub visible: bool,
    /// The network it was made visible in. Visible is never without one:
    /// a file from before it was kept reads as hidden.
    pub red: Option<Red>,
}

pub fn conf(path: &Path) -> Conf {
    let t = std::fs::read_to_string(path).unwrap_or_default();
    let get = |k: &str| {
        t.lines()
            .filter_map(|l| l.split_once('='))
            .find(|(a, _)| a.trim() == k)
            .map(|(_, v)| v.trim().to_string())
    };
    let red = get("red").and_then(|r| Red::de_texto(&r));
    Conf {
        visible: red.is_some() && matches!(get("visible").as_deref(), Some("si" | "sí")),
        red,
    }
}

/// Whether [`CONF`] says `visible = si`.
pub fn visible(path: &Path) -> bool {
    conf(path).visible
}

/// Turns announcing on, in network `red`, or off. On needs a network: with
/// none it would announce in whichever came next.
pub fn pon_visible(path: &Path, si: bool, red: Option<Red>) -> io::Result<()> {
    if si && red.is_none() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "sin red"));
    }
    let mut t = format!(
        "# Eclipse OS: si esta máquina se anuncia en la red local (lunarpanel --faro),\n\
         # y en qué red: fuera de ella no se anuncia.\n\
         visible = {}\n",
        if si { "si" } else { "no" }
    );
    if let (true, Some(r)) = (si, red) {
        t += &format!("red = {}\n", r.texto());
    }
    escribe_atomico(path, &t)
}

/// The cards of this machine's networks that `c` says to announce on.
pub fn anunciables(c: &Conf, redes: &[Red]) -> Vec<Red> {
    if !c.visible {
        return Vec::new();
    }
    redes
        .iter()
        .filter(|r| c.red.is_some_and(|m| m.misma(r)))
        .copied()
        .collect()
}

/// A key as [`CONOCIDAS`] keeps it: a code, or the `ECLIPSE:` code of
/// before the check bytes, which a file written then still has.
fn id_guardado(s: &str) -> Option<Identidad> {
    Identidad::de_codigo(s).or_else(|| {
        let publica = de_base32(s.strip_prefix("ECLIPSE:")?)?.try_into().ok()?;
        Some(Identidad { publica })
    })
}

/// The keys in [`CONOCIDAS`] and the names they were known by: one code
/// per line, a name after it.
pub fn conocidas(path: &Path) -> Vec<(Identidad, String)> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let id = id_guardado(w.next()?)?;
            Some((id, w.next().map(nombre_limpio).unwrap_or_default()))
        })
        .collect()
}

/// Adds `a` to [`CONOCIDAS`], or takes it out when it is there. Returns
/// whether it is known now.
pub fn alterna_conocida(path: &Path, a: &Anuncio) -> io::Result<bool> {
    let texto = std::fs::read_to_string(path).unwrap_or_default();
    let codigo = a.id.codigo();
    let es = |l: &str| {
        l.split_whitespace()
            .next()
            .and_then(id_guardado)
            .is_some_and(|i| i == a.id)
    };
    let estaba = texto.lines().any(es);
    let mut out: String = texto
        .lines()
        .filter(|l| !es(l))
        .map(|l| format!("{l}\n"))
        .collect();
    if out.is_empty() {
        out += "# Eclipse OS: las máquinas que conoces (código y nombre).\n";
    }
    if !estaba {
        out += &format!("{codigo} {}\n", a.nombre);
    }
    escribe_atomico(path, &out)?;
    Ok(!estaba)
}

/// Whether `a`, not known itself, goes by the name of a machine that is:
/// somebody else's key under a known name.
pub fn suplanta(a: &Anuncio, conocidas: &[(Identidad, String)]) -> bool {
    !conocidas.iter().any(|(id, _)| *id == a.id)
        && conocidas.iter().any(|(_, n)| n.eq_ignore_ascii_case(&a.nombre))
}

// ── the daemon ───────────────────────────────────────────────────────────────

/// This machine's IPv4 networks, loopback left out, one per card address.
pub fn redes() -> Vec<Red> {
    let mut ifs: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `ifs` with a list freed below.
    if unsafe { libc::getifaddrs(&mut ifs) } != 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cur = ifs;
    let v4 = |sa: *const libc::sockaddr| -> Option<Ipv4Addr> {
        // SAFETY: a non-null sockaddr from getifaddrs; AF_INET ones are
        // sockaddr_in.
        unsafe {
            if sa.is_null() || (*sa).sa_family as i32 != libc::AF_INET {
                return None;
            }
            let sin = &*(sa as *const libc::sockaddr_in);
            Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)))
        }
    };
    while !cur.is_null() {
        // SAFETY: `cur` is a node of the list getifaddrs returned.
        let ifa = unsafe { &*cur };
        if let Some(ip) = v4(ifa.ifa_addr) {
            let prefijo = v4(ifa.ifa_netmask).map_or(32, |m| u32::from(m).count_ones() as u8);
            if !ip.is_loopback() && !ip.is_unspecified() && !out.iter().any(|r: &Red| r.ip == ip) {
                out.push(Red { ip, prefijo });
            }
        }
        cur = ifa.ifa_next;
    }
    // SAFETY: `ifs` came from getifaddrs.
    unsafe { libc::freeifaddrs(ifs) };
    out
}

/// A UDP socket on 0.0.0.0:5353 with SO_REUSEADDR (an Avahi on the same
/// machine keeps working). It joins the mDNS group card by card: see
/// [`une`].
fn socket() -> io::Result<UdpSocket> {
    use std::os::fd::FromRawFd;
    // SAFETY: plain socket calls on a descriptor this function owns.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is ours; UdpSocket closes it from here on.
    let s = unsafe { UdpSocket::from_raw_fd(fd) };
    let uno: libc::c_int = 1;
    // SAFETY: a c_int option of the size given.
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            &uno as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    let sin = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: PUERTO.to_be(),
        sin_addr: libc::in_addr { s_addr: 0 },
        sin_zero: [0; 8],
    };
    // SAFETY: `sin` is a sockaddr_in of the size given.
    let r = unsafe {
        libc::bind(
            fd,
            &sin as *const _ as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    s.set_multicast_ttl_v4(255)?;
    s.set_read_timeout(Some(Duration::from_secs(1)))?;
    Ok(s)
}

/// Keeps `s` in the mDNS group on every card of `redes`, and on no other:
/// one membership hears only one card. `unidas` is where it is now.
fn une(s: &UdpSocket, redes: &[Red], unidas: &mut Vec<Ipv4Addr>) {
    unidas.retain(|ip| {
        let sigue = redes.iter().any(|r| r.ip == *ip);
        if !sigue {
            let _ = s.leave_multicast_v4(&GRUPO, ip);
        }
        sigue
    });
    for r in redes {
        if !unidas.contains(&r.ip) {
            match s.join_multicast_v4(&GRUPO, &r.ip) {
                Ok(()) => unidas.push(r.ip),
                Err(e) => eprintln!("faro: grupo en {}: {e}", r.ip),
            }
        }
    }
}

/// Sends what follows out of the card with address `ip`.
fn por_tarjeta(s: &UdpSocket, ip: Ipv4Addr) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let a = libc::in_addr {
        s_addr: u32::from(ip).to_be(),
    };
    // SAFETY: an in_addr option of the size given, on our socket.
    let r = unsafe {
        libc::setsockopt(
            s.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_IF,
            &a as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::in_addr>() as libc::socklen_t,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Announces `sem`'s key on the card `red`, or says goodbye there.
fn envia(s: &UdpSocket, sem: &[u8; 32], red: Red, ttl: u32) -> io::Result<()> {
    let a = Anuncio {
        id: Identidad::de_semilla(sem),
        nombre: nombre_limpio(&identidad::nombre()),
        ip: red.ip,
        t: ahora(),
    };
    let f = identidad::firma(sem, &a.mensaje(ttl == 0));
    por_tarjeta(s, red.ip)?;
    s.send_to(&paquete_anuncio(&a, &f, ttl), SocketAddrV4::new(GRUPO, PUERTO))
        .map(|_| ())
}

/// The daemon: listens for ever, announces where [`CONF`] says. Never
/// returns; a network that is not there yet is waited for.
pub fn corre(fichero_id: &Path) -> ! {
    loop {
        let s = match socket() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("faro: {e}; otra vez en 10 s");
                std::thread::sleep(Duration::from_secs(10));
                continue;
            }
        };
        let mut unidas = Vec::new();
        une(&s, &redes(), &mut unidas);
        let _ = s.send_to(&paquete_pregunta(), SocketAddrV4::new(GRUPO, PUERTO));
        let mut oyente = Oyente::default();
        // What was announced, and where: what a goodbye is owed for.
        let mut anunciado: Vec<([u8; 32], Red)> = Vec::new();
        let mut ultimo: Option<Instant> = None;
        let mut buf = [0u8; 9000];
        let mut escrito = String::new();
        loop {
            let redes = redes();
            une(&s, &redes, &mut unidas);
            let mio = identidad::semilla(fichero_id).ok().flatten();
            let quiero: Vec<([u8; 32], Red)> = match mio {
                Some(sem) => anunciables(&conf(Path::new(CONF)), &redes)
                    .into_iter()
                    .map(|r| (sem, r))
                    .collect(),
                None => Vec::new(),
            };
            // Goodbye where it announced and no longer does: turned off,
            // another network, another key.
            for (sem, red) in anunciado.iter().filter(|x| !quiero.contains(x)) {
                if let Err(e) = envia(&s, sem, *red, 0) {
                    eprintln!("faro: adiós en {}: {e}", red.ip);
                }
            }
            let nuevo = quiero.iter().any(|x| !anunciado.contains(x));
            anunciado = quiero;
            let toca = nuevo || ultimo.is_none_or(|t| t.elapsed() >= PERIODO);
            let anuncia = |s: &UdpSocket| {
                for (sem, red) in &anunciado {
                    if let Err(e) = envia(s, sem, *red, CADUCA as u32) {
                        eprintln!("faro: en {}: {e}", red.ip);
                    }
                }
            };
            if toca && !anunciado.is_empty() {
                anuncia(&s);
                ultimo = Some(Instant::now());
            }
            match s.recv_from(&mut buf) {
                Ok((n, from)) => {
                    let IpAddr::V4(from) = from.ip() else { continue };
                    let t = ahora();
                    if !oyente.admite(from, t, &redes) {
                        continue;
                    }
                    let Some(l) = lee(&buf[..n]) else { continue };
                    if l.pregunta
                        && !anunciado.is_empty()
                        && ultimo.is_none_or(|u| u.elapsed() >= Duration::from_secs(1))
                    {
                        anuncia(&s);
                        ultimo = Some(Instant::now());
                    }
                    let propia = mio.map(|m| Identidad::de_semilla(&m));
                    for (a, ttl) in l.anuncios {
                        oyente.oye(a, ttl, from, t, propia);
                    }
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                Err(e) => {
                    eprintln!("faro: {e}");
                    break;
                }
            }
            oyente.caduca(ahora());
            let texto = texto_cerca(&oyente.vistos);
            if texto != escrito {
                match escribe_atomico(Path::new(CERCA), &texto) {
                    Ok(()) => escrito = texto,
                    Err(e) => eprintln!("faro: {CERCA}: {e}"),
                }
            }
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

#[cfg(test)]
#[path = "faro_tests.rs"]
mod tests;
