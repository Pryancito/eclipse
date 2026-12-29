//! `lunarai` — le dices lo que quieres del sistema y lo hace.
//!
//! La linea de ordenes es todo lo que hay por ahora, y es a proposito: asi se
//! prueba sin reconstruir el rootfs ni la imagen, que es como Moebius prueba
//! Helios. El cajetin del escritorio viene detras, y comparte el de Helios.
//!
//! Aqui no hay logica: la decision esta en `lunarai::modelo`, la lista en
//! `lunarai::catalogo` y lo que cambia la maquina en `lunarai::ajustes`. Esto
//! es quien lo encadena y quien habla con la persona.

use std::io::Write;

use eclipse_i18n::Lang;
use lunarai::ajustes::{self, Orden};
use lunarai::catalogo::{Accion, Nivel};
use lunarai::deshacer::{self, Paso};
use lunarai::modelo::{self, Respuesta};
use lunarai::{fondos, lentitud, programas};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let lang = lunarai::lang();
    match manda(&args, lang) {
        Ok(()) => {}
        Err(e) => {
            eprintln!("lunarai: {e}");
            std::process::exit(1);
        }
    }
}

/// Lo que pide la linea de ordenes.
fn manda(args: &[String], lang: Lang) -> Result<(), String> {
    let mut peticion = String::new();
    let mut solo_dilo = false;
    let mut deshaz = false;
    let mut si = false;
    let mut detallado = false;
    let mut cajetin = false;
    for a in args {
        match a.as_str() {
            "-h" | "--help" => {
                print!("{}", ayuda());
                return Ok(());
            }
            "-V" | "--version" => {
                println!("lunarai {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--dilo" => solo_dilo = true,
            // **Las lineas internas, calladas salvo que se pidan.** En
            // `heliosd` van a un fichero de log; aqui van a la pantalla de
            // quien pidio otra cosa, y la primera que vio Moebius fue
            // «helios: «gemma4» says it can do: ...» encima de «Voy a poner el
            // tema tecno».
            "--detallado" => detallado = true,
            // **El cajetin de Helios**: lo escrito llega por la entrada, una
            // linea; lo que se diga sale por la salida, una linea cada cosa.
            "--cajetin" => cajetin = true,
            "--deshaz" => deshaz = true,
            "--si" => si = true,
            "--que-puedes" => {
                print!("{}", que_puede(lang));
                return Ok(());
            }
            o if o.starts_with('-') => return Err(format!("no conozco «{o}». Prueba --help")),
            o => {
                if !peticion.is_empty() {
                    peticion.push(' ');
                }
                peticion.push_str(o);
            }
        }
    }
    helios::ollama::calla(!detallado);
    let mut voz = Voz::nueva(cajetin, lang);
    if deshaz {
        return vuelve_atras(&mut voz);
    }
    // Lo escrito en el cajetin llega por la entrada, no por argumento: asi no
    // pasa por una linea de ordenes, que es donde una frase con comillas o un
    // `;` se vuelve otra cosa.
    if cajetin && peticion.trim().is_empty() {
        let mut linea = String::new();
        if std::io::stdin()
            .read_line(&mut linea)
            .map_err(|e| format!("no se pudo leer lo que se escribio: {e}"))?
            == 0
        {
            // El cajetin se cerro antes de escribir nada.
            return Ok(());
        }
        peticion = linea.trim().to_string();
        if peticion.is_empty() {
            return Ok(());
        }
    }
    if peticion.trim().is_empty() {
        // **Sin frase y con alguien delante, se pregunta.** Es lo que
        // convierte a LunarAI en algo que se abre desde el menu y no en un
        // binario que hay que saber invocar: el escritorio lo arranca en un
        // terminal y lo primero que hace es preguntar. Sin terminal (una
        // tuberia, un servicio) se escribe la ayuda, como antes.
        if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            return charla(solo_dilo, si, &mut voz);
        }
        print!("{}", ayuda());
        return Ok(());
    }
    decide(&peticion, solo_dilo, si, &mut voz)
}

/// Preguntar una y otra vez, hasta que no haya nada mas que pedir.
///
/// Un fallo de una peticion **no acaba la charla**: que ollama no conteste una
/// vez no es motivo para cerrarle la ventana a quien estaba hablando. Se dice
/// y se vuelve a preguntar.
fn charla(solo_dilo: bool, si: bool, voz: &mut Voz) -> Result<(), String> {
    println!("{}", bienvenida(voz.lang));
    loop {
        print!("> ");
        let _ = std::io::stdout().flush();
        let mut linea = String::new();
        // Fin de fichero (Ctrl-D) es irse, igual que escribir «salir».
        if std::io::stdin()
            .read_line(&mut linea)
            .map_err(|e| format!("no se pudo leer: {e}"))?
            == 0
        {
            println!();
            return Ok(());
        }
        let l = linea.trim();
        if l.is_empty() {
            continue;
        }
        if se_despide(l) {
            return Ok(());
        }
        if let Err(e) = decide(l, solo_dilo, si, voz) {
            eprintln!("lunarai: {e}");
        }
        println!();
    }
}

/// Las palabras con las que se acaba la charla, en las dos lenguas.
fn se_despide(l: &str) -> bool {
    matches!(
        l.to_lowercase().as_str(),
        "salir" | "sal" | "adios" | "adi\u{f3}s" | "exit" | "quit" | "bye" | "q"
    )
}

/// Lo primero que se lee al abrirlo desde el menu.
fn bienvenida(lang: Lang) -> String {
    match lang {
        Lang::Es => format!(
            "LunarAI {} \u{2014} dime que quieres del sistema.\n\
             \x20 «pon el tema tecno», «el fondo azul oscuro», «por que va lento»\n\
             \x20 «lunarai --que-puedes» es la lista entera; «salir» para irse.",
            env!("CARGO_PKG_VERSION")
        ),
        _ => format!(
            "LunarAI {} \u{2014} tell me what you want from the system.\n\
             \x20 «set the tecno look», «a dark blue background», «why is it slow»\n\
             \x20 «lunarai --que-puedes» lists everything; «exit» to leave.",
            env!("CARGO_PKG_VERSION")
        ),
    }
}

/// **Por donde habla LunarAI**: el terminal, o el cajetin de Helios.
///
/// El cajetin lo abre `helios --para /usr/bin/lunarai`, que nos lanza con
/// `--cajetin` y habla con nosotros por las tuberias: una linea con lo que la
/// persona escribio por la entrada, y por la salida una linea cada cosa. Lo
/// acordo el hilo de Helios y es por proceso a proposito — el cajetin vive en
/// SU binario, y nosotros ya dependemos de `helios`, asi que una funcion
/// compartida seria un circulo.
///
/// Tres marcas, y lo demas se ensena tal cual:
///   * `% 42` es el avance;
///   * `? texto` es una pregunta (Intro contesta «si», Esc «no»);
///   * cualquier otra linea se ensena.
///
/// Y **hay que vaciar la tuberia en cada linea**: la salida de Rust va por
/// bloques cuando no es un terminal, asi que sin esto el cajetin no veria el
/// avance hasta el final, que es justo cuando ya no sirve.
struct Voz {
    cajetin: bool,
    lang: Lang,
    ultimo: u8,
}

impl Voz {
    fn nueva(cajetin: bool, lang: Lang) -> Self {
        Voz {
            cajetin,
            lang,
            ultimo: 0,
        }
    }

    /// Una linea para la persona.
    fn dice(&self, linea: &str) {
        println!("{linea}");
        if self.cajetin {
            let _ = std::io::stdout().flush();
        }
    }

    /// Cuanto lleva pensado el modelo.
    ///
    /// En el terminal se reescribe la misma linea en la salida de errores
    /// (son cientos de avisos y la salida normal es lo que paso); en el
    /// cajetin es una linea `%` mas, que es lo que el espera.
    fn avance(&mut self, p: u8) {
        if p == self.ultimo {
            return;
        }
        self.ultimo = p;
        if self.cajetin {
            println!("% {p}");
            let _ = std::io::stdout().flush();
            return;
        }
        eprint!("\r{} {p} %", pensando(self.lang));
        let _ = std::io::stderr().flush();
    }

    /// Borrar el avance del terminal cuando ya hay respuesta.
    fn fin_del_avance(&mut self) {
        self.ultimo = 0;
        if !self.cajetin {
            eprint!("\r                                        \r");
            let _ = std::io::stderr().flush();
        }
    }

    /// Preguntar por algo que no se puede deshacer.
    ///
    /// **Si la entrada se cierra, la respuesta es que no**: en el cajetin eso
    /// es que lo cerraron a medias, y en un terminal que no hay nadie
    /// delante. Ante la duda, no se apaga la maquina.
    fn pregunta(&self, que: &str) -> Result<bool, String> {
        let es = self.lang == Lang::Es;
        if self.cajetin {
            println!("? {que}");
            let _ = std::io::stdout().flush();
        } else {
            print!(
                "{} {} [{}] ",
                match es {
                    true => "Esto no se puede deshacer:",
                    false => "This cannot be undone:",
                },
                que,
                match es {
                    true => "si/no",
                    false => "yes/no",
                }
            );
            let _ = std::io::stdout().flush();
        }
        let mut linea = String::new();
        if std::io::stdin()
            .read_line(&mut linea)
            .map_err(|e| format!("no se pudo leer la respuesta: {e}"))?
            == 0
        {
            return Ok(false);
        }
        Ok(matches!(
            linea.trim().to_lowercase().as_str(),
            "si" | "s\u{ed}" | "s" | "yes" | "y"
        ))
    }
}

/// Preguntarle al modelo y hacer lo que diga.
fn decide(peticion: &str, solo_dilo: bool, si: bool, voz: &mut Voz) -> Result<(), String> {
    let lang = voz.lang;
    let cfg = helios::ollama::Config::default();
    let instalados = programas::instalados();
    let nombres = programas::nombres(&instalados);
    let imagenes = fondos::nombres(&fondos::instaladas());
    let r = {
        let mut avisa = |a: helios::ollama::Avance| voz.avance(a.por_ciento());
        modelo::pregunta(&cfg, peticion, &nombres, &imagenes, lang, &mut avisa)
    };
    voz.fin_del_avance();
    let r = r.map_err(|f| {
        // El bruto al log y no a la pantalla: lo que la persona tiene que leer
        // es la queja, y lo que hace falta para arreglarlo es la respuesta
        // entera. La misma division que en heliosd.
        if !f.bruto.is_empty() {
            eprintln!(
                "lunarai: lo que contesto fue: {}",
                helios::ollama::asomo(&f.bruto, 400)
            );
        }
        f.queja
    })?;
    let (acciones, entendido) = match r {
        Respuesta::NoPuedo { no_puedo, porque } => {
            // La frase, que es lo que la persona tiene que leer...
            voz.dice(no_puedo.trim());
            // ...y la etiqueta a la salida de errores, que es para nosotros:
            // de los motivos, el que mas dice es «eclipse_no_sabe_hacer_eso»,
            // porque es el que nombra lo que le falta al catalogo.
            if !porque.trim().is_empty() {
                eprintln!("lunarai: ({})", porque.trim());
            }
            return Ok(());
        }
        Respuesta::Acciones {
            acciones,
            entendido,
        } => (acciones, entendido),
    };
    // **Lo primero, lo que ha entendido**, antes de tocar nada: es la mitad de
    // lo que Moebius pidio, porque un modelo se equivoca y una frase mal
    // entendida se tiene que poder ver antes que su efecto.
    if !entendido.is_empty() {
        voz.dice(&entendido);
    }
    for a in &acciones {
        voz.dice(&format!("  - {}", a.dicho(lang)));
    }
    if solo_dilo {
        for a in &acciones {
            let o = ajustes::orden_de(a);
            if !matches!(o, Orden::Nada) {
                voz.dice(&format!("    $ {}", o.dicha()));
            }
        }
        return Ok(());
    }
    for a in &acciones {
        haz(a, si, voz)?;
    }
    Ok(())
}

/// Aplicar una accion, con lo que haga falta antes.
fn haz(a: &Accion, si: bool, voz: &mut Voz) -> Result<(), String> {
    let lang = voz.lang;
    if a.nivel() == Nivel::Pregunta && !si && !voz.pregunta(&a.dicho(lang))? {
        voz.dice(match lang {
            Lang::Es => "Lo dejo como esta.",
            _ => "Left as it is.",
        });
        return Ok(());
    }
    // «por que va lento» no cambia nada: es la otra pasada, la que solo lee y
    // explica, y su gramatica no tiene acciones.
    if matches!(a, Accion::PorQueVaLento) {
        return explica(voz);
    }
    // **Lo que habia antes se mira ANTES de cambiarlo**, que es lo unico obvio
    // de todo esto y lo unico que no se puede hacer despues.
    let antes = a
        .cambia_un_ajuste()
        .then(|| ajustes::antes_de(a, &ajustes::etc()))
        .flatten();
    let orden = ajustes::orden_de(a);
    ajustes::ejecuta(&orden)?;
    // **Y se mira si de verdad cambio, antes de decir que si.** Moebius pidio
    // «pon el volumen a la mitad», la orden volvio con un cero, se dijo
    // «hecho» y la barra siguio marcando 75 %: una orden que no falla no es lo
    // mismo que un ajuste que cambia, y la unica forma de saberlo es volver a
    // leerlo por donde lo lee el panel.
    if a.cambia_un_ajuste() {
        if let Err(ahora) = ajustes::quedo_hecho(a, &ajustes::etc()) {
            voz.dice(&format!(
                "  {} {}",
                match lang {
                    Lang::Es => "NO ha cambiado:",
                    _ => "did NOT change:",
                },
                ahora.estado(lang)
            ));
            // La orden, para que se pueda probar a mano: es lo unico que
            // distingue «esa herramienta no esta» de «esta y no hizo nada».
            if !matches!(orden, Orden::Nada) {
                voz.dice(&format!("    $ {}", orden.dicha()));
            }
            // Y no se apunta para deshacer: deshacer un cambio que no se hizo
            // volveria a poner un valor que ya estaba, y el diario diria que
            // paso algo que no paso.
            return Ok(());
        }
    }
    // El sonido se apunta donde lo mira la barra: es lo que la hace enterarse
    // y lo que repone la sesion siguiente.
    if matches!(a, Accion::Volumen { .. } | Accion::Silencio { .. }) {
        ajustes::apunta_el_volumen();
    }
    voz.dice(&format!("  {} {}", hecho(lang), a.dicho(lang)));
    if let Some(antes) = antes {
        let paso = Paso {
            hecho: a.clone(),
            antes,
            cuando: deshacer::ahora(),
        };
        // Que el diario no se pueda escribir no deshace el cambio: se dice y
        // se sigue. Lo contrario seria dejar la maquina cambiada diciendo que
        // fallo.
        if let Err(e) = deshacer::apunta(&paso) {
            eprintln!("lunarai: hecho, pero no se pudo apuntar para deshacer: {e}");
        } else {
            voz.dice(match lang {
                Lang::Es => "  («lunarai --deshaz» lo vuelve a dejar como estaba)",
                _ => "  («lunarai --deshaz» puts it back)",
            });
        }
    }
    Ok(())
}

/// La pasada que mira la maquina y la explica.
fn explica(voz: &mut Voz) -> Result<(), String> {
    let cfg = helios::ollama::Config::default();
    let foto = lentitud::Foto::de_la_maquina();
    let lang = voz.lang;
    let e = {
        let mut avisa = |a: helios::ollama::Avance| voz.avance(a.por_ciento());
        lentitud::pregunta(&cfg, &foto, lang, &mut avisa).map_err(|f| f.queja)?
    };
    voz.fin_del_avance();
    voz.dice(&e.explicacion);
    if !e.consejo.is_empty() {
        voz.dice("");
        voz.dice(&e.consejo);
    }
    Ok(())
}

/// Deshacer el ultimo cambio.
fn vuelve_atras(voz: &mut Voz) -> Result<(), String> {
    let lang = voz.lang;
    let ruta = deshacer::ruta().ok_or("no se sabe donde esta el diario (sin HOME)")?;
    let Some(paso) = deshacer::saca_el_ultimo_en(&ruta)? else {
        voz.dice(match lang {
            Lang::Es => "No hay nada que deshacer.",
            _ => "Nothing to undo.",
        });
        return Ok(());
    };
    voz.dice(&format!(
        "{} {}",
        match lang {
            Lang::Es => "Deshaciendo:",
            _ => "Undoing:",
        },
        paso.hecho.dicho(lang)
    ));
    ajustes::ejecuta(&ajustes::orden_de(&paso.antes))?;
    voz.dice(&format!("  {} {}", hecho(lang), paso.antes.dicho(lang)));
    Ok(())
}

fn pensando(lang: Lang) -> &'static str {
    match lang {
        Lang::Es => "pensando",
        _ => "thinking",
    }
}

fn hecho(lang: Lang) -> &'static str {
    match lang {
        Lang::Es => "hecho:",
        _ => "done:",
    }
}

/// El catalogo, con su nivel, que es lo que contesta `--que-puedes`.
fn que_puede(lang: Lang) -> String {
    let es = lang == Lang::Es;
    let mut s = String::new();
    s.push_str(if es {
        "Lo que LunarAI puede hacer:\n"
    } else {
        "What LunarAI can do:\n"
    });
    let instalados = programas::instalados();
    let muestras: Vec<Accion> = vec![
        Accion::Tema {
            nombre: "tecno".into(),
        },
        Accion::FondoDeColor {
            color: "#102030".into(),
        },
        Accion::FondoDelTema,
        Accion::Idioma { cual: "es".into() },
        Accion::Teclado { cual: "es".into() },
        Accion::ZonaHoraria { cual: "ES".into() },
        Accion::Volumen { por_ciento: 50 },
        Accion::Silencio { activa: true },
        Accion::PorQueVaLento,
        Accion::Apaga { reinicia: false },
    ];
    for a in muestras {
        s.push_str(&format!(
            "  {:<16} {} {}\n",
            a.nombre(),
            match a.nivel() {
                Nivel::Hace =>
                    if es {
                        "[lo hace]      "
                    } else {
                        "[does it]      "
                    },
                Nivel::Pregunta =>
                    if es {
                        "[pregunta]     "
                    } else {
                        "[asks first]   "
                    },
            },
            a.dicho(lang)
        ));
    }
    s.push_str(&format!(
        "  {:<16} {} {}\n",
        "abre",
        if es {
            "[lo hace]      "
        } else {
            "[does it]      "
        },
        if es {
            format!("abrir uno de los {} programas instalados", instalados.len())
        } else {
            format!("open one of the {} installed programs", instalados.len())
        }
    ));
    let imagenes = fondos::instaladas();
    s.push_str(&format!(
        "  {:<16} {} {}\n",
        "fondo_de_imagen",
        if es {
            "[lo hace]      "
        } else {
            "[does it]      "
        },
        if es {
            format!(
                "poner de fondo una de las {} imagenes que hay",
                imagenes.len()
            )
        } else {
            format!(
                "set one of the {} pictures here as the background",
                imagenes.len()
            )
        }
    ));
    s.push_str(if es {
        "\nNo toca el nucleo, el arranque, las particiones ni las contrasenas:\n\
         no estan en la lista, asi que no hay nada que elegir.\n"
    } else {
        "\nIt does not touch the kernel, the boot, the partitions or the\n\
         passwords: they are not on the list, so there is nothing to pick.\n"
    });
    s
}

fn ayuda() -> String {
    format!(
        "lunarai {} — el agente de Eclipse OS\n\
         \n\
         uso: lunarai [opciones] «lo que quieres»\n\
         \n\
         \x20 lunarai \"pon el tema tecno\"\n\
         \x20 lunarai \"el teclado en espanol y el volumen a la mitad\"\n\
         \x20 lunarai \"por que va lento\"\n\
         \n\
         opciones:\n\
         \x20 --dilo         dice lo que haria, sin hacerlo\n\
         \x20 --deshaz       vuelve atras el ultimo cambio\n\
         \x20 --si           no pregunta en lo que pregunta antes\n\
         \x20 --detallado    ensena ademas las lineas internas\n\
         \x20 --cajetin      habla por tuberias con el cajetin de Helios\n\
         \x20 --que-puedes   la lista de lo que puede hacer, con su nivel\n\
         \x20 -h, --help     esto\n\
         \n\
         El modelo es el mismo de Helios ({}), en el mismo ollama ({}).\n\
         HELIOS_MODELO y HELIOS_OLLAMA los cambian.\n",
        env!("CARGO_PKG_VERSION"),
        helios::ollama::MODELO,
        helios::ollama::SERVIDOR,
    )
}

#[cfg(test)]
#[path = "../cli_tests.rs"]
mod tests;
