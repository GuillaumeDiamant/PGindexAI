#!/usr/bin/env bash
# bench_profile.sh — breakdown de performance par couche/étape d'un cycle
# PGindexAI, avec la durée moyenne d'un appel Laya.
#
# Lance N cycles complets (`pgindexai run --profile`, Laya + DDL réels) et
# agrège les lignes `"event":"cycle_profile"` (une par cycle, émises sur le
# target tracing `pgindexai.profile`). Fonctionne avec le format de log
# `json` (production) et `text` : l'ancrage de recherche est le mot
# `cycle_profile`, pas la marque quotée (échapée en format json).
#
# À exécuter sur l'hôte où Laya est servi (GPU ou CPU). La base démo doit
# avoir été (ré)initialisée juste avant, sinon l'analyse produit 0
# proposition et le bench ne mesure que la partie SQL — voir
# `sql/rerun_demo.sh --bench` pour l'appel global (reset + bench).
#
# Usage :
#   sql/bench_profile.sh [N] [chemin-config] [--dry-run] [--verbose]
#   (les arguments dans n'importe quel ordre)
#
#   N             nombre de cycles (défaut : 7, comme le bench de référence)
#   chemin-config chemin de PGindexAI.yaml. Si omis, les emplacements
#                 usuels sont essayés : /etc/PGindexAI/PGindexAI.yaml,
#                 ~/.config/PGindexAI/PGindexAI.yaml, config/ du repo
#   --dry-run     cycles sans Laya ni DDL (les champs Laya/DDL du rapport
#                 restent nuls — sert à isoler les 3 couches d'analyse)
#   --verbose     affiche aussi la sortie brute de chaque cycle en direct
#                 sur l'écran (mode tee), au lieu de ne laisser que le rapport
#
# Le rapport commence par la méthode d'inférence détectée (GPU CUDA /
# GPU Vulkan / CPU — interrogée sur le /health de Laya, via `laya.url` de
# la config) et les caractéristiques de la machine (CPU, RAM, GPU).
#
# Env :
#   PGINDEXAI_BIN  force le binaire (défaut : target/release/pgindexai du
#                  repo, sinon le `pgindexai` du PATH)
#
# Le rapport est écrit sur stdout ; les logs bruts de chaque cycle sont
# conservés dans sql/bench_profile.log (gitignoré, écrasé à chaque run)
# pour réexamen — affichés en direct aussi si --verbose est passé.

set -euo pipefail

N=""
CFG=""
EXTRA_ARGS=()
VERBOSE=0
for arg in "$@"; do
  case "$arg" in
    --dry-run)
      EXTRA_ARGS+=("--dry-run")
      ;;
    --verbose)
      VERBOSE=1
      ;;
    --*)
      echo "erreur : option inconnue : $arg" >&2
      echo "usage : sql/bench_profile.sh [N] [chemin-config] [--dry-run] [--verbose]" >&2
      exit 1
      ;;
    *)
      if [ -z "$N" ] && [[ "$arg" =~ ^[0-9]+$ ]]; then
        N="$arg"
      else
        CFG="$arg"
      fi
      ;;
  esac
done
N="${N:-7}"

# Le script vit dans sql/ ; le repo est le répertoire parent.
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# Chemin de config : argument explicite, sinon les emplacements usuels.
if [ -z "$CFG" ]; then
  for c in \
    "/etc/PGindexAI/PGindexAI.yaml" \
    "$HOME/.config/PGindexAI/PGindexAI.yaml" \
    "$REPO_ROOT/config/PGindexAI.yaml"
  do
    if [ -f "$c" ]; then
      CFG="$c"
      break
    fi
  done
fi
if [ -z "$CFG" ] || [ ! -f "$CFG" ]; then
  {
    echo "erreur : config PGindexAI.yaml introuvable (cherché : /etc/PGindexAI/, ~/.config/PGindexAI/, config/ du repo)"
    echo "la trouver : find /etc \$HOME -name 'PGindexAI.yaml' 2>/dev/null | head"
    echo "puis relancer : sql/bench_profile.sh <N> <chemin-config>"
  } >&2
  exit 1
fi
if [ -n "${PGINDEXAI_BIN:-}" ]; then
  BIN="$PGINDEXAI_BIN"
elif [ -x "$REPO_ROOT/target/release/pgindexai" ]; then
  BIN="$REPO_ROOT/target/release/pgindexai"
else
  BIN="$(command -v pgindexai || true)"
fi
[ -n "$BIN" ] && [ -x "$BIN" ] || {
  echo "erreur : binaire pgindexai introuvable (PGINDEXAI_BIN, target/release/ du repo, ou PATH)" >&2
  exit 1
}

case "$N" in (*[!0-9]*|'') echo "erreur : N doit être un entier positif ($N)" >&2; exit 1;; esac
[ "$N" -ge 1 ] || { echo "erreur : N >= 1" >&2; exit 1; }

# Log des cycles bruts : à côté du script (convention du repo : les logs
# vivent au côté de leur producteur, cf. demo_install.log / rerun_demo.log),
# gitignoré, écrasé à chaque run.
LOG="$REPO_ROOT/sql/bench_profile.log"
: >"$LOG"

# --- Méthode d'inférence (CPU/GPU) + caractéristiques de la machine -----
# Méthode Laya : interrogée sur son /health (le JSON porte le champ
# "backend" : CUDA0 / Vulkan1 / CPU — c'est ce que le wrapper
# laya-gpu-fallback vérifie au démarrage).
LAYA_URL="$(awk '/^laya:/{f=1;next} f&&/^[a-z]/{f=0} f&&/^[[:space:]]+url:/{print;exit}' "$CFG" 2>/dev/null \
  | sed -E 's/^[[:space:]]+url:[[:space:]]*//; s/^"//; s/"[[:space:]]*(#.*)?$//' || true)"
B=""
if [ -n "$LAYA_URL" ] && command -v curl >/dev/null 2>&1; then
  HEALTH="$(curl -sk --max-time 4 "$LAYA_URL/health" 2>/dev/null || true)"
  B="$(grep -oE '"backend":"[^"]*"' <<<"$HEALTH" | head -1 | sed -E 's/.*:"([^"]*)".*/\1/' || true)"
fi
case "$B" in
  CUDA*)   LAYA_METHOD="GPU — CUDA (backend : $B)" ;;
  Vulkan*) LAYA_METHOD="GPU — Vulkan (backend : $B)" ;;
  CPU)     LAYA_METHOD="CPU" ;;
  "")      LAYA_METHOD="inconnue (Laya injoignable ou /health indisponible)" ;;
  *)       LAYA_METHOD="$B" ;;
esac
CPU_MODEL="$(sed -n 's/^model name[[:space:]]*:[[:space:]]*//p' /proc/cpuinfo 2>/dev/null | head -1 || true)"
CPU_CORES="$(nproc 2>/dev/null || echo '?')"
MEM_TOTAL="$(awk '/MemTotal/ {printf "%.0f Go", $2/1048576}' /proc/meminfo 2>/dev/null || echo '?')"
# GPU : si Laya est en CUDA, on pointe sur CE GPU (multi-GPU : l'index est
# dans le backend, CUDA0/CUDA1…) ; sinon le premier GPU (nvidia-smi), ou
# la carte VGA/3D (lspci) si nvidia-smi est absent (Vulkan/AMD/Intel).
GPU_INFO=""
if command -v nvidia-smi >/dev/null 2>&1; then
  IDX=""
  case "$B" in (CUDA[0-9]*) IDX="${B#CUDA}" ;; esac
  if [ -n "$IDX" ]; then
    GPU_INFO="$(nvidia-smi -i "$IDX" --query-gpu=name,memory.total,driver_version --format=csv,noheader 2>/dev/null | head -1 || true)"
  fi
  [ -n "$GPU_INFO" ] || GPU_INFO="$(nvidia-smi --query-gpu=name,memory.total,driver_version --format=csv,noheader 2>/dev/null | head -1 || true)"
elif command -v lspci >/dev/null 2>&1; then
  GPU_INFO="$(lspci 2>/dev/null | grep -iE 'vga compatible|3d controller|display controller' | head -2 | paste -sd ';' - || true)"
fi
GPU_INFO="${GPU_INFO//, / | }"
[ -n "$GPU_INFO" ] || GPU_INFO="n/d (ni nvidia-smi ni lspci dispo)"
ENV_BLOCK="laya.url        : ${LAYA_URL:-?}
méthode Laya    : $LAYA_METHOD
CPU             : ${CPU_MODEL:-?} — ${CPU_CORES} cœurs
RAM             : ${MEM_TOTAL}
GPU             : ${GPU_INFO}"

{
  echo "# environnement (mesuré au lancement du bench)"
  echo "$ENV_BLOCK"
  echo
} >>"$LOG"

EXTRA_DESC=""
if [ "${#EXTRA_ARGS[@]}" -gt 0 ]; then EXTRA_DESC=" (${EXTRA_ARGS[*]})"; fi
VFLAG=""
if [ "$VERBOSE" -eq 1 ]; then VFLAG=" [--verbose]"; fi
echo "binaire : $BIN"
echo "config  : $CFG"
echo "cycles  : $N$EXTRA_DESC$VFLAG"
echo
echo "$ENV_BLOCK"
echo

run_cycle() {
  # --verbose : la sortie du cycle passe aussi à l'écran, en direct (tee).
  if [ "$VERBOSE" -eq 1 ]; then
    "$BIN" run --config "$CFG" --profile "${EXTRA_ARGS[@]}" 2>&1 | tee -a "$LOG"
  else
    "$BIN" run --config "$CFG" --profile "${EXTRA_ARGS[@]}" >>"$LOG" 2>&1
  fi
}

for i in $(seq 1 "$N"); do
  printf 'cycle %2d/%d ... ' "$i" "$N"
  if run_cycle; then
    echo "ok"
  else
    echo "échec (continuation)"
  fi
done
echo

if command -v python3 >/dev/null 2>&1; then
  python3 - "$LOG" <<'PY'
import json
import sys

path = sys.argv[1]
profiles = []
raw = []

def try_parse(line: str):
    if line.startswith("{"):
        # Format de log JSON : le profil est dans fields.message (échappé).
        try:
            outer = json.loads(line)
            msg = outer.get("fields", {}).get("message", "")
            if isinstance(msg, str) and "cycle_profile" in msg:
                return json.loads(msg)
        except Exception:
            pass
    # Format texte : tout, à partir du premier '{', est le profil JSON.
    i = line.find("{")
    if i != -1:
        try:
            return json.loads(line[i:])
        except Exception:
            pass
    return None

with open(path, encoding="utf-8", errors="replace") as f:
    for line in f:
        if "cycle_profile" not in line:
            continue
        line = line.strip()
        prof = try_parse(line)
        if prof is not None:
            profiles.append(prof)
        else:
            raw.append(line)

n = len(profiles)
if n == 0:
    print("AUCUNE ligne 'cycle_profile' trouvée dans le log.")
    for r in raw[:5]:
        print("  brute:", r[:200])
    sys.exit(1)

dry = sum(1 for p in profiles if p.get("dry_run"))

def stats(field):
    vals = sorted(p[field] for p in profiles if isinstance(p.get(field), (int, float)))
    if not vals:
        return None
    return vals[0], sum(vals) / len(vals), vals[-1], len(vals)

def row(label, s):
    if s is None:
        print(f"{label:<32} {'—':>10} {'—':>10} {'—':>10} {'0':>7}")
    else:
        lo, mean, hi, k = s
        print(f"{label:<32} {mean:>10.1f} {lo:>10.1f} {hi:>10.1f} {k:>7}")

print(f"cycles analysés : {n}" + (f" (dont {dry} dry-run)" if dry else ""))
print()
print(f"{'couche / étape':<32} {'moyenne ms':>10} {'min ms':>10} {'max ms':>10} {'cycles':>7}")
print("-" * 72)
print(f"{'ANALYSE (3 couches)':<32}")
row("  1. unused", stats("unused_ms"))
row("  2. fragmentation", stats("fragmentation_ms"))
row("  3. sargable", stats("sargable_ms"))
row("  somme (analysis_ms)", stats("analysis_ms"))
LAYERS = [
    ("  1. unused", "unused_cost"),
    ("  2. fragmentation", "fragmentation_cost"),
    ("  3. sargable", "sargable_cost"),
]

def layer_totals(key):
    # Aggregate the per-layer cost rows (absent in pre-0.4.8 logs).
    props = calls = ddl = 0
    lms = dms = 0.0
    for p in profiles:
        c = p.get(key)
        if not isinstance(c, dict):
            continue
        props += c.get("proposals", 0)
        calls += c.get("laya_calls", 0)
        lms += c.get("laya_ms", 0.0)
        ddl += c.get("ddl", 0)
        dms += c.get("ddl_ms", 0.0)
    return props, calls, lms, ddl, dms

has_cost = any(isinstance(p.get(key), dict) for p in profiles for _, key in LAYERS)

dec_total = sum(p.get("laya_decisions", 0) for p in profiles)
dec_ms = sum(p.get("laya_decision_ms", 0.0) for p in profiles)
dh_calls = sum(1 for p in profiles if p.get("laya_deep_health_ms") is not None)
dh_ms = sum(p["laya_deep_health_ms"] for p in profiles
            if isinstance(p.get("laya_deep_health_ms"), (int, float)))
# deep_health EST un appel Laya (decision() réutilisée) : on le compte
# dans la durée moyenne par appel.
laya_calls = dec_total + dh_calls
laya_ms = dec_ms + dh_ms

print("-" * 72)
print(f"{'LAYA (1 decision() par proposition)':<32}")
if has_cost:
    for label, key in LAYERS:
        props, calls, lms, _ddl, _dms = layer_totals(key)
        per = f" — {lms / calls:.1f} ms/appel" if calls else ""
        print(f"{label:<32} {props} proposition(s) → {calls} appel(s), "
              f"{lms:.1f} ms{per}")
else:
    # Log antérieur au détail par couche : l'agrégat seul.
    dec_cycles = sum(1 for p in profiles if p.get("laya_decisions", 0) > 0)
    if dec_total:
        print(f"  decision : {dec_total} appel(s) sur {dec_cycles} cycle(s) — "
              f"{dec_ms:.1f} ms")
    else:
        print(f"  decision : 0 appel sur {n} cycle(s)")
print(f"{'  deep_health (canari de cycle)':<32} {dh_calls} appel(s), "
      f"{dh_ms:.1f} ms")
if laya_calls:
    print(f"  TOTAL : {laya_calls} appel(s) (decision {dec_total} + "
          f"deep_health {dh_calls}) — {laya_ms:.1f} ms — "
          f"DURÉE MOYENNE / APPEL : {laya_ms / laya_calls:.1f} ms")
else:
    print("  TOTAL : 0 appel — DURÉE MOYENNE / APPEL : —")
print("-" * 72)
print(f"{'DDL':<32}")
applied = sum(p.get("ddl_applied", 0) for p in profiles)
skipped = sum(p.get("ddl_skipped", 0) for p in profiles)
if has_cost:
    for label, key in LAYERS:
        _props, _calls, _lms, ddl, dms = layer_totals(key)
        print(f"{label:<32} {ddl} DDL, {dms:.1f} ms")
print(f"  exécutés : {applied} appliqué(s), {skipped} no-op (idempotent)")
row("  ddl_ms", stats("ddl_ms"))
print("-" * 72)
row("TOTAL CYCLE (total_ms)", stats("total_ms"))
PY
else
  # Fallback sans python3 : les lignes brutes, à agrèger à la main.
  echo "(python3 indisponible — lignes cycle_profile brutes :)"
  grep -F 'cycle_profile' "$LOG" || true
fi

echo
echo "logs bruts : $LOG (écrasé à chaque run — conservé pour réexamen)"
