//! Las dos medidas que solo lee **Corona**: la carga de cada hilo de la CPU y
//! la de cada tarjeta grafica.
//!
//! Van aparte de [`super::lecturas`] porque aquella columna es de `tecno` y
//! sus claves (`LUNARBG_LECTURA_*`) dicen que filas se ven; esto no es una
//! fila, es lo que mueve el dibujo. Las mismas reglas, eso si: **datos reales
//! y ninguno inventado** (lo que no se puede leer sale vacio, y vacio no se
//! pinta) y una lectura por segundo como mucho.

use std::io::BufRead;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// `(ocupado, total)` en jiffies de cada linea `cpuN` de `/proc/stat`, en
/// orden. La linea `cpu` a secas (el agregado) no cuenta.
pub fn hilos_de(texto: &str) -> Vec<(u64, u64)> {
    texto
        .lines()
        .filter(|l| l.starts_with("cpu") && l.as_bytes().get(3).is_some_and(u8::is_ascii_digit))
        .filter_map(|l| {
            let v: Vec<u64> = l
                .split_whitespace()
                .skip(1)
                .filter_map(|x| x.parse().ok())
                .collect();
            if v.len() < 4 {
                return None;
            }
            let total: u64 = v.iter().sum();
            // idle e iowait son la cuarta y la quinta columna.
            let libre = v[3] + v.get(4).copied().unwrap_or(0);
            Some((total.saturating_sub(libre), total))
        })
        .collect()
}

/// La fraccion ocupada de cada hilo entre dos lecturas. Si cambia el numero de
/// hilos (uno que se apaga), la anterior no vale y se cuenta desde el arranque.
pub fn fracciones(antes: &[(u64, u64)], ahora: &[(u64, u64)]) -> Vec<f32> {
    let mismo = antes.len() == ahora.len();
    ahora
        .iter()
        .enumerate()
        .map(|(i, &(b, t))| {
            let (b0, t0) = if mismo { antes[i] } else { (0, 0) };
            let (db, dt) = (b.saturating_sub(b0), t.saturating_sub(t0));
            if dt == 0 {
                0.0
            } else {
                (db as f32 / dt as f32).clamp(0.0, 1.0)
            }
        })
        .collect()
}

struct Hilos {
    t: i64,
    jiffies: Vec<(u64, u64)>,
    antes: Vec<f32>,
    ahora: Vec<f32>,
}

/// La carga de cada hilo en la lectura anterior y en la ultima, para que el
/// dibujo pase de una a otra a lo largo del segundo en vez de saltar. Vacio si
/// no hay `/proc/stat` o no tiene lineas `cpuN`.
pub fn hilos(t: i64) -> (Vec<f32>, Vec<f32>) {
    static H: OnceLock<Mutex<Hilos>> = OnceLock::new();
    let h = H.get_or_init(|| {
        Mutex::new(Hilos {
            t: i64::MIN,
            jiffies: Vec::new(),
            antes: Vec::new(),
            ahora: Vec::new(),
        })
    });
    let mut h = h.lock().unwrap_or_else(|p| p.into_inner());
    if h.t != t {
        h.t = t;
        let nuevos = std::fs::read_to_string("/proc/stat")
            .map(|s| hilos_de(&s))
            .unwrap_or_default();
        let f = fracciones(&h.jiffies, &nuevos);
        // La primera vez no hay de donde venir: se parte de la misma lectura.
        h.antes = if h.ahora.len() == f.len() {
            std::mem::take(&mut h.ahora)
        } else {
            f.clone()
        };
        h.ahora = f;
        h.jiffies = nuevos;
    }
    (h.antes.clone(), h.ahora.clone())
}

/// Una linea de `nvidia-smi --query-gpu=index,utilization.gpu
/// --format=csv,noheader,nounits`: `(indice, fraccion)`. `[N/A]` y lo que no
/// sea un numero es «no se».
pub fn gpu_de(linea: &str) -> Option<(usize, f32)> {
    let (i, u) = linea.split_once(',')?;
    let i = i.trim().parse().ok()?;
    let u: f32 = u.trim().parse().ok()?;
    Some((i, (u / 100.0).clamp(0.0, 1.0)))
}

/// Cuanto vale una lectura de GPU: si `nvidia-smi` se calla mas que esto (se
/// colgo, o lo mataron), las tarjetas dejan de pintarse.
const CADUCA: Duration = Duration::from_secs(5);

struct Gpus {
    uso: Vec<Option<f32>>,
    cuando: Option<Instant>,
}

fn gpus_estado() -> &'static Mutex<Gpus> {
    static G: OnceLock<Mutex<Gpus>> = OnceLock::new();
    G.get_or_init(|| {
        arrancar_nvidia_smi();
        Mutex::new(Gpus {
            uso: Vec::new(),
            cuando: None,
        })
    })
}

/// La carga de cada tarjeta, por indice. Vacio sin NVIDIA o sin `nvidia-smi`.
///
/// Se lee con **un solo** `nvidia-smi` que no se cierra (`-lms 1000`): una
/// linea por tarjeta cada segundo por su tuberia. Lanzar uno cada segundo
/// costaria mas que todo el fondo, que es justo lo que no puede pasar. Si no
/// esta o se muere, no se relanza: el fondo sigue sin las tarjetas.
pub fn gpus() -> Vec<f32> {
    let g = gpus_estado().lock().unwrap_or_else(|p| p.into_inner());
    match g.cuando {
        Some(t) if t.elapsed() < CADUCA => g.uso.iter().map_while(|u| *u).collect(),
        _ => Vec::new(),
    }
}

fn arrancar_nvidia_smi() {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new("nvidia-smi");
    cmd.args([
        "--query-gpu=index,utilization.gpu",
        "--format=csv,noheader,nounits",
        "-lms",
        "1000",
    ])
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null());
    // SAFETY: `prctl` es async-signal-safe y no toca memoria del padre. Hace
    // que `nvidia-smi` muera con `lunarbg`: sin esto, cada reinicio del fondo
    // dejaria otro muestreando para nadie.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let Ok(mut hijo) = cmd.spawn() else {
        return;
    };
    let Some(salida) = hijo.stdout.take() else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("corona-gpu".into())
        .spawn(move || {
            for linea in std::io::BufReader::new(salida).lines() {
                let Ok(linea) = linea else { break };
                let Some((i, u)) = gpu_de(&linea) else {
                    continue;
                };
                // Mas de 16 tarjetas es una linea rota, no una maquina.
                if i >= 16 {
                    continue;
                }
                let mut g = gpus_estado().lock().unwrap_or_else(|p| p.into_inner());
                if g.uso.len() <= i {
                    g.uso.resize(i + 1, None);
                }
                g.uso[i] = Some(u);
                g.cuando = Some(Instant::now());
            }
            let _ = hijo.wait();
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cada_hilo_sale_de_su_linea_y_el_agregado_no_cuenta() {
        let stat = "cpu  10 0 10 80 0 0 0 0 0 0\n\
                    cpu0 5 0 5 40 0 0 0 0 0 0\n\
                    cpu1 0 0 0 50 0 0 0 0 0 0\n\
                    intr 1 2 3\n";
        assert_eq!(hilos_de(stat), vec![(10, 50), (0, 50)]);
        assert!(hilos_de("intr 1 2\n").is_empty());
    }

    #[test]
    fn la_fraccion_es_la_del_intervalo_y_un_cambio_de_hilos_la_reinicia() {
        let a = [(10, 100), (0, 100)];
        let b = [(60, 200), (100, 200)];
        assert_eq!(fracciones(&a, &b), vec![0.5, 1.0]);
        // Un contador que no avanza no divide por cero.
        assert_eq!(fracciones(&b, &b), vec![0.0, 0.0]);
        // Otro numero de hilos: desde el arranque.
        assert_eq!(fracciones(&a[..1], &b), vec![0.3, 0.5]);
    }

    #[test]
    fn una_linea_de_nvidia_smi_se_lee_y_la_basura_no() {
        assert_eq!(gpu_de("0, 73"), Some((0, 0.73)));
        assert_eq!(gpu_de("1, 100"), Some((1, 1.0)));
        assert_eq!(gpu_de("0, [N/A]"), None);
        assert_eq!(gpu_de("Failed to initialize NVML"), None);
    }
}
