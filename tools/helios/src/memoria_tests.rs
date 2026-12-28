//! Que una ventana se acuerde: lo guardado vuelve, y lo que ya no esta no
//! estorba.

use super::*;
use crate::escena::{Accion, Escena, Tipo};

/// Un directorio propio, con la puerta de la crate: cual es el de la cache lo
/// dice una variable de entorno, y el entorno es uno por proceso.
struct Dir(
    std::path::PathBuf,
    #[allow(dead_code)] std::sync::MutexGuard<'static, ()>,
);

impl Dir {
    fn nueva(nombre: &str) -> Dir {
        let guard = crate::cache::de_una_en_una();
        let p = std::env::temp_dir().join(format!("helios-mem-{nombre}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        // SAFETY: the lock above is what makes this the only thread touching
        // the environment.
        unsafe { std::env::set_var("HELIOS_CACHE", &p) };
        Dir(p, guard)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
        // SAFETY: as above; the lock is still held until this returns.
        unsafe { std::env::remove_var("HELIOS_CACHE") };
    }
}

fn elemento(tipo: Tipo, nombre: &str, texto: &str) -> crate::escena::Elemento {
    crate::escena::Elemento {
        tipo: tipo.nombre().into(),
        x: 10.0,
        y: 10.0,
        ancho: 100.0,
        alto: 40.0,
        tam: 20.0,
        texto: texto.into(),
        nombre: nombre.into(),
        alfa: 1.0,
        ..Default::default()
    }
}

fn tecla(accion: Accion, valor: &str, destino: &str) -> crate::escena::Elemento {
    crate::escena::Elemento {
        tipo: Tipo::Boton.nombre().into(),
        x: 10.0,
        y: 60.0,
        ancho: 40.0,
        alto: 40.0,
        texto: "+".into(),
        accion: accion.nombre().into(),
        valor: valor.into(),
        destino: destino.into(),
        alfa: 1.0,
        ..Default::default()
    }
}

fn lista() -> Escena {
    Escena {
        titulo: "l".into(),
        ancho: 200,
        alto: 200,
        fondo: "#000000".into(),
        frente: "#ffffff".into(),
        elementos: vec![
            elemento(Tipo::Campo, "cuenta", "0"),
            elemento(Tipo::Campo, "tarea1", ""),
            tecla(Accion::Suma, "1", "cuenta"),
            tecla(Accion::Alterna, "X", "tarea1"),
        ],
    }
}

fn pulsa(es: &Escena, est: &mut Estado, a: Accion) {
    let el = es
        .elementos
        .iter()
        .find(|el| el.accion() == Some(a))
        .expect("esa tecla esta");
    assert!(est.pulsa(el), "la pulsacion tiene que cambiar algo");
}

#[test]
fn lo_que_una_ventana_guarda_vuelve_al_abrirla() {
    let _d = Dir::nueva("vuelve");
    let es = lista();
    let mut est = Estado::nueva(&es);
    pulsa(&es, &mut est, Accion::Suma);
    pulsa(&es, &mut est, Accion::Suma);
    pulsa(&es, &mut est, Accion::Alterna);
    guardar("lista de la compra", &est);

    // Otra vez la misma ventana, desde cero: la escena la da la cache y los
    // campos los da esto.
    let mut otra = Estado::nueva(&es);
    assert_eq!(
        otra.valor("cuenta"),
        Some("0"),
        "empieza como la escena diga"
    );
    assert_eq!(cargar("lista de la compra", &mut otra), 2);
    assert_eq!(otra.valor("cuenta"), Some("2"));
    assert_eq!(otra.valor("tarea1"), Some("X"));

    // Y la cuenta sigue contando desde donde estaba, que es lo que hace que
    // esto valga de algo.
    pulsa(&es, &mut otra, Accion::Suma);
    assert_eq!(otra.valor("cuenta"), Some("3"));
}

#[test]
fn otra_ventana_no_ve_lo_de_esta() {
    let _d = Dir::nueva("otra");
    let es = lista();
    let mut est = Estado::nueva(&es);
    pulsa(&es, &mut est, Accion::Suma);
    guardar("lista de la compra", &est);
    // La clave es la cadena ENTERA de pasos, asi que afinar la escena no
    // hereda los valores de otra ventana que no es esta.
    let mut otra = Estado::nueva(&es);
    assert_eq!(cargar("lista de la compra | con mas lineas", &mut otra), 0);
    assert_eq!(otra.valor("cuenta"), Some("0"));
}

#[test]
fn un_campo_que_ya_no_esta_se_queda_fuera() {
    let _d = Dir::nueva("fuera");
    let es = lista();
    let mut est = Estado::nueva(&es);
    pulsa(&es, &mut est, Accion::Suma);
    pulsa(&es, &mut est, Accion::Alterna);
    guardar("w", &est);

    // La escena de despues solo tiene uno de los dos campos: el que sigue ahi
    // vuelve, y el otro no es un error, simplemente ya no es de nadie.
    let mas_corta = Escena {
        elementos: vec![elemento(Tipo::Campo, "cuenta", "0")],
        ..lista()
    };
    let mut otra = Estado::nueva(&mas_corta);
    assert_eq!(cargar("w", &mut otra), 1);
    assert_eq!(otra.valor("cuenta"), Some("1"));
}

#[test]
fn un_reloj_vuelve_con_sus_segundos_y_parado() {
    let _d = Dir::nueva("reloj");
    let es = Escena {
        elementos: vec![
            elemento(Tipo::Reloj, "crono", ""),
            tecla(Accion::Cuenta, "", "crono"),
        ],
        ..lista()
    };
    let mut est = Estado::nueva(&es);
    pulsa(&es, &mut est, Accion::Cuenta);
    est.avanza(0.0);
    est.avanza(12.5);
    assert_eq!(est.valor("crono"), Some("0:12.5"));
    guardar("w", &est);

    let mut otra = Estado::nueva(&es);
    assert_eq!(cargar("w", &mut otra), 1);
    assert_eq!(otra.valor("crono"), Some("0:12.5"));
    // **Parado**: la ventana estuvo cerrada y ahi no se conto ningun segundo.
    // Un cronometro que siguiera andando solo estaria mintiendo.
    assert!(!otra.andando());
    otra.avanza(0.0);
    otra.avanza(30.0);
    assert_eq!(otra.valor("crono"), Some("0:12.5"));
}

#[test]
fn con_la_memoria_apagada_no_se_guarda_nada() {
    let _d = Dir::nueva("apagada");
    // SAFETY: the lock inside `Dir` is held for as long as this test runs.
    unsafe { std::env::set_var("HELIOS_MEMORIA", "0") };
    let es = lista();
    let mut est = Estado::nueva(&es);
    pulsa(&es, &mut est, Accion::Suma);
    guardar("w", &est);
    let mut otra = Estado::nueva(&es);
    assert_eq!(cargar("w", &mut otra), 0);
    assert_eq!(otra.valor("cuenta"), Some("0"));
    // SAFETY: as above.
    unsafe { std::env::remove_var("HELIOS_MEMORIA") };
}
