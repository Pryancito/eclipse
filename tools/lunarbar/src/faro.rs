//! The beacon: how Eclipse machines on the same network find each other.
//!
//! It speaks multicast DNS (RFC 6762, DNS-SD names of RFC 6763) on
//! 224.0.0.251:5353, under the service `_eclipse._udp.local`. A visible
//! machine announces itself every [`PERIODO`] and whenever it is asked:
//!
//! ```text
//! PTR  _eclipse._udp.local          → AFD77756._eclipse._udp.local
//! TXT  AFD77756._eclipse._udp.local   v=1 k=<key> n=<name> a=<IPv4> s=<signature>
//! ```
//!
//! The instance is the fingerprint without its dash; `k` is the public key
//! in base32, as in the machine's code; `s` is the Ed25519 signature of
//! [`Anuncio::mensaje`] (key, name and address) with the machine's own key.
//! A listener keeps an announcement only when the signature holds and the
//! address signed is the one it came from: nobody can announce a key that
//! is not theirs, nor replay someone else's from another address.
//!
//! What is heard goes to [`CERCA`], one line per machine, which the control
//! panel's "Identidad" page lists; a machine not heard for [`CADUCA`] drops
//! out. Whether this machine announces itself is `visible = si` in
//! [`CONF`] (off until the panel turns it on: a laptop on a café's network
//! does not shout its name by default). Listening needs no setting, and
//! asking who is there says nothing about who asks.
//!
//! The daemon is `lunarpanel --faro`, run by eclipse-init (`faro.service`).

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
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
/// Whether this machine announces itself.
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
}

impl Anuncio {
    /// What is signed: the key, the name and the address, one per line.
    pub fn mensaje(&self) -> Vec<u8> {
        format!(
            "eclipse-faro-1\n{}\n{}\n{}",
            base32(&self.id.publica),
            self.nombre,
            self.ip
        )
        .into_bytes()
    }

    /// The DNS-SD instance: the fingerprint without its dash.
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
/// 0 says the machine is leaving.
pub fn paquete_anuncio(a: &Anuncio, firma: &[u8; 64], ttl: u32) -> Vec<u8> {
    let inst = a.instancia();
    let nombre_inst = [inst.as_str(), SERVICIO[0], SERVICIO[1], SERVICIO[2]];
    let mut p = vec![0, 0, 0x84, 0, 0, 0, 0, 2, 0, 0, 0, 0];
    let mut ptr = Vec::new();
    nombre_dns(&mut ptr, &nombre_inst);
    registro(&mut p, &SERVICIO, T_PTR, C_IN, ttl, &ptr);
    let mut txt = Vec::new();
    for s in [
        "v=1".to_string(),
        format!("k={}", base32(&a.id.publica)),
        format!("n={}", a.nombre),
        format!("a={}", a.ip),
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
    /// The announcements in it whose signature holds.
    pub anuncios: Vec<Anuncio>,
}

/// The announcement in a TXT record's data, if it is one and it is signed
/// by the key it carries.
fn anuncio_de_txt(d: &[u8]) -> Option<Anuncio> {
    let (mut k, mut n, mut a, mut s, mut v) = (None, None, None, None, None);
    let mut i = 0;
    while i < d.len() {
        let len = d[i] as usize;
        let t = std::str::from_utf8(d.get(i + 1..i + 1 + len)?).ok()?;
        i += 1 + len;
        match t.split_once('=') {
            Some(("k", x)) => k = Some(x),
            Some(("n", x)) => n = Some(x),
            Some(("a", x)) => a = Some(x),
            Some(("s", x)) => s = Some(x),
            Some(("v", x)) => v = Some(x),
            _ => {}
        }
    }
    if v != Some("1") {
        return None;
    }
    let publica: [u8; 32] = de_base32(k?)?.try_into().ok()?;
    let firma: [u8; 64] = de_base32(s?)?.try_into().ok()?;
    let an = Anuncio {
        id: Identidad { publica },
        nombre: n?.to_string(),
        ip: a?.parse().ok()?,
    };
    (an.nombre == nombre_limpio(&an.nombre) && identidad::verifica(&an.id, &an.mensaje(), &firma))
        .then_some(an)
}

/// What packet `p` holds for the beacon; `None` when it is not DNS.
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
        let len = u16_en(p, pos + 8)? as usize;
        let datos = p.get(pos + 10..pos + 10 + len)?;
        pos += 10 + len;
        let del_servicio = n.len() == SERVICIO.len() + 1 && es_servicio(&n[1..]);
        if tipo == T_TXT && del_servicio {
            if let Some(a) = anuncio_de_txt(datos) {
                if n[0].eq_ignore_ascii_case(&a.instancia()) {
                    out.anuncios.push(a);
                }
            }
        }
    }
    Some(out)
}

// ── what is kept ─────────────────────────────────────────────────────────────

/// A machine heard, and when (seconds since the epoch).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Visto {
    pub anuncio: Anuncio,
    pub visto: u64,
}

/// [`CERCA`]'s text: `CÓDIGO<TAB>nombre<TAB>ip<TAB>cuándo`, one per line.
pub fn texto_cerca(vistos: &[Visto]) -> String {
    let mut s = String::from("# lunarpanel --faro: las máquinas Eclipse oídas en la red.\n");
    for v in vistos {
        s += &format!(
            "{}\t{}\t{}\t{}\n",
            v.anuncio.id.codigo(),
            v.anuncio.nombre,
            v.anuncio.ip,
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
            let visto = c.next()?.parse().ok()?;
            Some(Visto {
                anuncio: Anuncio { id, nombre, ip },
                visto,
            })
        })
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
    let tmp = path.with_extension("nuevo");
    std::fs::write(&tmp, texto)?;
    std::fs::rename(&tmp, path)
}

/// Whether [`CONF`] says `visible = si`.
pub fn visible(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('='))
        .any(|(k, v)| k.trim() == "visible" && matches!(v.trim(), "si" | "sí"))
}

pub fn pon_visible(path: &Path, si: bool) -> io::Result<()> {
    escribe_atomico(
        path,
        &format!(
            "# Eclipse OS: si esta máquina se anuncia en la red local (lunarpanel --faro).\n\
             visible = {}\n",
            if si { "si" } else { "no" }
        ),
    )
}

/// The keys in [`CONOCIDAS`]: one code per line, a name after it.
pub fn conocidas(path: &Path) -> Vec<Identidad> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| Identidad::de_codigo(l.split_whitespace().next()?))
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
            .and_then(Identidad::de_codigo)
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

// ── the daemon ───────────────────────────────────────────────────────────────

/// This machine's first IPv4 address that is not loopback.
fn mi_ip() -> Option<Ipv4Addr> {
    let mut ifs: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `ifs` with a list freed below.
    if unsafe { libc::getifaddrs(&mut ifs) } != 0 {
        return None;
    }
    let mut cur = ifs;
    let mut out = None;
    while !cur.is_null() {
        // SAFETY: `cur` is a node of the list getifaddrs returned.
        let ifa = unsafe { &*cur };
        if !ifa.ifa_addr.is_null()
            // SAFETY: a non-null ifa_addr points at a sockaddr.
            && unsafe { (*ifa.ifa_addr).sa_family } as i32 == libc::AF_INET
        {
            // SAFETY: an AF_INET sockaddr is a sockaddr_in.
            let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
            let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            if !ip.is_loopback() && !ip.is_unspecified() {
                out = Some(ip);
                break;
            }
        }
        cur = ifa.ifa_next;
    }
    // SAFETY: `ifs` came from getifaddrs.
    unsafe { libc::freeifaddrs(ifs) };
    out
}

/// A UDP socket on 0.0.0.0:5353 with SO_REUSEADDR (an Avahi on the same
/// machine keeps working), member of the mDNS group.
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
    s.join_multicast_v4(&GRUPO, &Ipv4Addr::UNSPECIFIED)?;
    s.set_multicast_ttl_v4(255)?;
    s.set_read_timeout(Some(Duration::from_secs(1)))?;
    Ok(s)
}

/// The daemon: listens for ever, announces while [`CONF`] says so.
/// Never returns; a network that is not there yet is waited for.
pub fn corre(fichero_id: &Path) -> ! {
    let destino = SocketAddrV4::new(GRUPO, PUERTO);
    loop {
        let s = match socket() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("faro: {e}; otra vez en 10 s");
                std::thread::sleep(Duration::from_secs(10));
                continue;
            }
        };
        let _ = s.send_to(&paquete_pregunta(), destino);
        let mut vistos: Vec<Visto> = Vec::new();
        let mut ultimo: Option<Instant> = None;
        let mut buf = [0u8; 9000];
        let mut escrito = String::new();
        loop {
            let vis = visible(Path::new(CONF));
            let mio = identidad::semilla(fichero_id).ok().flatten();
            let anuncia = |s: &UdpSocket| -> io::Result<()> {
                let (Some(sem), Some(ip)) = (mio, mi_ip()) else {
                    return Ok(());
                };
                let a = Anuncio {
                    id: Identidad::de_semilla(&sem),
                    nombre: nombre_limpio(&identidad::nombre()),
                    ip,
                };
                let f = identidad::firma(&sem, &a.mensaje());
                s.send_to(&paquete_anuncio(&a, &f, CADUCA as u32), destino)
                    .map(|_| ())
            };
            if vis && ultimo.is_none_or(|t| t.elapsed() >= PERIODO) {
                if let Err(e) = anuncia(&s) {
                    eprintln!("faro: {e}");
                    break;
                }
                ultimo = Some(Instant::now());
            }
            match s.recv_from(&mut buf) {
                Ok((n, from)) => {
                    let Some(l) = lee(&buf[..n]) else { continue };
                    if l.pregunta && vis && ultimo.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                        let _ = anuncia(&s);
                        ultimo = Some(Instant::now());
                    }
                    let propia = mio.map(|m| Identidad::de_semilla(&m));
                    for a in l.anuncios {
                        // The address signed must be the one it came from.
                        if std::net::IpAddr::V4(a.ip) != from.ip() || Some(a.id) == propia {
                            continue;
                        }
                        vistos.retain(|v| v.anuncio.id != a.id);
                        vistos.push(Visto {
                            anuncio: a,
                            visto: ahora(),
                        });
                    }
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                Err(e) => {
                    eprintln!("faro: {e}");
                    break;
                }
            }
            let t = ahora();
            vistos.retain(|v| v.visto + CADUCA >= t);
            vistos.sort_by(|a, b| a.anuncio.nombre.cmp(&b.anuncio.nombre));
            let texto = texto_cerca(&vistos);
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
mod tests {
    use super::*;

    fn firmado(sem: u8, nombre: &str, ip: [u8; 4]) -> (Anuncio, [u8; 64]) {
        let s = [sem; 32];
        let a = Anuncio {
            id: Identidad::de_semilla(&s),
            nombre: nombre.into(),
            ip: ip.into(),
        };
        let f = identidad::firma(&s, &a.mensaje());
        (a, f)
    }

    #[test]
    fn an_announcement_reads_back_only_when_its_signature_holds() {
        let (a, f) = firmado(3, "taller-rtx", [192, 168, 1, 23]);
        let p = paquete_anuncio(&a, &f, 120);
        assert!(p.len() < 512, "one small datagram: {}", p.len());
        let l = lee(&p).unwrap();
        assert!(!l.pregunta);
        assert_eq!(l.anuncios, vec![a.clone()]);

        // Another address, name or key under the same signature: dropped.
        for otro in [
            Anuncio { ip: [10, 0, 0, 9].into(), ..a.clone() },
            Anuncio { nombre: "otra".into(), ..a.clone() },
            Anuncio { id: Identidad::de_semilla(&[4; 32]), ..a.clone() },
        ] {
            assert!(lee(&paquete_anuncio(&otro, &f, 120)).unwrap().anuncios.is_empty());
        }
    }

    #[test]
    fn the_query_is_asked_and_heard() {
        let q = paquete_pregunta();
        assert_eq!(&q[..12], &[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&q[12..21], b"\x08_eclipse");
        let l = lee(&q).unwrap();
        assert!(l.pregunta && l.anuncios.is_empty());
        assert!(lee(&[0, 1, 2]).is_none());
    }

    #[test]
    fn compressed_names_from_other_responders_are_followed() {
        // A response the way Avahi writes it: the TXT owner points back at
        // the PTR's `_eclipse._udp.local`.
        let (a, f) = firmado(5, "portatil", [192, 168, 1, 41]);
        let plano = paquete_anuncio(&a, &f, 120);
        let mut p = plano[..12].to_vec();
        let inicio_servicio = p.len() as u16;
        let mut pos = 12;
        // Copy the PTR record as it is.
        lee_nombre(&plano, &mut pos).unwrap();
        let len = u16_en(&plano, pos + 8).unwrap() as usize;
        p.extend_from_slice(&plano[12..pos + 10 + len]);
        pos += 10 + len;
        // The TXT owner as `AFD77756` + pointer.
        let inst = a.instancia();
        p.push(inst.len() as u8);
        p.extend_from_slice(inst.as_bytes());
        p.extend_from_slice(&(0xc000 | inicio_servicio).to_be_bytes());
        lee_nombre(&plano, &mut pos).unwrap();
        p.extend_from_slice(&plano[pos..]);
        assert_eq!(lee(&p).unwrap().anuncios, vec![a]);
        // A pointer loop is refused, not followed for ever.
        let mut bucle = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        bucle.extend_from_slice(&[0xc0, 12]);
        assert!(lee(&bucle).is_none());
    }

    #[test]
    fn the_list_and_the_known_machines_round_trip() {
        let (a, _) = firmado(6, "eclipse-qemu", [10, 0, 2, 15]);
        let v = vec![Visto { anuncio: a.clone(), visto: 1000 }];
        assert_eq!(lee_cerca(&texto_cerca(&v)), v);

        let dir = std::env::temp_dir().join(format!("faro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cerca_f = dir.join("cerca");
        escribe_atomico(&cerca_f, &texto_cerca(&v)).unwrap();
        assert_eq!(cerca(&cerca_f, 1000 + CADUCA), v);
        assert!(cerca(&cerca_f, 1001 + CADUCA).is_empty(), "too old");

        let conf = dir.join("faro");
        assert!(!visible(&conf), "off until said");
        pon_visible(&conf, true).unwrap();
        assert!(visible(&conf));
        pon_visible(&conf, false).unwrap();
        assert!(!visible(&conf));

        let con = dir.join("conocidas");
        assert!(alterna_conocida(&con, &a).unwrap());
        assert_eq!(conocidas(&con), vec![a.id]);
        assert!(!alterna_conocida(&con, &a).unwrap());
        assert!(conocidas(&con).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_name_is_only_what_a_label_can_carry() {
        assert_eq!(nombre_limpio("mi máquina\t1"), "mimquina1");
        assert_eq!(nombre_limpio(""), "eclipse");
        assert_eq!(nombre_limpio(&"a".repeat(99)).len(), 63);
    }
}
