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

#[test]
fn an_announcement_is_one_small_datagram_and_reads_back() {
    let a = anuncio(3, "taller-rtx");
    let p = paquete_anuncio(&a, 120);
    assert!(p.len() < 512, "one small datagram: {}", p.len());
    let l = lee(&p).unwrap();
    assert!(!l.pregunta);
    assert_eq!(l.anuncios, vec![(a.clone(), 120)]);
    assert_eq!(lee(&paquete_anuncio(&a, 0)).unwrap().anuncios[0].1, 0, "a goodbye");
    // A name no label can carry, or no port: not an announcement.
    let mala = Anuncio { nombre: "mi máquina".into(), ..a.clone() };
    assert!(lee(&paquete_anuncio(&mala, 120)).unwrap().anuncios.is_empty());
    let sin = Anuncio { puerto: 0, ..a.clone() };
    assert!(lee(&paquete_anuncio(&sin, 120)).unwrap().anuncios.is_empty());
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
    let s = [9u8; 32];
    let id = Identidad::de_semilla(&s);
    let (de, para): (Ipv4Addr, Ipv4Addr) = ([192, 168, 1, 23].into(), [192, 168, 1, 10].into());
    let reto = [0x42; 32];
    let r = responde(&s, "taller", &reto, true, de, para);
    assert!(r.len() < 8000, "{}", r.len());
    let ok = comprueba(&mut &r[..], id.huella(), None, &reto, de, para);
    assert_eq!(ok, Some((id.clone(), "taller".into())));

    // Another fingerprint, challenge or pair of addresses: not proven.
    assert!(comprueba(&mut &r[..], h(8), None, &reto, de, para).is_none());
    assert!(comprueba(&mut &r[..], id.huella(), None, &[0x43; 32], de, para).is_none());
    assert!(comprueba(&mut &r[..], id.huella(), None, &reto, para, de).is_none());
    assert!(comprueba(&mut &r[..], id.huella(), None, &reto, de, [192, 168, 1, 99].into()).is_none());
    // Any byte changed: not proven.
    for i in [6, 20, 3000, r.len() - 1] {
        let mut m = r.clone();
        m[i] ^= 1;
        assert!(comprueba(&mut &m[..], id.huella(), None, &reto, de, para).is_none(), "{i}");
    }
    // Cut short: not proven.
    assert!(comprueba(&mut &r[..r.len() - 1], id.huella(), None, &reto, de, para).is_none());

    // Without the key, only the key already held can prove it.
    let sin = responde(&s, "taller", &reto, false, de, para);
    assert!(sin.len() < r.len() - 2000);
    assert!(comprueba(&mut &sin[..], id.huella(), None, &reto, de, para).is_none());
    assert_eq!(comprueba(&mut &sin[..], id.huella(), Some(&id), &reto, de, para), Some((id.clone(), "taller".into())));
    let otra = Identidad::de_semilla(&[10; 32]);
    assert!(comprueba(&mut &sin[..], id.huella(), Some(&otra), &reto, de, para).is_none());

    // The challenge itself.
    let p: [u8; 37] = pide(&reto, true).try_into().unwrap();
    assert_eq!(lee_pide(&p), Some((reto, true)));
    let mut q = p;
    q[36] = 7;
    assert_eq!(lee_pide(&q), None);
}

#[test]
fn a_challenge_over_tcp_is_answered_only_when_visible_and_in_the_network() {
    let s = [11u8; 32];
    let id = Identidad::de_semilla(&s);
    let lo = vec![Red { ip: [127, 0, 0, 1].into(), prefijo: 8 }];
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let puerto = l.local_addr().unwrap().port();
    let visible: Respondo = Some((s, "taller".into(), lo.clone()));
    let estados: Vec<Respondo> = vec![
        visible.clone(),
        None,
        Some((s, "taller".into(), casa())),
        visible.clone(),
        visible.clone(),
        visible.clone(),
        visible,
    ];
    let n = estados.len();
    let servidor = std::thread::spawn(move || {
        let mut cupo = Cupo::default();
        for (st, yo) in l.incoming().take(n).zip(estados) {
            let _ = atiende(&mut st.unwrap(), &yo, &mut cupo);
        }
    });
    let ip: Ipv4Addr = [127, 0, 0, 1].into();
    let taller = Some((id.clone(), "taller".to_string()));
    assert_eq!(reta(ip, puerto, id.huella(), None), taller);
    assert_eq!(reta(ip, puerto, id.huella(), None), None, "not visible");
    assert_eq!(reta(ip, puerto, id.huella(), None), None, "visible in another network");
    // The key held is not sent again.
    assert_eq!(reta(ip, puerto, id.huella(), Some(&id)), taller);
    assert_eq!(reta(ip, puerto, h(12), None), None, "not the machine announced");
    assert_eq!(reta(ip, puerto, id.huella(), None), taller);
    // Four answers to one address in ten seconds.
    assert_eq!(reta(ip, puerto, id.huella(), None), None, "too often");
    servidor.join().unwrap();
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
fn nothing_is_taken_from_beyond_this_machines_networks() {
    let mut o = Oyente::default();
    assert!(o.admite([192, 168, 1, 23].into(), AHORA, &casa()));
    assert!(!o.admite([8, 8, 8, 8].into(), AHORA, &casa()), "the internet");
    assert!(!o.admite([192, 168, 2, 23].into(), AHORA, &casa()), "the next subnet");
    assert!(!o.admite([192, 168, 1, 23].into(), AHORA, &[]), "no network at all");
}

#[test]
fn one_address_gets_a_few_packets_a_second() {
    let mut o = Oyente::default();
    let ip: Ipv4Addr = [192, 168, 1, 66].into();
    let n = (0..50).filter(|_| o.admite(ip, AHORA, &casa())).count();
    assert_eq!(n, MAX_POR_IP as usize);
    assert!(o.admite(ip, AHORA + 1, &casa()), "the next second");
    assert!(o.admite([192, 168, 1, 67].into(), AHORA, &casa()), "another address");

    // A crowd of addresses in the same second does not reset its count.
    let mut o = Oyente::default();
    let red = vec![Red { ip: [10, 0, 0, 1].into(), prefijo: 16 }];
    let ip: Ipv4Addr = [10, 0, 0, 2].into();
    for _ in 0..MAX_POR_IP {
        assert!(o.admite(ip, AHORA, &red));
    }
    for k in 0..2000u32 {
        o.admite(Ipv4Addr::from(u32::from(Ipv4Addr::new(10, 0, 8, 0)) + k), AHORA, &red);
    }
    assert!(!o.admite(ip, AHORA, &red), "still over its limit");
    assert!(o.admite(ip, AHORA + 1, &red), "and counted again the next second");
}

#[test]
fn who_is_challenged_and_when() {
    let mut o = Oyente::default();
    let ip: Ipv4Addr = [192, 168, 1, 23].into();
    let a = anuncio(3, "taller");
    assert!(o.toca_retar(&a, ip, 120, AHORA, None), "new");
    assert!(!o.toca_retar(&a, ip, 0, AHORA, None), "a goodbye from nobody known");
    assert!(!o.toca_retar(&a, ip, 120, AHORA, Some(a.huella)), "this machine");
    o.probado(Identidad::de_semilla(&[3; 32]), "taller".into(), ip, AHORA);
    assert_eq!(o.clave(&a.huella).map(|i| i.huella()), Some(a.huella));
    assert!(!o.toca_retar(&a, ip, 120, AHORA + 10, None), "proven a moment ago");
    assert!(o.toca_retar(&a, ip, 120, AHORA + REVISA, None), "proven long ago");
    assert!(o.toca_retar(&a, ip, 0, AHORA + 10, None), "a goodbye: check at once");
    assert!(o.toca_retar(&a, [192, 168, 1, 24].into(), 120, AHORA, None), "from elsewhere");

    // An answer missing takes it off; one from elsewhere does not.
    o.fallido(a.huella, [192, 168, 1, 24].into());
    assert_eq!(o.vistos.len(), 1);
    o.fallido(a.huella, ip);
    assert!(o.vistos.is_empty());
    assert!(o.clave(&a.huella).is_none());
}

#[test]
fn the_list_is_capped_and_empties_when_they_go_quiet() {
    let mut o = Oyente::default();
    for k in 0..(MAX_MAQUINAS + 6) {
        let s = [(k % 251) as u8, (k / 251) as u8, 1, 2].repeat(8);
        let id = Identidad::de_semilla(&s.try_into().unwrap());
        o.probado(id, "x".into(), [10, 0, 0, k as u8].into(), AHORA);
    }
    assert_eq!(o.vistos.len(), MAX_MAQUINAS);
    let a = anuncio(200, "otra");
    assert!(!o.toca_retar(&a, [10, 0, 1, 1].into(), 120, AHORA, None), "no room");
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
    let cafe = Red { ip: [10, 1, 2, 3].into(), prefijo: 16 };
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
    let v = Visto { huella: h(6), nombre: "eclipse-qemu".into(), ip: [10, 0, 2, 15].into(), visto: 1000 };
    assert_eq!(lee_cerca(&texto_cerca(std::slice::from_ref(&v))), vec![v.clone()]);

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
    let b = Visto { huella: h(7), nombre: "ECLIPSE-QEMU".into(), ..v.clone() };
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
    assert!(r.misma(&Red { ip: [192, 168, 1, 5].into(), prefijo: 24 }));
    assert!(!r.misma(&Red { ip: [192, 168, 1, 5].into(), prefijo: 16 }));
    assert!(Red::de_texto("1.2.3.4/33").is_none());
    assert!(Red { ip: [1, 2, 3, 4].into(), prefijo: 0 }.contiene([9, 9, 9, 9].into()));
}
