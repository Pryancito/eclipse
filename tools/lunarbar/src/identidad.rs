//! The machine's identity: an ML-DSA-87 key (FIPS 204, the signature
//! CNSA 2.0 asks for) made once, and everything the control panel shows of
//! it COMPUTED from its public half.
//!
//! An ML-DSA-87 public key is 2592 bytes and a signature 4627, too big for
//! a QR or an mDNS packet, so what a machine is known by is its
//! **fingerprint**: SHA-384 of the public key. The key itself travels only
//! when it is asked for ([`crate::faro`]), and is checked against it.
//!
//! - The **code** is `ECLIPSE2:` (the format's version) and, in base32
//!   (RFC 4648, no padding), the 48 bytes of the fingerprint followed by
//!   the first two bytes of SHA-384(fingerprint) as a check: 89 characters,
//!   all in the QR alphanumeric set, so the QR is version 4 (33x33) at
//!   correction level M. A typo fails the check instead of naming another
//!   machine.
//! - The **short fingerprint** is its first four bytes, in hex:
//!   `AFD7-7756`. It tells machines apart in a list and proves nothing.
//! - The **fingerprint to check aloud** is the first ten bytes (80 bits).
//! - The **signature** is 48 bars, one per byte; bar `i` is
//!   `4 + 4·round(h[i]/255·7)` px, so every height sits on the 4 px grid.
//!
//! This key is the **root** of the machine's keys ([`crate::llaves`]): it
//! is what the machine is known by, and it only signs the other two. It
//! lives in `~/.e-keys/` (mode 0700): `raiz.ml-dsa-87` holds only the
//! 32-byte seed FIPS 204 derives the whole key from (mode 0600), and
//! `raiz.ml-dsa-87.pub` the public key, written for other programs to read
//! and kept when the seed is put away. The seed can be copied out as a
//! 55-letter code ([`copia`]) and typed back after a reinstall
//! ([`importa`]) to keep the same identity. Beside the seed the file keeps
//! the network card it was made or imported on (`maquina`), so a disk
//! copied to another machine says so instead of quietly giving both the
//! same identity.

use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use ml_dsa::signature::{Keypair, Signer, Verifier};
use ml_dsa::{MlDsa87, Seed, Signature, SigningKey, VerifyingKey};
use sha2::{Digest, Sha384};

/// The keys' folder, in the home folder.
pub const CARPETA: &str = ".e-keys";
/// The algorithm, as the public key's line names it.
pub const ALGORITMO: &str = "ml-dsa-87";
/// The root key's file there.
pub const RAIZ: &str = "raiz.ml-dsa-87";
/// Where the key was before it was the root of three.
pub const VIEJA: &str = "ml-dsa-87";
/// Bytes of a public key and of a signature (FIPS 204, ML-DSA-87).
pub const PUBLICA: usize = 2592;
pub const FIRMA: usize = 4627;
/// What every code starts with.
pub const PREFIJO: &str = "ECLIPSE2:";
/// Bytes of check a code, and a copy of the seed, carry.
const CHECK: usize = 2;
/// How many bars the signature has: one per byte of SHA-384.
pub const BARRAS: usize = 48;

const B32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `~/.e-keys`: `$HOME`'s, or root's when there is none (the desktop and
/// the beacon run as root).
pub fn carpeta() -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "/root".into());
    Path::new(&home).join(CARPETA)
}

/// Where the root's seed lives: `~/.e-keys/raiz.ml-dsa-87`.
pub fn fichero() -> PathBuf {
    carpeta().join(RAIZ)
}

/// `path` with `sufijo` after its name: `raiz.ml-dsa-87` → `raiz.ml-dsa-87.pub`.
pub fn con_sufijo(path: &Path, sufijo: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(sufijo);
    PathBuf::from(s)
}

/// Where the public key beside the seed in `path` is.
pub fn fichero_pub(path: &Path) -> PathBuf {
    con_sufijo(path, ".pub")
}

/// SHA-384 of a public key: what a machine is known by.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Huella(pub [u8; 48]);

impl fmt::Debug for Huella {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Huella({})", self.larga())
    }
}

fn sha384(b: &[u8]) -> [u8; 48] {
    Sha384::digest(b).into()
}

impl Huella {
    pub fn de_publica(publica: &[u8]) -> Self {
        Huella(sha384(publica))
    }

    /// `ECLIPSE2:` + the fingerprint and its check, in base32.
    pub fn codigo(&self) -> String {
        let mut b = self.0.to_vec();
        b.extend_from_slice(&sha384(&self.0)[..CHECK]);
        format!("{PREFIJO}{}", base32(&b))
    }

    /// The fingerprint a code names, if it is one.
    pub fn de_codigo(s: &str) -> Option<Self> {
        let t = s.trim();
        let resto = t
            .get(..PREFIJO.len())
            .filter(|p| p.eq_ignore_ascii_case(PREFIJO))
            .map(|_| &t[PREFIJO.len()..])?;
        let b = de_base32(resto)?;
        let (h, check) = (b.get(..48)?, b.get(48..)?);
        let h: [u8; 48] = h.try_into().ok()?;
        (check == &sha384(&h)[..CHECK]).then_some(Huella(h))
    }

    /// The first four bytes: `AFD7-7756`. A name for a list, not a proof.
    pub fn corta(&self) -> String {
        hex_en_grupos(&self.0[..4])
    }

    /// The first ten bytes, 80 bits: what is compared aloud.
    pub fn larga(&self) -> String {
        hex_en_grupos(&self.0[..10])
    }

    /// The code as a QR: `size` rows of `size` modules, `true` is dark.
    pub fn qr(&self) -> Vec<Vec<bool>> {
        use qrcodegen::{QrCode, QrCodeEcc};
        let Ok(q) = QrCode::encode_text(&self.codigo(), QrCodeEcc::Medium) else {
            return Vec::new();
        };
        let n = q.size();
        (0..n)
            .map(|y| (0..n).map(|x| q.get_module(x, y)).collect())
            .collect()
    }
}

/// A public key.
#[derive(Clone, PartialEq, Eq)]
pub struct Identidad {
    pub publica: Box<[u8; PUBLICA]>,
}

impl fmt::Debug for Identidad {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Identidad({})", self.huella().larga())
    }
}

fn clave(semilla: &[u8; 32]) -> SigningKey<MlDsa87> {
    SigningKey::<MlDsa87>::from_seed(&Seed::from(*semilla))
}

impl Identidad {
    /// The identity a seed makes (FIPS 204, ML-DSA.KeyGen_internal).
    pub fn de_semilla(semilla: &[u8; 32]) -> Self {
        let pk = clave(semilla).verifying_key().encode();
        let mut publica = Box::new([0u8; PUBLICA]);
        publica.copy_from_slice(&pk);
        Identidad { publica }
    }

    /// A public key as it came over the network, if it is one's size.
    pub fn de_bytes(b: &[u8]) -> Option<Self> {
        let publica: Box<[u8; PUBLICA]> = b.to_vec().into_boxed_slice().try_into().ok()?;
        Some(Identidad { publica })
    }

    pub fn huella(&self) -> Huella {
        Huella::de_publica(&self.publica[..])
    }
}

/// `msg` signed with the key `semilla` makes: ML-DSA-87, deterministic,
/// empty context.
pub fn firma(semilla: &[u8; 32], msg: &[u8]) -> Vec<u8> {
    let s: Signature<MlDsa87> = clave(semilla).sign(msg);
    s.encode().to_vec()
}

/// Whether `sig` is `msg` signed by the key `id`.
pub fn verifica(id: &Identidad, msg: &[u8], sig: &[u8]) -> bool {
    let Ok(sig) = Signature::<MlDsa87>::try_from(sig) else {
        return false;
    };
    let Ok(enc) = (&id.publica[..]).try_into() else {
        return false;
    };
    VerifyingKey::<MlDsa87>::decode(enc)
        .verify(msg, &sig)
        .is_ok()
}

/// `bytes` in base32 without padding.
pub fn base32(bytes: &[u8]) -> String {
    let mut out = String::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for &b in bytes {
        acc = (acc << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(B32[((acc >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(B32[((acc << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// The bytes of a base32 text without padding, case, spaces and dashes
/// ignored; `None` when a character is not base32 or the leftover bits are
/// not zero.
pub fn de_base32(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.chars().filter(|c| !c.is_whitespace() && *c != '-') {
        let v = B32
            .iter()
            .position(|&b| b as char == c.to_ascii_uppercase())? as u32;
        acc = (acc << 5) | v;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    (acc == 0).then_some(out)
}

/// `bytes` in base64 with padding (RFC 4648 §4).
pub fn base64(bytes: &[u8]) -> String {
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            if k <= c.len() {
                out.push(B64[(n >> (18 - 6 * k) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The bytes of a base64 text with padding; `None` when it is not one.
pub fn de_base64(s: &str) -> Option<Vec<u8>> {
    let s = s.trim().as_bytes();
    if !s.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::new();
    for c in s.chunks(4) {
        let relleno = c.iter().rev().take_while(|&&b| b == b'=').count();
        if relleno > 2 || c[..4 - relleno].contains(&b'=') {
            return None;
        }
        let mut n = 0u32;
        for &b in c {
            let v = if b == b'=' {
                0
            } else {
                B64.iter().position(|&x| x == b)? as u32
            };
            n = n << 6 | v;
        }
        out.extend_from_slice(&n.to_be_bytes()[1..4 - relleno]);
    }
    Some(out)
}

/// `bytes` in upper hex, four digits to a group.
fn hex_en_grupos(bytes: &[u8]) -> String {
    bytes
        .chunks(2)
        .map(|c| c.iter().map(|b| format!("{b:02X}")).collect::<String>())
        .collect::<Vec<_>>()
        .join("-")
}

/// A bar's height for byte `b`: 4 to 32 px, on the 4 px grid.
pub fn alto_barra(b: u8) -> i32 {
    4 + 4 * (b as f32 / 255.0 * 7.0).round() as i32
}

/// The seed as a code to write down: base32 of the seed and two bytes of
/// SHA-384(seed) as a check, 55 letters. Whoever has it IS this machine.
pub fn copia(semilla: &[u8; 32]) -> String {
    let mut b = semilla.to_vec();
    b.extend_from_slice(&sha384(semilla)[..CHECK]);
    base32(&b)
}

/// The seed a copy names, spaces, dashes and case ignored; `None` when it
/// is not one or its check fails.
pub fn de_copia(s: &str) -> Option<[u8; 32]> {
    let b = de_base32(s)?;
    let (sem, check) = (b.get(..32)?, b.get(32..)?);
    let sem: [u8; 32] = sem.try_into().ok()?;
    (check == &sha384(&sem)[..CHECK] && sem.iter().any(|&x| x != 0)).then_some(sem)
}

/// The seed in `path`, `None` when there is none yet: what the beacon
/// signs with. Nothing else reads it.
pub fn semilla(path: &Path) -> io::Result<Option<[u8; 32]>> {
    semilla_de(path)
}

/// The seed of `N` bytes in the file `path` (a `semilla = BASE32` line),
/// `None` when there is no file.
pub fn semilla_de<const N: usize>(path: &Path) -> io::Result<Option<[u8; N]>> {
    match std::fs::read_to_string(path) {
        Ok(t) => t
            .lines()
            .filter_map(|l| l.split_once('='))
            .find(|(k, _)| k.trim() == "semilla")
            .and_then(|(_, v)| de_base32(v.trim()))
            .and_then(|b| b.try_into().ok())
            .map(Some)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: semilla no válida", path.display()),
                )
            }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The root's public key: from its seed, or from the `.pub` beside it when
/// the seed was put away. `None` when there is neither.
pub fn publica(path: &Path) -> io::Result<Option<Identidad>> {
    if let Some(s) = semilla(path)? {
        return Ok(Some(Identidad::de_semilla(&s)));
    }
    match std::fs::read_to_string(fichero_pub(path)) {
        Ok(t) => {
            let mut w = t.split_whitespace();
            let id = (w.next() == Some(ALGORITMO))
                .then(|| w.next())
                .flatten()
                .and_then(de_base64)
                .and_then(|b| Identidad::de_bytes(&b));
            id.map(Some).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "clave pública no válida")
            })
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The identity in `path`, `None` when there is no file yet.
pub fn carga(path: &Path) -> io::Result<Option<Identidad>> {
    Ok(semilla(path)?.map(|s| Identidad::de_semilla(&s)))
}

/// Makes a new identity from `/dev/urandom` and writes it to `path`.
/// Replaces the one there was.
pub fn crea(path: &Path) -> io::Result<Identidad> {
    let semilla = azar::<32>(b"raiz")?;
    escribe(path, &semilla, maquina().as_deref())?;
    Ok(Identidad::de_semilla(&semilla))
}

/// Writes the seed a copy names to `path`, tied to this machine's card:
/// the same identity after a reinstall.
pub fn importa(path: &Path, codigo: &str) -> io::Result<Identidad> {
    let semilla = de_copia(codigo)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "copia no válida"))?;
    escribe(path, &semilla, maquina().as_deref())?;
    Ok(Identidad::de_semilla(&semilla))
}

/// Writes `semilla` to `path` ([`escribe_privado`]), and the public key
/// beside it as `path.pub`.
fn escribe(path: &Path, semilla: &[u8; 32], maquina: Option<&str>) -> io::Result<()> {
    let mut texto = format!(
        "# Eclipse OS: la llave raíz ML-DSA-87 de esta máquina (FIPS 204). No\n\
         # la compartas: quien tenga esta semilla puede hacerse pasar por ella.\n\
         # El panel de control (Identidad) la crea, la copia, la importa y la\n\
         # aparta.\n\
         semilla = {}\n",
        base32(semilla)
    );
    if let Some(m) = maquina {
        texto += &format!("maquina = {m}\n");
    }
    escribe_privado(path, &texto)?;
    let id = Identidad::de_semilla(semilla);
    let publica = format!("{ALGORITMO} {} {}\n", base64(&id.publica[..]), nombre());
    escribe_privado(&fichero_pub(path), &publica)
}

/// Writes `texto` to `path`, mode 0600, in a folder of mode 0700, through
/// a file beside it renamed over: a machine never ends up with half a key.
pub fn escribe_privado(path: &Path, texto: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let tmp = con_sufijo(path, &format!(".nueva.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(texto.as_bytes())?;
    f.sync_all()?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, path)?;
    // The rename is only on disk once the folder is: a power cut after it
    // could otherwise bring back the file of before, or none.
    if let Some(dir) = path.parent() {
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

/// `N` random bytes for `uso` (`raiz`, `firma`, `cifrado`, `reto`...).
///
/// Never the kernel's bytes as they come: they are hashed, SHA-384 of a
/// label, the purpose, a counter and 64 bytes of `/dev/urandom`. On a
/// kernel whose generator is not cryptographic (a counter run through a
/// mixer, recoverable from one output) the raw bytes of a challenge sent
/// in clear would give away the state, and with it the seeds drawn before
/// and after; hashed they give away nothing. Hashing adds no entropy: the
/// keys are only as unpredictable as what the kernel has.
pub fn azar<const N: usize>(uso: &[u8]) -> io::Result<[u8; N]> {
    let mut crudo = [0u8; 64];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut crudo)?;
    if crudo.iter().all(|&b| b == 0) {
        return Err(io::Error::other("/dev/urandom dio ceros"));
    }
    let mut out = [0u8; N];
    for (i, trozo) in out.chunks_mut(48).enumerate() {
        let mut h = Sha384::new();
        h.update(b"eclipse-azar-1\0");
        h.update((uso.len() as u32).to_be_bytes());
        h.update(uso);
        h.update((i as u32).to_be_bytes());
        h.update(crudo);
        trozo.copy_from_slice(&h.finalize()[..trozo.len()]);
    }
    crudo.fill(0);
    Ok(out)
}

/// The identity in `path`, made the first time it is asked for.
pub fn carga_o_crea(path: &Path) -> io::Result<Identidad> {
    match carga(path)? {
        Some(id) => Ok(id),
        None => crea(path),
    }
}

/// The address of this machine's first network card, lowest name first,
/// loopback and all-zero ones left out: what a key is tied to.
pub fn maquina() -> Option<String> {
    maquina_en(Path::new("/sys/class/net"))
}

pub(crate) fn maquina_en(dir: &Path) -> Option<String> {
    let mut cards: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n != "lo"))
        .collect();
    cards.sort();
    cards.iter().find_map(|c| {
        let a = std::fs::read_to_string(c.join("address")).ok()?;
        let a = a.trim().to_ascii_lowercase();
        (a.len() == 17 && a != "00:00:00:00:00:00").then_some(a)
    })
}

/// Whether the key in `path` was made on another machine: its `maquina`
/// is not this machine's card. A file without one, or a machine whose card
/// cannot be read, is taken as its own.
pub fn de_otra_maquina(path: &Path) -> bool {
    let Ok(t) = std::fs::read_to_string(path) else {
        return false;
    };
    otra(&t, maquina().as_deref())
}

fn otra(texto: &str, aqui: Option<&str>) -> bool {
    let guardada = texto
        .lines()
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| k.trim() == "maquina")
        .map(|(_, v)| v.trim().to_string());
    matches!((guardada, aqui), (Some(g), Some(a)) if g != a)
}

/// The machine's name, as the kernel has it.
pub fn nombre() -> String {
    ["/proc/sys/kernel/hostname", "/etc/hostname"]
        .iter()
        .find_map(|p| {
            std::fs::read_to_string(p)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "eclipse".into())
}

#[cfg(test)]
#[path = "identidad_tests.rs"]
mod tests;
