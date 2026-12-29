use super::*;

/// **Ninguna orden mete lo que dijo el modelo en una consola.**
///
/// Es el test que vale por todos los demas de este fichero: lo que el modelo
/// elige acaba en los argumentos de un programa, y un argumento no se
/// reinterpreta. La unica `Consola` que puede salir de un valor suyo es la del
/// volumen, y lo que va dentro es un numero de 0 a 100.
#[test]
fn lo_que_dice_el_modelo_nunca_entra_en_una_consola() {
    let feo = "x; poweroff #";
    for a in [
        Accion::Tema { nombre: feo.into() },
        Accion::Idioma { cual: feo.into() },
        Accion::Teclado { cual: feo.into() },
        Accion::ZonaHoraria { cual: feo.into() },
    ] {
        match orden_de(&a) {
            Orden::Programa { args, .. } => {
                assert_eq!(
                    args,
                    vec![feo.to_string()],
                    "{a:?} tiene que ir de argumento"
                );
            }
            otra => panic!("{a:?} salio como {otra:?}, no como argumento de un programa"),
        }
    }
}

/// Cada ajuste lo aplica el guion que ya existe, que es el mismo que usan el
/// menu y los atajos.
///
/// Escribir `/etc/eclipse/*` por nuestra cuenta dejaria el ajuste guardado y
/// sin aplicar a la sesion que esta corriendo, que es justo la mitad que hace
/// cada uno de esos guiones.
#[test]
fn cada_ajuste_lo_aplica_su_guion_de_siempre() {
    let casos = [
        (
            Accion::Tema {
                nombre: "tecno".into(),
            },
            "eclipse-look tecno",
        ),
        (Accion::Idioma { cual: "es".into() }, "eclipse-locale es"),
        (Accion::Teclado { cual: "us".into() }, "eclipse-kbd us"),
        (
            Accion::ZonaHoraria {
                cual: "Europe/Madrid".into(),
            },
            "eclipse-tz Europe/Madrid",
        ),
        (Accion::Apaga { reinicia: false }, "poweroff"),
        (Accion::Apaga { reinicia: true }, "reboot"),
    ];
    for (a, dicha) in casos {
        assert_eq!(orden_de(&a).dicha(), dicha, "la orden de {a:?}");
    }
}

/// El volumen y el silencio usan la cadena de lunarbar, la misma del control
/// de la barra, con el numero dentro.
#[test]
fn el_volumen_usa_la_cadena_de_lunarbar() {
    let o = orden_de(&Accion::Volumen { por_ciento: 35 });
    // **Esperada, no lanzada y olvidada**: un ajuste que no se espera es un
    // «hecho» dicho antes de que sea verdad, y eso fue lo que vio Moebius con
    // el volumen.
    let Orden::ConsolaEspera(linea) = &o else {
        panic!("el volumen es una cadena de tres herramientas, esperada: {o:?}");
    };
    assert_eq!(linea, &lunarbar::sysinfo::set_volume_cmd(35));
    assert!(linea.contains("35"), "{linea}");
    // Las tres, porque una maquina puede tener solo una de ellas.
    for h in ["pactl", "amixer", "wpctl"] {
        assert!(linea.contains(h), "falta {h}: {linea}");
    }
    let o = orden_de(&Accion::Silencio { activa: true });
    let Orden::ConsolaEspera(linea) = &o else {
        panic!("{o:?}");
    };
    assert_eq!(linea, &lunarbar::sysinfo::set_mute_cmd(true));
    assert_ne!(linea, &lunarbar::sysinfo::set_mute_cmd(false));
}

/// Mirar por que va lento no lanza nada.
#[test]
fn mirar_no_lanza_nada() {
    assert_eq!(orden_de(&Accion::PorQueVaLento), Orden::Nada);
    assert_eq!(orden_de(&Accion::PorQueVaLento).dicha(), "");
}

/// El primer valor gana, aunque no valga, y lo comentado no cuenta.
///
/// Lo mismo que hace `look_from_text` de lunarbar, y por lo mismo: dos lineas
/// de la misma clave ya son un error que alguien tiene que ver, y saltar a la
/// segunda lo esconde.
#[test]
fn el_primer_valor_gana_y_los_comentarios_no_cuentan() {
    let texto = "# look=kde\n\nlook = tecno\nlook=win11\n";
    assert_eq!(valor(texto, "look").as_deref(), Some("tecno"));
    // Una clave que no esta no es un valor vacio.
    assert_eq!(valor(texto, "lang"), None);
    // Y una clave sin valor tampoco: `look=` es un fichero a medio escribir,
    // no el tema «».
    assert_eq!(valor("look=\n", "look"), None);
    // Una linea que no es `clave=valor` se salta y no corta la busqueda.
    assert_eq!(valor("basura\nlook=kde\n", "look").as_deref(), Some("kde"));
}

/// Los cuatro ajustes de /etc se leen de su fichero y su clave.
#[test]
fn cada_ajuste_se_lee_de_su_fichero() {
    let dir = temporal("lee");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("look"), "look=kde\n").unwrap();
    std::fs::write(dir.join("locale"), "lang=es\n").unwrap();
    std::fs::write(dir.join("keyboard"), "language=no\nlayout=us\n").unwrap();
    std::fs::write(dir.join("timezone"), "country=ES\ntz=Europe/Madrid\n").unwrap();

    assert_eq!(
        antes_de(
            &Accion::Tema {
                nombre: "tecno".into()
            },
            &dir
        ),
        Some(Accion::Tema {
            nombre: "kde".into()
        })
    );
    assert_eq!(
        antes_de(&Accion::Idioma { cual: "us".into() }, &dir),
        Some(Accion::Idioma { cual: "es".into() })
    );
    // El teclado se lee de `layout=`, NO de `language=`, que es otra cosa (el
    // interruptor que desacopla el idioma de la distribucion) y esta antes en
    // el fichero.
    assert_eq!(
        antes_de(&Accion::Teclado { cual: "es".into() }, &dir),
        Some(Accion::Teclado { cual: "us".into() })
    );
    // Y la zona de `tz=`, no de `country=`.
    assert_eq!(
        antes_de(&Accion::ZonaHoraria { cual: "US".into() }, &dir),
        Some(Accion::ZonaHoraria {
            cual: "Europe/Madrid".into()
        })
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Un ajuste que nunca se ha tocado no tiene vuelta atras.
///
/// Sin fichero, el valor de antes es «el que trae la imagen», y escribirlo a
/// mano guardaria como elegido algo que nadie eligio.
#[test]
fn sin_fichero_no_hay_nada_que_deshacer() {
    let dir = temporal("vacio");
    std::fs::create_dir_all(&dir).unwrap();
    assert_eq!(
        antes_de(
            &Accion::Tema {
                nombre: "kde".into()
            },
            &dir
        ),
        None
    );
    assert_eq!(guardado(&dir, "look", "look"), None);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Abrir, apagar y mirar no tienen fichero donde mirar.
#[test]
fn lo_que_no_es_un_ajuste_no_tiene_donde() {
    assert_eq!(
        donde(&Accion::Abre {
            programa: "Firefox".into()
        }),
        None
    );
    assert_eq!(donde(&Accion::Apaga { reinicia: true }), None);
    assert_eq!(donde(&Accion::PorQueVaLento), None);
    // Y el volumen tampoco: lo lleva la sesion, no /etc.
    assert_eq!(donde(&Accion::Volumen { por_ciento: 1 }), None);
    // Los cuatro que si, con su fichero y su clave.
    assert_eq!(
        donde(&Accion::Tema {
            nombre: "kde".into()
        }),
        Some(("look", "look"))
    );
    assert_eq!(
        donde(&Accion::Idioma { cual: "es".into() }),
        Some(("locale", "lang"))
    );
    assert_eq!(
        donde(&Accion::Teclado { cual: "es".into() }),
        Some(("keyboard", "layout"))
    );
    assert_eq!(
        donde(&Accion::ZonaHoraria { cual: "ES".into() }),
        Some(("timezone", "tz"))
    );
}

/// `donde` y `antes_de` miran el mismo sitio.
///
/// Son dos funciones y una verdad; separadas, una lee `locale` y la otra
/// `lang` de otro fichero, y lo que se guarda para deshacer es el valor de
/// otro ajuste.
#[test]
fn donde_y_antes_de_miran_el_mismo_sitio() {
    let dir = temporal("acuerdo");
    std::fs::create_dir_all(&dir).unwrap();
    // El tercer campo es lo que se espera leer: en el fondo el valor guardado
    // lleva ademas la FORMA (`color:`, `imagen:`), que es la que decide cual
    // de las tres acciones vuelve.
    for (a, valor, trozo) in [
        (Accion::Tema { nombre: "x".into() }, "kde", "kde"),
        (Accion::Idioma { cual: "x".into() }, "es", "es"),
        (Accion::Teclado { cual: "x".into() }, "us", "us"),
        (Accion::ZonaHoraria { cual: "x".into() }, "UTC", "UTC"),
        (Accion::FondoDelTema, "color:#ff8800", "#ff8800"),
    ] {
        let (fichero, clave) = donde(&a).unwrap();
        std::fs::write(dir.join(fichero), format!("{clave}={valor}\n")).unwrap();
        let leido = antes_de(&a, &dir).expect("se escribio donde `donde` dice");
        assert!(
            format!("{leido:?}").contains(trozo),
            "{a:?}: se escribio {valor} en {fichero}/{clave} y se leyo {leido:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// **El fondo pasa por `eclipse-fondo`, y el valor va con su forma puesta.**
///
/// LunarAI no escribe `/etc/eclipse/wallpaper`: si lo hiciera, el ajuste
/// quedaria guardado y la pantalla sin cambiar, que es justo la mitad que hace
/// el guion.
#[test]
fn el_fondo_lo_pone_el_guion_del_fondo() {
    assert_eq!(
        orden_de(&Accion::FondoDelTema).dicha(),
        "eclipse-fondo tema"
    );
    assert_eq!(
        orden_de(&Accion::FondoDeColor {
            color: "#102030".into()
        })
        .dicha(),
        "eclipse-fondo color:#102030"
    );
}

/// Y una imagen se nombra por su NOMBRE: la ruta sale de la tabla del escaneo.
///
/// Un nombre que no esta en la maquina no se vuelve una orden — se queda en
/// `Nada` — porque lo contrario seria mandarle al guion una ruta inventada.
#[test]
fn una_imagen_se_nombra_y_la_ruta_sale_del_escaneo() {
    // Aqui no hay escaneo que valga (depende de la maquina), asi que lo que se
    // mira es las dos puntas: un nombre que no existe no da orden, y una ruta
    // absoluta -- que solo la escribimos nosotros, al deshacer -- pasa tal
    // cual.
    assert_eq!(
        orden_de(&Accion::FondoDeImagen {
            imagen: "no-existe-esta-imagen-en-ninguna-maquina".into()
        }),
        Orden::Nada
    );
    assert_eq!(
        orden_de(&Accion::FondoDeImagen {
            imagen: "/fondos/montana.png".into()
        })
        .dicha(),
        "eclipse-fondo imagen:/fondos/montana.png"
    );
}

/// **Las tres formas del ajuste se leen igual que las lee lunarbg**, que es lo
/// que hace que deshacer deje la pantalla como estaba y no «parecida».
#[test]
fn el_origen_guardado_se_vuelve_la_accion_que_lo_puso() {
    assert_eq!(de_origen("tema"), Accion::FondoDelTema);
    assert_eq!(
        de_origen(" color:#ff8800 "),
        Accion::FondoDeColor {
            color: "#ff8800".into()
        }
    );
    assert_eq!(
        de_origen("imagen:/fondos/playa.png"),
        Accion::FondoDeImagen {
            imagen: "/fondos/playa.png".into()
        }
    );
    // Y lo que no es ninguna de las tres es el fondo del tema, porque es lo
    // que lunarbg pinta cuando no entiende el valor: deshacer tiene que dejar
    // lo que se estaba VIENDO.
    for raro in ["", "color:morado", "imagen:relativa.png", "corona"] {
        assert_eq!(de_origen(raro), Accion::FondoDelTema, "«{raro}»");
    }
}

/// **El fondo es el unico ajuste que tiene deshacer sin fichero.**
///
/// Sin esto, poner un color en una maquina recien instalada (donde el fichero
/// puede no estar todavia) dejaria el color puesto para siempre: no habria
/// nada que apuntar en el diario. Se puede hacer aqui, y solo aqui, porque el
/// valor por defecto es conocido y es el mismo en el guion y en lunarbg.
#[test]
fn deshacer_un_fondo_sin_fichero_vuelve_al_fondo_del_tema() {
    let dir = temporal("fondo-sin-fichero");
    std::fs::create_dir_all(&dir).unwrap();
    let puesto = Accion::FondoDeColor {
        color: "#102030".into(),
    };
    assert_eq!(antes_de(&puesto, &dir), Some(Accion::FondoDelTema));
    std::fs::write(dir.join("wallpaper"), "origen=imagen:/f/playa.png\n").unwrap();
    assert_eq!(
        antes_de(&puesto, &dir),
        Some(Accion::FondoDeImagen {
            imagen: "/f/playa.png".into()
        })
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Una carpeta propia por test: `cargo test` corre en paralelo y dos tests
/// que compartan `/tmp/lunarai` se pisan el fichero.
fn temporal(que: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("lunarai-ajustes-{que}-{}", std::process::id()))
}

/// **Un «hecho» se comprueba.**
///
/// Es el fallo que vio Moebius: `lunarai "pon el volumen a la mitad"` dijo
/// «hecho: poner el volumen al 50 %» y la barra siguio marcando 75 %. Una
/// orden que vuelve con un cero no es un ajuste que cambio.
#[test]
fn un_ajuste_que_no_cambio_no_cuela_como_hecho() {
    let dir = temporal("comprobado");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("look"), "look=kde\n").unwrap();
    // Se pidio tecno y el fichero dice kde: no se hizo.
    let pedido = Accion::Tema {
        nombre: "tecno".into(),
    };
    assert_eq!(
        quedo_hecho(&pedido, &dir),
        Err(Accion::Tema {
            nombre: "kde".into()
        })
    );
    std::fs::write(dir.join("look"), "look=tecno\n").unwrap();
    assert_eq!(quedo_hecho(&pedido, &dir), Ok(()));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Lo que no se puede leer no se puede desmentir.
///
/// En una maquina sin `pactl`, sin `amixer` y sin `wpctl` no hay con que
/// saber el volumen, y gritar «no cambio» ahi seria mentir del otro lado.
#[test]
fn lo_que_no_se_puede_leer_no_se_desmiente() {
    let dir = temporal("sin-nada");
    std::fs::create_dir_all(&dir).unwrap();
    // No hay fichero `locale`, asi que no hay valor que leer.
    assert_eq!(
        quedo_hecho(&Accion::Idioma { cual: "es".into() }, &dir),
        Ok(())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// **El mezclador redondea**: se pide 50 y `pactl` contesta 49. Eso es hecho,
/// no un fallo; 75 cuando se pidio 50, no.
#[test]
fn el_volumen_se_compara_con_el_redondeo_del_mezclador() {
    let pedido = Accion::Volumen { por_ciento: 50 };
    for v in [47, 49, 50, 51, 53] {
        assert!(
            cuadra(&pedido, &Accion::Volumen { por_ciento: v }),
            "{v} esta dentro del redondeo"
        );
    }
    for v in [0, 40, 75, 100] {
        assert!(
            !cuadra(&pedido, &Accion::Volumen { por_ciento: v }),
            "{v} no es la mitad"
        );
    }
}

/// Y una imagen se pide por NOMBRE y se guarda por RUTA: comparar las dos
/// cadenas a secas diria «no cambio» cada vez que se pone una foto.
#[test]
fn una_imagen_pedida_por_nombre_cuadra_con_la_ruta_guardada() {
    assert!(cuadra(
        &Accion::FondoDeImagen {
            imagen: "/f/playa.png".into()
        },
        &Accion::FondoDeImagen {
            imagen: "/f/playa.png".into()
        }
    ));
    assert!(!cuadra(
        &Accion::FondoDeImagen {
            imagen: "montana".into()
        },
        &Accion::FondoDeImagen {
            imagen: "/f/playa.png".into()
        }
    ));
}
