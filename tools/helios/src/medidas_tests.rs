//! The ring and the two /proc readers.

use super::*;

#[test]
fn a_ring_that_is_not_full_yet_returns_only_what_it_has() {
    let mut a = Anillo::new(4);
    assert!(a.is_empty());
    a.push(1.0);
    a.push(2.0);
    // Not [1, 2, 0, 0]: a graph that has just opened must draw two samples,
    // not two samples and a cliff down to zero.
    assert_eq!(a.serie(), vec![1.0, 2.0]);
    assert_eq!(a.len(), 2);
}

#[test]
fn a_full_ring_returns_its_samples_oldest_first() {
    let mut a = Anillo::new(3);
    for v in [1.0, 2.0, 3.0, 4.0, 5.0] {
        a.push(v);
    }
    assert_eq!(a.serie(), vec![3.0, 4.0, 5.0]);
    assert_eq!(a.len(), 3);
}

#[test]
fn a_ring_of_zero_still_holds_one_sample_instead_of_dividing_by_its_length() {
    let mut a = Anillo::new(0);
    a.push(7.0);
    assert_eq!(a.serie(), vec![7.0]);
}

/// The first reading has nothing to compare against. Returning a number there
/// would report the machine's whole uptime average as "now".
#[test]
fn the_first_cpu_reading_is_no_reading() {
    let mut previo = None;
    let primero = cpu_por_ciento(&mut previo);
    if previo.is_none() {
        // No /proc/stat here at all; nothing more to check.
        return;
    }
    assert_eq!(primero, None);
    let segundo = cpu_por_ciento(&mut previo);
    if let Some(v) = segundo {
        assert!((0.0..=100.0).contains(&v), "cpu was {v}");
    }
}

#[test]
fn memory_use_is_a_percentage_or_nothing() {
    if let Some(v) = mem_por_ciento() {
        assert!((0.0..=100.0).contains(&v), "mem was {v}");
    }
}

/// A scene names a measurement; this is what puts the number in. A hole that
/// is not filled would be drawn literally.
#[test]
fn every_hole_a_scene_may_write_gets_filled_in() {
    let m = Medidas::new(8);
    for s in Serie::ALL {
        let con = m.rellena(&format!("x {{{}}} y", s.nombre()));
        assert!(!con.contains('{'), "«{}» was left in «{con}»", s.nombre());
    }
    // Text with no hole is handed straight back.
    assert_eq!(m.rellena("plain"), "plain");
}

#[test]
fn a_measurement_is_written_the_way_it_is_read() {
    let mut m = Medidas::new(8);
    m.cuadro(false);
    // Frames are whole; milliseconds carry the one decimal that says whether a
    // frame made its 16.7 ms.
    assert!(!m.escrito(Serie::Fps).contains('.'));
    assert_eq!(
        m.escrito(Serie::Ms).split('.').nth(1).map(str::len),
        Some(1)
    );
}

#[test]
fn asking_for_more_history_than_there_is_gives_what_there_is() {
    let mut m = Medidas::new(4);
    for _ in 0..3 {
        m.cuadro(false);
    }
    assert_eq!(m.historia(Serie::T, 100).len(), 3);
    assert_eq!(m.historia(Serie::T, 2).len(), 2);
}

/// Time only goes forwards, and the scene's clock starts when the window does.
#[test]
fn the_clock_starts_at_zero_and_only_grows() {
    let m = Medidas::new(2);
    let a = m.t();
    assert!(a < 1.0, "the scene opened at t = {a}");
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert!(m.t() >= a);
}

// ── el maximo y el minimo de la ventana ─────────────────────────────────────

/// His fps meter said «1120 FPS», «Maximo1120» and «Minimo1120»: the model
/// had only `{fps}` to name, so it wrote it three times. Now there are three
/// names and three answers.
#[test]
fn a_series_has_a_highest_and_a_lowest_as_well_as_a_now() {
    let mut m = Medidas::new(16);
    for (t, fps) in [(0.0, 60.0), (1.0, 20.0), (2.0, 120.0), (3.0, 90.0)] {
        m.muestrear(t, 1000.0 / fps, Some(fps), false);
    }
    assert_eq!(m.escrito_de(Serie::Fps, Lectura::Maximo), "120");
    assert_eq!(m.escrito_de(Serie::Fps, Lectura::Minimo), "20");
    assert_eq!(
        m.escrito_de(Serie::Fps, Lectura::Ahora),
        m.escrito(Serie::Fps)
    );
}

/// A ring with room for six hundred samples and two in it must not report a
/// minimum of zero for the five hundred and ninety-eight it has never taken.
#[test]
fn the_lowest_is_over_what_was_measured_and_not_over_the_empty_room() {
    let mut m = Medidas::new(600);
    m.muestrear(0.0, 10.0, Some(100.0), false);
    m.muestrear(1.0, 10.0, Some(100.0), false);
    assert_eq!(m.extremo(Serie::Fps, Lectura::Minimo), 100.0);
}

/// The three names are filled in one pass, and a name that is not a hole is
/// left alone -- `{fps_max}` must not be seen as `{fps}` with a tail.
#[test]
fn the_three_holes_of_a_series_are_told_apart() {
    let mut m = Medidas::new(16);
    m.muestrear(0.0, 10.0, Some(50.0), false);
    m.muestrear(1.0, 10.0, Some(70.0), false);
    let t = m.rellena("{fps} / {fps_max} / {fps_min}");
    let partes: Vec<&str> = t.split(" / ").collect();
    assert_eq!(partes.len(), 3, "«{t}»");
    assert_eq!(partes[1], "70");
    assert_eq!(partes[2], "50");
    assert!(!t.contains('{'), "«{t}»");
}
