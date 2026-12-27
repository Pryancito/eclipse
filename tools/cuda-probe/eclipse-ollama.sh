#!/bin/sh
# Eclipse OS: wrapper that launches ollama preferring cuda_v* runners when available.
#
# `serve` first has cuda-sm check every GPU, and leaves out the ones that
# compute wrong: a model on one of those answers GGGG and no error is seen
# anywhere. With none left ollama runs on the CPU. CUDA_VISIBLE_DEVICES or
# ECLIPSE_GPU_CHECK=0 in the environment skips the check.
set -eu

if [ -x /usr/local/bin/ollama ]; then
  OLLAMA=/usr/local/bin/ollama
elif command -v ollama >/dev/null 2>&1; then
  OLLAMA=$(command -v ollama)
else
  echo "ollama not found in PATH or /usr/local/bin" >&2
  exit 1
fi

BINDIR=$(dirname "$OLLAMA")
LIBDIR=$(CDPATH= cd "$BINDIR/../lib/ollama" 2>/dev/null && pwd || true)

# If CUDA runners exist, default to the detected cuda_v* runner.
if [ -d "$LIBDIR" ]; then
  for d in "$LIBDIR"/cuda_v*; do
    if [ -d "$d" ] && [ -e "$d/libggml-cuda.so" ]; then
      runner=$(basename "$d")
      export OLLAMA_LLM_LIBRARY=${OLLAMA_LLM_LIBRARY:-$runner}
      break
    fi
  done
fi

CUDA_SM=${CUDA_SM:-/usr/bin/cuda-sm}
# The GPUs that compute right, from the last check that found one that does not.
GPUS=${ECLIPSE_GPUS:-/var/lib/eclipse/ollama-gpus}
case "${1:-} ${OLLAMA_LLM_LIBRARY:-}" in
  "serve cuda"*)
    if [ -z "${CUDA_VISIBLE_DEVICES+set}" ] && [ "${ECLIPSE_GPU_CHECK:-1}" != 0 ] && [ -x "$CUDA_SM" ]; then
      # At boot the GPUs may not be ready for CUDA yet: a check that could
      # not tell is made again. When it never can, the last one that could
      # answers, so that a GPU known to be bad is not used meanwhile.
      try=1
      while :; do
        status=0
        good=$("$CUDA_SM" --healthy) || status=$?
        case $status in 0 | 1) break ;; esac
        [ "$try" -lt "${ECLIPSE_GPU_CHECK_TRIES:-4}" ] || break
        try=$((try + 1))
        sleep "${ECLIPSE_GPU_CHECK_WAIT:-3}"
      done
      case $status in
        0)
          rm -f "$GPUS" 2>/dev/null || true
          echo "eclipse-ollama: every GPU computes right" >&2
          ;;
        1)
          # -1 is no GPU at all for CUDA.
          export CUDA_VISIBLE_DEVICES="${good:--1}"
          { mkdir -p "${GPUS%/*}" && echo "$CUDA_VISIBLE_DEVICES" >"$GPUS"; } 2>/dev/null || true
          echo "eclipse-ollama: a GPU computes wrong (see above); ollama gets ${good:-only the CPU}" >&2
          ;;
        *)
          if [ -s "$GPUS" ]; then
            CUDA_VISIBLE_DEVICES=$(cat "$GPUS")
            export CUDA_VISIBLE_DEVICES
            echo "eclipse-ollama: the GPUs could not be checked (status $status); ollama gets what the last check gave it: $CUDA_VISIBLE_DEVICES" >&2
          elif [ "$status" = 3 ]; then
            export CUDA_VISIBLE_DEVICES="${good:--1}"
            echo "eclipse-ollama: a GPU computes wrong and another could not be checked; ollama gets ${good:-only the CPU}" >&2
          else
            echo "eclipse-ollama: the GPUs could not be checked (status $status); ollama gets them all" >&2
          fi
          ;;
      esac
    fi
    ;;
esac

exec "$OLLAMA" "$@"
