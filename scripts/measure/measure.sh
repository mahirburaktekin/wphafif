#!/bin/zsh
# Measures Hafif's real RAM, CPU and (optionally) GPU use on macOS.
#
#   scripts/measure/measure.sh [mode...]
#
# mode: a demo mode (main, group, settings, voice-live, …; see src/demo.rs)
# or "real" for your own account. Default: main group settings voice-live.
#
# Environment:
#   BIN=path      Hafif binary (default target/release/hafif; build it with
#                 cargo build --release first)
#   WINDOW=n      measuring window in seconds (default 20)
#   WARMUP=n      seconds to wait after start before measuring (default 8;
#                 use ~40 for "real", so connecting and syncing are over)
#   GPU=1         also read Hafif's GPU time with powermetrics (asks for
#                 your password once; macOS gives per-process GPU time only
#                 to root)
#
# Prints per mode: CPU % over the window (one core = 100 %), RAM = phys
# footprint ("Memory" in Activity Monitor) now / average / peak in the
# window / peak since start, and GPU % (GPU busy time / wall time).
set -e
HERE=${0:A:h}
ROOT=${HERE:h:h}
BIN=${BIN:-$ROOT/target/release/hafif}
WINDOW=${WINDOW:-20}
WARMUP=${WARMUP:-8}
MODES=(${@:-main group settings voice-live})

if [[ ! -x $BIN ]]; then
  echo "Hafif bulunamadı: $BIN (önce: cargo build --release)" >&2
  exit 1
fi
# A locked screen draws nothing: the numbers would be far too low.
if ioreg -n Root -d1 -a | grep -A1 CGSSessionScreenIsLocked | grep -q '<true/>'; then
  echo "Ekran kilitli: pencere çizilmez, ölçüm yanlış çıkar. Kilidi açıp tekrar dene." >&2
  exit 1
fi
PROBE=${TMPDIR:-/tmp}/hafif-procstat
if [[ ! -x $PROBE || $HERE/procstat.c -nt $PROBE ]]; then
  clang -O2 -o $PROBE $HERE/procstat.c
fi
if [[ $GPU == 1 ]]; then
  sudo -v
fi

now() { perl -MTime::HiRes=time -e 'printf "%.3f", time' }

printf "%-12s %8s %8s %10s %10s %10s %12s\n" mod CPU GPU "RAM MB" ortalama "tepe" "açılış tepe"
for MODE in $MODES; do
  pkill -f "$BIN" 2>/dev/null || true
  sleep 0.5
  if [[ $MODE == real ]]; then
    ( unset HAFIF_DEMO; $BIN >/dev/null 2>&1 & )
  else
    ( HAFIF_DEMO=$MODE $BIN >/dev/null 2>&1 & )
  fi
  sleep 1
  PID=$(pgrep -f "$BIN" | head -1)
  if [[ -z $PID ]]; then
    echo "$MODE: Hafif başlamadı" >&2
    continue
  fi
  sleep $WARMUP

  PM=""
  if [[ $GPU == 1 ]]; then
    PM=$(mktemp)
    sudo powermetrics --samplers tasks --show-process-gpu -i 1000 -n $WINDOW >$PM 2>/dev/null &
  fi

  read c0 f0 m0 < <($PROBE $PID)
  t0=$(now)
  peak=0 sum=0 n=0
  for i in $(seq 1 $WINDOW); do
    sleep 1
    read c f m < <($PROBE $PID)
    (( f > peak )) && peak=$f
    sum=$((sum + f)); n=$((n + 1))
  done
  t1=$(now)
  read c1 f1 m1 < <($PROBE $PID)

  gpu="-"
  if [[ -n $PM ]]; then
    wait
    # Rows of the task table: name, pid, …, "GPU ms/s" last.
    gpu=$(awk -v pid=$PID '$2 == pid { s += $NF; k++ } END { if (k) printf "%.1f%%", s / k / 10; else print "?" }' $PM)
    rm -f $PM
  fi

  perl -e 'my ($m,$c0,$c1,$t0,$t1,$gpu,$f,$avg,$peak,$life)=@ARGV; my $w=$t1-$t0;
    printf "%-12s %7.1f%% %8s %10.1f %10.1f %10.1f %12.1f\n",
      $m, ($c1-$c0)/1e9/$w*100, $gpu, $f/1048576, $avg/1048576, $peak/1048576, $life/1048576' \
    $MODE $c0 $c1 $t0 $t1 $gpu $f1 $((sum / n)) $peak $m1
  pkill -f "$BIN" 2>/dev/null || true
done
