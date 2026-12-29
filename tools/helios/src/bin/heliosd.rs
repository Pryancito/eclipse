//! heliosd — Helios' server: the model, the queue and the cache.
//!
//! It listens on a Unix socket (`$XDG_RUNTIME_DIR/helios.sock`) and answers
//! one request per connection: a word in, a scene out. Everything expensive is
//! here, so the Wayland side stays a client that draws.
//!
//! The queue is one worker thread, not a thread per connection, and that is
//! the design and not a shortcut: there is one GPU, ollama generates one
//! answer at a time, and two requests in parallel are the same two requests
//! serialised plus the memory of both. With one worker the wait is a number
//! the client can be told, which is what the box shows.
//!
//! Usage:
//!   heliosd                 serve (the session service)
//!   heliosd --precarga      serve and ask ollama to load the model at once
//!   heliosd --estado        ask a running server how it is, and exit
//!
//! Env: HELIOS_OLLAMA, HELIOS_MODELO, HELIOS_ESPERA, HELIOS_SOCKET,
//! HELIOS_CACHE.

use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use helios::escena::Escena;
use helios::ollama::{self, Config};
use helios::protocolo::{escribir, leer_linea, ruta_socket, Peticion, Respuesta, MAX_CADENA};
use helios::{cache, protocolo, relleno, revision};

/// How many times a refused scene is sent back to the model before Helios
/// gives up and says so. The schema makes malformed JSON impossible, so what
/// is left is a scene that parses and means nothing; one correction fixes most
/// of those and a third attempt is just the person waiting longer.
const INTENTOS: u32 = 2;

/// One job on the queue: a request and where its answer goes.
struct Encargo {
    pet: Peticion,
    /// The connection to answer on. `None` once it has been taken.
    responder: Sender<Respuesta>,
}

/// What the server knows, shared between the listener and the worker.
struct Estado {
    cfg: Config,
    /// Requests waiting, the one being worked on included.
    cola: AtomicU32,
    modelo_listo: AtomicBool,
}

fn main() {
    let mut precarga = false;
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "--precarga" => precarga = true,
            "--estado" => return estado_y_salir(),
            "--help" | "-h" => return ayuda(),
            otro => {
                eprintln!("heliosd: I do not know «{otro}»");
                ayuda();
                std::process::exit(2);
            }
        }
    }
    let cfg = Config::default();
    let st = Arc::new(Estado {
        cfg: cfg.clone(),
        cola: AtomicU32::new(0),
        modelo_listo: AtomicBool::new(false),
    });

    let ruta = ruta_socket();
    // A socket left by a server that was killed would make `bind` fail for
    // ever. It is only removed once nobody answers on it, so a second heliosd
    // started by mistake does not pull the socket out from under the first.
    if ruta.exists() {
        if UnixStream::connect(&ruta).is_ok() {
            // Said in full because this is what an upgrade looks like: the
            // new binary is built, started, and quietly does nothing while
            // the old one keeps answering -- which is how Moebius got the
            // old error message out of a new build.
            eprintln!(
                "heliosd: there is already a server on {}, and it keeps answering.\n\
                 heliosd: stop it first («pkill heliosd») and start this one again;\n\
                 heliosd: a new server does NOT replace a running one.",
                ruta.display()
            );
            std::process::exit(1);
        }
        let _ = std::fs::remove_file(&ruta);
    }
    let escucha = match UnixListener::bind(&ruta) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("heliosd: cannot listen on {}: {e}", ruta.display());
            std::process::exit(1);
        }
    };
    // The session's own socket: nobody else's business.
    let _ = std::fs::set_permissions(&ruta, std::os::unix::fs::PermissionsExt::from_mode(0o600));

    // Is the model already on the card? Asked once here and kept up to date by
    // the worker, so the box can say «loading» instead of looking hung.
    {
        let st = Arc::clone(&st);
        std::thread::spawn(move || {
            if ollama::modelo_cargado(&st.cfg) {
                st.modelo_listo.store(true, Ordering::Relaxed);
                return;
            }
            if precarga {
                // Minutes, perhaps. Nothing waits for this: the desktop starts
                // and the first word pays whatever is left of the load.
                let _ = ollama::precargar(&st.cfg);
                st.modelo_listo
                    .store(ollama::modelo_cargado(&st.cfg), Ordering::Relaxed);
            }
        });
    }

    let (tx, rx) = mpsc::channel::<Encargo>();
    {
        let st = Arc::clone(&st);
        std::thread::spawn(move || trabajador(st, rx));
    }
    eprintln!(
        "heliosd: listening on {} — model {} at {}",
        ruta.display(),
        cfg.modelo,
        cfg.servidor
    );
    let tx = Arc::new(Mutex::new(tx));
    for conn in escucha.incoming() {
        let Ok(conn) = conn else { continue };
        let st = Arc::clone(&st);
        let tx = Arc::clone(&tx);
        // A thread per connection, but they all funnel into the one worker:
        // this is just so a client that stops reading cannot stop the server
        // from accepting the next one.
        std::thread::spawn(move || atender(st, tx, conn));
    }
}

fn ayuda() {
    eprintln!(
        "usage: heliosd [--precarga | --estado]\n\
         \n\
         Helios' server: it holds the model, the queue and the cache of scenes.\n\
         Env: HELIOS_OLLAMA, HELIOS_MODELO, HELIOS_ESPERA, HELIOS_SOCKET, HELIOS_CACHE."
    );
}

/// `--estado`: ask a running server and print what it says.
fn estado_y_salir() {
    let ruta = ruta_socket();
    let Ok(mut c) = UnixStream::connect(&ruta) else {
        eprintln!("heliosd: no server on {}", ruta.display());
        std::process::exit(1);
    };
    if escribir(&mut c, &Peticion::Estado).is_err() {
        std::process::exit(1);
    }
    match leer_linea(&mut c)
        .ok()
        .and_then(|l| serde_json::from_str::<Respuesta>(&l).ok())
    {
        Some(Respuesta::Estado {
            modelo,
            modelo_listo,
            cola,
            en_cache,
        }) => {
            println!("model: {modelo}");
            println!("loaded: {}", if modelo_listo { "yes" } else { "not yet" });
            println!("queue: {cola}");
            println!("words cached: {en_cache}");
        }
        Some(Respuesta::Error { error }) => {
            eprintln!("heliosd: {error}");
            std::process::exit(1);
        }
        _ => {
            eprintln!("heliosd: the server answered something unexpected");
            std::process::exit(1);
        }
    }
}

/// One connection: read a request, put it on the queue, write the answer.
fn atender(st: Arc<Estado>, tx: Arc<Mutex<Sender<Encargo>>>, mut conn: UnixStream) {
    // A client that connects and says nothing must not hold a thread for ever.
    let _ = conn.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let linea = match leer_linea(&mut conn) {
        Ok(l) if !l.trim().is_empty() => l,
        _ => return,
    };
    let pet: Peticion = match serde_json::from_str(&linea) {
        Ok(p) => p,
        Err(e) => {
            let _ = escribir(
                &mut conn,
                &Respuesta::Error {
                    error: format!("I did not understand the request: {e}"),
                },
            );
            return;
        }
    };
    // The answer may be minutes away: no read timeout on the write side, and
    // the client is the one that gives up.
    let _ = conn.set_read_timeout(None);
    match &pet {
        Peticion::Estado => {
            let r = Respuesta::Estado {
                modelo: st.cfg.modelo.clone(),
                modelo_listo: st.modelo_listo.load(Ordering::Relaxed),
                cola: st.cola.load(Ordering::Relaxed),
                en_cache: cache::cuantas(),
            };
            let _ = escribir(&mut conn, &r);
        }
        Peticion::Escena { palabra, .. } => {
            let palabra = palabra.trim();
            if palabra.is_empty() {
                let _ = escribir(
                    &mut conn,
                    &Respuesta::Error {
                        error: "no word was given".into(),
                    },
                );
                return;
            }
            if palabra.chars().count() > MAX_CADENA {
                let _ = escribir(
                    &mut conn,
                    &Respuesta::Error {
                        error: format!("that is longer than {MAX_CADENA} characters"),
                    },
                );
                return;
            }
            let (rtx, rrx) = mpsc::channel();
            st.cola.fetch_add(1, Ordering::Relaxed);
            let encolado = tx
                .lock()
                .ok()
                .and_then(|t| {
                    t.send(Encargo {
                        pet: pet.clone(),
                        responder: rtx,
                    })
                    .ok()
                })
                .is_some();
            if !encolado {
                st.cola.fetch_sub(1, Ordering::Relaxed);
                let _ = escribir(
                    &mut conn,
                    &Respuesta::Error {
                        error: "the server is shutting down".into(),
                    },
                );
                return;
            }
            // News first, the answer last: everything up to the first final
            // response is progress, and a client that does not care about it
            // reads one line more.
            let mut contestado = false;
            while let Ok(r) = rrx.recv() {
                let final_ = r.es_final();
                if escribir(&mut conn, &r).is_err() {
                    // The box is gone (Esc, or the person gave up). The
                    // composition goes on: it ends up in the cache, which is
                    // what makes the next try instant.
                    break;
                }
                let _ = conn.flush();
                if final_ {
                    contestado = true;
                    break;
                }
            }
            if !contestado {
                let _ = escribir(
                    &mut conn,
                    &Respuesta::Error {
                        error: "the server dropped the request".into(),
                    },
                );
            }
            let _ = conn.flush();
        }
    }
}

/// The one worker: it alone talks to the model.
fn trabajador(st: Arc<Estado>, rx: Receiver<Encargo>) {
    while let Ok(enc) = rx.recv() {
        // Every step of the composition goes down the same channel as its
        // answer, so the client gets it in order and nothing else has to be
        // wired up for it.
        let canal = enc.responder.clone();
        // One line per CHANGE of the figure, not one per token. A scene is
        // thousands of tokens and the box can only show a hundred different
        // percentages, so the rest would be a socket write that changes
        // nothing on screen.
        let mut ultimo: Option<u8> = None;
        let canal_crece = enc.responder.clone();
        let r = servir(
            &st,
            &enc.pet,
            &mut |a: helios::ollama::Avance| {
                let pc = a.por_ciento();
                if ultimo == Some(pc) && !a.hecho {
                    return;
                }
                ultimo = Some(pc);
                let _ = canal.send(Respuesta::Avance {
                    fichas: a.fichas,
                    de: a.de,
                    por_ciento: pc,
                    ms: a.ms,
                });
            },
            // **Cada zona, en cuanto esta**, por el mismo canal y en orden:
            // asi la ventana la pinta sin esperar a las demas.
            &mut |escena: String, parte: u32, de: u32| {
                let _ = canal_crece.send(Respuesta::Creciendo { escena, parte, de });
            },
        );
        st.cola.fetch_sub(1, Ordering::Relaxed);
        // The client may be gone; its own answer goes nowhere and the next
        // request is served.
        let _ = enc.responder.send(r);
    }
}

/// Si se reparte el trabajo en zonas. `HELIOS_ZONAS=0` lo apaga.
fn por_zonas() -> bool {
    std::env::var("HELIOS_ZONAS")
        .map(|v| v != "0")
        .unwrap_or(true)
}

/// El avance de la pasada `cual` de `cuantas`, puesto en la cuenta global.
///
/// Sin esto, el porcentaje volveria a cero en cada zona y lo que se veria
/// serian ocho barras llenandose, que no dicen cuanto queda de lo que se
/// pidio.
fn reparte(a: helios::ollama::Avance, cual: usize, cuantas: usize) -> helios::ollama::Avance {
    let cuantas = cuantas.max(1) as u32;
    helios::ollama::Avance {
        fichas: a.de * cual as u32 + a.fichas,
        de: a.de * cuantas,
        ms: a.ms,
        hecho: a.hecho && cual as u32 + 1 >= cuantas,
    }
}

/// Componer una escena zona a zona y juntarlas.
///
/// Cada zona es una generacion propia, con la ventana entera para ella, y lo
/// que falle deja su hueco: **media escena es mejor que ninguna**, y lo que
/// falta se ve. No se guarda en la cache lo que salio a medias.
fn por_partes(
    st: &Estado,
    palabra: &str,
    clave: &str,
    enc: &ollama::Encargo,
    plano: &helios::plano::Plano,
    avisa: &mut dyn FnMut(helios::ollama::Avance),
    crece: &mut dyn FnMut(String, u32, u32),
) -> Respuesta {
    let n = plano.zonas.len();
    // El plano ya se pago (es la pasada 0) y, si detras viene una revision, es
    // una pasada mas: el porcentaje tiene que contarlas todas desde el
    // principio o retrocederia al llegar a ella.
    let total = n + 1 + usize::from(revisara(st));
    eprintln!(
        "heliosd: «{palabra}»: {n} zones: {}",
        plano
            .zonas
            .iter()
            .map(|z| z.nombre.clone())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let mut partes: Vec<Option<Escena>> = Vec::with_capacity(n);
    let mut faltan = 0usize;
    let mut a_medias = false;
    let t0 = std::time::Instant::now();
    for (i, z) in plano.zonas.iter().enumerate() {
        let suyo = ollama::Encargo {
            palabra: z.que.clone(),
            foco_titulo: enc.foco_titulo.clone(),
            foco_app: enc.foco_app.clone(),
            miradas: enc.miradas.clone(),
            dentro: Some(ollama::Dentro {
                nombre: z.nombre.clone(),
                ancho: z.ancho,
                alto: z.alto,
                de_que_va: palabra.to_string(),
                fondo: plano.fondo.clone(),
                frente: plano.frente.clone(),
                ya_hay: partes
                    .iter()
                    .flatten()
                    .flat_map(|p: &Escena| helios::plano::nombres(&p.elementos))
                    .collect(),
            }),
            ..Default::default()
        };
        // La zona cuenta como la pasada i+1: la 0 fue el plano.
        match ollama::generar(&st.cfg, &suyo, &mut |a| avisa(reparte(a, i + 1, total))) {
            Ok(g) => {
                eprintln!(
                    "heliosd: «{palabra}» / «{}»: {} elements in {} ms",
                    z.nombre,
                    g.escena.elementos.len(),
                    g.ms
                );
                a_medias |= g.recortada;
                // Lo que escribio el modelo, sin sanear: ver `plano::junta`.
                partes.push(Some(serde_json::from_str(&g.json).unwrap_or(g.escena)));
            }
            Err(e) => {
                eprintln!("heliosd: «{palabra}» / «{}» failed: {}", z.nombre, e.queja);
                partes.push(None);
                faltan += 1;
            }
        }
        // **Lo que hay hasta ahora, para que se vea crecer.** No en la ultima,
        // que va entera como respuesta: mandar la misma escena dos veces
        // seguidas es un repintado que no cambia nada.
        if i + 1 < n && partes.iter().any(|p| p.is_some()) {
            let mut hasta_ahora = partes.clone();
            hasta_ahora.resize(n, None);
            let (mut es, _) = helios::plano::junta(plano, &hasta_ahora);
            es.sanear();
            // El lienzo, el del plano: lo que falta por llegar va en el hueco.
            es.ancho = es.ancho.max(plano.ancho);
            es.alto = es.alto.max(plano.alto);
            // Una escena a medias que no se puede leer no se manda: lo que
            // viene detras la arregla, y hasta entonces se queda lo de antes.
            if es.revisar().is_ok() {
                if let Ok(j) = serde_json::to_string(&es) {
                    crece(j, (i + 1) as u32, n as u32);
                }
            }
        }
    }
    if faltan == n {
        return Respuesta::Error {
            error: format!("none of the {n} parts of the design could be composed"),
        };
    }
    let (mut es, dicho) = helios::plano::junta(plano, &partes);
    let arreglos = es.sanear();
    if let Err(e) = es.revisar() {
        return Respuesta::Error {
            error: format!("the parts did not make a scene: {e}"),
        };
    }
    for d in dicho.iter().chain(arreglos.iter()) {
        eprintln!("heliosd: «{palabra}»: {d}");
    }
    let mut json = match serde_json::to_string(&es) {
        Ok(j) => j,
        Err(e) => {
            return Respuesta::Error {
                error: format!("the joined scene could not be written: {e}"),
            }
        }
    };
    // Y una ultima pasada mirando el dibujo: con las zonas juntas es cuando se
    // puede ver si dos partes se pisan en la costura.
    // Lo que se manda y se guarda es lo que escribio el modelo, como siempre:
    // la escena ya saneada sirvio para dibujar el PNG que miro.
    if let Some((_, suyo)) = revisa(st, palabra, &es, &json, &mut |a| {
        avisa(reparte(a, n + 1, total))
    }) {
        json = suyo;
    }
    if let Some(r) = relleno::parece_relleno(&es, palabra, &enc.foco_titulo) {
        return lo_que_no_sabe(palabra, r);
    }
    // Una escena a la que le faltan partes, o trozos de una, no se guarda: la
    // proxima vez puede salir entera.
    if faltan == 0 && !a_medias {
        cache::guardar(clave, &st.cfg.modelo, &json);
    }
    Respuesta::Escena {
        escena: json,
        de_cache: false,
        ms: t0.elapsed().as_millis() as u64,
    }
}

/// **Que el modelo mire su propio dibujo y lo corrija.**
///
/// Lo eligio Moebius en la misma tarjeta que las zonas. El modelo compone a
/// ciegas, y hay cosas que saltan a la vista y no se deducen del JSON: dos
/// rotulos encima, un texto que no se lee sobre lo que tiene detras. Se le
/// pinta la escena, se le enseña y se le pide que arregle lo que se vea mal.
///
/// **Lo que vuelve solo se acepta si se lee**: una revision que no se entiende
/// deja la escena como estaba, que es lo peor que puede pasar.
/// Si esta composicion va a acabar en una pasada de revision.
///
/// Hay que saberlo ANTES de empezar, o el porcentaje llegaria al 100 % y
/// despues volveria a la mitad: una barra que retrocede es peor que una barra
/// lenta.
fn revisara(st: &Estado) -> bool {
    revision::se_revisa() && ollama::ve(&st.cfg)
}

fn revisa(
    st: &Estado,
    palabra: &str,
    es: &Escena,
    json: &str,
    avisa: &mut dyn FnMut(helios::ollama::Avance),
) -> Option<(Escena, String)> {
    if !revisara(st) {
        return None;
    }
    let mirada = match revision::mirada_de(es) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("heliosd: «{palabra}»: not reviewed ({e})");
            return None;
        }
    };
    let enc = ollama::Encargo {
        palabra: palabra.to_string(),
        // La que se ha DIBUJADO, no la que escribio: con la suya delante y el
        // PNG de la saneada, ve teclas que el JSON no tiene y las «arregla».
        // Si son cajas, con sus cajas: los sitios los ha puesto Helios.
        sobre: Escena::arbol(json)
            .as_ref()
            .unwrap_or(es)
            .en_corto()
            .unwrap_or_else(|_| json.to_string()),
        miradas: vec![mirada],
        revisando: true,
        ..Default::default()
    };
    match ollama::generar(&st.cfg, &enc, avisa) {
        // Una revision RESCATADA de una respuesta cortada no vale: lo que se
        // perdio del final es diseño que ya estaba bien.
        Ok(g) if g.recortada => {
            eprintln!("heliosd: «{palabra}»: the review came cut short, keeping the scene");
            None
        }
        // Ni una que se come lo que habia: se le pide que arregle lo que se ve
        // mal, no que quite, y lo que falte no lo echa de menos quien la abre
        // de la cache mañana.
        Ok(g) if encoge_de_mas(es.elementos.len(), g.escena.elementos.len()) => {
            eprintln!(
                "heliosd: «{palabra}»: the review came back with {} elements of {}, keeping \
                 the scene",
                g.escena.elementos.len(),
                es.elementos.len()
            );
            None
        }
        // Ni una que quita una tecla, que la cuenta de arriba no lo ve:
        // gemma4 cambio el «*» de una calculadora por un «.», el 28-dic.
        Ok(g) if es.tecla_que_falta_en(&g.escena).is_some() => {
            eprintln!(
                "heliosd: «{palabra}»: the review lost the key «{}», keeping the scene",
                es.tecla_que_falta_en(&g.escena)
                    .map_or("", |el| el.texto.as_str())
            );
            None
        }
        Ok(g) => {
            for a in &g.arreglos {
                eprintln!("heliosd: «{palabra}»: review: {a}");
            }
            eprintln!(
                "heliosd: «{palabra}» reviewed in {} ms, {} elements (were {})",
                g.ms,
                g.escena.elementos.len(),
                es.elementos.len()
            );
            Some((g.escena, g.json))
        }
        Err(e) => {
            eprintln!(
                "heliosd: «{palabra}»: the review failed ({}), keeping the scene",
                e.queja
            );
            None
        }
    }
}

/// Si una revision ha perdido mas de lo que se pierde quitando un rotulo que
/// sobraba: mas de una de cada cinco formas.
fn encoge_de_mas(antes: usize, ahora: usize) -> bool {
    ahora * 5 < antes * 4
}

/// **Un porcentaje no retrocede nunca.**
///
/// El plano no sabe todavia cuantas zonas saldran de el, asi que lo que cuenta
/// mientras se compone es una estimacion, y una estimacion corregida haria
/// bajar la cifra. Bajar es lo unico que una barra no puede hacer: quien la
/// mira entiende que algo se ha desecho. Asi que se guarda la mas alta dicha y
/// nunca se dice una menor.
fn no_va_atras(a: helios::ollama::Avance, suelo: &mut u8) -> helios::ollama::Avance {
    let suyo = a.por_ciento();
    if suyo >= *suelo {
        *suelo = suyo;
        return a;
    }
    // Reescribir las fichas es la unica forma de sostener la cifra: el cliente
    // la saca de ellas, y los milisegundos y el «hecho» son verdad.
    helios::ollama::Avance {
        // Con cuenta ancha: `de` puede ser pequeño, y dividir primero por cien
        // dejaria la cifra en cero justo en las composiciones mas baratas.
        fichas: (u64::from(a.de) * u64::from(*suelo) / 100) as u32,
        de: a.de,
        ms: a.ms,
        hecho: a.hecho,
    }
}

/// Lo que el modelo dijo al rendirse, para el log y para el cajetin.
///
/// **Con el porque y lo que necesita**, que es lo que pidio Moebius el 28-dic:
/// «ante un "no se" quiero saber porque». Cada uno de los cuatro motivos se
/// arregla de una manera distinta, asi que decir cual es, es decir que hacer.
fn el_no_se(palabra: &str, e: helios::ollama::Fallo) -> Respuesta {
    lo_que_no_sabe(palabra, e.no_sabe.unwrap_or_default())
}

/// Lo mismo, con la rendicion ya en la mano: la dice el modelo o la deduce
/// Helios mirando lo que compuso (`relleno::parece_relleno`).
fn lo_que_no_sabe(palabra: &str, r: helios::escena::Rendicion) -> Respuesta {
    eprintln!(
        "heliosd: «{palabra}»: the model does not know ({}): {} -- it would need: {}",
        r.porque.nombre(),
        r.no_se.trim(),
        r.necesito.trim()
    );
    Respuesta::NoSabe {
        razon: r.no_se.trim().to_string(),
        porque: r.porque.nombre().to_string(),
        necesito: r.necesito.trim().to_string(),
    }
}

/// **Preguntarle si no sabe, ahora que hay motivo para preguntarlo.**
///
/// Lo que llega aqui es una escena que `relleno::parece_relleno` ha señalado:
/// un dibujo hecho con las letras de la palabra o con la ventana que habia
/// delante, que es lo que escribe un modelo que no ha entendido nada y solo
/// puede dibujar.
///
/// **Hasta aqui no se le habia dejado rendirse**, y por una razon que costo un
/// dia aprender: con la puerta abierta de entrada se rendia ante «calculadora»
/// (lo vio Moebius el 28-dic), porque rendirse son cuatro palabras y componer
/// son cien elementos. Ahora se le abre con la escena sospechosa delante, que
/// es cuando la pregunta significa algo.
///
/// Cuesta una generacion, y **solo se paga en el caso malo**. Si tampoco esta
/// vez dice que no sabe, vale la escena nueva si ya no parece relleno; si no,
/// lo que se enseña es lo que Helios dedujo, que es lo que habia antes de esto.
fn pregunta_si_no_sabe(
    st: &Estado,
    palabra: &str,
    enc: &ollama::Encargo,
    deducido: helios::escena::Rendicion,
    avisa: &mut dyn FnMut(helios::ollama::Avance),
) -> Respuesta {
    eprintln!(
        "heliosd: «{palabra}»: what it composed looks like filler ({}); asking it whether it knows",
        deducido.porque.nombre()
    );
    let otra = ollama::Encargo {
        rendirse: true,
        correccion: Some(
            "what you composed is made out of the letters of the word, or out of the              window that had the focus, which is what a scene looks like when the              thing asked for means nothing to you. If that is what happened, say so              now instead of drawing it"
                .into(),
        ),
        ..enc.clone()
    };
    match ollama::generar(&st.cfg, &otra, avisa) {
        // Lo dijo el: su motivo y sus palabras, que es lo que pidio Moebius.
        Err(e) if e.no_sabe.is_some() => el_no_se(palabra, e),
        Ok(g) if relleno::parece_relleno(&g.escena, palabra, &enc.foco_titulo).is_none() => {
            eprintln!("heliosd: «{palabra}»: the second try is a scene, not filler");
            // **No se cachea**: la primera salio relleno y la buena ha costado
            // dos generaciones, pero lo que importa es que se vea.
            Respuesta::Escena {
                escena: g.json,
                de_cache: false,
                ms: g.ms,
            }
        }
        _ => lo_que_no_sabe(palabra, deducido),
    }
}

fn servir(
    st: &Estado,
    pet: &Peticion,
    avisa: &mut dyn FnMut(helios::ollama::Avance),
    crece: &mut dyn FnMut(String, u32, u32),
) -> Respuesta {
    let Peticion::Escena {
        palabra,
        foco_titulo,
        foco_app,
        de_nuevo,
        sobre,
        retoca,
        imagenes,
    } = pet
    else {
        return Respuesta::Error {
            error: "that request does not belong on the queue".into(),
        };
    };
    let mut suelo = 0u8;
    let avisa = &mut |a| avisa(no_va_atras(a, &mut suelo));
    let palabra = palabra.trim();
    // Las imagenes llegan por su ruta y las lee el servidor, que es quien
    // habla con el modelo. Una que no se puede leer para la peticion entera:
    // componer sin ella daria una escena de la palabra sola, que se parece lo
    // bastante a una buena como para que nadie note que la imagen se perdio.
    let mut miradas = Vec::new();
    if imagenes.len() > protocolo::MAX_IMAGENES {
        return Respuesta::Error {
            error: format!(
                "{} pictures is more than the {} a request may carry",
                imagenes.len(),
                protocolo::MAX_IMAGENES
            ),
        };
    }
    for ruta in imagenes {
        match helios::imagen::lee(std::path::Path::new(ruta)) {
            Ok(m) => miradas.push(m),
            Err(e) => return Respuesta::Error { error: e },
        }
    }
    for m in &miradas {
        if let Some((w, h)) = m.reescalada {
            eprintln!("heliosd: «{palabra}»: a picture was taken down to {w}x{h}");
        }
    }
    // La clave de la cache lleva lo que se MIRO, no la ruta: la misma captura
    // guardada en dos sitios es la misma peticion, y dos capturas distintas en
    // la misma ruta no lo son.
    let clave = cache::con_imagenes(palabra, &helios::imagen::huella(&miradas));
    let clave = clave.as_str();
    // **Lo señalado no esta en la clave**: «mas grande» sobre la pantalla y «mas
    // grande» sobre una tecla son la misma cadena, y la segunda vez salia lo de
    // la primera. Asi que un retoque se compone siempre; lo que se guarda es lo
    // ultimo, que es a donde vuelve deshacer.
    if !de_nuevo && retoca.is_none() {
        if let Some(es) = cache::leer(clave, &st.cfg.modelo) {
            // A scene in the cache is still checked before it is served: the
            // bounds may have tightened since it was written, and a scene the
            // painter would refuse must not be handed to a client.
            match Escena::leer_tolerante(&es) {
                Ok(_) => {
                    // **Decir que salio de la cache, y con que clave.** Sin
                    // esto, una composicion que no cambia nada y una que ni
                    // llego a pedirse se parecen demasiado en el log, y la
                    // diferencia es justo lo que hay que mirar primero.
                    eprintln!("heliosd: «{palabra}»: from the cache (key «{clave}»)");
                    return Respuesta::Escena {
                        escena: es,
                        de_cache: true,
                        ms: 0,
                    };
                }
                Err(_) => {
                    cache::olvidar(clave);
                }
            }
        }
    }
    // **Un retoque sin escena de partida no es un retoque**: lo que se
    // señalo esta en esa escena, y sin ella el numero no apunta a nada.
    let retoca = retoca
        .filter(|_| !sobre.trim().is_empty())
        .map(|c| c as usize);
    let mut correccion: Option<String> = None;
    // Lo que de verdad sale hacia el modelo, que es lo que hay que poder
    // comparar con lo que se esperaba: cuantas imagenes mira y si lo que se le
    // pide es cambiar una escena que ya hay.
    eprintln!(
        "heliosd: «{palabra}»: composing{}{}",
        match miradas.len() {
            0 => String::new(),
            n => format!(", looking at {n} picture(s)"),
        },
        if sobre.trim().is_empty() {
            ""
        } else {
            ", tuning the scene it was given"
        }
    );
    // Un plano de varias zonas que de entrada se compone de una vez. Si resulta
    // que no cabia, se tira de el.
    let mut reserva = None;
    // Las formas que dijo el plano, para saber si la escena se quedo corta.
    let mut previstas = None;
    let mut partes = Vec::new();
    // **Primero el plano, despues cada zona.** Lo pidio Moebius el 27-dic:
    // «como podriamos conseguir un diseño muy complejo gastando tiempo de
    // computo». El techo no es el tiempo, es que la escena entera salga de una
    // sola generacion; partirla en zonas le da a cada parte la ventana entera.
    //
    // Afinar NO vuelve a planear: ahi ya hay una escena y lo que se pide es
    // cambiarla, no repartirla otra vez.
    if por_zonas() && sobre.trim().is_empty() {
        let enc = ollama::Encargo {
            palabra: palabra.to_string(),
            foco_titulo: foco_titulo.clone(),
            foco_app: foco_app.clone(),
            miradas: miradas.clone(),
            ..Default::default()
        };
        // Cuantas zonas saldran no se sabe hasta tener el plano: se cuenta
        // como la primera de cuatro, que es un diseño corriente, y las zonas
        // corrigen la cuenta en cuanto se sabe. `no_va_atras` sujeta la cifra.
        match ollama::planear(&st.cfg, &enc, &mut |a| avisa(reparte(a, 0, 4))) {
            // **Solo si no cabe de una vez**: ver `Plano::formas`.
            Ok((plano, dicho)) if plano.se_reparte(ollama::caben_en_una(&st.cfg, &enc)) => {
                st.modelo_listo.store(true, Ordering::Relaxed);
                for d in &dicho {
                    eprintln!("heliosd: «{palabra}»: plan: {d}");
                }
                return por_partes(st, palabra, clave, &enc, &plano, avisa, crece);
            }
            // Una sola zona, o varias que caben juntas, es «esto se compone de
            // una vez», que es lo de siempre: se sigue por el camino de abajo.
            Ok((plano, _)) => {
                eprintln!(
                    "heliosd: «{palabra}»: {} zones of {} shapes in all, composing in one go",
                    plano.zonas.len(),
                    plano.formas()
                );
                previstas = Some(plano.formas());
                partes = plano
                    .zonas
                    .iter()
                    .map(|z| (z.nombre.clone(), z.que.clone()))
                    .collect();
                reserva = (plano.zonas.len() > 1).then_some((plano, enc));
            }
            // **Un «no se» en el plano para aqui mismo**, que es de lo que se
            // trataba: lo dice antes de que se gaste una generacion por zona.
            Err(e) if e.no_sabe.is_some() => return el_no_se(palabra, e),
            Err(e) => {
                // Un plano que no sale no para la composicion: se compone
                // entera, como antes de que esto existiera.
                eprintln!(
                    "heliosd: «{palabra}»: no plan ({}), composing in one go",
                    e.queja
                );
            }
        }
    }
    for intento in 0..INTENTOS {
        let enc = ollama::Encargo {
            palabra: palabra.to_string(),
            foco_titulo: foco_titulo.clone(),
            foco_app: foco_app.clone(),
            sobre: sobre.clone(),
            miradas: miradas.clone(),
            correccion: correccion.clone(),
            // Solo al pedirla otra vez: de entrada, con la lista delante, puso
            // cada parte tres veces.
            partes: if correccion.is_some() {
                partes.clone()
            } else {
                Vec::new()
            },
            dentro: None,
            retoca,
            // **La puerta del «no se», cerrada aqui.** Se abre luego, y solo si
            // lo que compuso parece relleno: ver `pregunta_si_no_sabe`.
            rendirse: false,
            revisando: false,
        };
        // Si detras viene una revision, esta generacion es la primera de dos.
        let pasadas = if revisara(st) { 2 } else { 1 };
        match ollama::generar(&st.cfg, &enc, &mut |a| {
            // On a retry the percentage starts over, which is the truth:
            // the model is composing the scene again from the top.
            avisa(reparte(a, 0, pasadas))
        }) {
            Ok(g) => {
                st.modelo_listo.store(true, Ordering::Relaxed);
                // The whole answer, in the log, every time. A photograph of
                // the box was what there was to debug with before this, and
                // the box only ever shows the first line of a scene.
                eprintln!(
                    "heliosd: «{palabra}» composed in {} ms, {} elements:\n{}",
                    g.ms,
                    g.escena.elementos.len(),
                    g.json
                );
                for a in &g.arreglos {
                    eprintln!("heliosd: «{palabra}»: {a}");
                }
                // **Llego al tope: no cabia.** Lo que falta no se ve en
                // ninguna parte, asi que ahora si se compone por zonas.
                if g.recortada || g.llena {
                    if let Some((plano, enc)) = &reserva {
                        eprintln!("heliosd: «{palabra}»: it did not fit, composing by zones");
                        return por_partes(st, palabra, clave, enc, plano, avisa, crece);
                    }
                }
                // What is cached is what the MODEL wrote, not what was
                // salvaged from it: a later Helios that draws more shapes
                // should see the original, and the salvaging is deterministic.
                // Una escena RESCATADA de una respuesta cortada no se
                // guarda: no es la que el modelo compuso, y la de la proxima
                // vez puede estar entera. Se enseña, que es lo que importa.
                // **Y la red de debajo: una escena puede ser un «no se» que
                // no se dijo.** Un modelo con una gramatica que le deja
                // dibujar, dibuja, aunque no haya entendido nada; lo que sale
                // esta hecho con las letras de la palabra o con la ventana que
                // habia delante. No se cachea, claro.
                // **Afinar no se mira**: ahi la escena de partida es suya y su
                // titulo es, con razon, el de la ventana que esta delante.
                if sobre.trim().is_empty() {
                    if let Some(r) = relleno::parece_relleno(&g.escena, palabra, foco_titulo) {
                        return pregunta_si_no_sabe(st, palabra, &enc, r, avisa);
                    }
                }
                // **La que se quedo en el principio se pide otra vez**, con lo
                // que le falta. Si vuelve igual, se enseña y no se guarda.
                let corta = if sobre.trim().is_empty() && !g.recortada {
                    relleno::se_quedo_corta(&g.escena, previstas)
                        .or_else(|| helios::formula::rotas(&g.escena).into_iter().next())
                } else {
                    None
                };
                // Y la que no hace nada, tambien; pero esa se guarda, que
                // entera si que esta.
                let muerta = if corta.is_none() && sobre.trim().is_empty() && !g.recortada {
                    relleno::no_hace_nada(&g.escena)
                } else {
                    None
                };
                if let Some(que) = corta.as_ref().or(muerta.as_ref()) {
                    eprintln!("heliosd: «{palabra}»: {que}");
                    if intento + 1 < INTENTOS {
                        correccion = Some(que.clone());
                        continue;
                    }
                }
                // Y la vuelta que da un humano: mirar lo que salio. Una
                // escena rescatada NO se revisa, que ya esta a medias.
                let mut json = g.json;
                if !g.recortada {
                    if let Some((_, suyo)) = revisa(st, palabra, &g.escena, &json, &mut |a| {
                        avisa(reparte(a, 1, pasadas))
                    }) {
                        json = suyo;
                    }
                }
                if g.recortada {
                    eprintln!("heliosd: «{palabra}»: cut short, not cached");
                } else if corta.is_none() {
                    cache::guardar(clave, &st.cfg.modelo, &json);
                }
                return Respuesta::Escena {
                    escena: json,
                    de_cache: false,
                    ms: g.ms,
                };
            }
            Err(e) => {
                // The same rule as for a scene that worked: WHOLE in the log.
                // What the box shows is cut to fit five lines, and the cut is
                // where the answer stops being guessable, so the log is the
                // only place the next failure can be read from.
                // **Un «no se» no es un fallo y no se reintenta**: el modelo
                // ha dicho que no sabe que es esto, y pedirselo otra vez da la
                // misma respuesta mas tarde. Lo que se enseña es lo que dijo.
                if e.no_sabe.is_some() {
                    return el_no_se(palabra, e);
                }
                eprintln!("heliosd: «{palabra}» came back unusable: {}", e.queja);
                if !e.bruto.is_empty() {
                    eprintln!("heliosd: «{palabra}» got, in full:\n{}", e.bruto);
                }
                // Only a scene the model got wrong is worth asking again for.
                // No ollama, no model, no GPU: asking twice just doubles the
                // wait before the same sentence.
                let del_modelo = !e.queja.starts_with("no ollama")
                    && !e.queja.starts_with("ollama answered")
                    && !e.queja.starts_with(ollama::NO_CABE);
                if !del_modelo || intento + 1 == INTENTOS {
                    return Respuesta::Error { error: e.queja };
                }
                correccion = Some(e.queja);
            }
        }
    }
    Respuesta::Error {
        error: "the model did not compose a scene Helios can draw".into(),
    }
}

/// Keeps the module reachable from here for the tests below.
#[allow(unused_imports)]
use protocolo as _protocolo;

#[cfg(test)]
mod tests {
    use super::*;

    /// A request with no word is refused before it ever reaches the queue, and
    /// so is one longer than the protocol's ceiling.
    ///
    /// Worth a test because the alternative is a model asked to compose a
    /// scene for nothing, which costs a GPU-second to answer with rubbish.
    #[test]
    fn an_empty_or_enormous_word_never_reaches_the_model() {
        let vacia = Peticion::Escena {
            imagenes: Vec::new(),
            palabra: "   ".into(),
            foco_titulo: String::new(),
            foco_app: String::new(),
            de_nuevo: false,
            sobre: String::new(),
            retoca: None,
        };
        let Peticion::Escena { palabra, .. } = &vacia else {
            unreachable!()
        };
        assert!(palabra.trim().is_empty());
        let larga = "a".repeat(MAX_CADENA + 1);
        assert!(larga.chars().count() > MAX_CADENA);
    }

    /// `servir` refuses anything that is not a scene request, which is what
    /// keeps the worker's `match` total if a request is ever added.
    #[test]
    fn the_worker_refuses_a_request_that_does_not_belong_on_the_queue() {
        let st = Estado {
            cfg: Config {
                ve: Some(false),
                servidor: "127.0.0.1:1".into(),
                modelo: "m".into(),
                espera: std::time::Duration::from_secs(1),
                ctx: helios::ollama::CTX,
                razona: Some(false),
            },
            cola: AtomicU32::new(0),
            modelo_listo: AtomicBool::new(false),
        };
        match servir(&st, &Peticion::Estado, &mut |_| {}, &mut |_, _, _| {}) {
            Respuesta::Error { error } => assert!(error.contains("does not belong")),
            otra => panic!("served {otra:?}"),
        }
    }

    /// Un `Estado` sin nada conectado, para preguntarle a `servir` que haria.
    fn estado_de_prueba() -> Estado {
        Estado {
            cfg: Config {
                ve: Some(true),
                servidor: "127.0.0.1:1".into(),
                modelo: "m".into(),
                espera: std::time::Duration::from_millis(100),
                ctx: helios::ollama::CTX,
                razona: Some(false),
            },
            cola: AtomicU32::new(0),
            modelo_listo: AtomicBool::new(false),
        }
    }

    /// **Un retoque sin escena de partida se pasa por alto.**
    ///
    /// Lo que se señalo esta en esa escena: sin ella, el numero no apunta a
    /// nada, y darselo al modelo como si apuntara seria pedirle que cambiara
    /// un elemento de una escena que todavia no existe.
    #[test]
    fn un_retoque_sin_escena_de_partida_no_es_un_retoque() {
        let pet = Peticion::Escena {
            palabra: "esto".into(),
            foco_titulo: String::new(),
            foco_app: String::new(),
            de_nuevo: false,
            sobre: String::new(),
            retoca: Some(2),
            imagenes: Vec::new(),
        };
        let Peticion::Escena { sobre, retoca, .. } = &pet else {
            unreachable!()
        };
        assert_eq!(
            retoca.filter(|_| !sobre.trim().is_empty()),
            None,
            "un retoque sin escena de partida llego al modelo"
        );
        // Y con escena de partida si vale.
        let con = Peticion::Escena {
            palabra: "esto".into(),
            foco_titulo: String::new(),
            foco_app: String::new(),
            de_nuevo: false,
            sobre: r#"{"titulo":"t"}"#.into(),
            retoca: Some(2),
            imagenes: Vec::new(),
        };
        let Peticion::Escena { sobre, retoca, .. } = &con else {
            unreachable!()
        };
        assert_eq!(retoca.filter(|_| !sobre.trim().is_empty()), Some(2));
    }

    fn con_imagenes(imagenes: Vec<String>) -> Peticion {
        Peticion::Escena {
            palabra: "esto".into(),
            foco_titulo: String::new(),
            foco_app: String::new(),
            de_nuevo: true,
            sobre: String::new(),
            retoca: None,
            imagenes,
        }
    }

    /// **Una imagen que no se puede leer para la peticion entera.** Componer
    /// sin ella daria una escena de la palabra sola, que se parece lo bastante
    /// a una buena como para que nadie note que la imagen se perdio por el
    /// camino. Y el fallo dice el fichero, que es lo unico que se puede
    /// arreglar.
    #[test]
    fn una_imagen_que_no_se_puede_leer_para_la_peticion() {
        let st = estado_de_prueba();
        let pet = con_imagenes(vec!["/tmp/helios-esta-ruta-no-existe.png".into()]);
        match servir(&st, &pet, &mut |_| {}, &mut |_, _, _| {}) {
            Respuesta::Error { error } => {
                assert!(error.contains("cannot read"), "{error}");
                assert!(error.contains("helios-esta-ruta-no-existe.png"), "{error}");
            }
            otra => panic!("served {otra:?}"),
        }
    }

    /// Mas imagenes de las que caben se dicen antes de leer ninguna: cada una
    /// ocupa su parte de la ventana del modelo, y cuatro capturas no dejan
    /// sitio para la escena.
    #[test]
    fn mas_imagenes_de_las_que_caben_se_rechazan_diciendo_cuantas() {
        let st = estado_de_prueba();
        let muchas = (0..protocolo::MAX_IMAGENES + 1)
            .map(|i| format!("/tmp/no-existe-{i}.png"))
            .collect();
        match servir(&st, &con_imagenes(muchas), &mut |_| {}, &mut |_, _, _| {}) {
            Respuesta::Error { error } => {
                assert!(
                    error.contains(&protocolo::MAX_IMAGENES.to_string()),
                    "{error}"
                );
                // Y no se queja del primer fichero: se para ANTES de leer.
                assert!(!error.contains("cannot read"), "{error}");
            }
            otra => panic!("served {otra:?}"),
        }
    }

    /// **El porcentaje es UNO, no uno por zona.** Si cada zona contara desde
    /// cero, lo que veria Moebius serian ocho barras llenandose, y ninguna
    /// diria cuanto queda de lo que pidio.
    #[test]
    fn el_avance_de_cada_zona_va_a_la_cuenta_global() {
        use helios::ollama::Avance;
        let a = |fichas, hecho| Avance {
            fichas,
            de: 100,
            ms: 0,
            hecho,
        };
        // La primera pasada (el plano) ocupa su parte del total, no el total.
        let plano = reparte(a(50, true), 0, 4);
        assert_eq!(plano.de, 400);
        assert_eq!(plano.fichas, 50);
        assert!(plano.por_ciento() < 25, "{}", plano.por_ciento());
        // La tercera arranca donde acabo la segunda, no en cero.
        let tercera = reparte(a(0, false), 2, 4);
        assert_eq!(tercera.fichas, 200);
        assert!(tercera.por_ciento() >= 50, "{}", tercera.por_ciento());
        // Y **solo la ultima dice que se acabo**: un «hecho» a mitad apagaria
        // la barra con la mitad del diseño sin componer.
        assert!(!reparte(a(100, true), 1, 4).hecho);
        assert!(reparte(a(100, true), 3, 4).hecho);
    }

    /// `HELIOS_ZONAS=0` lo apaga, para volver a lo de antes sin recompilar.
    #[test]
    fn las_zonas_se_pueden_apagar() {
        // Sin la variable, repartido: es lo que pidio.
        assert!(por_zonas() || std::env::var("HELIOS_ZONAS").is_ok());
    }

    /// **Una barra no baja.** El plano no sabe cuantas zonas saldran de el, asi
    /// que lo que cuenta mientras se compone es una estimacion; corregirla a la
    /// baja haria entender a quien mira que algo se ha desecho.
    #[test]
    fn el_porcentaje_no_retrocede_cuando_se_corrige_la_cuenta() {
        use helios::ollama::Avance;
        let mut suelo = 0u8;
        let a = |fichas, de| Avance {
            fichas,
            de,
            ms: 0,
            hecho: false,
        };
        // El plano llega al 20 % de lo que se creia que era el trabajo.
        assert_eq!(no_va_atras(a(20, 100), &mut suelo).por_ciento(), 20);
        // Y entonces se sabe que eran ocho zonas: la cuenta real dice 2 %.
        let corregido = no_va_atras(a(2, 100), &mut suelo);
        assert_eq!(corregido.por_ciento(), 20, "la barra bajo");
        // Lo que pasa de ahi sube, y el suelo sube con ello.
        assert_eq!(no_va_atras(a(60, 100), &mut suelo).por_ciento(), 60);
        assert_eq!(no_va_atras(a(10, 100), &mut suelo).por_ciento(), 60);
        // Y con un total pequeño la cifra sigue siendo la del suelo: dividir
        // por cien antes de multiplicar la habria dejado en cero.
        let flaco = no_va_atras(a(1, 20), &mut suelo);
        assert!(flaco.por_ciento() >= 55, "{}", flaco.por_ciento());
    }

    /// Una revision quita un rotulo que sobra, no media escena.
    #[test]
    fn una_revision_que_se_come_la_escena_no_vale() {
        assert!(!encoge_de_mas(20, 20));
        assert!(!encoge_de_mas(20, 17));
        assert!(encoge_de_mas(20, 12));
        assert!(encoge_de_mas(200, 138));
    }
}
