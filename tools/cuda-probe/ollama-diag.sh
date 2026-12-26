#!/bin/sh
# Eclipse OS: why does this model answer garbage ("????") on the GPU?
#
# One run, one report. First the bytes: cuda-stress with the model's own file.
# Then the model itself, asked the same question by an `ollama serve` of its
# own, once per suspect with only that suspect changed. The line where the
# answer turns good names what is broken. In between, ggml-ops: ollama's own
# kernels, one operation at a time, against the CPU's answer.
#
#   ollama-diag.sh [MODEL]        (qwen2.5-coder:7b)
#
# The ollama already running is only asked to unload its models, which would
# not fit on the card beside ours. Nothing is installed; everything goes in
# $OUT (/tmp/ollama-diag).
#
#   OLLAMA_MODELS   where the models are, when it is not found by itself
#   PORT            of our own server (11499)
#   WAIT            seconds one answer may take (300)
#   ONLY            only the variants named, e.g. ONLY="as-is no-flash"
#                   (ONLY=none: no model at all)
#   SKIP_STRESS=1   without cuda-stress
#   SKIP_SM=1       without cuda-sm
#   SKIP_OPS=1      without ggml-ops
#   OPS             only the groups named, e.g. OPS=model
set -u

MODEL=${1:-qwen2.5-coder:7b}
OUT=${OUT:-/tmp/ollama-diag}
PORT=${PORT:-11499}
WAIT=${WAIT:-300}
ONLY=${ONLY:-}
RAW=${RAW:-https://raw.githubusercontent.com/Pryancito/eclipse/master/tools/cuda-probe}
REPORT=$OUT/report.txt
SERVER=

mkdir -p "$OUT" || exit 1
: >"$REPORT"
say() { printf '%s\n' "$*" | tee -a "$REPORT"; }

stop_server() {
  [ -n "$SERVER" ] || return 0
  kill "$SERVER" 2>/dev/null
  n=0
  while kill -0 "$SERVER" 2>/dev/null && [ $n -lt 20 ]; do
    sleep 1
    n=$((n + 1))
  done
  kill -9 "$SERVER" 2>/dev/null
  wait "$SERVER" 2>/dev/null
  SERVER=
}
trap stop_server EXIT
trap 'exit 130' INT TERM

for tool in curl ollama; do
  command -v $tool >/dev/null 2>&1 || {
    echo "ollama-diag: no $tool" >&2
    exit 1
  }
done

# --- where the model is ----------------------------------------------------
name=${MODEL%%:*}
tag=${MODEL#*:}
[ "$tag" = "$MODEL" ] && tag=latest
case $name in
  */*) ref=$name/$tag ;;
  *) ref=library/$name/$tag ;;
esac
logged=$(sed -n 's/.*OLLAMA_MODELS:\([^ ]*\).*/\1/p' /tmp/ollama.log 2>/dev/null | tail -1)
MODELS=
for dir in "${OLLAMA_MODELS:-}" "$logged" "${HOME:-/root}/.ollama/models" /root/.ollama/models \
  /.ollama/models /usr/share/ollama/.ollama/models; do
  if [ -n "$dir" ] && [ -f "$dir/manifests/registry.ollama.ai/$ref" ]; then
    MODELS=$dir
    break
  fi
done
if [ -z "$MODELS" ]; then
  echo "ollama-diag: $MODEL is not here (ollama pull $MODEL, or set OLLAMA_MODELS)" >&2
  exit 1
fi
digest=$(tr '{' '\n' <"$MODELS/manifests/registry.ollama.ai/$ref" |
  grep 'application/vnd.ollama.image.model"' | sed -n 's/.*sha256:\([0-9a-f]*\).*/\1/p' | head -1)
BLOB=$MODELS/blobs/sha256-$digest

say "== machine"
say "date      $(date)"
say "kernel    $(uname -a)"
say "ollama    $(ollama --version 2>&1 | tr '\n' ' ')"
say "model     $MODEL  $BLOB"
(nvidia-smi 2>&1 || true) >"$OUT/nvidia-smi.txt"
sed -n 1,30p "$OUT/nvidia-smi.txt" >>"$REPORT"

# Makes room on the card: keep_alive 0 is how a model is unloaded.
for loaded in $(curl -s -m 10 http://127.0.0.1:11434/api/ps 2>/dev/null |
  grep -o '"model":"[^"]*"' | cut -d'"' -f4); do
  say "unloading $loaded from the ollama already running"
  curl -s -m 60 http://127.0.0.1:11434/api/generate \
    -d "{\"model\":\"$loaded\",\"keep_alive\":0}" >/dev/null
done

# --- the file --------------------------------------------------------------
# Its name is its sum. Before and after the GPU has worked: a read that comes
# out wrong only afterwards is memory somebody else wrote over.
sum_file() {
  got=$(sha256sum "$BLOB" 2>&1 | cut -d' ' -f1)
  if [ "$got" = "$digest" ]; then
    say "the model's file, $1: as its name says"
  else
    say "the model's file, $1: WRONG, reads as $got"
  fi
}
say ""
say "== the file"
sum_file before

# fetch FILE: beside this script, or from the repository into $OUT.
fetch() {
  if [ -f "$(dirname "$0")/$1" ]; then
    echo "$(dirname "$0")/$1"
  else
    curl -fsSL -o "$OUT/$1" "$RAW/$1" && echo "$OUT/$1"
  fi
}

# --- the bytes -------------------------------------------------------------
if [ -z "${SKIP_STRESS:-}" ]; then
  say ""
  say "== cuda-stress"
  src=$(dirname "$0")/cuda-stress.c
  # An older one beside this script has not the steps this needs.
  if ! grep -q 'static int pool(' "$src" 2>/dev/null; then
    src=$OUT/cuda-stress.c
    curl -fsSL -o "$src" "$RAW/cuda-stress.c" || src=
  fi
  if [ -n "$src" ] && cc -O2 -o "$OUT/cuda-stress" "$src" -ldl 2>"$OUT/cc.txt"; then
    "$OUT/cuda-stress" 30 4096 "$BLOB" 2>&1 | tee -a "$REPORT"
  else
    say "not built (see $OUT/cc.txt): skipped"
  fi
fi

# --- each SM ---------------------------------------------------------------
if [ -z "${SKIP_SM:-}" ]; then
  say ""
  say "== cuda-sm"
  src=$(fetch cuda-sm.c)
  if [ -n "$src" ] && cc -O2 -o "$OUT/cuda-sm" "$src" -ldl 2>"$OUT/cc-sm.txt"; then
    CUDA_LOG_FILE=stderr "$OUT/cuda-sm" 5 2>&1 | tee -a "$REPORT"
  else
    say "not built (see $OUT/cc-sm.txt): skipped"
  fi
fi

# --- each operation --------------------------------------------------------
# ops GROUP DEVICE [VAR=VALUE ...]
ops() {
  group=$1
  device=$2
  shift 2
  status=0
  case " ${OPS:-$group} " in *" $group "*) ;; *) return 0 ;; esac
  say "-- $group, GPU $device $*"
  # The driver and cuBLAS say why a call failed only when asked to.
  env LD_LIBRARY_PATH="$OLLAMA_LIB:$CUDA_LIB" CUDA_LOG_FILE=stderr \
    CUBLAS_LOGERROR_DBG=1 CUBLAS_LOGWARN_DBG=1 CUBLAS_LOGDEST_DBG=stderr "$@" \
    "$OUT/ggml-ops" "$OLLAMA_LIB" "$CUDA_LIB/libggml-cuda.so" "$group" "$device" "$BLOB" >"$OUT/ops-$group-$device.txt" 2>&1
  status=$?
  cut -c1-300 "$OUT/ops-$group-$device.txt" | head -250 | tee -a "$REPORT"
  [ $status -le 1 ] || say "ended with status $status"
}

if [ -z "${SKIP_OPS:-}" ]; then
  say ""
  say "== ggml-ops"
  OLLAMA_LIB=
  for dir in /usr/local/lib/ollama /usr/lib/ollama; do
    [ -f "$dir/cuda_v13/libggml-cuda.so" ] && OLLAMA_LIB=$dir && break
  done
  CUDA_LIB=$OLLAMA_LIB/cuda_v13
  src=$(fetch ggml-ops.c)
  if [ -z "$OLLAMA_LIB" ]; then
    say "no cuda_v13/libggml-cuda.so of ollama's found: skipped"
  elif [ -z "$src" ] || ! cc -O2 -o "$OUT/ggml-ops" "$src" -ldl -lm 2>"$OUT/cc-ops.txt"; then
    say "not built (see $OUT/cc-ops.txt): skipped"
  else
    ops mmq 0
    ops mmq 1
    ops flash 0
    ops flash 1
    # Apart, as the first error ends the program.
    failed=
    for group in blas-f32 blas-f16 attention; do
      ops "$group" 0
      [ $status -le 1 ] || [ -n "$failed" ] || failed=$group
    done
    for group in blas-f32 blas-f16 attention; do
      ops "$group" 1
    done
    # The model itself, layer by layer: each operation apart, and then joined
    # as llama.cpp runs them.
    ops model 0 GGML_CUDA_DISABLE_FUSION=1
    ops model 0
    ops model 1 GGML_CUDA_DISABLE_FUSION=1
    ops model 1
    # Once more with every call into the driver written down, for the last ones
    # before an error.
    trace=$(fetch nvtrace.c)
    if [ -n "$failed" ] && [ -n "$trace" ] &&
      cc -O2 -shared -fPIC -o "$OUT/nvtrace.so" "$trace" -ldl 2>>"$OUT/cc-ops.txt"; then
      ops "$failed" 0 NVTRACE="$OUT/nvtrace.txt" LD_PRELOAD="$OUT/nvtrace.so"
      say "-- driver calls that did not answer 0"
      grep -E '^[^<]*< ioctl' "$OUT/nvtrace.txt" | grep -vE ' = 0( status 0(x0)?)?$' | tail -30 | tee -a "$REPORT"
      say "-- the last driver calls"
      grep -v 'sched_yield' "$OUT/nvtrace.txt" | tail -60 >>"$REPORT"
    fi
  fi
fi

# --- the model -------------------------------------------------------------
good=
wrong=
QUESTION='What is the capital of France? Answer with one word.'
ASKED=$MODEL
PROMPT=$QUESTION

# ask NAME OPTIONS [VAR=VALUE ...]
ask() {
  what=$1
  options=$2
  shift 2
  if [ -n "$ONLY" ]; then
    case " $ONLY " in *" $what "*) ;; *) return 0 ;; esac
  fi
  log=$OUT/$what.log
  env CUDA_LOG_FILE=stderr CUBLAS_LOGERROR_DBG=1 CUBLAS_LOGWARN_DBG=1 CUBLAS_LOGDEST_DBG=stderr \
    OLLAMA_HOST=127.0.0.1:"$PORT" OLLAMA_MODELS="$MODELS" HOME="${HOME:-/root}" \
    OLLAMA_DEBUG=1 "$@" ollama serve >"$log" 2>&1 &
  SERVER=$!
  n=0
  until curl -s -m 2 http://127.0.0.1:"$PORT"/api/version >/dev/null 2>&1; do
    n=$((n + 1))
    if [ $n -gt 60 ] || ! kill -0 "$SERVER" 2>/dev/null; then
      say "$(printf '%-12s NO SERVER, see %s' "$what" "$log")"
      stop_server
      return 0
    fi
    sleep 1
  done
  answer=$(curl -s -m "$WAIT" http://127.0.0.1:"$PORT"/api/generate -d "{\"model\":\"$ASKED\",
    \"prompt\":\"$PROMPT\",\"stream\":false,
    \"options\":{\"temperature\":0,\"seed\":1,\"num_predict\":40$options}}" 2>&1)
  # Only the text: the context at the end is hundreds of numbers.
  text=$(printf '%s' "$answer" | sed -n 's/.*"response":"\(\([^"\\]\|\\.\)*\)".*/\1/p;s/.*"error":"\(\([^"\\]\|\\.\)*\)".*/ERROR \1/p' |
    head -1 | cut -c1-60)
  case $text in
    ERROR*) verdict=ERROR ;;
    *[Pp]aris*) verdict=good good="$good $what" ;;
    "") verdict="NO ANSWER" ;;
    *) verdict=WRONG wrong="$wrong $what" ;;
  esac
  layers=$(grep -o 'offloaded [0-9]*/[0-9]* layers' "$log" | tail -1)
  card=$(sed -n 's/.*selecting single GPU.* id=\([0-9]*\).*/GPU \1/p' "$log" | tail -1)
  say "$(printf '%-12s %-9s [%s] %s %s' "$what" "$verdict" "$text" "$layers" "$card")"
  # llama.cpp says which call failed, and where, only in its log.
  if [ "$verdict" = ERROR ] || [ "$verdict" = "NO ANSWER" ]; then
    grep -iE 'error|abort|assert|fail|cublas|\.cu:|\.cpp:' "$log" | grep -v 'level=DEBUG' | cut -c1-300 | tail -15 |
      sed 's/^/    | /' | tee -a "$REPORT"
  fi
  stop_server
}

# direct NAME DEVICE: ollama's llama-server by itself. Before each model ollama
# starts others that only list the cards, and kills them when they take long;
# here nobody else opens the card.
direct() {
  if [ -n "$ONLY" ]; then
    case " $ONLY " in *" $1 "*) ;; *) return 0 ;; esac
  fi
  lib=
  for dir in /usr/local/lib/ollama /usr/lib/ollama; do
    [ -x "$dir/llama-server" ] && lib=$dir && break
  done
  if [ -z "$lib" ]; then
    say "$(printf '%-12s no llama-server of ollama found' "$1")"
    return 0
  fi
  log=$OUT/$1.log
  env LD_LIBRARY_PATH="$lib:$lib/cuda_v13" GGML_BACKEND_PATH="$lib/cuda_v13/libggml-cuda.so" \
    CUDA_VISIBLE_DEVICES="$2" CUDA_LOG_FILE=stderr \
    "$lib/llama-server" --model "$BLOB" -ngl 99 -c 4096 --host 127.0.0.1 --port "$PORT" >"$log" 2>&1 &
  SERVER=$!
  n=0
  until curl -s -m 2 http://127.0.0.1:"$PORT"/health 2>/dev/null | grep -q '"ok"'; do
    n=$((n + 1))
    if [ $n -gt 180 ] || ! kill -0 "$SERVER" 2>/dev/null; then
      say "$(printf '%-12s NO SERVER' "$1")"
      tail -15 "$log" | cut -c1-300 | sed 's/^/    | /' | tee -a "$REPORT"
      stop_server
      return 0
    fi
    sleep 1
  done
  answer=$(curl -s -m "$WAIT" http://127.0.0.1:"$PORT"/completion -d "{\"n_predict\":20,\"temperature\":0,
    \"prompt\":\"<|im_start|>system\\nYou are a helpful assistant.<|im_end|>\\n<|im_start|>user\\n$QUESTION<|im_end|>\\n<|im_start|>assistant\\n\"}" 2>&1)
  text=$(printf '%s' "$answer" | sed -n 's/.*"content":"\(\([^"\\]\|\\.\)*\)".*/\1/p' | head -1 | cut -c1-60)
  case $text in
    *[Pp]aris*) verdict=good good="$good $1" ;;
    "") verdict="NO ANSWER" ;;
    *) verdict=WRONG wrong="$wrong $1" ;;
  esac
  say "$(printf '%-12s %-9s [%s] %s GPU %s' "$1" "$verdict" "$text" \
    "$(grep -o 'offloaded [0-9]*/[0-9]* layers' "$log" | tail -1)" "$2")"
  grep -E 'INVALID|error|abort' "$log" | grep -v 'cuCtxGetDevice' | cut -c1-300 | head -8 | sed 's/^/    | /' | tee -a "$REPORT"
  stop_server
}

# Whether this ollama's CUDA backend reads the switch a variant turns: one it
# does not know changes nothing, and its line says nothing either.
known() {
  for so in /usr/local/lib/ollama/cuda_v13 /usr/lib/ollama/cuda_v13; do
    [ -f "$so/libggml-cuda.so" ] || continue
    if grep -q "$1" "$so/libggml-cuda.so"; then
      say "$1: this ollama reads it"
    else
      say "$1: NOT in this ollama, so the variant is the same as as-is"
    fi
    return 0
  done
  say "$1: no libggml-cuda.so found to look in"
}

say ""
say "== $MODEL, one change at a time"
known GGML_CUDA_POOL_DEBUG
known GGML_CUDA_DISABLE_FUSION
direct direct-0 0
direct direct-1 1
ask as-is ''
ask cpu ',"num_gpu":0'
# ollama takes the card with most memory free, so as-is alone does not say
# whether the other one answers well.
ask gpu-0 '' CUDA_VISIBLE_DEVICES=0
ask gpu-1 '' CUDA_VISIBLE_DEVICES=1
ask half ',"num_gpu":14'
ask no-flash '' OLLAMA_FLASH_ATTENTION=0
ask no-graphs '' GGML_CUDA_DISABLE_GRAPHS=1
ask blocking '' CUDA_LAUNCH_BLOCKING=1
ask small-ctx ',"num_ctx":512'
# The prompt in pieces of so many tokens. Up to 8 they go through other kernels
# (mmvq) and need little working memory; from there on through mmq, whose
# working memory grows with the piece.
ask small-batch ',"num_batch":8'
ask batch-12 ',"num_batch":12'
ask batch-16 ',"num_batch":16'
ask batch-24 ',"num_batch":24'
ask batch-32 ',"num_batch":32'
# The working memory from cudaMalloc, one allocation each, instead of the pool
# that grows by mapping memory while the GPU runs.
ask no-pool '' GGML_CUDA_POOL_DEBUG=1
ask no-fusion '' GGML_CUDA_DISABLE_FUSION=1
ask no-mmap ',"use_mmap":false'
ask cuda-v12 '' OLLAMA_LLM_LIBRARY=cuda_v12
# The small model, which answers well, with a prompt long enough to need as
# much working memory as the large one does.
if [ "$MODEL" = qwen2.5-coder:7b ] && [ -f "$MODELS/manifests/registry.ollama.ai/library/qwen2.5-coder/1.5b" ]; then
  ASKED=qwen2.5-coder:1.5b
  ask 1.5b-short ''
  PROMPT=
  for i in 1 2 3 4 5 6 7 8 9 10 11 12; do
    PROMPT="$PROMPT Paris is a large city in Europe, number $i of this list."
  done
  PROMPT="$PROMPT $QUESTION"
  ask 1.5b-long ''
fi

say ""
sum_file after

say ""
say "good: ${good:- none}"
say "wrong:${wrong:- none}"

{
  echo ""
  echo "== kernel log"
  # Without the programs started and the asserts that repeat: they would push
  # out the lines that say something.
  dmesg 2>/dev/null | grep -iE 'nvidia|uvm|cuda|xid|gsp' | grep -vE 'EXECVE|identical repeats' | tail -100
  echo ""
  echo "== kernel log, the disk"
  dmesg 2>/dev/null | grep -iE 'nvme|ahci|sata|btrfs|ext4|eclipsefs|page.?cache|i/o|csum|checksum|corrupt|iommu|dmar|panic' |
    grep -v EXECVE | tail -60
  echo ""
  echo "== /proc/gpudbg"
  cat /proc/gpudbg 2>/dev/null
  echo ""
  echo "== how it was loaded (as-is.log)"
  grep -h 'starting llama-server' "$OUT/as-is.log" "$OUT/gpu-1.log" 2>/dev/null | tail -1
  grep -iE 'flash|buffer size|offload|USE_GRAPHS|mmap|library=|error' "$OUT/as-is.log" 2>/dev/null | cut -c1-240 | tail -60
} >>"$REPORT"
echo "The whole report: $REPORT"
