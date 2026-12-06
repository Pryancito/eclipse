use super::*;

const AHORA: u64 = 1_800_000_000;

fn firmado(sem: u8, nombre: &str, ip: [u8; 4], t: u64) -> (Anuncio, [u8; 64]) {
    firmado_como(sem, nombre, ip, t, false)
}

fn firmado_como(sem: u8, nombre: &str, ip: [u8; 4], t: u64, adios: bool) -> (Anuncio, [u8; 64]) {
    let s = [sem; 32];
    let a = Anuncio {
        id: Identidad::de_semilla(&s),
        nombre: nombre.into(),
        ip: ip.into(),
        t,
    };
    let f = identidad::firma(&s, &a.mensaje(adios));
    (a, f)
}

fn casa() -> Vec<Red> {
    vec![Red {
        ip: [192, 168, 1, 10].into(),
        prefijo: 24,
    }]
}

#[test]
fn an_announcement_reads_back_only_when_its_signature_holds() {
    let (a, f) = firmado(3, "taller-rtx", [192, 168, 1, 23], AHORA);
    let p = paquete_anuncio(&a, &f, 120);
    assert!(p.len() < 512, "one small datagram: {}", p.len());
    let l = lee(&p).unwrap();
    assert!(!l.pregunta);
    assert_eq!(l.anuncios, vec![(a.clone(), 120)]);

    // Another address, name, time or key under the same signature: dropped.
    for otro in [
        Anuncio { ip: [10, 0, 0, 9].into(), ..a.clone() },
        Anuncio { nombre: "otra".into(), ..a.clone() },
        Anuncio { t: AHORA + 1, ..a.clone() },
        Anuncio { id: Identidad::de_semilla(&[4; 32]), ..a.clone() },
    ] {
        assert!(lee(&paquete_anuncio(&otro, &f, 120)).unwrap().anuncios.is_empty());
    }
    // A goodbye carries its TTL of 0, and says so under the signature: an
    // announcement replayed with its TTL set to 0 is dropped.
    assert!(lee(&paquete_anuncio(&a, &f, 0)).unwrap().anuncios.is_empty());
    let (_, adios) = firmado_como(3, "taller-rtx", [192, 168, 1, 23], AHORA, true);
    assert_eq!(lee(&paquete_anuncio(&a, &adios, 0)).unwrap().anuncios, vec![(a.clone(), 0)]);
    assert!(lee(&paquete_anuncio(&a, &adios, 120)).unwrap().anuncios.is_empty());
}

#[test]
fn only_a_few_signatures_are_checked_per_packet() {
    // One packet with ten valid TXT records: four are checked.
    let mut p = vec![0, 0, 0x84, 0, 0, 0, 0, 10, 0, 0, 0, 0];
    for k in 0..10u8 {
        let (a, f) = firmado(20 + k, "x", [192, 168, 1, 30 + k], AHORA);
        let una = paquete_anuncio(&a, &f, 120);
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
    let (a, f) = firmado(5, "portatil", [192, 168, 1, 41], AHORA);
    let plano = paquete_anuncio(&a, &f, 120);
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
fn a_replay_an_old_time_or_another_address_is_refused() {
    let mut o = Oyente::default();
    let ip: Ipv4Addr = [192, 168, 1, 23].into();
    let (a, _) = firmado(3, "taller", ip.octets(), AHORA);
    assert!(o.oye(a.clone(), 120, ip, AHORA, None));
    assert!(!o.oye(a.clone(), 120, ip, AHORA + 5, None), "the same packet again");
    let (b, _) = firmado(3, "taller", ip.octets(), AHORA + 30);
    assert!(o.oye(b, 120, ip, AHORA + 30, None), "the next one");
    let (c, _) = firmado(3, "taller", ip.octets(), AHORA + 10);
    assert!(!o.oye(c, 120, ip, AHORA + 40, None), "older than the last");

    let (d, _) = firmado(4, "lejos", ip.octets(), AHORA - VENTANA - 1);
    assert!(!o.oye(d, 120, ip, AHORA, None), "signed too long ago");
    let (e, _) = firmado(5, "otra-ip", [192, 168, 1, 99], AHORA);
    assert!(!o.oye(e, 120, ip, AHORA, None), "signed for another address");
    let (yo, _) = firmado(6, "yo", ip.octets(), AHORA);
    assert!(!o.oye(yo.clone(), 120, ip, AHORA, Some(yo.id)), "this machine");
    assert_eq!(o.vistos.len(), 1);

    // A crowd of fresh keys saying goodbye does not make it forget the
    // last time: the first announcement replayed is still refused.
    let mut o2 = Oyente::default();
    assert!(o2.oye(a.clone(), 120, ip, AHORA, None));
    for k in 0..(MAX_RECUERDO + 50) as u32 {
        let s = [k.to_le_bytes(), [9; 4], [9; 4], [9; 4], [9; 4], [9; 4], [9; 4], [9; 4]].concat();
        let otro = Anuncio { id: Identidad::de_semilla(&s.try_into().unwrap()), nombre: "x".into(), ip, t: AHORA };
        o2.oye(otro, 0, ip, AHORA, None);
    }
    o2.caduca(AHORA + CADUCA + 1);
    assert!(!o2.oye(a.clone(), 120, ip, AHORA + CADUCA + 1, None), "replayed after the crowd");

    // A goodbye in the same second takes it off the list.
    let (g, _) = firmado(3, "taller", ip.octets(), AHORA + 30);
    assert!(o.oye(g, 0, ip, AHORA + 30, None));
    assert!(o.vistos.is_empty());
}

#[test]
fn the_list_is_capped() {
    let mut o = Oyente::default();
    for k in 0..(MAX_MAQUINAS + 10) {
        let ip = Ipv4Addr::from(u32::from(Ipv4Addr::new(10, 0, 0, 0)) + k as u32);
        let s = [(k % 251) as u8, (k / 251) as u8, 1, 2].repeat(8);
        let id = Identidad::de_semilla(&s.try_into().unwrap());
        let a = Anuncio { id, nombre: "x".into(), ip, t: AHORA };
        o.oye(a, 120, ip, AHORA, None);
    }
    assert_eq!(o.vistos.len(), MAX_MAQUINAS);
    o.caduca(AHORA + CADUCA + 1);
    assert!(o.vistos.is_empty(), "and it empties when they go quiet");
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
    // Visible needs a network: none is refused, and a file from before
    // the network was kept reads as hidden instead of announcing anywhere.
    assert!(pon_visible(&f, true, None).is_err());
    std::fs::write(&f, "visible = si\n").unwrap();
    assert!(!conf(&f).visible);
    assert!(anunciables(&conf(&f), &[cafe]).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_list_and_the_known_machines_round_trip() {
    let (a, _) = firmado(6, "eclipse-qemu", [10, 0, 2, 15], AHORA);
    let v = vec![Visto { anuncio: a.clone(), visto: 1000 }];
    assert_eq!(lee_cerca(&texto_cerca(&v)), v);

    let dir = std::env::temp_dir().join(format!("faro-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cerca_f = dir.join("cerca");
    escribe_atomico(&cerca_f, &texto_cerca(&v)).unwrap();
    assert_eq!(cerca(&cerca_f, 1000 + CADUCA), v);
    assert!(cerca(&cerca_f, 1001 + CADUCA).is_empty(), "too old");

    let con = dir.join("conocidas");
    assert!(alterna_conocida(&con, &a).unwrap());
    assert_eq!(conocidas(&con), vec![(a.id, "eclipse-qemu".into())]);
    // Another key under a known name is flagged; the known one is not.
    let (b, _) = firmado(7, "ECLIPSE-QEMU", [10, 0, 2, 16], AHORA);
    assert!(suplanta(&b, &conocidas(&con)));
    assert!(!suplanta(&a, &conocidas(&con)));
    assert!(!alterna_conocida(&con, &a).unwrap());
    assert!(conocidas(&con).is_empty());

    // A file written before the check bytes keeps its machines.
    let viejo = format!("ECLIPSE:{} eclipse-qemu\n", identidad::base32(&a.id.publica));
    std::fs::write(&con, viejo).unwrap();
    assert_eq!(conocidas(&con), vec![(a.id, "eclipse-qemu".into())]);
    assert!(suplanta(&b, &conocidas(&con)));
    assert!(!alterna_conocida(&con, &a).unwrap(), "and unmarks it");
    assert!(conocidas(&con).is_empty());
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
