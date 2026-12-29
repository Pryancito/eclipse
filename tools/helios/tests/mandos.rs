//! Los controles de LunUI, usados: se les hace lo que les haria una mano y se
//! mira que dice el estado de la escena y que hay pintado en la capa.
//!
//! **Es una sola prueba a proposito**: LunUI vive en el hilo que lo arranco, y
//! `cargo test` reparte cada prueba a un hilo suyo.

use helios::cajas::{coloca, Medida};
use helios::escena::{Elemento, Escena, Tipo};
use helios::estado::Estado;
use helios::mandos::{aplica, Mandos};
use helios::medidas::Medidas;
use lunui::base::input::{Key, RawInputModifiers};
use std::time::Duration;

const NADA: RawInputModifiers = RawInputModifiers::empty();

const COMPRA: &str = r##"{"titulo":"c","fondo":"#060b14","frente":"#d6e6f5","ancho":520,"alto":560,"elementos":[
 {"tipo":"columna","hijos":[
  {"tipo":"fila","hijos":[
    {"tipo":"entrada","nombre":"nuevo","texto":"que falta"},
    {"tipo":"boton","texto":"Pon","color":"#38e1ff","accion":"anade","destino":"items","valor":"nuevo"}]},
  {"tipo":"lista","nombre":"items"},
  {"tipo":"interruptor","nombre":"noche","texto":"Noche","valor":"no"},
  {"tipo":"casilla","nombre":"avisos","texto":"Avisos","valor":"si"},
  {"tipo":"deslizador","nombre":"brillo","minimo":0,"maximo":100,"valor":"50"},
  {"tipo":"pestanas","nombre":"hoja","hijos":[
    {"tipo":"pestana","texto":"Una","hijos":[{"tipo":"casilla","nombre":"a","texto":"uno"}]},
    {"tipo":"pestana","texto":"Otra","hijos":[{"tipo":"casilla","nombre":"b","texto":"dos"}]}]}
 ]}]}"##;

/// Una ventana de Helios sin ventana.
struct Mesa {
    arbol: Escena,
    es: Escena,
    est: Estado,
    med: Medidas,
    m: Mandos,
}

impl Mesa {
    fn nueva(json: &str) -> Mesa {
        let arbol: Escena = serde_json::from_str(json).unwrap();
        let es = Escena::leer_tolerante(json).unwrap().0;
        let est = Estado::nueva(&es);
        let med = Medidas::new(4);
        let m = Mandos::nuevos(&es, &est, &med).expect("hay controles");
        Mesa {
            arbol,
            es,
            est,
            med,
            m,
        }
    }

    fn recoge(&mut self) {
        for s in self.m.sucesos() {
            if let (_, Some(n)) = aplica(&self.es, &mut self.est, s) {
                self.est.pulsa(&self.es.elementos[n]);
            }
        }
        self.m.pon(&self.est, &self.med);
    }

    fn el(&self, tipo: Tipo) -> Elemento {
        let suyo = |el: &&Elemento| el.clase() == Some(tipo);
        self.es.elementos.iter().find(suyo).unwrap().clone()
    }

    fn clic(&mut self, x: f32, y: f32) {
        self.m.raton(Some((x, y)));
        self.m.aprieta((x, y), true);
        self.m.aprieta((x, y), false);
        self.recoge();
    }

    /// Un clic a `x` del borde izquierdo de un control, a media altura.
    fn clic_en(&mut self, tipo: Tipo, x: f32) {
        let el = self.el(tipo);
        self.clic(el.x + x, el.y + el.alto / 2.0);
    }

    fn escribe(&mut self, s: &str) {
        self.m.escribe(s);
        self.recoge();
    }

    fn tecla(&mut self, k: Key, con: RawInputModifiers) {
        self.m.tecla(k, con);
        self.recoge();
    }

    fn vale(&self, nombre: &str) -> &str {
        self.est.valor(nombre).unwrap()
    }

    fn color(&self, x: f32, y: f32) -> [u8; 4] {
        let (capa, w, _) = self.m.capa();
        let i = (y as usize * w as usize + x as usize) * 4;
        capa[i..i + 4].try_into().unwrap()
    }
}

#[test]
fn los_controles_de_lunui_hacen_lo_que_la_escena_dice() {
    let mut t = Mesa::nueva(COMPRA);
    se_escribe_y_se_anade(&mut t);
    se_marca_y_se_apaga(&mut t);
    se_arrastra_el_deslizador(&mut t);
    se_cambia_de_hoja(&mut t);
    se_llega_con_el_tabulador(&mut t);
    la_capa_es_transparente_donde_no_hay_nada(&mut t);
    estirar_no_borra_lo_escrito(&mut t);
    asentado_no_gasta(&mut t);
    una_escena_sin_controles_no_arranca_nada();
}

fn se_escribe_y_se_anade(t: &mut Mesa) {
    t.clic_en(Tipo::Entrada, 60.0);
    assert!(t.m.quiere_teclas());
    t.escribe("Pan");
    t.escribe("n");
    t.tecla(Key::Back, NADA);
    assert_eq!(t.vale("nuevo"), "Pan");
    // Se escribe donde esta el cursor, no al final.
    t.tecla(Key::Home, NADA);
    t.escribe("¡");
    assert_eq!(t.vale("nuevo"), "¡Pan");
    // Y con todo elegido, encima.
    t.tecla(Key::A, RawInputModifiers::CONTROL);
    t.escribe("Leche");
    assert_eq!(t.vale("nuevo"), "Leche");

    t.clic_en(Tipo::Boton, 20.0);
    assert_eq!(t.est.lista("items").unwrap().lineas, ["Leche"]);
    assert_eq!(t.vale("nuevo"), "");
    // Pulsar el boton no quita de donde se estaba escribiendo.
    t.escribe("Pan");
    assert_eq!(t.vale("nuevo"), "Pan");
}

fn se_marca_y_se_apaga(t: &mut Mesa) {
    for (tipo, nombre, antes, luego) in [
        (Tipo::Interruptor, "noche", "no", "si"),
        (Tipo::Casilla, "avisos", "si", "no"),
    ] {
        assert_eq!(t.vale(nombre), antes);
        t.clic_en(tipo, 10.0);
        assert_eq!(t.vale(nombre), luego, "{nombre}");
        t.clic_en(tipo, 10.0);
        assert_eq!(t.vale(nombre), antes, "{nombre}");
    }
}

fn se_arrastra_el_deslizador(t: &mut Mesa) {
    let el = t.el(Tipo::Deslizador);
    let (x0, ancho) = helios::controles::rail(&el);
    let y = el.y + el.alto / 2.0;
    t.m.raton(Some((x0 + ancho / 2.0, y)));
    t.m.aprieta((x0 + ancho / 2.0, y), true);
    t.m.raton(Some((x0 + ancho * 0.75, y)));
    t.recoge();
    let a_medias: f32 = t.vale("brillo").parse().unwrap();
    assert!((70.0..=80.0).contains(&a_medias), "{a_medias}");
    t.m.raton(Some((x0 + ancho * 2.0, y)));
    t.m.aprieta((x0 + ancho * 2.0, y), false);
    t.recoge();
    assert_eq!(t.vale("brillo"), "100");
}

fn se_cambia_de_hoja(t: &mut Mesa) {
    assert_eq!(t.vale("hoja"), "Una");
    t.clic_en(Tipo::Tira, 90.0);
    assert_eq!(t.vale("hoja"), "Otra");
    t.clic_en(Tipo::Tira, 20.0);
    assert_eq!(t.vale("hoja"), "Una");
}

fn se_llega_con_el_tabulador(t: &mut Mesa) {
    t.clic_en(Tipo::Entrada, 60.0);
    // De la caja al boton, y el espacio lo pulsa.
    t.tecla(Key::Tab, NADA);
    assert!(t.m.quiere_teclas());
    let antes = t.est.lista("items").unwrap().lineas.len();
    t.tecla(Key::Space, NADA);
    assert_eq!(t.est.lista("items").unwrap().lineas.len(), antes + 1);
    // Y con las mayusculas se vuelve a la caja.
    t.tecla(Key::Tab, RawInputModifiers::SHIFT);
    t.escribe("sal");
    assert!(t.vale("nuevo").contains("sal"));
}

fn la_capa_es_transparente_donde_no_hay_nada(t: &mut Mesa) {
    t.m.asienta();
    assert_eq!(t.color(2.0, 2.0), [0; 4], "fuera de los controles");
    let el = t.el(Tipo::Boton);
    // Por encima de las letras.
    let (x, y) = (el.x + el.ancho / 2.0, el.y + 5.0);
    // El color que dijo el modelo, sin aclarar ni oscurecer.
    assert_eq!(t.color(x, y), [0x38, 0xe1, 0xff, 0xff]);

    // Y al pegarla, debajo sigue lo que hubiera, en el orden de Wayland.
    let (_, w, h) = t.m.capa();
    let mut cuadro = vec![7u8; (w * h * 4) as usize];
    t.m.pega(&mut cuadro, w as usize);
    assert_eq!(cuadro[..4], [7; 4]);
    let i = (y as usize * w as usize + x as usize) * 4;
    assert_eq!(cuadro[i..i + 3], [0xff, 0xe1, 0x38]);
}

fn estirar_no_borra_lo_escrito(t: &mut Mesa) {
    t.clic_en(Tipo::Entrada, 60.0);
    t.escribe("x");
    let escrito = t.vale("nuevo").to_string();
    t.es = coloca(&t.arbol, Medida::Esta(900, 700));
    t.m.acomoda(&t.es, &t.est, &t.med);
    t.m.asienta();
    let (_, w, h) = t.m.capa();
    assert_eq!((w, h), (900, 700));
    // Es la misma caja: con el foco puesto y lo escrito dentro.
    assert!(t.m.quiere_teclas());
    t.escribe("y");
    assert_eq!(t.vale("nuevo").len(), escrito.len() + 1);
    // Y el boton esta donde ha ido a parar.
    let antes = t.est.lista("items").unwrap().lineas.len();
    t.clic_en(Tipo::Boton, 20.0);
    assert_eq!(t.est.lista("items").unwrap().lineas.len(), antes + 1);
}

fn asentado_no_gasta(t: &mut Mesa) {
    // Otra escena: los controles son otros y ninguno tiene el foco.
    let otra = r##"{"titulo":"c","fondo":"#060b14","frente":"#d6e6f5","ancho":300,"alto":200,"elementos":[
      {"tipo":"boton","x":20,"y":20,"ancho":100,"alto":40,"texto":"Ya","color":"#38e1ff"}]}"##;
    t.es = Escena::leer_tolerante(otra).unwrap().0;
    t.est = Estado::nueva(&t.es);
    t.m.acomoda(&t.es, &t.est, &t.med);
    t.m.asienta();
    assert!(!t.m.quiere_teclas());
    std::thread::sleep(Duration::from_millis(150));
    assert!(!t.m.en_marcha());
    assert!(!t.m.vuelta(), "quieto no se pinta");
    // Pasar por encima lo despierta.
    t.m.raton(Some((60.0, 40.0)));
    assert!(t.m.en_marcha());
}

fn una_escena_sin_controles_no_arranca_nada() {
    let es = Escena::leer_tolerante(
        r##"{"titulo":"c","fondo":"#060b14","frente":"#d6e6f5","ancho":300,"alto":200,"elementos":[
          {"tipo":"rect","x":20,"y":20,"ancho":100,"alto":40,"color":"#38e1ff"}]}"##,
    )
    .unwrap()
    .0;
    assert!(Mandos::nuevos(&es, &Estado::nueva(&es), &Medidas::new(4)).is_none());
}
