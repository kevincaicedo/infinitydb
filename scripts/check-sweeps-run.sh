#!/usr/bin/env bash
# Every sweep recipe runs in a workflow, or a dated row says why not
# (ADR-0255). A sweep that finds a defect once in some thousand seeds and that
# nothing runs is an oracle that cannot go red: a fault can stand on the
# published branch for months behind it.
#
# It reads the uncommented lines of three files, by name:
#   justfile                       each recipe whose name ends in `-sweep`,
#                                  and each scenario it gives run-sweep.sh; a
#                                  recipe that gives none is a sweep by its
#                                  own name (`premise-sweep`);
#   .github/workflows/*.yml        a scenario is run by a line that names it
#                                  whole beside `--sweep`, `run-sweep.sh` or
#                                  `for scenario in`; a recipe with no
#                                  scenario, by a line with `just <recipe>`;
#   docs/sweep-exemptions.tsv      `name · reason · owner · until`, the last
#                                  a UTC date, YYYY-MM-DD.
#   docs/sweep-allowances.tsv      `name · scenario · reason · owner · until`:
#                                  what run-sweep.sh lets a sweep count by
#                                  name in place of a red, until its day.
#
# Red: a sweep that no line runs and no row exempts; a row of either table
# past its day; an exemption whose sweep is gone or is run; an allowance whose
# sweep is gone; a malformed row; and a scan that finds no sweep recipe or no
# workflow. INF_CHECK_ROOT names another tree, INF_CHECK_TODAY another day:
# the self-test's.
set -euo pipefail
root=${INF_CHECK_ROOT:-$(cd "$(dirname "$0")/.." && pwd -P)}
today=${INF_CHECK_TODAY:-$(date -u +%Y-%m-%d)}
cd "$root"
fail() { echo "check-sweeps-run: $*" >&2; red=1; }
red=0
rows=docs/sweep-exemptions.tsv
allowances=docs/sweep-allowances.tsv
for file in justfile "$rows" "$allowances"; do
    [ -f "$file" ] || { echo "check-sweeps-run: scope: no $file" >&2; exit 1; }
done
live=$(cat .github/workflows/*.yml 2>/dev/null | sed -e '/^[[:space:]]*#/d' -e 's/[[:space:]]#.*$//' || true)
[ -n "$live" ] || { echo "check-sweeps-run: scope: no workflow under .github/workflows" >&2; exit 1; }

# One line a sweep: `<recipe> <scenario>`, or `<recipe> -` for one that gives
# run-sweep.sh no scenario.
sweeps=$(awk '
    function close_recipe() { if (recipe != "" && !given) print recipe, "-"; recipe = "" }
    /^[A-Za-z0-9_-]+-sweep([ \t][^:]*)?:/ {
        close_recipe(); recipe = $1; sub(/:.*/, "", recipe); given = 0; next
    }
    /^[^ \t#]/ { close_recipe(); next }
    recipe != "" && !/^[ \t]*#/ {
        for (i = 1; i < NF; i++) if ($i ~ /run-sweep\.sh$/) { print recipe, $(i + 1); given = 1 }
    }
    END { close_recipe() }' justfile)
[ -n "$sweeps" ] || { echo "check-sweeps-run: scope: no -sweep recipe in justfile" >&2; exit 1; }

is_run() { # <recipe> <scenario or ->
    if [ "$2" = - ]; then
        printf '%s\n' "$live" | grep -Eq "(^|[^A-Za-z0-9_-])just $1([^A-Za-z0-9_-]|\$)"
    else
        printf '%s\n' "$live" | grep -E -- '--sweep|run-sweep\.sh|for scenario in' |
            grep -Eq "(^|[^A-Za-z0-9_-])$2([^A-Za-z0-9_-]|\$)"
    fi
}

exempt=$(awk -F'\t' '!/^#/ && NF { print $1 }' "$rows")
ran=0 exempted=0 names=""
while read -r recipe scenario; do
    name=$scenario
    [ "$scenario" = - ] && name=$recipe
    names="$names $name"
    row=$(printf '%s\n' "$exempt" | grep -cxF -- "$name" || true)
    if is_run "$recipe" "$scenario"; then
        ran=$((ran + 1))
        [ "$row" -eq 0 ] || fail "$rows: $name is run by a workflow: delete its row"
    elif [ "$row" -eq 1 ]; then
        exempted=$((exempted + 1))
    else
        fail "justfile: $recipe: no workflow line runs $name and $row row(s) of $rows exempt it"
    fi
done <<<"$sweeps"

dated() { # <table> <name> <reason> <owner> <until> <rest>: a row's shape and its day
    if [ -z "$3" ] || [ -z "$4" ] || [ -n "$6" ] ||
        ! printf '%s\n' "$5" | grep -Eq '^20[0-9]{2}-[01][0-9]-[0-3][0-9]$'; then
        fail "$1: $2: a row ends in its reason, its owner and a day, by tabs"
    elif [[ $5 < $today ]]; then
        fail "$1: $2: its day $5 is past ($today, UTC): mend what it excuses or rule again"
    fi
}
allowed=0
while IFS=$'\t' read -r name scenario reason owner until rest; do
    case $name in '' | '#'*) continue ;; esac
    allowed=$((allowed + 1))
    dated "$allowances" "$name" "$reason" "$owner" "$until" "$rest"
    case " $names " in
        *" $scenario "*) ;;
        *) fail "$allowances: $name: no sweep of $scenario in justfile" ;;
    esac
done <"$allowances"

while IFS=$'\t' read -r name reason owner until rest; do
    case $name in '' | '#'*) continue ;; esac
    dated "$rows" "$name" "$reason" "$owner" "$until" "$rest"
    case " $names " in *" $name "*) ;; *) fail "$rows: $name: no sweep of that name in justfile" ;; esac
done <"$rows"

[ "$red" -eq 0 ] || exit 1
echo "check-sweeps-run: OK ($((ran + exempted)) sweeps of $(printf '%s\n' "$sweeps" | cut -d' ' -f1 | sort -u | wc -l | tr -d ' ') recipes: $ran run by a workflow, $exempted exempted until a day; $allowed allowance(s), each until a day)"
