//! eshell-1 against a second implementation: tests/eshell_par.py, written
//! from docs/eshell.md over OpenSSL (Python `cryptography`). Skipped, and
//! said so, where python3 or an OpenSSL with ML-KEM/ML-DSA is missing.

use super::tests::Prueba;
use super::*;
use std::process::{Command, Stdio};

fn guion() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/eshell_par.py")
}

fn hay_python() -> bool {
    let ok = Command::new("python3")
        .args([
            "-c",
            "from cryptography.hazmat.primitives.asymmetric import mldsa, mlkem",
        ])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!(
            "SALTADA: hace falta python3 con cryptography >= 46 (ML-KEM y ML-DSA de OpenSSL)"
        );
    }
    ok
}

fn hexa(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// What the script is given: one machine's seeds and credential.
fn entrada(m: &Mias, quiero: Option<&Huella>, orden: &str) -> String {
    format!(
        "{{\"sf\":\"{}\",\"sc\":\"{}\",\"cred\":\"{}\",\"quiero\":\"{}\",\"orden\":\"{}\"}}\n",
        hexa(&m.semilla_firma),
        hexa(&m.semilla_cifrado),
        hexa(&m.cred.bytes()),
        quiero.map(|h| hexa(&h.0)).unwrap_or_default(),
        orden.replace('\\', "\\\\").replace('"', "\\\""),
    )
}

fn lanza_py(modo: &str, puerto: u16, json: &str) -> std::process::Child {
    let mut c = Command::new("python3")
        .arg("-I")
        .arg(guion())
        .args([modo, &puerto.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(json.as_bytes()).unwrap();
    c
}

#[test]
fn the_rust_client_talks_to_the_openssl_server() {
    if !hay_python() {
        return;
    }
    let p = Prueba::new("par-cliente");
    let (a, b) = (p.a(), Mias::de(&p.dir_b).unwrap().unwrap());
    let puerto = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut py = lanza_py("servidor", puerto, &entrada(&b, None, ""));
    let mut salida = std::io::BufReader::new(py.stdout.take().unwrap());
    let mut linea = String::new();
    use std::io::BufRead;
    salida.read_line(&mut linea).unwrap();
    assert!(linea.contains("listo"), "{linea}");

    let s = TcpStream::connect(("127.0.0.1", puerto)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let hecho = saluda(
        &mut &s,
        &a,
        &b.huella(),
        faro::ahora(),
        &HashMap::new(),
        &mut Urandom,
    )
    .unwrap();
    assert_eq!(hecho.otra, b.cred);
    let (mut e, mut r) = hecho.canal.parte();
    e.envia(
        &mut &s,
        Tipo::Abre,
        &Abre {
            pantalla: false,
            orden: Some("uname".into()),
            filas: 24,
            columnas: 80,
            term: "dumb".into(),
        }
        .bytes(),
    )
    .unwrap();
    assert_eq!(r.recibe(&mut &s).unwrap(), (Tipo::Respuesta, vec![0]));
    assert_eq!(
        r.recibe(&mut &s).unwrap(),
        (Tipo::Datos, b"py:uname".to_vec())
    );
    // The server changed keys here; the next record only opens with the new one.
    assert_eq!(
        r.recibe(&mut &s).unwrap(),
        (Tipo::Error, b"tras la nueva clave".to_vec())
    );
    assert_eq!(
        r.recibe(&mut &s).unwrap(),
        (Tipo::Fin, 7i32.to_be_bytes().to_vec())
    );
    linea.clear();
    salida.read_line(&mut linea).unwrap();
    assert!(linea.contains("\"ok\": true"), "{linea}");
    assert!(py.wait().unwrap().success());
}

#[test]
fn the_openssl_client_runs_a_command_on_the_rust_server() {
    if !hay_python() {
        return;
    }
    let p = Prueba::new("par-servidor");
    p.conoce_y_deja(true, true);
    let (a, b) = (p.a(), Mias::de(&p.dir_b).unwrap().unwrap());
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let puerto = l.local_addr().unwrap().port();
    let (dir_b, rutas) = (p.dir_b.clone(), p.rutas.clone());
    let servidor = std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        let cuenta = Mutex::new(Cuenta::default());
        let saludos = Mutex::new(Saludos::default());
        atiende(s, &dir_b, &cuenta, &saludos, 1, &rutas);
    });
    let py = lanza_py(
        "cliente",
        puerto,
        &entrada(&a, Some(&b.huella()), "echo \"desde $((40+2))\"; exit 5"),
    );
    let out = py.wait_with_output().unwrap();
    servidor.join().unwrap();
    let texto = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{texto}");
    assert!(texto.contains("\"out\": \"desde 42\\n\""), "{texto}");
    assert!(texto.contains("\"codigo\": 5"), "{texto}");
    let q: Vec<String> = lee_registro(&std::fs::read_to_string(&p.rutas.registro).unwrap())
        .iter()
        .map(|x| x.que.clone())
        .collect();
    assert_eq!(q, ["entra", "sale"]);
}
