#!/usr/bin/env bash
# Build a LightCraft library from a Lightroom Classic catalog, reconcile it with digiKam, and
# add the digiKam photos taken after the Lightroom catalog ends. See README.lightroom-import.md.
#
#   scripts/lightroom-digikam-migration.sh --config work/migration.env [--from-stage N] [--only N] [--yes]
#
# Stages (each one that changes the library first reports what it would do and asks):
#   1  import the Lightroom catalog (or backup .zip) into a new library   import-lightroom
#   2  relink photos whose drive or folder has another name now           relink-prefix
#   3  mark the photos digiKam no longer has, for review and removal      reconcile
#   4  import the digiKam photos captured since SINCE                     import-new
#
# LightCraft must be running with its control channel (`lightcraft --control 7980`); every
# change is made by the app through its own commands and can be undone there.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
config=""
from_stage=1
only=""
yes=0

usage() {
    sed -n '2,15p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --config) config="${2:-}"; shift 2 ;;
        --from-stage) from_stage="${2:-}"; shift 2 ;;
        --only) only="${2:-}"; shift 2 ;;
        --yes) yes=1; shift ;;
        -h | --help) usage 0 ;;
        *) echo "unknown option: $1" >&2; usage 2 ;;
    esac
done

[[ -n "$config" ]] || { echo "give --config FILE (see scripts/migration.env.example)" >&2; exit 2; }
[[ -f "$config" ]] || { echo "$config: no such file" >&2; exit 2; }
[[ "$from_stage" =~ ^[1-4]$ ]] || { echo "--from-stage expects 1 to 4" >&2; exit 2; }
[[ -z "$only" || "$only" =~ ^[1-4]$ ]] || { echo "--only expects 1 to 4" >&2; exit 2; }

# Settings (the config file is a shell file: VAR="value", DIGIKAM_ROOTS=(...)).
LIGHTROOM_CATALOG=""
LIBRARY_NAME=""
LIBRARY_LOCATION=""
OLD_PREFIX=""
NEW_PREFIX=""
DIGIKAM_DATABASE=""
DIGIKAM_ROOTS=()
SINCE=""
NO_STACKS=1
SKIP_RAW_COMPANIONS=0
CONTROL="127.0.0.1:7980"
WORK="$repo/work"
ALBUM_FOLDER="digiKam reconcile"
# shellcheck source=/dev/null
source "$config"

bin="${D2L_BIN:-$repo/target/release/digikam2lightcraft}"
[[ -x "$bin" ]] || { echo "$bin not built: run \`cargo build --release --locked\` first" >&2; exit 2; }

run_id="$(date +%Y%m%d-%H%M%S)"
reports="$WORK/migration-$run_id"
mkdir -p "$reports"
echo "Reports go to $reports"

wanted() {
    local stage="$1"
    if [[ -n "$only" ]]; then [[ "$stage" == "$only" ]]; else [[ "$stage" -ge "$from_stage" ]]; fi
}

confirm() {
    [[ "$yes" == 1 ]] && return 0
    local answer
    read -r -p "$1 [y/N] " answer
    [[ "$answer" == y* || "$answer" == Y* ]]
}

need() {
    local name="$1"
    [[ -n "${!name:-}" ]] || { echo "$config: set $name" >&2; exit 2; }
}

banner() {
    echo
    echo "=== Stage $1: $2"
}

# A copy of the digiKam database, taken once per run: digiKam must not be writing to it.
snapshot=""
digikam_snapshot() {
    [[ -n "$snapshot" ]] && return 0
    need DIGIKAM_DATABASE
    [[ ${#roots[@]} -gt 0 ]] || { echo "$config: set DIGIKAM_ROOTS" >&2; exit 2; }
    [[ -f "$DIGIKAM_DATABASE" ]] || { echo "$DIGIKAM_DATABASE: no such file" >&2; exit 2; }
    if pgrep -xi digikam > /dev/null 2>&1; then
        echo "digiKam is running: quit it so its database is not changing while it is copied" >&2
        exit 2
    fi
    if [[ -s "$DIGIKAM_DATABASE-wal" ]]; then
        echo "$DIGIKAM_DATABASE-wal is not empty: open and quit digiKam once so it is written back" >&2
        exit 2
    fi
    # (in a folder of its own: reports may not be written next to source data)
    mkdir -p "$reports/digikam"
    snapshot="$reports/digikam/digikam4.db"
    cp "$DIGIKAM_DATABASE" "$snapshot"
    echo "digiKam database copied to $snapshot"
}

# --root ID=/path for each digiKam root (works with macOS's bash 3.2: no mapfile).
roots=()
for root in ${DIGIKAM_ROOTS[@]+"${DIGIKAM_ROOTS[@]}"}; do
    roots+=(--root "$root")
done

if wanted 1; then
    banner 1 "import the Lightroom catalog into a new library"
    need LIGHTROOM_CATALOG
    need LIBRARY_NAME
    need LIBRARY_LOCATION
    echo "Catalog: $LIGHTROOM_CATALOG"
    echo "New library: $LIBRARY_LOCATION/$LIBRARY_NAME (LightCraft creates and opens it)"
    if confirm "Import it?"; then
        "$bin" import-lightroom --control "$CONTROL" --catalog "$LIGHTROOM_CATALOG" \
            --name "$LIBRARY_NAME" --location "$LIBRARY_LOCATION" | tee "$reports/1-import-lightroom.json"
    else
        echo "Stage 1 skipped."
    fi
fi

if wanted 2; then
    banner 2 "relink photos under $OLD_PREFIX to $NEW_PREFIX"
    if [[ -z "$OLD_PREFIX" || -z "$NEW_PREFIX" ]]; then
        echo "OLD_PREFIX / NEW_PREFIX not set: nothing to relink."
    else
        "$bin" relink-prefix --control "$CONTROL" --from "$OLD_PREFIX" --to "$NEW_PREFIX" \
            --output "$reports/2-relink-plan.json"
        if confirm "Relink these photos?"; then
            "$bin" relink-prefix --control "$CONTROL" --from "$OLD_PREFIX" --to "$NEW_PREFIX" --apply \
                | tee "$reports/2-relink.json"
        else
            echo "Stage 2 skipped."
        fi
    fi
fi

if wanted 3; then
    banner 3 "mark the photos digiKam no longer has"
    digikam_snapshot
    "$bin" reconcile --control "$CONTROL" --database "$snapshot" "${roots[@]}" \
        --output "$reports/3-reconcile-plan.json"
    if confirm "Create the review albums in the album folder \"$ALBUM_FOLDER\"?"; then
        "$bin" reconcile --control "$CONTROL" --database "$snapshot" "${roots[@]}" --apply \
            --album-folder "$ALBUM_FOLDER" | tee "$reports/3-reconcile.json"
        echo
        echo "Now review the albums in \"$ALBUM_FOLDER\" in LightCraft, and delete the photos that"
        echo "should go (Delete moves them to Recently Deleted; no file is touched)."
        if [[ "$yes" != 1 ]]; then
            read -r -p "Press Enter when done (stage 4 skips photos the library already has) " _
        fi
    else
        echo "Stage 3 skipped."
    fi
fi

if wanted 4; then
    banner 4 "import the digiKam photos captured since $SINCE"
    need SINCE
    digikam_snapshot
    options=()
    [[ "$NO_STACKS" == 1 ]] && options+=(--no-stacks)
    [[ "$SKIP_RAW_COMPANIONS" == 1 ]] && options+=(--skip-raw-companions)
    "$bin" import-new --control "$CONTROL" --database "$snapshot" "${roots[@]}" --since "$SINCE" \
        ${options[@]+"${options[@]}"} --output "$reports/4-import-new-plan.json"
    if confirm "Import these photos?"; then
        "$bin" import-new --control "$CONTROL" --database "$snapshot" "${roots[@]}" --since "$SINCE" \
            ${options[@]+"${options[@]}"} --apply --output "$reports/4-import-new.json"
    else
        echo "Stage 4 skipped."
    fi
fi

echo
echo "Done. Reports: $reports"
