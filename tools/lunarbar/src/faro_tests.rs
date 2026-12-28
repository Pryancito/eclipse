use super::*;

const AHORA: u64 = 1_800_000_000;

fn anuncio(sem: u8, nombre: &str) -> Anuncio {
    Anuncio {
        huella: Identidad::de_semilla(&[sem; 32]).huella(),
        nombre: nombre.into(),
        puerto: PUERTO_RETO,
    }
}

fn casa() -> Vec<Red> {
    vec![Red {
        ip: [192, 168, 1, 10].into(),
        prefijo: 24,
    }]
}

fn h(sem: u8) -> Huella {
    Identidad::de_semilla(&[sem; 32]).huella()
}

/// A machine whose root is the seed `sem`, with signing key `serie`
/// vouched for from `desde`.
fn yo_con(sem: u8, serie: u32, desde: u64, nombre: &str, redes: Vec<Red>) -> Yo {
    let semilla = [sem.wrapping_add(serie as u8).wrapping_add(100); 32];
    let aval = Aval::firmado(
        &[sem; 32],
        Uso::Firma,
        serie,
        desde,
        llaves::publica_firma(&semilla),
    );
    Yo {
        semilla,
        aval,
        raiz: Identidad::de_semilla(&[sem; 32]),
        nombre: nombre.into(),
        redes,
    }
}

fn probado(yo: &Yo) -> Probado {
    Probado {
        raiz: yo.raiz.clone(),
        aval: yo.aval.clone(),
        nombre: yo.nombre.clone(),
    }
}

#[test]
fn an_announcement_is_one_small_datagram_and_reads_back() {
    let a = anuncio(3, "taller-rtx");
    let p = paquete_anuncio(&a, 120);
    assert!(p.len() < 512, "one small datagram: {}", p.len());
    let l = lee(&p).unwrap();
    assert!(!l.pregunta);
    assert_eq!(l.anuncios, vec![(a.clone(), 120)]);
    assert_eq!(
        lee(&paquete_anuncio(&a, 0)).unwrap().anuncios[0].1,
        0,
        "a goodbye"
    );
    // A name no label can carry, or no port: not an announcement.
    let mala = Anuncio {
        nombre: "mi máquina".into(),
        ..a.clone()
    };
    assert!(lee(&paquete_anuncio(&mala, 120))
        .unwrap()
        .anuncios
        .is_empty());
    let sin = Anuncio {
        puerto: 0,
        ..a.clone()
    };
    assert!(lee(&paquete_anuncio(&sin, 120))
        .unwrap()
        .anuncios
        .is_empty());
}

#[test]
fn only_a_few_announcements_are_read_per_packet() {
    // One packet with ten TXT records: four are read.
    let mut p = vec![0, 0, 0x84, 0, 0, 0, 0, 10, 0, 0, 0, 0];
    for k in 0..10u8 {
        let una = paquete_anuncio(&anuncio(20 + k, "x"), 120);
        // Skip its header and its PTR: keep the TXT record.
        let mut pos = 12;
        lee_nombre(&una, &mut pos).unwrap();
        pos += 10 + u16_en(&una, pos + 8).unwrap() as usize;
        p.extend_from_slice(&una[pos..]);
    }
    assert_eq!(lee(&p).unwrap().anuncios.len(), MAX_POR_PAQUETE);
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
    let a = anuncio(5, "portatil");
    let plano = paquete_anuncio(&a, 120);
    let mut p = plano[..12].to_vec();
    let inicio_servicio = p.len() as u16;
    let mut pos = 12;
    lee_nombre(&plano, &mut pos).unwrap();
    let len = u16_en(&plano, pos + 8).unwrap() as usize;
    p.extend_from_slice(&plano[12..pos + 10 + len]);
    pos += 10 + len;
    let inst = a.instancia();
    p.push(inst.len() as u8);
    p.extend_from_slice(inst.as_bytes());
    p.extend_from_slice(&(0xc000 | inicio_servicio).to_be_bytes());
    lee_nombre(&plano, &mut pos).unwrap();
    p.extend_from_slice(&plano[pos..]);
    assert_eq!(lee(&p).unwrap().anuncios, vec![(a, 120)]);
    // A pointer loop is refused, not followed for ever.
    let mut bucle = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0];
    bucle.extend_from_slice(&[0xc0, 12]);
    assert!(lee(&bucle).is_none());
}

#[test]
fn an_answer_proves_the_key_only_for_its_challenge_and_addresses() {
    let yo = yo_con(9, 1, AHORA, "taller", casa());
    let raiz = yo.raiz.huella();
    let (de, para): (Ipv4Addr, Ipv4Addr) = ([192, 168, 1, 23].into(), [192, 168, 1, 10].into());
    let reto = [0x42; 32];
    let nada = Ya::default();
    let r = responde(&yo, &reto, true, 0, de, para);
    assert!(r.len() < 15_000, "{}", r.len());
    let ok = comprueba(&mut &r[..], raiz, &nada, &reto, de, para, AHORA);
    assert_eq!(ok, Some(probado(&yo)));

    // Another fingerprint, challenge, pair of addresses or time: not proven.
    assert!(comprueba(&mut &r[..], h(8), &nada, &reto, de, para, AHORA).is_none());
    assert!(comprueba(&mut &r[..], raiz, &nada, &[0x43; 32], de, para, AHORA).is_none());
    assert!(comprueba(&mut &r[..], raiz, &nada, &reto, para, de, AHORA).is_none());
    assert!(comprueba(
        &mut &r[..],
        raiz,
        &nada,
        &reto,
        de,
        [192, 168, 1, 99].into(),
        AHORA
    )
    .is_none());
    let tarde = AHORA + llaves::VIDA + 2 * 86_400;
    assert!(
        comprueba(&mut &r[..], raiz, &nada, &reto, de, para, tarde).is_none(),
        "run out"
    );
    // Any byte changed: not proven.
    for i in [6, 20, 3000, 2600 + 30, 6000, 9000, r.len() - 1] {
        let mut m = r.clone();
        m[i] ^= 1;
        assert!(
            comprueba(&mut &m[..], raiz, &nada, &reto, de, para, AHORA).is_none(),
            "{i}"
        );
    }
    // Cut short: not proven.
    assert!(comprueba(&mut &r[..r.len() - 1], raiz, &nada, &reto, de, para, AHORA).is_none());

    // Without the root and the aval, only those already held prove it.
    let corta = responde(&yo, &reto, false, 1, de, para);
    assert!(corta.len() < 4700, "{}", corta.len());
    assert!(comprueba(&mut &corta[..], raiz, &nada, &reto, de, para, AHORA).is_none());
    let tengo = Ya {
        raiz: Some(yo.raiz.clone()),
        aval: Some(yo.aval.clone()),
    };
    assert_eq!(
        comprueba(&mut &corta[..], raiz, &tengo, &reto, de, para, AHORA),
        Some(probado(&yo))
    );
    let otra = Ya {
        raiz: Some(Identidad::de_semilla(&[10; 32])),
        ..tengo.clone()
    };
    assert!(comprueba(&mut &corta[..], raiz, &otra, &reto, de, para, AHORA).is_none());
    // An aval held of another serial does not stand in for this one.
    let vieja = Ya {
        aval: Some(yo_con(9, 2, AHORA, "taller", casa()).aval),
        ..tengo.clone()
    };
    assert!(comprueba(&mut &corta[..], raiz, &vieja, &reto, de, para, AHORA).is_none());

    // A signing key another root vouches for: not this machine's.
    let ajena = Yo {
        aval: yo_con(10, 1, AHORA, "taller", casa()).aval,
        ..yo.clone()
    };
    let r = responde(&ajena, &reto, true, 0, de, para);
    assert!(comprueba(&mut &r[..], raiz, &nada, &reto, de, para, AHORA).is_none());
    // The root signing the challenge itself, with no aval: not either.
    let sin_aval = Yo {
        semilla: [9; 32],
        ..yo.clone()
    };
    let r = responde(&sin_aval, &reto, true, 0, de, para);
    assert!(comprueba(&mut &r[..], raiz, &nada, &reto, de, para, AHORA).is_none());

    // The challenge itself.
    let p: [u8; LARGO_PIDE] = pide(&reto, true, 7).try_into().unwrap();
    assert_eq!(lee_pide(&p), Some((reto, true, 7)));
    let mut q = p;
    q[36] = 7;
    assert_eq!(lee_pide(&q), None);
}

#[test]
fn a_challenge_over_tcp_is_answered_only_when_visible_and_in_the_network() {
    let lo = vec![Red {
        ip: [127, 0, 0, 1].into(),
        prefijo: 8,
    }];
    let hoy = ahora();
    let yo = yo_con(11, 1, hoy, "taller", lo.clone());
    let raiz = yo.raiz.huella();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let puerto = l.local_addr().unwrap().port();
    let visible: Respondo = Some(yo.clone());
    let estados: Vec<Respondo> = vec![
        visible.clone(),
        None,
        Some(Yo {
            redes: casa(),
            ..yo.clone()
        }),
        visible.clone(),
        visible.clone(),
        visible.clone(),
        visible,
    ];
    let n = estados.len();
    // The server's clock stands still: "too often" is about the answers
    // counted, not about how long a loaded runner takes to sign seven of
    // them.
    let servidor = std::thread::spawn(move || {
        let cupo = std::sync::Mutex::new(Cupo::default());
        for (st, yo) in l.incoming().take(n).zip(estados) {
            let _ = atiende(&mut st.unwrap(), &yo, &cupo, hoy);
        }
    });
    let ip: Ipv4Addr = [127, 0, 0, 1].into();
    let taller = Some(probado(&yo));
    let nada = Ya::default();
    assert_eq!(reta(ip, puerto, raiz, &nada), taller);
    assert_eq!(reta(ip, puerto, raiz, &nada), None, "not visible");
    assert_eq!(
        reta(ip, puerto, raiz, &nada),
        None,
        "visible in another network"
    );
    // The root and aval held are not sent again.
    let tengo = Ya {
        raiz: Some(yo.raiz.clone()),
        aval: Some(yo.aval.clone()),
    };
    assert_eq!(reta(ip, puerto, raiz, &tengo), taller);
    assert_eq!(
        reta(ip, puerto, h(12), &nada),
        None,
        "not the machine announced"
    );
    assert_eq!(reta(ip, puerto, raiz, &nada), taller);
    // Four answers to one address in ten seconds.
    assert_eq!(reta(ip, puerto, raiz, &nada), None, "too often");
    servidor.join().unwrap();
}

#[test]
fn a_lower_serial_is_a_revoked_key() {
    let mut o = Oyente::default();
    let ip: Ipv4Addr = [192, 168, 1, 23].into();
    let (dos, tres) = (
        yo_con(3, 2, AHORA, "taller", casa()),
        yo_con(3, 3, AHORA, "taller", casa()),
    );
    assert!(o.probado(probado(&dos), ip, AHORA), "a serial to keep");
    assert!(!o.vistos[0].revocada);
    assert!(o.probado(probado(&tres), ip, AHORA));
    assert_eq!(o.series[&dos.raiz.huella()], 3);
    assert_eq!(o.ya(&tres.raiz.huella()).aval, Some(tres.aval.clone()));
    // Serial 2 again, from a stolen disk: listed, as revoked.
    assert!(!o.probado(probado(&dos), ip, AHORA + 1));
    assert_eq!(o.vistos.len(), 1);
    assert!(o.vistos[0].revocada);
    assert_eq!(o.vistos[0].serie, 2);
    assert_eq!(o.ya(&dos.raiz.huella()).aval, None, "its aval is not kept");
    assert_eq!(o.series[&dos.raiz.huella()], 3);
}

#[test]
fn answers_to_one_address_are_capped() {
    let mut c = Cupo::default();
    let ip: Ipv4Addr = [192, 168, 1, 50].into();
    let n = (0..20).filter(|_| c.cabe(ip, AHORA)).count();
    assert_eq!(n, MAX_RESPUESTAS as usize);
    assert!(c.cabe(ip, AHORA + 10), "the next ten seconds");
    assert!(c.cabe([192, 168, 1, 51].into(), AHORA), "another address");
}

#[test]
fn the_cap_holds_across_a_multiple_of_ten_seconds() {
    let mut c = Cupo::default();
    let ip: Ipv4Addr = [192, 168, 1, 50].into();
    let antes = AHORA - AHORA % 10 + 9;
    let n = (0..MAX_RESPUESTAS).filter(|_| c.cabe(ip, antes)).count();
    assert_eq!(n, MAX_RESPUESTAS as usize);
    assert!(
        !c.cabe(ip, antes + 1),
        "one second later is the same ten seconds"
    );
    assert!(!c.cabe(ip, antes + 9));
    assert!(c.cabe(ip, antes + 10), "ten seconds after the first");
    // An answer from before the clock was set back does not hold it up.
    let mut c = Cupo::default();
    (0..MAX_RESPUESTAS).for_each(|_| assert!(c.cabe(ip, AHORA + 3600)));
    assert!(c.cabe(ip, AHORA));
}

#[test]
fn nothing_is_taken_from_beyond_this_machines_networks() {
    let mut o = Oyente::default();
    assert!(o.admite([192, 168, 1, 23].into(), AHORA, &casa()));
    assert!(
        !o.admite([8, 8, 8, 8].into(), AHORA, &casa()),
        "the internet"
    );
    assert!(
        !o.admite([192, 168, 2, 23].into(), AHORA, &casa()),
        "the next subnet"
    );
    assert!(
        !o.admite([192, 168, 1, 23].into(), AHORA, &[]),
        "no network at all"
    );
}

#[test]
fn one_address_gets_a_few_packets_a_second() {
    let mut o = Oyente::default();
    let ip: Ipv4Addr = [192, 168, 1, 66].into();
    let n = (0..50).filter(|_| o.admite(ip, AHORA, &casa())).count();
    assert_eq!(n, MAX_POR_IP as usize);
    assert!(o.admite(ip, AHORA + 1, &casa()), "the next second");
    assert!(
        o.admite([192, 168, 1, 67].into(), AHORA, &casa()),
        "another address"
    );

    // A crowd of addresses in the same second does not reset its count.
    let mut o = Oyente::default();
    let red = vec![Red {
        ip: [10, 0, 0, 1].into(),
        prefijo: 16,
    }];
    let ip: Ipv4Addr = [10, 0, 0, 2].into();
    for _ in 0..MAX_POR_IP {
        assert!(o.admite(ip, AHORA, &red));
    }
    for k in 0..2000u32 {
        o.admite(
            Ipv4Addr::from(u32::from(Ipv4Addr::new(10, 0, 8, 0)) + k),
            AHORA,
            &red,
        );
    }
    assert!(!o.admite(ip, AHORA, &red), "still over its limit");
    assert!(
        o.admite(ip, AHORA + 1, &red),
        "and counted again the next second"
    );
}

#[test]
fn who_is_challenged_and_when() {
    let mut o = Oyente::default();
    let ip: Ipv4Addr = [192, 168, 1, 23].into();
    let a = anuncio(3, "taller");
    assert!(o.toca_retar(&a, ip, 120, AHORA, None), "new");
    assert!(
        !o.toca_retar(&a, ip, 0, AHORA, None),
        "a goodbye from nobody known"
    );
    assert!(
        !o.toca_retar(&a, ip, 120, AHORA, Some(a.huella)),
        "this machine"
    );
    o.probado(probado(&yo_con(3, 1, AHORA, "taller", casa())), ip, AHORA);
    assert_eq!(o.ya(&a.huella).raiz.map(|i| i.huella()), Some(a.huella));
    assert!(
        !o.toca_retar(&a, ip, 120, AHORA + 10, None),
        "proven a moment ago"
    );
    assert!(
        o.toca_retar(&a, ip, 120, AHORA + REVISA, None),
        "proven long ago"
    );
    assert!(
        o.toca_retar(&a, ip, 0, AHORA + 10, None),
        "a goodbye: check at once"
    );
    assert!(
        o.toca_retar(&a, [192, 168, 1, 24].into(), 120, AHORA, None),
        "from elsewhere"
    );

    // An answer missing takes it off; one from elsewhere does not.
    o.fallido(a.huella, [192, 168, 1, 24].into());
    assert_eq!(o.vistos.len(), 1);
    o.fallido(a.huella, ip);
    assert!(o.vistos.is_empty());
    assert_eq!(o.ya(&a.huella), Ya::default());
}

#[test]
fn the_list_is_capped_and_empties_when_they_go_quiet() {
    let mut o = Oyente::default();
    for k in 0..(MAX_MAQUINAS + 6) {
        let s: [u8; 32] = [(k % 251) as u8, (k / 251) as u8, 1, 2]
            .repeat(8)
            .try_into()
            .unwrap();
        let raiz = Identidad::de_semilla(&s);
        let aval = Aval::firmado(&s, Uso::Firma, 1, AHORA, raiz.publica.to_vec());
        o.probado(
            Probado {
                raiz,
                aval,
                nombre: "x".into(),
            },
            [10, 0, 0, k as u8].into(),
            AHORA,
        );
    }
    assert_eq!(o.vistos.len(), MAX_MAQUINAS);
    let a = anuncio(200, "otra");
    assert!(
        !o.toca_retar(&a, [10, 0, 1, 1].into(), 120, AHORA, None),
        "no room"
    );
    o.caduca(AHORA + CADUCA);
    assert_eq!(o.vistos.len(), MAX_MAQUINAS);
    o.caduca(AHORA + CADUCA + 1);
    assert!(o.vistos.is_empty());
    assert!(o.claves.is_empty());
}

#[test]
fn visible_stays_in_the_network_it_was_turned_on_in() {
    let dir = std::env::temp_dir().join(format!("faro-conf-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let f = dir.join("faro");
    assert_eq!(conf(&f), Conf::default(), "off until said");
    let casa = casa();
    let cafe = Red {
        ip: [10, 1, 2, 3].into(),
        prefijo: 16,
    };
    pon_visible(&f, true, Some(casa[0])).unwrap();
    let c = conf(&f);
    assert!(c.visible);
    assert_eq!(c.red.unwrap().texto(), "192.168.1.0/24");
    assert_eq!(anunciables(&c, &casa), casa);
    assert!(anunciables(&c, &[cafe]).is_empty(), "not at the café");
    // Two cards, one at home: only that one announces.
    assert_eq!(anunciables(&c, &[cafe, casa[0]]), casa);
    pon_visible(&f, false, Some(casa[0])).unwrap();
    assert!(anunciables(&conf(&f), &casa).is_empty());
    // Visible needs a network: none is refused, and a file without one
    // reads as hidden instead of announcing anywhere.
    assert!(pon_visible(&f, true, None).is_err());
    std::fs::write(&f, "visible = si\n").unwrap();
    assert!(!conf(&f).visible);
    assert!(anunciables(&conf(&f), &[cafe]).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_list_and_the_known_machines_round_trip() {
    let v = Visto {
        huella: h(6),
        nombre: "eclipse-qemu".into(),
        ip: [10, 0, 2, 15].into(),
        visto: 1000,
        serie: 2,
        revocada: false,
    };
    let r = Visto {
        huella: h(5),
        serie: 1,
        revocada: true,
        ..v.clone()
    };
    assert_eq!(
        lee_cerca(&texto_cerca(&[v.clone(), r.clone()])),
        vec![v.clone(), r]
    );
    // A line of before, without serial.
    let antes = format!("{}\teclipse-qemu\t10.0.2.15\t1000\n", h(6).codigo());
    assert_eq!(
        lee_cerca(&antes),
        vec![Visto {
            serie: 0,
            ..v.clone()
        }]
    );

    let dir = std::env::temp_dir().join(format!("faro-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cerca_f = dir.join("cerca");
    escribe_atomico(&cerca_f, &texto_cerca(std::slice::from_ref(&v))).unwrap();
    assert_eq!(cerca(&cerca_f, 1000 + CADUCA), vec![v.clone()]);
    assert!(cerca(&cerca_f, 1001 + CADUCA).is_empty(), "too old");

    let con = dir.join("conocidas");
    // A line of the Ed25519 keys of before names nobody and stays.
    let viejo = "ECLIPSE1:AAAA eclipse-qemu\n";
    std::fs::write(&con, viejo).unwrap();
    assert!(conocidas(&con).is_empty());
    assert!(alterna_conocida(&con, &v).unwrap());
    assert_eq!(conocidas(&con), vec![(v.huella, "eclipse-qemu".into())]);
    // Another key under a known name is flagged; the known one is not.
    let b = Visto {
        huella: h(7),
        nombre: "ECLIPSE-QEMU".into(),
        ..v.clone()
    };
    assert!(suplanta(&b, &conocidas(&con)));
    assert!(!suplanta(&v, &conocidas(&con)));
    assert!(!alterna_conocida(&con, &v).unwrap());
    assert!(conocidas(&con).is_empty());
    assert!(std::fs::read_to_string(&con).unwrap().contains(viejo));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_name_is_only_what_a_label_can_carry() {
    assert_eq!(nombre_limpio("mi máquina\t1"), "mimquina1");
    assert_eq!(nombre_limpio(""), "eclipse");
    assert_eq!(nombre_limpio(&"a".repeat(99)).len(), 63);
}

#[test]
fn a_network_is_its_address_and_prefix() {
    let r = Red::de_texto("192.168.1.77/24").unwrap();
    assert!(r.contiene([192, 168, 1, 1].into()) && !r.contiene([192, 168, 0, 1].into()));
    assert!(r.misma(&Red {
        ip: [192, 168, 1, 5].into(),
        prefijo: 24
    }));
    assert!(!r.misma(&Red {
        ip: [192, 168, 1, 5].into(),
        prefijo: 16
    }));
    assert!(Red::de_texto("1.2.3.4/33").is_none());
    assert!(Red {
        ip: [1, 2, 3, 4].into(),
        prefijo: 0
    }
    .contiene([9, 9, 9, 9].into()));
}

#[test]
fn names_point_only_backwards_and_stay_short() {
    // A pointer forward, to bytes not read yet: refused.
    let adelante = [0xc0u8, 2, 1, b'a', 0];
    assert_eq!(lee_nombre(&adelante, &mut 0), None);
    // Backwards is fine.
    let atras = [1u8, b'a', 0, 0xc0, 0];
    let mut pos = 3;
    assert_eq!(lee_nombre(&atras, &mut pos), Some(vec!["a".to_string()]));
    assert_eq!(pos, 5);
    // Longer than 255 bytes in all: refused.
    let mut largo = Vec::new();
    for _ in 0..5 {
        largo.push(60u8);
        largo.extend([b'x'; 60]);
    }
    largo.push(0);
    assert_eq!(lee_nombre(&largo, &mut 0), None);
    // Label lengths 0x40 and 0x80 are reserved.
    assert_eq!(lee_nombre(&[0x41u8, b'a', 0], &mut 0), None);
}

#[test]
fn one_address_cannot_fill_the_list() {
    let mut o = Oyente::default();
    let ip: Ipv4Addr = [192, 168, 1, 66].into();
    for k in 0..(MAX_POR_DIRECCION as u8 + 3) {
        o.probado(probado(&yo_con(40 + k, 1, AHORA, "x", casa())), ip, AHORA);
    }
    assert_eq!(o.vistos.len(), MAX_POR_DIRECCION);
    assert!(
        !o.toca_retar(&anuncio(90, "y"), ip, 120, AHORA, None),
        "that address is full"
    );
    assert!(
        o.toca_retar(
            &anuncio(90, "y"),
            [192, 168, 1, 67].into(),
            120,
            AHORA,
            None
        ),
        "another is not"
    );
    // A known machine gets in even then.
    o.fijas.insert(h(91));
    assert!(o.toca_retar(&anuncio(91, "z"), ip, 120, AHORA, None));
}

#[test]
fn goodbyes_do_not_set_off_a_stream_of_challenges() {
    let mut o = Oyente::default();
    let ip: Ipv4Addr = [192, 168, 1, 23].into();
    let a = anuncio(3, "taller");
    o.probado(probado(&yo_con(3, 1, AHORA, "taller", casa())), ip, AHORA);
    assert!(
        !o.toca_retar(&a, ip, 0, AHORA + 1, None),
        "proven a second ago"
    );
    assert!(o.toca_retar(&a, ip, 0, AHORA + ESPERA_ADIOS, None));
}

#[test]
fn a_known_machine_keeps_its_serial_when_strangers_fill_the_memory() {
    let mut o = Oyente::default();
    for k in 0..MAX_RECUERDO as u32 {
        let mut b = [0u8; 48];
        b[..4].copy_from_slice(&k.to_be_bytes());
        o.series.insert(Huella(b), 1);
    }
    let conocida = yo_con(3, 5, AHORA, "taller", casa());
    o.fijas.insert(conocida.raiz.huella());
    assert!(o.probado(probado(&conocida), [192, 168, 1, 23].into(), AHORA));
    assert_eq!(o.series.len(), MAX_RECUERDO);
    assert_eq!(o.series[&conocida.raiz.huella()], 5);
    // And a stranger still gets a place, in place of another stranger.
    let otra = yo_con(4, 7, AHORA, "otra", casa());
    assert!(o.probado(probado(&otra), [192, 168, 1, 24].into(), AHORA));
    assert_eq!(o.series[&otra.raiz.huella()], 7);
    assert_eq!(o.series[&conocida.raiz.huella()], 5);
}

#[test]
fn a_slow_peer_cannot_hold_a_challenge() {
    use std::net::TcpListener;
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let puerto = l.local_addr().unwrap().port();
    let lento = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        // A byte every second, for longer than the deadline.
        for _ in 0..12 {
            if s.write_all(b"E").is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(900));
        }
    });
    let t = Instant::now();
    assert_eq!(
        reta([127, 0, 0, 1].into(), puerto, h(3), &Ya::default()),
        None
    );
    assert!(
        t.elapsed() < 2 * ESPERA + Duration::from_secs(1),
        "{:?}",
        t.elapsed()
    );
    lento.join().unwrap();
}
