use super::*;
use crate::faro::Visto;

fn carpeta(n: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("eshell-{n}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn what_is_opened_reads_back_and_term_is_only_a_name() {
    for a in [
        Abre {
            pantalla: false,
            orden: None,
            filas: 40,
            columnas: 120,
            term: "xterm-256color".into(),
        },
        Abre {
            pantalla: false,
            orden: Some("df -h /".into()),
            filas: 24,
            columnas: 80,
            term: "".into(),
        },
    ] {
        assert_eq!(Abre::de(&a.bytes()), Some(a));
    }
    let malo = Abre {
        pantalla: false,
        orden: None,
        filas: 1,
        columnas: 1,
        term: "x\nLD_PRELOAD=/tmp/a".into(),
    };
    assert_eq!(Abre::de(&malo.bytes()), None);
    assert_eq!(
        Abre::de(&[0, 0, 1, 0, 1, 0, b'x']),
        None,
        "a terminal with a command after it"
    );
    assert_eq!(Abre::de(&[7, 0, 1, 0, 1, 0]), None);
    assert_eq!(Abre::de(&[]), None);
}

#[test]
fn only_known_machines_marked_may_come_in_and_the_mark_toggles() {
    let d = carpeta("listas");
    let (conocidas, entran_f) = (d.join("conocidas"), d.join("entran"));
    let h = Identidad::de_semilla(&[4; 32]).huella();
    assert_eq!(admitida(&h, &conocidas, &entran_f), Some(No::Desconocida));
    std::fs::write(&conocidas, format!("{} taller\n", h.codigo())).unwrap();
    assert_eq!(admitida(&h, &conocidas, &entran_f), Some(No::NoEntra));
    assert!(alterna_entra(&entran_f, &h, "taller").unwrap());
    assert_eq!(admitida(&h, &conocidas, &entran_f), None);
    assert!(!alterna_entra(&entran_f, &h, "taller").unwrap());
    assert_eq!(admitida(&h, &conocidas, &entran_f), Some(No::NoEntra));
    // Marked but forgotten as known: out.
    alterna_entra(&entran_f, &h, "taller").unwrap();
    std::fs::write(&conocidas, "").unwrap();
    assert_eq!(admitida(&h, &conocidas, &entran_f), Some(No::Desconocida));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_client_goes_only_to_known_machines_the_beacon_proved() {
    let h = Identidad::de_semilla(&[4; 32]).huella();
    let v = |nombre: &str, revocada| Visto {
        huella: h,
        nombre: nombre.into(),
        ip: [192, 168, 1, 23].into(),
        visto: 0,
        serie: 3,
        revocada,
    };
    let cerca = [v("taller", false)];
    assert!(busca("taller", &cerca, &[])
        .unwrap_err()
        .contains("no es una máquina conocida"));
    let conocidas = [(h, "taller".to_string())];
    assert_eq!(
        busca("taller", &cerca, &conocidas).unwrap().ip,
        Ipv4Addr::new(192, 168, 1, 23)
    );
    assert!(busca("192.168.1.23", &cerca, &conocidas).is_ok());
    assert!(busca("otra", &cerca, &conocidas)
        .unwrap_err()
        .contains("no está en la red"));
    assert!(busca("taller", &[v("taller", true)], &conocidas)
        .unwrap_err()
        .contains("revocada"));
}

#[test]
fn the_record_reads_back_and_cannot_be_split_by_what_it_carries() {
    let l = linea_registro(
        5,
        "entra",
        "taller",
        None,
        "10.0.0.2".parse().unwrap(),
        "orden: a\tb\nc",
    );
    let s = lee_registro(&l);
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].resto, "orden: a b c");
    assert_eq!(s[0].que, "entra");
}

/// Both ends over TCP on loopback, with real key folders: the server's
/// `atiende` and a client speaking the protocol by hand.
pub(super) struct Prueba {
    pub(super) dir_a: PathBuf,
    pub(super) dir_b: PathBuf,
    pub(super) rutas: Rutas,
}

impl Prueba {
    pub(super) fn new(n: &str) -> Prueba {
        let base = carpeta(n);
        let (dir_a, dir_b) = (base.join("a"), base.join("b"));
        let ahora = faro::ahora();
        llaves::prepara(&dir_a, ahora).unwrap();
        llaves::prepara(&dir_b, ahora).unwrap();
        let rutas = Rutas {
            conocidas: base.join("conocidas"),
            entran: base.join("entran"),
            registro: base.join("eshell.log"),
            sesiones: base.join("sesiones"),
            wayland: base.join("run-user"),
            programa: None,
        };
        std::fs::create_dir_all(&rutas.sesiones).unwrap();
        Prueba {
            dir_a,
            dir_b,
            rutas,
        }
    }

    pub(super) fn a(&self) -> Mias {
        Mias::de(&self.dir_a).unwrap().unwrap()
    }

    pub(super) fn conoce_y_deja(&self, conoce: bool, deja: bool) {
        let h = self.a().huella();
        if conoce {
            std::fs::write(&self.rutas.conocidas, format!("{} portatil\n", h.codigo())).unwrap();
        }
        if deja {
            alterna_entra(&self.rutas.entran, &h, "portatil").unwrap();
        }
    }

    /// Starts the server on one connection; returns the client's socket and
    /// channel after asking for `abre`, and the answer.
    fn abre(
        &self,
        abre: &Abre,
    ) -> (
        TcpStream,
        Envia,
        Recibe,
        Vec<u8>,
        std::thread::JoinHandle<()>,
    ) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let puerto = l.local_addr().unwrap().port();
        let (dir_b, rutas) = (self.dir_b.clone(), self.rutas.clone());
        let servidor = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let cuenta = Mutex::new(Cuenta::default());
            let saludos = Mutex::new(Saludos::default());
            atiende(s, &dir_b, &cuenta, &saludos, 1, &rutas);
        });
        let s = TcpStream::connect(("127.0.0.1", puerto)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let b = Mias::de(&self.dir_b).unwrap().unwrap();
        let hecho = saluda(
            &mut &s,
            &self.a(),
            &b.huella(),
            faro::ahora(),
            &HashMap::new(),
            &mut Urandom,
        )
        .unwrap();
        let (mut e, mut r) = hecho.canal.parte();
        e.envia(&mut &s, Tipo::Abre, &abre.bytes()).unwrap();
        let (t, resp) = r.recibe(&mut &s).unwrap();
        assert_eq!(t, Tipo::Respuesta);
        (s, e, r, resp, servidor)
    }

    fn registro(&self) -> Vec<Suceso> {
        lee_registro(&std::fs::read_to_string(&self.rutas.registro).unwrap_or_default())
    }
}

fn orden(o: &str) -> Abre {
    Abre {
        pantalla: false,
        orden: Some(o.into()),
        filas: 24,
        columnas: 80,
        term: "dumb".into(),
    }
}

/// Reads until the end: what came out, what came on stderr, the code.
fn hasta_el_fin(s: &TcpStream, r: &mut Recibe) -> (Vec<u8>, Vec<u8>, Option<i32>) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    loop {
        match r.recibe(&mut &*s) {
            Ok((Tipo::Datos, d)) => out.extend(d),
            Ok((Tipo::Error, d)) => err.extend(d),
            Ok((Tipo::Fin, d)) => {
                return (out, err, Some(i32::from_be_bytes(d.try_into().unwrap())))
            }
            Ok(_) => {}
            Err(_) => return (out, err, None),
        }
    }
}

#[test]
fn a_known_machine_marked_runs_a_command_and_gets_its_output_and_code() {
    let p = Prueba::new("orden");
    p.conoce_y_deja(true, true);
    let (s, mut e, mut r, resp, servidor) =
        p.abre(&orden("read x; echo \"hola $x\"; echo mal >&2; exit 3"));
    assert_eq!(resp, [0]);
    e.envia(&mut &s, Tipo::Datos, b"mundo\n").unwrap();
    e.envia(&mut &s, Tipo::Fin, &[]).unwrap();
    let (out, err, codigo) = hasta_el_fin(&s, &mut r);
    servidor.join().unwrap();
    assert_eq!(String::from_utf8_lossy(&out), "hola mundo\n");
    assert_eq!(String::from_utf8_lossy(&err), "mal\n");
    assert_eq!(codigo, Some(3));
    let q: Vec<String> = p.registro().iter().map(|x| x.que.clone()).collect();
    assert_eq!(q, ["entra", "sale"]);
    assert!(
        std::fs::read_dir(&p.rutas.sesiones)
            .unwrap()
            .next()
            .is_none(),
        "the session's file is gone"
    );
}

#[test]
fn unknown_or_unmarked_machines_are_told_no_and_recorded() {
    for (conoce, deja, no) in [(false, false, No::Desconocida), (true, false, No::NoEntra)] {
        let p = Prueba::new(&format!("no-{}", no as u8));
        p.conoce_y_deja(conoce, deja);
        let (_s, _e, _r, resp, servidor) = p.abre(&orden("true"));
        servidor.join().unwrap();
        assert_eq!(resp, [no as u8]);
        let reg = p.registro();
        assert_eq!(reg.len(), 1);
        assert_eq!(reg[0].que, "rechazada");
    }
}

#[test]
fn taking_the_mark_off_cuts_the_session_at_once() {
    let p = Prueba::new("corta");
    p.conoce_y_deja(true, true);
    let (s, _e, mut r, resp, servidor) = p.abre(&orden("sleep 30"));
    assert_eq!(resp, [0]);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        std::fs::read_dir(&p.rutas.sesiones).unwrap().count(),
        1,
        "the session is listed"
    );
    let t = Instant::now();
    alterna_entra(&p.rutas.entran, &p.a().huella(), "portatil").unwrap();
    let (_, _, _) = hasta_el_fin(&s, &mut r);
    servidor.join().unwrap();
    assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
    let reg = p.registro();
    assert_eq!(reg.last().unwrap().que, "cortada");
    assert!(reg.last().unwrap().resto.contains("sin «puede entrar»"));
}

#[test]
fn a_terminal_opens_on_a_pty() {
    let p = Prueba::new("pty");
    p.conoce_y_deja(true, true);
    let abre = Abre {
        pantalla: false,
        orden: None,
        filas: 30,
        columnas: 100,
        term: "dumb".into(),
    };
    let (s, mut e, mut r, resp, servidor) = p.abre(&abre);
    if resp != [0] {
        // No pty in this sandbox: said, not hidden.
        servidor.join().unwrap();
        eprintln!("no pty here: {resp:?}");
        return;
    }
    e.envia(&mut &s, Tipo::Datos, b"stty size; exit 4\n")
        .unwrap();
    let (out, _, codigo) = hasta_el_fin(&s, &mut r);
    servidor.join().unwrap();
    assert!(
        String::from_utf8_lossy(&out).contains("30 100"),
        "{}",
        String::from_utf8_lossy(&out)
    );
    assert_eq!(codigo, Some(4));
}

#[test]
fn a_name_is_the_owners_label_first_and_never_an_unknown_ones() {
    let (a, b, x) = (
        Identidad::de_semilla(&[4; 32]).huella(),
        Identidad::de_semilla(&[5; 32]).huella(),
        Identidad::de_semilla(&[6; 32]).huella(),
    );
    let v = |h: Huella, nombre: &str, ip: [u8; 4]| Visto {
        huella: h,
        nombre: nombre.into(),
        ip: ip.into(),
        visto: 0,
        serie: 3,
        revocada: false,
    };
    // B announces A's name; an unknown X does too and sorts first.
    let cerca = [
        v(x, "taller", [10, 0, 0, 9]),
        v(a, "taller", [10, 0, 0, 1]),
        v(b, "taller", [10, 0, 0, 2]),
    ];
    let conocidas = [(a, "taller".to_string()), (b, "portatil".to_string())];
    let d = busca("Taller", &cerca, &conocidas).unwrap();
    assert_eq!((d.huella, d.nombre.as_str()), (a, "taller"));
    assert_eq!(busca("portatil", &cerca, &conocidas).unwrap().huella, b);
    // Two known ones answering to a name nobody labelled: said, not guessed.
    let conocidas = [(a, "uno".to_string()), (b, "dos".to_string())];
    assert!(busca("taller", &cerca, &conocidas)
        .unwrap_err()
        .contains("más de una"));
    assert!(busca("10.0.0.9", &cerca, &conocidas)
        .unwrap_err()
        .contains("no es una máquina conocida"));
}

#[test]
fn tilde_dot_after_enter_cuts_and_nowhere_else() {
    let mut e = Escape::default();
    assert!(!e.corta(b"ls ~.\r"));
    assert!(e.corta(b"~."));
    let mut e = Escape::default();
    assert!(!e.corta(b"echo\r~"));
    assert!(e.corta(b"."));
}

#[test]
fn the_record_takes_no_control_character() {
    let l = linea_registro(
        5,
        "entra",
        "taller",
        None,
        "10.0.0.2".parse().unwrap(),
        "orden: \x1b]0;x\x07\rrm",
    );
    assert!(
        !l.trim_end_matches('\n')
            .chars()
            .any(|c| c.is_control() && c != '\t'),
        "{l:?}"
    );
}

#[test]
fn the_cut_works_while_the_child_does_not_read_its_input() {
    let p = Prueba::new("atasco");
    p.conoce_y_deja(true, true);
    let (s, mut e, mut r, resp, servidor) = p.abre(&orden("sleep 60"));
    assert_eq!(resp, [0]);
    // More than a pipe holds: the server's writer blocks on it.
    let bloque = vec![b'x'; MAX_DATOS];
    for _ in 0..12 {
        e.envia(&mut &s, Tipo::Datos, &bloque).unwrap();
    }
    std::thread::sleep(Duration::from_millis(500));
    let t = Instant::now();
    alterna_entra(&p.rutas.entran, &p.a().huella(), "portatil").unwrap();
    let _ = hasta_el_fin(&s, &mut r);
    servidor.join().unwrap();
    assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
    assert_eq!(p.registro().last().unwrap().que, "cortada");
    assert!(std::fs::read_dir(&p.rutas.sesiones)
        .unwrap()
        .next()
        .is_none());
}

/// `eshell --wayland` whole: two compositors with no screen (labwc's
/// headless backend), the server running the real `lunarpanel
/// --eshell-pantalla` inside one, the viewer's window in the other, and
/// that one captured to see the window is there. Skipped, and said, without
/// labwc or a built lunarpanel.
#[test]
fn the_screen_of_one_compositor_shows_in_a_window_of_another() {
    use super::super::pantalla::{self, tests::Labwc};
    let lunarpanel = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/debug/lunarpanel");
    if !pantalla::tests::hay_labwc() || !lunarpanel.exists() {
        eprintln!("SALTADA: hacen falta labwc y target/debug/lunarpanel");
        return;
    }
    let _solo = crate::proc::CON_HIJOS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (Some(remota), Some(local)) = (Labwc::arranca("remota"), Labwc::arranca("local")) else {
        eprintln!("SALTADA: labwc no arrancó sin pantalla");
        return;
    };
    // Something on the other screen.
    // Reaped on the way out, whatever happens: a zombie left here fails the
    // process-wide check in `proc`.
    struct Recoge(Option<std::process::Child>);
    impl Drop for Recoge {
        fn drop(&mut self) {
            if let Some(c) = &mut self.0 {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let _foot = Recoge(
        Command::new("foot")
            .args([
                "-e",
                "sh",
                "-c",
                "echo eshell --wayland; uname -srm; sleep 30",
            ])
            .env("WAYLAND_DISPLAY", remota.socket())
            .env("XDG_RUNTIME_DIR", &remota.dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok(),
    );
    let mut p = Prueba::new("pantalla-real");
    p.conoce_y_deja(true, true);
    let run = p.dir_a.parent().unwrap().join("run-user");
    std::fs::create_dir_all(&run).unwrap();
    std::os::unix::fs::symlink(&remota.dir, run.join("0")).unwrap();
    p.rutas.wayland = run;
    p.rutas.programa = Some(lunarpanel);
    std::thread::sleep(Duration::from_millis(800));
    let abre = Abre {
        pantalla: true,
        orden: None,
        filas: 0,
        columnas: 0,
        term: String::new(),
    };
    let (s, e, r, resp, servidor) = p.abre(&abre);
    assert_eq!(resp, [0]);
    let conn = wayland_client::Connection::from_socket(
        std::os::unix::net::UnixStream::connect(local.socket()).unwrap(),
    )
    .unwrap();
    let s2 = s.try_clone().unwrap();
    let visor = std::thread::spawn(move || {
        pantalla::visor::visor_en(conn, &s2, Arc::new(Mutex::new(e)), r, "remota", "A0B1-BDA3")
    });
    std::thread::sleep(Duration::from_secs(3));
    if visor.is_finished() {
        panic!("the viewer ended early: {:?}", visor.join());
    }

    // The local screen, captured the same way.
    let conn = wayland_client::Connection::from_socket(
        std::os::unix::net::UnixStream::connect(local.socket()).unwrap(),
    )
    .unwrap();
    let (mut pide, entrada) = std::os::unix::net::UnixStream::pair().unwrap();
    let (salida, mut lee) = std::os::unix::net::UnixStream::pair().unwrap();
    let foto = std::thread::spawn(move || pantalla::captura::sirve(conn, entrada, salida));
    lee.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut l = pantalla::Lector::default();
    let (mut ancho, mut alto, mut cuadro) = (0, 0, Vec::new());
    'fuera: loop {
        let mut b = vec![0u8; 1 << 16];
        let n = lee.read(&mut b).unwrap();
        assert!(n > 0);
        l.mete(&b[..n]);
        while let Some(m) = l.saca().unwrap() {
            match m {
                pantalla::Mensaje::Salida {
                    ancho: w, alto: h, ..
                } => {
                    (ancho, alto) = (w, h);
                    cuadro = vec![0; (w * h * 4) as usize];
                }
                pantalla::Mensaje::Zona { x, y, w, h, lz4 } => {
                    pantalla::aplica(&mut cuadro, ancho, alto, x, y, w, h, &lz4).unwrap()
                }
                pantalla::Mensaje::Cuadro => break 'fuera,
                _ => {}
            }
        }
    }
    drop(pide.write_all(b""));
    drop(pide);
    let _ = foto.join();
    if let Ok(f) = std::env::var("ESHELL_FOTO") {
        std::fs::write(format!("{f}-{ancho}x{alto}.bgra"), &cuadro).unwrap();
    }
    // The window is there: the bar's plate colour is on the local screen.
    let barra = crate::glass::ink().surface;
    let hay_barra = cuadro
        .chunks_exact(4)
        .filter(|px| px[..3] == [barra.2, barra.1, barra.0])
        .count();
    assert!(
        hay_barra > 1000,
        "the viewer's bar is not on screen ({hay_barra} px)"
    );

    // Taking the mark off ends it all.
    alterna_entra(&p.rutas.entran, &p.a().huella(), "portatil").unwrap();
    let codigo = visor.join().unwrap();
    servidor.join().unwrap();
    assert!(codigo.is_ok(), "{codigo:?}");
    let reg = p.registro();
    assert_eq!(reg[0].resto, "pantalla");
    assert_eq!(reg.last().unwrap().que, "cortada");
    drop(s);
}

#[test]
fn a_machine_without_a_desktop_says_it_has_no_screen() {
    let p = Prueba::new("sin-pantalla");
    p.conoce_y_deja(true, true);
    let abre = Abre {
        pantalla: true,
        orden: None,
        filas: 0,
        columnas: 0,
        term: String::new(),
    };
    assert_eq!(Abre::de(&abre.bytes()), Some(abre.clone()));
    let (_s, _e, _r, resp, servidor) = p.abre(&abre);
    servidor.join().unwrap();
    assert_eq!(resp, [No::SinPantalla as u8]);
}
