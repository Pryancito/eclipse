use super::*;
use std::os::unix::fs::PermissionsExt;

const HOY: u64 = 1_796_515_200; // 2026-12-06

fn carpeta_de_prueba(n: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("llaves-{n}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn the_encryption_key_is_ml_kem_1024_of_the_seed() {
    // The same seed through OpenSSL 3.5 (Python `cryptography`,
    // MLKEM1024PrivateKey.from_seed_bytes): its public key is 1568 bytes,
    // starts 3b6cb4f3, ends 084d3069, and its SHA-384 starts 8308440a698d91ac.
    let p = publica_cifrado(&[9; 64]);
    assert_eq!(p.len(), KEM_PUBLICA);
    assert_eq!(p[..4], [0x3b, 0x6c, 0xb4, 0xf3]);
    assert_eq!(p[KEM_PUBLICA - 4..], [0x08, 0x4d, 0x30, 0x69]);
    assert_eq!(
        Huella::de_publica(&p).0[..8],
        [0x83, 0x08, 0x44, 0x0a, 0x69, 0x8d, 0x91, 0xac]
    );
}

#[test]
fn an_aval_holds_only_for_its_root_and_its_words() {
    let (r, otra) = ([3u8; 32], [4u8; 32]);
    let raiz = Identidad::de_semilla(&r);
    let a = Aval::firmado(&r, Uso::Firma, 3, HOY, publica_firma(&[5; 32]));
    assert_eq!(a.hasta, HOY + VIDA);
    assert!(a.de_raiz(&raiz));
    assert!(!a.de_raiz(&Identidad::de_semilla(&otra)));
    for cambia in [
        |a: &mut Aval| a.serie += 1,
        |a: &mut Aval| a.hasta += 1,
        |a: &mut Aval| a.desde -= 1,
        |a: &mut Aval| a.publica[0] ^= 1,
        |a: &mut Aval| a.uso = Uso::Cifrado,
    ] {
        let mut m = a.clone();
        cambia(&mut m);
        assert!(!m.de_raiz(&raiz), "{m:?}");
    }
    // On the wire and in a file, the same aval.
    let b = a.bytes();
    assert_eq!(Aval::lee(&mut &b[..]), Some(a.clone()));
    assert_eq!(Aval::lee(&mut &b[..b.len() - 1]), None);
    assert_eq!(Aval::de_texto(&a.texto()), Some(a.clone()));
    let c = Aval::firmado(&r, Uso::Cifrado, 1, HOY, publica_cifrado(&[6; 64]));
    assert!(c.de_raiz(&raiz));
    assert_eq!(Aval::lee(&mut &c.bytes()[..]), Some(c));
}

#[test]
fn an_aval_runs_out_unless_the_clock_is_not_set() {
    let a = Aval::firmado(&[3; 32], Uso::Firma, 1, HOY, publica_firma(&[5; 32]));
    assert!(a.vigente(HOY));
    assert!(a.vigente(HOY - MARGEN), "a clock a little behind");
    assert!(!a.vigente(HOY - 2 * DIA));
    assert!(a.vigente(HOY + VIDA + MARGEN));
    assert!(!a.vigente(HOY + VIDA + MARGEN + 1));
    assert!(a.vigente(1000), "a clock at 1970 proves nothing");
    assert_eq!(a.queda(HOY + 10 * DIA), Some(80 * DIA));
    assert_eq!(a.queda(HOY + VIDA + 5), Some(0));
    assert_eq!(a.queda(1000), None);
}

#[test]
fn the_folder_is_prepared_renewed_and_the_root_put_away() {
    let dir = carpeta_de_prueba("prepara");
    // The key of before becomes the root: the same identity.
    let vieja = identidad::crea(&dir.join(identidad::VIEJA)).unwrap();
    let ll = prepara(&dir, HOY).unwrap();
    assert_eq!(ll.raiz, vieja);
    assert!(ll.raiz_aqui);
    assert!(!dir.join(identidad::VIEJA).exists());
    let (f, c) = (ll.firma.clone().unwrap(), ll.cifrado.clone().unwrap());
    // A root without its .pub (written by hand) gets one.
    std::fs::remove_file(identidad::fichero_pub(&dir.join(identidad::RAIZ))).unwrap();
    prepara(&dir, HOY).unwrap();
    assert!(identidad::fichero_pub(&dir.join(identidad::RAIZ)).exists());
    let primera = serie_nueva(0, HOY);
    assert_eq!((f.serie, c.serie), (primera, primera));
    assert!(f.de_raiz(&ll.raiz) && c.de_raiz(&ll.raiz));
    let modo = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    for uso in Uso::TODOS {
        assert_eq!(modo(&dir.join(uso.fichero())), 0o600);
    }
    // Prepared again, nothing changes; near the end, a new serial.
    assert_eq!(prepara(&dir, HOY + DIA).unwrap(), ll);
    let tarde = prepara(&dir, HOY + VIDA - AVISO + 1).unwrap();
    assert_eq!(tarde.raiz, vieja, "the identity never changes");
    let segunda = serie_nueva(primera, HOY + VIDA - AVISO + 1);
    assert_eq!(tarde.firma.as_ref().unwrap().serie, segunda);
    assert_ne!(tarde.firma.as_ref().unwrap().publica, f.publica);
    assert_eq!(renueva(&dir, Uso::Cifrado, HOY).unwrap().serie, segunda + 1);
    let ll = carga(&dir).unwrap().unwrap();

    // A key whose seed is not the one vouched for is not taken.
    let semilla = std::fs::read(dir.join(Uso::Firma.fichero())).unwrap();
    identidad::escribe_privado(
        &dir.join(Uso::Firma.fichero()),
        &format!("semilla = {}\n", base32(&[8; 32])),
    )
    .unwrap();
    assert_eq!(carga(&dir).unwrap().unwrap().firma, None);
    std::fs::write(dir.join(Uso::Firma.fichero()), semilla).unwrap();
    assert_eq!(
        para_firmar(&dir).unwrap().unwrap().1,
        *ll.firma.as_ref().unwrap()
    );

    // Put away, the same identity and keys, but no renewing.
    let copia = identidad::copia(
        &identidad::semilla(&dir.join(identidad::RAIZ))
            .unwrap()
            .unwrap(),
    );
    aparta(&dir).unwrap();
    assert!(!dir.join(identidad::RAIZ).exists());
    let fuera = carga(&dir).unwrap().unwrap();
    assert_eq!(
        (fuera.raiz.clone(), fuera.firma.clone()),
        (ll.raiz.clone(), ll.firma.clone())
    );
    assert!(!fuera.raiz_aqui);
    assert!(renueva(&dir, Uso::Firma, HOY).is_err());
    assert!(aparta(&dir).is_err(), "already away");
    assert_eq!(
        prepara(&dir, HOY + 2 * VIDA).unwrap(),
        fuera,
        "nothing made without the root"
    );
    // Typed back, it renews again.
    identidad::importa(&dir.join(identidad::RAIZ), &copia).unwrap();
    assert!(carga(&dir).unwrap().unwrap().raiz_aqui);
    assert_eq!(renueva(&dir, Uso::Firma, HOY).unwrap().serie, segunda + 1);

    // Another root imported: the old keys are not its own, and are made
    // again with a higher serial.
    identidad::importa(&dir.join(identidad::RAIZ), &identidad::copia(&[0x77; 32])).unwrap();
    let otra = carga(&dir).unwrap().unwrap();
    assert_eq!((otra.firma.clone(), otra.cifrado.clone()), (None, None));
    let otra = prepara(&dir, HOY).unwrap();
    assert_eq!(otra.firma.unwrap().serie, segunda + 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_serial_never_goes_back() {
    // Lost with the aval (a reinstall and an import), the serial does not
    // start again at 1: the hours since 2026 are its floor.
    assert_eq!(serie_nueva(0, 1000), 1, "a clock not set");
    assert_eq!(serie_nueva(5, FIABLE), 6);
    assert_eq!(serie_nueva(5, FIABLE + 100 * 3600), 100);
    assert_eq!(serie_nueva(500, FIABLE + 100 * 3600), 501);
    assert_eq!(serie_nueva(u32::MAX, HOY), u32::MAX);
    let dir = carpeta_de_prueba("serie");
    identidad::crea(&dir.join(identidad::RAIZ)).unwrap();
    let antes = prepara(&dir, HOY).unwrap().firma.unwrap().serie;
    std::fs::remove_file(dir.join(Uso::Firma.fichero_aval())).unwrap();
    let despues = prepara(&dir, HOY + 3600).unwrap().firma.unwrap().serie;
    assert!(despues > antes, "{antes} -> {despues}");
    // An aval there that does not read: an error, not serial 1.
    std::fs::write(dir.join(Uso::Firma.fichero_aval()), "basura\n").unwrap();
    assert!(renueva(&dir, Uso::Firma, HOY).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_key_dated_in_the_future_is_made_again() {
    // Made while the clock ran five years ahead: with the clock right
    // again, renewed, not kept for years that others turn down.
    let dir = carpeta_de_prueba("futuro");
    identidad::crea(&dir.join(identidad::RAIZ)).unwrap();
    let lejos = HOY + 5 * 365 * DIA;
    let adelantada = prepara(&dir, lejos).unwrap().firma.unwrap();
    assert_eq!(adelantada.desde, lejos);
    let hoy = prepara(&dir, HOY).unwrap().firma.unwrap();
    assert_eq!(hoy.desde, HOY);
    assert!(hoy.serie > adelantada.serie);
    assert!(hoy.vigente(HOY));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dates_off_the_wire_do_not_overflow() {
    let s = [3u8; 32];
    let mut a = Aval::firmado(
        &s,
        Uso::Firma,
        1,
        HOY,
        Identidad::de_semilla(&s).publica.to_vec(),
    );
    a.hasta = u64::MAX;
    assert!(a.vigente(HOY));
    assert!(
        !a.de_raiz(&Identidad::de_semilla(&s)),
        "longer than VIDA, and not what was signed"
    );
    a.desde = u64::MAX;
    assert!(!a.vigente(HOY));
}

#[test]
fn a_root_half_put_away_is_finished_on_the_next_start() {
    let dir = carpeta_de_prueba("mitad");
    identidad::crea(&dir.join(identidad::RAIZ)).unwrap();
    let ll = prepara(&dir, HOY).unwrap();
    // Stopped right after the rename.
    let f = dir.join(identidad::RAIZ);
    let fuera = identidad::con_sufijo(&f, ".apartada");
    std::fs::rename(&f, &fuera).unwrap();
    let despues = prepara(&dir, HOY).unwrap();
    assert!(!fuera.exists());
    assert!(!despues.raiz_aqui);
    assert_eq!(despues.raiz, ll.raiz);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_root_is_not_put_away_without_keys_to_work_on() {
    let dir = carpeta_de_prueba("sin");
    identidad::crea(&dir.join(identidad::RAIZ)).unwrap();
    assert!(aparta(&dir).is_err());
    assert!(dir.join(identidad::RAIZ).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_serials_seen_read_back() {
    let h = |s: u8| Identidad::de_semilla(&[s; 32]).huella();
    let m: HashMap<Huella, u32> = [(h(1), 3), (h(2), 1)].into();
    let t = texto_series(&m);
    assert_eq!(lee_series(&t), m);
    assert!(lee_series("basura\nECLIPSE2:AAAA 3\n").is_empty());
}
