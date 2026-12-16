#!/usr/bin/env bash
# bench_profile.sh — décomposition du temps d'un cycle PGindexAI, étape par
# étape (3 détecteurs, signal de vie Laya, décisions Laya, DDL), en moyennes par
# cycle.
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
#   --dry-run     cycles sans Laya ni DDL (les lignes Laya/DDL du rapport
#                 restent à 0.0 ms/cycle — sert à isoler les 3 détecteurs)
#   --verbose     affiche aussi la sortie brute de chaque cycle en direct
#                 sur l'écran (mode tee), au lieu de ne laisser que le rapport
#
# Avant le rapport, le script affiche le binaire, la config et le nombre
# de cycles, puis un bloc environnement : la méthode d'inférence détectée
# (GPU CUDA / GPU Vulkan / CPU — interrogée sur le /health de Laya, via
# `laya.url` de la config) et les caractéristiques de la machine (CPU,
# RAM, GPU). Les N cycles s'exécutent ensuite en silence (un échec est
# signalé, la continuation est la politique), le rapport se termine par
# l'emplacement des logs bruts.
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

# Pas d'énumération cycle par cycle : le bench se déroule en silence, seul
# un échec est signalé (la continuation est de toute façon la politique).
FAILURES=0
for _ in $(seq 1 "$N"); do
  run_cycle || FAILURES=$((FAILURES + 1))
done
[ "$FAILURES" -eq 0 ] || echo "attention : $FAILURES cycle(s) en échec (continuation)"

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

def total(field):
    """Somme du champ sur tout le bench (les null comptent pour 0)."""
    return sum((p.get(field) or 0.0) for p in profiles)

def step_avg(field):
    """Moyenne par cycle ; None si l'étape n'est jamais mesurée (désactivée)."""
    vals = [p[field] for p in profiles if isinstance(p.get(field), (int, float))]
    if not vals:
        return None
    return sum(vals) / n

dh_calls = sum(1 for p in profiles if p.get("laya_deep_health_ms") is not None)
dec_total = sum((p.get("laya_decisions") or 0) for p in profiles)
applied = sum((p.get("ddl_applied") or 0) for p in profiles)
skipped = sum((p.get("ddl_skipped") or 0) for p in profiles)
ddl_bits = f"{applied} appliqué(s)" + (f", {skipped} no-op" if skipped else "")

# Une ligne par étape du pipeline, dans l'ordre d'exécution réel —
# toutes les valeurs sont des MOYENNES PAR CYCLE (somme sur le bench / n),
# le libellé dit sur combien de cycles l'étape s'est produite, et la
# colonne moteur précise l'activité : PostgreSQL pur (requêtes d'analyse et
# DDL exécutés côté serveur) ou Laya (inférence du modèle).
steps = [
    ("1. détection des index inutiles", "PostgreSQL", step_avg("unused_ms")),
    ("2. détection de la fragmentation", "PostgreSQL", step_avg("fragmentation_ms")),
    ("3. détection de colonnes à indexer", "PostgreSQL", step_avg("sargable_ms")),
    (f"4. signal de vie Laya ({dh_calls} cycle(s) sur {n})", "Laya",
     total("laya_deep_health_ms") / n),
    (f"5. décisions Laya ({dec_total} appel(s) sur {n} cycles)", "Laya",
     total("laya_decision_ms") / n),
    (f"6. application des DDL ({ddl_bits})", "PostgreSQL", total("ddl_ms") / n),
]

total_avg = total("total_ms") / n
max_ms = max((ms for _, _, ms in steps if ms), default=0.0)

def bar(ms):
    if not ms or max_ms <= 0:
        return ""
    return "█" * max(1, round(ms / max_ms * 24))

W = 52
rule = "-" * 70
print(f"cycles analysés : {n}" + (f" (dont {dry} dry-run)" if dry else ""))
print()
print(f"DÉCOUPAGE D'UN CYCLE — moyennes par cycle sur {n} cycle(s)")
print(rule)
for label, tag, ms in steps:
    if ms is None:
        print(f" {label:<{W}} {tag:<12} — (couche désactivée)")
    else:
        print(f" {label:<{W}} {tag:<12} {ms:>9.1f} ms/cycle   {bar(ms)}")
print(rule)
print(f" {'MOYENNE PAR CYCLE':<{W}} {'':<12} {total_avg:>9.1f} ms/cycle")
PY
else
  # Fallback sans python3 : les lignes brutes, à agrèger à la main.
  echo "(python3 indisponible — lignes cycle_profile brutes :)"
  grep -F 'cycle_profile' "$LOG" || true
fi

echo
echo "logs bruts : $LOG (écrasé à chaque run — conservé pour réexamen)"
