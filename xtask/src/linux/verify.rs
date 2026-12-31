//! Verificación de la rootfs ya construida, antes de empaquetarla en imagen.
//!
//! El motivo es concreto, no hipotético: los tres fallos que dejaron una imagen
//! de arm64 inservible eran **silenciosos**.
//!
//! - Las herramientas de `tools/` se enlazaron con el `ld` del host, así que
//!   `eclipse-init` no se construyó y la imagen salió con busybox de PID 1.
//!   `install_eclipse_init` lo dice con un `warning:` y devuelve `false`, pero
//!   la construcción sigue y termina «bien»: en medio minuto de salida, nadie
//!   ve ese aviso.
//! - `/etc/apk/arch` no se escribía, así que apk resolvía contra el índice del
//!   host.
//! - Las claves de firma no iban por arco, así que apk decía
//!   `UNTRUSTED signature` y **no instalaba nada, sin fallar**.
//!
//! Los tres se ven mirando la rootfs terminada, sin red y sin arrancar nada:
//! un ELF lleva su máquina en la cabecera, y los dos ficheros de apk o están o
//! no están. Esto es esa mirada, y **falla** en vez de avisar.
//!
//! Escotilla: `ECLIPSE_ALLOW_INCOMPLETE_ROOTFS=1` degrada los fallos a avisos,
//! para quien quiera a propósito una imagen a medias (p. ej. depurar el propio
//! arranque de la rootfs con busybox de init).

use crate::arch::Arch;
use crate::{LinuxRootfs, PROJECT_DIR};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::Read,
    path::Path,
};

/// La escotilla, por si alguien quiere a propósito una imagen incompleta.
const ALLOW_INCOMPLETE: &str = "ECLIPSE_ALLOW_INCOMPLETE_ROOTFS";

/// `e_machine` de la cabecera ELF que tiene que llevar todo binario propio de
/// la rootfs. Los valores son los de `elf.h`.
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;
const EM_RISCV: u16 = 243;

/// i386, que no es la maquina de ninguna rootfs nuestra: es la del unico
/// artefacto que se construye a proposito para el modo compatibilidad del CPU,
/// `tools/i386-hello`. Vive aqui para que la cache de ese artefacto pueda
/// pedir su puerta del arco como todas las demas.
pub(super) const EM_386: u16 = 3;

/// Lo que se devuelve cuando el fichero SI es un ELF pero no uno de los
/// nuestros: clase distinta de ELF64 o big endian. No es `None` --- «no es un
/// ELF» se salta en silencio, y esto no se salta: ninguna maquina esperada
/// vale `u16::MAX`, asi que sale en el informe.
///
/// El caso concreto que lo hizo falta: RV32 y RV64 comparten `EM_RISCV`, asi
/// que mirando solo la maquina un binario de 32 bits pasaba por bueno en una
/// rootfs de riscv64.
const MACHINE_RARA: u16 = u16::MAX;

/// Lo que cada binario de la rootfs tiene que declarar para este arco.
pub(super) const fn expected_machine(arch: Arch) -> u16 {
    match arch {
        Arch::X86_64 => EM_X86_64,
        Arch::Aarch64 => EM_AARCH64,
        Arch::Riscv64 => EM_RISCV,
    }
}

/// El nombre legible de un `e_machine`, para que el informe diga qué salió en
/// vez de un número.
fn machine_name(machine: u16) -> &'static str {
    match machine {
        EM_X86_64 => "x86_64",
        EM_AARCH64 => "aarch64",
        EM_RISCV => "riscv",
        EM_386 => "i386",
        40 => "arm",
        MACHINE_RARA => "una clase o endianness que no construimos",
        _ => "desconocida",
    }
}

/// Lee el `e_machine` de un fichero, o `None` si no es un ELF.
///
/// Lee **solo los 20 primeros bytes**, no el fichero entero: esto lo llama
/// `check_elf_machines` por cada fichero regular de la rootfs, y una rootfs de
/// escritorio lleva firmware y assets de cientos de MB que no hay por que
/// cargar en memoria para mirar una cabecera.
///
/// Un script, una imagen o un fichero de texto no son un ELF y se saltan sin
/// ruido --- no es un error que `/etc/profile` no tenga cabecera. Lo que si es
/// un ELF pero no de los nuestros (ELF32, big endian) sale como
/// [`MACHINE_RARA`] y se reporta.
pub(super) fn elf_machine(path: &Path) -> Option<u16> {
    let mut header = [0u8; 20];
    fs::File::open(path).ok()?.read_exact(&mut header).ok()?;
    if &header[..4] != b"\x7fELF" {
        return None;
    }
    // EI_CLASS: 2 = ELF64, y los tres arcos que soportamos son de 64 bits.
    // EI_DATA: 1 = little endian, que es lo unico que construimos.
    if header[4] != 2 || header[5] != 1 {
        return Some(MACHINE_RARA);
    }
    Some(u16::from_le_bytes([header[18], header[19]]))
}

/// La puerta del arco de la UNICA cache cuyo artefacto no declara la maquina
/// del build: `tools/i386-hello`, que es un ELF32 / `EM_386` a proposito,
/// porque existe justo para que el kernel demuestre que ejecuta un binario de
/// 32 bits. Lo seguira siendo construyendo para cualquier arco.
///
/// [`elf_machine`] no sirve aqui: contesta [`MACHINE_RARA`] a cualquier ELF32,
/// que es lo correcto para un binario de la rootfs y lo contrario de lo que
/// hace falta para este. Pero la pregunta sigue siendo la misma que la de
/// `cached_for_target` --- «este fichero que ya estaba sigue siendo lo que esta
/// cache construye» --- y se contesta mirando el PAR: clase 32 **y** maquina
/// i386. Un ELF64 que declare `EM_386` no lo construyo esto, igual que no lo
/// construyo un ELF32 de otra maquina.
///
/// Un fichero que no es un ELF se deja pasar, como en [`elf_machine`]: no es
/// esta funcion la que decide si el fichero sirve, solo si hay que
/// reconstruirlo por venir de otro arco.
pub(super) fn cached_for_i386(path: &Path) -> bool {
    let mut header = [0u8; 20];
    let Ok(mut file) = fs::File::open(path) else {
        return true;
    };
    if file.read_exact(&mut header).is_err() || &header[..4] != b"\x7fELF" {
        return true;
    }
    // EI_CLASS 1 = ELF32, EI_DATA 1 = little endian.
    header[4] == 1 && header[5] == 1 && u16::from_le_bytes([header[18], header[19]]) == EM_386
}

/// Lo que [`cached_for_i386`] NO contesta: si el fichero **es** de verdad un
/// ELF32 / `EM_386`.
///
/// Las dos preguntas se parecen y no son la misma, y confundirlas es un modo
/// de fallo silencioso. `cached_for_i386` contesta «no hay que reconstruirlo
/// por venir de otro arco», y por eso deja pasar lo que no sabe leer: un
/// fichero que no se abre, uno mas corto que una cabecera, uno que no es un
/// ELF. Un artefacto corrupto --- un enlace que fallo a medias y dejo un
/// fichero igual --- pasaba esa puerta, y con la fecha a su favor la caché lo
/// daba por bueno y nadie reconstruia nada: la sonda que se mide en QEMU
/// seria la vieja, o basura, y el arranque que lo descubre cuesta veinte
/// minutos.
///
/// Asi que aqui un error de lectura o un formato que no se reconoce es
/// **rancio**, al contrario que alli.
pub(super) fn es_un_elf_de_i386(path: &Path) -> bool {
    let mut header = [0u8; 20];
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    if file.read_exact(&mut header).is_err() || &header[..4] != b"\x7fELF" {
        return false;
    }
    header[4] == 1 && header[5] == 1 && u16::from_le_bytes([header[18], header[19]]) == EM_386
}

/// Los `.pub` que hay en un directorio, por nombre.
fn claves_pub(dir: &Path) -> Vec<OsString> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("pub"))
        .map(|e| e.file_name())
        .collect()
}

/// Los nombres de clave que ESTE arco necesita: los `.pub` de
/// `tools/apk/keys/<arco>/` y `prebuilt/alpine-apk-keys/<arco>/`, que son
/// exactamente los que `install_apk_keys` cuenta como «del arco».
///
/// Sale vacio si no hay fuente de la que sacarlos, y entonces no se exige
/// nada: el verificador no puede inventarse el nombre de una clave de Alpine.
fn claves_del_arco(arch: &str) -> Vec<OsString> {
    let mut out = Vec::new();
    for base in [
        PROJECT_DIR.join("tools").join("apk").join("keys"),
        PROJECT_DIR.join("prebuilt").join("alpine-apk-keys"),
    ] {
        out.extend(claves_pub(&base.join(arch)));
    }
    out
}

/// Un problema encontrado en la rootfs, con la frase que se le enseña a quien
/// construyó.
struct Problem(String);

impl LinuxRootfs {
    /// Mira la rootfs terminada y aborta si le falta algo que la haría
    /// arrancar a medias en silencio.
    ///
    /// Llamada desde `image()` justo después de `make(false)`, para que un
    /// `make image` la ejecute sin que nadie se acuerde de pedirla, y expuesta
    /// como `cargo verify-rootfs` para poder correrla sola.
    pub fn verify(&self) {
        let root = self.path();
        println!(
            "=== Verificando rootfs: {arch}, variante {variant} ({path}) ===",
            arch = self.0.name(),
            variant = self.variant().name(),
            path = root.display(),
        );

        if !root.is_dir() {
            panic!(
                "no hay rootfs que verificar en {}: construyela antes (`cargo rootfs --arch {}`)",
                root.display(),
                self.0.name()
            );
        }

        let mut problems = Vec::new();
        problems.extend(self.check_init(&root));
        if super::apt_rootfs::use_apt(self.0.name()) {
            for msg in super::apt_rootfs::check_apt(&root, self.0.name()) {
                problems.push(Problem(msg));
            }
        } else {
            problems.extend(self.check_apk(&root));
        }
        problems.extend(self.check_elf_machines(&root));

        if problems.is_empty() {
            let tap = if super::apt_rootfs::use_apt(self.0.name()) {
                "apt"
            } else {
                "apk"
            };
            println!(
                "rootfs verificada: PID 1, {tap} y los ELF cuadran con {}.",
                self.0.name()
            );
            return;
        }

        let allowed = std::env::var_os(ALLOW_INCOMPLETE).is_some_and(|v| v == "1");
        let verb = if allowed { "warning" } else { "error" };
        for Problem(p) in &problems {
            eprintln!("{verb}: rootfs: {p}");
        }
        if allowed {
            eprintln!(
                "warning: {} problema(s) en la rootfs, tolerados por {ALLOW_INCOMPLETE}=1",
                problems.len()
            );
            return;
        }
        panic!(
            "la rootfs de {} tiene {} problema(s) que harian arrancar la imagen a medias; \
             arreglalos, o pon {ALLOW_INCOMPLETE}=1 si los quieres a proposito",
            self.0.name(),
            problems.len(),
        );
    }

    /// PID 1: que `/sbin/init` lleve a `eclipse-init` y que el binario esté.
    ///
    /// busybox init sigue siendo la red de seguridad **en el arranque**, y eso
    /// no cambia: lo que no vale es *distribuir* una imagen que cayó en la red
    /// de seguridad sin que nadie se enterase.
    fn check_init(&self, root: &Path) -> Vec<Problem> {
        let mut out = Vec::new();
        let sbin = root.join("sbin");
        let eclipse_init = sbin.join("eclipse-init");
        if !eclipse_init.is_file() {
            out.push(Problem(
                "falta /sbin/eclipse-init: su compilacion cruzada no llego, asi que la imagen \
                 lleva busybox de PID 1 (es el fallo que dejo la ISO de arm64 sin init)"
                    .into(),
            ));
            // Sin el binario, el enlace no puede apuntar a él: un problema basta.
            return out;
        }

        let init = sbin.join("init");
        match fs::read_link(&init) {
            Ok(target) if target.as_os_str() == "eclipse-init" => {}
            Ok(target) => out.push(Problem(format!(
                "/sbin/init apunta a {} y no a eclipse-init, que si esta en la rootfs",
                target.display()
            ))),
            Err(e) => out.push(Problem(format!(
                "/sbin/init no es un enlace a eclipse-init ({e}), aunque el binario esta"
            ))),
        }

        let svc = root.join("etc").join("eclipse").join("services");
        if !svc.is_dir() {
            out.push(Problem(
                "falta /etc/eclipse/services: eclipse-init arrancaria sin un solo servicio".into(),
            ));
        }
        out
    }

    /// apk: el arco y las claves, los dos fallos que dejaban a apk sin instalar
    /// nada y sin decirlo.
    fn check_apk(&self, root: &Path) -> Vec<Problem> {
        let mut out = Vec::new();
        let etc_apk = root.join("etc").join("apk");

        let arch_file = etc_apk.join("arch");
        match fs::read_to_string(&arch_file) {
            Ok(s) if s.trim() == self.0.name() => {}
            Ok(s) => out.push(Problem(format!(
                "/etc/apk/arch dice {:?} y la rootfs es de {}: apk resolveria contra el indice \
                 equivocado",
                s.trim(),
                self.0.name()
            ))),
            Err(_) => out.push(Problem(
                "falta /etc/apk/arch: apk resuelve contra el indice del host, no del objetivo"
                    .into(),
            )),
        }

        let keys = etc_apk.join("keys");
        let instaladas = claves_pub(&keys);
        if instaladas.is_empty() {
            out.push(Problem(
                "/etc/apk/keys no tiene una sola clave .pub: apk dice UNTRUSTED signature y no \
                 instala nada, en silencio"
                    .into(),
            ));
            return out;
        }

        // Que el directorio tenga ALGO no basta, y es justo el caso que
        // `install_apk_keys` avisa y nadie lee: con las claves de otro arco
        // ahi dentro el contador sale distinto de cero, nadie pasa
        // `--allow-untrusted`, y apk se encuentra el APKINDEX del objetivo
        // firmado por una clave que no tiene. Asi que se exige por NOMBRE una
        // de las del arco.
        let necesarias = claves_del_arco(self.0.name());
        if !necesarias.is_empty() && !necesarias.iter().any(|k| instaladas.contains(k)) {
            out.push(Problem(format!(
                "/etc/apk/keys tiene {} clave(s) pero ninguna de {}: el APKINDEX de {} saldra \
                 «UNTRUSTED signature» y no se instalara ni un paquete. Las de cada arco van en \
                 tools/apk/keys/{}/",
                instaladas.len(),
                self.0.name(),
                self.0.name(),
                self.0.name(),
            )));
        }
        out
    }

    /// Que ningún ELF de la rootfs sea del arco equivocado.
    ///
    /// Esta es la comprobación que caza el `ld` del host directamente: un
    /// binario construido para el anfitrión lleva su `e_machine` en la
    /// cabecera y la rootfs es del objetivo, así que no hay ambigüedad.
    ///
    /// Se salta `libc-test/` y `other-test/`, que son suites traídas de fuera y
    /// no las construimos nosotros.
    fn check_elf_machines(&self, root: &Path) -> Vec<Problem> {
        let want = expected_machine(self.0);
        let los_deliberadamente_de_32 = [
            root.join("bin").join("i386-hello"),
            root.join("bin").join("i386-dyn"),
            root.join("bin").join("i386-interp"),
            root.join("bin").join("i386-pie"),
            root.join("bin").join("i386-interp-pie"),
            // La sonda DINAMICA, y el interprete que nombra: el cargador de
            // i386 de la glibc que `apt_rootfs::multilib32` mete en la
            // imagen.
            root.join("bin").join("i386-glibc"),
            root.join("lib").join("ld-linux.so.2"),
        ];
        // Y el runtime de 32 bits entero, que es un DIRECTORIO de veinte
        // objetos compartidos de i386: se exime por su ruta, igual que los de
        // arriba, y no por ser de i386 --- eximir «todo lo que sea i386»
        // dejaria pasar justo el fallo que esto caza.
        let el_runtime_de_32 = root.join("lib").join("i386-linux-gnu");
        let mut out = Vec::new();
        let mut checked = 0usize;
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = match fs::read_dir(&dir) {
                Ok(e) => e,
                Err(_) => continue,
            };
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                let name = entry.file_name();
                // Suites ajenas y rutas que no son ficheros nuestros.
                if matches!(
                    name.to_str(),
                    Some("libc-test") | Some("other-test") | Some("proc") | Some("sys")
                ) {
                    continue;
                }
                // `lib/firmware/` no es userspace del objetivo: son blobs para
                // el procesador de un periferico. El `gsp.bin` de la GSP es un
                // ELF de RISC-V, y lo instala `image()` DESPUES de verificar,
                // asi que la siguiente construccion --- que preserva la rootfs
                // --- lo encontraria y enrojeceria una imagen de x86_64
                // perfectamente sana. Dicho de otra forma: sin esto, el
                // verificador pasa la primera vez y falla la segunda.
                if name == "firmware" && dir.file_name() == Some(OsStr::new("lib")) {
                    continue;
                }
                // `file_type()` de `read_dir` NO sigue los enlaces, asi que un
                // enlace no es ni `is_dir` ni `is_file` y cae al brazo de
                // abajo: ni se sigue ni se lee. Eso es lo que se quiere --- el
                // destino se resuelve dentro del sistema arrancado, no desde
                // aqui ---, y por eso no hay un brazo para `is_symlink`: seria
                // inalcanzable. `los_enlaces_no_se_siguen` lo fija.
                match entry.file_type() {
                    Ok(t) if t.is_dir() => stack.push(path),
                    Ok(t) if t.is_file() => {
                        // `bin/i386-hello`, `bin/i386-dyn` y `bin/i386-interp`
                        // son ELF de i386 A PROPOSITO: son las unicas pruebas de
                        // que el nucleo ejecuta un binario de 32 bits --- el
                        // primero estatico, los otros dos el par de la etapa 4,
                        // un programa con `PT_INTERP` y su interprete --- y no
                        // pueden estar construidas para la maquina del anfitrion
                        // sin dejar de probar nada. Se eximen POR RUTA y no por
                        // maquina: eximir «todo lo que sea i386» dejaria pasar el
                        // fallo que esta comprobacion existe para cazar, un
                        // binario enlazado con el toolchain equivocado.
                        if los_deliberadamente_de_32.contains(&path)
                            || path.starts_with(&el_runtime_de_32)
                        {
                            continue;
                        }
                        if let Some(machine) = elf_machine(&path) {
                            checked += 1;
                            if machine != want {
                                out.push(Problem(format!(
                                    "{} es un ELF de {} y la rootfs es de {}: se enlazo con el \
                                     toolchain equivocado",
                                    path.strip_prefix(root).unwrap_or(&path).display(),
                                    machine_name(machine),
                                    self.0.name(),
                                )));
                            }
                        }
                    }
                    _ => {}
                }
                // Un informe con cien lineas no se lee. Con las primeras basta
                // para saber que el toolchain estaba mal.
                if out.len() >= 10 {
                    out.push(Problem(
                        "... y mas ELF del arco equivocado (informe cortado en 10)".into(),
                    ));
                    return out;
                }
            }
        }
        println!("ELF mirados: {checked}, esperando {}", machine_name(want));
        if checked == 0 {
            out.push(Problem(
                "no hay un solo ELF en la rootfs: no se ha construido nada de userspace".into(),
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Una cabecera ELF64 little endian mínima con la máquina pedida, que es
    /// todo lo que `elf_machine` mira.
    fn elf64(machine: u16) -> Vec<u8> {
        let mut v = vec![0u8; 64];
        v[..4].copy_from_slice(b"\x7fELF");
        v[4] = 2; // ELFCLASS64
        v[5] = 1; // ELFDATA2LSB
        v[18..20].copy_from_slice(&machine.to_le_bytes());
        v
    }

    fn scratch(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("eclipse-verify-tests");
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn lee_la_maquina_de_un_elf64() {
        let p = scratch("x86.elf", &elf64(62));
        assert_eq!(elf_machine(&p), Some(62));
        let p = scratch("arm.elf", &elf64(183));
        assert_eq!(elf_machine(&p), Some(183));
    }

    /// El caso que importa: el binario del host dentro de una rootfs cruzada.
    #[test]
    fn un_elf_del_host_no_cuadra_con_el_objetivo() {
        let p = scratch("host.elf", &elf64(62));
        assert_eq!(elf_machine(&p), Some(62));
        assert_ne!(elf_machine(&p), Some(expected_machine(Arch::Aarch64)));
    }

    #[test]
    fn lo_que_no_es_elf_se_salta() {
        assert_eq!(
            elf_machine(&scratch("script.sh", b"#!/bin/sh\necho hola\n")),
            None
        );
        // Un fichero mas corto que la cabecera no se lee fuera de rango.
        assert_eq!(elf_machine(&scratch("corto", b"\x7fELF")), None);
        assert_eq!(elf_machine(&scratch("vacio", b"")), None);
    }

    /// Un ELF big endian no se cuela como «no es un ELF»: ninguna maquina
    /// esperada es `u16::MAX`, asi que se reporta.
    #[test]
    fn un_elf_big_endian_no_pasa_por_bueno() {
        let mut v = elf64(EM_AARCH64);
        v[5] = 2; // ELFDATA2MSB
        let p = scratch("be.elf", &v);
        assert_eq!(elf_machine(&p), Some(u16::MAX));
        for arch in [Arch::X86_64, Arch::Aarch64, Arch::Riscv64] {
            assert_ne!(expected_machine(arch), u16::MAX);
        }
    }

    /// Los numeros van **literales**, no por la constante: comparar
    /// `expected_machine(Aarch64)` con `EM_AARCH64` no comprueba nada, y un
    /// `e_machine` equivocado haria pasar por ajeno a TODO binario del arco
    /// correcto --- es decir, rompe la imagen entera en vez de dejar colar
    /// una. Los valores son los de `elf.h` y no cambian nunca.
    /// `cached_for_target` es la puerta que ahora llevan las 21 cachés de
    /// artefactos de `mod.rs`. El caso que la hizo falta: el x86_64 construye
    /// `tools/eclipse-resolv/libeclipse_dns.so`, el aarch64 lo encuentra más
    /// nuevo que su `.c` y se lo lleva a la rootfs. Lo cazó
    /// `cargo verify-rootfs` la primera vez que corrió en CI.
    #[test]
    fn una_cache_de_otro_arco_no_se_reutiliza() {
        let arm = LinuxRootfs::new(Arch::Aarch64);
        let x86 = LinuxRootfs::new(Arch::X86_64);
        let del_host = scratch("cache-x86.so", &elf64(62));
        assert!(
            !arm.cached_for_target(&del_host),
            "el de x86_64 no vale en arm"
        );
        assert!(x86.cached_for_target(&del_host), "en x86_64 si vale");

        let del_arm = scratch("cache-arm.so", &elf64(183));
        assert!(arm.cached_for_target(&del_arm));
        assert!(!x86.cached_for_target(&del_arm));
    }

    /// Lo que no es un ELF no dice nada del arco, asi que sigue valiendo: un
    /// script o un asset en la cache no tiene que forzar una recompilacion.
    #[test]
    fn lo_que_no_es_elf_sigue_valiendo_en_la_cache() {
        let arm = LinuxRootfs::new(Arch::Aarch64);
        assert!(arm.cached_for_target(&scratch("cache.sh", b"#!/bin/sh\nexit 0\n")));
        // Y un fichero que no existe tampoco: de eso ya se encarga el
        // `is_file()` de cada puerta.
        assert!(arm.cached_for_target(std::path::Path::new("/no/existe/nada")));
    }

    /// Una rootfs de mentira, completa y sana, para el arco pedido.
    ///
    /// Cada test la rompe por un sitio y comprueba que la rotura sale, que es
    /// lo contrario de comprobar que una rootfs buena pasa: lo que fallo en
    /// arm64 fue que una rootfs ROTA pasaba.
    fn rootfs_sana(nombre: &str, arch: Arch, machine: u16) -> std::path::PathBuf {
        let root = std::env::temp_dir()
            .join("eclipse-verify-rootfs")
            .join(nombre);
        let _ = fs::remove_dir_all(&root);
        let sbin = root.join("sbin");
        fs::create_dir_all(&sbin).unwrap();
        fs::write(sbin.join("eclipse-init"), elf64(machine)).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("eclipse-init", sbin.join("init")).unwrap();
        fs::create_dir_all(root.join("etc").join("eclipse").join("services")).unwrap();
        let apk = root.join("etc").join("apk");
        fs::create_dir_all(apk.join("keys")).unwrap();
        fs::write(apk.join("arch"), format!("{}\n", arch.name())).unwrap();
        // Una clave DE ESTE ARCO, con su nombre de verdad: con cualquier otro
        // nombre la rootfs no estaria sana, que es justo lo que ahora se mira.
        fs::write(apk.join("keys").join(clave_del_arco(arch)), b"clave").unwrap();
        root
    }

    /// El nombre de una clave real del arco, sacado del arbol como lo hace el
    /// verificador.
    fn clave_del_arco(arch: Arch) -> OsString {
        claves_del_arco(arch.name())
            .into_iter()
            .next()
            .unwrap_or_else(|| panic!("tools/apk/keys/{}/ sin claves .pub", arch.name()))
    }

    #[test]
    fn una_rootfs_sana_no_tiene_problemas() {
        let r = LinuxRootfs::new(Arch::X86_64);
        let root = rootfs_sana("sana", Arch::X86_64, 62);
        assert!(r.check_init(&root).is_empty());
        assert!(r.check_apk(&root).is_empty());
        assert!(r.check_elf_machines(&root).is_empty());
    }

    /// EL fallo de arm64: `eclipse-init` no se construyo y la imagen salio con
    /// busybox de PID 1, con un `warning:` por toda señal.
    #[test]
    fn sin_eclipse_init_se_acusa() {
        let r = LinuxRootfs::new(Arch::X86_64);
        let root = rootfs_sana("sin-init", Arch::X86_64, 62);
        fs::remove_file(root.join("sbin").join("eclipse-init")).unwrap();
        let p = r.check_init(&root);
        assert_eq!(p.len(), 1, "un solo problema, no dos por el enlace colgado");
        assert!(p[0].0.contains("eclipse-init"), "{}", p[0].0);
    }

    #[test]
    fn un_init_que_apunta_a_busybox_se_acusa() {
        let r = LinuxRootfs::new(Arch::X86_64);
        let root = rootfs_sana("init-busybox", Arch::X86_64, 62);
        let init = root.join("sbin").join("init");
        fs::remove_file(&init).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("../bin/busybox", &init).unwrap();
        let p = r.check_init(&root);
        assert_eq!(p.len(), 1);
        assert!(p[0].0.contains("busybox"), "{}", p[0].0);
    }

    /// El segundo fallo silencioso: apk resolviendo contra el indice del host.
    #[test]
    fn un_apk_arch_equivocado_o_ausente_se_acusa() {
        let r = LinuxRootfs::with_variant(Arch::Aarch64, crate::variant::Variant::Desktop);
        let root = rootfs_sana("apk-arch", Arch::Aarch64, 183);
        let arch_file = root.join("etc").join("apk").join("arch");
        fs::write(&arch_file, b"x86_64\n").unwrap();
        let p = r.check_apk(&root);
        assert_eq!(p.len(), 1);
        assert!(
            p[0].0.contains("x86_64") && p[0].0.contains("aarch64"),
            "{}",
            p[0].0
        );

        fs::remove_file(&arch_file).unwrap();
        let p = r.check_apk(&root);
        assert_eq!(p.len(), 1);
        assert!(p[0].0.contains("falta /etc/apk/arch"), "{}", p[0].0);
    }

    /// El tercero: sin claves del arco, apk dice UNTRUSTED y no instala nada.
    #[test]
    fn sin_claves_de_apk_se_acusa() {
        let r = LinuxRootfs::new(Arch::X86_64);
        let root = rootfs_sana("sin-claves", Arch::X86_64, 62);
        fs::remove_file(
            root.join("etc")
                .join("apk")
                .join("keys")
                .join(clave_del_arco(Arch::X86_64)),
        )
        .unwrap();
        let p = r.check_apk(&root);
        assert_eq!(p.len(), 1);
        assert!(p[0].0.contains("UNTRUSTED"), "{}", p[0].0);
    }

    /// El caso que el contador de entradas no veia: el directorio tiene
    /// claves, pero son de OTRO arco. `install_apk_keys` ya lo avisaba por
    /// `eprintln!`; esto lo convierte en un fallo.
    #[test]
    fn con_claves_de_otro_arco_se_acusa() {
        let r = LinuxRootfs::new(Arch::Aarch64);
        let root = rootfs_sana("claves-de-otro-arco", Arch::Aarch64, 183);
        let keys = root.join("etc").join("apk").join("keys");
        fs::remove_file(keys.join(clave_del_arco(Arch::Aarch64))).unwrap();
        fs::write(keys.join(clave_del_arco(Arch::X86_64)), b"clave").unwrap();
        let p = r.check_apk(&root);
        assert_eq!(
            p.len(),
            1,
            "{p:?}",
            p = p.iter().map(|x| &x.0).collect::<Vec<_>>()
        );
        assert!(
            p[0].0.contains("ninguna de aarch64") && p[0].0.contains("UNTRUSTED"),
            "{}",
            p[0].0
        );
    }

    /// Y lo que no es una clave no cuenta como clave: un README en
    /// `/etc/apk/keys` dejaba pasar el contador de entradas.
    #[test]
    fn un_readme_no_cuenta_como_clave_de_apk() {
        let r = LinuxRootfs::new(Arch::X86_64);
        let root = rootfs_sana("claves-readme", Arch::X86_64, 62);
        let keys = root.join("etc").join("apk").join("keys");
        fs::remove_file(keys.join(clave_del_arco(Arch::X86_64))).unwrap();
        fs::write(keys.join("README.md"), b"las claves van aqui").unwrap();
        let p = r.check_apk(&root);
        assert_eq!(p.len(), 1);
        assert!(p[0].0.contains("UNTRUSTED"), "{}", p[0].0);
    }

    /// El firmware de la GSP es un ELF de RISC-V y vive en `/lib/firmware/`,
    /// y lo instala `image()` DESPUES de verificar. Sin la excepcion, la
    /// SEGUNDA construccion de una imagen de x86_64 --- que preserva la rootfs
    /// --- se encontraria el firmware de la pasada anterior y fallaria sola.
    #[test]
    fn el_firmware_no_es_userspace_del_objetivo() {
        let r = LinuxRootfs::new(Arch::X86_64);
        let root = rootfs_sana("firmware", Arch::X86_64, 62);
        let gsp = root.join("lib").join("firmware").join("nvidia").join("gsp");
        fs::create_dir_all(&gsp).unwrap();
        fs::write(gsp.join("gsp.bin"), elf64(EM_RISCV)).unwrap();
        let p = r.check_elf_machines(&root);
        assert!(
            p.is_empty(),
            "{:?}",
            p.iter().map(|x| &x.0).collect::<Vec<_>>()
        );

        // Pero un ELF de otro arco en `lib/` a secas si sale: la excepcion es
        // `lib/firmware`, no `lib` entero.
        fs::write(root.join("lib").join("libajena.so"), elf64(EM_RISCV)).unwrap();
        let p = r.check_elf_machines(&root);
        assert_eq!(
            p.len(),
            1,
            "{:?}",
            p.iter().map(|x| &x.0).collect::<Vec<_>>()
        );
        assert!(p[0].0.contains("libajena.so"), "{}", p[0].0);
    }

    /// El runtime de 32 bits que `apt_rootfs::multilib32` mete en la imagen:
    /// veinte objetos compartidos de i386 en `lib/i386-linux-gnu`, el
    /// cargador en `lib/ld-linux.so.2` y la sonda dinamica en
    /// `bin/i386-glibc`. Son ELF de i386 A PROPOSITO --- son lo que hace que
    /// un binario de 32 bits DINAMICO arranque --- y sin la excepcion esta
    /// comprobacion falla la imagen entera por cada uno de los veintidos.
    #[test]
    fn el_runtime_de_32_bits_es_de_i386_a_proposito() {
        let r = LinuxRootfs::new(Arch::X86_64);
        let root = rootfs_sana("multilib32", Arch::X86_64, 62);
        let mut i386 = elf64(EM_386);
        i386[4] = 1; // ELFCLASS32
        let libdir = root.join("lib").join("i386-linux-gnu");
        fs::create_dir_all(&libdir).unwrap();
        for name in ["libc.so.6", "libm.so.6", "ld-linux.so.2"] {
            fs::write(libdir.join(name), &i386).unwrap();
        }
        fs::write(root.join("lib").join("ld-linux.so.2"), &i386).unwrap();
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin").join("i386-glibc"), &i386).unwrap();
        let p = r.check_elf_machines(&root);
        assert!(
            p.is_empty(),
            "{:?}",
            p.iter().map(|x| &x.0).collect::<Vec<_>>()
        );

        // Pero la excepcion es ESA ruta, no «todo lo que sea de i386»: un
        // ELF de i386 en cualquier otro sitio sigue siendo el fallo que esto
        // existe para cazar, un binario enlazado con el toolchain
        // equivocado.
        fs::write(root.join("lib").join("libajena32.so"), &i386).unwrap();
        fs::write(root.join("bin").join("ajeno32"), &i386).unwrap();
        let p = r.check_elf_machines(&root);
        assert_eq!(
            p.len(),
            2,
            "{:?}",
            p.iter().map(|x| &x.0).collect::<Vec<_>>()
        );
    }

    /// RV32 y RV64 comparten `EM_RISCV`, asi que mirando solo la maquina un
    /// binario de 32 bits se colaba en una rootfs de riscv64.
    #[test]
    fn un_elf32_no_pasa_por_bueno() {
        let mut v = elf64(EM_RISCV);
        v[4] = 1; // ELFCLASS32
        let p = scratch("rv32.elf", &v);
        assert_eq!(elf_machine(&p), Some(MACHINE_RARA));
        assert_ne!(elf_machine(&p), Some(expected_machine(Arch::Riscv64)));
        // Y tampoco vale como cache de riscv64.
        assert!(!LinuxRootfs::new(Arch::Riscv64).cached_for_target(&p));
    }

    /// La puerta de `i386-hello`, que es la unica cache que NO construye un
    /// binario del arco del build. Lo que tiene que juzgar es el PAR: una
    /// clase sin su maquina, o una maquina sin su clase, no es lo que esa
    /// cache construyo, y reconstruirlo cuesta un `as` y un `ld`.
    #[test]
    fn la_puerta_de_i386_juzga_la_clase_y_la_maquina() {
        // El bueno: ELF32 / EM_386.
        let mut i386 = elf64(EM_386);
        i386[4] = 1;
        assert!(cached_for_i386(&scratch("i386.elf", &i386)));

        // La maquina sola no vale: un ELF64 que declare EM_386 no lo
        // construyo `as --32`.
        assert!(!cached_for_i386(&scratch("i386_en_64.elf", &elf64(EM_386))));

        // Ni la clase sola: un ELF32 de otra maquina es lo que quedaria de
        // construir esto en un arbol ajeno.
        let mut arm32 = elf64(40);
        arm32[4] = 1;
        assert!(!cached_for_i386(&scratch("arm32.elf", &arm32)));

        // Y un ELF64 del arco del build tampoco, que es el caso que de verdad
        // pasa: `cached_for_target` lo habria dejado pasar.
        assert!(!cached_for_i386(&scratch("host.elf", &elf64(EM_X86_64))));
    }

    /// Lo que la puerta NO juzga: un fichero que no es un ELF se deja pasar,
    /// porque no es ella la que decide si el fichero sirve. Y uno que no se
    /// puede leer tampoco se reconstruye por eso: lo dira quien lo use.
    #[test]
    fn la_puerta_de_i386_deja_pasar_lo_que_no_es_un_elf() {
        assert!(cached_for_i386(&scratch("script", b"#!/bin/sh\necho\n")));
        assert!(cached_for_i386(&scratch("corto", b"\x7fELF")));
        assert!(cached_for_i386(Path::new("/no/existe/i386-hello")));
    }

    /// Y la otra pregunta, la que `fresh_i386` necesita y aquella no contesta:
    /// si el fichero ES un ELF32 / `EM_386`. Las dos difieren exactamente en
    /// lo que no se puede leer, y ahi esta el fallo silencioso que esto cierra:
    /// un artefacto a medio escribir pasaba la primera y la caché lo daba por
    /// bueno.
    #[test]
    fn ser_un_elf_de_i386_es_otra_pregunta_que_no_venir_de_otro_arco() {
        let mut i386 = elf64(EM_386);
        i386[4] = 1;
        let bueno = scratch("i386_estricto.elf", &i386);
        assert!(es_un_elf_de_i386(&bueno));
        assert!(cached_for_i386(&bueno));

        // Donde se separan: lo que no se puede leer es RANCIO aqui y pasa alli.
        for (nombre, bytes) in [
            ("script_estricto", &b"#!/bin/sh\necho\n"[..]),
            ("corto_estricto", &b"\x7fELF"[..]),
            ("vacio_estricto", &b""[..]),
        ] {
            let p = scratch(nombre, bytes);
            assert!(!es_un_elf_de_i386(&p), "{nombre}");
            assert!(cached_for_i386(&p), "{nombre}");
        }
        assert!(!es_un_elf_de_i386(Path::new("/no/existe/i386-dyn")));

        // Y donde coinciden: un ELF de otra clase o de otra maquina no es ni
        // una cosa ni la otra.
        assert!(!es_un_elf_de_i386(&scratch(
            "i386_en_64_estricto.elf",
            &elf64(EM_386)
        )));
        assert!(!es_un_elf_de_i386(&scratch(
            "host_estricto.elf",
            &elf64(EM_X86_64)
        )));
    }

    /// Solo la cabecera: con 20 bytes exactos ya se lee la maquina, asi que el
    /// barrido no carga en memoria el firmware ni los assets de la rootfs.
    #[test]
    fn solo_se_leen_los_veinte_primeros_bytes() {
        let mut v = elf64(EM_AARCH64);
        v.truncate(20);
        assert_eq!(elf_machine(&scratch("justo20.elf", &v)), Some(EM_AARCH64));
        v.truncate(19);
        assert_eq!(elf_machine(&scratch("corto19.elf", &v)), None);
    }

    /// Y el que cierra el circulo: un binario del host dentro de una rootfs
    /// cruzada. Es como se enlazaron las herramientas de `tools/` con el `ld`
    /// del anfitrion.
    #[test]
    fn un_binario_del_host_en_una_rootfs_cruzada_se_acusa() {
        let r = LinuxRootfs::with_variant(Arch::Aarch64, crate::variant::Variant::Desktop);
        let root = rootfs_sana("cruzada", Arch::Aarch64, 183);
        // El init esta bien; lo que se cuela es una herramienta del host.
        fs::create_dir_all(root.join("usr").join("bin")).unwrap();
        fs::write(root.join("usr").join("bin").join("lunarbar"), elf64(62)).unwrap();
        let p = r.check_elf_machines(&root);
        assert_eq!(
            p.len(),
            1,
            "{:?}",
            p.iter().map(|x| &x.0).collect::<Vec<_>>()
        );
        assert!(
            p[0].0.contains("lunarbar") && p[0].0.contains("x86_64"),
            "{}",
            p[0].0
        );
    }

    /// Una rootfs sin un solo ELF no es una rootfs: es un arbol de ficheros de
    /// configuracion, y pasaria las otras dos comprobaciones.
    #[test]
    fn una_rootfs_sin_ningun_elf_se_acusa() {
        let r = LinuxRootfs::new(Arch::X86_64);
        let root = std::env::temp_dir()
            .join("eclipse-verify-rootfs")
            .join("vacia");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::write(root.join("etc").join("hosts"), b"127.0.0.1 localhost\n").unwrap();
        let p = r.check_elf_machines(&root);
        assert_eq!(p.len(), 1);
        assert!(p[0].0.contains("no hay un solo ELF"), "{}", p[0].0);
    }

    /// Los enlaces no se siguen. Un rootfs esta lleno de ellos y sus destinos
    /// se resuelven DENTRO del sistema arrancado, no desde aqui: seguirlos da
    /// vueltas, cuenta el mismo ELF dos veces y, en un enlace absoluto o
    /// colgado, sale del arbol o revienta la lectura.
    #[test]
    fn los_enlaces_no_se_siguen() {
        let r = LinuxRootfs::with_variant(Arch::Aarch64, crate::variant::Variant::Desktop);
        let root = rootfs_sana("enlaces", Arch::Aarch64, 183);
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        // Un enlace colgado: seguirlo seria un error de lectura.
        #[cfg(unix)]
        std::os::unix::fs::symlink("no-existe", bin.join("colgado")).unwrap();
        // Y un enlace absoluto al ELF del host que ejecuta los tests: dentro
        // del sistema arrancado esa ruta es otra cosa, asi que mirarla aqui es
        // mirar la maquina equivocada.
        let fuera = root.parent().unwrap().join("binario-del-host");
        fs::write(&fuera, elf64(62)).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&fuera, bin.join("absoluto")).unwrap();

        assert!(
            r.check_elf_machines(&root).is_empty(),
            "un enlace no es un binario nuestro"
        );
    }

    /// Las suites traidas de fuera no son nuestras y no se miran: si se
    /// mirasen, un `libc-test` del host enrojeceria cada construccion cruzada
    /// y la comprobacion se apagaria por inservible.
    #[test]
    fn las_suites_ajenas_no_se_miran() {
        let r = LinuxRootfs::with_variant(Arch::Aarch64, crate::variant::Variant::Desktop);
        let root = rootfs_sana("suites", Arch::Aarch64, 183);
        for suite in ["libc-test", "other-test"] {
            let d = root.join(suite);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("ajeno"), elf64(62)).unwrap();
        }
        assert!(r.check_elf_machines(&root).is_empty());
    }

    #[test]
    fn cada_arco_lleva_el_e_machine_de_elf_h() {
        assert_eq!(expected_machine(Arch::X86_64), 62);
        assert_eq!(expected_machine(Arch::Aarch64), 183);
        assert_eq!(expected_machine(Arch::Riscv64), 243);
        assert_eq!(machine_name(243), "riscv");
        assert_eq!(machine_name(62), "x86_64");
        assert_eq!(machine_name(183), "aarch64");
        assert_eq!(machine_name(0), "desconocida");
    }
}

/// Las redes de este arreglo viven en sitios que un refactor puede dejar sin
/// llamante sin que nada se queje: la llamada a `verify()` dentro de
/// `image()`, el interruptor `MEM_DEBUG` del Makefile de zCore, y el job que
/// construye la ISO y la arranca. Si desaparecen, no falla nada --- simplemente
/// volvemos a construir imagenes a ciegas. Asi que se fijan aqui.
#[cfg(test)]
mod cableado_tests {
    use std::process::Command;

    /// Un fichero del arbol, sin sus lineas comentadas.
    ///
    /// Hace falta de verdad: los comentarios de `iso-smoke.sh` explican POR QUE
    /// no se pasa `-enable-kvm`, asi que un grep a pelo lo encuentra en el
    /// comentario y el test pasa con la escotilla puesta. Asi se perdio ya una
    /// red: `// self.verify();` sobrevivio a su propio test.
    fn sin_comentarios(rel: &str, marca: &str) -> String {
        let texto = std::fs::read_to_string(crate::PROJECT_DIR.join(rel))
            .unwrap_or_else(|e| panic!("no se pudo leer {rel}: {e}"));
        texto
            .lines()
            .filter(|l| !l.trim_start().starts_with(marca))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// El valor que `make` resuelve DE VERDAD para una variable, con los
    /// `ifeq` ya aplicados. Mas fuerte que grepear el fichero: un `ifeq` mal
    /// anidado grepea igual de bien y no añade la feature.
    fn zcore_features(extra: &[&str]) -> String {
        let out = Command::new("make")
            .current_dir(crate::PROJECT_DIR.join("zCore"))
            .arg("--no-print-directory")
            .arg("--eval=print-%: ; @echo $($*)")
            .arg("print-features")
            .args(extra)
            .output()
            .expect("make no se ha podido ejecutar");
        assert!(
            out.status.success(),
            "make print-features {extra:?} fallo: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// `MEM_DEBUG=1` tiene que llegar a la feature `mem-debug`, y no estar
    /// puesta cuando no se pide. Esta feature estuvo escrita y sin interruptor
    /// desde que nacio: el agujero que esto tapa.
    #[test]
    fn mem_debug_enciende_la_feature_y_solo_cuando_se_pide() {
        // Sin pedirla no aparece, en NINGUN arco: la puerta de arquitectura de
        // abajo esta dentro del `ifeq`, asi que un build normal de aarch64 o
        // riscv64 no puede tropezar con su `$(error)`.
        for arch in ["x86_64", "aarch64", "riscv64"] {
            let sin = zcore_features(&[&format!("ARCH={arch}")]);
            assert!(
                !sin.split_whitespace().any(|f| f == "mem-debug"),
                "mem-debug no se pidio y aparece en {arch}: {sin}"
            );
        }
        let con = zcore_features(&["ARCH=x86_64", "MEM_DEBUG=1"]);
        assert!(
            con.split_whitespace().any(|f| f == "mem-debug"),
            "MEM_DEBUG=1 no llego a la feature: {con}"
        );
    }

    /// Y en las otras dos arquitecturas tiene que llegar igual: hasta la
    /// tanda 16 las sondas solo vivian en `memory_x86_64.rs` y pedirla en
    /// aarch64 o riscv64 era un `$(error)`; ahora `memory.rs` lleva las suyas
    /// (cuarentena, canario, candado y validador del buddy), asi que un
    /// `MEM_DEBUG=1` en riscv64 que NO encendiera la feature daria una imagen
    /// sin depuracion de memoria y con cara de tenerla.
    #[test]
    fn mem_debug_llega_a_la_feature_en_las_tres_arquitecturas() {
        for arch in ["x86_64", "aarch64", "riscv64"] {
            let con = zcore_features(&[&format!("ARCH={arch}"), "MEM_DEBUG=1"]);
            assert!(
                con.split_whitespace().any(|f| f == "mem-debug"),
                "MEM_DEBUG=1 ARCH={arch} no llego a la feature: {con}"
            );
        }
    }

    /// Lo que `make` haria DE VERDAD para un objetivo, en seco (`-n`), con
    /// `have_vfat` forzado para que el test no dependa de que el runner tenga
    /// mtools. Las recetas salen con los `ifeq` ya aplicados, que es lo que
    /// importa: un `define` colocado fuera del `ifeq` del arco grepea igual
    /// de bien y no entra en el objetivo.
    fn zcore_dry_run(target: &str) -> String {
        let out = Command::new("make")
            .current_dir(crate::PROJECT_DIR.join("zCore"))
            .arg("--no-print-directory")
            .arg("-n")
            .args([
                "ARCH=x86_64",
                "MODE=release",
                "LINUX=1",
                "TEST=1",
                "have_vfat=yes",
            ])
            .arg(target)
            .output()
            .expect("make no se ha podido ejecutar");
        assert!(
            out.status.success(),
            "make -n {target} fallo: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    /// La imagen ESP de x86_64 (`esp.img`, un `dd` de ~3 GiB, `mkfs.vfat` y
    /// un `mcopy` del arbol entero) la tiene que construir `build`, DESPUES
    /// de copiar el initramfs al arbol, y no solo `justrun`. Los arneses
    /// (`scripts/linux_other_test.py`, `scripts/linux_libc_test.py`) hacen un
    /// `build` sin cronometrar y luego un `justrun` POR CASO bajo un
    /// presupuesto de 60 s que tambien paga UEFI y el arranque del nucleo
    /// (~22 s en un runner): mientras la imagen solo se construia en
    /// `justrun`, el primer caso de `Linux Other Test Baremetal (x86_64)`
    /// (`/bin/busybox?cal`) era un TIMEOUT en cada tirada y los otros nueve
    /// pasaban en 21-27 s.
    #[test]
    fn la_imagen_esp_se_construye_en_build_y_no_solo_en_cada_justrun() {
        let build = zcore_dry_run("build");
        let copia = build
            .find("esp/EFI/zCore/initramfs.img")
            .expect("build no copia el initramfs al arbol de la ESP");
        let imagen = build
            .find("mkfs.vfat -F 32")
            .expect("build no construye esp.img: el primer caso de cada tirada la pagaria");
        assert!(
            copia < imagen,
            "build construye esp.img ANTES de copiar el initramfs, asi que la imagen sale sin el"
        );
        // Y `justrun` sigue llevando la receta, por un `make run` tras tocar
        // el arbol a mano: con la imagen ya hecha toma la rama barata.
        assert!(
            zcore_dry_run("justrun").contains("mkfs.vfat -F 32"),
            "justrun ya no refresca esp.img"
        );
    }

    /// El valor que `make` resuelve para `CMDLINE`, con los `ifeq` aplicados.
    fn zcore_cmdline(extra: &[&str]) -> String {
        let out = Command::new("make")
            .current_dir(crate::PROJECT_DIR.join("zCore"))
            .arg("--no-print-directory")
            .arg("--eval=print-%: ; @echo $($*)")
            .arg("print-CMDLINE")
            .args(extra)
            .output()
            .expect("make no se ha podido ejecutar");
        assert!(
            out.status.success(),
            "make print-CMDLINE {extra:?} fallo: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Un arranque de pruebas (`TEST=1`) no levanta escritorio: la cmdline
    /// lleva `desktop=none` en las tres arquitecturas, y un arranque normal
    /// no lleva `desktop=` (en hardware real manda `/etc/eclipse/desktop`).
    /// `DESKTOP=` explicito sigue ganando, que es lo que usa `make qemu`.
    #[test]
    fn un_arranque_de_pruebas_no_levanta_escritorio() {
        for arch in ["x86_64", "aarch64", "riscv64"] {
            let arch = format!("ARCH={arch}");
            let test = zcore_cmdline(&[&arch, "LINUX=1", "TEST=1"]);
            assert!(
                test.split(':').any(|t| t == "desktop=none"),
                "TEST=1 {arch} arranca con escritorio: {test}"
            );
            let normal = zcore_cmdline(&[&arch, "LINUX=1"]);
            assert!(
                !normal.contains("desktop="),
                "sin TEST=1 {arch} fuerza una sesion: {normal}"
            );
            let xorg = zcore_cmdline(&[&arch, "LINUX=1", "TEST=1", "DESKTOP=xorg"]);
            assert!(
                xorg.split(':').any(|t| t == "desktop=xorg"),
                "DESKTOP=xorg no gana a TEST=1 en {arch}: {xorg}"
            );
        }
    }

    /// Las 22 caches de artefactos tienen que seguir pasando por
    /// `cached_for_target`. Perder una no falla nada: simplemente esa
    /// herramienta vuelve a poder llegar a la rootfs con el arco del build
    /// anterior, que es el fallo que vino a tapar. Y el autor de la numero 23
    /// no tiene por que saber que la puerta existe, asi que la cuenta se
    /// comprueba aqui en vez de confiar en que se acuerde.
    ///
    /// Se leen VARIOS ficheros: una cache que se mude a un modulo hermano
    /// (`portal.rs` se llevo la de `eclipse-dbusd`, `i386.rs` las tres de las
    /// sondas de 32 bits) saldria de la cuenta sin que nada lo dijera, que es
    /// justo el agujero que esto tapa --- y de hecho la mudanza de `i386.rs`
    /// dejo este test rojo en la CI, que es lo que tenia que pasar.
    #[test]
    fn toda_cache_de_artefacto_pasa_por_la_puerta_del_arco() {
        let linux = crate::PROJECT_DIR.join("xtask").join("src").join("linux");
        let src: String = [
            "mod.rs",
            "portal.rs",
            "i386.rs",
            "panel/lunarpagina.rs",
            "panel/lunargaleria.rs",
        ]
        .iter()
        .map(|f| std::fs::read_to_string(linux.join(f)).unwrap())
        .collect::<Vec<_>>()
        .join("\n");

        // Las que comparan contra un `source` suelto. La condicion se junta
        // en una linea antes de mirarla: una puerta que no cabe en 100
        // columnas la reparte `rustfmt` en varias, y leer linea a linea la
        // daba por inexistente --- que es peor que no comprobarla, porque
        // tambien deja de verse la que falta de verdad.
        let mut sin_puerta = Vec::new();
        let mut condicion: Option<(usize, String)> = None;
        for (n, l) in src.lines().enumerate() {
            let t = l.trim();
            let (inicio, texto) = match condicion.take() {
                Some((inicio, texto)) => (inicio, texto + " " + t),
                None if t.starts_with("if ") => (n + 1, t.to_string()),
                None => continue,
            };
            if !texto.ends_with('{') {
                condicion = Some((inicio, texto));
                continue;
            }
            if texto.contains(".is_file()")
                && texto.contains("source.is_file()")
                && !texto.contains("cached_for_")
            {
                sin_puerta.push(inicio);
            }
        }
        assert!(
            sin_puerta.is_empty(),
            "caches sin comprobar el arco, en las lineas {sin_puerta:?} de mod.rs: \
             añade `&& self.cached_for_target(&<artefacto>)` a la condicion"
        );

        // Y la cuenta, para que quitar una puerta se note aunque su `if`
        // cambie de forma. Si añades una cache nueva --con su puerta-- sube
        // este numero. (Eran 27; las cuatro de SilverSurfer se fueron con
        // el navegador el 26-nov-2026. La 24 es `eclipse-logind`, el cuarto
        // binario del paquete del bus, el 21-dic-2026. La 25 es
        // `lunarpagina`, el primer programa de LunUI en la imagen, el
        // 29-dic-2026; vive en panel/lunarpagina.rs y se cuenta aqui. La 26
        // es `lunargaleria`, la galeria de LunUI, el 31-dic-2026, en
        // panel/lunargaleria.rs.)
        let puertas = src.matches("self.cached_for_target(").count();
        assert_eq!(
            puertas, 26,
            "las puertas del arco eran 26 y ahora son {puertas}: si has añadido \
             una cache con la suya, sube el numero; si has quitado una puerta, no"
        );

        // Y la variante para un artefacto cuya maquina no es la del build.
        // Si aparece una segunda, es que alguien ha eximido otra cache de la
        // puerta normal, y eso se mira a mano antes de subir el numero.
        let ajenas = src.matches("verify::cached_for_i386(").count();
        assert_eq!(
            ajenas, 1,
            "las puertas de maquina ajena eran 1 y ahora son {ajenas}: la unica \
             esta dentro de `fresh_i386` (en `i386.rs` desde la tanda 41), que \
             es por donde pasan las caches de `tools/i386-hello`, \
             `tools/i386-dyn` y `tools/i386-glibc`, ELF32 a proposito las tres"
        );
    }

    /// `make image` tiene que verificar la rootfs sin que nadie se acuerde de
    /// pedirlo. Si esta llamada se cae, la comprobacion sigue existiendo y ya
    /// no corre: exactamente la forma del fallo que vino a tapar.
    #[test]
    fn image_verifica_la_rootfs_que_acaba_de_construir() {
        let src = std::fs::read_to_string(
            crate::PROJECT_DIR
                .join("xtask")
                .join("src")
                .join("linux")
                .join("image.rs"),
        )
        .unwrap();
        let cuerpo = src
            .split_once("pub fn image(&self) {")
            .expect("image() ya no se llama asi")
            .1;
        // Por LINEAS y descartando comentarios: `// self.verify();` contiene
        // el mismo texto, y comentar la llamada es justo como se pierde una
        // red de seguridad sin que nada se queje.
        let viva = |aguja: &str| {
            cuerpo.lines().position(|l| {
                let l = l.trim_start();
                !l.starts_with("//") && l.contains(aguja)
            })
        };
        let make =
            viva("self.make(false);").expect("image() ya no construye la rootfs con make(false)");
        let verify = viva("self.verify();")
            .expect("image() ya no verifica la rootfs: la red de seguridad esta sin llamante");
        assert!(
            verify > make,
            "verify() tiene que ir DESPUES de construir la rootfs, no antes"
        );
    }

    /// La ISO que se distribuye tiene que construirse Y arrancarse en cada
    /// tirada. `make release` la sacaba y nadie la encendia: los tres fallos
    /// que la dejaron inservible en arm64 no los caza compilar.
    #[test]
    fn el_job_de_la_iso_la_construye_y_la_arranca() {
        let wf = sin_comentarios(".github/workflows/build.yml", "#");
        assert!(wf.contains("\n  iso:\n"), "no hay job `iso` en Build CI");
        assert!(
            wf.contains("make release ARCHS=x86_64 VARIANTS=minimal"),
            "el job no construye la ISO"
        );
        assert!(
            wf.contains("scripts/iso-smoke.sh"),
            "la ISO se construye y no se arranca, que es el agujero de antes"
        );
    }

    /// El patron que espera el humo tiene que ser una linea que escriba
    /// **eclipse-init**, no un prompt ni un «ok».
    ///
    /// Lo que fallo en arm64 fue que busybox tomo el relevo de PID 1 en
    /// silencio, y busybox arranca igual de bien: un patron generico habria
    /// dado por buena justo la imagen rota.
    #[test]
    fn el_humo_espera_una_linea_que_solo_escribe_init() {
        let sh = sin_comentarios("scripts/iso-smoke.sh", "#");
        let patron = sh
            .lines()
            .find_map(|l| l.trim().strip_prefix("PATRON='")?.strip_suffix('\''))
            .expect("iso-smoke.sh sin PATRON por defecto")
            .to_string();
        assert!(
            !patron.is_empty(),
            "un patron vacio lo encuentra `grep` en cualquier consola"
        );
        let init =
            std::fs::read_to_string(crate::PROJECT_DIR.join("tools/eclipse-init/src/main.rs"))
                .expect("no se pudo leer eclipse-init");
        assert!(
            init.contains(&patron),
            "eclipse-init no escribe nunca «{patron}»: el humo esperaria algo \
             que no llega, o peor, algo que tambien dice otro PID 1"
        );
    }

    /// Las dos escotillas que hacen que el humo falle por el entorno y no por
    /// la ISO: `-enable-kvm` (que en un runner sin `/dev/kvm` saca a QEMU con 1
    /// sin explicar nada) y menos de 4 GiB (con 2 GiB `rboot` muere en
    /// `OutOfFrames` antes de la primera linea de kernel, y eso se lee como una
    /// ISO rota).
    #[test]
    fn el_humo_no_pide_kvm_y_arranca_con_cuatro_gigas() {
        let sh = sin_comentarios("scripts/iso-smoke.sh", "#");
        assert!(
            !sh.contains("-enable-kvm"),
            "iso-smoke.sh pide KVM y en CI no hay /dev/kvm"
        );
        let mem = sh
            .lines()
            .find_map(|l| l.trim().strip_prefix("MEM="))
            .expect("iso-smoke.sh sin MEM por defecto")
            .trim()
            .to_string();
        let gigas: u32 = mem
            .strip_suffix('G')
            .unwrap_or("0")
            .parse()
            .unwrap_or_else(|_| panic!("MEM por defecto ilegible: {mem}"));
        assert!(gigas >= 4, "MEM por defecto es {mem} y rboot necesita 4G");
    }
}
