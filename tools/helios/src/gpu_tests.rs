//! What can be checked about the card here: everything but the card.
//!
//! This container has no GPU and no Vulkan loader, so `mirar()` finds nothing
//! and that is not a failure to assert on. What IS checkable, and what the
//! last five batches say matters, is the rule itself: **a CPU adapter is not
//! a card**. That decision is `sirve()` and a pure function of an
//! `AdapterInfo`, so it is tested as one, device type by device type.

use super::*;

/// A window is a texture, and the size asked for is the CARD's: with wgpu's
/// own floor of 2048, a window maximised on a 2560 monitor closed itself.
#[test]
fn una_ventana_puede_ser_tan_grande_como_diga_la_tarjeta() {
    let suyos = wgpu::Limits {
        max_texture_dimension_2d: 32768,
        ..wgpu::Limits::default()
    };
    assert_eq!(
        crate::tarjeta::limites(suyos).max_texture_dimension_2d,
        32768
    );
}

/// `HELIOS_GPU` is process-wide, so the tests that write it take turns.
static UNO_A_LA_VEZ: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn info(t: wgpu::DeviceType, nombre: &str) -> wgpu::AdapterInfo {
    // Field by field: `AdapterInfo` has no `Default`, and asking wgpu for a
    // real one needs a card this container does not have.
    wgpu::AdapterInfo {
        name: nombre.to_string(),
        vendor: 0,
        device: 0,
        device_type: t,
        driver: String::new(),
        driver_info: String::new(),
        backend: wgpu::Backend::Vulkan,
    }
}

#[test]
fn a_card_is_drawn_on_and_the_cpu_pretending_to_be_one_is_not() {
    assert!(sirve(&info(
        wgpu::DeviceType::DiscreteGpu,
        "RTX 2060 SUPER"
    )));
    assert!(sirve(&info(wgpu::DeviceType::IntegratedGpu, "iris")));
    // lavapipe. Drawing through it is tiny-skia with a Vulkan driver in the
    // way: the same CPU doing the same work, one layer later.
    assert!(!sirve(&info(wgpu::DeviceType::Cpu, "llvmpipe")));
    assert!(!sirve(&info(wgpu::DeviceType::Other, "?")));
    // A virtual card is a card someone else is deciding about: refused here
    // on purpose, because Eclipse runs on metal and a VirtualGpu in this
    // image would mean something unexpected is answering.
    assert!(!sirve(&info(wgpu::DeviceType::VirtualGpu, "virtio")));
}

#[test]
fn the_name_of_the_card_and_what_it_is_both_reach_the_person() {
    let d = describe(&info(wgpu::DeviceType::DiscreteGpu, "RTX 2060 SUPER"));
    assert!(d.contains("RTX 2060 SUPER"), "{d}");
    assert!(d.contains("a card"), "{d}");
    // The CPU one has to be unmissable: it is the case where the answer to
    // «is wgpu faster» is no.
    let c = describe(&info(wgpu::DeviceType::Cpu, "llvmpipe"));
    assert!(c.contains("THE CPU"), "{c}");
}

#[test]
fn the_driver_is_named_when_there_is_one_and_not_invented_when_there_is_not() {
    let mut i = info(wgpu::DeviceType::DiscreteGpu, "c");
    assert!(!describe(&i).contains('('), "{}", describe(&i));
    i.driver = "NVK".into();
    i.driver_info = "Mesa 25.0".into();
    let d = describe(&i);
    assert!(d.contains("(NVK Mesa 25.0)"), "{d}");
}

#[test]
fn helios_gpu_turns_the_card_off_by_hand() {
    let _g = UNO_A_LA_VEZ.lock().unwrap_or_else(|e| e.into_inner());
    for v in ["0", "no", "off"] {
        std::env::set_var("HELIOS_GPU", v);
        assert!(apagado_a_mano(), "«{v}» should turn it off");
    }
    for v in ["1", "si", "yes", ""] {
        std::env::set_var("HELIOS_GPU", v);
        assert!(!apagado_a_mano(), "«{v}» should not turn it off");
    }
    std::env::remove_var("HELIOS_GPU");
    assert!(!apagado_a_mano());
}

#[test]
fn with_the_card_off_by_hand_nothing_is_chosen_however_many_cards_there_are() {
    let _g = UNO_A_LA_VEZ.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HELIOS_GPU", "0");
    assert!(mirar().elegido.is_none());
    std::env::remove_var("HELIOS_GPU");
}

#[test]
fn the_report_always_says_what_is_drawn_with() {
    let _g = UNO_A_LA_VEZ.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("HELIOS_GPU");
    let s = informe();
    // Whatever this machine turns out to have, the person is never left
    // without the one line they asked for.
    assert!(
        s.contains("would draw on") || s.contains("draws on the CPU"),
        "{s}"
    );
}

/// The two cards of the machine this is for, as `vulkaninfo` lists them:
/// the SAME name twice, which is why a number has to work.
fn dos_tarjetas() -> Vec<(usize, String)> {
    vec![
        (
            0,
            describe(&info(
                wgpu::DeviceType::DiscreteGpu,
                "RTX 2060 SUPER (NVK TU1xx)",
            )),
        ),
        (
            1,
            describe(&info(
                wgpu::DeviceType::DiscreteGpu,
                "RTX 2060 SUPER (NVK TU1xx)",
            )),
        ),
    ]
}

#[test]
fn with_two_cards_of_the_same_name_the_number_is_what_picks_one() {
    let _g = UNO_A_LA_VEZ.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("HELIOS_GPU");
    let t = dos_tarjetas();
    std::env::remove_var("HELIOS_TARJETA");
    assert_eq!(elegir(&t).0, Some(0), "unset is the first one");
    std::env::set_var("HELIOS_TARJETA", "1");
    assert_eq!(elegir(&t).0, Some(1));
    std::env::set_var("HELIOS_TARJETA", " 0 ");
    assert_eq!(elegir(&t).0, Some(0), "spaces around the number");
    std::env::remove_var("HELIOS_TARJETA");
}

#[test]
fn a_card_asked_for_that_is_not_here_is_never_swapped_for_another() {
    // The point of the rule: one of his cards computes wrong in SM 26, so
    // «the other one» is a real answer and drawing on it by accident would
    // look exactly like drawing on the one asked for.
    let _g = UNO_A_LA_VEZ.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("HELIOS_GPU");
    std::env::set_var("HELIOS_TARJETA", "7");
    assert_eq!(elegir(&dos_tarjetas()), (None, None));
    std::env::set_var("HELIOS_TARJETA", "radeon");
    assert_eq!(elegir(&dos_tarjetas()), (None, None));
    std::env::remove_var("HELIOS_TARJETA");
}

#[test]
fn a_piece_of_the_name_picks_a_card_too_whatever_the_case() {
    let _g = UNO_A_LA_VEZ.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("HELIOS_GPU");
    let mut t = dos_tarjetas();
    t[1].1 = describe(&info(wgpu::DeviceType::IntegratedGpu, "Intel Iris"));
    std::env::set_var("HELIOS_TARJETA", "iris");
    assert_eq!(elegir(&t).0, Some(1));
    std::env::set_var("HELIOS_TARJETA", "NVK");
    assert_eq!(elegir(&t).0, Some(0));
    std::env::remove_var("HELIOS_TARJETA");
}

#[test]
fn the_number_is_the_one_printed_beside_the_adapter_not_its_place_among_cards() {
    // When a CPU adapter is listed first, the card above is still «1»: what
    // the person types is what they read on the screen.
    let _g = UNO_A_LA_VEZ.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("HELIOS_GPU");
    let t = vec![(1, describe(&info(wgpu::DeviceType::DiscreteGpu, "c")))];
    std::env::set_var("HELIOS_TARJETA", "1");
    assert_eq!(elegir(&t).0, Some(1));
    std::env::set_var("HELIOS_TARJETA", "0");
    assert_eq!(elegir(&t).0, None, "0 is the CPU one, which is not a card");
    std::env::remove_var("HELIOS_TARJETA");
}

#[test]
fn the_hand_switch_beats_the_card_asked_for() {
    let _g = UNO_A_LA_VEZ.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("HELIOS_GPU", "0");
    std::env::set_var("HELIOS_TARJETA", "0");
    assert_eq!(elegir(&dos_tarjetas()), (None, None));
    std::env::remove_var("HELIOS_GPU");
    std::env::remove_var("HELIOS_TARJETA");
}

#[test]
fn the_card_chosen_is_named_with_its_number() {
    // Both of his cards answer «NVIDIA GeForce RTX 2060 SUPER (NVK TU1xx)»,
    // so the number is the only thing in that line that says WHICH.
    let _g = UNO_A_LA_VEZ.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("HELIOS_GPU");
    std::env::set_var("HELIOS_TARJETA", "1");
    let (cual, nombre) = elegir(&dos_tarjetas());
    assert_eq!(cual, Some(1));
    assert!(nombre.unwrap().starts_with("card 1, "));
    std::env::remove_var("HELIOS_TARJETA");
    let (_, por_defecto) = elegir(&dos_tarjetas());
    assert!(por_defecto.unwrap().starts_with("card 0, "));
}

/// A card that is there can still refuse to open: on 27-dic his card 0
/// answered «Not enough memory left.» on a machine where it had been painting
/// hours earlier. **Helios still does not move to the other one.** His two
/// 2060 SUPERs are not interchangeable -- one computes wrong in the SM 26 --
/// so a refusal with nothing asked for is the CPU painter and a message that
/// names the other card, never a silent swap.
#[test]
fn una_tarjeta_que_rechaza_no_se_cambia_por_la_otra() {
    let _g = UNO_A_LA_VEZ.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("HELIOS_GPU");
    std::env::remove_var("HELIOS_TARJETA");
    let orden = orden_a_probar(&dos_tarjetas());
    assert_eq!(orden.len(), 1, "the second card was a candidate: {orden:?}");
    assert_eq!(orden[0].0, 0);
    // It carries its number, which is the only thing that tells his two
    // identically named 2060 SUPERs apart.
    assert!(orden[0].1.starts_with("card 0,"), "{:?}", orden[0].1);
}

/// And the rule that does NOT move: a card asked for by name or number is
/// the only candidate, refusing or not. A silent swap would draw on the
/// other 2060 -- the one that computes wrong in the SM 26 -- and look right.
#[test]
fn una_tarjeta_pedida_es_la_unica_candidata_aunque_rechace() {
    let _g = UNO_A_LA_VEZ.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("HELIOS_GPU");
    std::env::set_var("HELIOS_TARJETA", "1");
    let orden = orden_a_probar(&dos_tarjetas());
    assert_eq!(orden.len(), 1, "{orden:?}");
    assert_eq!(orden[0].0, 1);
    // Asked for and not here: nothing to try, never the other one.
    std::env::set_var("HELIOS_TARJETA", "7");
    assert!(orden_a_probar(&dos_tarjetas()).is_empty());
    std::env::remove_var("HELIOS_TARJETA");
}

/// Off by hand is off: no candidate, however many cards there are.
#[test]
fn apagada_a_mano_no_se_prueba_ninguna() {
    let _g = UNO_A_LA_VEZ.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("HELIOS_TARJETA");
    std::env::set_var("HELIOS_GPU", "0");
    assert!(orden_a_probar(&dos_tarjetas()).is_empty());
    std::env::remove_var("HELIOS_GPU");
}
