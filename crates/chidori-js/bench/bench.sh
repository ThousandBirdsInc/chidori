#!/usr/bin/env bash
# Console-UI benchmark: chidori-js against Bun (JIT on and off).
#
# The workload is a React admin console (toolbar, sortable/filterable table
# of 300 resources, detail form, log tail) running on a pure-JS DOM shim, so
# every engine executes the same bytes:
#   load  — evaluate the shim, React, ReactDOM and the app
#   full  — load, mount the app, then run a scripted series of edits
#
#   crates/chidori-js/bench/bench.sh [runs]     (default 10; reports the median)
#
# Exit status is non-zero when chidori-js renders different output than Bun.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
runs="${1:-10}"
out="$root/target/console-bench"
vendor="$root/crates/chidori-wasm/www/vendor"
mkdir -p "$out"

{
  cat "$here/dom-shim.js"
  for lib in react react-dom; do
    # The UMD wrappers must take their browser-global branch in every engine.
    echo '(function(){var module,exports,define,require;'
    cat "$vendor/$lib.production.min.js"
    echo '}).call(globalThis);'
  done
  cat "$here/app.js"
} > "$out/load.js"
{
  cat "$out/load.js"
  echo 'console.log("mount " + __bench.mount(300));'
  echo 'console.log("edit " + __bench.edit(60));'
} > "$out/full.js"

cargo build --release -q -p chidori-js --example run --manifest-path "$root/Cargo.toml"
chidori="$root/target/release/examples/run"

expect="$(bun "$out/full.js")"
check() { # name, command...
  local name="$1"; shift
  local got; got="$("$@" "$out/full.js" | grep -E '^(mount|edit) ' || true)"
  if [ "$got" != "$expect" ]; then
    echo "OUTPUT MISMATCH ($name):"; echo "  bun:  $expect" | tr '\n' ' '; echo; echo "  got:  $got" | tr '\n' ' '; echo
    exit 1
  fi
}
check "chidori-js" "$chidori"
if "$chidori" --help 2>/dev/null | grep -q -- --jit; then check "chidori-js --jit" "$chidori" --jit; fi

python3 - "$runs" "$out" "$chidori" <<'PY'
import os, statistics, subprocess, sys, time
runs, out, chidori = int(sys.argv[1]), sys.argv[2], sys.argv[3]
def ms(cmd, env=None):
    ts = []
    for _ in range(runs):
        t = time.perf_counter()
        subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True,
                       env={**os.environ, **(env or {})})
        ts.append((time.perf_counter() - t) * 1000)
    return statistics.median(ts)
engines = [("Bun", ["bun"], None), ("Bun, JIT off", ["bun"], {"BUN_JSC_useJIT": "0"}), ("chidori-js", [chidori], None)]
rows = {"Load": "load.js", "Full run": "full.js"}
res = {r: [ms(cmd + [os.path.join(out, f)], env) for _, cmd, env in engines] for r, f in rows.items()}
res["Mount + edit"] = [f - l for f, l in zip(res["Full run"], res["Load"])]
print("| | " + " | ".join(n for n, _, _ in engines) + " |")
print("| --- |" + " --- |" * len(engines))
for r, vals in res.items():
    print(f"| {r} | " + " | ".join(f"{v:.0f} ms" for v in vals) + " |")
PY
