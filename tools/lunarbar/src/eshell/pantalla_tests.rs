use super::*;

#[test]
fn every_message_reads_back_whole_and_in_pieces() {
    let todos = vec![
        Mensaje::Salida {
            ancho: 2560,
            alto: 1440,
            nombre: "DP-1".into(),
        },
        Mensaje::Zona {
            x: 64,
            y: 128,
            w: 2,
            h: 1,
            lz4: lz4_flex::compress_prepend_size(&[1, 2, 3, 4, 5, 6, 7, 8]),
        },
        Mensaje::Cuadro,
        Mensaje::Aviso("captura: wlr-screencopy".into()),
        Mensaje::Teclado("xkb_keymap { };".into()),
        Mensaje::Tecla {
            codigo: 30,
            pulsada: true,
        },
        Mensaje::Mods {
            pulsados: 4,
            fijados: 0,
            bloqueados: 2,
            grupo: 1,
        },
        Mensaje::Puntero { x: 100, y: 200 },
        Mensaje::Boton {
            codigo: 0x110,
            pulsado: false,
        },
        Mensaje::Rueda {
            eje: 1,
            valor: -2560,
        },
        Mensaje::Listo,
    ];
    let flujo: Vec<u8> = todos.iter().flat_map(|m| m.bytes()).collect();
    // A byte at a time: how the channel may cut it.
    let mut l = Lector::default();
    let mut vistos = Vec::new();
    for b in &flujo {
        l.mete(&[*b]);
        while let Some(m) = l.saca().unwrap() {
            vistos.push(m);
        }
    }
    assert_eq!(vistos, todos);
}

#[test]
fn what_cannot_be_right_ends_the_stream() {
    for malo in [
        vec![99, 0, 0, 0, 0],                        // unknown type
        vec![3, 0, 0, 0, 1, 7],                      // a frame end with content
        vec![1, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 1], // a 0-wide output
        vec![15, 0, 0, 0, 5, 2, 0, 0, 0, 0],         // a third wheel axis
        vec![2, 0xff, 0xff, 0xff, 0xff],             // 4 GiB announced
    ] {
        let mut l = Lector::default();
        l.mete(&malo);
        assert!(l.saca().is_err(), "{malo:?}");
    }
    let enorme = Mensaje::Salida {
        ancho: MAX_LADO + 1,
        alto: 10,
        nombre: String::new(),
    }
    .bytes();
    let mut l = Lector::default();
    l.mete(&enorme);
    assert!(l.saca().is_err());
}

/// A frame of `w × h` with a pattern of its own.
fn cuadro(w: u32, h: u32, semilla: u8) -> Vec<u8> {
    (0..w * h * 4)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(semilla))
        .collect()
}

#[test]
fn only_what_changed_travels_and_the_viewer_ends_up_with_the_same_frame() {
    let (w, h) = (300, 170);
    let antes = cuadro(w, h, 0);
    let mut ahora = antes.clone();
    // Two spots change: one inside a square, one across four.
    for (x, y) in [(10u32, 10u32), (127, 63), (128, 64)] {
        let o = ((y * w + x) * 4) as usize;
        ahora[o] ^= 0xff;
    }
    let zonas = cambios(&antes, &ahora, w, h, &[]);
    let area: u32 = zonas.iter().map(|z| z.w * z.h).sum();
    assert!(area <= 4 * TESELA * TESELA, "{zonas:?}");
    let mut visto = antes.clone();
    for z in &zonas {
        let Mensaje::Zona {
            x,
            y,
            w: zw,
            h: zh,
            lz4,
        } = zona(&ahora, w, *z)
        else {
            panic!()
        };
        aplica(&mut visto, w, h, x, y, zw, zh, &lz4).unwrap();
    }
    assert!(visto == ahora);
    // Nothing changed: nothing goes.
    assert!(cambios(&ahora, &ahora, w, h, &[]).is_empty());
    // The compositor's damage is where to look: a change outside it is not seen.
    let fuera = cambios(
        &antes,
        &ahora,
        w,
        h,
        &[Rect {
            x: 200,
            y: 100,
            w: 50,
            h: 50,
        }],
    );
    assert!(fuera.is_empty());
}

#[test]
fn many_scattered_changes_go_as_one_rectangle() {
    let (w, h) = (64 * 20, 64 * 10);
    let antes = vec![0u8; (w * h * 4) as usize];
    let mut ahora = antes.clone();
    for k in 0..100u32 {
        let (x, y) = ((k * 2 % 20) * 64, (k % 10) * 64);
        ahora[((y * w + x) * 4) as usize] = 1;
    }
    let z = cambios(&antes, &ahora, w, h, &[]);
    assert!(z.len() <= MAX_ZONAS);
}

#[test]
fn a_zone_that_does_not_fit_is_refused() {
    let mut f = vec![0u8; 10 * 10 * 4];
    let lz4 = lz4_flex::compress_prepend_size(&[0u8; 4 * 4 * 4]);
    assert!(
        aplica(&mut f, 10, 10, 8, 8, 4, 4, &lz4).is_err(),
        "past the edge"
    );
    assert!(
        aplica(&mut f, 10, 10, 0, 0, 2, 2, &lz4).is_err(),
        "another size than it says"
    );
    assert!(aplica(&mut f, 10, 10, 0, 0, 4, 4, &lz4).is_ok());
    let mut mentira = lz4.clone();
    mentira[..4].copy_from_slice(&(u32::MAX).to_le_bytes());
    assert!(
        aplica(&mut f, 10, 10, 0, 0, 4, 4, &mentira).is_err(),
        "a size it does not have"
    );
}

#[test]
fn the_desktop_socket_is_roots_first() {
    let base = std::env::temp_dir().join(format!("eshell-run-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(socket(&base), None);
    std::fs::create_dir_all(base.join("1000")).unwrap();
    std::fs::create_dir_all(base.join("0")).unwrap();
    assert_eq!(socket(&base), None, "no socket: no screen");
    let _a = std::os::unix::net::UnixListener::bind(base.join("1000/wayland-0")).unwrap();
    assert_eq!(socket(&base), Some(base.join("1000/wayland-0")));
    std::fs::write(base.join("0/wayland-0"), "").unwrap();
    assert_eq!(
        socket(&base),
        Some(base.join("1000/wayland-0")),
        "a file is not a socket"
    );
    let _b = std::os::unix::net::UnixListener::bind(base.join("0/wayland-1")).unwrap();
    assert_eq!(socket(&base), Some(base.join("0/wayland-1")));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn the_viewer_fits_the_screen_and_maps_the_pointer_back() {
    let v = visor::Vista {
        lang: crate::i18n::Lang::Es,
        nombre: "taller-rtx".into(),
        codigo: "A0B1-BDA3".into(),
        ancho: 2560,
        alto: 1440,
        salida: "DP-1".into(),
        cuadro: vec![0x40; 2560 * 1440 * 4],
        fps: 60,
        mbps: 9.8,
        aviso: String::new(),
        capturado: true,
    };
    let (w, h) = (1280, 720 + visor::BARRA_H);
    let (ox, oy, s) = v.encaje(w, h);
    assert_eq!((ox, oy), (0, visor::BARRA_H));
    assert!((s - 0.5).abs() < 1e-6);
    assert_eq!(
        v.al_otro(w, h, 640.0, (visor::BARRA_H + 360) as f64),
        Some((1280, 720))
    );
    assert_eq!(
        v.al_otro(w, h, 10.0, 5.0),
        None,
        "the bar is not the screen"
    );
    let mut px = vec![0u8; (w * h * 4) as usize];
    v.pinta(&mut px, w, h);
    let o = (((visor::BARRA_H + 10) * w + 10) * 4) as usize;
    assert_eq!(&px[o..o + 4], &[0x40, 0x40, 0x40, 0xff]);
}

/// A real compositor, with no screen: labwc's headless backend.
pub(crate) struct Labwc {
    hijo: std::process::Child,
    pub(crate) dir: PathBuf,
}

impl Labwc {
    pub(crate) fn arranca(n: &str) -> Option<Labwc> {
        let dir = std::env::temp_dir().join(format!("eshell-labwc-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).ok()?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).ok()?;
        let hijo = std::process::Command::new("labwc")
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("XDG_RUNTIME_DIR", &dir)
            .env("WLR_BACKENDS", "headless")
            .env("WLR_RENDERER", "pixman")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("HOME", &dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let l = Labwc { hijo, dir };
        let t = std::time::Instant::now();
        while socket_en(&l.dir).is_none() {
            if t.elapsed() > std::time::Duration::from_secs(10) {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        Some(l)
    }

    pub(crate) fn socket(&self) -> PathBuf {
        socket_en(&self.dir).unwrap()
    }
}

fn socket_en(dir: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::FileTypeExt;
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .find(|e| {
            e.file_name().to_string_lossy().starts_with("wayland-")
                && e.file_type().is_ok_and(|t| t.is_socket())
        })
        .map(|e| e.path())
}

impl Drop for Labwc {
    fn drop(&mut self) {
        let _ = self.hijo.kill();
        let _ = self.hijo.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(crate) fn hay_labwc() -> bool {
    let ok = std::process::Command::new("labwc")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("SALTADA: hace falta labwc para la prueba de pantalla de punta a punta");
    }
    ok
}

#[test]
fn a_real_compositor_is_captured_and_moved_by_the_viewers_pointer() {
    if !hay_labwc() {
        return;
    }
    let _solo = crate::proc::CON_HIJOS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(lw) = Labwc::arranca("captura") else {
        eprintln!("SALTADA: labwc no arrancó sin pantalla");
        return;
    };
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    let conn =
        wayland_client::Connection::from_socket(UnixStream::connect(lw.socket()).unwrap()).unwrap();
    // The channel: what the viewer writes, what the screen writes.
    let (mut al_visor, del_visor) = UnixStream::pair().unwrap();
    let (de_pantalla, mut a_pantalla_lee) = UnixStream::pair().unwrap();
    let pantalla = std::thread::spawn(move || captura::sirve(conn, del_visor, de_pantalla));
    a_pantalla_lee
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let mut lector = Lector::default();
    let mut siguiente = |lector: &mut Lector| -> Mensaje {
        loop {
            if let Some(m) = lector.saca().unwrap() {
                return m;
            }
            let mut b = vec![0u8; 1 << 16];
            let n = a_pantalla_lee
                .read(&mut b)
                .expect("the screen said nothing for 10 s");
            assert!(n > 0, "the screen closed");
            lector.mete(&b[..n]);
        }
    };
    let Mensaje::Aviso(a) = siguiente(&mut lector) else {
        panic!("an aviso first")
    };
    assert!(a.starts_with("captura: "), "{a}");
    assert!(!a.contains("sin teclado"), "{a}");
    let Mensaje::Salida { ancho, alto, .. } = siguiente(&mut lector) else {
        panic!("the output")
    };
    let mut cuadro = vec![0u8; (ancho * alto * 4) as usize];
    let mut zonas = 0;
    loop {
        match siguiente(&mut lector) {
            Mensaje::Zona { x, y, w, h, lz4 } => {
                aplica(&mut cuadro, ancho, alto, x, y, w, h, &lz4).unwrap();
                zonas += 1;
            }
            Mensaje::Cuadro => break,
            m => panic!("{m:?}"),
        }
    }
    assert_eq!(zonas, 1, "the first frame goes whole");
    // The pointer moves on the other screen: its cursor is drawn there, so
    // a new frame comes, and only the part that changed.
    al_visor
        .write_all(
            &Mensaje::Puntero {
                x: ancho / 2,
                y: alto / 2,
            }
            .bytes(),
        )
        .unwrap();
    al_visor.write_all(&Mensaje::Listo.bytes()).unwrap();
    let mut area = 0u64;
    loop {
        match siguiente(&mut lector) {
            Mensaje::Zona { x, y, w, h, lz4 } => {
                aplica(&mut cuadro, ancho, alto, x, y, w, h, &lz4).unwrap();
                area += w as u64 * h as u64;
            }
            Mensaje::Cuadro => break,
            m => panic!("{m:?}"),
        }
    }
    assert!(area > 0 && area < ancho as u64 * alto as u64 / 4, "{area}");
    // The viewer goes: the screen ends cleanly.
    drop(al_visor);
    pantalla.join().unwrap().unwrap();
}
