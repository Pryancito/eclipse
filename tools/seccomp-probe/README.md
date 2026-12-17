# seccomp-probe

Sonda de seccomp: si un proceso que renuncia a unas syscalls de verdad ha
renunciado a ellas. Binario estático de musl, en la imagen como
`/bin/seccomp-probe`. Sale con el número de comprobaciones que fallan.

```sh
seccomp-probe
```

Comprueba las cuatro salidas de un filtro (`ERRNO`, `TRAP`, `KILL_THREAD`,
`KILL_PROCESS`), el modo estricto, la herencia por `fork`, `execve` y
`SECCOMP_FILTER_FLAG_TSYNC`, que un segundo filtro no afloja el primero, y un
filtro con la forma del de OpenSSH, sin el que `sshd` (10.4 o posterior) no
atiende a nadie.

Todo lo que pide lo cumple Linux: `make linux && ./seccomp-probe-linux` ha de
dar `0 failed`. Un FAIL solo en Eclipse es un fallo de Eclipse.

El núcleo: `linux-object/src/seccomp.rs` (los filtros),
`linux-syscall/src/task/seccomp.rs` (cómo se ponen) y `seccomp_refuses` en
`loader/src/linux.rs` (dónde se preguntan).
