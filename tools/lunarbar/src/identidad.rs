//! The machine's identity: an Ed25519 key made once, and everything the
//! control panel shows of it COMPUTED from its public half.
//!
//! - The **code** is `ECLIPSE1:` (the format's version) and, in base32
//!   (RFC 4648, no padding), the public key followed by the first two bytes
//!   of SHA-256(key) as a check: 64 characters, all in the QR alphanumeric
//!   set, so the QR is version 4 (33x33) at correction level M. A typo in a
//!   code typed by hand fails the check instead of naming another machine.
//! - The **short fingerprint** is the first four bytes of SHA-256(key), in
//!   hex: `AFD7-7756`. It tells machines apart in a list; 32 bits can be
//!   matched by brute force in hours, so it proves nothing.
//! - The **fingerprint** to check aloud is the first ten bytes (80 bits):
//!   `AFD7-7756-1C2B-9E40-55A1`.
//! - The **signature** is 32 bars, one per byte of SHA-256(key); bar `i` is
//!   `4 + 4·round(h[i]/255·7)` px, so every height sits on the 4 px grid. The
//!   first four are the fingerprint's bytes.
//!
//! The secret half never leaves [`FICHERO`] (mode 0600): only its seed is
//! stored, and the public key is derived from it every time it is read.
//! Beside it the file keeps the network card the key was made on
//! (`maquina`), so a disk copied to another machine says so instead of
//! quietly giving both the same identity.

use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use sha2::{Digest, Sha256};

/// Where the seed lives.
pub const FICHERO: &str = "/etc/eclipse/identidad";
/// What every code starts with.
pub const PREFIJO: &str = "ECLIPSE1:";
/// Bytes of SHA-256(key) a code carries as its check.
const CHECK: usize = 2;
/// How many bars the signature has: one per byte of SHA-256.
pub const BARRAS: usize = 32;

const B32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// This machine's key, public half.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identidad {
    pub publica: [u8; 32],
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

/// The bytes of a base32 text without padding, case and spaces ignored;
/// `None` when a character is not base32 or the leftover bits are not zero.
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

impl Identidad {
    /// The identity a seed makes.
    pub fn de_semilla(semilla: &[u8; 32]) -> Self {
        let kp = ed25519_compact::KeyPair::from_seed(ed25519_compact::Seed::new(*semilla));
        Identidad { publica: *kp.pk }
    }

    /// `ECLIPSE1:` + the public key and its check, in base32.
    pub fn codigo(&self) -> String {
        let mut b = self.publica.to_vec();
        b.extend_from_slice(&self.resumen()[..CHECK]);
        format!("{PREFIJO}{}", base32(&b))
    }

    /// The identity a code names, if it is one: what another machine's code
    /// is read back as.
    pub fn de_codigo(s: &str) -> Option<Self> {
        let t = s.trim();
        let resto = t
            .get(..PREFIJO.len())
            .filter(|p| p.eq_ignore_ascii_case(PREFIJO))
            .map(|_| &t[PREFIJO.len()..])?;
        let b = de_base32(resto)?;
        let (k, check) = (b.get(..32)?, b.get(32..)?);
        let id = Identidad {
            publica: k.try_into().ok()?,
        };
        (check == &id.resumen()[..CHECK]).then_some(id)
    }

    /// SHA-256 of the public key: the signature's bars.
    pub fn resumen(&self) -> [u8; 32] {
        Sha256::digest(self.publica).into()
    }

    /// The first four bytes of [`Identidad::resumen`]: `AFD7-7756`. A
    /// name for a list, not a proof.
    pub fn huella(&self) -> String {
        hex_en_grupos(&self.resumen()[..4])
    }

    /// The first ten bytes, 80 bits: what is compared aloud.
    pub fn huella_larga(&self) -> String {
        hex_en_grupos(&self.resumen()[..10])
    }

    /// The public key in base32, in groups of four characters.
    pub fn grupos(&self) -> Vec<String> {
        base32(&self.publica)
            .as_bytes()
            .chunks(4)
            .map(|c| String::from_utf8_lossy(c).into_owned())
            .collect()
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

/// `bytes` in upper hex, four digits to a group.
fn hex_en_grupos(bytes: &[u8]) -> String {
    bytes
        .chunks(2)
        .map(|c| c.iter().map(|b| format!("{b:02X}")).collect::<String>())
        .collect::<Vec<_>>()
        .join("-")
}

/// The seed in `path`, `None` when there is none yet: what the beacon
/// signs its announcements with. Nothing else reads it.
pub fn semilla(path: &Path) -> io::Result<Option<[u8; 32]>> {
    match std::fs::read_to_string(path) {
        Ok(t) => semilla_de(&t)
            .map(Some)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "semilla no válida")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// `msg` signed with the key `semilla` makes (Ed25519, deterministic).
pub fn firma(semilla: &[u8; 32], msg: &[u8]) -> [u8; 64] {
    let kp = ed25519_compact::KeyPair::from_seed(ed25519_compact::Seed::new(*semilla));
    *kp.sk.sign(msg, None)
}

/// Whether `sig` is `msg` signed by the key whose public half is `id`.
pub fn verifica(id: &Identidad, msg: &[u8], sig: &[u8; 64]) -> bool {
    ed25519_compact::PublicKey::new(id.publica)
        .verify(msg, &ed25519_compact::Signature::new(*sig))
        .is_ok()
}

/// Height in px of the signature bar for byte `b`: 4 to 32, on the 4 px grid.
pub fn alto_barra(b: u8) -> i32 {
    4 + 4 * (b as f64 / 255.0 * 7.0).round() as i32
}

/// The seed in a file's text: the `semilla = …` line.
fn semilla_de(texto: &str) -> Option<[u8; 32]> {
    texto
        .lines()
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| k.trim() == "semilla")
        .and_then(|(_, v)| de_base32(v.trim()))
        .and_then(|b| b.try_into().ok())
}

/// The identity in `path`, `None` when there is no file yet.
pub fn carga(path: &Path) -> io::Result<Option<Identidad>> {
    Ok(semilla(path)?.map(|s| Identidad::de_semilla(&s)))
}

/// Makes a new identity from `/dev/urandom` and writes it to `path`
/// (mode 0600, through a file beside it renamed over, so a machine never
/// ends up with half a key). Replaces the one there was.
pub fn crea(path: &Path) -> io::Result<Identidad> {
    let mut semilla = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut semilla)?;
    if semilla.iter().all(|&b| b == 0) {
        return Err(io::Error::other("/dev/urandom dio ceros"));
    }
    escribe(path, &semilla, maquina().as_deref())?;
    Ok(Identidad::de_semilla(&semilla))
}

fn escribe(path: &Path, semilla: &[u8; 32], maquina: Option<&str>) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("nueva.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    write!(
        f,
        "# Eclipse OS: la clave de esta máquina. No la compartas: quien tenga\n\
         # esta semilla puede hacerse pasar por ella. El panel de control\n\
         # (Identidad) la crea y la regenera.\n\
         semilla = {}\n",
        base32(semilla)
    )?;
    if let Some(m) = maquina {
        writeln!(f, "maquina = {m}")?;
    }
    f.sync_all()?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, path)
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

fn maquina_en(dir: &Path) -> Option<String> {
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
mod tests {
    use super::*;

    #[test]
    fn base32_is_rfc4648_without_padding_and_reads_back() {
        // RFC 4648 §10.
        for (t, e) in [
            ("", ""),
            ("f", "MY"),
            ("fo", "MZXQ"),
            ("foo", "MZXW6"),
            ("foob", "MZXW6YQ"),
            ("fooba", "MZXW6YTB"),
            ("foobar", "MZXW6YTBOI"),
        ] {
            assert_eq!(base32(t.as_bytes()), e);
            assert_eq!(de_base32(e).unwrap(), t.as_bytes());
            assert_eq!(de_base32(&e.to_lowercase()).unwrap(), t.as_bytes());
        }
        assert!(de_base32("MZ1").is_none(), "1 is not base32");
        assert!(de_base32("MZ").is_none(), "leftover bits must be zero");
    }

    #[test]
    fn the_public_key_is_ed25519_of_the_seed() {
        // RFC 8032 §7.1, test 1.
        let semilla: [u8; 32] = [
            0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec,
            0x2c, 0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03,
            0x1c, 0xae, 0x7f, 0x60,
        ];
        let id = Identidad::de_semilla(&semilla);
        assert_eq!(
            id.publica[..4],
            [0xd7, 0x5a, 0x98, 0x01],
            "{:02x?}",
            id.publica
        );
        assert_eq!(id.publica[28..], [0xf7, 0x07, 0x51, 0x1a]);
    }

    #[test]
    fn a_signature_verifies_only_for_its_key_and_message() {
        let (a, b) = ([1u8; 32], [2u8; 32]);
        let sig = firma(&a, b"hola");
        assert!(verifica(&Identidad::de_semilla(&a), b"hola", &sig));
        assert!(!verifica(&Identidad::de_semilla(&a), b"hola!", &sig));
        assert!(!verifica(&Identidad::de_semilla(&b), b"hola", &sig));
    }

    #[test]
    fn the_code_is_versioned_checked_and_a_version_4_qr() {
        let id = Identidad::de_semilla(&[7; 32]);
        let c = id.codigo();
        assert_eq!(c.len(), 64);
        assert!(c.starts_with(PREFIJO));
        assert!(c[PREFIJO.len()..]
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b"234567".contains(&b)));
        assert_eq!(Identidad::de_codigo(&c), Some(id));
        assert_eq!(Identidad::de_codigo(&c.to_lowercase()), Some(id));
        assert_eq!(Identidad::de_codigo("ECLIPSE1:AAAA"), None);
        assert_eq!(Identidad::de_codigo(&c[1..]), None);
        // The old unversioned code is not a code any more.
        let viejo = format!("ECLIPSE:{}", base32(&id.publica));
        assert_eq!(Identidad::de_codigo(&viejo), None);
        // Every single-character typo is caught (2^-16 slips through by
        // chance; none of these do).
        let cuerpo = PREFIJO.len();
        for i in cuerpo..c.len() - 1 {
            for sust in ['A', 'Q', '7'] {
                let mut m: Vec<char> = c.chars().collect();
                if m[i] == sust {
                    continue;
                }
                m[i] = sust;
                let m: String = m.into_iter().collect();
                assert_eq!(Identidad::de_codigo(&m), None, "{m}");
            }
        }
        let q = id.qr();
        assert_eq!(q.len(), 33);
        assert!(q.iter().all(|r| r.len() == 33));
        // The three finder patterns' dark corners.
        assert!(q[0][0] && q[0][32] && q[32][0] && !q[7][7]);
        assert_eq!(id.grupos().len(), 13);
        assert!(c[cuerpo..].starts_with(&id.grupos().concat()[..51]));
    }

    #[test]
    fn the_fingerprint_is_the_first_bytes_of_sha256() {
        // SHA-256 of 32 zero bytes starts 66687AAD.
        let id = Identidad { publica: [0; 32] };
        assert_eq!(id.huella(), "6668-7AAD");
        assert_eq!(id.huella_larga().len(), 24);
        assert!(id.huella_larga().starts_with("6668-7AAD-"));
        assert_eq!(id.resumen()[..4], [0x66, 0x68, 0x7a, 0xad]);
    }

    #[test]
    fn every_bar_is_on_the_grid_from_4_to_32() {
        assert_eq!(alto_barra(0), 4);
        assert_eq!(alto_barra(255), 32);
        for b in 0..=255u8 {
            let h = alto_barra(b);
            assert!(h % 4 == 0 && (4..=32).contains(&h));
        }
    }

    #[test]
    fn the_seed_is_written_private_and_read_back() {
        let dir = std::env::temp_dir().join(format!("identidad-{}", std::process::id()));
        let path = dir.join("identidad");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(carga(&path).unwrap(), None);
        let a = carga_o_crea(&path).unwrap();
        assert_eq!(carga_o_crea(&path).unwrap(), a, "made once, then read");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!path
            .with_extension(format!("nueva.{}", std::process::id()))
            .exists());
        let b = crea(&path).unwrap();
        assert_ne!(a, b, "regenerating makes another key");
        assert_eq!(carga(&path).unwrap(), Some(b));
        assert!(!de_otra_maquina(&path), "made here");
        std::fs::write(&path, "semilla = NO-VALE\n").unwrap();
        assert!(carga(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_key_made_on_another_card_says_so() {
        let t = "semilla = X\nmaquina = 52:54:00:12:34:56\n";
        assert!(!otra(t, Some("52:54:00:12:34:56")));
        assert!(otra(t, Some("52:54:00:aa:bb:cc")));
        assert!(!otra(t, None), "a card that cannot be read proves nothing");
        assert!(!otra("semilla = X\n", Some("52:54:00:aa:bb:cc")), "older files");

        let dir = std::env::temp_dir().join(format!("maquina-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (n, a) in [("lo", "00:00:00:00:00:00"), ("eth1", "02:00:00:00:00:02"), ("eth0", "02:00:00:00:00:01")] {
            std::fs::create_dir_all(dir.join(n)).unwrap();
            std::fs::write(dir.join(n).join("address"), format!("{a}\n")).unwrap();
        }
        assert_eq!(maquina_en(&dir).as_deref(), Some("02:00:00:00:00:01"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
