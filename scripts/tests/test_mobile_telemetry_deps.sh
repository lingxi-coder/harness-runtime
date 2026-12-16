#!/usr/bin/env bash
# Exercise actual target resolution without needing either cross toolchain.
set -euo pipefail
cd "$(dirname "$0")/../.."

check_exporters() {
    local target=$1 expected=$2 deps package
    shift 2
    deps=$(cargo tree --locked --offline --target "$target" -e normal --prefix none --format '{p}' "$@")
    for package in opentelemetry-otlp opentelemetry-prometheus prometheus tonic; do
        if grep -q "^$package " <<<"$deps"; then
            [[ $expected == present ]] && continue
        else
            [[ $expected == absent ]] && continue
        fi
        echo "$target expected $package $expected in $*" >&2
        exit 1
    done
}

for target in aarch64-linux-android aarch64-apple-ios; do
    check_exporters "$target" absent -p harness-runtime --no-default-features --features mobile,uniffi
    check_exporters "$target" present -p telemetry --features mobile-exporters
done
check_exporters aarch64-apple-darwin present -p telemetry
