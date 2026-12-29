//! Que un control de WinUI sale con los colores de **Eclipse**, pintado.
//!
//! El arnes esta en `comun::aspecto`, que es quien abre la ventana sin pantalla
//! y lee sus pixeles.

mod comun;

use comun::aspecto::{etiqueta, pintar, vestir_con};
use ferroui_base::layout::{HorizontalAlignment, VerticalAlignment};
use ferroui_base::Thickness;
use ferroui_controls::{Button, Control};

/// Antes de nada, la paleta de este binario.
fn tecno() {
    vestir_con(lunui::tecno::PALETA);
}

/// El fondo de una ventana es el `#060b14` de Eclipse, no el gris de WinUI.
///
/// La esquina de arriba a la izquierda es la unica zona de la que se puede
/// decir que es fondo pase lo que pase con el contenido.
#[test]
fn el_fondo_de_la_ventana_es_el_de_eclipse() {
    tecno();
    let frame = pintar(|| {
        let button = Button::new();
        button.set_content(Some(Control::boxed(etiqueta("Aceptar"))));
        button.set_margin(Thickness::uniform(12.0));
        button.upcast()
    });

    let esquina = frame.en(1, 1);
    assert_eq!(
        (esquina.r, esquina.g, esquina.b),
        (
            lunui::tecno::FONDO.r,
            lunui::tecno::FONDO.g,
            lunui::tecno::FONDO.b
        ),
        "la esquina de la ventana deberia ser el fondo tecno #060b14, y es #{:02x}{:02x}{:02x}",
        esquina.r,
        esquina.g,
        esquina.b
    );
}

/// Un boton de acento sale **cian**, que es la prueba de que la paleta llega a
/// las plantillas de WinUI y no solo al diccionario.
///
/// `.accent` es la clase de estilo que el tema WinUI de FerroUI define para el
/// boton de acento; su relleno es `AccentFillColorDefault`, uno de los
/// recursos que reescribe `tecno`.
#[test]
fn un_boton_de_acento_sale_cian() {
    tecno();
    let frame = pintar(|| {
        let button = Button::new();
        button.set_content(Some(Control::boxed(etiqueta("Aceptar"))));
        button.classes().add("accent");
        button.set_horizontal_alignment(HorizontalAlignment::Center);
        button.set_vertical_alignment(VerticalAlignment::Center);
        button.set_margin(Thickness::uniform(12.0));
        button.upcast()
    });

    // El acento, **pelado**: `#38e1ff`, el de la paleta, sin aclarar.
    //
    // Antes de la tabla de alias esto salia `#87edff`, el acento dos pasos
    // aclarado, porque `AccentButtonBackground` se quedaba con el
    // `SystemAccentColorLight2` del tema en vez de con nuestro
    // `AccentFillColorDefault`. Ahora llega el que pusimos nosotros, y el
    // boton de acento de Eclipse es el cian de Eclipse.
    let cian = frame.cuantos(lunui::tecno::PALETA.acento, 4);
    assert!(
        cian > 200,
        "el relleno del boton de acento deberia ser el cian #38e1ff en cientos de pixeles, y solo hay {cian}"
    );

    // Y las letras encima van en el fondo, que es lo que WinUI llama
    // `TextOnAccentFillColorPrimary`: sobre el cian, texto oscuro.
    let oscuro = frame.cuantos(lunui::tecno::FONDO, 6);
    assert!(
        oscuro > 0,
        "no hay ni un pixel del fondo tecno en la ventana"
    );
}

/// Las letras se pintan, que es lo que prueba que el moldeador de rustybuzz
/// esta en su sitio.
///
/// Sin moldeador la ventana no sale en blanco: el programa **se cae** con
/// «Unable to locate ITextShaperImpl» en cuanto hay un caracter que poner, asi
/// que este test se gana ya con no entrar en panico. Lo que mira ademas es que
/// el texto este del color del tema: con `AcentuaciOn` entran acentos y
/// mayusculas, que es donde un moldeado mal numerado se nota.
#[test]
fn el_texto_se_pinta_con_el_color_del_tema() {
    tecno();
    let frame = pintar(|| {
        let block = etiqueta("AcentuaciOn");
        block.set_margin(Thickness::uniform(8.0));
        block.upcast()
    });

    let texto = frame.cuantos(lunui::tecno::TEXTO, 10);
    assert!(
        texto > 20,
        "las letras deberian salir en #e6f1ff, y solo hay {texto} pixeles de ese color"
    );

    // Y el texto ocupa ancho: una ventana ajustada a su contenido con once
    // letras de DejaVu Sans Mono no puede medir lo que mediria vacia. Si el
    // moldeador devolviera avances cero, esto es lo que lo cazaria.
    assert!(
        frame.ancho > 60,
        "la ventana se ajusto a {} px de ancho, o sea que las letras no avanzan",
        frame.ancho
    );
}

/// Un boton **normal** sale con la placa de Eclipse y su texto con el de
/// Eclipse.
///
/// Este es el test que faltaba, y el que destapo el fallo que tenia la primera
/// tanda. Las plantillas de WinUI no nombran los colores comunes del
/// diccionario: nombran **una clave por control** (`ButtonBackground`,
/// `ButtonForeground`...), y esa clave se resuelve con `StaticResource`
/// **dentro del tema**, asi que reescribir solo `ControlFillColorDefaultBrush`
/// no llegaba. El boton salia `#151a22` -- el gris translucido de Microsoft
/// sobre nuestro fondo -- y su texto blanco. Lo tapaba que el unico boton
/// probado era el de acento, que pasa por el acento y ese si se reescribe.
///
/// Lo arregla la tabla de `tema_alias.rs`, sacada del propio tema.
#[test]
fn un_boton_normal_sale_con_la_placa_y_el_texto_del_tema() {
    tecno();
    let frame = pintar(|| {
        let button = Button::new();
        button.set_content(Some(Control::boxed(etiqueta("Aceptar"))));
        button.set_margin(Thickness::uniform(12.0));
        button.upcast()
    });

    let placa = frame.cuantos(lunui::tecno::PALETA.placa, 2);
    assert!(
        placa > 500,
        "el relleno del boton deberia ser la placa #0a1423, y solo hay {placa} pixeles"
    );

    let texto = frame.cuantos(lunui::tecno::PALETA.texto, 2);
    assert!(
        texto > 10,
        "las letras del boton deberian ser #e6f1ff, y solo hay {texto} pixeles"
    );

    // Y ni rastro del gris de WinUI, que es como se veia el fallo.
    let gris = frame.cuantos(ferroui_base::media::Color::from_rgb(0x15, 0x1a, 0x22), 2);
    assert_eq!(
        gris, 0,
        "hay {gris} pixeles del gris translucido de WinUI sobre el fondo"
    );
}

/// Cada alias de la tabla apunta a un color que la paleta tiene.
///
/// Es el test que avisa **al subir `ferroui-themes-winui` de version**: si el
/// tema mueve un alias a un color que no reescribimos, ese control vuelve al
/// gris sin que nada se queje. Un alias colgando no rompe el programa, solo el
/// aspecto, que es justo la clase de fallo que nadie ve hasta que lo ve
/// Moebius en su pantalla.
#[test]
fn cada_alias_apunta_a_un_color_de_la_paleta() {
    let sueltos = lunui::tema::alias_sin_destino();
    assert!(
        sueltos.is_empty(),
        "estos alias apuntan a colores que la paleta ya no tiene: {sueltos:?}"
    );
}
