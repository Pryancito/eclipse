//! Lo que una accion se vuelve en la maquina: que se lee antes y que orden se
//! lanza.
//!
//! Aqui esta la frontera. Por arriba entra una [`Accion`], que es un valor de
//! un enumerado cerrado; por abajo sale una [`Orden`], que es **un programa y
//! sus argumentos, sin interprete de por medio**: no se construye una linea de
//! consola con nada que haya escrito el modelo, asi que no hay nada que
//! entrecomillar ni un `;` que pueda colarse. La unica excepcion es el
//! volumen, que es una cadena de tres programas alternativos (`pactl`,
//! `amixer`, `wpctl`) con `||`, y esa cadena **la escribe lunarbar, no
//! nosotros**, con el numero ya acotado a 0..=100 por la gramatica y por
//! `valor_valido`.
//!
//! Y quien hace de verdad el cambio son los guiones que ya existen —
//! `eclipse-look`, `eclipse-locale`, `eclipse-kbd`, `eclipse-tz` — que son los
//! mismos que usan el menu de labwc y los atajos del escritorio. LunarAI no
//! escribe `/etc/eclipse/*` por su cuenta: si lo hiciera, el ajuste quedaria
//! guardado pero sin aplicarse a la sesion que esta corriendo, que es
//! justamente la mitad que hace cada uno de esos guiones.

use std::path::{Path, PathBuf};

use crate::catalogo::Accion;

/// Donde viven los ajustes guardados. Un parametro y no una constante porque
/// es lo que permite probar la lectura sin un `/etc` de verdad.
pub const ETC: &str = "/etc/eclipse";

/// Una orden que se va a lanzar.
#[derive(Clone, Debug, PartialEq)]
pub enum Orden {
    /// Un programa y sus argumentos, lanzado **sin consola**.
    Programa { programa: String, args: Vec<String> },
    /// Una linea para `sh -c`, lanzada **sin esperar**: es un programa que
    /// abre una ventana y se queda vivo mientras la persona lo usa.
    Consola(String),
    /// Una linea para `sh -c` que **se espera**, como se espera un guion de
    /// ajustes.
    ///
    /// Es una cadena de tres herramientas alternativas (`pactl || amixer ||
    /// wpctl`) y por eso no puede ser un programa con argumentos. **Lo que no
    /// puede ser es «y adios»**: Moebius pidio «pon el volumen a la mitad», se
    /// le dijo «hecho» y el volumen siguio al 75 %. Lanzada y olvidada, nadie
    /// mira si la orden existia siquiera.
    ConsolaEspera(String),
    /// La accion no lanza nada (`por_que_va_lento` solo lee).
    Nada,
}

impl Orden {
    /// Como se escribiria en un terminal, para decirlo y para los tests.
    pub fn dicha(&self) -> String {
        match self {
            Orden::Programa { programa, args } => {
                let mut s = programa.clone();
                for a in args {
                    s.push(' ');
                    s.push_str(a);
                }
                s
            }
            Orden::Consola(s) | Orden::ConsolaEspera(s) => s.clone(),
            Orden::Nada => String::new(),
        }
    }
}

/// La orden que aplica `a`.
///
/// Funcion pura: lo que se lanza se puede mirar en un test sin tocar la
/// maquina, que es la mitad del valor de tenerlo separado de [`ejecuta`].
pub fn orden_de(a: &Accion) -> Orden {
    let prog = |p: &str, args: &[&str]| Orden::Programa {
        programa: p.into(),
        args: args.iter().map(|s| s.to_string()).collect(),
    };
    match a {
        Accion::Tema { nombre } => prog("eclipse-look", &[nombre]),
        // El fondo pasa por `eclipse-fondo` por lo mismo que el tema por
        // `eclipse-look`: ese guion es quien escribe `/etc/eclipse/wallpaper`
        // **y** quien releva a lunarbg, que es la mitad que hace que el cambio
        // se vea en la sesion que esta corriendo.
        Accion::FondoDelTema => prog("eclipse-fondo", &["tema"]),
        Accion::FondoDeColor { color } => Orden::Programa {
            programa: "eclipse-fondo".into(),
            args: vec![format!("color:{color}")],
        },
        // **El modelo escribe el NOMBRE, la ruta sale de la tabla** que leyo
        // el escaneo, igual que la orden de `abre`. Una ruta absoluta se deja
        // pasar porque la escribimos nosotros: es por donde entra el deshacer,
        // que lee de `/etc/eclipse/wallpaper` lo que habia puesto antes.
        Accion::FondoDeImagen { imagen } => match ruta_de_imagen(imagen) {
            Some(r) => Orden::Programa {
                programa: "eclipse-fondo".into(),
                args: vec![format!("imagen:{}", r.display())],
            },
            None => Orden::Nada,
        },
        Accion::Idioma { cual } => prog("eclipse-locale", &[cual]),
        Accion::Teclado { cual } => prog("eclipse-kbd", &[cual]),
        Accion::ZonaHoraria { cual } => prog("eclipse-tz", &[cual]),
        // La cadena de tres herramientas es la de lunarbar, la misma que usa
        // el control de volumen de la barra: una segunda copia aqui seria un
        // segundo sitio donde arreglar el dia que una maquina solo tenga
        // `wpctl`.
        Accion::Volumen { por_ciento } => {
            Orden::ConsolaEspera(lunarbar::sysinfo::set_volume_cmd(*por_ciento as u32))
        }
        Accion::Silencio { activa } => {
            Orden::ConsolaEspera(lunarbar::sysinfo::set_mute_cmd(*activa))
        }
        // Lo que arranca un programa es su propia linea `Exec=`, ya despojada
        // de los `%f`/`%U` por lunarbar; de ahi que esto SI sea una consola...
        // salvo que no lo es: el escaneo da la orden entera y se lanza con
        // `sh -c` como la lanza el menu del panel. Ver `programas::orden`.
        Accion::Abre { programa } => match crate::programas::orden_de(programa) {
            Some(cmd) => Orden::Consola(cmd),
            None => Orden::Nada,
        },
        Accion::PorQueVaLento => Orden::Nada,
        Accion::Apaga { reinicia } => prog(if *reinicia { "reboot" } else { "poweroff" }, &[]),
    }
}

/// La ruta de una imagen nombrada en una accion.
///
/// Un nombre se busca en el escaneo; una ruta absoluta es nuestra y se usa
/// tal cual (ver [`antes_de`]). Lo que no puede pasar es que una cadena del
/// modelo llegue aqui siendo una ruta: la gramatica solo le deja nombres.
fn ruta_de_imagen(imagen: &str) -> Option<PathBuf> {
    if imagen.starts_with('/') {
        return Some(PathBuf::from(imagen));
    }
    crate::fondos::ruta_de(imagen)
}

/// Lanzar la orden y esperar a que acabe, menos las que abren una ventana.
///
/// Se espera a proposito en los ajustes: `eclipse-look` reconfigura labwc y
/// reinicia la barra, y decir «hecho» antes de que el guion haya terminado es
/// decirlo antes de que sea verdad. Lo que no se espera es un programa que
/// abre una ventana, que se queda vivo mientras la persona lo usa.
pub fn ejecuta(o: &Orden) -> Result<(), String> {
    match o {
        Orden::Nada => Ok(()),
        Orden::Programa { programa, args } => {
            let salida = std::process::Command::new(programa)
                .args(args)
                .output()
                .map_err(|e| format!("no se pudo lanzar {programa}: {e}"))?;
            if salida.status.success() {
                return Ok(());
            }
            // Lo que el guion dijo, no solo su numero de salida: `eclipse-look`
            // y compania imprimen por que se quejan, y sin eso el viaje de
            // vuelta es a su maquina.
            let err = String::from_utf8_lossy(&salida.stderr);
            Err(format!(
                "{programa} fallo ({}){}",
                salida.status,
                match err.trim() {
                    "" => String::new(),
                    t => format!(": {t}"),
                }
            ))
        }
        Orden::Consola(linea) => {
            lunarbar::proc::spawn_detached(linea);
            Ok(())
        }
        // **Esperada, y con su queja.** `spawn_detached` envuelve la linea en
        // `{ ... } &` y vuelve enseguida: sirve para abrir una ventana y no
        // para cambiar un ajuste, porque nadie se entera de si la orden fallo
        // ni de si llego a correr antes de que el proceso acabara.
        Orden::ConsolaEspera(linea) => {
            let salida = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(linea)
                .output()
                .map_err(|e| format!("no se pudo lanzar /bin/sh: {e}"))?;
            if salida.status.success() {
                return Ok(());
            }
            let err = String::from_utf8_lossy(&salida.stderr);
            Err(format!(
                "ninguna de las herramientas de sonido pudo ({}){}",
                salida.status,
                match err.trim() {
                    "" => String::new(),
                    t => format!(": {t}"),
                }
            ))
        }
    }
}

/// El valor de `clave` en un fichero de ajustes de Eclipse.
///
/// **El primero gana**, aunque no valga, por lo mismo que `look_from_text` de
/// lunarbar: un fichero con dos lineas de la misma clave ya es un error que
/// alguien tiene que ver, y saltar a la segunda lo esconde. Se salta lo que
/// esta comentado y se admiten espacios alrededor del `=`, que es como los
/// escribe una persona en un terminal.
pub fn valor(texto: &str, clave: &str) -> Option<String> {
    for linea in texto.lines() {
        let l = linea.trim();
        if l.starts_with('#') {
            continue;
        }
        let Some((k, v)) = l.split_once('=') else {
            continue;
        };
        if k.trim() == clave {
            let v = v.trim();
            return (!v.is_empty()).then(|| v.to_string());
        }
    }
    None
}

/// Lo que hay guardado ahora para `clave` en `<etc>/<fichero>`.
pub fn guardado(etc: &Path, fichero: &str, clave: &str) -> Option<String> {
    let texto = std::fs::read_to_string(etc.join(fichero)).ok()?;
    valor(&texto, clave)
}

/// Donde mirar: el fichero y la clave de cada ajuste.
///
/// Una tabla y no un `match` con rutas desperdigadas porque es lo que hace
/// que `antes_de` y los tests miren el mismo sitio.
pub fn donde(a: &Accion) -> Option<(&'static str, &'static str)> {
    match a {
        Accion::Tema { .. } => Some(("look", "look")),
        Accion::FondoDeColor { .. } | Accion::FondoDeImagen { .. } | Accion::FondoDelTema => {
            Some(("wallpaper", "origen"))
        }
        Accion::Idioma { .. } => Some(("locale", "lang")),
        Accion::Teclado { .. } => Some(("keyboard", "layout")),
        Accion::ZonaHoraria { .. } => Some(("timezone", "tz")),
        _ => None,
    }
}

/// **La accion que vuelve a dejar las cosas como estan ahora.**
///
/// Esto es «deshacer»: no una operacion inversa inventada, sino la MISMA
/// accion con el valor de antes. Asi deshacer recorre exactamente el mismo
/// camino que hacer — los mismos guiones, la misma sesion reconfigurada — en
/// vez de ser un segundo mecanismo que se estropea sin que nadie lo note.
///
/// `None` cuando no hay nada que restaurar: `abre`, `apaga` y
/// `por_que_va_lento` no tenian un valor antes, y un ajuste que nunca se ha
/// tocado no tiene fichero (ahi el valor de antes es «el que trae la imagen»,
/// y volver a ponerlo a mano seria guardar como elegido algo que no se
/// eligio).
pub fn antes_de(a: &Accion, etc: &Path) -> Option<Accion> {
    match a {
        Accion::Tema { .. } => guardado(etc, "look", "look").map(|v| Accion::Tema { nombre: v }),
        // **El fondo es el unico ajuste cuyo «antes» tiene valor por defecto
        // conocido**: si no hay fichero o la clave no esta, el fondo que se
        // esta viendo es el del tema, porque es lo que ponen tanto
        // `eclipse-fondo` como lunarbg cuando no hay nada escrito. Con los
        // demas no se puede decir lo mismo (el tema por defecto depende de la
        // imagen), y por eso ahi un ajuste sin tocar no tiene deshacer y aqui
        // si: sin esto, poner un color sobre una maquina recien instalada
        // dejaria el color puesto para siempre.
        Accion::FondoDeColor { .. } | Accion::FondoDeImagen { .. } | Accion::FondoDelTema => {
            Some(de_origen(
                guardado(etc, "wallpaper", "origen")
                    .as_deref()
                    .unwrap_or(""),
            ))
        }
        Accion::Idioma { .. } => {
            guardado(etc, "locale", "lang").map(|v| Accion::Idioma { cual: v })
        }
        Accion::Teclado { .. } => {
            guardado(etc, "keyboard", "layout").map(|v| Accion::Teclado { cual: v })
        }
        Accion::ZonaHoraria { .. } => {
            guardado(etc, "timezone", "tz").map(|v| Accion::ZonaHoraria { cual: v })
        }
        // El volumen no se guarda en /etc: lo lleva la sesion, y quien lo sabe
        // es el servidor de sonido.
        Accion::Volumen { .. } => lunarbar::sysinfo::volume().map(|v| Accion::Volumen {
            por_ciento: v.min(100) as u8,
        }),
        Accion::Silencio { .. } => Some(Accion::Silencio {
            activa: lunarbar::sysinfo::muted(),
        }),
        _ => None,
    }
}

/// La accion que vuelve a poner el fondo que dice un `origen=`.
///
/// Las tres formas son las de lunarbg (`fondo::de_valor`), y lo que no es
/// ninguna de ellas es el fondo del tema, que es lo que lunarbg pinta cuando
/// no entiende el valor: deshacer tiene que dejar la pantalla como estaba, y
/// como estaba era con el fondo del tema.
pub fn de_origen(valor: &str) -> Accion {
    if let Some(c) = valor.trim().strip_prefix("color:") {
        if crate::catalogo::color_valido(c.trim()) {
            return Accion::FondoDeColor {
                color: c.trim().to_string(),
            };
        }
    }
    if let Some(r) = valor.trim().strip_prefix("imagen:") {
        let r = r.trim();
        if r.starts_with('/') {
            return Accion::FondoDeImagen {
                imagen: r.to_string(),
            };
        }
    }
    Accion::FondoDelTema
}

/// **Mirar si el cambio se ve de verdad, despues de hacerlo.**
///
/// Decir «hecho» porque una orden volvio con un cero es decir que se hizo lo
/// que se pidio, y no es lo mismo: Moebius pidio «pon el volumen a la mitad»,
/// se le dijo «hecho» y la barra siguio marcando 75 %. El valor se vuelve a
/// leer **por donde se lee siempre** (el mismo sitio que `antes_de`), que es
/// tambien por donde lo lee el panel.
///
/// `Ok(())` tambien cuando no se puede leer: lo que no se puede leer no se
/// puede desmentir, y gritar «no cambio» en una maquina sin `pactl` seria
/// mentir del otro lado. Lo que vuelve en `Err` es **lo que la maquina dice
/// ahora**, para poder decirlo.
pub fn quedo_hecho(a: &Accion, etc: &Path) -> Result<(), Accion> {
    let Some(ahora) = antes_de(a, etc) else {
        return Ok(());
    };
    if cuadra(a, &ahora) {
        return Ok(());
    }
    Err(ahora)
}

/// Si lo leido es lo que se pidio.
///
/// Dos casos no son una igualdad: el volumen, que el mezclador redondea (se
/// pide 50 y `pactl` contesta 49), y una imagen de fondo, que se pide por
/// NOMBRE y se guarda por RUTA.
pub fn cuadra(pedido: &Accion, ahora: &Accion) -> bool {
    match (pedido, ahora) {
        (Accion::Volumen { por_ciento: p }, Accion::Volumen { por_ciento: q }) => {
            p.abs_diff(*q) <= 3
        }
        (Accion::FondoDeImagen { imagen }, Accion::FondoDeImagen { imagen: puesta }) => {
            imagen == puesta
                || ruta_de_imagen(imagen).is_some_and(|r| r.to_string_lossy() == *puesta)
        }
        _ => pedido == ahora,
    }
}

/// **Dejar escrito el nivel de sonido donde lo mira la barra.**
///
/// El volumen no se guarda en `/etc`: lo lleva la sesion. Pero si se guarda en
/// `~/.local/state/lunar/volume`, y ese fichero hace dos cosas — es lo que la
/// sesion siguiente REPONE al entrar, y es por donde la barra se entera de un
/// cambio que no hizo ella (mira la fecha del fichero una vez por tick, que es
/// un `stat`; preguntarle al mezclador cada segundo seria lanzar `pactl`
/// sesenta veces por minuto). Sin esto, Moebius bajaba el volumen con LunarAI,
/// la barra seguia marcando 75 % y al entrar de nuevo volvia el nivel viejo.
///
/// Se escribe **lo que el mezclador dice despues del cambio**, no lo que se
/// pidio: lo que tiene que quedar guardado es lo que hay.
pub fn apunta_el_volumen() {
    if let Some(v) = lunarbar::sysinfo::volume() {
        lunarbar::sysinfo::vol_remember(v, lunarbar::sysinfo::muted());
    }
}

/// `/etc/eclipse`, o lo que diga `LUNARAI_ETC` (para probarlo sin ser root).
pub fn etc() -> PathBuf {
    std::env::var("LUNARAI_ETC")
        .unwrap_or_else(|_| ETC.into())
        .into()
}

#[cfg(test)]
#[path = "ajustes_tests.rs"]
mod tests;
