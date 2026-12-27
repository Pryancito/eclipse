# CUDA en Eclipse OS

**Español** · [English](README-cuda.en.md)

Eclipse publica los mismos dispositivos de carácter que `nvidia.ko` en Linux
para que un `libcuda.so` de la misma versión que el RM hable con el Resource
Manager enlazado en el núcleo. El hatch de arranque es **`nvidia.cuda`**.

## Arranque

En la cmdline de `rboot.conf` (ESP):

```
nvidia.cuda
```

Equivale a encender `nvidia.nvidiactl` y `nvidia.uvm`. Se puede apagar solo
UVM con `nvidia.cuda:nvidia.uvm=0`. La imagen de producto
(`zCore/rboot.conf`) lo lleva por defecto; quítalo (`nvidia.cuda=0`) en
máquinas sin GPU NVIDIA de cómputo.

## Nodos

| Nodo | Major | Rol |
|------|-------|-----|
| `/dev/nvidiactl` | 195:255 | Control RM: versión, CARD_INFO, Alloc/Free/Control, MAP, eventos |
| `/dev/nvidiaN` | 195:N | Una por GPU con `attach_gpu` OK |
| `/dev/nvidia-uvm` | 510 | UVM: `cuInit` + `cuCtxCreate` + memoria managed (ver abajo) |

Versión fijada: **580.178.04** (`open-gpu-kernel-modules` + `gsp.bin`). Tiene
que coincidir con el `libcuda.so` del rootfs.

## Userspace en el ISO

`cargo image` instala (salvo `ECLIPSE_NVIDIA_USERSPACE=0`):

- `libcuda.so.1`, `libnvidia-ptxjitcompiler`, `libnvidia-ml`, `nvidia-smi`
- `libnvcuvid` (NVDEC), `libnvidia-opticalflow`, `libnvidia-encode` (NVENC)
- glibc Ubuntu 26.10 + `/lib64/ld-linux-x86-64.so.2` (libcuda es glibc)
- `/usr/bin/cuda-probe` — `cuInit` → devices → context → alloc/memset → **launch PTX**
- `/usr/bin/cuda-status` — hatch + nodos + libcuda (`-p` lanza el probe)
- `cuda-probe -v` — NVDEC y NVENC en cada GPU (ver «Vídeo» abajo)

No hace falta cuBLAS del sistema: el runner de Ollama trae sus libs CUDA y
habla con este `libcuda` (driver API).

## Qué cubre el kernel hoy

**nvidiactl:** `CHECK_VERSION_STR`, `CARD_INFO`, `SYS_PARAMS`, `REGISTER_FD`,
OS events, `RM_ALLOC`/`FREE`/`CONTROL`/`DUP`/`SHARE`, `RM_MAP_MEMORY` + mmap,
`RM_UNMAP_MEMORY`, `RM_VID_HEAP_CONTROL` (VRAM de `cuMemAlloc`),
`RM_ALLOC_MEMORY` de OS descriptor, etc.

**nvidia-uvm (servidos):** `INITIALIZE`, `MM_INITIALIZE`, `PAGEABLE_MEM_ACCESS`,
`REGISTER`/`UNREGISTER_GPU`, range groups, GPU VA space, channels, external
map/unmap/free, semaphore pool (+ mmap CPU), SKED reflected, `VALIDATE_VA_RANGE`,
`PAGEABLE_MEM_ACCESS_ON_GPU`, `POPULATE_PAGEABLE`, `DISCARD`,
`CLEAN_UP_ZOMBIE_RESOURCES`, `CLEAR_ALL_ACCESS_COUNTERS`, `ALLOC_DEVICE_P2P`
(responde `NOT_SUPPORTED`, como en Linux una GPU sin device P2P) y los
`UVM_TOOLS_*` de `/dev/nvidia-uvm` (leer y escribir memoria managed, tabla de
UUID, vaciar eventos). Desmapear, o volver a mapear, solo una parte de un
mapeo externo conserva el resto, como en Linux; aquí el RM lo rehace, así que
la GPU no debe estar usando ese resto en ese instante.

**Memoria managed (`cudaMallocManaged`, `cuMemAllocManaged`):** el mmap de la
UVM crea páginas de sistema fijadas (pinned) que la CPU y cada GPU con GPU VA
space mapean en la misma dirección (memoria del RM con OS descriptor, como
`cuMemHostRegister`), también en las GPU que registran su VA space después.
La GPU las lee por PCIe (snooped), sin copias ni faults. `cudaMemAdvise`
(preferred location, accessed-by, read duplication), range groups y
system-wide atomics se validan como en uvm.c y se guardan. El rango se libera
cuando la CPU lo desmapea (en la siguiente llamada a la UVM).

`cudaMemPrefetchAsync` (`UVM_MIGRATE`) hacia una GPU mueve a su VRAM los bloques
de 2 MiB que toca. Cada uno vuelve a la memoria del sistema cuando la CPU lo
toca (un fault, o el kernel al leerlo en una syscall) o con un prefetch a la
CPU. El RM copia con el copy engine y rehace el mapeo con los canales de ese GPU
VA space parados un momento, porque aquí no se atienden los faults de la GPU.
Está apagado de serie: el prefetch acaba bien y no mueve nada. Lo enciende
`echo Y > /sys/module/nvidia/parameters/uvm_migrate`, para la memoria que se reserve
desde entonces. Por sí solo está probado en la máquina real hasta 1 GiB, pero con él
encendido de serie los modelos de ollama contestaban `????` y con él apagado no
(2026-12-27); la causa no se conoce todavía.
`dmesg | grep UVM_MIGRATE` dice el primer bloque que se movió, o por qué no.
`cuda-managed` (en la imagen, `tools/cuda-probe/cuda-managed.c`) lo prueba en la
máquina real: velocidad por PCIe y en VRAM, contenido a la ida y a la vuelta, y
kernels trabajando mientras los bloques se mueven.

Límites frente a Linux:

- Solo se mueve lo que un prefetch pide; un kernel que lee memoria managed sin
  prefetch la lee por PCIe.
- Solo se mueve un rango que mapea una única GPU. Con dos GPU con contexto en
  el mismo proceso se queda en la memoria del sistema (`CUDA_VISIBLE_DEVICES`
  con una sola lo evita).
- Se reserva y fija entera en el mmap (no bajo demanda) y esas páginas siguen
  reservadas mientras los datos están en VRAM: no hay oversubscription. Sin VRAM
  libre, el prefetch acaba bien y la memoria se queda donde estaba.

**P2P entre GPUs:** `cuDeviceCanAccessPeer` es la respuesta del RM
(`p2pGetCapsStatus`), y la primera vez que dos GPUs se registran en la UVM el
log lo dice con el motivo (`[nvidia-uvm] P2P ... no (reads NOT_SUPPORTED...)`).
`UVM_ENABLE_PEER_ACCESS`/`DISABLE` se sirven como en Linux: solo para una pareja
que el RM deja ir por PCIe. En GeForce el RM suele decir que no también en
Linux; `nvidia.registry=ForceP2P=0x11` (como `NVreg_RegistryDwords`) le pide
que lo intente. Sin P2P, `cuMemcpyPeer` copia pasando por la memoria del
sistema. `cuda-probe -d` prueba las dos cosas (paso `peer`).

**Esperas que duermen** (`CU_EVENT_BLOCKING_SYNC`, `CU_CTX_SCHED_BLOCKING_SYNC`):
libcuda pone un NON_STALL_INTERRUPT tras el trabajo y duerme en el fichero de
un OS event. En Linux lo despierta la ISR del RM al llegar la MSI; aquí el RM
no tiene interrupción, así que mientras alguien espera un OS event el núcleo
le pide al RM que atienda las interrupciones nonstall pendientes (el mismo
`intrServiceNonStall_HAL` de `rm_isr`): cada 100 µs justo tras empezar a
esperar, alargando hasta cada 4 ms si no llega ninguna. `dmesg | grep nonstall`
dice la primera que atendió, o que alguien esperó 2 s sin ver ninguna.

**Vídeo (NVDEC/NVENC):** la imagen trae `libnvcuvid` (NVDEC, con
`libnvidia-opticalflow`) y `libnvidia-encode` (NVENC), de los paquetes de
Ubuntu `libnvidia-decode-580` y `libnvidia-encode-580` de la misma versión que
el RM, como libcuda. Solo necesitan glibc y hablan con el RM por
`/dev/nvidiactl`: los motores NVDEC/NVENC los reparte GSP-RM, así que el
kernel no necesita nada más. Sin GPU NVIDIA, o sin `nvidia.cuda` en la
cmdline, no hacen nada. `libvdpau_nvidia` no se incluye porque necesita X11.
`cuda-probe -v` lo comprueba en cada GPU: pide a NVDEC sus capacidades
(H.264, HEVC, VP9, AV1) y abre una sesión NVENC en el contexto CUDA de la GPU.
Es lo que usan `ffmpeg -hwaccel cuda` y `-c:v h264_nvenc`/`hevc_nvenc`
(`apt-get install ffmpeg`).

**Reservas dispersas** (`UVM_MAP_EXTERNAL_SPARSE`, los arrays con
`CUDA_ARRAY3D_SPARSE`): donde el programa no ha puesto memoria la GPU lee ceros
y lo que escribe se pierde, sin fallar. El RM lo hace con una reserva virtual
`NVOS32_ALLOC_FLAGS_SPARSE`.

**Profilers** (`/dev/nvidia-uvm-tools`, minor 1): las colas de eventos y los
contadores que abren CUPTI y Nsight para la memoria managed, con las dos
versiones de `UvmEventEntry`. Llegan los movimientos de bloques en los dos
sentidos y los faults de la CPU que traen uno de vuelta (sin `pc` ni marcas de
tiempo de la GPU). Los demás eventos se pueden pedir y no llegan nunca, porque
aquí no ocurren: faults de la GPU, thrashing, eviction, read duplication.

**Aún no:** page tables UVM propias / GPU page faults / HMM.

## Prueba en la máquina

```sh
cuda-status          # hatch + /dev/nvidia* + libcuda
cuda-status -p       # lo anterior y cuda-probe completo
# o:
cuda-probe
nvidia-smi -L
dmesg | grep -E 'nvidia-uvm|nvidiactl|mmap'
```

**`cuda-stress`** (`tools/cuda-probe/cuda-stress.c`, **no viaja en la imagen**:
se compila en la máquina con `cc -O2 -o /tmp/cuda-stress
tools/cuda-probe/cuda-stress.c -ldl`) es para cuando un modelo responde basura
(`????`, `prediction aborted`) sin que CUDA diga nada. Donde el probe prueba
cada cosa una vez, éste usa los mismos buffers una y otra vez como hace
llama.cpp: copias fijadas, write-combined, registradas, escritas por la GPU y
paginables; una carga del tamaño de un modelo (4 GiB por defecto, en reservas
de 512 MiB, y **una sola reserva de más de 4 GiB**, que es la forma que ggml
le da a los pesos: escrita entera, releída entera y luego trabajada por
kernels al principio, a los dos lados de la marca de los 4 GiB y al final);
y lo que de verdad hace generar — una cadena de lanzamientos
dependientes por «ficha», la misma cadena **replicada desde un grafo CUDA**
(lo que hace ollama con `USE_GRAPHS=1`) y un kernel largo. La aritmética es
entera y exacta, así que un solo bit mal se ve y se dice en qué ronda, en qué
byte y de qué ronda anterior venía. También reserva, usa y libera memoria una
y otra vez (`reuse`: las mismas direcciones con otra memoria detrás), y hace crecer un
pool como el de llama.cpp mientras hay kernels trabajando en él (`pool`), y carga
como llama.cpp sin mmap, con cuatro buffers fijados y eventos de CUDA (`ring`);
con un tercer argumento, el fichero del modelo, compara la GPU con el fichero.

**`cuda-sm`** (`tools/cuda-probe/cuda-sm.c`) comprueba que todos los
procesadores (SM) de cada GPU calculan lo mismo: enteros, coma flotante, tensor
cores, memoria compartida, memoria local y llamadas. Si un bloque sale mal, dice
en qué SM se ejecutó, y si un paso acaba en error busca en
qué SM ocurre (`cuda-sm 3 calls hold` pasa solo esos pasos). Mal siempre en el mismo SM y sin tocar memoria apunta a
la tarjeta; mal solo en `local` o `calls`, a la memoria que mapea el kernel.
Va en la imagen (`/usr/bin/cuda-sm`): `eclipse-ollama serve` pasa antes
`cuda-sm --healthy`, unos segundos por GPU, y no le da a ollama las que calculan
mal (lo dice en `/tmp/ollama.log`; sin ninguna buena, usa la CPU). Si no puede
comprobarlas lo repite unas veces, y al final se queda con lo que dijo la última
prueba que encontró una mala (`/var/lib/eclipse/ollama-gpus`).
`CUDA_VISIBLE_DEVICES` o `ECLIPSE_GPU_CHECK=0` se saltan la prueba.

**`ggml-ops`** (`tools/cuda-probe/ggml-ops.c`) carga las bibliotecas que instala
ollama y le pide a la GPU una operación cada vez (matriz cuantizada por N
columnas, cuBLAS, flash attention), con la respuesta de la CPU al lado: dice qué
filas y columnas salen mal y si cambian de una pasada a otra. El grupo `model`
ejecuta un modelo entero de la familia Qwen2 (el fichero va detrás de la
tarjeta) en la CPU y en la GPU y los compara capa a capa: la primera línea mala
dice qué operación se rompe. Con `GGML_CUDA_DISABLE_FUSION=1` compara todos los
tensores; sin él, solo lo que cada capa pasa a la siguiente.

**`ollama-diag.sh`** (en la misma carpeta) hace las dos cosas de una vez: pasa
`cuda-stress` con el fichero del modelo y luego le hace la misma pregunta al
modelo cambiando un solo sospechoso cada vez (flash attention, grafos, el pool, el tamaño del lote, la otra
tarjeta, la mitad de las capas, contexto, mmap, CUDA 12...). La línea en la que
la respuesta pasa a ser buena dice qué falla. `direct-0` y `direct-1` arrancan el
`llama-server` de ollama sin ollama, en cada tarjeta. También suma el fichero del modelo
antes y después (su nombre es su suma) y recoge los mensajes del disco. Todo queda en
`/tmp/ollama-diag/report.txt`.

Con `BOOTTRACE=cuda-probe` en cmdline, `/proc/bootprofile` lista syscalls
fallidas del probe (p.ej. detrás de `CUDA_ERROR_OPERATING_SYSTEM` 304).

Salida esperada al final: `OK: CUDA works on GPU 0 (init, memory, launch)`.

`cuda-probe -d` va más allá, en cada GPU: lo que el runner de Ollama
(llama.cpp) le pide, con la respuesta comprobada exacta y lo que cuesta. Copias
de 64 MiB (memoria normal, `cuMemAllocHost`, `cuMemHostRegister` en un stream y
un fichero mapeado como llama.cpp mapea el modelo) con sus MB/s; el pool de
llama.cpp (una reserva de 32 GiB con memoria mapeada a trozos por
`cuMemCreate`/`cuMemMap`); kernels de muchos bloques, reducciones con shuffles
y memoria compartida, 64 KiB de compartida dinámica, memoria local, atómicos,
`dp4a`, tensor cores int8 y f16, un CUDA graph; y la latencia de lanzar un
kernel y de esperarlo, dando vueltas y durmiendo (`CU_EVENT_BLOCKING_SYNC`, que
para despertar necesita la interrupción nonstall de la GPU, ver arriba). Una respuesta mal dice
dónde; una GPU que no termina se nombra a los 60 s en vez de colgar. Los
kernels están en `tools/cuda-probe/kernels.cu` y viajan como PTX en
`kernels_ptx.h` (`gen-kernels.sh` lo regenera). En una 2060 SUPER con Linux,
como referencia: copias de 6 a 12 GB/s, lanzar unos 3-5 µs y lanzar y esperar
unos 10-20 µs.

## Ollama (opcional)

**No** va en la imagen por defecto. Quien lo quiera:

```sh
apt-get install -y curl zstd ca-certificates   # si aún no están
install-ollama-cuda                 # → /usr/local (oficial .tar.zst + cuda_v*)
cuda-status
```

El script deja además el servicio de eclipse-init
`/etc/eclipse/services/ollama.service` (`eclipse-ollama serve`, `respawn`, log
en `/tmp/ollama.log`): `ollama serve` se lanza en cada arranque y el init lo
relanza si muere, así que `killall ollama` solo lo reinicia. El init lee sus
servicios al arrancar, de modo que la primera vez es en el siguiente arranque;
el script imprime cómo lanzarlo ya. `install-ollama-cuda --service` solo
reescribe el servicio, sin descargar nada; `OLLAMA_SERVICE=0` no lo escribe;
para quitarlo, borrar el fichero.

El binario oficial es **glibc** (no musl). Usa el mismo runtime Ubuntu que
`libcuda` (`/lib64/ld-linux-x86-64.so.2` + `libresolv` en
`/usr/lib/x86_64-linux-gnu`). El script reinstala esas piezas si faltan.

**No** uses Alpine `gcompat`: sustituye el loader glibc y falla con
`Error relocating …: fcntl64: symbol not found`. Si el loader quedó
apuntando a gcompat:

```sh
install-ollama-cuda   # restaura loader + libresolv y re-verifica ollama --version
```

Build opcional con el overlay ya metido: `ECLIPSE_OLLAMA_CUDA=1 cargo image …`
(cache en `ignored/ollama-cache`). Sin runners `cuda_v*`, `ollama ps` queda en
**100% CPU** aunque `cuda-probe` pase.

## Código

- [`linux-object/src/fs/devfs/nvidia.rs`](../linux-object/src/fs/devfs/nvidia.rs)
- [`linux-object/src/fs/devfs/nvidia_uvm.rs`](../linux-object/src/fs/devfs/nvidia_uvm.rs)
- [`tools/cuda-probe/`](../tools/cuda-probe/)
- [`xtask/src/linux/nvidia_userspace.rs`](../xtask/src/linux/nvidia_userspace.rs)
- Hatch: [`zCore/src/main.rs`](../zCore/src/main.rs) (`nvidia.cuda`)
