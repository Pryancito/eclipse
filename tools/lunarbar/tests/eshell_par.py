#!/usr/bin/env python3
"""eshell-1, written again from docs/eshell.md with another implementation.

ML-KEM-1024, ML-DSA-87, SHA-384, HMAC and AES-256-GCM all come from
OpenSSL through Python's `cryptography` (>= 46); nothing here shares code
with tools/lunarbar/src/eshell.rs. The Rust tests run it against the Rust
side (src/eshell/par_tests.rs), as the client and as the server, so a
mismatch in how either reads the spec fails a test.

Usage: eshell_par.py cliente PORT | servidor PORT, with a JSON object on
stdin: {"sf": hex 32, "sc": hex 64, "cred": hex, "quiero": hex 48 (client),
"orden": str (client)}. Prints a JSON result on stdout.
"""

import hashlib
import hmac
import json
import os
import socket
import struct
import sys

from cryptography.hazmat.primitives.asymmetric import mldsa, mlkem
from cryptography.hazmat.primitives.ciphers.aead import AESGCM

PUBLICA, FIRMA, KEM_PK, KEM_CT = 2592, 4627, 1568, 1568
DATOS, RESPUESTA, ABRE, ERROR, TAMANO, FIN, NUEVA = 3, 2, 1, 4, 5, 6, 7


def trama(s, b):
    s.sendall(struct.pack(">I", len(b)) + b)


def exacto(s, n):
    b = b""
    while len(b) < n:
        c = s.recv(n - len(b))
        if not c:
            raise EOFError
        b += c
    return b


def lee_trama(s):
    (n,) = struct.unpack(">I", exacto(s, 4))
    assert n <= 64 * 1024
    return exacto(s, n)


class Corte:
    def __init__(self, b):
        self.b, self.i = b, 0

    def toma(self, n):
        assert self.i + n <= len(self.b), "corto"
        r = self.b[self.i : self.i + n]
        self.i += n
        return r


USOS = {1: ("firma", PUBLICA), 2: ("cifrado", KEM_PK)}


def lee_aval(c):
    uso, serie, desde, hasta = struct.unpack(">BIQQ", c.toma(21))
    nombre, largo = USOS[uso]
    (l,) = struct.unpack(">H", c.toma(2))
    assert l == largo
    pub = c.toma(l)
    (l,) = struct.unpack(">H", c.toma(2))
    assert l == FIRMA
    sig = c.toma(l)
    return dict(uso=nombre, serie=serie, desde=desde, hasta=hasta, pub=pub, sig=sig)


def lee_cred(c):
    raiz = c.toma(PUBLICA)
    return dict(raiz=raiz, firma=lee_aval(c), cifrado=lee_aval(c))


def comprueba(cred, huella):
    assert hashlib.sha384(cred["raiz"]).digest() == huella, "huella"
    raiz = mldsa.MLDSA87PublicKey.from_public_bytes(cred["raiz"])
    for uso in ("firma", "cifrado"):
        a = cred[uso]
        assert a["uso"] == uso
        assert 0 <= a["hasta"] - a["desde"] <= 90 * 86400
        msg = f"eclipse-aval-1\n{uso}\n{a['serie']}\n{a['desde']}\n{a['hasta']}\n".encode() + a["pub"]
        raiz.verify(a["sig"], msg)  # raises if not


class Transcripcion:
    def __init__(self):
        self.h = hashlib.sha384(b"eshell-1")

    def suma(self, b):
        self.h.update(struct.pack(">I", len(b)) + b)

    def ahora(self):
        return self.h.copy().digest()


def hkdf_extract(sal, ikm):
    return hmac.new(sal, ikm, hashlib.sha384).digest()


def hkdf_expand(prk, info, n):
    out, t, i = b"", b"", 1
    while len(out) < n:
        t = hmac.new(prk, t + info + bytes([i]), hashlib.sha384).digest()
        out += t
        i += 1
    return out[:n]


class Sentido:
    def __init__(self, secreto):
        self.secreto = secreto
        self.aes = AESGCM(hkdf_expand(secreto, b"clave", 32))
        self.n = 0

    def siguiente(self):
        self.__init__(hkdf_expand(self.secreto, b"siguiente", 48))

    def nonce(self):
        return b"\0\0\0\0" + struct.pack(">Q", self.n)


def claves(h3, s_e, s_a, s_b, lado):
    prk = hkdf_extract(h3, s_e + s_a + s_b)
    ab, ba = hkdf_expand(prk, b"eshell-1 a>b", 48), hkdf_expand(prk, b"eshell-1 b>a", 48)
    return (Sentido(ab), Sentido(ba)) if lado == "A" else (Sentido(ba), Sentido(ab))


def envia(s, sen, tipo, datos):
    claro = bytes([tipo]) + datos
    largo = len(claro) + 16
    trama(s, sen.aes.encrypt(sen.nonce(), claro, struct.pack(">I", largo)))
    sen.n += 1


def recibe(s, sen):
    while True:
        t = lee_trama(s)
        claro = sen.aes.decrypt(sen.nonce(), t, struct.pack(">I", len(t)))
        sen.n += 1
        if claro[0] == NUEVA:
            sen.siguiente()
            continue
        return claro[0], claro[1:]


def mias(d):
    sf, sc = bytes.fromhex(d["sf"]), bytes.fromhex(d["sc"])
    cred = bytes.fromhex(d["cred"])
    firma = mldsa.MLDSA87PrivateKey.from_seed_bytes(sf)
    cifrado = mlkem.MLKEM1024PrivateKey.from_seed_bytes(sc)
    c = lee_cred(Corte(cred))
    # The keys the seeds make are the ones the avales name: FIPS 203/204
    # key generation, done by OpenSSL, against ml-kem/ml-dsa's.
    assert firma.public_key().public_bytes_raw() == c["firma"]["pub"], "keygen ML-DSA"
    assert cifrado.public_key().public_bytes_raw() == c["cifrado"]["pub"], "keygen ML-KEM"
    return firma, cifrado, cred, hashlib.sha384(c["raiz"]).digest()


def cliente(port, d):
    firma, cifrado, cred, huella = mias(d)
    quiero = bytes.fromhex(d["quiero"])
    s = socket.create_connection(("127.0.0.1", port), timeout=30)
    t = Transcripcion()
    efimera = mlkem.MLKEM1024PrivateKey.generate()
    m1 = b"ESH\x01" + huella + quiero + os.urandom(32) + efimera.public_key().public_bytes_raw() + cred
    trama(s, m1)
    t.suma(m1)
    m2 = lee_trama(s)
    c = Corte(m2)
    assert c.toma(4) == b"ESH\x01"
    c.toma(32)
    otra = lee_cred(c)
    ct_e, ct_a = c.toma(KEM_CT), c.toma(KEM_CT)
    sin = c.i
    firma_b = c.toma(FIRMA)
    assert c.i == len(m2)
    comprueba(otra, quiero)
    t.suma(m2[:sin])
    h2 = t.ahora()
    mldsa.MLDSA87PublicKey.from_public_bytes(otra["firma"]["pub"]).verify(firma_b, b"eshell-1 firma B\n" + h2)
    t.suma(firma_b)
    s_e = efimera.decapsulate(ct_e)
    s_a = cifrado.decapsulate(ct_a)
    s_b, ct_b = mlkem.MLKEM1024PublicKey.from_public_bytes(otra["cifrado"]["pub"]).encapsulate()
    t.suma(ct_b)
    h3 = t.ahora()
    trama(s, ct_b + firma.sign(b"eshell-1 firma A\n" + h3))
    ida, vuelta = claves(h3, s_e, s_a, s_b, "A")
    orden = d["orden"].encode()
    envia(s, ida, ABRE, b"\x01" + struct.pack(">HH", 24, 80) + b"\x04dumb" + orden)
    tipo, r = recibe(s, vuelta)
    assert tipo == RESPUESTA, tipo
    if r != b"\x00":
        return dict(no=r[0])
    envia(s, ida, FIN, b"")
    out, err = b"", b""
    while True:
        tipo, b = recibe(s, vuelta)
        if tipo == DATOS:
            out += b
        elif tipo == ERROR:
            err += b
        elif tipo == FIN:
            return dict(out=out.decode(), err=err.decode(), codigo=struct.unpack(">i", b)[0])


def servidor(port, d):
    firma, cifrado, cred, huella = mias(d)
    l = socket.create_server(("127.0.0.1", port))
    print(json.dumps(dict(listo=True)), flush=True)
    s, _ = l.accept()
    s.settimeout(30)
    t = Transcripcion()
    m1 = lee_trama(s)
    c = Corte(m1)
    assert c.toma(4) == b"ESH\x01"
    h_a, h_b = c.toma(48), c.toma(48)
    assert h_b == huella
    c.toma(32)
    ek_e = mlkem.MLKEM1024PublicKey.from_public_bytes(c.toma(KEM_PK))
    otra = lee_cred(c)
    assert c.i == len(m1)
    comprueba(otra, h_a)
    t.suma(m1)
    s_e, ct_e = ek_e.encapsulate()
    s_a, ct_a = mlkem.MLKEM1024PublicKey.from_public_bytes(otra["cifrado"]["pub"]).encapsulate()
    m2 = b"ESH\x01" + os.urandom(32) + cred + ct_e + ct_a
    t.suma(m2)
    firma_b = firma.sign(b"eshell-1 firma B\n" + t.ahora())
    t.suma(firma_b)
    trama(s, m2 + firma_b)
    m3 = lee_trama(s)
    assert len(m3) == KEM_CT + FIRMA
    ct_b, firma_a = m3[:KEM_CT], m3[KEM_CT:]
    t.suma(ct_b)
    h3 = t.ahora()
    mldsa.MLDSA87PublicKey.from_public_bytes(otra["firma"]["pub"]).verify(firma_a, b"eshell-1 firma A\n" + h3)
    s_b = cifrado.decapsulate(ct_b)
    ida, vuelta = claves(h3, s_e, s_a, s_b, "B")
    tipo, abre = recibe(s, vuelta)
    assert tipo == ABRE
    orden = abre[6 + abre[5] :]
    envia(s, ida, RESPUESTA, b"\x00")
    envia(s, ida, DATOS, b"py:" + orden)
    # A key change in the middle: the Rust side must follow it.
    envia(s, ida, NUEVA, b"")
    ida.siguiente()
    envia(s, ida, ERROR, b"tras la nueva clave")
    envia(s, ida, FIN, struct.pack(">i", 7))
    return dict(ok=True)


if __name__ == "__main__":
    modo, port = sys.argv[1], int(sys.argv[2])
    d = json.loads(sys.stdin.readline())
    r = (cliente if modo == "cliente" else servidor)(port, d)
    print(json.dumps(r), flush=True)
