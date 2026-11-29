#!/usr/bin/env bash
# Instrument the library and the probe where generic engine code is instantiated.
set -euo pipefail
rustc=$1
shift
args=("$@")
for ((i = 0; i + 1 < ${#args[@]}; i++)); do
    if [[ ${args[i]} == --crate-name && ( ${args[i+1]} == beaver_dict || ${args[i+1]} == list_coverage_wasm ) ]]; then
        link=()
        if [[ -n ${BEAVER_PROFILE_RUNTIME:-} ]]; then
            link=(-C "link-arg=$BEAVER_PROFILE_RUNTIME")
        fi
        exec "$rustc" "$@" -C instrument-coverage -Z no-profiler-runtime \
            -Z coverage-options=branch "${link[@]}"
    fi
done
exec "$rustc" "$@"
