use super::*;
use std::os::unix::net::UnixStream;

pub(crate) const AHORA: u64 = 1_800_000_000;

/// A machine whose root is the seed `s`, with keys vouched for at
/// serial `serie` from [`AHORA`].
pub(crate) fn maquina(s: u8, serie: u32) -> Mias {
    let raiz = [s; 32];
    let semilla_firma = [s.wrapping_add(1); 32];
    let semilla_cifrado = [s.wrapping_add(2); 64];
    let firma = Aval::firmado(
        &raiz,
        Uso::Firma,
        serie,
        AHORA,
        llaves::publica_firma(&semilla_firma),
    );
    let cifrado = Aval::firmado(
        &raiz,
        Uso::Cifrado,
        serie,
        AHORA,
        llaves::publica_cifrado(&semilla_cifrado),
    );
    Mias {
        cred: Credencial {
            raiz: Identidad::de_semilla(&raiz),
            firma,
            cifrado,
        },
        semilla_firma,
        semilla_cifrado,
    }
}

/// Runs both ends over a socket pair.
fn par(
    a: &Mias,
    b: &Mias,
    quiero: Huella,
    series_a: HashMap<Huella, u32>,
    series_b: HashMap<Huella, u32>,
) -> (
    Result<Hecho, Fallo>,
    Result<Hecho, Fallo>,
    UnixStream,
    UnixStream,
) {
    let (mut sa, mut sb) = UnixStream::pair().unwrap();
    let (sa2, sb2) = (sa.try_clone().unwrap(), sb.try_clone().unwrap());
    let b = b.clone();
    let hilo = std::thread::spawn(move || {
        let r = acoge(&mut sb, &b, AHORA, &series_b, &mut Urandom);
        if r.is_err() {
            let _ = sb.shutdown(std::net::Shutdown::Both);
        }
        r
    });
    let ra = saluda(&mut sa, a, &quiero, AHORA, &series_a, &mut Urandom);
    if ra.is_err() {
        let _ = sa.shutdown(std::net::Shutdown::Both);
    }
    let rb = hilo.join().unwrap();
    (ra, rb, sa2, sb2)
}

#[test]
fn two_machines_agree_on_keys_and_talk_both_ways() {
    let (a, b) = (maquina(10, 3), maquina(20, 5));
    let (ra, rb, mut sa, mut sb) = par(&a, &b, b.huella(), HashMap::new(), HashMap::new());
    let (ha, hb) = (ra.unwrap(), rb.unwrap());
    assert_eq!(ha.otra, b.cred);
    assert_eq!(hb.otra, a.cred);
    let (mut ea, mut ra) = ha.canal.parte();
    let (mut eb, mut rb) = hb.canal.parte();
    ea.envia(&mut sa, Tipo::Datos, b"hola").unwrap();
    assert_eq!(rb.recibe(&mut sb).unwrap(), (Tipo::Datos, b"hola".to_vec()));
    eb.envia(&mut sb, Tipo::Error, b"adios").unwrap();
    assert_eq!(
        ra.recibe(&mut sa).unwrap(),
        (Tipo::Error, b"adios".to_vec())
    );
    // Longer than a record: split, and read back in order.
    let mucho = vec![7u8; MAX_DATOS * 2 + 5];
    ea.envia(&mut sa, Tipo::Datos, &mucho).unwrap();
    let mut junto = Vec::new();
    while junto.len() < mucho.len() {
        junto.extend(rb.recibe(&mut sb).unwrap().1);
    }
    assert_eq!(junto, mucho);
}

#[test]
fn the_wrong_machine_is_refused_by_both_ends() {
    let (a, b, c) = (maquina(10, 3), maquina(20, 5), maquina(30, 1));
    // A wants C; B answers.
    let (ra, rb, ..) = par(&a, &b, c.huella(), HashMap::new(), HashMap::new());
    assert!(
        matches!(rb, Err(Fallo::OtraMaquina)),
        "B is not who was asked for"
    );
    assert!(ra.is_err());
}

#[test]
fn a_revoked_signing_key_is_refused() {
    let (a, b) = (maquina(10, 3), maquina(20, 5));
    let mut vistas = HashMap::new();
    vistas.insert(a.huella(), 4);
    let (ra, rb, ..) = par(&a, &b, b.huella(), HashMap::new(), vistas);
    assert!(matches!(rb, Err(Fallo::Credencial(_))));
    assert!(ra.is_err());
    let mut vistas = HashMap::new();
    vistas.insert(b.huella(), 6);
    let (ra, _, ..) = par(&a, &b, b.huella(), vistas, HashMap::new());
    assert!(matches!(ra, Err(Fallo::Credencial(_))));
}

#[test]
fn an_aval_from_another_root_is_refused() {
    let a = maquina(10, 3);
    let mut b = maquina(20, 5);
    // B's signing key vouched for by a root that is not B's.
    b.cred.firma = Aval::firmado(
        &[99; 32],
        Uso::Firma,
        5,
        AHORA,
        llaves::publica_firma(&b.semilla_firma),
    );
    let (ra, ..) = par(&a, &b, b.huella(), HashMap::new(), HashMap::new());
    assert!(matches!(ra, Err(Fallo::Credencial(_))));
}

#[test]
fn a_tampered_handshake_or_record_fails() {
    // A man in the middle that flips one byte of message 2.
    let (a, b) = (maquina(10, 3), maquina(20, 5));
    let (mut sa, mut mitm_a) = UnixStream::pair().unwrap();
    let (mut mitm_b, mut sb) = UnixStream::pair().unwrap();
    let bb = b.clone();
    let hb = std::thread::spawn(move || {
        acoge(&mut sb, &bb, AHORA, &HashMap::new(), &mut Urandom).is_ok()
    });
    let medio = std::thread::spawn(move || {
        let m1 = lee_trama(&mut mitm_a).unwrap();
        escribe_trama(&mut mitm_b, &m1).unwrap();
        let mut m2 = lee_trama(&mut mitm_b).unwrap();
        let n = m2.len();
        m2[n - 100] ^= 1;
        escribe_trama(&mut mitm_a, &m2).unwrap();
    });
    let ra = saluda(
        &mut sa,
        &a,
        &b.huella(),
        AHORA,
        &HashMap::new(),
        &mut Urandom,
    );
    assert!(matches!(ra, Err(Fallo::Firma)), "{:?}", ra.err());
    drop(sa);
    medio.join().unwrap();
    assert!(!hb.join().unwrap());

    // A record with one bit changed does not open.
    let (ra, rb, mut sa, mut sb) = par(&a, &b, b.huella(), HashMap::new(), HashMap::new());
    let (mut ea, _) = ra.unwrap().canal.parte();
    let (_, mut rb) = rb.unwrap().canal.parte();
    let mut buf = Vec::new();
    ea.envia(&mut buf, Tipo::Datos, b"secreto").unwrap();
    buf[10] ^= 0x80;
    sa.write_all(&buf).unwrap();
    assert!(rb.recibe(&mut sb).is_err());
}

#[test]
fn records_cannot_be_replayed_or_reordered() {
    let (a, b) = (maquina(10, 3), maquina(20, 5));
    let (ra, rb, _sa, _sb) = par(&a, &b, b.huella(), HashMap::new(), HashMap::new());
    let (mut ea, _) = ra.unwrap().canal.parte();
    let (_, mut rb) = rb.unwrap().canal.parte();
    let (mut uno, mut dos) = (Vec::new(), Vec::new());
    ea.envia(&mut uno, Tipo::Datos, b"1").unwrap();
    ea.envia(&mut dos, Tipo::Datos, b"2").unwrap();
    // Out of order: the second under the first's nonce does not open.
    assert!(rb.recibe(&mut &dos[..]).is_err());
    let (ra, rb, _sa, _sb) = par(&a, &b, b.huella(), HashMap::new(), HashMap::new());
    let (mut ea, _) = ra.unwrap().canal.parte();
    let (_, mut rb) = rb.unwrap().canal.parte();
    let mut uno = Vec::new();
    ea.envia(&mut uno, Tipo::Datos, b"1").unwrap();
    assert!(rb.recibe(&mut &uno[..]).is_ok());
    assert!(rb.recibe(&mut &uno[..]).is_err(), "the same record twice");
}

#[test]
fn keys_move_on_and_both_ends_follow() {
    let (a, b) = (maquina(10, 3), maquina(20, 5));
    let (ra, rb, mut sa, mut sb) = par(&a, &b, b.huella(), HashMap::new(), HashMap::new());
    let (mut ea, _) = ra.unwrap().canal.parte();
    let (_, mut rb) = rb.unwrap().canal.parte();
    ea.envia(&mut sa, Tipo::Datos, b"antes").unwrap();
    assert_eq!(rb.recibe(&mut sb).unwrap().1, b"antes");
    ea.fuerza_gastado();
    ea.envia(&mut sa, Tipo::Datos, b"despues").unwrap();
    assert_eq!(rb.recibe(&mut sb).unwrap().1, b"despues");
    ea.envia(&mut sa, Tipo::Datos, b"y luego").unwrap();
    assert_eq!(rb.recibe(&mut sb).unwrap().1, b"y luego");
}

#[test]
fn another_version_is_said_and_not_spoken() {
    let b = maquina(20, 5);
    let (mut sa, mut sb) = UnixStream::pair().unwrap();
    let hb = std::thread::spawn(move || acoge(&mut sb, &b, AHORA, &HashMap::new(), &mut Urandom));
    let mut m1 = MAGIA.to_vec();
    m1.push(9);
    m1.extend_from_slice(&[0u8; 200]);
    escribe_trama(&mut sa, &m1).unwrap();
    let r = lee_trama(&mut sa).unwrap();
    assert_eq!(r, [b'E', b'S', b'H', b'?', VERSION]);
    assert!(matches!(hb.join().unwrap(), Err(Fallo::Version(9))));
}

#[test]
fn frames_are_bounded_and_garbage_is_refused() {
    let mut largo = (MAX_TRAMA as u32 + 1).to_be_bytes().to_vec();
    largo.extend_from_slice(&[0; 8]);
    assert!(lee_trama(&mut &largo[..]).is_err());
    let b = maquina(20, 5);
    for basura in [
        vec![],
        b"ESH".to_vec(),
        b"ESH\x01".to_vec(),
        vec![0xff; 5000],
    ] {
        let (mut sa, mut sb) = UnixStream::pair().unwrap();
        let bb = b.clone();
        let hb = std::thread::spawn(move || {
            acoge(&mut sb, &bb, AHORA, &HashMap::new(), &mut Urandom).is_err()
        });
        escribe_trama(&mut sa, &basura).unwrap();
        drop(sa);
        assert!(hb.join().unwrap());
    }
}
