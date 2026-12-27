//! Which card Helios draws on, and how it says so.
//!
//! Moebius asked for the scenes to be painted with wgpu. Before anything is
//! drawn there is a question to answer, and it is not a detail: **Vulkan on
//! this machine may be a card or may be the CPU pretending to be one.** The
//! image installs `mesa-vulkan-nouveau` (NVK, which drives his 2060s) and
//! `mesa-vulkan-swrast` (lavapipe, a Vulkan rasteriser that runs on the CPU),
//! and which of the two answers depends on `nvidia.nouveau_uapi` being on the
//! kernel cmdline. Drawing a scene through lavapipe would be slower than
//! drawing it with tiny-skia, which is a CPU rasteriser with nothing in front
//! of it: the same work, one more layer.
//!
//! So the rule here is one line long: **a card, or the CPU painter.** An
//! adapter that is not real hardware is refused and Helios goes on as it was.
//!
//! This module exists only with the `gpu` feature, which the image turns on
//! for `helios` alone. See the comment in `Cargo.toml` for why it cannot be
//! on in a static musl build.

/// What `helios --gpu` reports, and what the window decides with.
pub struct Vistas {
    /// One line per adapter wgpu can see, in the order it offered them.
    pub lineas: Vec<String>,
    /// The one Helios would draw with, already described.
    pub elegido: Option<String>,
    /// Its place in `lineas`, so the caller can ask wgpu for that one.
    pub cual: Option<usize>,
}

/// Which card, when there is more than one.
///
/// Moebius has two 2060 SUPERs, NVK lists both, and **they are not told
/// apart by what they are for**: there is no «compute» card and no «console»
/// card here, and no special case anywhere for either -- that is a standing
/// decision of his and it holds for Helios too. So the choice is a plain
/// one: `HELIOS_TARJETA` is a number, the place of the card in the list
/// `helios --gpu` prints, or any piece of text that has to appear in that
/// line. Unset, the first card is used.
///
/// A number is what works on his machine, because both cards answer with the
/// SAME name: «NVIDIA GeForce RTX 2060 SUPER (NVK TU1xx)», twice.
fn pedida() -> Option<String> {
    std::env::var("HELIOS_TARJETA")
        .ok()
        .filter(|s| !s.is_empty())
}

/// Whether an adapter is the one asked for by `HELIOS_TARJETA`.
///
/// `lugar` is the number `helios --gpu` prints beside it: its place in the
/// whole list of adapters, counted from zero, cards and not-cards alike, so
/// that what is typed is what was read on the screen.
fn es_la_pedida(peticion: &str, lugar: usize, descripcion: &str) -> bool {
    match peticion.trim().parse::<usize>() {
        Ok(n) => n == lugar,
        // Not a number: a piece of the name, the driver or the backend. Case
        // is ignored, because nobody types «NVK TU1xx» twice the same way.
        Err(_) => descripcion
            .to_lowercase()
            .contains(&peticion.trim().to_lowercase()),
    }
}

/// Whether the person has turned the GPU painter off by hand.
///
/// `HELIOS_GPU=0` is the way back to the CPU painter without rebuilding
/// anything, which is what a person wants at the moment a new renderer draws
/// their desktop wrong.
pub fn apagado_a_mano() -> bool {
    matches!(
        std::env::var("HELIOS_GPU").as_deref(),
        Ok("0") | Ok("no") | Ok("off")
    )
}

/// A card Helios is willing to draw on: real hardware, never a CPU adapter.
fn sirve(info: &wgpu::AdapterInfo) -> bool {
    matches!(
        info.device_type,
        wgpu::DeviceType::DiscreteGpu | wgpu::DeviceType::IntegratedGpu
    )
}

/// How an adapter is written for a person reading a log.
///
/// `n` is the number `helios --gpu` prints beside it, which is also what
/// `HELIOS_TARJETA` takes. **It is said everywhere the card is named**: his
/// two 2060 SUPERs answer with the SAME name, so a line without the number
/// cannot tell you which of them is drawing -- and one of the two computes
/// wrong in the SM 26, which makes that an answer he needs.
///
/// wgpu does not hand out the PCI address (Vulkan has it behind
/// `VK_EXT_pci_bus_info` and wgpu's `AdapterInfo` carries only the vendor and
/// device IDs), so the number is what there is. It is the order Vulkan
/// enumerates in, which is the order `vulkaninfo` prints as GPU0, GPU1: card
/// 0 here is the GPU0 of that listing.
pub fn con_numero(n: usize, descripcion: &str) -> String {
    format!("card {n}, {descripcion}")
}

/// The same without the number, for the list that already prints it.
pub fn describe(info: &wgpu::AdapterInfo) -> String {
    let clase = match info.device_type {
        wgpu::DeviceType::DiscreteGpu => "a card",
        wgpu::DeviceType::IntegratedGpu => "an integrated card",
        wgpu::DeviceType::VirtualGpu => "a virtual card",
        wgpu::DeviceType::Cpu => "THE CPU",
        wgpu::DeviceType::Other => "something it cannot name",
    };
    let mut s = format!("«{}», {clase}, through {:?}", info.name, info.backend);
    if !info.driver.is_empty() {
        s.push_str(&format!(" ({}", info.driver));
        if !info.driver_info.is_empty() {
            s.push_str(&format!(" {}", info.driver_info));
        }
        s.push(')');
    }
    s
}

/// Everything wgpu can see here, and which of it Helios would use.
///
/// Enumerating costs a Vulkan instance and nothing else: no device is opened,
/// so this does not take a megabyte of the card that is holding the model.
pub fn mirar() -> Vistas {
    let inst = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
    let mut lineas = Vec::new();
    let mut tarjetas = Vec::new();
    for (i, a) in inst
        .enumerate_adapters(wgpu::Backends::VULKAN)
        .iter()
        .enumerate()
    {
        let info = a.get_info();
        let d = describe(&info);
        if sirve(&info) {
            tarjetas.push((i, d.clone()));
        }
        lineas.push(d);
    }
    let (cual, elegido) = elegir(&tarjetas);
    Vistas {
        lineas,
        elegido,
        cual,
    }
}

/// The choice itself, over the cards and nothing else.
///
/// Apart from `mirar()` so that it can be tested without a card: this is the
/// part that has a decision in it.
fn elegir(tarjetas: &[(usize, String)]) -> (Option<usize>, Option<String>) {
    if apagado_a_mano() {
        return (None, None);
    }
    let elegida = match pedida() {
        // A card asked for and not found is NOT quietly swapped for another:
        // with two cards that answer with the same name, a silent fallback
        // would draw on the other one and look right.
        Some(p) => tarjetas.iter().find(|(i, d)| es_la_pedida(&p, *i, d)),
        None => tarjetas.first(),
    };
    match elegida {
        Some((i, d)) => (Some(*i), Some(con_numero(*i, d))),
        None => (None, None),
    }
}

/// The card to draw on, opened, and how to name it in a log.
///
/// The same choice `helios --gpu` reports, made once more here rather than
/// carried from there: the window is opened by a process that may never have
/// run that command.
pub fn elige_adaptador(inst: &wgpu::Instance) -> Option<(wgpu::Adapter, String)> {
    let todos: Vec<wgpu::Adapter> = inst.enumerate_adapters(wgpu::Backends::VULKAN);
    let tarjetas: Vec<(usize, String)> = todos
        .iter()
        .enumerate()
        .filter(|(_, a)| sirve(&a.get_info()))
        .map(|(i, a)| (i, describe(&a.get_info())))
        .collect();
    let (cual, nombre) = elegir(&tarjetas);
    let (cual, nombre) = (cual?, nombre?);
    let mut todos = todos;
    if cual >= todos.len() {
        return None;
    }
    Some((todos.swap_remove(cual), nombre))
}

/// What `helios --gpu` prints: what there is, and what would be done with it.
pub fn informe() -> String {
    let v = mirar();
    let mut s = String::new();
    if v.lineas.is_empty() {
        s.push_str(
            "wgpu finds no Vulkan adapter at all.\n\
             There is no «libvulkan.so.1» to load, or no driver behind it.\n",
        );
    } else {
        s.push_str("wgpu sees:\n");
        for (i, l) in v.lineas.iter().enumerate() {
            s.push_str(&format!("  {i} - {l}\n"));
        }
    }
    if v.lineas.len() > 1 {
        s.push_str(
            "More than one: «HELIOS_TARJETA» takes the one whose number is\n\
             printed above, or the first line that contains the text given.\n",
        );
    }
    match &v.elegido {
        Some(e) => s.push_str(&format!("Helios would draw on {e}.\n")),
        None if pedida().is_some() => s.push_str(&format!(
            "HELIOS_TARJETA is «{}» and no card here answers to that, so\n\
             Helios draws on the CPU rather than quietly use another one.\n",
            pedida().unwrap_or_default()
        )),
        None if apagado_a_mano() => {
            s.push_str("HELIOS_GPU is off, so Helios draws on the CPU.\n");
        }
        None => s.push_str(
            "None of those is a card, so Helios draws on the CPU, with tiny-skia.\n\
             On Eclipse that usually means the kernel's nouveau uAPI is not on:\n\
             «nvidia.nouveau_uapi» on the cmdline is what puts NVK in front of\n\
             lavapipe. See docs/README-nouveau-uapi.md.\n",
        ),
    }
    s
}

#[cfg(test)]
#[path = "gpu_tests.rs"]
mod tests;
