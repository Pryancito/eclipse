//! El panel anclado, probado contra un compositor **de verdad**.
//!
//! Aqui no hay escritorio, pero si se puede levantar **sway sin pantalla**
//! (`WLR_BACKENDS=headless`), y sway sirve `zwlr_layer_shell_v1` -- es de donde
//! sale el protocolo. O sea que lo que estos tests comprueban no es que
//! nuestras llamadas esten bien escritas, sino que **un compositor las acepta**:
//! que ancla, que contesta con una medida, y que se le puede entregar un buffer
//! de memoria compartida sin que nos eche.
//!
//! Un simulacro de servidor no probaria eso: lo que se queria saber es
//! precisamente que dice el compositor que todos los demas copian.

mod comun;

use comun::Sway;
use lunui::plataforma::Borde;

/// Una barra de arriba mide el ancho de la pantalla y el grosor que pidio.
#[test]
fn el_panel_de_arriba_lo_configura_el_compositor() {
    let Some(sway) = Sway::levantar(1) else {
        return;
    };

    let panel = sway.panel(Borde::Arriba, 32).expect("sway acepta el panel");
    let (ancho, alto) = panel.medida();

    assert_eq!(
        alto, 32,
        "el grosor lo pedimos nosotros y el compositor lo respeta"
    );
    assert_eq!(
        ancho, 1920,
        "el ancho lo pone la pantalla, que en la configuracion de sway es 1920"
    );
    assert!(!panel.cerrado());
}

/// Una barra lateral es al reves: el alto lo pone la pantalla.
#[test]
fn el_panel_lateral_se_estira_a_lo_alto() {
    let Some(sway) = Sway::levantar(2) else {
        return;
    };

    let panel = sway
        .panel(Borde::Izquierda, 48)
        .expect("sway acepta el panel");
    let (ancho, alto) = panel.medida();

    assert_eq!(ancho, 48);
    assert_eq!(alto, 1080);
}

/// Y se le puede entregar un fotograma: el compositor acepta el buffer y no
/// nos echa.
///
/// Que el panel siga vivo despues de un bombeo es la prueba: un buffer con el
/// tamaño, el paso o el formato mal puestos es un error de protocolo, y un
/// error de protocolo en Wayland **cierra la conexion** -- el siguiente bombeo
/// contestaria `SinCompositor`.
#[test]
fn el_compositor_acepta_el_fotograma() {
    let Some(sway) = Sway::levantar(3) else {
        return;
    };

    let mut panel = sway.panel(Borde::Arriba, 32).expect("sway acepta el panel");
    let fondo = lunui::tecno::PALETA.fondo;

    panel
        .pintar(|lienzo, ancho, alto| {
            assert_eq!(lienzo.len(), (ancho * alto * 4) as usize);
            // BGRA premultiplicado, que es lo que `wl_shm` llama Argb8888.
            for pixel in lienzo.as_chunks_mut::<4>().0 {
                *pixel = [fondo.b, fondo.g, fondo.r, 0xff];
            }
        })
        .expect("el compositor acepta el buffer");

    panel
        .bombear(false)
        .expect("la conexion sigue viva despues de presentar");
    assert!(!panel.cerrado());

    // Y un segundo fotograma, que es donde se veria que el pool no se reusa
    // bien: el primero siempre sale.
    panel
        .pintar(|lienzo, _, _| lienzo.fill(0))
        .expect("el segundo fotograma");
    panel
        .bombear(false)
        .expect("la conexion sigue viva despues del segundo");
}

/// Lo que se pinta llega al panel: la superficie recoge el fotograma de **otro
/// hilo** y el techo se lo entrega al compositor.
///
/// Es el camino entero de la tanda, menos FerroUI: el que pinta en Vello puede
/// ser el hilo de render, y lo que no puede es tocar el `wl_surface` ni el pool
/// de memoria compartida, que son del hilo de la interfaz. Aqui se comprueba
/// justo esa costura, con un hilo de verdad.
#[test]
fn el_fotograma_de_otro_hilo_llega_al_compositor() {
    let Some(sway) = Sway::levantar(4) else {
        return;
    };

    let panel = sway.panel(Borde::Arriba, 32).expect("sway acepta el panel");
    let (ancho, alto) = panel.medida();
    let techo = lunui::techo::Techo::new(panel, None);

    // Nada que entregar todavia.
    assert!(!techo.presentar().expect("sin fotograma no es un fallo"));

    // El fotograma lo pinta otro hilo, como hara el de render de FerroUI.
    let superficie: std::sync::Arc<dyn ferroui_base::platform::surfaces::IPlatformRenderSurface> =
        techo.superficie().clone();
    let fondo = lunui::tecno::PALETA.fondo;
    std::thread::spawn(move || {
        use ferroui_base::platform::RenderTargetSceneInfo;
        use ferroui_base::rendering::composition::CompositionTransparencyLevel;
        let objetivo = superficie
            .as_framebuffer_surface()
            .expect("es de framebuffer")
            .create_framebuffer_render_target();
        let escena = RenderTargetSceneInfo::new(
            ferroui_base::PixelSize::new(ancho as i32, alto as i32),
            1.0,
            CompositionTransparencyLevel::default(),
        );
        let (bloque, _) = objetivo.lock(&escena);
        bloque.with_data(&mut |datos| {
            for pixel in datos.as_chunks_mut::<4>().0 {
                *pixel = [fondo.b, fondo.g, fondo.r, 0xff];
            }
        });
        bloque.dispose();
        objetivo.dispose();
    })
    .join()
    .expect("el hilo que pinta termina");

    assert!(
        techo.superficie().hay_fotograma(),
        "la superficie se quedo el fotograma"
    );
    assert!(techo
        .presentar()
        .expect("el compositor acepta el fotograma"));
    // Y una vez entregado ya no esta: presentar dos veces no presenta dos
    // veces el mismo.
    assert!(!techo.superficie().hay_fotograma());
    assert!(!techo.presentar().expect("la segunda no entrega nada"));

    techo
        .panel()
        .borrow_mut()
        .bombear(false)
        .expect("la conexion sigue viva");
}

/// El techo cuenta en pixeles **logicos**, que es en los que piensa FerroUI.
#[test]
fn el_techo_cuenta_en_pixeles_logicos() {
    use ferroui_controls::platform::ITopLevelImpl;

    let Some(sway) = Sway::levantar(5) else {
        return;
    };

    let panel = sway.panel(Borde::Arriba, 32).expect("sway acepta el panel");
    let escala = f64::from(panel.escala());
    let techo = lunui::techo::Techo::new(panel, None);

    let medida = techo.client_size();
    assert_eq!(medida.width, 1920.0 / escala);
    assert_eq!(medida.height, 32.0 / escala);
    assert_eq!(techo.render_scaling(), escala);
    assert_eq!(techo.desktop_scaling(), escala);

    // Un punto de la pantalla se convierte dividiendo por la escala, no
    // restando una posicion: en Wayland un cliente **no sabe donde esta**.
    let cliente = techo.point_to_client(ferroui_base::PixelPoint::new(40, 8));
    assert_eq!(cliente.x, 40.0 / escala);
    assert_eq!(cliente.y, 8.0 / escala);
}
