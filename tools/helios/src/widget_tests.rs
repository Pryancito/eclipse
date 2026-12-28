//! Lo que decide dónde se pega un widget y dónde deja pasar los clics.

use super::*;
use crate::escena::Escena;
use crate::estado::Estado;

/// **Un rincón se pega a un lado o a dos contiguos, nunca a dos opuestos.**
///
/// Pegarse a dos lados opuestos es estirarse entre ellos, que es lo que hace
/// una barra, no un widget: un reloj anclado así saldría de 16 px de alto y
/// toda la pantalla de ancho.
#[test]
fn ningun_rincon_se_pega_a_dos_lados_opuestos() {
    for r in Rincon::ALL {
        let (a, b, i, d) = r.lados();
        assert!(!(a && b), "{} se pega arriba y abajo", r.nombre());
        assert!(!(i && d), "{} se pega a los dos lados", r.nombre());
    }
    // Y el centro no se pega a ninguno: lo centra la capa.
    assert_eq!(Rincon::Centro.lados(), (false, false, false, false));
    assert_eq!(Rincon::Centro.margenes(), (0, 0, 0, 0));
}

/// El margen sólo cuenta en el lado al que se pega.
#[test]
fn el_margen_va_donde_toca_el_borde() {
    let (a, d, b, i) = Rincon::AbajoDerecha.margenes();
    assert_eq!((a, i), (0, 0), "margen en un lado que no toca");
    assert_eq!((d, b), (MARGEN, MARGEN));
}

/// Un nombre mal escrito no deja al widget sin abrir.
#[test]
fn un_rincon_que_no_existe_cae_en_el_de_siempre() {
    assert_eq!(Rincon::de("arriba-izquierda"), Rincon::ArribaIzquierda);
    assert_eq!(Rincon::de("  ABAJO_DERECHA "), Rincon::AbajoDerecha);
    assert_eq!(Rincon::de("en medio del todo"), Rincon::default());
    assert_eq!(Rincon::de(""), Rincon::default());
    // Y cada uno se lee por su propio nombre, que es el que se escribe.
    for r in Rincon::ALL {
        assert_eq!(Rincon::de(r.nombre()), r);
    }
}

/// **Un widget sin controles no se traga ningún clic.**
///
/// Ocupa un rincón del escritorio para siempre: si parase los clics, ese trozo
/// de pantalla quedaría muerto. Lo único que acepta es lo que la escena
/// declaró, que es la regla de siempre en Helios.
#[test]
fn un_reloj_pelado_deja_pasar_los_clics_y_un_boton_no() {
    let (reloj, _) = Escena::leer_tolerante(
        r##"{"titulo":"t","fondo":"#101010","frente":"#e8e8e8","elementos":[
            {"tipo":"reloj","x":0,"y":0,"ancho":120,"alto":40,"nombre":"r"},
            {"tipo":"texto","x":4,"y":60,"texto":"hola"}],"ancho":140,"alto":80}"##,
    )
    .expect("no se leyó");
    let est = Estado::nueva(&reloj);
    assert!(donde_se_pulsa(&reloj, &est).is_empty());

    let (con_boton, _) = Escena::leer_tolerante(
        r##"{"titulo":"t","fondo":"#101010","frente":"#e8e8e8","elementos":[
            {"tipo":"reloj","x":0,"y":0,"ancho":120,"alto":40,"nombre":"r"},
            {"tipo":"boton","x":10,"y":50,"ancho":60,"alto":24,"texto":"ir","accion":"cuenta","destino":"r"}],
            "ancho":140,"alto":80}"##,
    )
    .expect("no se leyó");
    let est = Estado::nueva(&con_boton);
    let cajas = donde_se_pulsa(&con_boton, &est);
    assert_eq!(cajas.len(), 1, "{cajas:?}");
    // La caja del botón, no la de la escena entera: lo demás sigue dejando
    // pasar el clic.
    assert_eq!(cajas[0], (10, 50, 60, 24));
}

/// **La lista de widgets puestos no enseña fantasmas.**
///
/// Un widget que murió de mala manera deja su marca; si la lista la creyera,
/// `--quitar-widgets` intentaría matar a un muerto y diría que hay algo puesto
/// cuando el escritorio está limpio. Se comprueba el pid al leerla.
#[test]
fn una_marca_de_un_widget_muerto_se_borra_al_leerla() {
    let dir = std::env::temp_dir().join(format!("helios-widgets-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    // El de este proceso vive, por definición.
    let vivo =
        apuntate_en(&dir, std::process::id(), Rincon::Arriba, "un reloj").expect("no se apuntó");
    assert!(vivo.exists());
    // Y uno que no existe: un pid altísimo no es de nadie.
    let muerto =
        apuntate_en(&dir, 4_000_000_000, Rincon::Centro, "un fantasma").expect("no se apuntó");

    let lista = puestos_en(&dir);
    assert_eq!(lista.len(), 1, "{lista:?}");
    assert_eq!(lista[0].0, std::process::id());
    assert_eq!(lista[0].1, "arriba");
    assert_eq!(lista[0].2, "un reloj");
    // La del muerto se ha ido sola.
    assert!(!muerto.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

/// El título va a la marca en UNA línea: un salto partiría el fichero y la
/// lista leería la segunda mitad como si fuera otra cosa.
#[test]
fn el_titulo_de_la_marca_va_en_una_linea() {
    let dir = std::env::temp_dir().join(format!("helios-widgets-linea-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    let f = apuntate_en(&dir, std::process::id(), Rincon::Abajo, "un\nreloj\tgrande")
        .expect("no se apuntó");
    let texto = std::fs::read_to_string(&f).expect("no se leyó");
    assert_eq!(texto.lines().count(), 2, "{texto:?}");
    assert_eq!(texto.lines().nth(1).unwrap(), "unrelojgrande");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Un tablero no lleva «accion» y se juega pulsandolo: sin su region, un
/// buscaminas anclado al escritorio no se podia jugar.
#[test]
fn un_tablero_anclado_recibe_los_clics() {
    let (es, _) = crate::escena::Escena::leer_tolerante(
        r##"{"titulo":"t","fondo":"#000000","frente":"#ffffff","elementos":[
        {"tipo":"juego","x":10,"y":10,"ancho":180,"alto":180,"nombre":"m","juego":"buscaminas"}],
        "ancho":200,"alto":200}"##,
    )
    .unwrap();
    assert!(es.se_puede_pulsar());
    let est = crate::estado::Estado::nueva(&es);
    assert_eq!(donde_se_pulsa(&es, &est).len(), 1);
}
