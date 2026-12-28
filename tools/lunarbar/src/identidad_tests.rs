use super::*;

#[test]
fn base32_and_base64_are_rfc4648() {
    // RFC 4648 §10.
    for (t, e32, e64) in [
        ("", "", ""),
        ("f", "MY", "Zg=="),
        ("fo", "MZXQ", "Zm8="),
        ("foo", "MZXW6", "Zm9v"),
        ("foob", "MZXW6YQ", "Zm9vYg=="),
        ("fooba", "MZXW6YTB", "Zm9vYmE="),
        ("foobar", "MZXW6YTBOI", "Zm9vYmFy"),
    ] {
        assert_eq!(base32(t.as_bytes()), e32);
        assert_eq!(base64(t.as_bytes()), e64);
        assert_eq!(de_base32(e32).unwrap(), t.as_bytes());
        assert_eq!(de_base32(&e32.to_lowercase()).unwrap(), t.as_bytes());
        assert_eq!(de_base64(e64).unwrap(), t.as_bytes());
    }
    assert!(
        de_base64("Zg=").is_none() && de_base64("Z=g=").is_none() && de_base64("Zm9*").is_none()
    );
    assert!(de_base32("MZ1").is_none(), "1 is not base32");
    assert!(de_base32("MZ").is_none(), "leftover bits must be zero");
}

#[test]
fn the_public_key_is_ml_dsa_87_of_the_seed() {
    // The same seed through OpenSSL 3.5 (Python `cryptography`,
    // MLDSA87PrivateKey.from_seed_bytes): its public key starts 939b14c0,
    // ends 1fa1c010, and its SHA-384 starts e4f0fd5f9f13f46c.
    let id = Identidad::de_semilla(&[7; 32]);
    assert_eq!(id.publica[..4], [0x93, 0x9b, 0x14, 0xc0]);
    assert_eq!(id.publica[PUBLICA - 4..], [0x1f, 0xa1, 0xc0, 0x10]);
    assert_eq!(
        id.huella().0[..8],
        [0xe4, 0xf0, 0xfd, 0x5f, 0x9f, 0x13, 0xf4, 0x6c]
    );
    assert_eq!(Identidad::de_bytes(&id.publica[..]), Some(id.clone()));
    assert_eq!(Identidad::de_bytes(&id.publica[1..]), None);
}

#[test]
fn a_signature_verifies_only_for_its_key_and_message() {
    let (a, b) = ([1u8; 32], [2u8; 32]);
    let sig = firma(&a, b"hola");
    assert_eq!(sig.len(), FIRMA);
    assert_eq!(sig, firma(&a, b"hola"), "deterministic");
    assert!(verifica(&Identidad::de_semilla(&a), b"hola", &sig));
    assert!(!verifica(&Identidad::de_semilla(&a), b"hola!", &sig));
    assert!(!verifica(&Identidad::de_semilla(&b), b"hola", &sig));
    assert!(!verifica(&Identidad::de_semilla(&a), b"hola", &sig[1..]));
    let mut mala = sig.clone();
    mala[100] ^= 1;
    assert!(!verifica(&Identidad::de_semilla(&a), b"hola", &mala));
}

#[test]
fn the_code_is_versioned_checked_and_a_version_4_qr() {
    let h = Identidad::de_semilla(&[7; 32]).huella();
    let c = h.codigo();
    assert_eq!(c.len(), 89);
    assert!(c.starts_with(PREFIJO));
    assert!(c[PREFIJO.len()..]
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b"234567".contains(&b)));
    assert_eq!(Huella::de_codigo(&c), Some(h));
    assert_eq!(Huella::de_codigo(&c.to_lowercase()), Some(h));
    assert_eq!(Huella::de_codigo("ECLIPSE2:AAAA"), None);
    assert_eq!(Huella::de_codigo(&c[1..]), None);
    assert_eq!(
        Huella::de_codigo(&c.replace("ECLIPSE2:", "ECLIPSE1:")),
        None
    );
    // Every single-character typo is caught (2^-16 slips through by chance;
    // none of these do).
    for i in PREFIJO.len()..c.len() - 1 {
        for sust in ['A', 'Q', '7'] {
            let mut m: Vec<char> = c.chars().collect();
            if m[i] == sust {
                continue;
            }
            m[i] = sust;
            let m: String = m.into_iter().collect();
            assert_eq!(Huella::de_codigo(&m), None, "{m}");
        }
    }
    let q = h.qr();
    assert_eq!(q.len(), 33);
    assert!(q.iter().all(|r| r.len() == 33));
    // The three finder patterns' dark corners.
    assert!(q[0][0] && q[0][32] && q[32][0] && !q[7][7]);
}

#[test]
fn the_fingerprint_is_the_first_bytes_of_sha384() {
    // SHA-384 of 2592 zero bytes starts 09CB9E82D2697C0C6307.
    let id = Identidad {
        publica: Box::new([0; PUBLICA]),
    };
    assert_eq!(id.huella().corta(), "09CB-9E82");
    assert_eq!(id.huella().larga(), "09CB-9E82-D269-7C0C-6307");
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
fn a_copy_of_the_seed_reads_back_and_catches_typos() {
    let s = [0x5a; 32];
    let c = copia(&s);
    assert_eq!(c.len(), 55);
    assert_eq!(de_copia(&c), Some(s));
    // As it is shown: in groups, any case.
    let en_grupos: Vec<String> = c
        .as_bytes()
        .chunks(5)
        .map(|g| String::from_utf8_lossy(g).into())
        .collect();
    assert_eq!(de_copia(&en_grupos.join(" ").to_lowercase()), Some(s));
    for i in 0..c.len() - 1 {
        let mut m: Vec<char> = c.chars().collect();
        m[i] = if m[i] == 'B' { 'C' } else { 'B' };
        assert_eq!(de_copia(&m.into_iter().collect::<String>()), None);
    }
    assert_eq!(de_copia(&copia(&[0; 32])), None, "an empty seed is no key");
    assert_eq!(de_copia(&Identidad::de_semilla(&s).huella().codigo()), None);
}

fn carpeta_de_prueba(n: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{n}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn the_seed_is_written_private_and_read_back() {
    let dir = carpeta_de_prueba("e-keys");
    let path = dir.join(CARPETA).join(RAIZ);
    assert_eq!(carga(&path).unwrap(), None);
    let a = carga_o_crea(&path).unwrap();
    assert_eq!(carga_o_crea(&path).unwrap(), a, "made once, then read");
    let modo = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(modo(&path), 0o600);
    assert_eq!(modo(path.parent().unwrap()), 0o700);
    // The public key beside it, as one line.
    let linea = std::fs::read_to_string(fichero_pub(&path)).unwrap();
    let mut w = linea.split_whitespace();
    assert_eq!(w.next(), Some(ALGORITMO));
    assert_eq!(w.next().unwrap(), base64(&a.publica[..]));
    assert!(!std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().contains("nueva")));
    // Without the seed, the public key is read from the .pub.
    let sem = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(publica(&path).unwrap(), Some(a.clone()));
    assert_eq!(carga(&path).unwrap(), None);
    std::fs::write(&path, sem).unwrap();
    let b = crea(&path).unwrap();
    assert_ne!(a, b, "regenerating makes another key");
    assert_eq!(carga(&path).unwrap(), Some(b.clone()));
    assert!(!de_otra_maquina(&path), "made here");

    // A copy typed back is the same identity.
    let sem = semilla(&path).unwrap().unwrap();
    crea(&path).unwrap();
    assert_eq!(importa(&path, &copia(&sem)).unwrap(), b);
    assert_eq!(carga(&path).unwrap(), Some(b));
    assert!(importa(&path, "NO-VALE").is_err());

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
    assert!(
        !otra("semilla = X\n", Some("52:54:00:aa:bb:cc")),
        "older files"
    );

    let dir = carpeta_de_prueba("maquina");
    for (n, a) in [
        ("lo", "00:00:00:00:00:00"),
        ("eth1", "02:00:00:00:00:02"),
        ("eth0", "02:00:00:00:00:01"),
    ] {
        std::fs::create_dir_all(dir.join(n)).unwrap();
        std::fs::write(dir.join(n).join("address"), format!("{a}\n")).unwrap();
    }
    assert_eq!(maquina_en(&dir).as_deref(), Some("02:00:00:00:00:01"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_keys_live_in_the_home_folder() {
    assert!(fichero().ends_with(".e-keys/raiz.ml-dsa-87"));
    assert!(fichero_pub(&fichero()).ends_with(".e-keys/raiz.ml-dsa-87.pub"));
    assert_eq!(fichero().parent().unwrap(), carpeta());
}
