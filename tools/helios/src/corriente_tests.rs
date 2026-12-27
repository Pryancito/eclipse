//! What a reader that is fed a few bytes at a time has to get right.
//!
//! Every test here feeds the same answer in different splits, because the
//! split is the whole point: a one-pass reader is correct on the first and
//! wrong on the rest.

use super::*;

/// An answer, chunked the way Go frames one.
fn troceada(lineas: &[&str]) -> Vec<u8> {
    let mut v = b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
                  Transfer-Encoding: chunked\r\n\r\n"
        .to_vec();
    for l in lineas {
        let cuerpo = format!("{l}\n");
        v.extend_from_slice(format!("{:x}\r\n", cuerpo.len()).as_bytes());
        v.extend_from_slice(cuerpo.as_bytes());
        v.extend_from_slice(b"\r\n");
    }
    v.extend_from_slice(b"0\r\n\r\n");
    v
}

/// Feed `datos` in pieces of `n` bytes and collect every line.
fn por_trozos(datos: &[u8], n: usize) -> (Corriente, Vec<String>) {
    let mut c = Corriente::nueva();
    let mut todas = Vec::new();
    for t in datos.chunks(n.max(1)) {
        todas.extend(c.alimenta(t).expect("the reader refused the answer"));
    }
    (c, todas)
}

#[test]
fn las_lineas_salen_igual_se_lea_de_mil_en_mil_o_byte_a_byte() {
    let datos = troceada(&[
        "{\"response\":\"{\"}",
        "{\"response\":\"}\"}",
        "{\"done\":true}",
    ]);
    for n in [1, 2, 3, 7, 16, 64, 4096] {
        let (c, lineas) = por_trozos(&datos, n);
        assert_eq!(
            lineas,
            vec![
                "{\"response\":\"{\"}",
                "{\"response\":\"}\"}",
                "{\"done\":true}"
            ],
            "read {n} bytes at a time"
        );
        assert_eq!(c.codigo(), 200, "read {n} bytes at a time");
        assert!(c.acabada(), "the zero-length piece did not end it ({n})");
    }
}

#[test]
fn una_linea_a_medias_espera_a_su_resto() {
    // The case that a one-pass reader cannot have: bytes stop in the middle of
    // a piece, and nothing may be handed out until the rest arrives.
    let mut c = Corriente::nueva();
    assert!(c
        .alimenta(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
        .unwrap()
        .is_empty());
    assert!(
        c.alimenta(b"8\r\n{\"a\":1}").unwrap().is_empty(),
        "half a piece"
    );
    assert!(c.alimenta(b"\n").unwrap().is_empty(), "still no CRLF");
    assert_eq!(c.alimenta(b"\r\n").unwrap(), vec!["{\"a\":1}"]);
}

#[test]
fn una_cabecera_partida_no_se_lee_a_medias() {
    let mut c = Corriente::nueva();
    assert!(c
        .alimenta(b"HTTP/1.1 200 OK\r\nContent-Len")
        .unwrap()
        .is_empty());
    assert_eq!(
        c.codigo(),
        0,
        "the code was read before the headers were in"
    );
    assert!(c.cabeceras().is_none());
    let lineas = c.alimenta(b"gth: 8\r\n\r\n{\"a\":1}\n").unwrap();
    assert_eq!(c.codigo(), 200);
    assert_eq!(lineas, vec!["{\"a\":1}"]);
    assert!(c.acabada(), "the count did not end the body");
}

#[test]
fn el_content_length_corta_donde_dice() {
    // What comes after the counted bytes is not the body: a reader that took
    // it would hand a second answer's bytes to the JSON parser.
    let mut c = Corriente::nueva();
    let lineas = c
        .alimenta(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\n{\"a\":1}\nBASURA")
        .unwrap();
    assert_eq!(lineas, vec!["{\"a\":1}"]);
    assert!(c.acabada());
    assert!(c.alimenta(b"MAS BASURA").unwrap().is_empty());
}

#[test]
fn sin_marco_el_cuerpo_acaba_al_cerrarse() {
    let mut c = Corriente::nueva();
    let lineas = c
        .alimenta(b"HTTP/1.1 200 OK\r\n\r\n{\"a\":1}\n{\"b\":2}")
        .unwrap();
    assert_eq!(lineas, vec!["{\"a\":1}"]);
    assert!(!c.acabada(), "nothing said the body had ended");
    // The last line has no newline behind it, and is the answer all the same.
    assert_eq!(c.cola(), Some("{\"b\":2}".to_string()));
    assert_eq!(c.cola(), None, "the tail came out twice");
}

#[test]
fn un_error_de_ollama_llega_con_su_codigo() {
    let mut c = Corriente::nueva();
    let lineas = c
        .alimenta(b"HTTP/1.1 404 Not Found\r\nContent-Length: 22\r\n\r\n{\"error\":\"no such\"}\n")
        .unwrap();
    assert_eq!(c.codigo(), 404);
    assert_eq!(lineas, vec!["{\"error\":\"no such\"}"]);
}

#[test]
fn una_longitud_que_no_es_un_numero_se_dice() {
    let mut c = Corriente::nueva();
    let e = c
        .alimenta(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nhola\r\n")
        .unwrap_err();
    assert!(e.contains("«zz»"), "{e}");
}

#[test]
fn una_extension_de_trozo_no_es_parte_del_numero() {
    let mut c = Corriente::nueva();
    let lineas = c
        .alimenta(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n8;x=1\r\n{\"a\":1}\n\r\n")
        .unwrap();
    assert_eq!(lineas, vec!["{\"a\":1}"]);
}

#[test]
fn el_nombre_de_una_cabecera_no_distingue_mayusculas() {
    let mut c = Corriente::nueva();
    let _ = c.alimenta(b"HTTP/1.1 200 OK\r\nTRANSFER-ENCODING: Chunked\r\n\r\n0\r\n\r\n");
    assert!(c.acabada(), "the header was not recognised");
}
