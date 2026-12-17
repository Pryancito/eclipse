# eshell: el canal entre máquinas Eclipse

`eshell taller-rtx` abre una terminal en otra máquina Eclipse de la red
local; `eshell taller-rtx -- orden` ejecuta una orden y devuelve su salida;
`eshell --wayland taller-rtx` trae su escritorio a una ventana.
Sin terminal delante (`echo ls | eshell taller-rtx`), el otro lado lee lo
que llega como un guion. `~.` justo tras Intro corta la sesión desde aquí,
como en ssh.
Todo el cifrado es CNSA 2.0: ML-KEM-1024, ML-DSA-87, SHA-384 y AES-256.
OpenSSH sigue en la imagen para las máquinas que no son Eclipse
([README-desktop](README-desktop.md#ssh-openssh)); no puede ser CNSA 2.0.

English: [eshell.en.md](eshell.en.md).

Código: `tools/lunarbar/src/eshell.rs` (protocolo) y
`tools/lunarbar/src/eshell/` (servidor, cliente, terminal). El servidor es
`lunarpanel --eshell-servidor` (servicio `eshell`, apagado por defecto); el
cliente, `lunarpanel --eshell` tras el envoltorio `/usr/local/bin/eshell`.

## Modelo de amenazas

### Qué protege

- **Quién entra**: solo una máquina **conocida** (`/etc/eclipse/conocidas`)
  que el dueño marcó **«puede entrar»** (`/etc/eclipse/entran`), probada
  por su raíz ML-DSA-87. Quitar la marca corta al momento sus sesiones.
- **A quién se habla**: el cliente solo sigue si la otra máquina es la
  huella conocida que pidió; un equipo que suplanta su IP o su nombre no
  tiene su raíz.
- **Lo que viaja**: confidencialidad e integridad de cada byte, también
  frente a un ordenador cuántico futuro que haya grabado hoy el tráfico.
- **El pasado**: una llave efímera ML-KEM-1024 por sesión; robar después las
  llaves de las dos máquinas no descifra lo grabado (secreto hacia delante).

### Contra quién

| Atacante | Qué puede | Qué lo para |
|---|---|---|
| Alguien en la red local (leer, cambiar, inyectar, repetir) | ver y tocar paquetes | ML-KEM-1024 ×3, firmas ML-DSA-87 sobre toda la transcripción, AES-256-GCM con contador |
| Una máquina Eclipse no conocida, o conocida sin «puede entrar» | completar el saludo | el servidor comprueba las listas antes de abrir nada |
| Quien robó una llave de firma vieja | firmar como esa máquina | serie más baja que la vista: revocada; aval caducado: fuera |
| Quien graba hoy para descifrar con un ordenador cuántico | guardar el tráfico | todo el intercambio es postcuántico, sin X25519 del que depender |
| Inundación (conexiones, saludos a medias, sesiones) | gastar CPU y memoria, llenar el registro | 10 s para el saludo entero y otros 10 para pedir qué abrir, 8 saludos a la vez y 2 por dirección, 8 sesiones, 2 por máquina, 30 min de inactividad, tramas de 64 KiB como mucho, un saludo fallido anotado cada 10 s como mucho |
| Quien atrasa el reloj (NTP falso) | hacer pasar por vigente un aval caducado | con el reloj antes de 2026 eshell no saluda; la serie de firma más alta vista sigue valiendo |
| Repetición de una sesión grabada | reenviarla | nonces de las dos partes y la efímera: otra transcripción, otras claves |

### Qué no protege

- **Una máquina ya comprometida**: quien es root en un extremo lee la
  terminal en claro. eshell no aísla a root de sí mismo.
- **El azar**: las llaves son tan imprevisibles como `/dev/urandom`
  (en el núcleo, CTR_DRBG de NIST con AES-256; RDSEED/RDRAND donde los hay).
- **Ocultar que hay tráfico**: quién habla con quién, cuándo y cuánto se ve
  en la red.
- **Errores en las bibliotecas**: se usan las de RustCrypto (`ml-kem`,
  `ml-dsa`, `sha2`, `hkdf`, `aes-gcm`); las pruebas las cruzan con otra
  implementación (OpenSSL vía `cryptography` de Python,
  `tools/lunarbar/tests/eshell_par.py`): un cliente OpenSSL contra el
  servidor Rust y un cliente Rust contra un servidor OpenSSL que cambia de
  clave a mitad. Sin python3 con `cryptography` ≥ 46 esas dos pruebas se
  saltan y lo dicen.
- **Canal lateral de tiempo** en ML-KEM/ML-DSA/AES más allá de lo que dan
  esas bibliotecas (AES por software es de tiempo constante en `aes`).

## Protocolo `eshell-1`

TCP 5381. Cada trama: longitud (u32, big endian) y contenido. Saludo de tres
mensajes, patrón Noise KK con una efímera, con KEM en lugar de DH:

```
A (cliente)                                      B (servidor)
1 HOLA     "ESH" 1 | huella A | huella B | nA (32) | ekE (1568)
           | credencial A                              ─────▶
2 RESPUESTA "ESH" 1 | nB (32) | credencial B
           | ctE = Encaps(ekE)        → sE
           | ctA = Encaps(cifrado A)  → sA
           | firma B (ML-DSA-87, h₂)            ◀─────
3 FIN      ctB = Encaps(cifrado B)    → sB
           | firma A (ML-DSA-87, h₃)               ─────▶
```

- **Credencial**: raíz pública (2592 bytes), aval de firma y aval de cifrado
  ([`llaves`](../tools/lunarbar/src/llaves.rs)). Se comprueba: SHA-384 de la
  raíz = la huella; los dos avales firmados por esa raíz, del uso correcto,
  al día; serie de firma no más baja que la más alta que vio el faro.
- **Transcripción**: `h` = SHA-384 de `"eshell-1"` y de cada parte tal como
  viajó, en orden, cada una precedida de su longitud: el mensaje 1, el 2 sin
  la firma, la firma de B, y `ctB`. `h₂` es el valor tras el mensaje 2 sin
  la firma; `h₃`, tras `ctB`.
- **Firmas**: con la llave de firma de su aval, sobre
  `"eshell-1 firma B\n" ‖ h₂` y `"eshell-1 firma A\n" ‖ h₃`. Los prefijos
  no coinciden con los del faro (`eclipse-faro-5`) ni con los de los avales
  (`eclipse-aval-1`).
- **Claves**: `prk = HKDF-Extract(sal = h₃, sE ‖ sA ‖ sB)`; secretos de
  tráfico de 48 bytes `HKDF-Expand(prk, "eshell-1 a>b" | "eshell-1 b>a")`.
  Cada uno da su clave AES-256 (`"clave"`) y el siguiente secreto
  (`"siguiente"`).
- **Registros**: AES-256-GCM, nonce = 4 ceros ‖ contador de 64 bits, sin
  repetir nunca; datos asociados = la longitud. Contenido: tipo (1 byte) y
  datos. Tipos: `ABRE` (1), `RESPUESTA` (2), `DATOS` (3), `ERROR` (4),
  `TAMAÑO` (5), `FIN` (6), `NUEVA_CLAVE` (7).
- **Nueva clave**: cada 1 GiB, 2²⁰ registros o 1 h, quien envía manda
  `NUEVA_CLAVE` y pasa al siguiente secreto; el contador vuelve a 0.
- **Versión**: si B no habla la versión de A contesta `"ESH?"` y la suya, y
  cierra; A dice cuál habla cada una.

Un fallo en el saludo cierra la conexión sin decir por qué al otro lado; el
registro sí lo dice. Tras el saludo, ya dentro del canal cifrado, A pide con
`ABRE` una terminal (modo 0), una orden (1) o la pantalla (2,
`eshell --wayland`), y B contesta `RESPUESTA`: 0 si entra, o por qué
no (1 no conocida, 2 sin «puede entrar», 3 sesiones llenas, 4 no se abrió,
5 no ofrece pantalla: una Eclipse minimal sin Wayland). Solo quien ha probado ser quien dice llega a saberlo.

## La pantalla: `eshell --wayland`

`eshell --wayland taller-rtx` abre en una ventana el escritorio de la otra
máquina y le presta el teclado y el ratón; sin `--wayland`, eshell es
consola, como ssh. Va por el mismo canal y con el mismo permiso: basta con
que la otra te tenga como conocida y con «puede entrar». No pide aceptar al
otro lado. Una Eclipse minimal (sin Wayland) contesta «no ofrece pantalla».

- **Al otro lado**: el servidor busca el escritorio en
  `/run/user/<uid>/wayland-N` (primero el de root) y arranca allí
  `lunarpanel --eshell-pantalla`, que captura la salida con
  `ext-image-copy-capture` (labwc ≥ 0.9) o, si no lo hay,
  `wlr-screencopy`, y escribe con `zwp_virtual_keyboard_v1` y
  `wlr-virtual-pointer`. Al teclado le da el mapa de teclas de este lado.
- **Por el canal**: solo las zonas que cambian (teselas de 64 px dentro del
  daño que dice el compositor, a lo sumo 64 por cuadro), en BGRA comprimido
  con LZ4. El siguiente cuadro sale cuando el visor ha pintado el anterior,
  así que una red lenta da menos cuadros, no retraso.
- **El visor**: una ventana Wayland normal, con la pantalla ajustada debajo
  de una barra con nombre, huella, salida, escala, cuadros por segundo y
  Mb/s. Hacer clic presta el teclado; Ctrl+Alt+Fin lo devuelve; F11 pone
  pantalla completa. Al perder el foco suelta las teclas que hubiera
  pulsadas. Cerrar la ventana cierra la sesión.
- **Todavía no**: vídeo por la GPU (NVENC H.264/AV1), portapapeles, sonido,
  varias pantallas (va la primera salida) y pedir permiso al otro lado.

Mensajes dentro de `DATOS` (tipo de 1 byte, longitud de 32 bits, contenido):
`Salida`, `Zona`, `Cuadro`, `Aviso` y `Teclado` de B a A; `Tecla`, `Mods`,
`Puntero`, `Boton`, `Rueda` y `Listo` de A a B. Las medidas se comprueban
(lado ≤ 8192, zona dentro de la salida, LZ4 que da justo el tamaño dicho)
antes de tocar memoria.

## Registro

`/var/log/eshell.log`, una línea por suceso separada por tabuladores, con fecha, suceso
(`entra`, `sale`, `rechazada`, `cortada`), nombre, huella, IP y el motivo o la
duración; solo root lo lee. `lunarmon` lo muestra en la pestaña ACCESOS
(`lunarmon --accesos`) con las sesiones abiertas (`/run/eclipse/eshell`).
