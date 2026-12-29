//! Los controles de LunUI en la ventana de Helios: lo que va y viene entre
//! [`helios::mandos`] y el resto de [`Ventana`].
//!
//! Todo lo de aqui contesta «no era para mi» cuando no hay controles de LunUI,
//! y entonces la ventana sigue como cuando se los pintaba ella.

use super::*;

#[cfg(feature = "lunui")]
use helios::mandos::{aplica, Mandos};
#[cfg(feature = "lunui")]
use lunui::base::input::{Key as Tecla, RawInputModifiers};

/// El bit de las mayusculas en `mods_depressed`.
pub const MOD_MAYUS: u32 = 1;

/// Lo que LunUI hace con cada tecla que no es una letra.
#[cfg(feature = "lunui")]
fn tecla_de(code: u32) -> Option<Tecla> {
    Some(match code {
        KEY_BACKSPACE_WL => Tecla::Back,
        KEY_TAB_WL => Tecla::Tab,
        102 => Tecla::Home,
        103 => Tecla::Up,
        105 => Tecla::Left,
        106 => Tecla::Right,
        107 => Tecla::End,
        108 => Tecla::Down,
        111 => Tecla::Delete,
        _ => return None,
    })
}

/// Y las que con el Control son una orden: todo, copiar, pegar, cortar y
/// deshacer.
#[cfg(feature = "lunui")]
fn orden_de(code: u32) -> Option<Tecla> {
    Some(match code {
        KEY_A_WL => Tecla::A,
        46 => Tecla::C,
        KEY_V_WL => Tecla::V,
        45 => Tecla::X,
        44 => Tecla::Z,
        21 => Tecla::Y,
        _ => return tecla_de(code),
    })
}

#[cfg(feature = "lunui")]
impl Ventana {
    /// Los controles de la escena que hay puesta ahora.
    pub(super) fn pon_los_mandos(&mut self) {
        match self.mandos.as_mut() {
            Some(m) => m.acomoda(&self.puesta, &self.estado, &self.m),
            None => self.mandos = Mandos::nuevos(&self.puesta, &self.estado, &self.m),
        }
        self.estado.los_hace_lunui(self.mandos.is_some());
    }

    /// Una vuelta: enseñar lo que dice el estado y pintar la capa si toca.
    pub(super) fn vuelta_de_los_mandos(&mut self, cambio: bool) -> bool {
        // Un rotulo puede llevar una medida, que cambia sin que nadie toque
        // nada; diez veces por segundo es lo que se puede leer.
        let toca = cambio || self.rotulos.elapsed() >= Duration::from_millis(100);
        let Some(m) = self.mandos.as_mut() else {
            return false;
        };
        if toca {
            self.rotulos = Instant::now();
            m.pon(&self.estado, &self.m);
        }
        let nueva = m.vuelta();
        #[cfg(feature = "gpu")]
        if let (true, Some(g)) = (nueva, self.gpu.as_mut()) {
            let (capa, w, h) = m.capa();
            g.pon_la_capa(capa, w, h);
        }
        nueva
    }

    pub(super) fn mandos_en_marcha(&self) -> bool {
        self.mandos.as_ref().is_some_and(Mandos::en_marcha)
    }

    /// Lo que se ha hecho en los controles, llevado a la escena.
    fn recoge_de_los_mandos(&mut self) {
        let sucesos = self.mandos.as_mut().map_or_else(Vec::new, |m| m.sucesos());
        for s in sucesos {
            let (cambio, boton) = aplica(&self.puesta, &mut self.estado, s);
            if cambio {
                self.repinta = true;
                self.sucio = true;
            }
            if let Some(el) = boton.and_then(|n| self.puesta.elementos.get(n)).cloned() {
                self.pulsa_el_boton(&el);
            }
        }
    }

    pub(super) fn raton_a_los_mandos(&mut self, donde: Option<(f32, f32)>) {
        if let Some(m) = self.mandos.as_mut() {
            m.raton(donde);
            self.recoge_de_los_mandos();
        }
    }

    /// El boton del raton, apretado o suelto. Dice si lo que hay debajo es un
    /// control de LunUI: si no, es de la escena.
    pub(super) fn boton_a_los_mandos(&mut self, si: bool) -> bool {
        let (x, y) = self.donde;
        let Some(m) = self.mandos.as_mut() else {
            return false;
        };
        m.aprieta((x, y), si);
        self.recoge_de_los_mandos();
        if !si && self.sucio {
            self.recuerda();
        }
        self.hay_un_mando_en(x, y)
    }

    fn hay_un_mando_en(&self, x: f32, y: f32) -> bool {
        helios::estado::pulsado(&self.puesta, &self.estado, x, y)
            .is_some_and(helios::controles::es_uno)
    }

    /// La rueda. Una lista de un fichero la pinta la escena, y es suya.
    pub(super) fn rueda_a_los_mandos(&mut self, pasos: f32) -> bool {
        let (x, y) = self.donde;
        if !self.hay_un_mando_en(x, y) {
            return false;
        }
        let Some(m) = self.mandos.as_mut() else {
            return false;
        };
        m.rueda((x, y), pasos);
        self.recoge_de_los_mandos();
        true
    }

    /// Una tecla. Dice si era para un control.
    pub(super) fn tecla_a_los_mandos(&mut self, code: u32) -> bool {
        let Some(m) = self.mandos.as_mut() else {
            return false;
        };
        let mut con = RawInputModifiers::empty();
        if self.ctrl {
            con |= RawInputModifiers::CONTROL;
        }
        if self.mayus {
            con |= RawInputModifiers::SHIFT;
        }
        if code == KEY_TAB_WL {
            m.tecla(Tecla::Tab, con);
        } else if !m.quiere_teclas() {
            return false;
        } else if self.ctrl {
            if let Some(k) = orden_de(code) {
                m.tecla(k, con);
            }
        } else if let Some(k) = tecla_de(code) {
            m.tecla(k, con);
        } else if self.estado.escribiendo() {
            // Intro mientras se escribe es el boton de al lado, que es cosa de
            // la escena.
            if [KEY_ENTER_WL, KEY_KPENTER_WL].contains(&code) {
                return false;
            }
            let letras = match self.letras.as_mut() {
                Some(t) => t.escribe(code),
                None => helios::estado::tecla(code).map(String::from),
            };
            if let Some(s) = letras {
                m.escribe(&s);
            }
        } else if [KEY_ENTER_WL, KEY_KPENTER_WL].contains(&code) {
            m.tecla(Tecla::Enter, con);
        } else if code == KEY_ESPACIO_WL {
            m.tecla(Tecla::Space, con);
        } else {
            return false;
        }
        self.recoge_de_los_mandos();
        self.repinta = true;
        true
    }

    /// La capa de los controles sobre un cuadro pintado por la CPU.
    pub(super) fn pega_los_mandos(&self, cuadro: &mut [u8]) {
        if let Some(m) = self.mandos.as_ref() {
            m.pega(cuadro, self.w as usize);
        }
    }
}

/// El espacio, que con el tabulador puesto en un control lo pulsa.
#[cfg(feature = "lunui")]
const KEY_ESPACIO_WL: u32 = 57;

/// Un volcado con LunUI: los gestos van a los controles de verdad, y lo que
/// queda es la capa con todo ya quieto.
#[cfg(feature = "lunui")]
pub(super) fn capa_de_un_volcado(
    es: &Escena,
    est: &mut Estado,
    med: &Medidas,
    gestos: &[(String, String)],
) -> Option<Mandos> {
    let mut m = Mandos::nuevos(es, est, med)?;
    est.los_hace_lunui(true);
    for (que, valor) in gestos {
        if que == "--teclea" {
            m.escribe(valor);
        } else {
            let punto = punto_de(valor);
            m.raton(punto);
            est.apunta(es, punto);
            if let (Some(p), "--clic") = (punto, que.as_str()) {
                m.aprieta(p, true);
                m.aprieta(p, false);
            }
        }
        for s in m.sucesos() {
            if let (_, Some(n)) = aplica(es, est, s) {
                est.pulsa(&es.elementos[n]);
            }
        }
        m.pon(est, med);
    }
    m.asienta();
    Some(m)
}

#[cfg(not(feature = "lunui"))]
impl Ventana {
    pub(super) fn pon_los_mandos(&mut self) {}
    pub(super) fn vuelta_de_los_mandos(&mut self, _: bool) -> bool {
        false
    }
    pub(super) fn mandos_en_marcha(&self) -> bool {
        false
    }
    pub(super) fn raton_a_los_mandos(&mut self, _: Option<(f32, f32)>) {}
    pub(super) fn boton_a_los_mandos(&mut self, _: bool) -> bool {
        false
    }
    pub(super) fn rueda_a_los_mandos(&mut self, _: f32) -> bool {
        false
    }
    pub(super) fn tecla_a_los_mandos(&mut self, _: u32) -> bool {
        false
    }
    pub(super) fn pega_los_mandos(&self, _: &mut [u8]) {}
}

/// «X,Y», como lo llevan `--clic` y `--raton`.
pub(super) fn punto_de(valor: &str) -> Option<(f32, f32)> {
    let (x, y) = valor.split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}
