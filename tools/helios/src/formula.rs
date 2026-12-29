//! Dibujar con formulas: el modelo escribe `sin(x + t)` y Helios pone los puntos.
//!
//! Lo pidio Moebius el 29-dic: «alguna libreria matematica [...] que pueda
//! dibujar mediante matematica», «en el backend», «de forma semitransparente al
//! sistema». Un modelo que quiere una onda no sabe escribir doscientos puntos,
//! y si los escribe los escribe mal; la formula la sabe de memoria. Asi que la
//! formula es un dato mas de la escena, como el nombre de una medida, y la
//! cuenta es de Helios. Lo de «semi» es que no se esconde: se puede escribir en
//! una `entrada`, mover con un `deslizador` y leer cuando no se entiende.
//!
//! Evalua [`exmex`]. Delante va [`Lector`], que pasa lo que escribe una persona
//! a lo que exmex espera, con cada operacion entre parentesis: suelto, exmex
//! ata el menos antes que la potencia y `-x^2` le sale positivo, y `2x` es para
//! el un error.
//!
//! **Ni una formula hace otra cosa que un numero**: no hay bucles, ni memoria,
//! ni nada fuera de la lista de funciones de aqui.

use crate::escena::{hueco, Elemento, Escena, Serie, Tipo};
use crate::estado::Estado;
use crate::medidas::Medidas;
use exmex::{ops_factory, BinOp, Express, FlatEx, MakeOperators, Operator};
use lunarbar::i18n::Lang;
use std::cell::RefCell;
use std::collections::HashMap;
use std::f64::consts::{E, PI, TAU};
use std::rc::Rc;

/// Lo mas larga que puede ser, y lo mas hondo que se anidan sus parentesis.
pub const MAX_FORMULA: usize = 240;
const HONDO: usize = 24;
/// Cuantas se pintan en la misma grafica, separadas por «;».
pub const MAX_JUNTAS: usize = 4;
/// Cuantos trozos tiene una curva por vuelta, y como mucho.
const POR_VUELTA: f32 = 180.0;
const MAX_TROZOS: usize = 1440;
/// Los puntos de una que se rellena: cortarla en triangulos cuesta mas que
/// pintar su borde.
const MAX_RELLENA: usize = 160;
pub const MAX_VUELTAS: f32 = 40.0;

ops_factory!(
    Cuentas,
    f64,
    bin("+", 0, |a, b| a + b),
    bin("-", 0, |a, b| a - b),
    bin("*", 1, |a, b| a * b),
    bin("/", 1, |a, b| a / b),
    bin("^", 2, f64::powf),
    bin("mod", 1, f64::rem_euclid),
    bin("min", 3, f64::min),
    bin("max", 3, f64::max),
    bin("atan2", 3, f64::atan2),
    Operator::make_unary("sin", f64::sin),
    Operator::make_unary("cos", f64::cos),
    Operator::make_unary("tan", f64::tan),
    Operator::make_unary("asin", f64::asin),
    Operator::make_unary("acos", f64::acos),
    Operator::make_unary("atan", f64::atan),
    Operator::make_unary("sinh", f64::sinh),
    Operator::make_unary("cosh", f64::cosh),
    Operator::make_unary("tanh", f64::tanh),
    Operator::make_unary("sqrt", f64::sqrt),
    Operator::make_unary("cbrt", f64::cbrt),
    Operator::make_unary("abs", f64::abs),
    Operator::make_unary("exp", f64::exp),
    Operator::make_unary("ln", f64::ln),
    Operator::make_unary("logd", f64::log10),
    Operator::make_unary("logb", f64::log2),
    Operator::make_unary("floor", f64::floor),
    Operator::make_unary("ceil", f64::ceil),
    Operator::make_unary("round", f64::round),
    Operator::make_unary("sign", f64::signum),
    Operator::make_unary("fract", f64::fract)
);

fn bin(nombre: &'static str, prio: i64, apply: fn(f64, f64) -> f64) -> Operator<'static, f64> {
    Operator::make_bin(
        nombre,
        BinOp {
            apply,
            prio,
            is_commutative: false,
        },
    )
}

/// Las funciones de un argumento: como se escriben y como se llaman aqui
/// dentro. En español y en ingles, que es como las escribe cada uno.
const FUNCIONES: &[(&str, &str)] = &[
    ("sin", "sin"),
    ("sen", "sin"),
    ("cos", "cos"),
    ("tan", "tan"),
    ("tg", "tan"),
    ("asin", "asin"),
    ("arcsin", "asin"),
    ("arcsen", "asin"),
    ("acos", "acos"),
    ("arccos", "acos"),
    ("atan", "atan"),
    ("arctan", "atan"),
    ("arctg", "atan"),
    ("sinh", "sinh"),
    ("cosh", "cosh"),
    ("tanh", "tanh"),
    ("sqrt", "sqrt"),
    ("raiz", "sqrt"),
    ("√", "sqrt"),
    ("cbrt", "cbrt"),
    ("abs", "abs"),
    ("exp", "exp"),
    ("ln", "ln"),
    ("log", "logd"),
    ("log10", "logd"),
    ("log2", "logb"),
    ("floor", "floor"),
    ("ceil", "ceil"),
    ("round", "round"),
    ("sign", "sign"),
    ("signo", "sign"),
    ("fract", "fract"),
];

/// Las de varios.
const DE_VARIOS: &[&str] = &["min", "max", "atan2", "mod", "pow", "clamp"];

fn es_funcion(n: &str) -> bool {
    DE_VARIOS.contains(&n) || FUNCIONES.iter().any(|(f, _)| *f == n)
}

fn constante(n: &str) -> Option<f64> {
    Some(match n {
        "pi" | "π" => PI,
        "tau" | "τ" => TAU,
        "e" => E,
        "phi" | "φ" => (1.0 + 5f64.sqrt()) / 2.0,
        _ => return None,
    })
}

/// Las funciones que hay, para contarselas al modelo.
pub fn nombres_de_funciones() -> String {
    let una = FUNCIONES
        .iter()
        .map(|(n, _)| *n)
        .filter(|n| n.is_ascii() && !n.starts_with("arc"));
    una.chain(DE_VARIOS.iter().copied())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Por que una formula no se entiende. Se dice en dos sitios: en la ventana,
/// en el idioma de quien la escribe, y al modelo, en ingles.
#[derive(Clone, Debug, PartialEq)]
pub enum Queja {
    /// Todavia no hay nada escrito.
    Nada,
    NoVa(char),
    SinCerrar(char),
    Sobra,
    Honda,
    Fuera(char),
    AMedias,
    Parentesis(String),
    Argumentos(String, usize),
    NoSe(String),
    Larga,
    Igual,
    NoAcaba,
    SinPuntos,
    Exmex(String),
}

impl Queja {
    pub fn dice(&self, l: Lang) -> String {
        let (es, en) = match self {
            Queja::Nada => Default::default(),
            Queja::NoVa(c) => (
                format!("«{c}» no va en una fórmula"),
                format!("«{c}» is not something a formula has"),
            ),
            Queja::SinCerrar(c) => (
                format!("falta cerrar «{c}»"),
                format!("a «{c}» is never closed"),
            ),
            Queja::Sobra => ("sobra un «)»".into(), "there is a «)» too many".into()),
            Queja::Honda => (
                "tiene demasiados paréntesis".into(),
                "it is nested too deep".into(),
            ),
            Queja::Fuera(c) => (
                format!("«{c}» está fuera de sitio"),
                format!("«{c}» is in the wrong place"),
            ),
            Queja::AMedias => ("está a medias".into(), "it ends halfway".into()),
            Queja::Parentesis(f) => (
                format!("«{f}» lleva paréntesis"),
                format!("«{f}» needs its parentheses"),
            ),
            Queja::Argumentos(f, n) => (
                format!("«{f}» no se usa con {n} números"),
                format!("«{f}» does not take {n} arguments"),
            ),
            Queja::NoSe(n) => (
                format!("no sé qué es «{n}»"),
                format!("«{n}» is neither a function nor a field"),
            ),
            Queja::Larga => (
                format!("pasa de {MAX_FORMULA} letras"),
                format!("it is longer than {MAX_FORMULA} characters"),
            ),
            Queja::Igual => (
                "solo se entiende un igual así: y = ...".into(),
                "only «y = ...» is a formula with an «=»".into(),
            ),
            Queja::NoAcaba => (
                "no se entiende el final".into(),
                "it does not end where it should".into(),
            ),
            Queja::SinPuntos => (
                "no tiene ningún punto".into(),
                "it has no point anywhere".into(),
            ),
            Queja::Exmex(e) => (e.clone(), e.clone()),
        };
        match l {
            Lang::Es => es,
            Lang::En => en,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Ficha {
    Num(f64),
    Nombre(String),
    /// Uno entre llaves: es un campo y no una funcion.
    Campo(String),
    Signo(char),
}

/// Trocea lo escrito. Una coma entre dos cifras es decimal, menos dentro de una
/// funcion de varios argumentos, que es donde separa.
fn fichas(s: &str) -> Result<Vec<Ficha>, Queja> {
    let c: Vec<char> = s.chars().collect();
    let mut v = Vec::new();
    // Por cada parentesis abierto, si es el de una funcion de varios.
    let mut abiertos: Vec<bool> = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let k = c[i];
        let cifra = |j: usize| c.get(j).is_some_and(char::is_ascii_digit);
        if k.is_whitespace() {
            i += 1;
        } else if k.is_ascii_digit() || (k == '.' && cifra(i + 1)) {
            let mut n = String::new();
            let mut punto = false;
            while i < c.len() {
                let coma = c[i] == ',' && cifra(i + 1) && !abiertos.last().unwrap_or(&false);
                if c[i].is_ascii_digit() {
                    n.push(c[i]);
                } else if (c[i] == '.' || coma) && !punto {
                    punto = true;
                    n.push('.');
                } else {
                    break;
                }
                i += 1;
            }
            // 1e-3, y no «2e», que es dos por e.
            let signo = matches!(c.get(i + 1), Some('-' | '+')) as usize;
            if matches!(c.get(i), Some('e' | 'E')) && cifra(i + 1 + signo) {
                n.push('e');
                i += 1;
                while i < c.len() && (cifra(i) || (n.ends_with('e') && !cifra(i))) {
                    n.push(c[i]);
                    i += 1;
                }
            }
            v.push(Ficha::Num(n.parse().map_err(|_| Queja::NoSe(n.clone()))?));
        } else if k == '√' {
            v.push(Ficha::Nombre("√".into()));
            i += 1;
        } else if k.is_alphabetic() || k == '_' {
            let de = i;
            while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_') && !"²³".contains(c[i]) {
                i += 1;
            }
            v.push(Ficha::Nombre(c[de..i].iter().collect()));
        } else if k == '{' {
            let fin = c[i..].iter().position(|x| *x == '}');
            let fin = i + fin.ok_or(Queja::SinCerrar('{'))?;
            let n: String = c[i + 1..fin].iter().collect();
            v.push(Ficha::Campo(n.trim().to_string()));
            i = fin + 1;
        } else {
            let varios = matches!(v.last(), Some(Ficha::Nombre(n))
                if DE_VARIOS.contains(&n.to_lowercase().as_str()));
            i += 1;
            v.push(Ficha::Signo(match k {
                '(' | '[' => {
                    abiertos.push(varios);
                    '('
                }
                ')' | ']' => {
                    abiertos.pop();
                    ')'
                }
                '*' if c.get(i) == Some(&'*') => {
                    i += 1;
                    '^'
                }
                '*' | '·' | '×' => '*',
                '/' | '÷' => '/',
                '-' | '−' | '–' => '-',
                '+' | '^' | ',' | '|' | '%' | '=' => k,
                '²' | '³' => {
                    v.push(Ficha::Signo('^'));
                    v.push(Ficha::Num(if k == '²' { 2.0 } else { 3.0 }));
                    continue;
                }
                _ => return Err(Queja::NoVa(k)),
            }));
        }
    }
    Ok(v)
}

/// Lee una formula y la vuelve a escribir para exmex.
struct Lector<'a> {
    v: Vec<Ficha>,
    i: usize,
    hondo: usize,
    /// Cuantas barras de valor absoluto hay abiertas.
    barras: usize,
    /// Las letras que se mueven solas, como «x» y «t».
    libres: &'a [&'a str],
    /// Si hay un campo o una medida con este nombre.
    hay: &'a dyn Fn(&str) -> bool,
    /// Lo que guarda un campo que no es un numero: otra formula.
    texto: &'a dyn Fn(&str) -> Option<String>,
}

impl Lector<'_> {
    fn mira(&self) -> Option<&Ficha> {
        self.v.get(self.i)
    }

    fn sigue(&mut self, s: char) -> bool {
        let si = self.mira() == Some(&Ficha::Signo(s));
        self.i += si as usize;
        si
    }

    fn cierra(&mut self) -> Result<(), Queja> {
        match self.sigue(')') {
            true => Ok(()),
            false => Err(Queja::SinCerrar('(')),
        }
    }

    fn suma(&mut self) -> Result<String, Queja> {
        self.hondo += 1;
        if self.hondo > HONDO {
            return Err(Queja::Honda);
        }
        let mut a = self.producto()?;
        while let Some(Ficha::Signo(s @ ('+' | '-'))) = self.mira() {
            let s = *s;
            self.i += 1;
            a = format!("({a}{s}{})", self.producto()?);
        }
        self.hondo -= 1;
        Ok(a)
    }

    fn producto(&mut self) -> Result<String, Queja> {
        let mut a = self.con_signo()?;
        loop {
            let s = match self.mira() {
                Some(Ficha::Signo(s @ ('*' | '/' | '%'))) => {
                    let s = *s;
                    self.i += 1;
                    s
                }
                // «2x», «3(x+1)», «x sin(x)»: por, aunque no se escriba.
                Some(Ficha::Num(_) | Ficha::Nombre(_) | Ficha::Campo(_) | Ficha::Signo('(')) => '*',
                Some(Ficha::Signo('|')) if self.barras == 0 => '*',
                _ => return Ok(a),
            };
            let b = self.con_signo()?;
            a = match s {
                '%' => format!("({a} mod {b})"),
                _ => format!("({a}{s}{b})"),
            };
        }
    }

    /// El menos va por fuera de la potencia: `-x^2` es menos equis al cuadrado.
    fn con_signo(&mut self) -> Result<String, Queja> {
        if self.sigue('-') {
            self.hondo += 1;
            if self.hondo > HONDO {
                return Err(Queja::Honda);
            }
            let b = self.con_signo()?;
            self.hondo -= 1;
            return Ok(format!("(0-{b})"));
        }
        if self.sigue('+') {
            return self.con_signo();
        }
        let base = self.pieza()?;
        self.elevado(base)
    }

    /// Y de derecha a izquierda: `2^3^2` es dos a la nueve.
    fn elevado(&mut self, base: String) -> Result<String, Queja> {
        if !self.sigue('^') {
            return Ok(base);
        }
        self.hondo += 1;
        if self.hondo > HONDO {
            return Err(Queja::Honda);
        }
        let exp = self.con_signo()?;
        self.hondo -= 1;
        Ok(format!("({base}^{exp})"))
    }

    fn pieza(&mut self) -> Result<String, Queja> {
        let f = self.mira().cloned();
        self.i += 1;
        match f {
            Some(Ficha::Num(n)) => Ok(format!("{n}")),
            Some(Ficha::Campo(n)) => self.nombre(&n),
            Some(Ficha::Signo('(')) => {
                let a = self.suma()?;
                self.cierra()?;
                Ok(a)
            }
            Some(Ficha::Signo('|')) => {
                self.barras += 1;
                let a = self.suma()?;
                self.barras -= 1;
                match self.sigue('|') {
                    true => Ok(format!("abs({a})")),
                    false => Err(Queja::SinCerrar('|')),
                }
            }
            Some(Ficha::Nombre(n)) => {
                let corto = n.to_lowercase();
                if DE_VARIOS.contains(&corto.as_str()) {
                    return self.de_varios(&corto);
                }
                if let Some((_, f)) = FUNCIONES.iter().find(|(f, _)| *f == corto) {
                    return self.funcion(f);
                }
                self.nombre(&n)
            }
            Some(Ficha::Signo(s)) => Err(Queja::Fuera(s)),
            None => Err(Queja::AMedias),
        }
    }

    fn funcion(&mut self, f: &str) -> Result<String, Queja> {
        // «sin^2(x)» es el cuadrado del seno.
        let mut al = None;
        if self.sigue('^') {
            al = Some(self.pieza()?);
        }
        let a = if self.sigue('(') {
            let a = self.suma()?;
            self.cierra()?;
            a
        } else {
            // «sin x», «√2»: lo de al lado, con su potencia.
            let p = self.pieza()?;
            self.elevado(p)?
        };
        Ok(match al {
            Some(n) => format!("({f}({a})^{n})"),
            None => format!("{f}({a})"),
        })
    }

    fn de_varios(&mut self, f: &str) -> Result<String, Queja> {
        if !self.sigue('(') {
            return Err(Queja::Parentesis(f.into()));
        }
        let mut v = vec![self.suma()?];
        while self.sigue(',') {
            v.push(self.suma()?);
        }
        self.cierra()?;
        let dos = |op: &str| format!("({} {op} {})", v[0], v[1]);
        match (f, v.len()) {
            ("min" | "max", 2..) => {
                let mut a = v[0].clone();
                for b in &v[1..] {
                    a = format!("({a} {f} {b})");
                }
                Ok(a)
            }
            ("atan2" | "mod", 2) => Ok(dos(f)),
            ("pow", 2) => Ok(dos("^")),
            ("clamp", 3) => Ok(format!("(({} max {}) min {})", v[0], v[1], v[2])),
            (_, n) => Err(Queja::Argumentos(f.into(), n)),
        }
    }

    /// Una letra: la que se mueve, un campo, una medida o una constante. Un
    /// campo gana a una constante, que quien le llama «e» a algo es a eso.
    fn nombre(&mut self, n: &str) -> Result<String, Queja> {
        let corto = n.to_lowercase();
        if let Some(l) = self.libres.iter().find(|l| **l == n || **l == corto) {
            return Ok(format!("{{{l}}}"));
        }
        if let Some(t) = (self.texto)(n) {
            return self.la_de_un_campo(&t);
        }
        if (self.hay)(n) {
            return Ok(format!("{{{n}}}"));
        }
        match constante(&corto) {
            Some(v) => Ok(format!("{v}")),
            None => Err(Queja::NoSe(n.into())),
        }
    }

    /// Un campo en el que hay escrita otra formula. Una dentro de otra y no
    /// mas: con dos campos que se nombran el uno al otro no se acabaria nunca.
    fn la_de_un_campo(&self, t: &str) -> Result<String, Queja> {
        if t.trim().is_empty() {
            return Err(Queja::Nada);
        }
        if t.chars().count() > MAX_FORMULA {
            return Err(Queja::Larga);
        }
        escribe(t, self.libres, self.hay, &|_| None)
    }
}

/// Lo que hay a la derecha del igual: `y = x^2` es una formula escrita entera.
fn sin_igual(v: Vec<Ficha>) -> Result<Vec<Ficha>, Queja> {
    let Some(i) = v.iter().position(|f| *f == Ficha::Signo('=')) else {
        return Ok(v);
    };
    let facil = matches!(v.first(), Some(Ficha::Nombre(_))) && (i == 1 || i == 4);
    match facil && !v[i + 1..].contains(&Ficha::Signo('=')) {
        true => Ok(v[i + 1..].to_vec()),
        false => Err(Queja::Igual),
    }
}

fn escribe(
    s: &str,
    libres: &[&str],
    hay: &dyn Fn(&str) -> bool,
    texto: &dyn Fn(&str) -> Option<String>,
) -> Result<String, Queja> {
    if s.chars().count() > MAX_FORMULA {
        return Err(Queja::Larga);
    }
    let conocida =
        |n: &str| libres.contains(&n) || hay(n) || texto(n).is_some() || constante(n).is_some();
    let mut v = Vec::new();
    for f in sin_igual(fichas(s)?)? {
        match f {
            // «πx», «ax»: letras sueltas, una por otra. Solo si no es ya algo.
            Ficha::Nombre(n)
                if n.chars().count() > 1
                    && !conocida(&n)
                    && !es_funcion(&n.to_lowercase())
                    && n.chars().all(|c| conocida(&c.to_string())) =>
            {
                v.extend(n.chars().map(|c| Ficha::Nombre(c.to_string())))
            }
            f => v.push(f),
        }
    }
    let mut l = Lector {
        v,
        i: 0,
        hondo: 0,
        barras: 0,
        libres,
        hay,
        texto,
    };
    let a = l.suma()?;
    match l.mira() {
        None => Ok(a),
        Some(Ficha::Signo(')')) => Err(Queja::Sobra),
        Some(_) => Err(Queja::NoAcaba),
    }
}

/// Una formula leida y lista para dar numeros.
pub struct Formula {
    ex: FlatEx<f64, Cuentas>,
    /// Los nombres que lleva, en el orden en que exmex los espera.
    nombres: Vec<String>,
}

impl Formula {
    fn nueva(limpia: &str) -> Result<Formula, Queja> {
        let ex = FlatEx::<f64, Cuentas>::parse(limpia).map_err(|e| Queja::Exmex(e.to_string()))?;
        let nombres = ex.var_names().to_vec();
        Ok(Formula { ex, nombres })
    }

    pub fn usa(&self, nombre: &str) -> bool {
        self.nombres.iter().any(|n| n == nombre)
    }

    /// Los valores en `n` sitios: `libre` vale `donde(i)` y lo demas esta fijo
    /// en todo el cuadro, asi que se pregunta una vez.
    fn valores(
        &self,
        n: usize,
        libre: &str,
        donde: impl Fn(usize) -> f64,
        fijo: &dyn Fn(&str) -> f64,
    ) -> Vec<f64> {
        let mut v: Vec<f64> = self.nombres.iter().map(|k| fijo(k)).collect();
        let cual = self.nombres.iter().position(|k| k == libre);
        (0..n)
            .map(|i| {
                if let Some(c) = cual {
                    v[c] = donde(i);
                }
                self.ex.eval(&v).unwrap_or(f64::NAN)
            })
            .collect()
    }
}

type Leida = Rc<Result<Formula, Queja>>;

thread_local! {
    /// Leer una formula cuesta mucho mas que evaluarla, y se pinta miles de
    /// veces por segundo.
    static LEIDAS: RefCell<HashMap<String, Leida>> = RefCell::new(HashMap::new());
}

/// De donde salen los nombres de una formula: los campos de la ventana, y si no
/// las medidas de Helios.
#[derive(Clone, Copy)]
pub struct Nombres<'a> {
    pub est: &'a Estado,
    pub m: Option<&'a Medidas>,
}

impl Nombres<'_> {
    fn numero(&self, n: &str) -> Option<f64> {
        if let Some(v) = self.est.valor(n) {
            return numero_de(v);
        }
        let (s, l) = hueco(n)?;
        // La hora es la «t» de las formulas; las demas se leen.
        Some(match self.m {
            Some(m) if l == crate::escena::Lectura::Ahora => m.valor(s),
            Some(m) => m.extremo(s, l),
            None => 0.0,
        } as f64)
    }

    /// La formula `s`, leida o recordada.
    fn lee(&self, s: &str, libres: &[&str]) -> Leida {
        let texto = |n: &str| {
            let v = self.est.valor(n)?;
            numero_de(v).is_none().then(|| v.to_string())
        };
        // Lo que se recuerda es la formula ya escrita para exmex: con otra cosa
        // en un campo es otra. Leerla otra vez es barato; compilarla, no.
        let limpia = escribe(s, libres, &|n| self.numero(n).is_some(), &texto);
        let limpia = match limpia {
            Ok(l) => l,
            Err(e) => return Rc::new(Err(e)),
        };
        LEIDAS.with(|l| {
            let mut l = l.borrow_mut();
            if l.len() > 64 {
                l.clear();
            }
            l.entry(limpia)
                .or_insert_with_key(|k| Rc::new(Formula::nueva(k)))
                .clone()
        })
    }
}

/// Lo que guarda un campo, si es un numero. Un interruptor vale uno o cero.
fn numero_de(v: &str) -> Option<f64> {
    match v.trim() {
        crate::escena::SI => Some(1.0),
        crate::escena::NO => Some(0.0),
        v => v
            .replace(',', ".")
            .parse()
            .ok()
            .filter(|n: &f64| n.is_finite()),
    }
}

/// Las letras que se mueven en cada forma.
const EN_UNA_GRAFICA: &[&str] = &["x", "t"];
const EN_UNA_CURVA: &[&str] = &["u", "t"];
const SIN_U: &[&str] = &["theta", "t"];

/// Las formulas de un elemento, con las letras que son suyas. En un campo puede
/// haber varias, como en la escena: «sin(x); cos(x)».
fn las_de<'a>(el: &'a Elemento, est: &'a Estado) -> Vec<(&'a str, &'static [&'static str])> {
    match el.clase() {
        Some(Tipo::Formula) => el
            .formula
            .split(';')
            .map(str::trim)
            .flat_map(|s| {
                let campo = s.strip_prefix('{').and_then(|s| s.strip_suffix('}'));
                let suyo = campo.and_then(|n| est.valor(n.trim()));
                suyo.filter(|v| v.contains(';')).unwrap_or(s).split(';')
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(MAX_JUNTAS)
            .map(|s| (s, EN_UNA_GRAFICA))
            .collect(),
        Some(Tipo::Curva) => {
            let v = [el.formula_x.as_str(), el.formula_y.as_str()];
            let letras = letras_de_una_curva(v);
            v.into_iter().map(|s| (s, letras)).collect()
        }
        _ => Vec::new(),
    }
}

/// **La que recorre la curva es la que use**: `u`, o «theta», o la «t» si no
/// hay otra, que es como se escribe un corazon en cualquier libro. Entonces no
/// es la hora.
fn letras_de_una_curva(v: [&str; 2]) -> &'static [&'static str] {
    let lleva = |n: &str| {
        v.iter().any(|s| {
            fichas(s).is_ok_and(|f| {
                f.iter()
                    .any(|f| matches!(f, Ficha::Nombre(k) if k.to_lowercase() == n))
            })
        })
    };
    if lleva("u") {
        EN_UNA_CURVA
    } else if lleva("theta") {
        SIN_U
    } else if lleva("t") {
        &["t"]
    } else {
        EN_UNA_CURVA
    }
}

/// La grafica que dibuja «lo que se escriba», atada a donde se escribe.
///
/// El 29-dic gemma4 puso la formula `f` y a la caja le llamo «funcion». Un
/// nombre suelto que no es de nada no puede ser otra cosa.
pub fn ata_a_su_entrada(els: &mut [Elemento]) -> Vec<String> {
    let entrada = els.iter().find(|e| e.clase() == Some(Tipo::Entrada));
    let Some(entrada) = entrada.map(|e| e.nombre.clone()) else {
        return Vec::new();
    };
    let nombres: Vec<String> = els.iter().map(|e| e.nombre.clone()).collect();
    let mut dicho = Vec::new();
    for el in els {
        let Ok(v) = fichas(&el.formula) else { continue };
        let [Ficha::Nombre(n) | Ficha::Campo(n)] = &v[..] else {
            continue;
        };
        let corto = n.to_lowercase();
        let es_algo = nombres.contains(n)
            || EN_UNA_GRAFICA.contains(&corto.as_str())
            || constante(&corto).is_some()
            || hueco(n).is_some();
        if !es_algo && !entrada.is_empty() {
            dicho.push(format!("the formula «{n}» is what is typed in «{entrada}»"));
            el.formula = format!("{{{entrada}}}");
        }
    }
    dicho
}

/// Lo que le pasa a las formulas de esta escena, dicho para quien la compuso.
/// La de un campo vacio no cuenta: todavia no se ha escrito.
pub fn rotas(es: &Escena) -> Vec<String> {
    let est = Estado::nueva(es);
    let de = Nombres { est: &est, m: None };
    let mut v = Vec::new();
    for el in &es.elementos {
        for (s, letras) in las_de(el, &est) {
            if let Err(e) = &*de.lee(s, letras) {
                if *e != Queja::Nada {
                    let e = e.dice(Lang::En);
                    v.push(format!("the formula «{s}» cannot be read: {e}"));
                }
            }
        }
    }
    v
}

/// Si alguna formula cambia sola: lleva la hora o una medida.
pub fn se_mueve(es: &Escena, est: &Estado) -> bool {
    let de = Nombres { est, m: None };
    es.elementos.iter().any(|el| {
        las_de(el, est).into_iter().any(|(s, letras)| {
            let f = de.lee(s, letras);
            let Ok(f) = &*f else { return false };
            (f.usa("t") && letras[0] != "t")
                || f.nombres.iter().any(|n| {
                    !letras.contains(&n.as_str())
                        && est.valor(n).is_none()
                        && Serie::de(n).is_some()
                })
        })
    })
}

pub type Punto = (f32, f32);
/// `x0, y0, x1, y1`.
pub type Caja = (f32, f32, f32, f32);

/// Los trazos de una grafica dentro de `caja`, uno por formula. Lo que se sale
/// se corta por el borde, y donde la formula no tiene valor hay un hueco.
pub fn grafica(
    el: &Elemento,
    caja: Caja,
    t: f64,
    de: Nombres,
) -> Vec<Result<Vec<Vec<Punto>>, Queja>> {
    let (x0, y0, x1, y1) = caja;
    let (desde, hasta) = (el.desde as f64, el.hasta as f64);
    let (abajo, arriba) = (el.abajo as f64, el.arriba as f64);
    let n = ((x1 - x0).abs().ceil() as usize).clamp(2, 1200);
    let paso = (hasta - desde) / (n - 1) as f64;
    las_de(el, de.est)
        .into_iter()
        .map(|(s, letras)| {
            let f = de.lee(s, letras);
            let f = match &*f {
                Ok(f) => f,
                Err(e) => return Err(e.clone()),
            };
            let fijo = |k: &str| {
                if k == "t" {
                    t
                } else {
                    de.numero(k).unwrap_or(0.0)
                }
            };
            let v = f.valores(n, "x", |i| desde + paso * i as f64, &fijo);
            let alto = arriba - abajo;
            let pts: Vec<Option<Punto>> = v
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    // Lejisimos se queda en lejos: con numeros enormes el corte
                    // por el borde perderia la cuenta.
                    let k = ((v - abajo) / alto).clamp(-50.0, 51.0);
                    v.is_finite().then(|| {
                        let x = x0 + (x1 - x0) * i as f32 / (n - 1) as f32;
                        (x, y1 - (y1 - y0) * k as f32)
                    })
                })
                .collect();
            Ok(corta(&pts, caja))
        })
        .collect()
}

/// Los puntos de una curva dentro de `caja`, con su proporcion y centrada.
///
/// **El sitio que ocupa se mide una vez para todo su movimiento**, con los
/// campos como empiezan: medido en cada cuadro, una curva que late no latiria,
/// porque se estiraria siempre hasta llenar su caja.
pub fn curva(el: &Elemento, caja: Caja, t: f64, de: Nombres) -> Result<Vec<Option<Punto>>, Queja> {
    let v = las_de(el, de.est);
    let [(sx, letras), (sy, _)] = v[..] else {
        return Err(Queja::Nada);
    };
    let (fx, fy) = (de.lee(sx, letras), de.lee(sy, letras));
    let (fx, fy) = match (&*fx, &*fy) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return Err(e.clone()),
    };
    let vueltas = if el.vueltas > 0.0 {
        el.vueltas.min(MAX_VUELTAS)
    } else {
        1.0
    };
    let mut n = ((POR_VUELTA * vueltas).ceil() as usize).clamp(90, MAX_TROZOS);
    if el.grosor <= 0.0 {
        n = n.min(MAX_RELLENA);
    }
    let hasta = TAU * vueltas as f64;
    let libre = letras[0];
    let puntos = |n: usize, t: f64, campo: &dyn Fn(&str) -> f64| -> Vec<(f64, f64)> {
        let fijo = |k: &str| if k == "t" { t } else { campo(k) };
        let donde = |i: usize| hasta * i as f64 / n as f64;
        let x = fx.valores(n + 1, libre, donde, &fijo);
        let y = fy.valores(n + 1, libre, donde, &fijo);
        x.into_iter().zip(y).collect()
    };
    let al_empezar = |k: &str| de.est.inicio(k).and_then(numero_de).unwrap_or(0.0);
    let horas = if libre != "t" && (fx.usa("t") || fy.usa("t")) {
        24
    } else {
        1
    };
    let (mut a, mut b) = ((f64::MAX, f64::MAX), (f64::MIN, f64::MIN));
    for h in 0..horas {
        let t = TAU * h as f64 / horas as f64;
        for (x, y) in puntos(n.min(180), t, &al_empezar) {
            if x.is_finite() && y.is_finite() {
                a = (a.0.min(x), a.1.min(y));
                b = (b.0.max(x), b.1.max(y));
            }
        }
    }
    if a.0 > b.0 {
        return Err(Queja::SinPuntos);
    }
    let (x0, y0, x1, y1) = caja;
    let (largo, alto) = ((b.0 - a.0).max(1e-9), (b.1 - a.1).max(1e-9));
    let (mut kx, mut ky) = ((x1 - x0) as f64 / largo, (y1 - y0) as f64 / alto);
    // Con una cuenta en unidades y la otra en pixeles (`cos(u)` y
    // `150*sin(u)`, 29-dic), la proporcion de verdad es una raya: cada una
    // llena entonces su lado.
    if (1.0 / 8.0..=8.0).contains(&(largo / alto)) || largo.min(alto) <= 1e-6 {
        kx = kx.min(ky);
        ky = kx;
    }
    let medio = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    let centro = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let ahora = |c: &str| de.numero(c).unwrap_or(0.0);
    Ok(puntos(n, t, &ahora)
        .into_iter()
        .map(|(x, y)| {
            let p = (
                centro.0 + ((x - medio.0) * kx).clamp(-1e5, 1e5) as f32,
                centro.1 - ((y - medio.1) * ky).clamp(-1e5, 1e5) as f32,
            );
            (x.is_finite() && y.is_finite()).then_some(p)
        })
        .collect())
}

/// Los trozos de linea que quedan dentro de `caja`. Un salto de mas de una caja
/// entera de un punto al siguiente es una asintota y no se une.
pub fn corta(pts: &[Option<Punto>], caja: Caja) -> Vec<Vec<Punto>> {
    let mut v: Vec<Vec<Punto>> = Vec::new();
    let mut va: Vec<Punto> = Vec::new();
    let alto = caja.3 - caja.1;
    for par in pts.windows(2) {
        let dentro = match (par[0], par[1]) {
            (Some(p), Some(q)) if (p.1 - q.1).abs() <= alto * 1.5 => recorta(p, q, caja),
            _ => None,
        };
        match dentro {
            Some((p, q)) => {
                if va.last() != Some(&p) {
                    v.extend((va.len() > 1).then(|| std::mem::take(&mut va)));
                    va = vec![p];
                }
                va.push(q);
            }
            None => v.extend((va.len() > 1).then(|| std::mem::take(&mut va))),
        }
        if dentro.is_none() {
            va.clear();
        }
    }
    v.extend((va.len() > 1).then_some(va));
    v
}

/// El trozo del segmento `p`-`q` que cae dentro de `caja` (Liang-Barsky).
fn recorta(p: Punto, q: Punto, caja: Caja) -> Option<(Punto, Punto)> {
    let (dx, dy) = (q.0 - p.0, q.1 - p.1);
    let (mut a, mut b) = (0.0f32, 1.0f32);
    for (d, falta) in [
        (-dx, p.0 - caja.0),
        (dx, caja.2 - p.0),
        (-dy, p.1 - caja.1),
        (dy, caja.3 - p.1),
    ] {
        if d == 0.0 {
            if falta < 0.0 {
                return None;
            }
        } else if d < 0.0 {
            a = a.max(falta / d);
        } else {
            b = b.min(falta / d);
        }
    }
    let en = |k: f32| match k {
        0.0 => p,
        1.0 => q,
        _ => (p.0 + dx * k, p.1 + dy * k),
    };
    (a <= b).then(|| (en(a), en(b)))
}

/// Las rayas de una escala de `lo` a `hi`: entre cuatro y diez, en numeros
/// redondos.
pub fn rayas(lo: f64, hi: f64) -> Vec<f64> {
    let largo = hi - lo;
    if !largo.is_finite() || largo <= 0.0 {
        return Vec::new();
    }
    let diez = 10f64.powf((largo / 8.0).log10().floor());
    let paso = [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .map(|k| k * diez)
        .find(|p| largo / p <= 8.0)
        .unwrap_or(largo);
    let de = (lo / paso).ceil() as i64;
    (de..)
        .map(|i| i as f64 * paso)
        .take_while(|v| *v <= hi + paso * 1e-6)
        .take(12)
        .collect()
}

#[cfg(test)]
#[path = "formula_tests.rs"]
mod tests;
