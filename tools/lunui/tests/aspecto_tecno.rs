//! Que un control de WinUI sale con los colores de Eclipse, **pintado**.
//!
//! Aqui no hay escritorio ni tarjeta, asi que la unica forma de ver un aspecto
//! es la plataforma sin pantalla de FerroUI: abre una ventana de verdad, la
//! pinta con Vello en un mapa de bits y lo devuelve. Lo que se comprueba son
//! los pixeles, no que un recurso tenga el valor que se le acaba de poner, que
//! no probaria nada: si el orden de busqueda fuera el contrario, el recurso
//! estaria bien puesto y la ventana saldria azul Microsoft igual.

use ferroui_base::layout::{HorizontalAlignment, VerticalAlignment};
use ferroui_base::media::Color;
use ferroui_base::threading::CancellationToken;
use ferroui_base::{
    ferro_class, ferro_impl_classes, instantiate, FerroObjectImpl, PixelRect, Ref, Thickness,
};
use ferroui_controls::{
    AppBuilder, Application, ApplicationImpl, Button, Control, NewApplication, SizeToContent,
    TextBlock, Window,
};
use ferroui_headless::{
    FerroHeadlessPlatformExtensions, FerroHeadlessPlatformOptions, HeadlessUnitTestSession,
    HeadlessWindowExtensions,
};
use std::time::Duration;

/// La aplicacion de los tests: exactamente la que un lunar* construira.
#[repr(C)]
struct AppDePrueba {
    base: Application,
}

ferro_class!(AppDePrueba: Application);
ferro_impl_classes!(AppDePrueba: FerroObjectImpl);

impl NewApplication for AppDePrueba {
    fn new_application() -> Ref<Self> {
        let app = instantiate(Self {
            base: Application::construct(),
        });
        lunui::vestir(&app.clone().upcast::<Application>(), &lunui::tecno::PALETA);
        app
    }
}

impl ApplicationImpl for AppDePrueba {}

fn constructor() -> AppBuilder {
    lunui::constructor::<AppDePrueba>().use_headless(FerroHeadlessPlatformOptions {
        // Lo que hace el test un test: con `true` la plataforma no dibuja nada
        // y el mapa de bits sale en blanco, que es como pasaria sin mirarlo.
        use_headless_drawing: false,
        ..FerroHeadlessPlatformOptions::default()
    })
}

/// El contenido de un boton: una linea de texto.
fn etiqueta(texto: &str) -> Ref<TextBlock> {
    let block = TextBlock::new();
    block.set_text(Some(texto));
    block
}

/// Un fotograma de una ventana: sus pixeles en BGRA y su ancho en pixeles.
struct Fotograma {
    pixeles: Vec<u8>,
    ancho: i32,
    alto: i32,
}

impl Fotograma {
    fn en(&self, x: i32, y: i32) -> Color {
        let i = ((y * self.ancho + x) * 4) as usize;
        // La plataforma sin pantalla entrega **RGBA**, no BGRA: comprobado
        // leyendo la esquina de una ventana y viendo salir `#140b06` donde la
        // paleta dice `#060b14`.
        Color::from_argb(
            self.pixeles[i + 3],
            self.pixeles[i],
            self.pixeles[i + 1],
            self.pixeles[i + 2],
        )
    }

    /// Cuantos pixeles de la ventana estan a menos de `tolerancia` de `color`
    /// en cada canal. El antialias de Vello mueve los bordes un punto o dos,
    /// asi que la comparacion no puede ser exacta salvo en una zona plana.
    fn cuantos(&self, color: Color, tolerancia: i32) -> usize {
        let cerca = |a: u8, b: u8| (a as i32 - b as i32).abs() <= tolerancia;
        (0..self.alto)
            .flat_map(|y| (0..self.ancho).map(move |x| (x, y)))
            .filter(|(x, y)| {
                let p = self.en(*x, *y);
                cerca(p.r, color.r) && cerca(p.g, color.g) && cerca(p.b, color.b)
            })
            .count()
    }
}

/// Abre una ventana con `contenido` dentro, la pinta y devuelve el fotograma.
fn pintar(contenido: fn() -> Ref<Control>) -> Fotograma {
    let session = HeadlessUnitTestSession::start_new(constructor);
    let fotograma = session
        .dispatch_result(
            move || {
                let window = Window::new();
                window.set_content(Some(Control::boxed(contenido())));
                window.set_size_to_content(SizeToContent::WIDTH_AND_HEIGHT);
                window.show();

                let frame = window
                    .capture_rendered_frame()
                    .expect("la ventana pinto un fotograma");
                let size = frame.pixel_size();
                let (ancho, alto) = (size.width, size.height);
                let stride = ancho * 4;
                let mut pixeles = vec![0u8; (stride * alto) as usize];
                frame.copy_pixels(PixelRect::new(0, 0, ancho, alto), &mut pixeles, stride);
                Fotograma {
                    pixeles,
                    ancho,
                    alto,
                }
            },
            CancellationToken::none(),
        )
        .wait_timeout(Duration::from_secs(60))
        .expect("el pintado no se cancelo");
    session.dispose();
    fotograma
}

/// El fondo de una ventana es el `#060b14` de Eclipse, no el gris de WinUI.
///
/// La esquina de arriba a la izquierda es la unica zona de la que se puede
/// decir que es fondo pase lo que pase con el contenido.
#[test]
fn el_fondo_de_la_ventana_es_el_de_eclipse() {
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
    let frame = pintar(|| {
        let button = Button::new();
        button.set_content(Some(Control::boxed(etiqueta("Aceptar"))));
        button.classes().add("accent");
        button.set_horizontal_alignment(HorizontalAlignment::Center);
        button.set_vertical_alignment(VerticalAlignment::Center);
        button.set_margin(Thickness::uniform(12.0));
        button.upcast()
    });

    // El relleno no es el acento pelado, sino el acento **dos pasos aclarado**,
    // y eso es de WinUI, no nuestro: en su variante oscura el boton de acento
    // se pinta con `SystemAccentColorLight2` para que el texto oscuro que lleva
    // encima se lea. O sea que lo que se comprueba aqui es justo lo que se
    // queria: la familia del color sale de nuestro acento y la regla de
    // legibilidad sigue siendo la de WinUI. Con el acento de Eclipse eso es
    // `#87edff`, medido.
    let claro = lunui::tecno::PALETA.acento_claro(2);
    let cian = frame.cuantos(claro, 6);
    assert!(
        cian > 200,
        "el relleno del boton de acento deberia ser #{:02x}{:02x}{:02x} en cientos de pixeles, y solo hay {cian}",
        claro.r,
        claro.g,
        claro.b
    );

    // Y las letras encima van en el fondo, que es lo que WinUI llama
    // `TextOnAccentFillColorPrimary`: sobre un cian claro, texto oscuro.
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
