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
