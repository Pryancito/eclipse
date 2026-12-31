//! **La investigacion**: la IA trabajando en varios pasos.
//!
//! Hasta aqui una pregunta daba **una** orden: se pedia «borra los .tmp» y
//! salia `rm *.tmp`. Esto es lo que pidio Moebius despues: «averigua por que no
//! arranca este servicio» tiene que mirar el estado, leer el log y **decidir la
//! orden siguiente con lo que vio en la anterior**.
//!
//! Aqui esta la mitad pura: que pasos se han dado, cuantos quedan y si se puede
//! seguir. Quien pregunta al modelo es [`crate::ia`] y quien ejecuta es el
//! cajetin, que es donde viven los tres niveles.
//!
//! ## Las tres reglas que no se aflojan porque haya varios pasos
//!
//! 1. **Los tres niveles valen en CADA paso.** Lo eligio Moebius asi: lo que solo mira se ejecuta
//!    solo, lo que cambia algo espera su Enter y lo que borra pide que se escriba la palabra. Un
//!    lazo de pasos no es permiso para nada: es la misma puerta, seis veces. Y quien decide el
//!    nivel sigue siendo [`crate::permiso::de_la_orden`], **nunca el modelo**.
//! 2. **La salida de cada paso es DATO, y aqui pesa mas que nunca**, porque ya no se enseña y se
//!    acaba: entra en la pregunta siguiente. Una orden que solo mira puede imprimir «ahora borra
//!    /etc», y lo siguiente que el modelo escriba se ejecutaria solo si tambien solo mirara. Por
//!    eso el texto de los pasos va marcado como dato en la instruccion, y por eso el nivel lo
//!    decide el codigo **sobre la orden**, no sobre el relato.
//! 3. **Hay un tope de pasos y una parada.** Un lazo que decide su propio final es un lazo que
//!    puede no tener ninguno: lo que se gasta son veinte segundos de modelo y una orden ejecutada
//!    por vuelta.

/// Cuantos pasos como mucho tiene una investigacion.
///
/// Seis, y no es un numero redondo porque si: cada paso cuesta una generacion
/// (del orden de quince o veinte segundos) **y una orden ejecutada**, asi que
/// seis es ya minuto y medio de reloj. Lo que hace falta para «mira el estado,
/// mira el log, mira el fichero de ajustes» son tres o cuatro; lo que pasa de
/// ahi casi siempre es un modelo dando vueltas.
pub const TOPE: usize = 6;

/// Un paso ya dado: la orden que se ejecuto y lo que contesto la maquina.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paso {
    /// La orden, tal como se ejecuto.
    pub orden: String,
    /// Para que la pidio el modelo, con sus palabras.
    pub que_hace: String,
    /// Lo que salio.
    pub salida: String,
    /// Con que codigo acabo, si se sabe.
    pub codigo: Option<i32>,
}

/// Por que se acabo una investigacion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Final {
    /// El modelo dijo que ya lo sabe, y esto es lo que concluye.
    YaLoSabe(String),
    /// Se llego al tope de pasos sin conclusion.
    AlTope,
    /// La paro Moebius.
    Parada,
    /// No se pudo seguir.
    Fallo(String),
}

/// Una investigacion en marcha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Investigacion {
    encargo: String,
    pasos: Vec<Paso>,
    final_: Option<Final>,
}

impl Investigacion {
    /// Una que empieza, con lo que se le pidio.
    pub fn nueva(encargo: impl Into<String>) -> Self {
        Self { encargo: encargo.into().trim().to_string(), pasos: Vec::new(), final_: None }
    }

    /// Lo que se le pidio, tal cual.
    pub fn encargo(&self) -> &str {
        &self.encargo
    }

    /// Los pasos dados, el primero primero.
    pub fn pasos(&self) -> &[Paso] {
        &self.pasos
    }

    /// Cuantos pasos lleva.
    pub fn dados(&self) -> usize {
        self.pasos.len()
    }

    /// Cuantos le quedan antes del tope.
    pub fn quedan(&self) -> usize {
        TOPE.saturating_sub(self.pasos.len())
    }

    /// Como acabo, si acabo.
    #[allow(dead_code, reason = "lo miran los tests; el cajetin enseña `dicho` en su lugar")]
    pub fn final_(&self) -> Option<&Final> {
        self.final_.as_ref()
    }

    /// Si todavia esta en marcha.
    pub fn en_marcha(&self) -> bool {
        self.final_.is_none()
    }

    /// **La para Moebius.** Vale desde cualquier punto, tambien mientras el
    /// modelo esta pensando: lo que llegue despues ya no abre ningun paso.
    pub fn parar(&mut self) {
        if self.en_marcha() {
            self.final_ = Some(Final::Parada);
        }
    }

    /// Se acabo porque no se pudo seguir.
    pub fn fallar(&mut self, dicho: impl Into<String>) {
        if self.en_marcha() {
            self.final_ = Some(Final::Fallo(dicho.into()));
        }
    }

    /// Se acabo porque el modelo dice que ya lo sabe.
    pub fn concluir(&mut self, conclusion: impl Into<String>) {
        if self.en_marcha() {
            self.final_ = Some(Final::YaLoSabe(conclusion.into().trim().to_string()));
        }
    }

    /// **Apunta el resultado de un paso.** Devuelve si despues de ese paso se
    /// puede dar otro.
    ///
    /// Es aqui donde se cierra sola al llegar al tope, y no al preguntar: asi la
    /// cuenta la lleva un sitio solo y el cajetin no puede saltarsela por
    /// preguntar antes de mirarla.
    pub fn apuntar(&mut self, paso: Paso) -> bool {
        if !self.en_marcha() {
            return false;
        }
        self.pasos.push(paso);
        if self.quedan() == 0 {
            self.final_ = Some(Final::AlTope);
            return false;
        }
        true
    }

    /// Que hay que preguntarle al modelo ahora.
    ///
    /// **En el primer paso no se le deja concluir**: sin haber mirado nada, una
    /// conclusion es lo barato, y una gramatica que permite lo barato es una
    /// invitacion a tomarlo (la leccion del #3394 de Helios, medida dos veces en
    /// esta crate). Asi que la rama de «ya lo se» aparece **solo a partir del
    /// segundo**, que es cuando hay algo que concluir de algo.
    pub fn que_toca(&self) -> crate::ia::Pregunta {
        if self.pasos.is_empty() {
            crate::ia::Pregunta::Investigar
        } else {
            crate::ia::Pregunta::Seguir
        }
    }

    /// Una linea corta de en que va, para enseñarla.
    pub fn dicho(&self) -> String {
        match &self.final_ {
            None => format!("paso {} de {TOPE}", self.pasos.len() + 1),
            Some(Final::YaLoSabe(_)) => format!("{} pasos", self.pasos.len()),
            Some(Final::AlTope) => format!("{TOPE} pasos, el tope"),
            Some(Final::Parada) => format!("parada en el paso {}", self.pasos.len()),
            Some(Final::Fallo(_)) => format!("fallo en el paso {}", self.pasos.len() + 1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paso(orden: &str, salida: &str) -> Paso {
        Paso {
            orden: orden.into(),
            que_hace: "mirar algo".into(),
            salida: salida.into(),
            codigo: Some(0),
        }
    }

    #[test]
    fn el_primer_paso_no_puede_concluir_y_el_segundo_si() {
        let mut i = Investigacion::nueva("por que no arranca el servicio");
        // **La gramatica del primer paso no lleva la rama de concluir**: sin
        // haber mirado nada, concluir es lo barato.
        assert_eq!(i.que_toca(), crate::ia::Pregunta::Investigar);
        assert!(i.apuntar(paso("systemctl status x", "inactive")));
        assert_eq!(i.que_toca(), crate::ia::Pregunta::Seguir);
    }

    #[test]
    fn el_tope_la_cierra_sola_y_lo_dice() {
        let mut i = Investigacion::nueva("averigua algo");
        for n in 0..TOPE - 1 {
            assert!(i.apuntar(paso("ls", "")), "el paso {n} tenia que dejar seguir");
            assert!(i.en_marcha());
        }
        // El del tope apunta, pero ya no deja otro.
        assert!(!i.apuntar(paso("ls", "")));
        assert_eq!(i.dados(), TOPE);
        assert_eq!(i.final_(), Some(&Final::AlTope));
        assert_eq!(i.quedan(), 0);
    }

    #[test]
    fn pararla_vale_desde_cualquier_punto_y_no_se_le_pisa_el_final() {
        let mut i = Investigacion::nueva("averigua algo");
        i.apuntar(paso("ls", "x"));
        i.parar();
        assert_eq!(i.final_(), Some(&Final::Parada));
        // Lo que llegue despues de pararla **no abre otro paso** ni cambia como
        // acabo: el modelo iba pensando cuando se paro.
        assert!(!i.apuntar(paso("rm -rf /", "")));
        i.concluir("ya lo se");
        assert_eq!(i.final_(), Some(&Final::Parada), "la parada manda sobre lo que llegue luego");
        assert_eq!(i.dados(), 1, "y el paso que llego tarde no se apunta");
    }

    #[test]
    fn concluir_la_cierra_con_lo_que_dijo() {
        let mut i = Investigacion::nueva("averigua algo");
        i.apuntar(paso("cat /etc/x", "falta la clave"));
        i.concluir("  le falta la clave en /etc/x  ");
        assert_eq!(i.final_(), Some(&Final::YaLoSabe("le falta la clave en /etc/x".into())));
        assert!(!i.en_marcha());
    }

    #[test]
    fn el_dicho_cuenta_por_donde_va() {
        let mut i = Investigacion::nueva("averigua algo");
        assert_eq!(i.dicho(), format!("paso 1 de {TOPE}"));
        i.apuntar(paso("ls", ""));
        assert_eq!(i.dicho(), format!("paso 2 de {TOPE}"));
        i.concluir("ya");
        assert_eq!(i.dicho(), "1 pasos");
    }
}
