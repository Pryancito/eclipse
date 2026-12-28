//! **Las reglas de los juegos que Helios sabe jugar.**
//!
//! Lo pidio Moebius el 28-dic, en su lista: «juegos sencillos (tres en raya,
//! buscaminas)».
//!
//! Y aqui hay una decision de fondo, la misma de siempre en Helios: **el modelo
//! no escribe las reglas**. Un tres en raya necesita saber de quien es el turno,
//! cuando hay tres en linea y cuando no queda sitio; un buscaminas, cuantas
//! minas toca cada casilla y que pasa al destapar una vacia. Eso no es un
//! dibujo, y un modelo que lo escribiera lo escribiria mal una de cada tres
//! veces.
//!
//! Asi que se hace como con las medidas (`fps`, `cpu`, `mem`): **la escena
//! NOMBRA un juego y las reglas las pone Helios**. El modelo decide donde va el
//! tablero, de que tamaño, de que color y que dice alrededor -- que es lo que
//! sabe hacer -- y lo de dentro funciona siempre igual.
//!
//! Este modulo es solo las reglas: no sabe de pixeles ni de Wayland, y por eso
//! se puede probar entero sin pantalla.

/// Que juego es. **Lista cerrada**, que en el esquema es un `enum`: el modelo
/// elige uno de los que hay, y no puede inventarse «ajedrez».
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Cual {
    /// Tres en raya, 3x3, dos jugadores por turnos en el mismo teclado.
    #[default]
    TresEnRaya,
    /// Buscaminas, 9x9 con 10 minas, que es el tamaño de toda la vida.
    Buscaminas,
}

impl Cual {
    pub const ALL: [Cual; 2] = [Cual::TresEnRaya, Cual::Buscaminas];

    /// Como se escribe en la escena.
    pub fn nombre(self) -> &'static str {
        match self {
            Cual::TresEnRaya => "tres-en-raya",
            Cual::Buscaminas => "buscaminas",
        }
    }

    /// El que nombra este texto.
    pub fn de(texto: &str) -> Option<Cual> {
        let t = texto.trim().to_ascii_lowercase().replace('_', "-");
        Cual::ALL.iter().copied().find(|c| c.nombre() == t)
    }

    /// El tablero: columnas y filas.
    pub fn lados(self) -> (usize, usize) {
        match self {
            Cual::TresEnRaya => (3, 3),
            Cual::Buscaminas => (9, 9),
        }
    }

    /// Cuantas minas, en el que las tiene.
    pub fn minas(self) -> usize {
        match self {
            Cual::TresEnRaya => 0,
            Cual::Buscaminas => 10,
        }
    }
}

/// Lo que hay en una casilla, para quien la dibuja.
///
/// **Es lo que se ve, no lo que hay**: una mina tapada se dibuja tapada, y por
/// eso el pintor no necesita saber donde estan las minas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Casilla {
    /// Vacia y sin tocar.
    Vacia,
    /// Una ficha de un jugador: «X» o «O».
    Ficha(char),
    /// Buscaminas: sin destapar.
    Tapada,
    /// Destapada, con cuantas minas tiene al lado (0 a 8).
    Vecinas(u8),
    /// Una mina, que solo se ve al perder.
    Mina,
}

/// Como va la partida.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Marcha {
    #[default]
    Jugando,
    /// Gano alguien: la ficha o, en buscaminas, el jugador.
    Gano(char),
    /// Se acabo sin ganador: empate, o una mina.
    Perdida,
}

/// Una partida en curso.
///
/// **Se crea al abrir la ventana y vive en el estado**, como un campo de texto,
/// asi que se guarda y vuelve con la memoria de la ventana igual que lo demas.
#[derive(Clone, Debug, PartialEq)]
pub struct Partida {
    /// El nombre del elemento, que es por donde se la busca y el hueco con el
    /// que se enseña como va.
    pub nombre: String,
    pub cual: Cual,
    columnas: usize,
    filas: usize,
    /// Lo puesto: `' '` vacio, `'X'`/`'O'` las fichas.
    fichas: Vec<char>,
    /// Buscaminas: donde hay mina.
    minas: Vec<bool>,
    /// Buscaminas: que esta destapado.
    abierta: Vec<bool>,
    /// De quien es el turno, en el que tiene turnos.
    turno: char,
    pub marcha: Marcha,
    /// **Las minas se siembran en la PRIMERA pulsacion**, no al empezar: asi la
    /// primera casilla nunca es una mina, que es como se juega en todas
    /// partes. Perder en el primer clic no es un juego, es una moneda.
    sembrada: bool,
}

impl Partida {
    pub fn nueva(nombre: &str, cual: Cual) -> Partida {
        let (columnas, filas) = cual.lados();
        Partida {
            nombre: nombre.to_string(),
            cual,
            columnas,
            filas,
            fichas: vec![' '; columnas * filas],
            minas: vec![false; columnas * filas],
            abierta: vec![false; columnas * filas],
            turno: 'X',
            marcha: Marcha::Jugando,
            sembrada: false,
        }
    }

    pub fn columnas(&self) -> usize {
        self.columnas
    }

    pub fn filas(&self) -> usize {
        self.filas
    }

    /// Volver a empezar, con el mismo juego.
    pub fn otra(&mut self) {
        let nueva = Partida::nueva(&self.nombre, self.cual);
        *self = nueva;
    }

    /// De quien es el turno, en el que tiene turnos.
    pub fn turno(&self) -> char {
        self.turno
    }

    /// Lo que se ve en una casilla.
    pub fn casilla(&self, c: usize, f: usize) -> Casilla {
        let Some(i) = self.indice(c, f) else {
            return Casilla::Vacia;
        };
        match self.cual {
            Cual::TresEnRaya => match self.fichas[i] {
                ' ' => Casilla::Vacia,
                ch => Casilla::Ficha(ch),
            },
            Cual::Buscaminas => {
                if !self.abierta[i] {
                    // Al perder se enseñan las minas: una partida perdida sin
                    // ver donde estaban no enseña nada.
                    if self.marcha == Marcha::Perdida && self.minas[i] {
                        return Casilla::Mina;
                    }
                    return Casilla::Tapada;
                }
                if self.minas[i] {
                    Casilla::Mina
                } else {
                    Casilla::Vecinas(self.vecinas(c, f))
                }
            }
        }
    }

    /// **Jugar en una casilla.** Devuelve si algo cambio.
    ///
    /// Es la unica forma de cambiar una partida, y por eso las reglas estan
    /// todas aqui: nadie puede poner una ficha encima de otra ni jugar despues
    /// de que se haya acabado.
    pub fn juega(&mut self, c: usize, f: usize) -> bool {
        if self.marcha != Marcha::Jugando {
            return false;
        }
        let Some(i) = self.indice(c, f) else {
            return false;
        };
        match self.cual {
            Cual::TresEnRaya => {
                if self.fichas[i] != ' ' {
                    return false;
                }
                self.fichas[i] = self.turno;
                self.marcha = self.mira_las_lineas();
                if self.marcha == Marcha::Jugando {
                    self.turno = if self.turno == 'X' { 'O' } else { 'X' };
                }
                true
            }
            Cual::Buscaminas => {
                if self.abierta[i] {
                    return false;
                }
                if !self.sembrada {
                    self.siembra(i);
                }
                if self.minas[i] {
                    self.abierta[i] = true;
                    self.marcha = Marcha::Perdida;
                    return true;
                }
                self.destapa(c, f);
                if self.todo_lo_que_no_es_mina_esta_abierto() {
                    self.marcha = Marcha::Gano('X');
                }
                true
            }
        }
    }

    /// Como va, en una linea, que es lo que se enseña en un hueco de texto.
    ///
    /// **En el idioma no**: esto son las fichas y los numeros del juego, que se
    /// escriben igual en todas partes. Lo que lleva palabras lo escribe el
    /// modelo alrededor del tablero.
    pub fn dicho(&self) -> String {
        match (self.cual, self.marcha) {
            (Cual::TresEnRaya, Marcha::Gano(ch)) => format!("{ch} +"),
            (Cual::TresEnRaya, Marcha::Perdida) => "=".into(),
            (Cual::TresEnRaya, Marcha::Jugando) => self.turno.to_string(),
            (Cual::Buscaminas, Marcha::Gano(_)) => "+".into(),
            (Cual::Buscaminas, Marcha::Perdida) => "*".into(),
            (Cual::Buscaminas, Marcha::Jugando) => self.lo_que_falta().to_string(),
        }
    }

    /// **Las casillas que faltan por destapar** para ganar.
    ///
    /// No es «las minas que quedan», que es lo que cuenta un buscaminas de
    /// toda la vida: ese contador baja al poner una BANDERA, y aqui no hay
    /// banderas, asi que marcaria diez durante casi toda la partida y no diria
    /// nada. Esto dice cuanto falta, que es lo que un marcador tiene que
    /// decir, y no enseña donde esta nada.
    pub fn lo_que_falta(&self) -> usize {
        let abiertas = self.abierta.iter().filter(|a| **a).count();
        (self.columnas * self.filas)
            .saturating_sub(self.cual.minas())
            .saturating_sub(abiertas)
    }

    fn indice(&self, c: usize, f: usize) -> Option<usize> {
        (c < self.columnas && f < self.filas).then_some(f * self.columnas + c)
    }

    /// Las minas de al lado de una casilla, las ocho.
    pub fn vecinas(&self, c: usize, f: usize) -> u8 {
        let mut n = 0;
        for (dc, df) in VECINAS {
            let (Some(c2), Some(f2)) = (suma(c, dc), suma(f, df)) else {
                continue;
            };
            if let Some(i) = self.indice(c2, f2) {
                if self.minas[i] {
                    n += 1;
                }
            }
        }
        n
    }

    /// Las tres en linea: filas, columnas y las dos diagonales.
    fn mira_las_lineas(&self) -> Marcha {
        let en = |i: usize| self.fichas[i];
        let tres = |a: usize, b: usize, c: usize| {
            (en(a) != ' ' && en(a) == en(b) && en(b) == en(c)).then(|| en(a))
        };
        for k in 0..3 {
            if let Some(ch) = tres(k * 3, k * 3 + 1, k * 3 + 2) {
                return Marcha::Gano(ch);
            }
            if let Some(ch) = tres(k, k + 3, k + 6) {
                return Marcha::Gano(ch);
            }
        }
        if let Some(ch) = tres(0, 4, 8) {
            return Marcha::Gano(ch);
        }
        if let Some(ch) = tres(2, 4, 6) {
            return Marcha::Gano(ch);
        }
        if self.fichas.iter().all(|c| *c != ' ') {
            return Marcha::Perdida;
        }
        Marcha::Jugando
    }

    /// Sembrar las minas **dejando libre la casilla que se acaba de pulsar y
    /// las de su alrededor**: asi la primera siempre abre un hueco, que es
    /// donde empieza el juego de verdad.
    fn siembra(&mut self, primera: usize) {
        self.sembrada = true;
        let total = self.columnas * self.filas;
        let c0 = primera % self.columnas;
        let f0 = primera / self.columnas;
        let prohibidas: Vec<usize> = std::iter::once((0i32, 0i32))
            .chain(VECINAS)
            .filter_map(|(dc, df)| {
                let (c, f) = (suma(c0, dc)?, suma(f0, df)?);
                self.indice(c, f)
            })
            .collect();
        let libres = total.saturating_sub(prohibidas.len());
        let cuantas = self.cual.minas().min(libres);
        let mut puesto = 0;
        let mut semilla = azar();
        while puesto < cuantas {
            semilla = siguiente(semilla);
            let i = (semilla % total as u64) as usize;
            if self.minas[i] || prohibidas.contains(&i) {
                continue;
            }
            self.minas[i] = true;
            puesto += 1;
        }
    }

    /// Destapar una casilla y, **si no toca ninguna mina, las de al lado**, en
    /// cascada. Sin esto, un buscaminas es ir pulsando de uno en uno ochenta
    /// veces.
    fn destapa(&mut self, c: usize, f: usize) {
        let mut pila = vec![(c, f)];
        while let Some((c, f)) = pila.pop() {
            let Some(i) = self.indice(c, f) else { continue };
            if self.abierta[i] || self.minas[i] {
                continue;
            }
            self.abierta[i] = true;
            if self.vecinas(c, f) != 0 {
                continue;
            }
            for (dc, df) in VECINAS {
                if let (Some(c2), Some(f2)) = (suma(c, dc), suma(f, df)) {
                    if self.indice(c2, f2).is_some() {
                        pila.push((c2, f2));
                    }
                }
            }
        }
    }

    fn todo_lo_que_no_es_mina_esta_abierto(&self) -> bool {
        self.minas.iter().zip(&self.abierta).all(|(m, a)| *m || *a)
    }
}

/// **Donde cae la rejilla dentro de una caja de `ancho` x `alto`**: la esquina
/// de arriba a la izquierda, relativa a la caja, y el lado de una casilla.
///
/// **Esta aqui y no en el pintor porque la usan los dos**: el que dibuja el
/// tablero y el que decide en que casilla se pulso. Con una copia en cada sitio,
/// un cambio en una deja el juego pintado en un sitio y jugado en otro, que es
/// el peor fallo que puede tener un tablero y el mas dificil de ver en una
/// foto.
///
/// La casilla es CUADRADA: en una caja que no lo sea, el tablero se centra
/// dentro en vez de estirarse. Un buscaminas con casillas altas y estrechas no
/// se lee.
pub fn rejilla(columnas: usize, filas: usize, ancho: f32, alto: f32) -> (f32, f32, f32) {
    let (co, fi) = (columnas.max(1) as f32, filas.max(1) as f32);
    let paso = (ancho / co).min(alto / fi).max(0.0);
    ((ancho - paso * co) / 2.0, (alto - paso * fi) / 2.0, paso)
}

impl Partida {
    /// **La casilla en la que cae un punto de dentro de la caja**, en pixeles
    /// desde su esquina de arriba a la izquierda, o `None` si cae en el margen
    /// que deja la rejilla al centrarse.
    pub fn casilla_en(&self, ancho: f32, alto: f32, x: f32, y: f32) -> Option<(usize, usize)> {
        let (ox, oy, paso) = rejilla(self.columnas, self.filas, ancho, alto);
        if paso <= 0.0 {
            return None;
        }
        let c = ((x - ox) / paso).floor();
        let f = ((y - oy) / paso).floor();
        if c < 0.0 || f < 0.0 || c >= self.columnas as f32 || f >= self.filas as f32 {
            return None;
        }
        Some((c as usize, f as usize))
    }
}

/// Las ocho de alrededor.
const VECINAS: [(i32, i32); 8] = [
    (-1, -1),
    (0, -1),
    (1, -1),
    (-1, 0),
    (1, 0),
    (-1, 1),
    (0, 1),
    (1, 1),
];

fn suma(v: usize, d: i32) -> Option<usize> {
    let r = v as i64 + d as i64;
    (r >= 0).then_some(r as usize)
}

/// Una semilla del reloj. **No hace falta un azar bueno** para repartir diez
/// minas en un tablero, y traerse un generador entero para esto seria una
/// dependencia por nada.
fn azar() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x2545F4914F6CDD1D)
        | 1
}

/// Un paso de un generador xorshift, que es tres lineas y reparte bien.
fn siguiente(mut x: u64) -> u64 {
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    x
}

#[cfg(test)]
#[path = "juego_tests.rs"]
mod tests;
