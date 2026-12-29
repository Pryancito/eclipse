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
    if deshaz {
        return vuelve_atras(lang);
    }
    if peticion.trim().is_empty() {
        print!("{}", ayuda());
        return Ok(());
    }
    decide(&peticion, solo_dilo, si, lang)
}

/// Preguntarle al modelo y hacer lo que diga.
fn decide(peticion: &str, solo_dilo: bool, si: bool, lang: Lang) -> Result<(), String> {
    let cfg = helios::ollama::Config::default();
    let instalados = programas::instalados();
    let nombres = programas::nombres(&instalados);
    let imagenes = fondos::nombres(&fondos::instaladas());
    // El avance por la salida de errores, para que la salida normal sea solo
    // lo que paso. Se reescribe la misma linea: son cientos de avisos.
    let mut ultimo = 0u8;
    let mut avisa = |a: helios::ollama::Avance| {
        let p = a.por_ciento();
        if p != ultimo {
            ultimo = p;
            eprint!("\r{} {p} %", pensando(lang));
            let _ = std::io::stderr().flush();
        }
    };
    let r = modelo::pregunta(&cfg, peticion, &nombres, &imagenes, lang, &mut avisa);
    eprint!("\r                                        \r");
    let _ = std::io::stderr().flush();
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
            println!("{}", no_puedo.trim());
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
        println!("{entendido}");
    }
    for a in &acciones {
        println!("  - {}", a.dicho(lang));
    }
    if solo_dilo {
        for a in &acciones {
            let o = ajustes::orden_de(a);
            if !matches!(o, Orden::Nada) {
                println!("    $ {}", o.dicha());
            }
        }
        return Ok(());
    }
    for a in &acciones {
        haz(a, si, lang)?;
    }
    Ok(())
}

/// Aplicar una accion, con lo que haga falta antes.
fn haz(a: &Accion, si: bool, lang: Lang) -> Result<(), String> {
    if a.nivel() == Nivel::Pregunta && !si && !confirma(a, lang)? {
        println!(
            "{}",
            match lang {
                Lang::Es => "Lo dejo como esta.",
                _ => "Left as it is.",
            }
        );
        return Ok(());
    }
    // «por que va lento» no cambia nada: es la otra pasada, la que solo lee y
    // explica, y su gramatica no tiene acciones.
    if matches!(a, Accion::PorQueVaLento) {
        return explica(lang);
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
            println!(
                "  {} {}",
                match lang {
                    Lang::Es => "NO ha cambiado:",
                    _ => "did NOT change:",
                },
                ahora.estado(lang)
            );
            // La orden, para que se pueda probar a mano: es lo unico que
            // distingue «esa herramienta no esta» de «esta y no hizo nada».
            if !matches!(orden, Orden::Nada) {
                println!("    $ {}", orden.dicha());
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
    println!("  {} {}", hecho(lang), a.dicho(lang));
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
            println!(
                "  {}",
                match lang {
                    Lang::Es => "(«lunarai --deshaz» lo vuelve a dejar como estaba)",
                    _ => "(«lunarai --deshaz» puts it back)",
                }
            );
        }
    }
    Ok(())
}

/// La pasada que mira la maquina y la explica.
fn explica(lang: Lang) -> Result<(), String> {
    let cfg = helios::ollama::Config::default();
    let foto = lentitud::Foto::de_la_maquina();
    let mut avisa = |_: helios::ollama::Avance| {};
    let e = lentitud::pregunta(&cfg, &foto, lang, &mut avisa).map_err(|f| f.queja)?;
    println!("{}", e.explicacion);
    if !e.consejo.is_empty() {
        println!();
        println!("{}", e.consejo);
    }
    Ok(())
}

/// Preguntar por una accion del nivel «pregunta antes».
fn confirma(a: &Accion, lang: Lang) -> Result<bool, String> {
    print!(
        "{} {} [{}] ",
        match lang {
            Lang::Es => "Esto no se puede deshacer:",
            _ => "This cannot be undone:",
        },
        a.dicho(lang),
        match lang {
            Lang::Es => "si/no",
            _ => "yes/no",
        }
    );
    let _ = std::io::stdout().flush();
    let mut linea = String::new();
    std::io::stdin()
        .read_line(&mut linea)
        .map_err(|e| format!("no se pudo leer la respuesta: {e}"))?;
    let l = linea.trim().to_lowercase();
    Ok(matches!(l.as_str(), "si" | "sí" | "s" | "yes" | "y"))
}

/// Deshacer el ultimo cambio.
fn vuelve_atras(lang: Lang) -> Result<(), String> {
    let ruta = deshacer::ruta().ok_or("no se sabe donde esta el diario (sin HOME)")?;
    let Some(paso) = deshacer::saca_el_ultimo_en(&ruta)? else {
        println!(
            "{}",
            match lang {
                Lang::Es => "No hay nada que deshacer.",
                _ => "Nothing to undo.",
            }
        );
        return Ok(());
    };
    println!(
        "{} {}",
        match lang {
            Lang::Es => "Deshaciendo:",
            _ => "Undoing:",
        },
        paso.hecho.dicho(lang)
    );
    ajustes::ejecuta(&ajustes::orden_de(&paso.antes))?;
    println!("  {} {}", hecho(lang), paso.antes.dicho(lang));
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
