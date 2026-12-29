use super::*;

/// El nombre con el que el modelo nombra cada accion es el que serde escribe.
///
/// Son dos sitios (el `#[serde(tag)]` y `nombre()`), y si se separan la
/// gramatica nombra una accion y el lector busca otra: lo que se ve desde
/// fuera es un modelo que «contesta mal».
#[test]
fn cada_accion_se_llama_igual_en_serde_y_en_nombre() {
    for a in todas() {
        let v = serde_json::to_value(&a).unwrap();
        assert_eq!(
            v.get("accion").and_then(|x| x.as_str()),
            Some(a.nombre()),
            "{a:?} se llama de dos maneras"
        );
    }
}

/// Solo apagar pregunta. Es la frontera entre los dos niveles, y moverla sin
/// querer es lo que haria que la maquina se apagara sola.
#[test]
fn solo_apagar_pregunta_antes() {
    for a in todas() {
        let esperado = match a {
            Accion::Apaga { .. } => Nivel::Pregunta,
            _ => Nivel::Hace,
        };
        assert_eq!(a.nivel(), esperado, "el nivel de {a:?}");
    }
}

/// Lo que tenia un valor antes es lo que se puede deshacer, ni mas ni menos.
#[test]
fn lo_que_cambia_un_ajuste_es_lo_que_se_puede_deshacer() {
    assert!(Accion::Tema {
        nombre: "tecno".into()
    }
    .cambia_un_ajuste());
    assert!(Accion::Volumen { por_ciento: 10 }.cambia_un_ajuste());
    assert!(Accion::Silencio { activa: true }.cambia_un_ajuste());
    // Estas tres no: abrir un programa lo cierra la persona, apagar no tiene
    // vuelta y mirar no cambia nada.
    assert!(!Accion::Abre {
        programa: "Firefox".into()
    }
    .cambia_un_ajuste());
    assert!(!Accion::Apaga { reinicia: true }.cambia_un_ajuste());
    assert!(!Accion::PorQueVaLento.cambia_un_ajuste());
}

/// **El tercer nivel: lo que no se toca no esta en la lista.**
///
/// No hay accion que nombre el nucleo, el arranque, las particiones ni las
/// contrasenas, y este test es lo que lo sujeta: una accion nueva que se
/// llamara `particiona` o `clave` lo rompe, que es exactamente cuando hay que
/// pararse a pensarlo.
#[test]
fn ninguna_accion_toca_lo_que_no_se_toca() {
    let prohibido = [
        "kernel",
        "nucleo",
        "boot",
        "arranque",
        "grub",
        "particion",
        "partition",
        "disco",
        "disk",
        "format",
        "formatea",
        "passwd",
        "contrasena",
        "clave",
        "usuario",
        "user",
        "sudo",
        "mount",
        "monta",
        "rm",
        "borra",
        "delete",
    ];
    for a in todas() {
        let n = a.nombre();
        for p in prohibido {
            assert!(
                !n.contains(p),
                "la accion «{n}» nombra «{p}», que es del nivel que no se toca"
            );
        }
    }
}

/// Un valor que no esta en la lista se rechaza aunque llegue.
///
/// La gramatica lo impide, pero detras de esto hay una orden que cambia la
/// maquina: el esquema es la primera puerta, no la unica.
#[test]
fn un_valor_de_fuera_de_la_lista_se_rechaza() {
    assert!(Accion::Tema {
        nombre: "tecno".into()
    }
    .valor_valido()
    .is_ok());
    let e = Accion::Tema {
        nombre: "oscurisimo".into(),
    }
    .valor_valido()
    .unwrap_err();
    assert!(e.contains("oscurisimo"), "{e}");
    // Y dice cuales hay, que es lo que hace falta para arreglarlo.
    assert!(e.contains("tecno"), "{e}");

    assert!(Accion::Idioma { cual: "es".into() }.valor_valido().is_ok());
    assert!(Accion::Idioma { cual: "fr".into() }.valor_valido().is_err());
    assert!(Accion::Teclado { cual: "fr".into() }
        .valor_valido()
        .is_err());

    assert!(Accion::Volumen { por_ciento: 100 }.valor_valido().is_ok());
    assert!(Accion::Volumen { por_ciento: 101 }.valor_valido().is_err());

    assert!(Accion::Abre {
        programa: "  ".into()
    }
    .valor_valido()
    .is_err());
}

/// Una zona horaria es un nombre, y lo que no es un nombre no pasa.
///
/// Lo importante no son los nombres raros sino lo que queda fuera: espacios,
/// comillas y `;`, que es con lo que una cadena deja de ser un nombre.
#[test]
fn una_zona_horaria_es_un_nombre_y_nada_mas() {
    for bueno in [
        "ES",
        "US",
        "Europe/Madrid",
        "America/New_York",
        "UTC",
        "Etc/GMT+2",
    ] {
        assert!(zona_valida(bueno), "«{bueno}» deberia valer");
    }
    for malo in [
        "",
        "Europe/Madrid; poweroff",
        "Europe/Madrid Europe/Paris",
        "$(poweroff)",
        "`id`",
        "a/b/c",
        "../../etc/passwd",
    ] {
        assert!(!zona_valida(malo), "«{malo}» NO deberia valer");
    }
    // Y acotada: un nombre de mil caracteres no es un nombre.
    assert!(!zona_valida(&"a".repeat(65)));
}

/// Lo que se le ensena a la persona dice algo en las dos lenguas, y las dos
/// nombran el valor.
#[test]
fn lo_dicho_nombra_el_valor_en_las_dos_lenguas() {
    for lang in [eclipse_i18n::Lang::Es, eclipse_i18n::Lang::En] {
        let d = Accion::Tema {
            nombre: "win11".into(),
        }
        .dicho(lang);
        assert!(d.contains("win11"), "{lang:?}: {d}");
        let d = Accion::Volumen { por_ciento: 35 }.dicho(lang);
        assert!(d.contains("35"), "{lang:?}: {d}");
        // Y apagar se dice GRITANDO, porque es lo unico que no tiene vuelta.
        let d = Accion::Apaga { reinicia: false }.dicho(lang);
        assert!(d.contains("APAGAR") || d.contains("SHUT"), "{lang:?}: {d}");
    }
    // Las dos lenguas dicen cosas distintas: una fila copiada de la otra
    // columna es invisible hasta que alguien usa el escritorio en ingles.
    let es = Accion::Silencio { activa: true }.dicho(eclipse_i18n::Lang::Es);
    let en = Accion::Silencio { activa: true }.dicho(eclipse_i18n::Lang::En);
    assert_ne!(es, en);
}

/// Una de cada accion, para recorrerlas todas.
///
/// Escrita a mano a proposito: una accion nueva no aparece aqui sola, y los
/// tests que recorren el catalogo son los que dicen si su nivel y su nombre
/// estan puestos.
fn todas() -> Vec<Accion> {
    vec![
        Accion::Tema {
            nombre: "tecno".into(),
        },
        Accion::FondoDeColor {
            color: "#102030".into(),
        },
        Accion::FondoDeImagen {
            imagen: "montana".into(),
        },
        Accion::FondoDelTema,
        Accion::Idioma { cual: "es".into() },
        Accion::Teclado { cual: "us".into() },
        Accion::ZonaHoraria { cual: "ES".into() },
        Accion::Volumen { por_ciento: 50 },
        Accion::Silencio { activa: false },
        Accion::Abre {
            programa: "Firefox".into(),
        },
        Accion::PorQueVaLento,
        Accion::Apaga { reinicia: true },
    ]
}

/// Y que estan todas.
///
/// El `match` de abajo es exhaustivo **a proposito**: una accion nueva deja de
/// compilar aqui hasta que alguien la anada a `todas()`, que es lo que hace
/// que los tests de arriba sigan mirandolas todas. Un `assert_eq!` sobre la
/// longitud no haria eso: se cumple con nueve acciones viejas.
#[test]
fn todas_son_todas() {
    for a in todas() {
        match a {
            Accion::Tema { .. } => {}
            Accion::FondoDeColor { .. } => {}
            Accion::FondoDeImagen { .. } => {}
            Accion::FondoDelTema => {}
            Accion::Idioma { .. } => {}
            Accion::Teclado { .. } => {}
            Accion::ZonaHoraria { .. } => {}
            Accion::Volumen { .. } => {}
            Accion::Silencio { .. } => {}
            Accion::Abre { .. } => {}
            Accion::PorQueVaLento => {}
            Accion::Apaga { .. } => {}
        }
    }
    let nombres: Vec<&str> = todas().iter().map(|a| a.nombre()).collect();
    let mut unicos = nombres.clone();
    unicos.sort_unstable();
    unicos.dedup();
    assert_eq!(
        unicos.len(),
        nombres.len(),
        "dos acciones con el mismo nombre"
    );
}
