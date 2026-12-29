use super::*;
use crate::estado::{pulsado, Tecleo};

/// La ventana de la lista de la compra, que es de donde salio todo esto: una
/// caja de escribir, una lista que se llena y unas pestañas con ajustes.
fn compra() -> Escena {
    let j = r##"{"titulo":"c","fondo":"#060b14","frente":"#d6e6f5","ancho":520,"alto":520,"elementos":[
    {"tipo":"pestanas","nombre":"p","hijos":[
      {"tipo":"pestana","texto":"Compra","hijos":[
        {"tipo":"fila","hijos":[
          {"tipo":"entrada","nombre":"nuevo","texto":"que falta"},
          {"tipo":"boton","texto":"Añadir","color":"#38e1ff","accion":"anade","destino":"items","valor":"nuevo"}]},
        {"tipo":"lista","nombre":"items"},
        {"tipo":"boton","texto":"Quitar","color":"#f2555a","accion":"quita","destino":"items"}]},
      {"tipo":"pestana","texto":"Ajustes","hijos":[
        {"tipo":"interruptor","nombre":"noche","texto":"Noche","valor":"si"},
        {"tipo":"casilla","nombre":"avisos","texto":"Avisos"},
        {"tipo":"deslizador","nombre":"brillo","minimo":0,"maximo":100,"valor":"50"}]}]}]}"##;
    Escena::leer_tolerante(j).expect("se lee").0
}

fn el<'a>(es: &'a Escena, que: &str) -> &'a Elemento {
    let suyo = |e: &&Elemento| e.nombre == que || e.texto == que;
    es.elementos
        .iter()
        .find(suyo)
        .unwrap_or_else(|| panic!("{que}"))
}

/// Un clic en el centro de esto, por el mismo camino que la ventana.
fn clic(es: &Escena, est: &mut Estado, e: &Elemento) {
    clic_en(es, est, e.x + e.ancho / 2.0, e.y + e.alto / 2.0);
}

fn clic_en(es: &Escena, est: &mut Estado, x: f32, y: f32) {
    let Some(e) = pulsado(es, est, x, y) else {
        return;
    };
    if e.accion().is_some() {
        est.pulsa(e);
    } else {
        est.toca(e, x, y);
    }
}

#[test]
fn se_escribe_se_anade_se_marca_y_se_quita() {
    let es = compra();
    let mut est = Estado::nueva(&es);
    // Se abre lista para escribir, sin pinchar antes en la caja.
    assert!(est.teclea(&es, Tecleo::Letras("Piñones")));
    let intro = est.boton_de_intro(&es).expect("Intro es «Añadir»").clone();
    assert!(est.pulsa(&intro));
    assert_eq!(est.valor("nuevo"), Some(""), "la caja se vacia para otra");
    assert!(!est.pulsa(&intro), "una linea vacia no se añade");
    est.teclea(&es, Tecleo::Letras("Paz"));
    est.teclea(&es, Tecleo::Atras);
    est.teclea(&es, Tecleo::Letras("n"));
    clic(&es, &mut est, el(&es, "Añadir"));
    let lineas = |est: &Estado| est.lista("items").unwrap().lineas.clone();
    assert_eq!(lineas(&est), ["Piñones", "Pan"]);

    // La primera linea se marca, y «Quitar» se la lleva a ella sola.
    let l = el(&es, "items");
    clic_en(&es, &mut est, l.x + 30.0, l.y + 14.0);
    assert_eq!(est.lista("items").unwrap().hechas, [true, false]);
    clic(&es, &mut est, el(&es, "Quitar"));
    assert_eq!(lineas(&est), ["Pan"]);
}

/// Lo de una pestaña cerrada ni se ve ni se pulsa, aunque este en el mismo
/// sitio que lo de la abierta.
#[test]
fn una_pestana_cerrada_ni_se_ve_ni_se_pulsa() {
    let es = compra();
    let mut est = Estado::nueva(&es);
    let noche = el(&es, "noche").clone();
    assert!(!est.se_ve(&noche));
    clic(&es, &mut est, &noche);
    assert_eq!(est.valor("noche"), Some("si"));

    let tira = el(&es, "p").clone();
    let x = titulos(&tira)[1].1 + 5.0;
    clic_en(&es, &mut est, x, tira.y + 10.0);
    assert_eq!(est.valor("p"), Some("Ajustes"));
    assert!(est.se_ve(&noche));
    clic(&es, &mut est, &noche);
    clic(&es, &mut est, el(&es, "avisos"));
    assert_eq!(est.valor("noche"), Some("no"));
    assert_eq!(est.valor("avisos"), Some("si"));
}

#[test]
fn un_deslizador_va_de_punta_a_punta_y_no_se_sale() {
    let es = compra();
    let d = el(&es, "brillo");
    assert_eq!(d.inicio(), "50");
    let (x0, w) = rail(d);
    assert_eq!(valor_en(d, x0 - 500.0), "0");
    assert_eq!(valor_en(d, x0 + w + 500.0), "100");
    assert_eq!(valor_en(d, x0 + w * 0.254), "25", "de uno en uno");
    let fino = Elemento {
        minimo: 0.0,
        maximo: 1.0,
        ..d.clone()
    };
    assert_eq!(fino.en_su_paso(0.333), "0.33");
}

/// El raton encima y el boton pulsado se ven, y el camino de uno a otro dura
/// lo que dura en WinUI: 83 ms, y no «al cuadro siguiente».
#[test]
fn un_boton_se_enciende_poco_a_poco_y_se_apaga() {
    let es = compra();
    let mut est = Estado::nueva(&es);
    est.anima(&es, 0.0);
    let suyo = |e: &Elemento| e.texto == "Añadir";
    let n = es.elementos.iter().position(suyo).unwrap();
    let b = &es.elementos[n];
    let (x, y) = (b.x + 5.0, b.y + 5.0);
    assert!(est.apunta(&es, Some((x, y))));
    assert!(est.en_marcha());
    assert!(est.anima(&es, 0.02));
    assert!(est.encima(n) > 0.1 && est.encima(n) < 0.9);
    est.anima(&es, 0.04);
    est.anima(&es, 0.04);
    assert_eq!(est.encima(n), 1.0);
    // Quieta no se vuelve a pintar, salvo por el cursor.
    est.anima(&es, 0.001);
    assert!(!est.en_marcha());

    est.aprieta(true);
    est.anima(&es, 0.04);
    assert!(est.apretado(n) > 0.0);
    est.aprieta(false);
    est.apunta(&es, None);
    for _ in 0..4 {
        est.anima(&es, 0.04);
    }
    assert_eq!((est.encima(n), est.apretado(n)), (0.0, 0.0));
}

/// Cada control deja otra imagen con el raton encima.
#[test]
fn con_el_raton_encima_se_ve_distinto() {
    let es = compra();
    let m = crate::medidas::Medidas::new(8);
    let pinta = |est: &Estado| {
        let mut cv = lunarbar::draw::Canvas::try_new(es.ancho as usize, es.alto as usize).unwrap();
        crate::pintor::pintar(&mut cv, &es, &m, est);
        let mut b = vec![0u8; (es.ancho * es.alto * 4) as usize];
        assert!(cv.blit_argb(&mut b));
        b
    };
    // La caja de escribir no: se abre con el cursor dentro, que ya la enciende.
    for que in ["Añadir", "noche", "avisos", "brillo"] {
        let e = el(&es, que);
        let mut est = Estado::nueva(&es);
        if !est.se_ve(e) {
            let tira = el(&es, "p").clone();
            let x = titulos(&tira)[1].1 + 5.0;
            est.toca(&tira, x, tira.y + 5.0);
        }
        est.anima(&es, 1.0);
        let quieto = pinta(&est);
        est.apunta(&es, Some((e.x + 4.0, e.y + e.alto / 2.0)));
        for _ in 0..3 {
            est.anima(&es, 1.0);
        }
        assert!(quieto != pinta(&est), "«{que}» se queda igual");
    }
}

/// La memoria devuelve lo que un control puede enseñar y nada mas: un «quiza»
/// en un interruptor no es ni si ni no.
#[test]
fn la_memoria_no_deja_un_control_en_algo_imposible() {
    let mut est = Estado::nueva(&compra());
    assert!(est.restaura("noche", "no", 0.0));
    assert!(!est.restaura("noche", "quiza", 0.0));
    assert!(!est.restaura("brillo", "900", 0.0));
    assert!(!est.restaura("p", "Otra", 0.0));
    let v = vec![("Pan".to_string(), true)];
    assert!(est.restaura_lista("items", v));
    assert_eq!(est.lista("items").unwrap().hechas, [true]);
}

/// Un modelo que le pone fichero a la lista que llena: el fichero sobra.
#[test]
fn una_lista_que_se_llena_no_lee_ningun_fichero() {
    let j = r##"{"titulo":"c","fondo":"#060b14","frente":"#d6e6f5","ancho":300,"alto":300,"elementos":[
      {"tipo":"columna","hijos":[
        {"tipo":"entrada","nombre":"n","texto":"que"},
        {"tipo":"lista","nombre":"items","de":"shopping_list.txt"},
        {"tipo":"boton","texto":"Releer","color":"#38e1ff","accion":"relee","destino":"items"},
        {"tipo":"boton","texto":"+","color":"#38e1ff","accion":"anade","destino":"compra","valor":"n"}]}]}"##;
    let (es, dicho) = Escena::leer_tolerante(j).unwrap();
    assert_eq!(el(&es, "items").de, "", "{dicho:?}");
    assert_eq!(el(&es, "+").destino, "items", "solo hay una lista");
    assert!(!es.elementos.iter().any(|e| e.texto == "Releer"));
}
