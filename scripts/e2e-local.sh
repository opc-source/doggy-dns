#!/usr/bin/env bash
# Run the container-backed end-to-end suites locally with the same commands CI
# uses. Requires podman or docker; the script picks whichever is on PATH or
# honours CONTAINER_RUNTIME.
set -euo pipefail

cd "$(dirname "$0")/.."

usage() {
    echo "usage: $0 [sql|nacos|recursive|all]" >&2
    exit 2
}

pick_runtime() {
    if [[ -n "${CONTAINER_RUNTIME:-}" ]]; then
        printf '%s\n' "$CONTAINER_RUNTIME"
        return
    fi
    if command -v podman >/dev/null 2>&1; then
        printf 'podman\n'
        return
    fi
    if command -v docker >/dev/null 2>&1; then
        printf 'docker\n'
        return
    fi
    echo "error: neither podman nor docker is on PATH (set CONTAINER_RUNTIME)" >&2
    exit 1
}

runtime="$(pick_runtime)"
suffix="$$"
containers=()

cleanup() {
    if ((${#containers[@]})); then
        "$runtime" rm -f "${containers[@]}" >/dev/null 2>&1 || true
    fi
}
trap cleanup EXIT

wait_until() {
    local label="$1"
    shift
    local attempts="${WAIT_ATTEMPTS:-60}"
    for ((i = 1; i <= attempts; i++)); do
        if "$@" >/dev/null 2>&1; then
            echo "$label ready after $i attempt(s)"
            return 0
        fi
        sleep 2
    done
    echo "error: $label did not become ready" >&2
    return 1
}

run_sql() {
    local pg="doggy-e2e-${suffix}-pg"
    local mysql="doggy-e2e-${suffix}-mysql"
    containers+=("$pg" "$mysql")
    "$runtime" run -d --name "$pg" \
        -e POSTGRES_USER=doggy -e POSTGRES_PASSWORD=doggy -e POSTGRES_DB=doggy \
        -p 5432:5432 postgres:15 >/dev/null
    "$runtime" run -d --name "$mysql" \
        -e MYSQL_ROOT_PASSWORD=doggy -p 3306:3306 mysql:8.4 >/dev/null
    wait_until postgres "$runtime" exec "$pg" pg_isready -U doggy
    wait_until mysql "$runtime" exec "$mysql" mysqladmin ping -h 127.0.0.1 -uroot -pdoggy
    DOGGY_TEST_PG_URL=postgres://doggy:doggy@127.0.0.1:5432/doggy \
    DOGGY_TEST_MYSQL_URL=mysql://root:doggy@127.0.0.1:3306 \
        cargo test -p doggy-dns-sql \
        --lib --test sql_multi_backend_test --test sql_backend_lifecycle_test \
        -- --ignored --nocapture
}

nacos_ready() {
    "$runtime" logs "$1" 2>&1 | grep -i 'Nacos started successfully'
}

run_nacos() {
    local nacos="doggy-e2e-${suffix}-nacos"
    containers+=("$nacos")
    "$runtime" run -d --name "$nacos" \
        -e MODE=standalone -e NACOS_AUTH_ENABLE=false \
        -e JVM_XMS=512m -e JVM_XMX=512m \
        -p 127.0.0.1:9848:9848 \
        nacos/nacos-server:v2.5.4 >/dev/null
    wait_until nacos nacos_ready "$nacos"
    local -x DOGGY_NACOS_ADDR=127.0.0.1:8848
    cargo test --test nacos_e2e_test -- --ignored --nocapture
    cargo test --test runtime_smoke_test nacos_config::live_configuration_subscription -- --ignored --nocapture
}

run_recursive() {
    if [[ "$(uname -s)" != "Linux" ]] || [[ "${EUID:-$(id -u)}" -ne 0 ]]; then
        echo "recursive hermetic e2e binds 127.0.0.1:53; run:" >&2
        echo "  sudo env \"PATH=\$PATH\" cargo test -p doggy-dns-plugin --features recursor --test recursive_hermetic_test -- --ignored --nocapture" >&2
        return 1
    fi
    cargo test -p doggy-dns-plugin --features recursor \
        --test recursive_hermetic_test -- --ignored --nocapture
}

mode="${1:-all}"
case "$mode" in
    sql)
        run_sql
        ;;
    nacos)
        run_nacos
        ;;
    recursive)
        run_recursive
        ;;
    all)
        run_sql
        run_nacos
        if ! run_recursive; then
            echo "warning: skipped recursive hermetic e2e (needs Linux + root)" >&2
        fi
        ;;
    *)
        usage
        ;;
esac
