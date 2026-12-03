#!/usr/bin/env bash
set -euo pipefail

source_dir=$(cd -- "$(dirname -- "$0")" && pwd)
jar=${TLA2TOOLS_JAR:-$HOME/.cache/tla/tla2tools.jar}
if [[ ! -r $jar ]]; then
    echo "Set TLA2TOOLS_JAR to the path of tla2tools.jar." >&2
    exit 1
fi
jar=$(realpath -- "$jar")
parent=${TMPDIR:-/tmp}
if [[ -d /temp ]]; then parent=/temp; fi
work=$(mktemp -d -p "${TLC_TMPDIR:-$parent}" gantry-tlc.XXXXXXXX)
trap 'rm -r -- "$work"' EXIT
cp -- "$source_dir"/*.tla "$source_dir"/*.cfg "$work"
cd -- "$work"
mkdir javatmp

check() {
    local config=$1 kind=${2:-pass} property=${3:-}
    local status=0 expected=0 message output="$config.log"
    java -XX:-UseContainerSupport -XX:+UseParallelGC -Xmx512m "-Djava.io.tmpdir=$PWD/javatmp" \
        -cp "$jar" tlc2.TLC -workers 2 -metadir "$PWD/$config-states" \
        -config "$config.cfg" MCGantry > "$output" 2>&1 || status=$?
    case "$kind" in
        pass) message="Model checking completed. No error has been found." ;;
        invariant) expected=12; message="Error: Invariant $property is violated." ;;
        action) expected=13; message="Error: Action property $property is violated." ;;
        temporal) expected=13; message="Error: Temporal properties were violated." ;;
    esac
    if [[ $status != "$expected" ]] || ! grep -Fxq "$message" "$output"; then
        cat -- "$output" >&2
        echo "$config expected exit $expected and '$message', got exit $status." >&2
        return 1
    fi
    if [[ $kind == pass ]]; then
        echo "$config passed"
        grep -E '^[0-9]+ states generated,|^The depth of the complete state graph' "$output"
    else
        echo "$config reached the expected counterexample for $property"
    fi
}

witness() {
    local model=$1 name=$2 kind=${3:-invariant} directive=INVARIANT
    if [[ $kind == temporal ]]; then directive=PROPERTY; fi
    cat > "$name.cfg" <<CFG
SPECIFICATION Spec
CONSTANTS Model <- $model
          Fault = "none"
$directive $name
CFG
    check "$name" "$kind" "$name"
}

case "${1:-}" in
    spec)
        check Gantry
        check Epochs
        for property in NoColdReady NoWarmReady NoColdReadyAfterGateExit NoOverlappingStarts NoOverlappingProbes; do
            witness Graph "$property"
        done
        for property in NoReadyAfterMiss NoDeadlineWithWork NoCheckReady NoMissingDiagnosis NoStartDiagnosis \
                        NoFatalDiagnosis NoNegativeCheck NoProbeTimeout NoExitDiagnosis NoReplacementDiagnosis; do
            witness Epochs "$property"
        done
        witness Epochs NoGreenAfterFatalOnSameBoot temporal
        ;;
    bugs)
        for config in *Bug.cfg; do
            read -r directive property < <(awk '$1 == "INVARIANT" || $1 == "PROPERTY" {print}' "$config")
            case "$directive/$property" in
                INVARIANT/*) kind=invariant ;;
                PROPERTY/RequestTerminates) kind=temporal ;;
                PROPERTY/*) kind=action ;;
            esac
            check "${config%.cfg}" "$kind" "$property"
        done
        ;;
    *) echo "Usage: bash spec/check.sh spec|bugs" >&2; exit 2 ;;
esac
