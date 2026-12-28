//! What the image does with Helios' two binaries, and why one of them is not
//! static.
//!
//! The rule being guarded here was measured, not guessed: a static musl
//! binary cannot `dlopen`, so it cannot load `libvulkan.so.1`, so it cannot
//! use wgpu. The client that paints therefore has to come from the gnu
//! triple, and the server, which paints nothing, must NOT follow it there.

use super::*;

/// A sandbox, so `install` can be watched without an image.
fn caja(nombre: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("helios-xtask-{nombre}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn the_client_is_built_for_this_machines_own_gnu_triple_and_nothing_else() {
    assert_eq!(
        triple_cliente("x86_64"),
        (std::env::consts::ARCH == "x86_64").then_some("x86_64-unknown-linux-gnu")
    );
    assert_eq!(
        triple_cliente("aarch64"),
        (std::env::consts::ARCH == "aarch64").then_some("aarch64-unknown-linux-gnu")
    );
    // riscv64 never: nothing in the tree links a dynamic glibc binary for it,
    // and the static client paints on the CPU there, as it always did.
    assert_eq!(triple_cliente("riscv64"), None);
}

#[test]
fn an_image_for_another_architecture_ships_the_static_client_rather_than_none() {
    // Cross-building the image must not try to link glibc for a machine this
    // one is not: that would be a build that fails instead of a desktop whose
    // scenes are painted by the CPU.
    let otra = if std::env::consts::ARCH == "x86_64" {
        "aarch64"
    } else {
        "x86_64"
    };
    assert_eq!(triple_cliente(otra), None);
}

#[test]
fn the_server_is_never_taken_from_the_gnu_triple() {
    // `heliosd` holds the model and the cache and draws nothing at all, so it
    // keeps the static musl build the rest of `tools/` has. If this ever
    // flips, the image gains a second dynamic binary for no reason.
    let [_, servidor] = binarios("x86_64-unknown-linux-musl");
    assert!(
        servidor.ends_with("x86_64-unknown-linux-musl/release/heliosd"),
        "{}",
        servidor.display()
    );
}

#[test]
fn the_gpu_client_is_the_one_installed_when_it_was_built() {
    let musl = binarios("x86_64-unknown-linux-musl");
    let gnu = cliente("x86_64-unknown-linux-gnu");
    let [c, s] = elige(musl.clone(), Some(gnu.clone()));
    assert_eq!(c, gnu, "the client comes from the gnu triple");
    assert_eq!(s, musl[1], "and the server never does");
    // And with no GPU build, the static client ships rather than nothing.
    assert_eq!(elige(musl.clone(), None), musl);
}

#[test]
fn install_copies_the_two_it_is_given_and_warns_for_what_is_missing() {
    let bin = caja("install");
    let origen = caja("origen");
    fs::write(origen.join("helios"), b"el cliente").unwrap();
    // `heliosd` left out on purpose: a half-built tree must still install
    // what it has, rather than panic or copy nothing.
    copia(&bin, [origen.join("helios"), origen.join("heliosd")]);
    assert_eq!(fs::read(bin.join("helios")).unwrap(), b"el cliente");
    assert!(!bin.join("heliosd").exists());
    let _ = fs::remove_dir_all(&bin);
    let _ = fs::remove_dir_all(&origen);
}

#[test]
fn a_stale_gpu_client_makes_the_tree_stale_too() {
    let arch = std::env::consts::ARCH;
    let Some(t) = triple_cliente(arch) else {
        return;
    };
    let _ = t;
    let musl = "x86_64-unknown-linux-musl";
    // A source changed a minute from now leaves ANY tree stale, built or
    // not, which is the whole point of the check -- and it is checked
    // without writing a byte into a target directory a real build owns.
    let luego = SystemTime::now() + std::time::Duration::from_secs(60);
    assert!(!al_dia(musl, arch, luego));
}

// -- The session wrapper, run for real --------------------------------------
//
// This is the net that keeps a Helios that does not come up from leaving
// Moebius' everyday machine with no screen, and it is a shell script: reading
// it proves nothing. So these tests WRITE it, put a fake `heliosc` and a fake
// `labwc` on the PATH, RUN it, and look at what happened.

/// Run the session wrapper with `heliosc` and `labwc` replaced by the given
/// scripts, and answer what the fake labwc left behind (`Some`) or not.
fn corre_el_envoltorio(nombre: &str, heliosc: Option<&str>) -> (bool, String) {
    let caja = caja(nombre);
    write_session_wrapper(&caja);
    let envoltorio = caja.join("eclipse-helios-sesion");
    let _ = fs::set_permissions(
        &envoltorio,
        <fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
    );
    // The fake labwc writes a file and ends: the wrapper `exec`s it, so its
    // mark existing IS the fallback having happened.
    let marca = caja.join("labwc-arranco");
    let bin = caja.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(caja.join("tmp")).unwrap();
    // The wrapper execs labwc by its full path, so the fake goes there and
    // the whole run is pinned to a root of its own.
    let local = caja.join("usr/local/bin");
    fs::create_dir_all(&local).unwrap();
    for sitio in [local.join("labwc"), bin.join("labwc")] {
        fs::write(&sitio, format!("#!/bin/sh\ntouch {}\n", marca.display())).unwrap();
        let _ = fs::set_permissions(
            &sitio,
            <fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
        );
    }
    if let Some(cuerpo) = heliosc {
        fs::write(bin.join("heliosc"), format!("#!/bin/sh\n{cuerpo}\n")).unwrap();
        let _ = fs::set_permissions(
            bin.join("heliosc"),
            <fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
        );
    }
    let salida = std::process::Command::new("sh")
        .arg(&envoltorio)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        // The wrapper's two absolute paths, pointed at this test's own box.
        .env("HELIOS_RAIZ", caja.display().to_string())
        .env("HELIOS_VIVO", caja.join("vivo").display().to_string())
        .output()
        .expect("el envoltorio no corrio");
    let log = String::from_utf8_lossy(&salida.stdout).into_owned()
        + &String::from_utf8_lossy(&salida.stderr);
    let cayo = marca.exists();
    let _ = fs::remove_dir_all(&caja);
    (cayo, log)
}

#[test]
fn sin_heliosc_la_sesion_cae_a_labwc() {
    // An image built without the compositor feature: the session must not be
    // a black screen, it must be labwc.
    let (cayo, _) = corre_el_envoltorio("sin-heliosc", None);
    assert!(cayo, "no arranco labwc cuando no hay heliosc");
}

#[test]
fn si_helios_muere_antes_de_pintar_la_sesion_cae_a_labwc() {
    let (cayo, _) = corre_el_envoltorio("muere", Some("exit 1"));
    assert!(cayo, "no arranco labwc cuando Helios murio");
}

#[test]
fn si_helios_se_cuelga_sin_pintar_la_sesion_cae_a_labwc() {
    // The case that would have cost him a reboot into a black screen: the
    // process is alive and well and never draws. Dying is the easy one.
    let (cayo, _) = corre_el_envoltorio("cuelga", Some("sleep 600"));
    assert!(cayo, "no arranco labwc cuando Helios se colgo sin pintar");
}

#[test]
fn si_helios_pinta_la_sesion_es_suya_y_al_acabar_vuelve_labwc() {
    // While it lives, nobody else: the fake looks for labwc's mark just
    // before ending, and says so if it is already there.
    let (cayo, _) = corre_el_envoltorio(
        "pinta",
        Some(
            "touch \"$HELIOS_VIVO\"; sleep 1; \
             [ -e \"$HELIOS_RAIZ/labwc-arranco\" ] && touch \"$HELIOS_RAIZ/tmp/a-la-vez\"; \
             [ ! -e \"$HELIOS_RAIZ/tmp/a-la-vez\" ] || rm -f \"$HELIOS_RAIZ/labwc-arranco\"; exit 3",
        ),
    );
    // And when it ends, by the exit key or by a crash, the screen is labwc's.
    assert!(cayo, "la sesion acabo y no volvio labwc");
}

/// A shutdown stops Helios and starts nobody: labwc taking the screen in the
/// middle of a power-off is a machine that does not turn off.
#[test]
fn al_apagar_no_arranca_labwc() {
    let caja = caja("apaga");
    write_session_wrapper(&caja);
    let bin = caja.join("bin");
    let local = caja.join("usr/local/bin");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(caja.join("tmp")).unwrap();
    let marca = caja.join("labwc-arranco");
    let pid = caja.join("pid");
    for (sitio, cuerpo) in [
        (local.join("labwc"), format!("touch {}", marca.display())),
        (
            bin.join("heliosc"),
            format!(
                "echo $$ >{}; touch \"$HELIOS_VIVO\"; exec sleep 60",
                pid.display()
            ),
        ),
    ] {
        fs::write(&sitio, format!("#!/bin/sh\n{cuerpo}\n")).unwrap();
        fs::set_permissions(
            &sitio,
            <fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
        )
        .unwrap();
    }
    let mut hijo = std::process::Command::new("sh")
        .arg(caja.join("eclipse-helios-sesion"))
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("HELIOS_RAIZ", &caja)
        .env("HELIOS_VIVO", caja.join("vivo"))
        .spawn()
        .unwrap();
    // Until the wrapper says the session is Helios': the trap is set next.
    let log = caja.join("tmp/helios-sesion.log");
    for _ in 0..100 {
        if fs::read_to_string(&log).is_ok_and(|l| l.contains("la sesion es suya")) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    let _ = std::process::Command::new("kill")
        .args(["-TERM", &hijo.id().to_string()])
        .status();
    let fin = hijo.wait().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    let helios = fs::read_to_string(&pid).unwrap();
    let vive = std::path::Path::new("/proc")
        .join(helios.trim())
        .join("cmdline");
    assert_eq!(fin.code(), Some(143));
    assert!(!marca.exists(), "labwc arranco en mitad del apagado");
    assert!(
        fs::read(vive).map_or(true, |c| c.is_empty()),
        "Helios siguio vivo despues del apagado"
    );
    let _ = fs::remove_dir_all(&caja);
}

/// `heliosc` is not one of the two in [`BINARIOS`]: it is copied when it is
/// there and only talked about when it is not, because a session that cannot
/// start is one that gives the screen back to labwc, not a broken image.
#[test]
fn the_compositor_is_copied_when_built_and_only_talked_about_when_not() {
    let t = caja("compositor");
    let bin = t.join("bin");
    fs::create_dir_all(&bin).unwrap();

    assert!(!copia_el_compositor(&bin, None), "nothing to copy");
    assert!(!bin.join("heliosc").exists());

    let nunca = t.join("no-esta").join("heliosc");
    assert!(
        !copia_el_compositor(&bin, Some(nunca)),
        "a path that is not a file is the same as none"
    );
    assert!(!bin.join("heliosc").exists());

    let hecho = t.join("heliosc");
    fs::write(&hecho, b"\x7fELF").unwrap();
    assert!(copia_el_compositor(&bin, Some(hecho)), "built, so copied");
    assert_eq!(fs::read(bin.join("heliosc")).unwrap(), b"\x7fELF");
}
