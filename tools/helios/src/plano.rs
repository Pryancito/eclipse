//! El PLANO de una escena: en que zonas se parte y que va en cada una.
//!
//! **Lo pidio Moebius el 27-dic**: «estoy intentando hacer una cosa muy
//! compleja para la IA. Como podriamos conseguir un diseño muy complejo
//! gastando tiempo de computo», y antes «un tope o que diseñe el programa por
//! fases». Eligio las dos, zonas primero.
//!
//! El techo de una escena no es el tiempo: es que **entera tiene que salir de
//! una sola generacion**, y en la ventana del modelo caben unas noventa
//! formas. Esperar mas no da mas formas. Lo que las da es partir el trabajo:
//!
//! 1. Una pasada corta en la que el modelo escribe **solo el plano**: el
//!    lienzo, los colores y ocho o diez rectangulos con nombre y encargo. Son
//!    unos cientos de fichas.
//! 2. **Una generacion por zona**, cada una con su rectangulo y su encargo y
//!    sin ver las demas: cada una tiene la ventana entera para ella sola.
//! 3. Helios las traslada a su sitio y las junta.
//!
//! Son N+1 generaciones cortas en vez de una imposible. Cuesta tiempo, que es
//! justo lo que el ofrecio gastar, y a cambio el numero de formas deja de
//! estar atado a una sola ventana.
//!
//! Una zona se compone **en coordenadas propias, desde (0, 0)**: un modelo que
//! dibuja un teclado no tiene que acordarse de que su esquina esta en (520,
//! 360), y en lo que ahorra de cuenta mental gana en lo que de verdad importa.

use serde::{Deserialize, Serialize};

use crate::escena::{Elemento, Escena, Tipo, MAX_LADO, MIN_LADO};

/// Cuantas zonas puede tener un plano.
///
/// Doce ya son doce generaciones, o sea minuto y pico en su tarjeta. Mas que
/// eso no es un diseño mas rico: es un diseño que nadie espera a ver.
pub const MAX_ZONAS: usize = 12;

/// Desde cuantas zonas un diseño es de los que se componen por partes.
/// «Pantalla y teclas» son dos, y juntas se ven la una a la otra.
pub const MUCHAS: usize = 4;

/// El lado mas pequeño que tiene sentido pedirle a una zona.
pub const MIN_ZONA: f32 = 24.0;

/// Una parte del diseño, con su sitio y su encargo.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Zona {
    /// Como se llama, para decirlo en el avance y en el log.
    pub nombre: String,
    /// Su esquina y su tamaño, en pixeles del lienzo.
    pub x: f32,
    pub y: f32,
    pub ancho: f32,
    pub alto: f32,
    /// Que va dentro, en las palabras del modelo. Es lo que se le vuelve a
    /// dar cuando le toque componer esta zona.
    pub que: String,
    /// Cuantas formas calcula que lleva. Es lo que decide si hace falta
    /// repartir: ver [`Plano::formas`].
    #[serde(default)]
    pub formas: u32,
}

/// El reparto de una escena en zonas.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Plano {
    pub titulo: String,
    #[serde(default)]
    pub fondo: String,
    #[serde(default)]
    pub frente: String,
    pub zonas: Vec<Zona>,
    /// El lienzo entero. Va DETRAS de las zonas, como en la escena: es el
    /// resumen de lo que hay, y pedirlo antes es pedir un numero adivinado.
    #[serde(default)]
    pub ancho: u32,
    #[serde(default)]
    pub alto: u32,
}

impl Plano {
    /// Leer un plano y dejarlo utilizable, diciendo que hizo falta cambiar.
    pub fn leer_tolerante(json: &str) -> Result<(Plano, Vec<String>), String> {
        let mut p: Plano = serde_json::from_str(json).map_err(|e| e.to_string())?;
        let dicho = p.sanear();
        if p.zonas.is_empty() {
            return Err("the plan has no zones".into());
        }
        Ok((p, dicho))
    }

    /// Dejar el plano utilizable: lo que no cabe se recorta, lo que no mide
    /// nada se va.
    pub fn sanear(&mut self) -> Vec<String> {
        let mut dicho = Vec::new();
        if self.titulo.trim().is_empty() {
            self.titulo = "Helios".into();
        }
        if self.zonas.len() > MAX_ZONAS {
            dicho.push(format!(
                "the plan had {} zones and keeps the first {MAX_ZONAS}",
                self.zonas.len()
            ));
            self.zonas.truncate(MAX_ZONAS);
        }
        let antes = self.zonas.len();
        self.zonas
            .retain(|z| z.ancho >= MIN_ZONA && z.alto >= MIN_ZONA);
        if self.zonas.len() < antes {
            dicho.push(format!(
                "{} zones were too small to draw anything in",
                antes - self.zonas.len()
            ));
        }
        for (i, z) in self.zonas.iter_mut().enumerate() {
            if z.nombre.trim().is_empty() {
                z.nombre = format!("zona {}", i + 1);
            }
            z.x = z.x.max(0.0);
            z.y = z.y.max(0.0);
            z.ancho = z.ancho.min(MAX_LADO as f32);
            z.alto = z.alto.min(MAX_LADO as f32);
        }
        // El lienzo, si no lo dijo o se quedo corto, es el que cubre todas las
        // zonas: el plano manda sobre su propio tamaño, pero una zona fuera
        // del lienzo seria una parte del diseño que no se ve.
        let (w, h) = self.cubre();
        if self.ancho < w || !(MIN_LADO..=MAX_LADO).contains(&self.ancho) {
            self.ancho = w;
        }
        if self.alto < h || !(MIN_LADO..=MAX_LADO).contains(&self.alto) {
            self.alto = h;
        }
        dicho
    }

    /// Las formas que calcula que lleva el diseño entero.
    ///
    /// **Repartir es para lo que no cabe de una vez, no para lo que tiene
    /// partes.** Las zonas se dibujan sin verse, y eso se paga: el 28-dic la
    /// calculadora de siempre salia con el teclado sin alinear con su pantalla
    /// y del mismo gris, porque el plano la partia en «pantalla» y «teclado»
    /// siendo veinte formas de las noventa que caben juntas.
    pub fn formas(&self) -> usize {
        self.zonas.iter().map(|z| z.formas.max(1) as usize).sum()
    }

    /// Si hay que componerlo por zonas ya de entrada, cuando de una vez caben
    /// `caben` formas.
    ///
    /// **La cuenta del modelo se queda corta tres o cuatro veces**: medido con
    /// gemma4 el 28-dic, un editor de fotos entero dice 27 y una calculadora 2.
    /// Por eso basta con la cuarta parte de lo que cabe, y por eso ademas tiene
    /// que haber varias zonas de verdad. Lo que se escape por abajo lo recoge
    /// quien compone: si la escena llega al tope, entonces se reparte.
    pub fn se_reparte(&self, caben: usize) -> bool {
        self.zonas.len() >= MUCHAS && self.formas() * 4 > caben
    }

    /// El lienzo mas pequeño en el que caben todas las zonas.
    pub fn cubre(&self) -> (u32, u32) {
        let mut w = MIN_LADO as f32;
        let mut h = MIN_LADO as f32;
        for z in &self.zonas {
            w = w.max(z.x + z.ancho);
            h = h.max(z.y + z.alto);
        }
        (
            (w.ceil() as u32).clamp(MIN_LADO, MAX_LADO),
            (h.ceil() as u32).clamp(MIN_LADO, MAX_LADO),
        )
    }
}

/// Los nombres a los que se puede apuntar en estos elementos, sin repetir.
pub fn nombres(elementos: &[Elemento]) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for el in elementos {
        let n = el.nombre.trim();
        let nombra = el.es_campo() || matches!(el.clase(), Some(Tipo::Lista) | Some(Tipo::Juego));
        if nombra && !n.is_empty() && !v.iter().any(|x| x == n) {
            v.push(n.to_string());
        }
    }
    v
}

/// Las escenas de cada zona, juntas en una.
///
/// Cada zona se compuso **en coordenadas propias**, asi que lo suyo se mueve a
/// su esquina. Lo que sobresalga NO se recorta: un trazo que asoma un pixel es
/// un dibujo, y recortar por un borde que el modelo no vio dejaria la escena a
/// medias sin decirlo. `ajusta_el_lienzo` ya ensancha el lienzo por lo que
/// haya.
///
/// **Lo que se junta es lo que escribio el modelo, sin sanear**, y se sanea
/// despues entero. Saneando cada zona por su cuenta, unas teclas cuya pantalla
/// esta en la zona de al lado apuntaban a nada y se quedaban sin su accion: el
/// caso mas corriente de todos, una calculadora partida en pantalla y teclado,
/// salia dibujada y muerta.
///
/// `partes` va en el orden del plano, y una zona que no se pudo componer entra
/// vacia: **media escena es mejor que ninguna**, y la que falta se ve.
pub fn junta(plano: &Plano, partes: &[Option<Escena>]) -> (Escena, Vec<String>) {
    let mut dicho = Vec::new();
    let mut elementos: Vec<Elemento> = Vec::new();
    for (z, parte) in plano.zonas.iter().zip(partes.iter()) {
        let Some(es) = parte else {
            dicho.push(format!("«{}» could not be composed", z.nombre));
            continue;
        };
        // Con cajas, la zona se coloca en el sitio que le toca. Su numero de
        // hoja no vale ya para nada: la escena junta va con coordenadas.
        let mut suyos = if crate::cajas::hay(&es.elementos) {
            let medida = crate::cajas::Medida::Esta(z.ancho as u32, z.alto as u32);
            crate::cajas::coloca(es, medida).elementos
        } else {
            es.elementos.clone()
        };
        for el in &mut suyos {
            el.hoja = None;
        }
        let cogidos = nombres(&elementos);
        for n in nombres(&suyos) {
            if !cogidos.contains(&n) {
                continue;
            }
            // Dos zonas han llamado igual a dos cosas distintas: la de esta
            // cambia de nombre, con las teclas y los rotulos que la usan.
            let mut todos = cogidos.clone();
            todos.extend(nombres(&suyos));
            let otro = crate::escena::nombre_libre(&n, &todos);
            dicho.push(format!("«{n}» of «{}» is now «{otro}»", z.nombre));
            for el in &mut suyos {
                for s in [&mut el.nombre, &mut el.destino] {
                    if s.trim() == n {
                        s.clone_from(&otro);
                    }
                }
                el.texto = el
                    .texto
                    .replace(&format!("{{{n}}}"), &format!("{{{otro}}}"));
            }
        }
        for mut el in suyos {
            el.mueve(z.x, z.y);
            elementos.push(el);
        }
    }
    let es = Escena {
        titulo: plano.titulo.clone(),
        ancho: plano.ancho,
        alto: plano.alto,
        fondo: plano.fondo.clone(),
        frente: plano.frente.clone(),
        elementos,
    };
    (es, dicho)
}

/// El esquema del plano, que es su gramatica.
///
/// Mismas reglas que el de la escena: **el orden de `properties` es el orden
/// en que el modelo tiene que escribir**, y lo que resume a lo demas va
/// detras. Por eso `ancho` y `alto` van los ultimos: son lo que ocupan las
/// zonas, y pedirlos antes es pedir un numero adivinado.
pub fn esquema(tope: usize) -> serde_json::Value {
    use serde_json::json;
    let col = || json!({ "type": "string", "pattern": "^#[0-9a-fA-F]{6}$" });
    let lado = || json!({ "type": "integer", "minimum": MIN_LADO, "maximum": MAX_LADO });
    json!({
        "type": "object",
        "required": ["titulo", "fondo", "frente", "zonas", "ancho", "alto"],
        "additionalProperties": false,
        "properties": {
            "titulo": { "type": "string" },
            "fondo": col(),
            "frente": col(),
            "zonas": {
                "type": "array",
                "minItems": 1,
                "maxItems": tope.clamp(1, MAX_ZONAS),
                "items": {
                    "type": "object",
                    "required": ["nombre", "x", "y", "ancho", "alto", "que", "formas"],
                    "additionalProperties": false,
                    "properties": {
                        "nombre": { "type": "string" },
                        "x": { "type": "number", "minimum": 0 },
                        "y": { "type": "number", "minimum": 0 },
                        "ancho": { "type": "number", "minimum": MIN_ZONA },
                        "alto": { "type": "number", "minimum": MIN_ZONA },
                        "que": { "type": "string" },
                        // Detras de «que», que es de donde sale la cuenta.
                        "formas": { "type": "integer", "minimum": 1, "maximum": 256 }
                    }
                }
            },
            "ancho": lado(),
            "alto": lado()
        }
    })
}

/// El esquema del plano **o un «no se»**.
///
/// Aqui es donde mas barato sale: el plano es la primera pasada y son unos
/// cientos de fichas, asi que un modelo que no sabe que es lo que le piden lo
/// dice ANTES de que se gasten ocho generaciones en dibujarlo.
pub fn esquema_o_no_se(tope: usize) -> serde_json::Value {
    serde_json::json!({
        "anyOf": [
            esquema(tope),
            crate::escena::no_se_schema()
        ]
    })
}

#[cfg(test)]
#[path = "plano_tests.rs"]
mod tests;
