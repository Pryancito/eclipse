//! **Los colores de la salida, pintados de verdad dentro de un compositor.**
//!
//! El gemelo en color de `terminal_en_sway.rs`: aquello comprueba que lo que se
//! teclea llega a bash y vuelve a la pantalla; esto comprueba que lo que vuelve
//! **sale de su color**. El camino que prueba, y que no prueba ningun otro:
//! bash escribe `ESC [ 3 1 m` en la pty → `alacritty_terminal` lo guarda en la
//! celda → [`lunarterm::pintura`] lo convierte en un trozo con su color → la
//! ventana le cuelga un `TextBlock` con su brocha → **Vello pinta esos pixeles
//! rojos** y sway acepta el fotograma.
//!
//! El ultimo paso es el que importa: que el trozo diga «rojo» no sirve de nada
//! si la brocha no llega al dibujo, y eso solo lo dice contar los pixeles del
//! fotograma.
//!
//! Binario aparte del otro test de ventana a proposito: **una aplicacion y una
//! plataforma de FerroUI son del proceso**, asi que dos tests que arrancan
//! aplicacion no pueden vivir en el mismo binario.

mod comun;

use comun::Sway;
use lunarterm::motor::{Ajustes, Tamano};
use lunarterm::pintura;
use lunarterm::ventana::{Terminal, Vuelta};
use lunui::base::media::Color;
use std::time::{Duration, Instant};

/// Cuantos pixeles del fotograma estan a menos de `tolerancia` de `color`.
/// El fotograma viene en BGRA, que es el formato que pide `wl_shm`.
fn cuantos(pixeles: &[u8], color: Color, tolerancia: i32) -> usize {
    let cerca = |a: u8, b: u8| i32::from(a).abs_diff(i32::from(b)) as i32 <= tolerancia;
    pixeles
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| cerca(p[2], color.r) && cerca(p[1], color.g) && cerca(p[0], color.b))
        .count()
}

/// Un `printf` con un `ESC [ 3 1 m` acaba en pixeles rojos en la ventana.
#[test]
fn la_salida_en_rojo_se_pinta_en_rojo() {
    if !std::path::Path::new("/bin/bash").exists() {
        assert!(
            std::env::var("LUNARTERM_EXIGE_BASH").is_err(),
            "LUNARTERM_EXIGE_BASH esta puesta y no hay /bin/bash"
        );
        return;
    }
    let Some(sway) = Sway::levantar(31) else {
        return;
    };
    sway.apuntar_el_entorno();

    Terminal::arrancar_la_aplicacion();

    // Sin `-i` no hay marcas (sin indicador no corren `PS0` ni
    // `PROMPT_COMMAND`), y aqui da igual: lo que se mira es el color, y la
    // orden va en el codigo en vez de teclearse para no depender de que teclas
    // hacen falta para escribir una comilla o una barra invertida.
    //
    // El `sleep` es para que el interprete siga vivo mientras se mira: si bash
    // acaba, el bucle vuelve con `Acabo` y no hay ventana que mirar.
    let mut terminal = Terminal::abrir(
        "LunarTerm en color",
        Ajustes {
            interprete: Some((
                "/bin/bash".into(),
                vec![
                    "-c".into(),
                    "printf '\\033[31mROJO\\033[0m\\n\\n\\033[1;32mVERDE\\033[0m\\n\\033[7mINV\\033[0m\\n'; sleep 300"
                        .into(),
                ],
            )),
            tamano: Tamano::nuevo(24, 80),
            ..Default::default()
        },
    )
    .expect("sway acepta la ventana y la pty arranca");

    esperar(&mut terminal, "las tres lineas salen en pantalla", |t| {
        t.pintado().contains("INV")
    });

    // 1. El trozo lleva el rojo de la paleta de Eclipse, no el color de
    //    siempre. Es la parte que `src/pintura.rs` ya prueba sin compositor,
    //    pero aqui el `ESC [ 3 1 m` lo ha escrito **bash**.
    let filas = terminal.en_color();
    let rojo = filas
        .iter()
        .flat_map(|f| &f.trozos)
        .find(|t| t.texto.contains("ROJO"))
        .expect("la fila con ROJO");
    assert_eq!(
        rojo.aspecto.frente,
        pintura::PALETA[1],
        "el trozo de ROJO tendria que ser rojo, y es {:?}",
        rojo.aspecto.frente
    );
    assert_eq!(
        rojo.texto.trim(),
        "ROJO",
        "y nada mas: el trozo se corta ahi"
    );

    // 1b. Y `1;32` es negrita sobre el verde bajo, que la negrita **aclara**
    //     al verde de arriba: es la regla de xterm, y sin ella el verde de
    //     `git` y de `systemctl` sale apagado.
    let verde = filas
        .iter()
        .flat_map(|f| &f.trozos)
        .find(|t| t.texto.contains("VERDE"))
        .expect("la fila con VERDE");
    assert_eq!(verde.aspecto.frente, pintura::PALETA[10]);
    assert!(verde.aspecto.negrita, "el `1` de `1;32` es la negrita");

    // 1b bis. Y `7` es el intercambio: lo invertido lleva **fondo**, aunque el
    //     fondo fuera el de siempre. Es lo que pinta la barra de `vim`, los
    //     menus de `htop` y lo seleccionado de `ls`, y sin resolver los dos
    //     colores antes de intercambiarlos se quedaria invisible.
    let invertido = filas
        .iter()
        .flat_map(|f| &f.trozos)
        .find(|t| t.texto.contains("INV"))
        .expect("la fila con INV");
    assert_eq!(invertido.aspecto.fondo, Some(pintura::FRENTE));
    assert_eq!(invertido.aspecto.frente, pintura::FONDO);

    // 1c. La fila vacia de en medio **sigue ahi**: si una fila sin nada se
    //     quedara sin hijos, mediria cero de alto y el hueco entre dos
    //     bloques se cerraria.
    let vacias = filas.iter().filter(|f| f.trozos.is_empty()).count();
    assert!(vacias >= 1, "el `\\n\\n` deja una fila vacia en medio");
    let enseñado = en_pantalla_de(&terminal);
    let lineas: Vec<&str> = enseñado.lines().collect();
    assert_eq!(
        lineas.len(),
        filas.len(),
        "cada fila, una linea: {lineas:?}"
    );
    assert!(
        lineas.contains(&" "),
        "la fila vacia lleva un espacio dentro, y enseña {lineas:?}"
    );

    // 2. Y lo que el control enseña lo lleva dentro.
    let en_pantalla = en_pantalla_de(&terminal);
    assert!(
        en_pantalla.contains("ROJO") && en_pantalla.contains("VERDE"),
        "lo que enseñan los controles: {en_pantalla:?}"
    );

    // 3. Lo que de verdad cierra el camino: los pixeles. Se deja correr el
    //    bucle hasta que haya fotograma, porque el reloj de dibujo va por su
    //    cuenta en el hilo de render.
    esperar(&mut terminal, "la ventana entrega un fotograma", |t| {
        t.montada().techo().superficie().hay_fotograma()
    });
    let (rojos, verdes, texto) = terminal
        .montada()
        .techo()
        .superficie()
        .mirar_fotograma(|f| {
            (
                cuantos(&f.pixeles, lunui::tema::de(pintura::PALETA[1]), 8),
                cuantos(&f.pixeles, lunui::tema::de(pintura::PALETA[10]), 8),
                cuantos(&f.pixeles, lunui::tema::de(pintura::FRENTE), 8),
            )
        })
        .expect("acaba de decir que lo tenia");
    // El rectangulo de lo invertido son cientos de pixeles del color del
    // texto, muchos mas que las letras de una palabra: es la unica forma de
    // ver que el `Border` con su brocha llego al dibujo.
    assert!(
        texto > 100,
        "el rectangulo de lo invertido tendria que pintar cientos de pixeles \
         del color del texto, y hay {texto}"
    );
    assert!(
        rojos > 0 && verdes > 0,
        "la ventana tendria que tener pixeles rojos y verdes, y tiene {rojos} \
         rojos y {verdes} verdes (del color de siempre hay {texto})"
    );

    // Y la conexion sigue viva despues de entregar el fotograma, que es la
    // prueba de que el buffer estaba bien.
    assert_eq!(terminal.vuelta().expect("sigue viva"), Vuelta::Sigue);
}

/// Lo que los controles enseñan, en una cadena.
fn en_pantalla_de(terminal: &Terminal) -> String {
    terminal.en_pantalla().unwrap_or_default()
}

/// Da vueltas al bucle del terminal hasta que se cumpla lo que se pide.
///
/// Noventa segundos y no treinta: con treinta **fallo una vez**, justo en la
/// vuelta en la que cargo estaba compilando los otros cinco binarios de test
/// de la crate. Hay que esperar a sway, a la pty, a bash y al hilo de render, y
/// con la maquina a tope cada uno va a su ritmo; este plazo no comprueba nada,
/// solo evita acusar al cambio de lo que fue la carga de la maquina.
fn esperar(terminal: &mut Terminal, que: &str, condicion: impl Fn(&Terminal) -> bool) {
    let empezo = Instant::now();
    while !condicion(terminal) {
        assert!(
            empezo.elapsed() < Duration::from_secs(90),
            "no llego a pasar: {que}"
        );
        assert_eq!(
            terminal.vuelta().expect("la ventana y la pty siguen vivas"),
            Vuelta::Sigue,
            "el terminal se cerro antes de tiempo"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
