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
case "${1:-} ${OLLAMA_LLM_LIBRARY:-}" in
  "serve cuda"*)
    if [ -z "${CUDA_VISIBLE_DEVICES+set}" ] && [ "${ECLIPSE_GPU_CHECK:-1}" != 0 ] && [ -x "$CUDA_SM" ]; then
      status=0
      good=$("$CUDA_SM" --healthy) || status=$?
      if [ "$status" = 1 ]; then
        # -1 is no GPU at all for CUDA.
        export CUDA_VISIBLE_DEVICES="${good:--1}"
        echo "eclipse-ollama: a GPU computes wrong (see above); ollama gets ${good:-only the CPU}" >&2
      elif [ "$status" != 0 ]; then
        echo "eclipse-ollama: the GPUs could not be checked (status $status); ollama gets them all" >&2
      fi
    fi
    ;;
esac

exec "$OLLAMA" "$@"
