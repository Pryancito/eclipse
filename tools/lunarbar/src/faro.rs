//! The beacon: how Eclipse machines on the same network find each other,
//! and prove who they are: their root key ([`crate::llaves`]) vouches for
//! a signing key, and the signing key signs the challenge.
//!
//! ML-DSA-87 keys (2592 bytes) and signatures (4627) do not fit in an mDNS
//! packet, so finding and proving are two steps:
//!
//! 1. **Announcement**, mDNS (RFC 6762, DNS-SD names of RFC 6763) on
//!    224.0.0.251:5353 under `_eclipse._udp.local`, every [`PERIODO`] and
//!    whenever someone asks. Not signed: it only says where to ask.
//!
//!    ```text
//!    PTR  _eclipse._udp.local         → AFD77756._eclipse._udp.local
//!    TXT  AFD77756._eclipse._udp.local  v=5 h=<SHA-384 of the root> n=<name> p=<port>
//!    ```
//!
//! 2. **Challenge**, TCP to the address the announcement came from, port
//!    `p` ([`PUERTO_RETO`]). The listener sends 32 random bytes, and says
//!    whether it holds the root's public key and which serial of the
//!    signing key it holds. The machine answers with its name, the root's
//!    public key and the signing key's aval when the listener lacks them,
//!    the signing key's serial, and the signing key's ML-DSA-87 signature
//!    of [`mensaje`]: the challenge, the name, its own address, the
//!    listener's and the serial. The listener takes the machine only when
//!    SHA-384 of the root is the `h` announced, the root vouches for the
//!    signing key, its dates hold, and the signature holds. A fresh
//!    challenge every time makes a copied answer worthless. The first
//!    answer is about 14 KB; once the root and the aval are held, 4.7 KB.
//!
//!    A serial lower than the highest seen of that machine (kept in
//!    `~/.e-keys/series`) is a key renewed since: the machine is listed
//!    as revoked, not proven.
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
//! with the keys in `~/.e-keys/` ([`crate::llaves`]); while the root is
//! there it renews the signing and encryption keys before they run out.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::identidad::{self, base32, de_base32, Huella, Identidad};
use crate::llaves::{self, Aval, Uso};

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
/// At most this many answers to one address every [`VENTANA_RESPUESTAS`]
/// seconds.
pub const MAX_RESPUESTAS: u32 = 4;
/// The seconds [`MAX_RESPUESTAS`] counts over: any this many in a row, not
/// the tens of seconds of the clock.
pub const VENTANA_RESPUESTAS: u64 = 10;
/// Strangers on the list from one address, at most.
pub const MAX_POR_DIRECCION: usize = 2;
/// Seconds between two challenges a goodbye may set off for one machine.
pub const ESPERA_ADIOS: u64 = 10;
/// Challenges answered at once.
pub const MAX_ATENDIDOS: usize = 4;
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
/// of the machine that answers and of the one that asked, and the signing
/// key's serial, so an answer is good for one challenge, from one machine,
/// to one machine, with one key.
pub fn mensaje(reto: &[u8; 32], nombre: &str, de: Ipv4Addr, para: Ipv4Addr, serie: u32) -> Vec<u8> {
    let mut m = b"eclipse-faro-5\n".to_vec();
    m.extend_from_slice(reto);
    m.extend_from_slice(format!("\n{nombre}\n{de}\n{para}\n{serie}").as_bytes());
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
        "v=5".to_string(),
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
    // RFC 1035 §2.3.4: a name is at most 255 bytes. Without the limit a
    // packet of questions all pointing into one long run of labels costs
    // the loop thousands of strings each.
    let mut total = 0usize;
    loop {
        let len = *p.get(i)? as usize;
        if len & 0xc0 == 0xc0 {
            let off = ((len & 0x3f) << 8) | *p.get(i + 1)? as usize;
            // Only backwards, to something read before.
            if off >= i {
                return None;
            }
            fin.get_or_insert(i + 2);
            saltos += 1;
            if saltos > 16 {
                return None;
            }
            i = off;
            continue;
        }
        if len & 0xc0 != 0 {
            return None;
        }
        total += len + 1;
        if total > 255 {
            return None;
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
    if campos.get("v") != Some(&"5") {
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

const PIDE: &[u8; 4] = b"EF5?";
const DA: &[u8; 4] = b"EF5!";
const LARGO_PIDE: usize = 41;

/// A challenge: [`PIDE`], 32 random bytes, 1 when the root's public key is
/// wanted, and the serial of the signing key already held (0: none).
pub fn pide(reto: &[u8; 32], con_raiz: bool, tengo: u32) -> Vec<u8> {
    let mut p = PIDE.to_vec();
    p.extend_from_slice(reto);
    p.push(con_raiz as u8);
    p.extend_from_slice(&tengo.to_be_bytes());
    p
}

fn lee_pide(p: &[u8; LARGO_PIDE]) -> Option<([u8; 32], bool, u32)> {
    (p[..4] == *PIDE && p[36] <= 1).then(|| {
        let reto = p[4..36].try_into().unwrap();
        (
            reto,
            p[36] == 1,
            u32::from_be_bytes(p[37..41].try_into().unwrap()),
        )
    })
}

/// What a visible machine answers with: its signing key's seed and aval,
/// its root's public key, its name, and the networks it answers in.
#[derive(Clone)]
pub struct Yo {
    pub semilla: [u8; 32],
    pub aval: Aval,
    pub raiz: Identidad,
    pub nombre: String,
    pub redes: Vec<Red>,
}

/// `None` when this machine is not visible.
pub type Respondo = Option<Yo>;

/// What a listener holds of a machine already: its root, and the aval of
/// its signing key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ya {
    pub raiz: Option<Identidad>,
    pub aval: Option<Aval>,
}

/// What an answer proves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probado {
    pub raiz: Identidad,
    pub aval: Aval,
    pub nombre: String,
}

/// The answer to challenge `reto`, from `de` to `para`: [`DA`], the name
/// (one byte of length), 1 and the root's public key or 0, the serial, 1
/// and the aval or 0 (left out when the listener holds that serial), and
/// the signature (two bytes of length).
pub fn responde(
    yo: &Yo,
    reto: &[u8; 32],
    con_raiz: bool,
    tengo: u32,
    de: Ipv4Addr,
    para: Ipv4Addr,
) -> Vec<u8> {
    let nombre = nombre_limpio(&yo.nombre);
    let mut p = DA.to_vec();
    p.push(nombre.len() as u8);
    p.extend_from_slice(nombre.as_bytes());
    p.push(con_raiz as u8);
    if con_raiz {
        p.extend_from_slice(&yo.raiz.publica[..]);
    }
    p.extend_from_slice(&yo.aval.serie.to_be_bytes());
    let con_aval = tengo != yo.aval.serie;
    p.push(con_aval as u8);
    if con_aval {
        p.extend_from_slice(&yo.aval.bytes());
    }
    let firma = identidad::firma(
        &yo.semilla,
        &mensaje(reto, &nombre, de, para, yo.aval.serie),
    );
    p.extend_from_slice(&(firma.len() as u16).to_be_bytes());
    p.extend_from_slice(&firma);
    p
}

/// An answer as read: the name, the root if it came, the serial, the aval
/// if it came, the signature.
type Respuesta = (String, Option<Identidad>, u32, Option<Aval>, Vec<u8>);

/// Reads an answer off `r`, bounded.
fn lee_respuesta(r: &mut impl Read) -> Option<Respuesta> {
    let mut byte = || -> Option<u8> {
        let mut b = [0u8; 1];
        r.read_exact(&mut b).ok()?;
        Some(b[0])
    };
    let mut cab = [0u8; 4];
    for c in cab.iter_mut() {
        *c = byte()?;
    }
    let largo = byte()? as usize;
    if cab != *DA || largo > 63 {
        return None;
    }
    let mut nombre = vec![0u8; largo];
    r.read_exact(&mut nombre).ok()?;
    let nombre = String::from_utf8(nombre).ok()?;
    let mut f = [0u8; 1];
    r.read_exact(&mut f).ok()?;
    let raiz = match f[0] {
        0 => None,
        1 => {
            let mut k = vec![0u8; identidad::PUBLICA];
            r.read_exact(&mut k).ok()?;
            Some(Identidad::de_bytes(&k)?)
        }
        _ => return None,
    };
    let mut serie = [0u8; 4];
    r.read_exact(&mut serie).ok()?;
    let serie = u32::from_be_bytes(serie);
    r.read_exact(&mut f).ok()?;
    let aval = match f[0] {
        0 => None,
        1 => Some(Aval::lee(r)?),
        _ => return None,
    };
    let mut l = [0u8; 2];
    r.read_exact(&mut l).ok()?;
    if u16::from_be_bytes(l) as usize != identidad::FIRMA {
        return None;
    }
    let mut firma = vec![0u8; identidad::FIRMA];
    r.read_exact(&mut firma).ok()?;
    Some((nombre, raiz, serie, aval, firma))
}

/// What an answer proves, at `ahora`: the root and signing key of the
/// machine at `de`, when the root is the fingerprint `h` announced (the
/// one in `ya` when the answer left it out), it vouches for the signing
/// key (the aval in `ya` when the answer left it out), whose dates hold,
/// and that key signed this challenge, from `de` to `para`.
#[allow(clippy::too_many_arguments)]
pub fn comprueba(
    respuesta: &mut impl Read,
    h: Huella,
    ya: &Ya,
    reto: &[u8; 32],
    de: Ipv4Addr,
    para: Ipv4Addr,
    ahora: u64,
) -> Option<Probado> {
    let (nombre, raiz, serie, aval, firma) = lee_respuesta(respuesta)?;
    let raiz = raiz.or_else(|| ya.raiz.clone())?;
    let aval = aval.or_else(|| ya.aval.clone().filter(|a| a.serie == serie))?;
    let clave = Identidad::de_bytes(&aval.publica)?;
    (raiz.huella() == h
        && nombre == nombre_limpio(&nombre)
        && aval.uso == Uso::Firma
        && aval.serie == serie
        && aval.de_raiz(&raiz)
        && aval.vigente(ahora)
        && identidad::verifica(&clave, &mensaje(reto, &nombre, de, para, serie), &firma))
    .then_some(Probado { raiz, aval, nombre })
}

fn v4(a: SocketAddr) -> Option<Ipv4Addr> {
    match a.ip() {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(ip) => ip.to_ipv4_mapped(),
    }
}

/// A stream read against one deadline for the whole exchange, not one
/// per read: with a timeout per read, a peer sending a byte every
/// [`ESPERA`] less a little holds the exchange for hours.
pub struct ConPlazo<'a> {
    pub s: &'a TcpStream,
    pub fin: Instant,
}

impl Read for ConPlazo<'_> {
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

/// Challenges the machine that announced `h` from `de`, on port `puerto`.
pub fn reta(de: Ipv4Addr, puerto: u16, h: Huella, ya: &Ya) -> Option<Probado> {
    let reto = identidad::azar::<32>(b"reto").ok()?;
    let mut s = TcpStream::connect_timeout(&SocketAddr::from((de, puerto)), ESPERA).ok()?;
    s.set_write_timeout(Some(ESPERA)).ok()?;
    let para = v4(s.local_addr().ok()?)?;
    let tengo = ya.aval.as_ref().map_or(0, |a| a.serie);
    s.write_all(&pide(&reto, ya.raiz.is_none(), tengo)).ok()?;
    let mut r = io::BufReader::new(ConPlazo {
        s: &s,
        fin: Instant::now() + 2 * ESPERA,
    });
    comprueba(&mut r, h, ya, &reto, de, para, ahora())
}

/// The answers given to each address in the last [`VENTANA_RESPUESTAS`]
/// seconds, by when (seconds since the epoch).
///
/// Not a count per ten seconds of the clock: that let an address that
/// asked at :09 and again at :10 have twice [`MAX_RESPUESTAS`] in two
/// seconds, and it failed the test that asks five times in a row whenever
/// the five straddled a multiple of ten (CI, 7 runs from 2026-12-06 to
/// 2026-12-11, master among them).
#[derive(Default)]
pub struct Cupo {
    dadas: HashMap<Ipv4Addr, Vec<u64>>,
}

impl Cupo {
    /// Whether one more answer to `ip` fits [`MAX_RESPUESTAS`] in the last
    /// [`VENTANA_RESPUESTAS`] seconds, and if so, counts it.
    pub fn cabe(&mut self, ip: Ipv4Addr, ahora: u64) -> bool {
        // An answer "after" now is one from before the clock was set back:
        // it no longer counts, rather than counting until the clock catches
        // up with it.
        let cuenta = |t: &u64| *t <= ahora && ahora - *t < VENTANA_RESPUESTAS;
        if self.dadas.len() >= MAX_RECUERDO && !self.dadas.contains_key(&ip) {
            self.dadas.retain(|_, d| {
                d.retain(cuenta);
                !d.is_empty()
            });
            if self.dadas.len() >= MAX_RECUERDO {
                return false;
            }
        }
        let d = self.dadas.entry(ip).or_default();
        d.retain(cuenta);
        if d.len() >= MAX_RESPUESTAS as usize {
            return false;
        }
        d.push(ahora);
        true
    }
}

/// Answers one challenge on `s`, if this machine is visible in a network
/// both ends are in and `ip` has not asked too often by `ahora` (seconds
/// since the epoch).
pub fn atiende(s: &mut TcpStream, yo: &Respondo, cupo: &Mutex<Cupo>, ahora: u64) -> Option<()> {
    let yo = yo.as_ref()?;
    let de = v4(s.local_addr().ok()?)?;
    let para = v4(s.peer_addr().ok()?)?;
    if !yo.redes.iter().any(|r| r.contiene(de) && r.contiene(para))
        || !cupo.lock().ok()?.cabe(para, ahora)
    {
        return None;
    }
    s.set_write_timeout(Some(ESPERA)).ok()?;
    let mut p = [0u8; LARGO_PIDE];
    ConPlazo {
        s,
        fin: Instant::now() + ESPERA,
    }
    .read_exact(&mut p)
    .ok()?;
    let (reto, con_raiz, tengo) = lee_pide(&p)?;
    s.write_all(&responde(yo, &reto, con_raiz, tengo, de, para))
        .ok()
}

// ── what is taken ────────────────────────────────────────────────────────────

/// A machine proven, where, and when (seconds since the epoch), with the
/// serial of its signing key; `revocada` when that serial is lower than
/// one seen of it before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Visto {
    pub huella: Huella,
    pub nombre: String,
    pub ip: Ipv4Addr,
    pub visto: u64,
    pub serie: u32,
    pub revocada: bool,
}

/// What the beacon has proven, the keys it proved them with, the highest
/// serial seen of each machine, and the counts that keep a flood out.
#[derive(Default)]
pub struct Oyente {
    pub vistos: Vec<Visto>,
    claves: HashMap<Huella, Ya>,
    pub series: HashMap<Huella, u32>,
    /// The machines in [`CONOCIDAS`]: they always fit, in the list and in
    /// the serials kept, whatever strangers fill them with.
    pub fijas: HashSet<Huella>,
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
    pub fn toca_retar(
        &self,
        a: &Anuncio,
        from: Ipv4Addr,
        ttl: u32,
        ahora: u64,
        propia: Option<Huella>,
    ) -> bool {
        if Some(a.huella) == propia {
            return false;
        }
        match self
            .vistos
            .iter()
            .find(|v| v.huella == a.huella && v.ip == from)
        {
            // A goodbye is not signed, and anybody can send one with this
            // address: at most one challenge per [`ESPERA_ADIOS`] for it,
            // under what the machine answers, or a stream of them makes it
            // fail one and drop off the list.
            Some(v) => (ttl == 0 && v.visto + ESPERA_ADIOS <= ahora) || v.visto + REVISA <= ahora,
            None => ttl != 0 && self.cabe(&a.huella, from),
        }
    }

    /// Whether a machine not on the list may join it, from `ip`: a known
    /// one always; a stranger while there is room and its address does not
    /// hold [`MAX_POR_DIRECCION`] already, so one address cannot fill the
    /// list with keys made for it.
    fn cabe(&self, h: &Huella, ip: Ipv4Addr) -> bool {
        self.fijas.contains(h)
            || (self.vistos.len() < MAX_MAQUINAS
                && self.vistos.iter().filter(|v| v.ip == ip).count() < MAX_POR_DIRECCION)
    }

    /// What is held of `h` already, so it need not travel again.
    pub fn ya(&self, h: &Huella) -> Ya {
        self.claves.get(h).cloned().unwrap_or_default()
    }

    /// A challenge answered at `ip`. A serial lower than the highest seen
    /// of that machine is listed as revoked. Returns whether the highest
    /// serials changed, to be kept.
    pub fn probado(&mut self, p: Probado, ip: Ipv4Addr, ahora: u64) -> bool {
        let huella = p.raiz.huella();
        let estaba = self.vistos.iter().any(|v| v.huella == huella);
        if !estaba && !self.cabe(&huella, ip) {
            return false;
        }
        let serie = p.aval.serie;
        let maxima = self.series.get(&huella).copied().unwrap_or(0);
        let revocada = serie < maxima;
        let sube = serie > maxima;
        if sube {
            if !self.series.contains_key(&huella) && self.series.len() >= MAX_RECUERDO {
                // Full of strangers (keys cost nothing to make): one goes,
                // never a known machine. A known machine always gets in.
                let fuera = self
                    .series
                    .keys()
                    .find(|k| !self.fijas.contains(*k))
                    .copied();
                match fuera {
                    Some(k) => {
                        self.series.remove(&k);
                    }
                    None if self.fijas.contains(&huella) => {}
                    None => return self.lista(p, huella, ip, ahora, serie, revocada, false),
                }
            }
            self.series.insert(huella, serie);
        }
        self.lista(p, huella, ip, ahora, serie, revocada, sube)
    }

    #[allow(clippy::too_many_arguments)]
    fn lista(
        &mut self,
        p: Probado,
        huella: Huella,
        ip: Ipv4Addr,
        ahora: u64,
        serie: u32,
        revocada: bool,
        sube: bool,
    ) -> bool {
        self.vistos.retain(|v| v.huella != huella);
        self.vistos.push(Visto {
            huella,
            nombre: p.nombre,
            ip,
            visto: ahora,
            serie,
            revocada,
        });
        let aval = (!revocada).then_some(p.aval);
        self.claves.insert(
            huella,
            Ya {
                raiz: Some(p.raiz),
                aval,
            },
        );
        sube
    }

    /// A challenge not answered: the machine is not at `ip` any more.
    pub fn fallido(&mut self, h: Huella, ip: Ipv4Addr) {
        self.vistos.retain(|v| !(v.huella == h && v.ip == ip));
        self.claves
            .retain(|k, _| self.vistos.iter().any(|v| v.huella == *k));
    }

    /// Drops what was not proven for [`CADUCA`].
    pub fn caduca(&mut self, ahora: u64) {
        self.vistos.retain(|v| v.visto + CADUCA >= ahora);
        self.vistos.sort_by(|a, b| a.nombre.cmp(&b.nombre));
        self.claves
            .retain(|k, _| self.vistos.iter().any(|v| v.huella == *k));
    }
}

// ── what is kept ─────────────────────────────────────────────────────────────

/// [`CERCA`]'s text: `CÓDIGO<TAB>nombre<TAB>ip<TAB>probado<TAB>serie<TAB>estado`,
/// one per line; the state is `ok` or `revocada`.
pub fn texto_cerca(vistos: &[Visto]) -> String {
    let mut s = String::from("# lunarpanel --faro: las máquinas Eclipse probadas en la red.\n");
    for v in vistos {
        let estado = if v.revocada { "revocada" } else { "ok" };
        s += &format!(
            "{}\t{}\t{}\t{}\t{}\t{estado}\n",
            v.huella.codigo(),
            v.nombre,
            v.ip,
            v.visto,
            v.serie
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
            Some(Visto {
                huella: Huella::de_codigo(c.next()?)?,
                nombre: nombre_limpio(c.next()?),
                ip: c.next()?.parse().ok()?,
                visto: c.next()?.parse().ok()?,
                serie: c.next().and_then(|x| x.parse().ok()).unwrap_or(0),
                revocada: c.next() == Some("revocada"),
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

pub(crate) fn escribe_atomico(path: &Path, texto: &str) -> io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension(format!("nuevo.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    // New, never through a link left at that name.
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    f.write_all(texto.as_bytes())?;
    f.sync_all()?;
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
        && conocidas
            .iter()
            .any(|(_, n)| n.eq_ignore_ascii_case(&v.nombre))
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
        // Each challenge on its own thread, [`MAX_ATENDIDOS`] at most: one
        // slow peer must not keep the others' challenges waiting until
        // they give up and drop this machine.
        let cupo = Arc::new(Mutex::new(Cupo::default()));
        let atendidos = Arc::new(AtomicUsize::new(0));
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            if atendidos.load(Ordering::Acquire) >= MAX_ATENDIDOS {
                continue;
            }
            let ahora_yo = yo.lock().map(|y| y.clone()).unwrap_or(None);
            atendidos.fetch_add(1, Ordering::AcqRel);
            let (cupo, atendidos) = (cupo.clone(), atendidos.clone());
            std::thread::spawn(move || {
                let _cuenta = Cuenta(atendidos);
                let _ = atiende(&mut s, &ahora_yo, &cupo, ahora());
            });
        }
    }
}

/// Takes one off its count when dropped, panic or not: a thread that died
/// halfway must not keep its place for ever.
struct Cuenta(Arc<AtomicUsize>);

impl Drop for Cuenta {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// How often the daemon renews the keys that are running out.
const RENUEVA: Duration = Duration::from_secs(3600);

/// This machine's keys as the daemon uses them: read again when one of
/// their files changes, and renewed every [`RENUEVA`] while the root is
/// there.
struct Mias {
    dir: PathBuf,
    marca: Vec<Option<SystemTime>>,
    firma: Option<([u8; 32], Aval, Identidad)>,
    propia: Option<Huella>,
    renovado: Option<Instant>,
}

impl Mias {
    fn new(dir: &Path) -> Self {
        Mias {
            dir: dir.to_path_buf(),
            marca: Vec::new(),
            firma: None,
            propia: None,
            renovado: None,
        }
    }

    fn al_dia(&mut self) {
        let raiz = self.dir.join(identidad::RAIZ);
        if self.renovado.is_none_or(|t| t.elapsed() >= RENUEVA) {
            self.renovado = Some(Instant::now());
            // Only keys there are: the root is the panel's to make.
            if raiz.exists() || self.dir.join(identidad::VIEJA).exists() {
                if let Err(e) = llaves::prepara(&self.dir, ahora()) {
                    eprintln!("faro: {}: {e}", self.dir.display());
                }
            }
        }
        let ficheros = [
            raiz.clone(),
            identidad::fichero_pub(&raiz),
            self.dir.join(Uso::Firma.fichero()),
            self.dir.join(Uso::Firma.fichero_aval()),
        ];
        let marca: Vec<_> = ficheros
            .iter()
            .map(|f| std::fs::metadata(f).and_then(|m| m.modified()).ok())
            .collect();
        if marca != self.marca {
            self.marca = marca;
            self.firma = llaves::para_firmar(&self.dir).unwrap_or_else(|e| {
                eprintln!("faro: {}: {e}", self.dir.display());
                None
            });
            self.propia = self.firma.as_ref().map(|f| f.2.huella());
        }
    }
}

/// The daemon: listens for ever, announces and answers where [`CONF`]
/// says, with the keys in `dir`. Never returns; a network that is not
/// there yet is waited for.
pub fn corre(dir: &Path) -> ! {
    let mut mias = Mias::new(dir);
    let fichero_series = dir.join(llaves::SERIES);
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
        let mut oyente = Oyente {
            series: llaves::lee_series(
                &std::fs::read_to_string(&fichero_series).unwrap_or_default(),
            ),
            ..Oyente::default()
        };
        let (tx, rx) = mpsc::channel::<(Huella, Ipv4Addr, Option<Probado>)>();
        let mut pendientes: HashSet<Ipv4Addr> = HashSet::new();
        // What was announced, and where: what a goodbye is owed for.
        let mut anunciado: Vec<(Anuncio, Red)> = Vec::new();
        let mut ultimo: Option<Instant> = None;
        let mut buf = [0u8; 9000];
        let mut escrito = String::new();
        loop {
            let redes = redes();
            une(&s, &redes, &mut unidas);
            mias.al_dia();
            let propia = mias.propia;
            let nombre = nombre_limpio(&identidad::nombre());
            let donde = anunciables(&conf(Path::new(CONF)), &redes);
            let quiero: Vec<(Anuncio, Red)> = match propia {
                Some(huella) => donde
                    .iter()
                    .map(|r| {
                        let a = Anuncio {
                            huella,
                            nombre: nombre.clone(),
                            puerto: PUERTO_RETO,
                        };
                        (a, *r)
                    })
                    .collect(),
                None => Vec::new(),
            };
            if let Ok(mut y) = yo.lock() {
                *y = match (&mias.firma, donde.is_empty()) {
                    (Some((semilla, aval, raiz)), false) => Some(Yo {
                        semilla: *semilla,
                        aval: aval.clone(),
                        raiz: raiz.clone(),
                        nombre: nombre.clone(),
                        redes: donde.clone(),
                    }),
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
                    let IpAddr::V4(from) = from.ip() else {
                        continue;
                    };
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
                    oyente.fijas = conocidas(Path::new(CONOCIDAS))
                        .into_iter()
                        .map(|(h, _)| h)
                        .collect();
                    for (a, ttl) in l.anuncios {
                        // Only the beacon's port: an announcement must not
                        // send this machine to knock on any port of the LAN.
                        if a.puerto != PUERTO_RETO
                            || !oyente.toca_retar(&a, from, ttl, t, propia)
                            || pendientes.contains(&from)
                            || retos.load(Ordering::Acquire) >= MAX_RETOS
                        {
                            continue;
                        }
                        pendientes.insert(from);
                        retos.fetch_add(1, Ordering::AcqRel);
                        let (tx, retos, ya) = (tx.clone(), retos.clone(), oyente.ya(&a.huella));
                        std::thread::spawn(move || {
                            let _cuenta = Cuenta(retos);
                            // The answer goes back even if checking it panics,
                            // or `from` would stay pending for ever.
                            let r =
                                std::panic::catch_unwind(|| reta(from, a.puerto, a.huella, &ya))
                                    .unwrap_or(None);
                            let _ = tx.send((a.huella, from, r));
                        });
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => {
                    eprintln!("faro: {e}");
                    break;
                }
            }
            for (h, ip, r) in rx.try_iter() {
                pendientes.remove(&ip);
                match r {
                    Some(p) => {
                        if oyente.probado(p, ip, ahora()) {
                            if let Err(e) = identidad::escribe_privado(
                                &fichero_series,
                                &llaves::texto_series(&oyente.series),
                            ) {
                                eprintln!("faro: {}: {e}", fichero_series.display());
                            }
                        }
                    }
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
