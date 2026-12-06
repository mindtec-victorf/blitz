#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")"
exe=./canvas_window
[ -x "$exe" ] || exe=../target/release/examples/canvas_window
flow="${1:-flow-demo}"
[ -d "$flow" ] || flow=assets/flow-demo
secs="${SECS:-25}"
out=medicao.txt

{
  echo "data: $(date)"
  echo "sistema: $(uname -srm)"
  if command -v sysctl >/dev/null && sysctl -n machdep.cpu.brand_string >/dev/null 2>&1; then
    echo "cpu: $(sysctl -n machdep.cpu.brand_string)"
    echo "modelo: $(sysctl -n hw.model)"
  fi
  if command -v system_profiler >/dev/null; then
    system_profiler SPDisplaysDataType 2>/dev/null | grep -E "Chipset Model|Total Number of Cores|Resolution|Refresh" || true
  fi
} > "$out"

xattr -d com.apple.quarantine "$exe" 2>/dev/null || true
CANVAS_ANIMATE=1 "$exe" "$flow" > canvas.log 2>&1 &
pid=$!
sleep "$secs"
kill "$pid" 2>/dev/null || true
wait "$pid" 2>/dev/null || true

cat canvas.log >> "$out"
awk -F'[ ,]+' '/fps,/ { n++; if (n > 1) { s += $3; c++; if (min == "" || $3 < min) min = $3 } }
  END { if (c) printf "resumo: %.0f fps em media, %d no pior segundo, %d segundos medidos\n", s / c, min, c; else print "resumo: nenhum quadro medido" }' canvas.log | tee -a "$out"
echo "resultado salvo em $(pwd)/$out"
