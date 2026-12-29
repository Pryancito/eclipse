use super::*;

fn escena(json: &str) -> Escena {
    Escena::leer_tolerante(json).expect("se lee").0
}

/// Una calculadora escrita en cajas: ni un numero de sitio en ella.
fn calculadora() -> String {
    let teclas: Vec<String> = [
        "7", "8", "9", "/", "4", "5", "6", "*", "1", "2", "3", "-", "0", ".", "C", "+", "=",
    ]
    .iter()
    .map(|t| {
        let (accion, valor) = match *t {
            "=" => ("calcula", ""),
            "C" => ("borra", ""),
            v => ("escribe", v),
        };
        format!(
            r##"{{"tipo":"boton","texto":"{t}","color":"#a0a0a0","accion":"{accion}","destino":"n","valor":"{valor}"}}"##
        )
    })
    .collect();
    format!(
        r##"{{"titulo":"Calculadora","fondo":"#101820","frente":"#e0e8f0","elementos":[
        {{"tipo":"columna","hijos":[
          {{"tipo":"texto","texto":"Calculadora"}},
          {{"tipo":"campo","nombre":"n","texto":"0"}},
          {{"tipo":"rejilla","columnas":4,"hijos":[{}]}}]}}],"ancho":340,"alto":480}}"##,
        teclas.join(",")
    )
}

fn se_pisan(a: &Elemento, b: &Elemento) -> bool {
    a.x < b.x + b.ancho && b.x < a.x + a.ancho && a.y < b.y + b.alto && b.y < a.y + a.alto
}

#[test]
fn una_calculadora_sin_coordenadas_sale_cuadrada_y_calcula() {
    let es = escena(&calculadora());
    let teclas: Vec<&Elemento> = es
        .elementos
        .iter()
        .filter(|e| e.clase() == Some(Tipo::Boton))
        .collect();
    assert_eq!(teclas.len(), 17);
    for (i, a) in es.elementos.iter().enumerate() {
        for b in &es.elementos[i + 1..] {
            assert!(!se_pisan(a, b), "«{}» y «{}»", a.texto, b.texto);
        }
    }
    // Las cuatro columnas, del mismo ancho y sin separarse mas que otro pixel.
    for f in 0..4 {
        for c in 0..4 {
            let t = teclas[f * 4 + c];
            assert_eq!(t.x, teclas[c].x);
            assert_eq!(t.y, teclas[f * 4].y);
            assert!((t.ancho - teclas[0].ancho).abs() <= 1.0);
            assert_eq!(t.tam, teclas[0].tam);
        }
    }
    // La que quedaba suelta llega de lado a lado, como la pantalla.
    let campo = es.elementos.iter().find(|e| e.es_campo()).unwrap();
    assert_eq!((teclas[16].x, teclas[16].ancho), (campo.x, campo.ancho));
    // Y todo cabe con su margen.
    let abajo = teclas[16].y + teclas[16].alto;
    assert_eq!(es.alto as f32 - abajo, MARGEN);

    let mut est = crate::estado::Estado::nueva(&es);
    for t in ["7", "*", "6", "="] {
        let e = teclas.iter().find(|e| e.texto == t).unwrap();
        let cual = crate::estado::pulsado(&es, &est, e.x + 5.0, e.y + 5.0).expect("una tecla");
        est.pulsa(cual);
    }
    assert_eq!(est.valor("n"), Some("42"));
}

/// Maximizada, crecen las teclas y no la pantalla ni los margenes.
#[test]
fn en_otro_tamano_se_recoloca_en_vez_de_estirarse() {
    let arbol = Escena::arbol(&calculadora()).expect("tiene cajas");
    let antes = coloca(&arbol, Medida::Suya);
    let grande = coloca(&arbol, Medida::Esta(900, 1000));
    assert_eq!((grande.ancho, grande.alto), (900, 1000));
    let de = |es: &Escena, t: &str| es.elementos.iter().find(|e| e.texto == t).cloned().unwrap();
    assert_eq!(de(&antes, "0").alto, de(&grande, "0").alto);
    assert!(de(&grande, "5").alto > de(&antes, "5").alto * 1.5);
    assert_eq!(de(&grande, "7").x, MARGEN);
    // Y si no cabe, se queda en lo que necesita: ya lo encoge quien pinta.
    let poca = coloca(&arbol, Medida::Esta(100, 100));
    assert!(poca.ancho > 200 && poca.alto > 300);
}

/// Una tecla repetida se quita antes de colocar: no deja un hueco.
#[test]
fn lo_que_se_quita_no_deja_sitio() {
    let j = r##"{"titulo":"c","fondo":"#000000","frente":"#ffffff","ancho":100,"alto":100,"elementos":[
      {"tipo":"campo","nombre":"n","texto":""},
      {"tipo":"rejilla","columnas":2,"hijos":[
        {"tipo":"boton","texto":"a","color":"#ffffff","accion":"escribe","destino":"n","valor":"a"},
        {"tipo":"boton","texto":"a","color":"#ffffff","accion":"escribe","destino":"n","valor":"a"},
        {"tipo":"boton","texto":"b","color":"#ffffff","accion":"escribe","destino":"n","valor":"b"}]}]}"##;
    let es = escena(j);
    let t: Vec<&Elemento> = es.elementos[1..].iter().collect();
    assert_eq!(t.len(), 2);
    assert_eq!(t[0].y, t[1].y);
    // Lo que se le vuelve a enseñar tampoco la lleva, ni lleva sitios.
    let arbol = Escena::arbol(j).unwrap();
    assert_eq!(cuantas(&arbol.elementos), 3);
    let corto = arbol.en_corto().unwrap();
    assert!(!corto.contains("\"x\""), "{corto}");
    assert_eq!(serde_json::from_str::<Escena>(&corto).unwrap(), arbol);
}

/// Un texto largo se parte en vez de ensanchar la ventana, y uno con un hueco
/// no: cambia de largo al llenarse.
#[test]
fn un_texto_largo_va_en_varias_lineas() {
    let j = |t: &str| {
        format!(
            r##"{{"titulo":"c","fondo":"#000000","frente":"#ffffff","ancho":10,"alto":10,"elementos":[
      {{"tipo":"columna","hijos":[{{"tipo":"texto","texto":"{t}"}},{{"tipo":"campo","nombre":"n","texto":"0"}}]}}]}}"##
        )
    };
    let es = escena(&j(&"palabra ".repeat(30)));
    assert!(es.ancho < 520, "{}", es.ancho);
    let lineas: Vec<&Elemento> = es
        .elementos
        .iter()
        .filter(|e| e.clase() == Some(Tipo::Texto))
        .collect();
    assert!(lineas.len() > 3);
    for l in &lineas {
        assert!(l.x + letras(&l.texto) * l.letra() * 0.62 <= es.ancho as f32 - MARGEN + 1.0);
        assert_eq!(l.hoja, Some(0));
    }
    let campo = es.elementos.iter().find(|e| e.es_campo()).unwrap();
    assert!(campo.y > lineas.last().unwrap().y);
    let es = escena(&j("{fps} imagenes por segundo"));
    assert_eq!(es.elementos.len(), 2);
}

/// En una fila el rotulo ocupa lo suyo y el campo se queda el resto; y sobre
/// una tarjeta del color de las letras, las letras cambian.
#[test]
fn una_fila_reparte_y_una_tarjeta_se_lee() {
    let es = escena(
        r##"{"titulo":"c","fondo":"#000000","frente":"#ffffff","ancho":500,"alto":10,"elementos":[
      {"tipo":"fila","color":"#f0f0f0","hijos":[{"tipo":"texto","texto":"Nombre"},{"tipo":"campo","nombre":"n","texto":""}]}]}"##,
    );
    // El filo de la tarjeta, que es otra igual debajo, y ella.
    let [_, tarjeta, rotulo, campo] = &es.elementos[..] else {
        panic!("{:?}", es.elementos)
    };
    assert_eq!(tarjeta.clase(), Some(Tipo::Rect));
    assert!(campo.ancho > 300.0);
    assert!(campo.x + campo.ancho < tarjeta.x + tarjeta.ancho);
    let tarjeta = escena::color(&tarjeta.color).unwrap();
    for el in [rotulo, campo] {
        let suyo = escena::color(&el.color).expect("se le puso uno");
        assert!(escena::contraste(suyo, tarjeta) >= escena::CONTRASTE);
    }
}

/// Un dibujo conserva sus proporciones y se pone en el centro de su sitio.
#[test]
fn un_dibujo_va_entero_dentro_de_su_casilla() {
    let es = escena(
        r##"{"titulo":"c","fondo":"#000000","frente":"#ffffff","ancho":400,"alto":10,"elementos":[
      {"tipo":"dibujo","hijos":[{"tipo":"disco","x":0,"y":0,"diametro":100},{"tipo":"linea","x":50,"y":50,"x2":50,"y2":10}]},
      {"tipo":"campo","nombre":"n","texto":"0"}]}"##,
    );
    let (disco, aguja) = (&es.elementos[0], &es.elementos[1]);
    assert_eq!(disco.diametro, 100.0);
    assert!((disco.x + 50.0 - es.ancho as f32 / 2.0).abs() <= 1.0);
    assert_eq!(aguja.x - disco.x, 50.0);
    assert!(es.elementos[2].y >= disco.y + 100.0);
}

/// Una respuesta cortada dentro de dos cajas se salva cerrando las dos.
#[test]
fn una_escena_de_cajas_cortada_se_rescata() {
    let entera = calculadora();
    let corte = entera.find(r#""texto":"3""#).unwrap();
    let j = escena::recorta_truncada(&entera[..corte]).expect("hay teclas enteras");
    let es = escena(&j);
    let teclas = es.elementos.iter().filter(|e| e.accion().is_some()).count();
    // Las diez que llegaron enteras, y el «+» y el «=», que iban despues.
    assert_eq!(teclas, 12);
}

/// Lo que escribio gemma4 el 29-dic por «calculadora»: el teclado, la pantalla
/// debajo, y el teclado otra vez en filas. Sale una calculadora sola, con la
/// pantalla arriba y la coma en el sitio del «+» repetido.
#[test]
fn un_teclado_escrito_dos_veces_y_con_la_pantalla_debajo_sale_uno() {
    let tecla = |t: &str| {
        let color = if "+-*/".contains(t) {
            "#ff9900"
        } else {
            "#919191"
        };
        let accion = if t == "=" { "calcula" } else { "escribe" };
        format!(
            r##"{{"tipo":"boton","texto":"{t}","color":"{color}","accion":"{accion}","destino":"p","valor":"{t}"}}"##
        )
    };
    let rejilla = |t: &[&str]| {
        let v: Vec<String> = t.iter().map(|t| tecla(t)).collect();
        format!(
            r#"{{"tipo":"rejilla","columnas":4,"hijos":[{}]}}"#,
            v.join(",")
        )
    };
    let es = escena(&format!(
        r##"{{"titulo":"c","fondo":"#222222","frente":"#ffffff","elementos":[{},
        {{"tipo":"columna","hijos":[{{"tipo":"campo","nombre":"p","texto":"0"}}]}},
        {{"tipo":"fila","hijos":[{},{},{},{}]}}],"ancho":400,"alto":600}}"##,
        rejilla(&["7", "8", "9", "/", "4", "5", "6", "*", "1", "2", "3", "-", "0", "+", "+", "="]),
        rejilla(&["7", "8", "9", "/"]),
        rejilla(&["4", "5", "6", "*"]),
        rejilla(&["1", "2", "3", "-"]),
        rejilla(&["0", ".", "+", "="]),
    ));
    assert_eq!(es.elementos.len(), 17, "{:?}", es.elementos);
    let de = |t: &str| {
        let suya = |e: &&Elemento| e.tipo == "boton" && e.texto == t;
        es.elementos.iter().find(suya).unwrap()
    };
    let campo = es.elementos.iter().find(|e| e.tipo == "campo").unwrap();
    assert!(campo.y + campo.alto <= de("7").y);
    assert_eq!((de(".").y, &de(".").color), (de("0").y, &de("0").color));
}

/// Un campo con un solo boton encima se queda donde se escribio.
#[test]
fn un_campo_debajo_de_un_boton_no_se_mueve() {
    let es = escena(
        r##"{"titulo":"c","fondo":"#222222","frente":"#ffffff","elementos":[{"tipo":"columna","hijos":[
        {"tipo":"boton","texto":"borrar","color":"#aaaaaa","accion":"borra","destino":"p"},
        {"tipo":"campo","nombre":"p","texto":"0"}]}],"ancho":300,"alto":200}"##,
    );
    assert!(es.elementos[0].y < es.elementos[1].y);
    assert_eq!(es.elementos[0].tipo, "boton");
}

/// Lo que compuso gemma4 el 29-dic: cuatro rejillas de teclas que escriben en
/// una pantalla que no existe, y sin «=».
#[test]
fn un_teclado_sin_pantalla_ni_igual_los_tiene() {
    let tecla = |t: &str| {
        serde_json::json!({ "tipo": "boton", "texto": t, "color": "#38e1ff",
            "accion": "escribe", "destino": "display", "valor": t })
    };
    let fila = |t: [&str; 4]| {
        serde_json::json!({ "tipo": "rejilla", "columnas": 4, "color": "#0e1726",
            "hijos": t.map(tecla) })
    };
    let j = serde_json::json!({
        "titulo": "Calculadora", "fondo": "#060b14", "frente": "#d6e6f5",
        "elementos": [
            fila(["7", "8", "9", "/"]), fila(["4", "5", "6", "*"]),
            fila(["1", "2", "3", "-"]), fila(["C", "0", ".", "+"])
        ],
        "ancho": 400, "alto": 500
    });
    let (es, dicho) = Escena::leer_tolerante(&j.to_string()).expect("se lee");
    let de = |t: &str| es.elementos.iter().find(|e| e.texto == t).expect("esta");
    let campo = es
        .elementos
        .iter()
        .find(|e| e.clase() == Some(Tipo::Campo))
        .expect("una pantalla");
    assert_eq!(campo.nombre, "display", "{dicho:?}");
    assert!(campo.y + campo.alto <= de("7").y);
    // Las teclas siguen vivas, en una sola rejilla, y el «=» la cierra.
    assert_eq!(de("7").destino, "display");
    assert_eq!(de("=").accion, "calcula");
    assert!(de("=").y > de(".").y);
    assert!(de("=").ancho > de("1").ancho * 3.0);
    let (a, b, c) = (de("7").y, de("4").y, de("1").y);
    assert!((b - a - (c - b)).abs() <= 1.0);
}

/// Otra de la misma mañana: con todo menos el «+».
#[test]
fn a_una_calculadora_que_no_suma_se_le_pone_el_mas() {
    let mut teclas: Vec<_> = "789/456*123-0."
        .chars()
        .map(|c| {
            serde_json::json!({ "tipo": "boton", "texto": c.to_string(), "color": "#38e1ff",
                "accion": "escribe", "destino": "n", "valor": c.to_string() })
        })
        .collect();
    teclas.push(
        serde_json::json!({ "tipo": "boton", "texto": "=", "color": "#38e1ff",
        "accion": "calcula", "destino": "n" }),
    );
    let mut arbol: Vec<Elemento> = serde_json::from_value(serde_json::json!([
        { "tipo": "campo", "nombre": "n", "texto": "0" },
        { "tipo": "rejilla", "columnas": 4, "hijos": teclas }
    ]))
    .expect("se lee");
    completa_los_teclados(&mut arbol);
    let t: String = arbol[1].hijos.iter().map(|h| h.texto.as_str()).collect();
    assert_eq!(t, "789/456*123-0.+=");
    assert_eq!(arbol[1].hijos[14].valor, "+");
}

/// Un par de botones no es un teclado, y uno sin operaciones no se calcula.
#[test]
fn a_lo_que_no_es_una_calculadora_no_se_le_pone_un_igual() {
    let teclas: Vec<_> = (0..10)
        .map(|n| {
            serde_json::json!({ "tipo": "boton", "texto": n.to_string(), "color": "#38e1ff",
                "accion": "escribe", "destino": "numero", "valor": n.to_string() })
        })
        .collect();
    let mut arbol: Vec<Elemento> = serde_json::from_value(serde_json::json!([
        { "tipo": "campo", "nombre": "numero", "texto": "" },
        { "tipo": "rejilla", "columnas": 3, "hijos": teclas }
    ]))
    .expect("se lee");
    assert_eq!(completa_los_teclados(&mut arbol), Vec::<String>::new());
    assert_eq!(cuantas(&arbol), 11);
}
