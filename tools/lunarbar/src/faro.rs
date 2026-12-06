//! The beacon: how Eclipse machines on the same network find each other,
//! and prove who they are with their ML-DSA-87 key.
//!
//! An ML-DSA-87 key (2592 bytes) and signature (4627) do not fit in an mDNS
//! packet, so finding and proving are two steps:
//!
//! 1. **Announcement**, mDNS (RFC 6762, DNS-SD names of RFC 6763) on
//!    224.0.0.251:5353 under `_eclipse._udp.local`, every [`PERIODO`] and
//!    whenever someone asks. Not signed: it only says where to ask.
//!
//!    ```text
//!    PTR  _eclipse._udp.local         → AFD77756._eclipse._udp.local
//!    TXT  AFD77756._eclipse._udp.local  v=4 h=<SHA-384 of the key> n=<name> p=<port>
//!    ```
//!
//! 2. **Challenge**, TCP to the address the announcement came from, port
//!    `p` ([`PUERTO_RETO`]). The listener sends 32 random bytes; the
//!    machine answers with its name, its public key (unless the listener
//!    already has it) and the ML-DSA-87 signature of [`mensaje`]: the
//!    challenge, the name, its own address and the listener's. The
//!    listener takes the machine only when SHA-384 of the key is the `h`
//!    announced and the signature holds. A fresh challenge every time
//!    makes a copied answer worthless, with no clock to agree on.
//!
//! Every [`REVISA`] a machine heard again is challenged again; a goodbye
//! (TTL 0) is only a reason to challenge at once, since anyone can send
//! one, and a machine that does not answer is taken off. A machine not
//! proven for [`CADUCA`] drops out.
//!
//! Limits, because keys cost nothing to make: packets only from an
//! address of a network this machine is on, at most [`MAX_POR_IP`] a
//! second from each; at most [`MAX_POR_PAQUETE`] announcements read from
//! one packet; one challenge at a time per address and [`MAX_RETOS`] in
//! all, each with a [`ESPERA`] timeout; at most [`MAX_MAQUINAS`] machines.
//! A visible machine answers at most [`MAX_RESPUESTAS`] challenges per
//! address every ten seconds, and only from its announced network.
//!
//! What is proven goes to [`CERCA`], one line per machine, which the
//! control panel's "Identidad" page lists. Whether this machine announces
//! itself and answers is [`CONF`]: `visible = si` and
//! `red = 192.168.1.0/24`, the network it was turned on in. It is off until
//! the panel turns it on, and it stays in that network: a laptop made
//! visible at home does not announce itself on a café's network.
//! Listening needs no setting.
//!
//! The daemon is `lunarpanel --faro`, run by eclipse-init (`faro.service`),
//! with the seed in `~/.e-keys/ml-dsa-87` ([`crate::identidad`]).

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::identidad::{self, base32, de_base32, Huella, Identidad};

/// The mDNS group and port.
pub const GRUPO: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub const PUERTO: u16 = 5353;
/// Where a visible machine answers challenges (TCP).
pub const PUERTO_RETO: u16 = 5380;
/// The service's name, in labels.
pub const SERVICIO: [&str; 3] = ["_eclipse", "_udp", "local"];
/// How often a visible machine announces itself.
pub const PERIODO: Duration = Duration::from_secs(30);
/// How long an announcement holds, its TTL, and how long a machine not
/// proven again stays on the list.
pub const CADUCA: u64 = 150;
/// How often a machine heard again is challenged again.
pub const REVISA: u64 = 60;
/// At most this many packets a second from one address.
pub const MAX_POR_IP: u32 = 5;
/// At most this many announcements read from one packet.
pub const MAX_POR_PAQUETE: usize = 4;
/// At most this many machines on the list.
pub const MAX_MAQUINAS: usize = 64;
/// At most this many addresses counted in one second: past it, what is
/// new waits.
pub const MAX_RECUERDO: usize = 1024;
/// At most this many challenges at once.
pub const MAX_RETOS: usize = 8;
/// At most this many answers to one address every ten seconds.
pub const MAX_RESPUESTAS: u32 = 4;
/// How long a challenge may take, each way.
pub const ESPERA: Duration = Duration::from_secs(2);
pub const CONF: &str = "/etc/eclipse/faro";
pub const CERCA: &str = "/run/eclipse/faro";
pub const CONOCIDAS: &str = "/etc/eclipse/conocidas";

const T_PTR: u16 = 12;
const T_TXT: u16 = 16;
const C_IN: u16 = 1;
/// IN with the cache-flush bit: the TXT record is this machine's alone.
const C_IN_UNICA: u16 = 0x8001;

/// What an announcement says: who to ask, and where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Anuncio {
    pub huella: Huella,
    pub nombre: String,
    pub puerto: u16,
}

impl Anuncio {
    /// The DNS-SD instance: the short fingerprint without its dash.
    pub fn instancia(&self) -> String {
        self.huella.corta().replace('-', "")
    }
}

/// What a challenge's answer signs: the challenge, the name, the address
/// of the machine that answers and of the one that asked, so an answer
/// is good for one challenge, from one machine, to one machine.
pub fn mensaje(reto: &[u8; 32], nombre: &str, de: Ipv4Addr, para: Ipv4Addr) -> Vec<u8> {
    let mut m = b"eclipse-faro-4\n".to_vec();
    m.extend_from_slice(reto);
    m.extend_from_slice(format!("\n{nombre}\n{de}\n{para}").as_bytes());
    m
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

/// The announcement `a` as an mDNS response. A TTL of 0 says the machine
/// is leaving.
pub fn paquete_anuncio(a: &Anuncio, ttl: u32) -> Vec<u8> {
    let inst = a.instancia();
    let nombre_inst = [inst.as_str(), SERVICIO[0], SERVICIO[1], SERVICIO[2]];
    let mut p = vec![0, 0, 0x84, 0, 0, 0, 0, 2, 0, 0, 0, 0];
    let mut ptr = Vec::new();
    nombre_dns(&mut ptr, &nombre_inst);
    registro(&mut p, &SERVICIO, T_PTR, C_IN, ttl, &ptr);
    let mut txt = Vec::new();
    for s in [
        "v=4".to_string(),
        format!("h={}", base32(&a.huella.0)),
        format!("n={}", a.nombre),
        format!("p={}", a.puerto),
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
    /// The announcements in it, with their TTL.
    pub anuncios: Vec<(Anuncio, u32)>,
}

/// The announcement in a TXT record's data, if it is one.
fn anuncio_de_txt(d: &[u8]) -> Option<Anuncio> {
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
    if campos.get("v") != Some(&"4") {
        return None;
    }
    let huella = Huella(de_base32(campos.get("h")?)?.try_into().ok()?);
    let a = Anuncio {
        huella,
        nombre: campos.get("n")?.to_string(),
        puerto: campos.get("p")?.parse().ok().filter(|&p| p != 0)?,
    };
    (a.nombre == nombre_limpio(&a.nombre)).then_some(a)
}

/// What packet `p` holds for the beacon; `None` when it is not DNS. At
/// most [`MAX_POR_PAQUETE`] announcements are read.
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
    for _ in 0..registros {
        let n = lee_nombre(p, &mut pos)?;
        let tipo = u16_en(p, pos)?;
        let ttl = u32_en(p, pos + 4)?;
        let len = u16_en(p, pos + 8)? as usize;
        let datos = p.get(pos + 10..pos + 10 + len)?;
        pos += 10 + len;
        let del_servicio = n.len() == SERVICIO.len() + 1 && es_servicio(&n[1..]);
        if tipo == T_TXT && del_servicio && out.anuncios.len() < MAX_POR_PAQUETE {
            if let Some(a) = anuncio_de_txt(datos) {
                if n[0].eq_ignore_ascii_case(&a.instancia()) {
                    out.anuncios.push((a, ttl));
                }
            }
        }
    }
    Some(out)
}

// ── the challenge ────────────────────────────────────────────────────────────

const PIDE: &[u8; 4] = b"EF4?";
const DA: &[u8; 4] = b"EF4!";

/// A challenge: [`PIDE`], 32 random bytes, and 1 when the key is wanted.
pub fn pide(reto: &[u8; 32], con_clave: bool) -> Vec<u8> {
    let mut p = PIDE.to_vec();
    p.extend_from_slice(reto);
    p.push(con_clave as u8);
    p
}

fn lee_pide(p: &[u8; 37]) -> Option<([u8; 32], bool)> {
    (p[..4] == *PIDE && p[36] <= 1).then(|| (p[4..36].try_into().unwrap(), p[36] == 1))
}

/// The answer to challenge `reto`, from `de` to `para`: [`DA`], the name
/// (one byte of length), 1 and the key or 0, and the signature (two bytes
/// of length).
pub fn responde(semilla: &[u8; 32], nombre: &str, reto: &[u8; 32], con_clave: bool, de: Ipv4Addr, para: Ipv4Addr) -> Vec<u8> {
    let nombre = nombre_limpio(nombre);
    let mut p = DA.to_vec();
    p.push(nombre.len() as u8);
    p.extend_from_slice(nombre.as_bytes());
    p.push(con_clave as u8);
    if con_clave {
        p.extend_from_slice(&Identidad::de_semilla(semilla).publica[..]);
    }
    let firma = identidad::firma(semilla, &mensaje(reto, &nombre, de, para));
    p.extend_from_slice(&(firma.len() as u16).to_be_bytes());
    p.extend_from_slice(&firma);
    p
}

/// Reads an answer off `r`, bounded: the name, the key if it came, the
/// signature.
fn lee_respuesta(r: &mut impl Read) -> Option<(String, Option<Identidad>, Vec<u8>)> {
    let mut cab = [0u8; 5];
    r.read_exact(&mut cab).ok()?;
    if cab[..4] != *DA || cab[4] as usize > 63 {
        return None;
    }
    let mut nombre = vec![0u8; cab[4] as usize];
    r.read_exact(&mut nombre).ok()?;
    let nombre = String::from_utf8(nombre).ok()?;
    let mut f = [0u8; 1];
    r.read_exact(&mut f).ok()?;
    let id = match f[0] {
        0 => None,
        1 => {
            let mut k = vec![0u8; identidad::PUBLICA];
            r.read_exact(&mut k).ok()?;
            Some(Identidad::de_bytes(&k)?)
        }
        _ => return None,
    };
    let mut l = [0u8; 2];
    r.read_exact(&mut l).ok()?;
    if u16::from_be_bytes(l) as usize != identidad::FIRMA {
        return None;
    }
    let mut firma = vec![0u8; identidad::FIRMA];
    r.read_exact(&mut firma).ok()?;
    Some((nombre, id, firma))
}

/// What an answer proves: the key and the name of the machine at `de`,
/// when the key is the fingerprint `h` announced (the one in `ya` when the
/// answer left it out) and it signed this challenge, from `de` to `para`.
pub fn comprueba(
    respuesta: &mut impl Read,
    h: Huella,
    ya: Option<&Identidad>,
    reto: &[u8; 32],
    de: Ipv4Addr,
    para: Ipv4Addr,
) -> Option<(Identidad, String)> {
    let (nombre, id, firma) = lee_respuesta(respuesta)?;
    let id = id.or_else(|| ya.cloned())?;
    (id.huella() == h
        && nombre == nombre_limpio(&nombre)
        && identidad::verifica(&id, &mensaje(reto, &nombre, de, para), &firma))
    .then_some((id, nombre))
}

fn v4(a: SocketAddr) -> Option<Ipv4Addr> {
    match a.ip() {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(ip) => ip.to_ipv4_mapped(),
    }
}

/// 32 bytes from `/dev/urandom`.
fn azar() -> io::Result<[u8; 32]> {
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b)
}

/// Challenges the machine that announced `h` from `de`, on port `puerto`.
pub fn reta(de: Ipv4Addr, puerto: u16, h: Huella, ya: Option<&Identidad>) -> Option<(Identidad, String)> {
    let reto = azar().ok()?;
    let mut s = TcpStream::connect_timeout(&SocketAddr::from((de, puerto)), ESPERA).ok()?;
    s.set_read_timeout(Some(ESPERA)).ok()?;
    s.set_write_timeout(Some(ESPERA)).ok()?;
    let para = v4(s.local_addr().ok()?)?;
    s.write_all(&pide(&reto, ya.is_none())).ok()?;
    comprueba(&mut s, h, ya, &reto, de, para)
}

/// What a visible machine answers with: its seed and name, and the
/// networks it answers in. `None` when it is not visible.
pub type Respondo = Option<([u8; 32], String, Vec<Red>)>;

/// Counts of answers per address, ten seconds at a time.
#[derive(Default)]
pub struct Cupo {
    cuenta: HashMap<Ipv4Addr, (u64, u32)>,
}

impl Cupo {
    /// Whether one more answer to `ip` fits [`MAX_RESPUESTAS`] in this
    /// ten seconds.
    pub fn cabe(&mut self, ip: Ipv4Addr, ahora: u64) -> bool {
        let ventana = ahora / 10;
        if self.cuenta.len() >= MAX_RECUERDO && !self.cuenta.contains_key(&ip) {
            self.cuenta.retain(|_, c| c.0 == ventana);
            if self.cuenta.len() >= MAX_RECUERDO {
                return false;
            }
        }
        let c = self.cuenta.entry(ip).or_insert((ventana, 0));
        if c.0 != ventana {
            *c = (ventana, 0);
        }
        c.1 += 1;
        c.1 <= MAX_RESPUESTAS
    }
}

/// Answers one challenge on `s`, if this machine is visible in a network
/// both ends are in and `ip` has not asked too often.
pub fn atiende(s: &mut TcpStream, yo: &Respondo, cupo: &mut Cupo) -> Option<()> {
    let (semilla, nombre, redes) = yo.as_ref()?;
    let de = v4(s.local_addr().ok()?)?;
    let para = v4(s.peer_addr().ok()?)?;
    if !redes.iter().any(|r| r.contiene(de) && r.contiene(para)) || !cupo.cabe(para, ahora()) {
        return None;
    }
    s.set_read_timeout(Some(ESPERA)).ok()?;
    s.set_write_timeout(Some(ESPERA)).ok()?;
    let mut p = [0u8; 37];
    s.read_exact(&mut p).ok()?;
    let (reto, con_clave) = lee_pide(&p)?;
    s.write_all(&responde(semilla, nombre, &reto, con_clave, de, para)).ok()
}

// ── what is taken ────────────────────────────────────────────────────────────

/// A machine proven, where, and when (seconds since the epoch).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Visto {
    pub huella: Huella,
    pub nombre: String,
    pub ip: Ipv4Addr,
    pub visto: u64,
}

/// What the beacon has proven, the keys it proved them with, and the
/// counts that keep a flood out.
#[derive(Default)]
pub struct Oyente {
    pub vistos: Vec<Visto>,
    claves: HashMap<Huella, Identidad>,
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

    /// Whether the announcement `a`, heard from `from` with `ttl`, calls
    /// for a challenge now: a machine not on the list (while there is
    /// room), one proven longer than [`REVISA`] ago, and a goodbye.
    pub fn toca_retar(&self, a: &Anuncio, from: Ipv4Addr, ttl: u32, ahora: u64, propia: Option<Huella>) -> bool {
        if Some(a.huella) == propia {
            return false;
        }
        match self.vistos.iter().find(|v| v.huella == a.huella && v.ip == from) {
            Some(v) => ttl == 0 || v.visto + REVISA <= ahora,
            None => ttl != 0 && self.vistos.len() < MAX_MAQUINAS,
        }
    }

    /// The key already proven for `h`, so it need not travel again.
    pub fn clave(&self, h: &Huella) -> Option<&Identidad> {
        self.claves.get(h)
    }

    /// A challenge answered: `id` is at `ip`, called `nombre`.
    pub fn probado(&mut self, id: Identidad, nombre: String, ip: Ipv4Addr, ahora: u64) {
        let huella = id.huella();
        let estaba = self.vistos.iter().any(|v| v.huella == huella);
        if !estaba && self.vistos.len() >= MAX_MAQUINAS {
            return;
        }
        self.vistos.retain(|v| v.huella != huella);
        self.vistos.push(Visto { huella, nombre, ip, visto: ahora });
        self.claves.insert(huella, id);
    }

    /// A challenge not answered: the machine is not at `ip` any more.
    pub fn fallido(&mut self, h: Huella, ip: Ipv4Addr) {
        self.vistos.retain(|v| !(v.huella == h && v.ip == ip));
        self.claves.retain(|k, _| self.vistos.iter().any(|v| v.huella == *k));
    }

    /// Drops what was not proven for [`CADUCA`].
    pub fn caduca(&mut self, ahora: u64) {
        self.vistos.retain(|v| v.visto + CADUCA >= ahora);
        self.vistos.sort_by(|a, b| a.nombre.cmp(&b.nombre));
        self.claves.retain(|k, _| self.vistos.iter().any(|v| v.huella == *k));
    }
}

// ── what is kept ─────────────────────────────────────────────────────────────

/// [`CERCA`]'s text: `CÓDIGO<TAB>nombre<TAB>ip<TAB>probado`, one per line.
pub fn texto_cerca(vistos: &[Visto]) -> String {
    let mut s = String::from("# lunarpanel --faro: las máquinas Eclipse probadas en la red.\n");
    for v in vistos {
        s += &format!("{}\t{}\t{}\t{}\n", v.huella.codigo(), v.nombre, v.ip, v.visto);
    }
    s
}

pub fn lee_cerca(texto: &str) -> Vec<Visto> {
    texto
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let mut c = l.split('\t');
            Some(Visto {
                huella: Huella::de_codigo(c.next()?)?,
                nombre: nombre_limpio(c.next()?),
                ip: c.next()?.parse().ok()?,
                visto: c.next()?.parse().ok()?,
            })
        })
        .collect()
}

/// The machines in [`CERCA`] proven in the last [`CADUCA`].
pub fn cerca(path: &Path, ahora: u64) -> Vec<Visto> {
    let mut v = lee_cerca(&std::fs::read_to_string(path).unwrap_or_default());
    v.retain(|x| x.visto + CADUCA >= ahora);
    v
}

/// Seconds since the epoch.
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

/// The fingerprints in [`CONOCIDAS`] and the names they were known by: one
/// code per line, a name after it. Lines that are not an `ECLIPSE2:` code
/// (the Ed25519 keys of before) name no machine and are left as they are.
pub fn conocidas(path: &Path) -> Vec<(Huella, String)> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let h = Huella::de_codigo(w.next()?)?;
            Some((h, w.next().map(nombre_limpio).unwrap_or_default()))
        })
        .collect()
}

/// Adds `v` to [`CONOCIDAS`], or takes it out when it is there. Returns
/// whether it is known now.
pub fn alterna_conocida(path: &Path, v: &Visto) -> io::Result<bool> {
    let texto = std::fs::read_to_string(path).unwrap_or_default();
    let es = |l: &str| {
        l.split_whitespace()
            .next()
            .and_then(Huella::de_codigo)
            .is_some_and(|h| h == v.huella)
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
        out += &format!("{} {}\n", v.huella.codigo(), v.nombre);
    }
    escribe_atomico(path, &out)?;
    Ok(!estaba)
}

/// Whether `v`, not known itself, goes by the name of a machine that is:
/// somebody else's key under a known name.
pub fn suplanta(v: &Visto, conocidas: &[(Huella, String)]) -> bool {
    !conocidas.iter().any(|(h, _)| *h == v.huella)
        && conocidas.iter().any(|(_, n)| n.eq_ignore_ascii_case(&v.nombre))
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

/// Announces `a` on the card `red`, or says goodbye there.
fn envia(s: &UdpSocket, a: &Anuncio, red: Red, ttl: u32) -> io::Result<()> {
    por_tarjeta(s, red.ip)?;
    s.send_to(&paquete_anuncio(a, ttl), SocketAddrV4::new(GRUPO, PUERTO))
        .map(|_| ())
}

/// Answers challenges for ever on [`PUERTO_RETO`], one at a time, as `yo`
/// says now.
fn servidor(yo: Arc<Mutex<Respondo>>) {
    loop {
        let l = match TcpListener::bind((Ipv4Addr::UNSPECIFIED, PUERTO_RETO)) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("faro: tcp {PUERTO_RETO}: {e}; otra vez en 10 s");
                std::thread::sleep(Duration::from_secs(10));
                continue;
            }
        };
        let mut cupo = Cupo::default();
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let ahora_yo = yo.lock().map(|y| y.clone()).unwrap_or(None);
            let _ = atiende(&mut s, &ahora_yo, &mut cupo);
        }
    }
}

/// The daemon: listens for ever, announces and answers where [`CONF`]
/// says, with the seed in `fichero_id`. Never returns; a network that is
/// not there yet is waited for.
pub fn corre(fichero_id: &Path) -> ! {
    let yo: Arc<Mutex<Respondo>> = Arc::new(Mutex::new(None));
    {
        let yo = yo.clone();
        std::thread::spawn(move || servidor(yo));
    }
    let retos = Arc::new(AtomicUsize::new(0));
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
        let (tx, rx) = mpsc::channel::<(Huella, Ipv4Addr, Option<(Identidad, String)>)>();
        let mut pendientes: HashSet<Ipv4Addr> = HashSet::new();
        // What was announced, and where: what a goodbye is owed for.
        let mut anunciado: Vec<(Anuncio, Red)> = Vec::new();
        let mut ultimo: Option<Instant> = None;
        let mut buf = [0u8; 9000];
        let mut escrito = String::new();
        loop {
            let redes = redes();
            une(&s, &redes, &mut unidas);
            let mio = identidad::semilla(fichero_id).ok().flatten();
            let propia = mio.map(|m| Identidad::de_semilla(&m).huella());
            let nombre = nombre_limpio(&identidad::nombre());
            let donde = anunciables(&conf(Path::new(CONF)), &redes);
            let quiero: Vec<(Anuncio, Red)> = match propia {
                Some(huella) => donde
                    .iter()
                    .map(|r| {
                        let a = Anuncio { huella, nombre: nombre.clone(), puerto: PUERTO_RETO };
                        (a, *r)
                    })
                    .collect(),
                None => Vec::new(),
            };
            if let Ok(mut y) = yo.lock() {
                *y = match (mio, donde.is_empty()) {
                    (Some(sem), false) => Some((sem, nombre.clone(), donde.clone())),
                    _ => None,
                };
            }
            // Goodbye where it announced and no longer does: turned off,
            // another network, another key, another name.
            for (a, red) in anunciado.iter().filter(|x| !quiero.contains(x)) {
                if let Err(e) = envia(&s, a, *red, 0) {
                    eprintln!("faro: adiós en {}: {e}", red.ip);
                }
            }
            let nuevo = quiero.iter().any(|x| !anunciado.contains(x));
            anunciado = quiero;
            let toca = nuevo || ultimo.is_none_or(|t| t.elapsed() >= PERIODO);
            let anuncia = |s: &UdpSocket| {
                for (a, red) in &anunciado {
                    if let Err(e) = envia(s, a, *red, CADUCA as u32) {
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
                    for (a, ttl) in l.anuncios {
                        if !oyente.toca_retar(&a, from, ttl, t, propia)
                            || pendientes.contains(&from)
                            || retos.load(Ordering::Acquire) >= MAX_RETOS
                        {
                            continue;
                        }
                        pendientes.insert(from);
                        retos.fetch_add(1, Ordering::AcqRel);
                        let (tx, retos, ya) = (tx.clone(), retos.clone(), oyente.clave(&a.huella).cloned());
                        std::thread::spawn(move || {
                            let r = reta(from, a.puerto, a.huella, ya.as_ref());
                            retos.fetch_sub(1, Ordering::AcqRel);
                            let _ = tx.send((a.huella, from, r));
                        });
                    }
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                Err(e) => {
                    eprintln!("faro: {e}");
                    break;
                }
            }
            for (h, ip, r) in rx.try_iter() {
                pendientes.remove(&ip);
                match r {
                    Some((id, nombre)) => oyente.probado(id, nombre, ip, ahora()),
                    None => oyente.fallido(h, ip),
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
