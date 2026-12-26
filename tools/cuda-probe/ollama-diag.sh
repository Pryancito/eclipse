#!/bin/sh
# Eclipse OS: why does this model answer garbage ("????") on the GPU?
#
# One run, one report. First the bytes: cuda-stress with the model's own file.
# Then the model itself, asked the same question by an `ollama serve` of its
# own, once per suspect with only that suspect changed. The line where the
# answer turns good names what is broken.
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
#   SKIP_STRESS=1   only the model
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

# --- the bytes -------------------------------------------------------------
if [ -z "${SKIP_STRESS:-}" ]; then
  say ""
  say "== cuda-stress"
  src=$(dirname "$0")/cuda-stress.c
  # An older one beside this script has not the steps this needs.
  if ! grep -q 'static int ring(' "$src" 2>/dev/null; then
    src=$OUT/cuda-stress.c
    curl -fsSL -o "$src" "$RAW/cuda-stress.c" || src=
  fi
  if [ -n "$src" ] && cc -O2 -o "$OUT/cuda-stress" "$src" -ldl 2>"$OUT/cc.txt"; then
    "$OUT/cuda-stress" 30 4096 "$BLOB" 2>&1 | tee -a "$REPORT"
  else
    say "not built (see $OUT/cc.txt): skipped"
  fi
fi

# --- the model -------------------------------------------------------------
good=
wrong=

# ask NAME OPTIONS [VAR=VALUE ...]
ask() {
  what=$1
  options=$2
  shift 2
  if [ -n "$ONLY" ]; then
    case " $ONLY " in *" $what "*) ;; *) return 0 ;; esac
  fi
  log=$OUT/$what.log
  env OLLAMA_HOST=127.0.0.1:"$PORT" OLLAMA_MODELS="$MODELS" HOME="${HOME:-/root}" \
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
  answer=$(curl -s -m "$WAIT" http://127.0.0.1:"$PORT"/api/generate -d "{\"model\":\"$MODEL\",
    \"prompt\":\"What is the capital of France? Answer with one word.\",\"stream\":false,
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
  say "$(printf '%-12s %-9s [%s] %s' "$what" "$verdict" "$text" "$layers")"
  stop_server
}

say ""
say "== $MODEL, one change at a time"
ask as-is ''
ask cpu ',"num_gpu":0'
ask gpu-1 '' CUDA_VISIBLE_DEVICES=1
ask half ',"num_gpu":14'
ask no-flash '' OLLAMA_FLASH_ATTENTION=0
ask no-graphs '' GGML_CUDA_DISABLE_GRAPHS=1
ask blocking '' CUDA_LAUNCH_BLOCKING=1
ask small-ctx ',"num_ctx":512'
ask small-batch ',"num_batch":8'
ask no-mmap ',"use_mmap":false'
ask cuda-v12 '' OLLAMA_LLM_LIBRARY=cuda_v12

say ""
say "good: ${good:- none}"
say "wrong:${wrong:- none}"

{
  echo ""
  echo "== kernel log"
  dmesg 2>/dev/null | grep -iE 'nvidia|uvm|cuda|xid|gsp' | tail -80
  echo ""
  echo "== /proc/gpudbg"
  cat /proc/gpudbg 2>/dev/null
  echo ""
  echo "== how it was loaded (as-is.log)"
  grep -iE 'flash|buffer size|offload|USE_GRAPHS|mmap|library=|error' "$OUT/as-is.log" 2>/dev/null | cut -c1-240 | tail -60
} >>"$REPORT"
echo "The whole report: $REPORT"
