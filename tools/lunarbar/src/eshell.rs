//! eshell: the channel between Eclipse machines, CNSA 2.0 end to end.
//!
//! The protocol, the threat model and why each piece is there are in
//! docs/eshell.md; this is the protocol itself, over any `Read + Write`, so
//! the tests run it over a pipe and against another implementation
//! (tests/eshell_par.py, OpenSSL through Python's `cryptography`).
//!
//! Three handshake messages, Noise KK with an ephemeral, KEMs for DH:
//!
//! 1. A → B: version, both fingerprints, A's nonce, an ephemeral ML-KEM-1024
//!    key, A's credential (root, signing aval, encryption aval).
//! 2. B → A: B's nonce and credential, the ephemeral encapsulated (sE),
//!    A's encryption key encapsulated (sA), B's ML-DSA-87 signature over
//!    the transcript.
//! 3. A → B: B's encryption key encapsulated (sB), A's signature.
//!
//! Keys: HKDF-SHA-384 over sE‖sA‖sB salted with the transcript; records
//! AES-256-GCM with a counter nonce, rekeyed every 1 GiB, 2^20 records or
//! an hour. Nothing here is new cryptography: the primitives are
//! RustCrypto's, the pattern Noise's.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use hkdf::Hkdf;
use ml_kem::kem::Decapsulate;
use ml_kem::{Ciphertext, DecapsulationKey, EncapsulationKey, KeyExport, MlKem1024};
use sha2::{Digest, Sha384};

use crate::identidad::{self, Huella, Identidad};
use crate::llaves::{self, Aval, Uso};

pub mod pantalla;
pub mod sesion;

/// The TCP port.
pub const PUERTO: u16 = 5381;
/// The version this speaks.
pub const VERSION: u8 = 1;
/// The longest frame read, handshake included.
pub const MAX_TRAMA: usize = 64 * 1024;
/// The most bytes of data in one record.
pub const MAX_DATOS: usize = 16 * 1024;
/// The whole handshake, from the first byte to the last.
pub const PLAZO_SALUDO: Duration = Duration::from_secs(10);
/// Records under one key, at most.
pub const REGISTROS_POR_CLAVE: u64 = 1 << 20;
/// Bytes under one key, at most.
pub const BYTES_POR_CLAVE: u64 = 1 << 30;
/// Time under one key, at most.
pub const TIEMPO_POR_CLAVE: Duration = Duration::from_secs(3600);

const MAGIA: &[u8; 3] = b"ESH";
const OTRA_VERSION: &[u8; 4] = b"ESH?";
const KEM_PUBLICA: usize = llaves::KEM_PUBLICA;
/// An ML-KEM-1024 ciphertext.
pub const KEM_CT: usize = 1568;

// ── frames ───────────────────────────────────────────────────────────────────

/// Writes one frame: its length (u32, big endian) and `datos`.
pub fn escribe_trama(w: &mut impl Write, datos: &[u8]) -> io::Result<()> {
    let mut b = Vec::with_capacity(4 + datos.len());
    b.extend_from_slice(&(datos.len() as u32).to_be_bytes());
    b.extend_from_slice(datos);
    w.write_all(&b)?;
    w.flush()
}

/// Reads one frame, refusing one longer than [`MAX_TRAMA`].
pub fn lee_trama(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut l = [0u8; 4];
    r.read_exact(&mut l)?;
    let largo = u32::from_be_bytes(l) as usize;
    if largo > MAX_TRAMA {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trama demasiado larga",
        ));
    }
    let mut v = vec![0u8; largo];
    r.read_exact(&mut v)?;
    Ok(v)
}

/// A reader over a frame's bytes that says which part was missing.
struct Corte<'a> {
    b: &'a [u8],
}

impl<'a> Corte<'a> {
    fn toma(&mut self, n: usize) -> Result<&'a [u8], Fallo> {
        if self.b.len() < n {
            return Err(Fallo::Formato);
        }
        let (a, b) = self.b.split_at(n);
        self.b = b;
        Ok(a)
    }
    fn fin(&self) -> Result<(), Fallo> {
        if self.b.is_empty() {
            Ok(())
        } else {
            Err(Fallo::Formato)
        }
    }
}

// ── what can go wrong ────────────────────────────────────────────────────────

/// Why a handshake did not end in a channel.
#[derive(Debug)]
pub enum Fallo {
    /// The other end speaks another version: the one it said.
    Version(u8),
    /// Not the shape of the message.
    Formato,
    /// The other end is not the machine asked for.
    OtraMaquina,
    /// Its credential does not hold: root, avales, dates or serial.
    Credencial(&'static str),
    /// Its signature over the transcript does not hold.
    Firma,
    /// This machine's keys are not there to use.
    SinLlaves,
    Red(io::Error),
}

impl From<io::Error> for Fallo {
    fn from(e: io::Error) -> Self {
        Fallo::Red(e)
    }
}

impl std::fmt::Display for Fallo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fallo::Version(v) => write!(f, "habla eshell {v}; esta máquina habla eshell {VERSION}"),
            Fallo::Formato => write!(f, "mensaje mal formado"),
            Fallo::OtraMaquina => write!(f, "no es la máquina pedida"),
            Fallo::Credencial(m) => write!(f, "credencial no válida: {m}"),
            Fallo::Firma => write!(f, "firma no válida"),
            Fallo::SinLlaves => write!(f, "faltan las llaves de esta máquina (~/.e-keys)"),
            Fallo::Red(e) => write!(f, "{e}"),
        }
    }
}

// ── credentials ──────────────────────────────────────────────────────────────

/// What a machine shows of itself: its root and the two avales.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credencial {
    pub raiz: Identidad,
    pub firma: Aval,
    pub cifrado: Aval,
}

impl Credencial {
    pub fn bytes(&self) -> Vec<u8> {
        let mut b = self.raiz.publica.to_vec();
        b.extend_from_slice(&self.firma.bytes());
        b.extend_from_slice(&self.cifrado.bytes());
        b
    }

    fn lee(c: &mut Corte) -> Result<Credencial, Fallo> {
        let raiz = Identidad::de_bytes(c.toma(identidad::PUBLICA)?).ok_or(Fallo::Formato)?;
        let mut aval = || -> Result<Aval, Fallo> {
            let mut r = c.b;
            let a = Aval::lee(&mut r).ok_or(Fallo::Formato)?;
            let usado = c.b.len() - r.len();
            c.toma(usado)?;
            Ok(a)
        };
        let firma = aval()?;
        let cifrado = aval()?;
        Ok(Credencial {
            raiz,
            firma,
            cifrado,
        })
    }

    /// Whether it is the machine `h`'s, at `ahora`, with no serial lower
    /// than the highest seen (`series`).
    pub fn comprueba(
        &self,
        h: &Huella,
        ahora: u64,
        series: &HashMap<Huella, u32>,
    ) -> Result<(), Fallo> {
        if self.raiz.huella() != *h {
            return Err(Fallo::OtraMaquina);
        }
        for (aval, uso) in [(&self.firma, Uso::Firma), (&self.cifrado, Uso::Cifrado)] {
            if aval.uso != uso || !aval.de_raiz(&self.raiz) {
                return Err(Fallo::Credencial("aval no firmado por su raíz"));
            }
            if !aval.vigente(ahora) {
                return Err(Fallo::Credencial("aval caducado"));
            }
        }
        if series.get(h).is_some_and(|&m| self.firma.serie < m) {
            return Err(Fallo::Credencial("llave de firma revocada"));
        }
        Ok(())
    }

    fn clave_firma(&self) -> Option<Identidad> {
        Identidad::de_bytes(&self.firma.publica)
    }

    fn clave_cifrado(&self) -> Result<EncapsulationKey<MlKem1024>, Fallo> {
        ek(&self.cifrado.publica)
    }
}

fn ek(b: &[u8]) -> Result<EncapsulationKey<MlKem1024>, Fallo> {
    let arr = b.try_into().map_err(|_| Fallo::Formato)?;
    // `new` runs FIPS 203's modulus check on the key.
    EncapsulationKey::<MlKem1024>::new(arr).map_err(|_| Fallo::Credencial("llave ML-KEM no válida"))
}

/// This machine's keys, as the handshake uses them.
#[derive(Clone)]
pub struct Mias {
    pub cred: Credencial,
    pub semilla_firma: [u8; 32],
    pub semilla_cifrado: [u8; 64],
}

impl Mias {
    /// From `dir` (~/.e-keys): `None` when a key or its aval is missing.
    pub fn de(dir: &std::path::Path) -> io::Result<Option<Mias>> {
        let Some(ll) = llaves::carga(dir)? else {
            return Ok(None);
        };
        let (Some(firma), Some(cifrado)) = (ll.firma, ll.cifrado) else {
            return Ok(None);
        };
        let Some(sf) = identidad::semilla_de::<32>(&dir.join(Uso::Firma.fichero()))? else {
            return Ok(None);
        };
        let Some(sc) = identidad::semilla_de::<64>(&dir.join(Uso::Cifrado.fichero()))? else {
            return Ok(None);
        };
        Ok(Some(Mias {
            cred: Credencial {
                raiz: ll.raiz,
                firma,
                cifrado,
            },
            semilla_firma: sf,
            semilla_cifrado: sc,
        }))
    }

    pub fn huella(&self) -> Huella {
        self.cred.raiz.huella()
    }

    fn dk(&self) -> DecapsulationKey<MlKem1024> {
        DecapsulationKey::<MlKem1024>::from_seed(self.semilla_cifrado.into())
    }
}

// ── the handshake ────────────────────────────────────────────────────────────

/// SHA-384 of everything sent, in order.
#[derive(Clone)]
struct Transcripcion(Sha384);

impl Transcripcion {
    fn new() -> Self {
        let mut h = Sha384::new();
        h.update(b"eshell-1");
        Transcripcion(h)
    }
    fn suma(&mut self, b: &[u8]) {
        self.0.update((b.len() as u32).to_be_bytes());
        self.0.update(b);
    }
    fn ahora(&self) -> [u8; 48] {
        self.0.clone().finalize().into()
    }
}

/// Randomness for the handshake: the real one, or a fixed one for tests.
pub trait Azar {
    fn bytes32(&mut self, uso: &[u8]) -> io::Result<[u8; 32]>;
    fn bytes64(&mut self, uso: &[u8]) -> io::Result<[u8; 64]>;
}

/// `/dev/urandom`, hashed ([`identidad::azar`]).
pub struct Urandom;

impl Azar for Urandom {
    fn bytes32(&mut self, uso: &[u8]) -> io::Result<[u8; 32]> {
        identidad::azar::<32>(uso)
    }
    fn bytes64(&mut self, uso: &[u8]) -> io::Result<[u8; 64]> {
        identidad::azar::<64>(uso)
    }
}

fn encaps(
    ek: &EncapsulationKey<MlKem1024>,
    azar: &mut impl Azar,
) -> io::Result<(Vec<u8>, [u8; 32])> {
    let m = azar.bytes32(b"eshell-encaps")?;
    // FIPS 203 ML-KEM.Encaps with a fresh uniform m: what `encapsulate`
    // does with an RNG.
    let (ct, k) = ek.encapsulate_deterministic(&m.into());
    Ok((ct.to_vec(), k.into()))
}

fn decaps(dk: &DecapsulationKey<MlKem1024>, ct: &[u8]) -> Result<[u8; 32], Fallo> {
    let ct: &Ciphertext<MlKem1024> = ct.try_into().map_err(|_| Fallo::Formato)?;
    Ok(dk.decapsulate(ct).into())
}

const FIRMA_A: &[u8] = b"eshell-1 firma A\n";
const FIRMA_B: &[u8] = b"eshell-1 firma B\n";

fn lee_firma(c: &mut Corte) -> Result<Vec<u8>, Fallo> {
    Ok(c.toma(identidad::FIRMA)?.to_vec())
}

/// A handshake done: the channel's keys and who is at the other end.
pub struct Hecho {
    pub canal: Canal,
    pub otra: Credencial,
}

/// The caller's side: shakes hands with the machine `quiero` on `s`.
pub fn saluda(
    s: &mut (impl Read + Write),
    mias: &Mias,
    quiero: &Huella,
    ahora: u64,
    series: &HashMap<Huella, u32>,
    azar: &mut impl Azar,
) -> Result<Hecho, Fallo> {
    let mut t = Transcripcion::new();
    let n_a = azar.bytes32(b"eshell-nonce")?;
    let efimera = DecapsulationKey::<MlKem1024>::from_seed(azar.bytes64(b"eshell-efimera")?.into());
    let mut m1 = MAGIA.to_vec();
    m1.push(VERSION);
    m1.extend_from_slice(&mias.huella().0);
    m1.extend_from_slice(&quiero.0);
    m1.extend_from_slice(&n_a);
    m1.extend_from_slice(&efimera.encapsulation_key().to_bytes());
    m1.extend_from_slice(&mias.cred.bytes());
    escribe_trama(s, &m1)?;
    t.suma(&m1);

    let m2 = lee_trama(s)?;
    if m2.len() == 5 && m2[..4] == *OTRA_VERSION {
        return Err(Fallo::Version(m2[4]));
    }
    let mut c = Corte { b: &m2 };
    if c.toma(3)? != MAGIA {
        return Err(Fallo::Formato);
    }
    let v = c.toma(1)?[0];
    if v != VERSION {
        return Err(Fallo::Version(v));
    }
    let _n_b = c.toma(32)?;
    let otra = Credencial::lee(&mut c)?;
    let ct_e = c.toma(KEM_CT)?;
    let ct_a = c.toma(KEM_CT)?;
    let sin_firma = m2.len() - c.b.len();
    let firma_b = lee_firma(&mut c)?;
    c.fin()?;
    otra.comprueba(quiero, ahora, series)?;
    t.suma(&m2[..sin_firma]);
    let h2 = t.ahora();
    let clave_b = otra.clave_firma().ok_or(Fallo::Formato)?;
    if !identidad::verifica(&clave_b, &[FIRMA_B, &h2[..]].concat(), &firma_b) {
        return Err(Fallo::Firma);
    }
    t.suma(&firma_b);
    let s_e = decaps(&efimera, ct_e)?;
    let s_a = decaps(&mias.dk(), ct_a)?;

    let (ct_b, s_b) = encaps(&otra.clave_cifrado()?, azar)?;
    t.suma(&ct_b);
    let h3 = t.ahora();
    let firma_a = identidad::firma(&mias.semilla_firma, &[FIRMA_A, &h3[..]].concat());
    let mut m3 = ct_b;
    m3.extend_from_slice(&firma_a);
    escribe_trama(s, &m3)?;
    Ok(Hecho {
        canal: Canal::de(&h3, &s_e, &s_a, &s_b, Lado::A),
        otra,
    })
}

/// The answering side: takes a handshake on `s`. Who may come in is the
/// caller's to decide once it is done, from [`Hecho::otra`].
pub fn acoge(
    s: &mut (impl Read + Write),
    mias: &Mias,
    ahora: u64,
    series: &HashMap<Huella, u32>,
    azar: &mut impl Azar,
) -> Result<Hecho, Fallo> {
    let mut t = Transcripcion::new();
    let m1 = lee_trama(s)?;
    let mut c = Corte { b: &m1 };
    if c.toma(3)? != MAGIA {
        return Err(Fallo::Formato);
    }
    let v = c.toma(1)?[0];
    if v != VERSION {
        let mut r = OTRA_VERSION.to_vec();
        r.push(VERSION);
        let _ = escribe_trama(s, &r);
        return Err(Fallo::Version(v));
    }
    let h_a = Huella(c.toma(48)?.try_into().map_err(|_| Fallo::Formato)?);
    let h_b = Huella(c.toma(48)?.try_into().map_err(|_| Fallo::Formato)?);
    if h_b != mias.huella() {
        return Err(Fallo::OtraMaquina);
    }
    let _n_a = c.toma(32)?;
    let ek_e = ek(c.toma(KEM_PUBLICA)?)?;
    let otra = Credencial::lee(&mut c)?;
    c.fin()?;
    otra.comprueba(&h_a, ahora, series)?;
    t.suma(&m1);

    let n_b = azar.bytes32(b"eshell-nonce")?;
    let (ct_e, s_e) = encaps(&ek_e, azar)?;
    let (ct_a, s_a) = encaps(&otra.clave_cifrado()?, azar)?;
    let mut m2 = MAGIA.to_vec();
    m2.push(VERSION);
    m2.extend_from_slice(&n_b);
    m2.extend_from_slice(&mias.cred.bytes());
    m2.extend_from_slice(&ct_e);
    m2.extend_from_slice(&ct_a);
    t.suma(&m2);
    let h2 = t.ahora();
    let firma_b = identidad::firma(&mias.semilla_firma, &[FIRMA_B, &h2[..]].concat());
    t.suma(&firma_b);
    m2.extend_from_slice(&firma_b);
    escribe_trama(s, &m2)?;

    let m3 = lee_trama(s)?;
    let mut c = Corte { b: &m3 };
    let ct_b = c.toma(KEM_CT)?;
    let firma_a = lee_firma(&mut c)?;
    c.fin()?;
    t.suma(ct_b);
    let h3 = t.ahora();
    let clave_a = otra.clave_firma().ok_or(Fallo::Formato)?;
    if !identidad::verifica(&clave_a, &[FIRMA_A, &h3[..]].concat(), &firma_a) {
        return Err(Fallo::Firma);
    }
    let s_b = decaps(&mias.dk(), ct_b)?;
    Ok(Hecho {
        canal: Canal::de(&h3, &s_e, &s_a, &s_b, Lado::B),
        otra,
    })
}

// ── the channel ──────────────────────────────────────────────────────────────

/// Which end this is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lado {
    A,
    B,
}

/// One direction's keys.
pub struct Sentido {
    secreto: [u8; 48],
    aes: Aes256Gcm,
    contador: u64,
    bytes: u64,
    desde: Instant,
}

impl Sentido {
    fn de(secreto: [u8; 48]) -> Self {
        let aes = Aes256Gcm::new(&expande(&secreto, b"clave").into());
        Sentido {
            secreto,
            aes,
            contador: 0,
            bytes: 0,
            desde: Instant::now(),
        }
    }

    fn siguiente(&mut self) {
        *self = Sentido::de(expande(&self.secreto, b"siguiente"));
    }

    fn gastado(&self) -> bool {
        self.contador >= REGISTROS_POR_CLAVE
            || self.bytes >= BYTES_POR_CLAVE
            || self.desde.elapsed() >= TIEMPO_POR_CLAVE
    }

    fn nonce(&self) -> [u8; 12] {
        let mut n = [0u8; 12];
        n[4..].copy_from_slice(&self.contador.to_be_bytes());
        n
    }
}

fn expande<const N: usize>(prk: &[u8; 48], info: &[u8]) -> [u8; N] {
    let hk = Hkdf::<Sha384>::from_prk(prk).expect("48 bytes is SHA-384's length");
    let mut out = [0u8; N];
    hk.expand(info, &mut out).expect("N is far under 255 · 48");
    out
}

/// The record types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Tipo {
    /// A → B: what to open (a terminal or a command).
    Abre = 1,
    /// B → A: in, or not, and why.
    Respuesta = 2,
    /// Bytes of the terminal or of stdout.
    Datos = 3,
    /// B → A: bytes of stderr.
    Error = 4,
    /// A → B: the terminal's size.
    Tamano = 5,
    /// A → B: stdin ended. B → A: the exit code.
    Fin = 6,
    /// The sender moves to its next key after this record.
    NuevaClave = 7,
}

impl Tipo {
    fn de(b: u8) -> Option<Tipo> {
        Some(match b {
            1 => Tipo::Abre,
            2 => Tipo::Respuesta,
            3 => Tipo::Datos,
            4 => Tipo::Error,
            5 => Tipo::Tamano,
            6 => Tipo::Fin,
            7 => Tipo::NuevaClave,
            _ => return None,
        })
    }
}

/// The keys of both directions, after a handshake.
pub struct Canal {
    pub envia: Sentido,
    pub recibe: Sentido,
}

impl Canal {
    fn de(h3: &[u8; 48], s_e: &[u8; 32], s_a: &[u8; 32], s_b: &[u8; 32], lado: Lado) -> Canal {
        let ikm = [&s_e[..], &s_a[..], &s_b[..]].concat();
        let (prk, _) = Hkdf::<Sha384>::extract(Some(h3), &ikm);
        let prk: [u8; 48] = prk.into();
        let ab = expande::<48>(&prk, b"eshell-1 a>b");
        let ba = expande::<48>(&prk, b"eshell-1 b>a");
        let (envia, recibe) = match lado {
            Lado::A => (ab, ba),
            Lado::B => (ba, ab),
        };
        Canal {
            envia: Sentido::de(envia),
            recibe: Sentido::de(recibe),
        }
    }

    /// Splits it so each direction can be on its own thread.
    pub fn parte(self) -> (Envia, Recibe) {
        (Envia(self.envia), Recibe(self.recibe))
    }
}

/// The sending half.
pub struct Envia(Sentido);

/// The receiving half.
pub struct Recibe(Sentido);

impl Envia {
    /// Seals one record and writes it as a frame; moves to the next key
    /// first when this one has carried enough.
    pub fn envia(&mut self, w: &mut impl Write, tipo: Tipo, datos: &[u8]) -> io::Result<()> {
        if datos.len() > MAX_DATOS {
            for trozo in datos.chunks(MAX_DATOS) {
                self.envia(w, tipo, trozo)?;
            }
            return Ok(());
        }
        if self.0.gastado() {
            self.sella(w, Tipo::NuevaClave, &[])?;
            self.0.siguiente();
        }
        self.sella(w, tipo, datos)
    }

    fn sella(&mut self, w: &mut impl Write, tipo: Tipo, datos: &[u8]) -> io::Result<()> {
        let mut claro = Vec::with_capacity(1 + datos.len());
        claro.push(tipo as u8);
        claro.extend_from_slice(datos);
        let largo = (claro.len() + 16) as u32;
        let nonce = self.0.nonce();
        let cifrado = self
            .0
            .aes
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &claro,
                    aad: &largo.to_be_bytes(),
                },
            )
            .map_err(|_| io::Error::other("AES-GCM"))?;
        self.0.contador += 1;
        self.0.bytes += claro.len() as u64;
        escribe_trama(w, &cifrado)
    }

    #[cfg(test)]
    fn fuerza_gastado(&mut self) {
        self.0.bytes = BYTES_POR_CLAVE;
    }
}

impl Recibe {
    /// Reads and opens the next record; a key change is taken here and not
    /// handed out. Anything that does not open is an error, and the
    /// channel is done.
    pub fn recibe(&mut self, r: &mut impl Read) -> io::Result<(Tipo, Vec<u8>)> {
        loop {
            let trama = lee_trama(r)?;
            let nonce = self.0.nonce();
            let largo = trama.len() as u32;
            let claro = self
                .0
                .aes
                .decrypt(
                    Nonce::from_slice(&nonce),
                    Payload {
                        msg: &trama,
                        aad: &largo.to_be_bytes(),
                    },
                )
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "registro no auténtico"))?;
            self.0.contador += 1;
            if self.0.contador > REGISTROS_POR_CLAVE + 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "demasiados registros con una clave",
                ));
            }
            let (&t, datos) = claro
                .split_first()
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
            let tipo = Tipo::de(t)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "tipo desconocido"))?;
            if tipo == Tipo::NuevaClave {
                self.0.siguiente();
                continue;
            }
            return Ok((tipo, datos.to_vec()));
        }
    }
}

#[cfg(test)]
#[path = "eshell_tests.rs"]
mod tests;
