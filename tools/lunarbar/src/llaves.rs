//! The machine's three keys, one for each job, all in `~/.e-keys/`:
//!
//! - The **root** ([`crate::identidad`], ML-DSA-87): what the machine is
//!   known by, its fingerprint and its QR. It only signs the other two, it
//!   never goes on the network, and it can be put away ([`aparta`]): the
//!   machine keeps working on the other two until they run out.
//! - The **signing key** ([`Uso::Firma`], ML-DSA-87): what answers the
//!   beacon's challenges ([`crate::faro`]).
//! - The **encryption key** ([`Uso::Cifrado`], ML-KEM-1024, FIPS 203):
//!   made and vouched for now, for a chat or file transfer to come.
//!
//! The root vouches for each of the other two with an **aval**: its
//! ML-DSA-87 signature over [`Aval::mensaje`], the key's job, its serial
//! number, when it starts and ends ([`VIDA`], 90 days) and its public key.
//! A key is renewed with the next serial; who has seen serial 4 of a
//! machine takes no serial 3 from it again, so renewing a key revokes the
//! one before, and the fingerprint and QR stay the same. A machine that
//! never saw serial 4 would still take serial 3 until it runs out: that is
//! why keys run out.
//!
//! ```text
//! ~/.e-keys/                      0700
//!   raiz.ml-dsa-87                0600  seed, 32 B (the key of before: same ID)
//!   raiz.ml-dsa-87.pub                  the root's public key, kept when put away
//!   firma.ml-dsa-87               0600  seed, 32 B
//!   firma.aval                          serial, dates, public key, the root's signature
//!   cifrado.ml-kem-1024           0600  seed, 64 B (d‖z)
//!   cifrado.aval
//!   series                              the highest serial seen of each machine
//! ```
//!
//! A clock before [`FIABLE`] is taken as not set: no key is turned down
//! for its dates then, only for its serial.

use std::collections::HashMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use ml_kem::{DecapsulationKey, KeyExport, MlKem1024};

use crate::identidad::{self, base32, base64, de_base64, Huella, Identidad};

/// How long a signing or encryption key lasts.
pub const VIDA: u64 = 90 * DIA;
/// How long before it runs out the page warns, and a root at hand renews it.
pub const AVISO: u64 = 14 * DIA;
/// How far two clocks may disagree.
pub const MARGEN: u64 = DIA;
/// 2026-01-01: a clock before it is not set.
pub const FIABLE: u64 = 1_767_225_600;
const DIA: u64 = 86_400;
/// Bytes of an ML-KEM-1024 public (encapsulation) key.
pub const KEM_PUBLICA: usize = 1568;
/// The highest serials seen, in the keys' folder.
pub const SERIES: &str = "series";

/// What a key is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Uso {
    Firma,
    Cifrado,
}

impl Uso {
    pub const TODOS: [Uso; 2] = [Uso::Firma, Uso::Cifrado];

    /// The word signed in an aval.
    pub fn nombre(self) -> &'static str {
        match self {
            Uso::Firma => "firma",
            Uso::Cifrado => "cifrado",
        }
    }

    /// Its seed's file.
    pub fn fichero(self) -> &'static str {
        match self {
            Uso::Firma => "firma.ml-dsa-87",
            Uso::Cifrado => "cifrado.ml-kem-1024",
        }
    }

    /// Its aval's file.
    pub fn fichero_aval(self) -> &'static str {
        match self {
            Uso::Firma => "firma.aval",
            Uso::Cifrado => "cifrado.aval",
        }
    }

    pub fn algoritmo(self) -> &'static str {
        match self {
            Uso::Firma => "ML-DSA-87",
            Uso::Cifrado => "ML-KEM-1024",
        }
    }

    fn byte(self) -> u8 {
        match self {
            Uso::Firma => 1,
            Uso::Cifrado => 2,
        }
    }

    fn de_byte(b: u8) -> Option<Uso> {
        Uso::TODOS.into_iter().find(|u| u.byte() == b)
    }

    fn de_nombre(s: &str) -> Option<Uso> {
        Uso::TODOS.into_iter().find(|u| u.nombre() == s)
    }

    /// Bytes of its public key.
    pub fn largo(self) -> usize {
        match self {
            Uso::Firma => identidad::PUBLICA,
            Uso::Cifrado => KEM_PUBLICA,
        }
    }
}

/// The public key a signing seed makes.
pub fn publica_firma(semilla: &[u8; 32]) -> Vec<u8> {
    Identidad::de_semilla(semilla).publica.to_vec()
}

/// The public key an encryption seed makes (FIPS 203, ML-KEM.KeyGen_internal
/// with `d‖z`).
pub fn publica_cifrado(semilla: &[u8; 64]) -> Vec<u8> {
    let dk = DecapsulationKey::<MlKem1024>::from_seed((*semilla).into());
    dk.encapsulation_key().to_bytes().to_vec()
}

/// The root's word for a key: its job, serial, dates and public key, and
/// the root's ML-DSA-87 signature over them.
#[derive(Clone, PartialEq, Eq)]
pub struct Aval {
    pub uso: Uso,
    pub serie: u32,
    pub desde: u64,
    pub hasta: u64,
    pub publica: Vec<u8>,
    pub firma: Vec<u8>,
}

impl std::fmt::Debug for Aval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Aval({} {} {}..{} {})",
            self.uso.nombre(),
            self.serie,
            self.desde,
            self.hasta,
            self.huella().corta()
        )
    }
}

impl Aval {
    /// What the root signs.
    pub fn mensaje(uso: Uso, serie: u32, desde: u64, hasta: u64, publica: &[u8]) -> Vec<u8> {
        let mut m = format!(
            "eclipse-aval-1\n{}\n{serie}\n{desde}\n{hasta}\n",
            uso.nombre()
        )
        .into_bytes();
        m.extend_from_slice(publica);
        m
    }

    /// The root `raiz` vouching for `publica` as serial `serie` from
    /// `desde` for [`VIDA`].
    pub fn firmado(raiz: &[u8; 32], uso: Uso, serie: u32, desde: u64, publica: Vec<u8>) -> Aval {
        let hasta = desde.saturating_add(VIDA);
        let firma = identidad::firma(raiz, &Aval::mensaje(uso, serie, desde, hasta, &publica));
        Aval {
            uso,
            serie,
            desde,
            hasta,
            publica,
            firma,
        }
    }

    /// Whether the root `raiz` signed it, for a key of its job's size.
    pub fn de_raiz(&self, raiz: &Identidad) -> bool {
        self.publica.len() == self.uso.largo()
            && self.desde <= self.hasta
            && self.hasta - self.desde <= VIDA
            && identidad::verifica(
                raiz,
                &Aval::mensaje(self.uso, self.serie, self.desde, self.hasta, &self.publica),
                &self.firma,
            )
    }

    /// Whether `ahora` is inside its dates, give or take [`MARGEN`]; always
    /// when the clock is not set.
    pub fn vigente(&self, ahora: u64) -> bool {
        ahora < FIABLE
            || (self.desde <= ahora.saturating_add(MARGEN)
                && ahora <= self.hasta.saturating_add(MARGEN))
    }

    /// Seconds left, 0 when it ran out; `None` when the clock is not set.
    pub fn queda(&self, ahora: u64) -> Option<u64> {
        (ahora >= FIABLE).then(|| self.hasta.saturating_sub(ahora))
    }

    /// SHA-384 of its public key: what the page shows it by.
    pub fn huella(&self) -> Huella {
        Huella::de_publica(&self.publica)
    }

    /// On the wire: job (1 byte), serial (4), dates (8 and 8), the public
    /// key and the signature, each after two bytes of length.
    pub fn bytes(&self) -> Vec<u8> {
        let mut b = vec![self.uso.byte()];
        b.extend_from_slice(&self.serie.to_be_bytes());
        b.extend_from_slice(&self.desde.to_be_bytes());
        b.extend_from_slice(&self.hasta.to_be_bytes());
        for parte in [&self.publica, &self.firma] {
            b.extend_from_slice(&(parte.len() as u16).to_be_bytes());
            b.extend_from_slice(parte);
        }
        b
    }

    /// Reads one off `r`, bounded by the sizes its job allows.
    pub fn lee(r: &mut impl Read) -> Option<Aval> {
        let mut cab = [0u8; 21];
        r.read_exact(&mut cab).ok()?;
        let uso = Uso::de_byte(cab[0])?;
        let serie = u32::from_be_bytes(cab[1..5].try_into().ok()?);
        let desde = u64::from_be_bytes(cab[5..13].try_into().ok()?);
        let hasta = u64::from_be_bytes(cab[13..21].try_into().ok()?);
        let mut parte = |largo: usize| -> Option<Vec<u8>> {
            let mut l = [0u8; 2];
            r.read_exact(&mut l).ok()?;
            if u16::from_be_bytes(l) as usize != largo {
                return None;
            }
            let mut v = vec![0u8; largo];
            r.read_exact(&mut v).ok()?;
            Some(v)
        };
        let publica = parte(uso.largo())?;
        let firma = parte(identidad::FIRMA)?;
        Some(Aval {
            uso,
            serie,
            desde,
            hasta,
            publica,
            firma,
        })
    }

    /// Its file's text.
    pub fn texto(&self) -> String {
        format!(
            "# Eclipse OS: la llave raíz avala esta llave (eclipse-aval-1).\n\
             uso = {}\nserie = {}\ndesde = {}\nhasta = {}\npublica = {}\naval = {}\n",
            self.uso.nombre(),
            self.serie,
            self.desde,
            self.hasta,
            base64(&self.publica),
            base64(&self.firma)
        )
    }

    pub fn de_texto(t: &str) -> Option<Aval> {
        let campos: HashMap<&str, &str> = t
            .lines()
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.trim(), v.trim()))
            .collect();
        let uso = Uso::de_nombre(campos.get("uso")?)?;
        let a = Aval {
            uso,
            serie: campos.get("serie")?.parse().ok()?,
            desde: campos.get("desde")?.parse().ok()?,
            hasta: campos.get("hasta")?.parse().ok()?,
            publica: de_base64(campos.get("publica")?)?,
            firma: de_base64(campos.get("aval")?)?,
        };
        (a.publica.len() == uso.largo() && a.firma.len() == identidad::FIRMA).then_some(a)
    }
}

/// What the folder holds: the root's public key and whether its seed is
/// here, and the avals of the keys whose seeds match them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Llavero {
    pub raiz: Identidad,
    pub raiz_aqui: bool,
    pub firma: Option<Aval>,
    pub cifrado: Option<Aval>,
}

impl Llavero {
    pub fn aval(&self, uso: Uso) -> Option<&Aval> {
        match uso {
            Uso::Firma => self.firma.as_ref(),
            Uso::Cifrado => self.cifrado.as_ref(),
        }
    }
}

fn raiz(dir: &Path) -> PathBuf {
    dir.join(identidad::RAIZ)
}

/// The public key the seed of `uso` in `dir` makes, `None` without one.
fn publica_de(dir: &Path, uso: Uso) -> io::Result<Option<Vec<u8>>> {
    let f = dir.join(uso.fichero());
    Ok(match uso {
        Uso::Firma => identidad::semilla_de::<32>(&f)?.map(|s| publica_firma(&s)),
        Uso::Cifrado => identidad::semilla_de::<64>(&f)?.map(|s| publica_cifrado(&s)),
    })
}

/// The aval in `dir` for `uso`, whoever signed it, `None` without one.
fn aval_en(dir: &Path, uso: Uso) -> Option<Aval> {
    let t = std::fs::read_to_string(dir.join(uso.fichero_aval())).ok()?;
    Aval::de_texto(&t).filter(|a| a.uso == uso)
}

/// The key of before, `ml-dsa-87`, becomes the root: same fingerprint,
/// same QR.
pub fn migra(dir: &Path) -> io::Result<()> {
    let (vieja, nueva) = (dir.join(identidad::VIEJA), raiz(dir));
    if vieja.exists() && !nueva.exists() && !identidad::fichero_pub(&nueva).exists() {
        std::fs::rename(&vieja, &nueva)?;
        let pub_vieja = identidad::fichero_pub(&vieja);
        if pub_vieja.exists() {
            std::fs::rename(pub_vieja, identidad::fichero_pub(&nueva))?;
        }
    }
    Ok(())
}

/// What `dir` holds, without changing it; `None` when there is no root.
/// A key whose seed is missing, or whose aval the root did not sign or
/// names another key, is left out.
pub fn carga(dir: &Path) -> io::Result<Option<Llavero>> {
    let f = raiz(dir);
    let Some(id) = identidad::publica(&f)? else {
        return Ok(None);
    };
    let raiz_aqui = identidad::semilla(&f)?.is_some();
    let avalada = |uso: Uso| -> io::Result<Option<Aval>> {
        let Some(a) = aval_en(dir, uso).filter(|a| a.de_raiz(&id)) else {
            return Ok(None);
        };
        Ok(publica_de(dir, uso)?.filter(|p| *p == a.publica).map(|_| a))
    };
    let firma = avalada(Uso::Firma)?;
    let cifrado = avalada(Uso::Cifrado)?;
    Ok(Some(Llavero {
        raiz: id,
        raiz_aqui,
        firma,
        cifrado,
    }))
}

/// The folder ready to use: the key of before moved over, a root made the
/// first time, and, while the root is here, a signing and an encryption
/// key made when there is none and renewed when less than [`AVISO`] is
/// left.
pub fn prepara(dir: &Path, ahora: u64) -> io::Result<Llavero> {
    let _cerrojo = cerrojo(dir)?;
    migra(dir)?;
    let f = raiz(dir);
    // A root being put away when the machine stopped: finish the job.
    let fuera = identidad::con_sufijo(&f, ".apartada");
    if fuera.exists() {
        borra(&fuera)?;
    }
    if identidad::publica(&f)?.is_none() {
        identidad::crea(&f)?;
    }
    let ll = carga(dir)?.ok_or_else(|| io::Error::other("sin llave raíz"))?;
    let p = identidad::fichero_pub(&f);
    if ll.raiz_aqui && !p.exists() {
        escribe_pub(&f, &ll.raiz)?;
    }
    if ll.raiz_aqui {
        for uso in Uso::TODOS {
            // Also one dated in the future: made while the clock ran ahead,
            // which machines with the right time turn down, and which
            // `queda` alone would keep for years.
            let gastada = ll.aval(uso).is_none_or(|a| {
                a.queda(ahora).is_some_and(|q| q < AVISO)
                    || (ahora >= FIABLE && a.desde > ahora.saturating_add(MARGEN))
            });
            if gastada {
                renueva_sin_cerrojo(dir, uso, ahora)?;
            }
        }
    }
    carga(dir)?.ok_or_else(|| io::Error::other("sin llave raíz"))
}

/// The root's public key beside its seed file `f`, as one line.
fn escribe_pub(f: &Path, raiz: &Identidad) -> io::Result<()> {
    let linea = format!(
        "{} {} {}\n",
        identidad::ALGORITMO,
        base64(&raiz.publica[..]),
        identidad::nombre()
    );
    identidad::escribe_privado(&identidad::fichero_pub(f), &linea)
}

/// Holds `dir/.cerrojo` locked while it lives: the panel and the beacon
/// both renew keys, and two renewals at once could leave a seed beside
/// the other's aval, or two keys with one serial.
pub fn cerrojo(dir: &Path) -> io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::create_dir_all(dir)?;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(".cerrojo"))?;
    // SAFETY: flock on a descriptor this function owns.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
        let e = io::Error::last_os_error();
        // A kernel without flock: no worse than before the lock.
        if e.raw_os_error() != Some(libc::ENOSYS) {
            return Err(e);
        }
    }
    Ok(f)
}

/// The serial a new key for `uso` takes: after the one there was, and
/// never below the hours since [`FIABLE`]. The floor is what keeps the
/// serial going up when the aval is lost: a reinstall and an import of
/// the root would otherwise start again at 1, and every machine that saw
/// a higher one would list this one as revoked.
pub fn serie_nueva(previa: u32, ahora: u64) -> u32 {
    let piso = if ahora >= FIABLE {
        ((ahora - FIABLE) / 3600).min(u32::MAX as u64) as u32
    } else {
        0
    };
    previa.saturating_add(1).max(piso)
}

/// Makes a new key for `uso` with the serial after the one there was, and
/// has the root vouch for it from `ahora`. Needs the root here.
pub fn renueva(dir: &Path, uso: Uso, ahora: u64) -> io::Result<Aval> {
    let _cerrojo = cerrojo(dir)?;
    renueva_sin_cerrojo(dir, uso, ahora)
}

fn renueva_sin_cerrojo(dir: &Path, uso: Uso, ahora: u64) -> io::Result<Aval> {
    let r = identidad::semilla(&raiz(dir))?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "la llave raíz está apartada"))?;
    // An aval there that does not read is not a reason to start the
    // serial again: that is for whoever looks at it to decide.
    let fichero_aval = dir.join(uso.fichero_aval());
    let previa = match std::fs::read_to_string(&fichero_aval) {
        Ok(t) => {
            Aval::de_texto(&t)
                .filter(|a| a.uso == uso)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("{}: aval ilegible", fichero_aval.display()),
                    )
                })?
                .serie
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e),
    };
    let serie = serie_nueva(previa, ahora);
    let (semilla, publica) = match uso {
        Uso::Firma => {
            let s = identidad::azar::<32>(b"firma")?;
            (s.to_vec(), publica_firma(&s))
        }
        Uso::Cifrado => {
            let s = identidad::azar::<64>(b"cifrado")?;
            (s.to_vec(), publica_cifrado(&s))
        }
    };
    let aval = Aval::firmado(&r, uso, serie, ahora, publica);
    identidad::escribe_privado(
        &dir.join(uso.fichero()),
        &format!(
            "# Eclipse OS: la llave de {} ({}) de esta máquina. No la compartas.\n\
             semilla = {}\n",
            uso.nombre(),
            uso.algoritmo(),
            base32(&semilla)
        ),
    )?;
    identidad::escribe_privado(&dir.join(uso.fichero_aval()), &aval.texto())?;
    Ok(aval)
}

/// Puts the root away: its seed is overwritten and removed, its public key
/// and the avals stay, so the machine keeps its identity and its keys
/// until they run out. Only when both keys are there to keep it working.
pub fn aparta(dir: &Path) -> io::Result<()> {
    let _cerrojo = cerrojo(dir)?;
    let ll =
        carga(dir)?.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "sin llave raíz"))?;
    if !ll.raiz_aqui {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "la llave raíz ya está apartada",
        ));
    }
    if ll.firma.is_none() || ll.cifrado.is_none() {
        return Err(io::Error::other("faltan llaves avaladas"));
    }
    let f = raiz(dir);
    // The .pub is what the identity is read from once the seed is gone:
    // written again from the seed, whatever it held.
    escribe_pub(&f, &ll.raiz)?;
    // Renamed away first, in one step: whatever happens after, the root
    // reads as put away, never as a broken seed that stops the panel and
    // the beacon. Then overwritten where it lies (not truncated, which
    // would only free the old blocks), flushed and removed. On a disk
    // that copies on write the old blocks may still hold it: best effort.
    let fuera = identidad::con_sufijo(&f, ".apartada");
    std::fs::rename(&f, &fuera)?;
    borra(&fuera)
}

/// Overwrites `f` with zeros in place, flushes it and removes it.
fn borra(f: &Path) -> io::Result<()> {
    use std::io::Write;
    let largo = std::fs::metadata(f)?.len() as usize;
    {
        let mut h = std::fs::OpenOptions::new().write(true).open(f)?;
        h.write_all(&vec![0u8; largo])?;
        h.sync_all()?;
    }
    std::fs::remove_file(f)?;
    if let Some(d) = f.parent() {
        if let Ok(d) = std::fs::File::open(d) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

/// The signing key's seed and aval, for the beacon: `None` when there is no
/// signing key the root vouches for.
pub fn para_firmar(dir: &Path) -> io::Result<Option<([u8; 32], Aval, Identidad)>> {
    let Some(ll) = carga(dir)? else {
        return Ok(None);
    };
    let Some(aval) = ll.firma else {
        return Ok(None);
    };
    let Some(s) = identidad::semilla_de::<32>(&dir.join(Uso::Firma.fichero()))? else {
        return Ok(None);
    };
    Ok(Some((s, aval, ll.raiz)))
}

/// The highest serial seen of each machine, from [`SERIES`]'s text: a code
/// and a number per line.
pub fn lee_series(texto: &str) -> HashMap<Huella, u32> {
    texto
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            Some((Huella::de_codigo(w.next()?)?, w.next()?.parse().ok()?))
        })
        .collect()
}

pub fn texto_series(series: &HashMap<Huella, u32>) -> String {
    let mut v: Vec<String> = series
        .iter()
        .map(|(h, s)| format!("{} {s}\n", h.codigo()))
        .collect();
    v.sort();
    let mut t = String::from("# lunarpanel --faro: la serie más alta vista de cada máquina.\n");
    t.extend(v);
    t
}

#[cfg(test)]
#[path = "llaves_tests.rs"]
mod tests;
