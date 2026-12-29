use super::*;
use crate::escena::Escena;

/// El valor de `s` con x = `x`, y `n` valiendo dos.
fn da(s: &str, x: f64) -> f64 {
    let l = escribe(s, EN_UNA_GRAFICA, &|n| n == "n", &|_| None)
        .unwrap_or_else(|e| panic!("{s}: {e:?}"));
    let f = Formula::nueva(&l).unwrap_or_else(|e| panic!("{s} -> {l}: {e:?}"));
    f.valores(1, "x", |_| x, &|k| if k == "n" { 2.0 } else { 0.0 })[0]
}

fn casi(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

/// Se lee como la lee una persona, que no es como la lee exmex: suelto, el
/// menos va antes que la potencia y la potencia de izquierda a derecha.
#[test]
fn una_formula_se_lee_como_en_un_libro() {
    for (s, x, v) in [
        ("-x^2", 3.0, -9.0),
        ("2^3^2", 0.0, 512.0),
        ("e^-x^2", 1.0, (-1f64).exp()),
        ("2x + 1", 4.0, 9.0),
        ("3(x+1)(x-1)", 2.0, 9.0),
        ("x²", 5.0, 25.0),
        ("y = x**2 - 1", 3.0, 8.0),
        ("f(x) = 2x", 3.0, 6.0),
        ("sen(x)", PI / 2.0, 1.0),
        ("sin^2(x) + cos^2(x)", 0.7, 1.0),
        ("sin x", PI / 2.0, 1.0),
        ("2 sin(2πx)", 0.25, 2.0),
        ("|x - 3|", 1.0, 2.0),
        ("0,5x", 4.0, 2.0),
        ("max(0,5)", 0.0, 5.0),
        ("max(x, 0.5, 2)", 1.0, 2.0),
        ("clamp(x, 0, 1)", 7.0, 1.0),
        ("-7 % 3", 0.0, 2.0),
        ("mod(-7, 3)", 0.0, 2.0),
        ("√(x)", 9.0, 3.0),
        ("log(1000)", 0.0, 3.0),
        ("1e-3 x", 2000.0, 2.0),
        ("n x", 4.0, 8.0),
        ("{n} * x", 4.0, 8.0),
        ("10 - 4 - 3", 0.0, 3.0),
        ("8 / 4 / 2", 0.0, 1.0),
        ("2 * -x", 3.0, -6.0),
        ("X + 1", 1.0, 2.0),
        ("nx^2", 3.0, 18.0),
        ("pi", 0.0, PI),
    ] {
        assert!(casi(da(s, x), v), "{s} con x={x} da {} y no {v}", da(s, x));
    }
}

#[test]
fn lo_que_no_es_una_formula_dice_por_que() {
    for (s, que) in [
        ("foo(x)", "foo"),
        ("sin(x", "never closed"),
        ("x +", "halfway"),
        ("x)", "too many"),
        ("x $ 2", "$"),
        ("min(x)", "min"),
        ("a = b = c", "="),
    ] {
        let e = escribe(s, EN_UNA_GRAFICA, &|_| false, &|_| None)
            .expect_err(s)
            .dice(Lang::En);
        assert!(e.contains(que), "{s}: {e}");
    }
    let honda = "(".repeat(200) + "x" + &")".repeat(39);
    assert!(escribe(&honda, EN_UNA_GRAFICA, &|_| false, &|_| None).is_err());
}

/// Lo escribe un modelo o una persona, y un `panic` aqui cierra la ventana.
#[test]
fn ninguna_ristra_de_fichas_lo_tumba() {
    let trozos = [
        "x", "t", "2", "0,5", ".5", "1e9", "sin", "min", "atan2", "log", "(", ")", "|", "^", "-",
        "+", "*", "/", "%", ",", ";", "=", "{n}", "{", "}", "²", "√", "π", "e", " ", "ñ", "€",
        "mod", "max(", "abs(", "sin^2",
    ];
    let mut s = 12345u64;
    let mut dado = |n: usize| {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        (s % n as u64) as usize
    };
    let mut buenas = 0;
    for _ in 0..20_000 {
        let f: String = (0..1 + dado(9))
            .map(|_| trozos[dado(trozos.len())])
            .collect();
        let Ok(l) = escribe(&f, EN_UNA_GRAFICA, &|n| n == "n", &|_| None) else {
            continue;
        };
        // Lo que se da por bueno, exmex lo entiende.
        let k = Formula::nueva(&l).unwrap_or_else(|e| panic!("{f} -> {l}: {e:?}"));
        k.valores(3, "x", |i| i as f64, &|_| 1.0);
        buenas += 1;
    }
    assert!(buenas > 500, "{buenas}");
}

fn escena(elementos: serde_json::Value) -> Escena {
    let j = serde_json::json!({
        "titulo": "f", "fondo": "#060b14", "frente": "#d6e6f5",
        "elementos": elementos, "ancho": 400, "alto": 300
    });
    let (es, dicho) = Escena::leer_tolerante(&j.to_string()).expect("se lee");
    assert!(dicho.iter().all(|d| !d.contains("dropped")), "{dicho:?}");
    es
}

fn con_formula(f: &str) -> Escena {
    escena(serde_json::json!([{ "tipo": "columna", "hijos": [
        { "tipo": "entrada", "nombre": "f", "texto": "escribe una" },
        { "tipo": "deslizador", "nombre": "a", "minimo": 0, "maximo": 4, "valor": "1" },
        { "tipo": "formula", "formula": f, "desde": -1, "hasta": 1, "abajo": -2, "arriba": 2 }
    ]}]))
}

const CAJA: Caja = (0.0, 0.0, 200.0, 100.0);

fn trazos(es: &Escena, est: &Estado, t: f64) -> Vec<Result<Vec<Vec<Punto>>, Queja>> {
    let el = es.elementos.iter().find(|e| !e.formula.is_empty()).unwrap();
    assert!(el.ejes, "una grafica entre controles lleva ejes");
    grafica(el, CAJA, t, Nombres { est, m: None })
}

/// **Lo «semitransparente»**: la formula se escribe en la ventana y un
/// deslizador la mueve.
#[test]
fn una_formula_se_escribe_en_un_campo_y_se_mueve_con_un_deslizador() {
    let es = con_formula("{f}");
    let mut est = Estado::nueva(&es);
    // Sin nada escrito no hay curva, y tampoco es un error.
    assert_eq!(trazos(&es, &est, 0.0), [Err(Queja::Nada)]);
    assert!(rotas(&es).is_empty());
    assert!(!se_mueve(&es, &est));

    est.restaura("f", "a*x", 0.0);
    // Un campo dentro de lo que se escribe tambien vale: «a» es el deslizador.
    let v = trazos(&es, &est, 0.0)[0].clone().unwrap();
    assert_eq!((v[0][0].1, v[0].last().unwrap().1), (75.0, 25.0));
    est.restaura("a", "2", 0.0);
    let v = trazos(&es, &est, 0.0)[0].clone().unwrap();
    assert_eq!((v[0][0].1, v[0].last().unwrap().1), (100.0, 0.0));

    est.restaura("f", "sin(x+t)", 0.0);
    assert!(se_mueve(&es, &est));
    assert_ne!(trazos(&es, &est, 0.0), trazos(&es, &est, 1.0));

    est.restaura("f", "x; -x", 0.0);
    assert_eq!(trazos(&es, &est, 0.0).len(), 2);

    est.restaura("f", "f + 1", 0.0);
    assert!(
        trazos(&es, &est, 0.0)[0].is_err(),
        "una formula no se nombra a si misma"
    );
}

#[test]
fn donde_no_hay_valor_hay_un_hueco_y_una_asintota_no_se_une() {
    let es = con_formula("sqrt(x); 1/x; a");
    let est = Estado::nueva(&es);
    let v = trazos(&es, &est, 0.0);
    let raiz = v[0].clone().unwrap();
    assert_eq!(raiz.len(), 1);
    assert!(
        raiz[0][0].0 >= 99.0,
        "de un numero negativo no hay raiz: {:?}",
        raiz[0][0]
    );
    let uno = v[1].clone().unwrap();
    assert_eq!(uno.len(), 2, "las dos ramas van sueltas");
    for p in uno.iter().flatten() {
        assert!((-0.01..=100.01).contains(&p.1), "{p:?} se sale de la caja");
    }
    assert_eq!(v.len(), 3);
}

#[test]
fn la_formula_que_no_se_entiende_se_dice() {
    let es = con_formula("seno(x)");
    let v = rotas(&es);
    assert!(v.len() == 1 && v[0].contains("seno"), "{v:?}");
}

/// El corazon de los libros, que se escribe con «t»: ahi no es la hora.
#[test]
fn una_curva_llena_su_caja_sin_deformarse() {
    let es = escena(
        serde_json::json!([{ "tipo": "curva", "x": 50, "y": 50, "ancho": 200,
        "alto": 100, "formula_x": "16 sin(t)^3",
        "formula_y": "13cos(t) - 5cos(2t) - 2cos(3t) - cos(4t)", "vueltas": 1, "grosor": 0,
        "color": "#ff3355" }]),
    );
    let est = Estado::nueva(&es);
    assert!(!se_mueve(&es, &est));
    let el = &es.elementos[0];
    assert!(!el.ejes);
    let de = Nombres { est: &est, m: None };
    let v: Vec<Punto> = curva(el, (0.0, 0.0, 200.0, 100.0), 0.0, de)
        .unwrap()
        .into_iter()
        .flatten()
        .collect();
    let lado = |k: fn(&Punto) -> f32| {
        let v = v.iter().map(k);
        (
            v.clone().fold(f32::MAX, f32::min),
            v.fold(f32::MIN, f32::max),
        )
    };
    let ((x0, x1), (y0, y1)) = (lado(|p| p.0), lado(|p| p.1));
    assert!(y0.abs() < 0.5 && (y1 - 100.0).abs() < 0.5);
    assert!(((x0 + x1) / 2.0 - 100.0).abs() < 0.5);
    assert!((x1 - x0) < 130.0 && (x1 - x0) > 100.0);
    // La punta del corazon va abajo, que la «y» de una formula sube.
    let punta = v.iter().max_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
    assert!((punta.0 - 100.0).abs() < 1.0);
}

/// Medida en cada cuadro, una curva que late se estiraria siempre hasta llenar
/// su caja y no latiria.
#[test]
fn una_curva_que_late_cambia_de_tamano() {
    let es = escena(
        serde_json::json!([{ "tipo": "curva", "x": 0, "y": 0, "ancho": 100,
        "alto": 100, "formula_x": "(2+sin(t))*cos(u)", "formula_y": "(2+sin(t))*sin(u)",
        "vueltas": 1, "grosor": 2, "color": "#ff3355" }]),
    );
    let est = Estado::nueva(&es);
    assert!(se_mueve(&es, &est));
    let ancho = |t: f64| {
        let de = Nombres { est: &est, m: None };
        let v = curva(&es.elementos[0], (0.0, 0.0, 100.0, 100.0), t, de).unwrap();
        let x = v.into_iter().flatten().map(|p| p.0);
        x.clone().fold(f32::MIN, f32::max) - x.fold(f32::MAX, f32::min)
    };
    assert!((ancho(PI / 2.0) - 100.0).abs() < 1.0);
    assert!((ancho(-PI / 2.0) - 33.3).abs() < 1.0);
}

#[test]
fn las_rayas_caen_en_numeros_redondos() {
    assert_eq!(rayas(-10.0, 10.0), [-10.0, -5.0, 0.0, 5.0, 10.0]);
    assert_eq!(rayas(0.0, 1.0).len(), 6);
    assert!(rayas(1.0, 1.0).is_empty());
    assert!(rayas(0.0, 1e300).len() <= 12);
}

/// La caja se llama «funcion» y la formula, `f`: es lo que se escribe en ella.
#[test]
fn una_formula_sin_campo_es_lo_que_se_escribe() {
    for f in ["g", "{g}"] {
        let es = con_formula(f);
        assert_eq!(
            es.elementos
                .iter()
                .find(|e| !e.formula.is_empty())
                .unwrap()
                .formula,
            "{f}"
        );
    }
    for f in ["x", "a", "pi", "g + 1", "cpu"] {
        let es = con_formula(f);
        assert_eq!(
            es.elementos
                .iter()
                .find(|e| !e.formula.is_empty())
                .unwrap()
                .formula,
            f
        );
    }
}

/// Con cada cuenta en sus unidades, un circulo salia una raya.
#[test]
fn una_curva_con_las_cuentas_en_unidades_distintas_llena_su_caja() {
    let ancho = |x: &str, y: &str| {
        let es = escena(
            serde_json::json!([{ "tipo": "curva", "x": 0, "y": 0, "ancho": 100,
            "alto": 100, "formula_x": x, "formula_y": y, "vueltas": 1, "grosor": 2,
            "color": "#ff3355" }]),
        );
        let est = Estado::nueva(&es);
        let de = Nombres { est: &est, m: None };
        let v = curva(&es.elementos[0], (0.0, 0.0, 100.0, 100.0), 0.0, de).unwrap();
        let x = v.into_iter().flatten().map(|p| p.0);
        x.clone().fold(f32::MIN, f32::max) - x.fold(f32::MAX, f32::min)
    };
    assert!((ancho("cos(u)", "150sin(u) + 150") - 100.0).abs() < 1.0);
    // Una elipse sigue siendo una elipse, y una recta, una recta.
    assert!((ancho("cos(u)", "2sin(u)") - 50.0).abs() < 1.0);
    assert!(ancho("3", "sin(u)") < 0.1);
}
