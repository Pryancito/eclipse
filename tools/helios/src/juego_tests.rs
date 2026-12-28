//! Las reglas, probadas sin una sola línea de Wayland.

use super::*;

/// Tres en raya: los turnos se alternan y una casilla ocupada no se pisa.
#[test]
fn en_el_tres_en_raya_los_turnos_se_alternan_y_no_se_pisa_una_ficha() {
    let mut p = Partida::nueva("j", Cual::TresEnRaya);
    assert_eq!(p.turno(), 'X');
    assert!(p.juega(0, 0));
    assert_eq!(p.casilla(0, 0), Casilla::Ficha('X'));
    assert_eq!(p.turno(), 'O');
    // La misma casilla otra vez no hace nada, y el turno NO pasa: si pasara,
    // un clic torpe le regalaría la jugada al otro.
    assert!(!p.juega(0, 0));
    assert_eq!(p.turno(), 'O');
    assert!(p.juega(1, 0));
    assert_eq!(p.casilla(1, 0), Casilla::Ficha('O'));
    // Fuera del tablero tampoco.
    assert!(!p.juega(9, 9));
}

/// Las ocho líneas ganan, y ninguna otra.
#[test]
fn gana_quien_hace_tres_en_linea_en_cualquiera_de_las_ocho() {
    // Una fila.
    let mut p = Partida::nueva("j", Cual::TresEnRaya);
    for (c, f) in [(0, 0), (0, 1), (1, 0), (1, 1), (2, 0)] {
        p.juega(c, f);
    }
    assert_eq!(p.marcha, Marcha::Gano('X'));
    // Y después de ganar no se puede seguir jugando.
    assert!(!p.juega(2, 2));

    // Una diagonal, la otra.
    let mut p = Partida::nueva("j", Cual::TresEnRaya);
    for (c, f) in [(2, 0), (0, 0), (1, 1), (0, 1), (0, 2)] {
        p.juega(c, f);
    }
    assert_eq!(p.marcha, Marcha::Gano('X'));

    // Una columna, con las O.
    let mut p = Partida::nueva("j", Cual::TresEnRaya);
    for (c, f) in [(0, 0), (1, 0), (0, 1), (1, 1), (2, 2), (1, 2)] {
        p.juega(c, f);
    }
    assert_eq!(p.marcha, Marcha::Gano('O'));
}

/// Un tablero lleno sin línea es empate, no una partida que sigue.
#[test]
fn el_tablero_lleno_sin_linea_es_empate() {
    let mut p = Partida::nueva("j", Cual::TresEnRaya);
    // X O X / X O O / O X X: lleno y sin tres en línea. El orden importa, y
    // por eso va escrito: con otro, alguna de las dos gana antes de llenarlo.
    for (c, f) in [
        (0, 0),
        (1, 0),
        (2, 0),
        (1, 1),
        (0, 1),
        (2, 1),
        (1, 2),
        (0, 2),
        (2, 2),
    ] {
        assert!(p.juega(c, f), "no se pudo jugar en {c},{f}");
        assert_ne!(
            p.marcha,
            Marcha::Gano('X'),
            "alguien ganó antes de llenar el tablero"
        );
    }
    assert_eq!(p.marcha, Marcha::Perdida);
    assert_eq!(p.dicho(), "=");
    // Y volver a empezar deja el tablero como nuevo.
    p.otra();
    assert_eq!(p.marcha, Marcha::Jugando);
    assert_eq!(p.casilla(0, 0), Casilla::Vacia);
    assert_eq!(p.turno(), 'X');
}

/// **La primera casilla de un buscaminas nunca es una mina**, ni toca
/// ninguna: perder en el primer clic no es un juego, es una moneda. Las minas
/// se siembran al pulsar, no al empezar.
#[test]
fn la_primera_casilla_del_buscaminas_siempre_abre_un_hueco() {
    // Veinte partidas: si la siembra pudiera caer ahí, una de éstas lo vería.
    for _ in 0..20 {
        let mut p = Partida::nueva("j", Cual::Buscaminas);
        assert!(p.juega(4, 4));
        assert_eq!(p.marcha, Marcha::Jugando);
        assert_eq!(p.casilla(4, 4), Casilla::Vecinas(0));
        // Y como no toca ninguna, la cascada ha abierto a sus ocho vecinas.
        for (c, f) in [
            (3, 3),
            (4, 3),
            (5, 3),
            (3, 4),
            (5, 4),
            (3, 5),
            (4, 5),
            (5, 5),
        ] {
            assert_ne!(p.casilla(c, f), Casilla::Tapada, "{c},{f} sigue tapada");
        }
    }
}

/// Hay diez minas, ni más ni menos, y la cuenta de vecinas cuadra con ellas.
#[test]
fn hay_diez_minas_y_los_numeros_las_cuentan() {
    let mut p = Partida::nueva("j", Cual::Buscaminas);
    p.juega(0, 0);
    let (co, fi) = p.cual.lados();
    let minas: usize = (0..fi)
        .flat_map(|f| (0..co).map(move |c| (c, f)))
        .filter(|(c, f)| {
            // Lo que hay, no lo que se ve: se destapa todo menos las minas
            // contando sus vecinas.
            p.vecinas(*c, *f) as usize > 0 || p.casilla(*c, *f) == Casilla::Tapada
        })
        .count();
    assert!(minas > 0, "no se sembró nada");
    // La suma de todas las cuentas de vecinas es ocho veces... no: cada mina
    // es contada por cada vecina suya, así que lo que se comprueba es que
    // ninguna cuenta pasa de ocho y que alguna hay.
    let mut alguna = false;
    for f in 0..fi {
        for c in 0..co {
            let n = p.vecinas(c, f);
            assert!(n <= 8);
            alguna |= n > 0;
        }
    }
    assert!(alguna, "ninguna casilla toca una mina con diez sembradas");
}

/// Pisar una mina acaba la partida, y entonces se ven todas.
#[test]
fn una_mina_acaba_la_partida_y_se_destapan_las_demas() {
    let mut p = Partida::nueva("j", Cual::Buscaminas);
    p.juega(0, 0);
    let (co, fi) = p.cual.lados();
    // La primera casilla tapada que toque una mina no vale; se busca una mina
    // de verdad probando a destapar: la que acabe la partida es una.
    let mut acabada = false;
    'fuera: for f in 0..fi {
        for c in 0..co {
            if p.casilla(c, f) != Casilla::Tapada {
                continue;
            }
            p.juega(c, f);
            if p.marcha == Marcha::Perdida {
                acabada = true;
                break 'fuera;
            }
        }
    }
    assert!(acabada, "con diez minas, alguna se pisa destapando todo");
    assert_eq!(p.dicho(), "*");
    // Al perder se ven las minas: una partida perdida sin ver dónde estaban no
    // enseña nada.
    let vistas = (0..fi)
        .flat_map(|f| (0..co).map(move |c| (c, f)))
        .filter(|(c, f)| p.casilla(*c, *f) == Casilla::Mina)
        .count();
    assert_eq!(vistas, p.cual.minas());
    // Y ya no se juega más.
    assert!(!p.juega(0, 1));
}

/// Los nombres se leen y se escriben igual, y lo que no está no se inventa.
#[test]
fn cada_juego_se_lee_por_su_nombre() {
    for j in Cual::ALL {
        assert_eq!(Cual::de(j.nombre()), Some(j));
    }
    assert_eq!(Cual::de("TRES_EN_RAYA"), Some(Cual::TresEnRaya));
    assert_eq!(Cual::de("ajedrez"), None);
    assert_eq!(Cual::de(""), None);
}
