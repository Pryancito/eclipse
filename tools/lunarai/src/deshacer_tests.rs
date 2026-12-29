use super::*;

fn paso(de: &str, a: &str) -> Paso {
    Paso {
        hecho: Accion::Tema { nombre: a.into() },
        antes: Accion::Tema { nombre: de.into() },
        cuando: 1_000,
    }
}

fn temporal(que: &str) -> PathBuf {
    std::env::temp_dir().join(format!("lunarai-diario-{que}-{}", std::process::id()))
}

/// **Deshacer es la MISMA accion con el valor de antes.**
///
/// No una operacion inversa escrita aparte: asi deshacer recorre el mismo
/// camino que hacer, los mismos guiones y la misma sesion reconfigurada.
#[test]
fn deshacer_es_la_misma_accion_con_el_valor_de_antes() {
    let p = paso("kde", "tecno");
    assert_eq!(p.hecho.nombre(), p.antes.nombre());
    // Y la orden de deshacerlo es la de ponerlo, con el otro valor.
    assert_eq!(
        crate::ajustes::orden_de(&p.antes).dicha(),
        "eclipse-look kde"
    );
}

/// Lo apuntado se vuelve a leer igual.
#[test]
fn lo_apuntado_se_vuelve_a_leer() {
    let p = temporal("ida-y-vuelta").join("deshacer");
    let _ = std::fs::remove_dir_all(p.parent().unwrap());
    apunta_en(&p, &paso("kde", "tecno")).unwrap();
    apunta_en(&p, &paso("es", "us")).unwrap();
    let pasos = lee_en(&p);
    assert_eq!(pasos.len(), 2);
    // El mas reciente, el ultimo.
    assert_eq!(pasos[1], paso("es", "us"));
    let _ = std::fs::remove_dir_all(p.parent().unwrap());
}

/// **El paso se saca ANTES de aplicarlo.**
///
/// Si se quitara despues y la orden fallara a medias, el paso se quedaria en
/// el diario y el siguiente «deshazlo» volveria a intentar lo mismo para
/// siempre.
#[test]
fn el_ultimo_se_saca_del_diario() {
    let p = temporal("saca").join("deshacer");
    let _ = std::fs::remove_dir_all(p.parent().unwrap());
    apunta_en(&p, &paso("kde", "tecno")).unwrap();
    apunta_en(&p, &paso("tecno", "win11")).unwrap();
    let sacado = saca_el_ultimo_en(&p).unwrap().unwrap();
    assert_eq!(sacado, paso("tecno", "win11"));
    assert_eq!(lee_en(&p).len(), 1, "el sacado ya no esta");
    saca_el_ultimo_en(&p).unwrap().unwrap();
    assert!(lee_en(&p).is_empty());
    // Y un diario vacio no es un error: es «no hay nada que deshacer».
    assert_eq!(saca_el_ultimo_en(&p).unwrap(), None);
    let _ = std::fs::remove_dir_all(p.parent().unwrap());
}

/// Un diario que no existe se lee como vacio, no como un fallo.
#[test]
fn un_diario_que_no_existe_esta_vacio() {
    let p = temporal("no-existe").join("deshacer");
    assert!(lee_en(&p).is_empty());
    assert_eq!(saca_el_ultimo_en(&p).unwrap(), None);
}

/// **Una linea que no se entiende se salta, y el resto del diario sigue.**
///
/// Puede ser de una version anterior del catalogo: perder por eso los otros
/// sesenta pasos seria cambiar un paso que no se puede deshacer por todos.
#[test]
fn una_linea_rota_no_se_lleva_el_diario() {
    let p = temporal("rota").join("deshacer");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let buena = serde_json::to_string(&paso("kde", "tecno")).unwrap();
    let otra = serde_json::to_string(&paso("es", "us")).unwrap();
    std::fs::write(
        &p,
        format!("{buena}\n{{\"hecho\":{{\"accion\":\"inventada\"}}}}\nno es json\n\n{otra}\n"),
    )
    .unwrap();
    let pasos = lee_en(&p);
    assert_eq!(pasos.len(), 2, "las dos buenas siguen ahi");
    assert_eq!(pasos[0], paso("kde", "tecno"));
    assert_eq!(pasos[1], paso("es", "us"));
    let _ = std::fs::remove_dir_all(p.parent().unwrap());
}

/// El diario no crece sin fin: al pasarse se van los mas viejos.
#[test]
fn el_diario_esta_acotado() {
    let p = temporal("tope").join("deshacer");
    let _ = std::fs::remove_dir_all(p.parent().unwrap());
    for i in 0..MAX_PASOS + 5 {
        apunta_en(&p, &paso(&format!("t{i}"), "tecno")).unwrap();
    }
    let pasos = lee_en(&p);
    assert_eq!(pasos.len(), MAX_PASOS);
    // Los que quedan son los ULTIMOS, que son los que alguien va a deshacer.
    assert_eq!(
        pasos[MAX_PASOS - 1],
        paso(&format!("t{}", MAX_PASOS + 4), "tecno")
    );
    let _ = std::fs::remove_dir_all(p.parent().unwrap());
}

/// El diario vive junto a lo demas que guarda el escritorio.
#[test]
fn el_diario_vive_con_lo_demas_de_lunar() {
    // `XDG_STATE_HOME` manda sobre `HOME`, que es lo que dice la convencion.
    let c = carpeta_de(Some("/estado"), Some("/casa")).unwrap();
    assert_eq!(c, PathBuf::from("/estado/lunar/lunarai"));
    // Sin el, la ruta de la convencion bajo HOME.
    let c = carpeta_de(None, Some("/casa")).unwrap();
    assert_eq!(c, PathBuf::from("/casa/.local/state/lunar/lunarai"));
    // Una variable VACIA no es una ruta: cae a la siguiente fuente, o el
    // diario acabaria en `/lunar/lunarai`.
    let c = carpeta_de(Some(""), Some("/casa")).unwrap();
    assert_eq!(c, PathBuf::from("/casa/.local/state/lunar/lunarai"));
    // Y sin ninguna de las dos no hay donde: se dice, en vez de escribir en el
    // directorio actual.
    assert_eq!(carpeta_de(None, None), None);
    assert_eq!(carpeta_de(Some(""), Some("")), None);
}
