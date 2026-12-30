#!/usr/bin/env bash
# Run the container-backed end-to-end suites locally with the same commands CI
# uses. Requires podman or docker; the script picks whichever is on PATH or
# honours CONTAINER_RUNTIME.
set -euo pipefail

cd "$(dirname "$0")/.."

# Container image tags live in scripts/e2e-images.env, shared with the compose
# file and CI workflows.
set -a
. scripts/e2e-images.env
set +a

usage() {
    echo "usage: $0 [sql|sql-load|views|nacos|recursive|all]" >&2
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

runtime=""
suffix="$$"
containers=()
release_built=0

build_release() {
    if ((release_built == 0)); then
        cargo build --release
        release_built=1
    fi
}

ensure_runtime() {
    if [[ -z "$runtime" ]]; then
        runtime="$(pick_runtime)"
    fi
}

cleanup() {
    if [[ -n "$runtime" ]] && ((${#containers[@]})); then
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
    ensure_runtime
    local pg="doggy-e2e-${suffix}-pg"
    local mysql="doggy-e2e-${suffix}-mysql"
    containers+=("$pg" "$mysql")
    "$runtime" run -d --name "$pg" \
        -e POSTGRES_USER=doggy -e POSTGRES_PASSWORD=doggy -e POSTGRES_DB=doggy \
        -p 5432:5432 "$POSTGRES_IMAGE" >/dev/null
    "$runtime" run -d --name "$mysql" \
        -e MYSQL_ROOT_PASSWORD=doggy -p 3306:3306 "$MYSQL_IMAGE" >/dev/null
    wait_until postgres "$runtime" exec "$pg" pg_isready -U doggy
    wait_until mysql "$runtime" exec "$mysql" mysqladmin ping -h 127.0.0.1 -uroot -pdoggy
    DOGGY_TEST_PG_URL=postgres://doggy:doggy@127.0.0.1:5432/doggy \
    DOGGY_TEST_MYSQL_URL=mysql://root:doggy@127.0.0.1:3306 \
        cargo test -p doggy-dns-sql \
        --lib --test sql_multi_backend_test --test sql_backend_lifecycle_test \
        -- --ignored --nocapture
}

run_views() {
    build_release
    python3 scripts/views_e2e.py \
        --binary target/release/doggy-dns \
        --report target/views-e2e-report.json
}

run_sql_load() {
    build_release
    python3 scripts/generate_sql_zone_fixture.py --out target/sql-fixture \
        --zones "${SQL_E2E_ZONES:-4}" --names "${SQL_E2E_NAMES:-5000}" \
        --max-zone-names "${SQL_E2E_MAX_ZONE_NAMES:-100}"
    local duration="${SQL_E2E_DURATION:-5}"
    local limit="${SQL_E2E_LIMIT:-1000}"
    python3 scripts/sql_e2e_load.py --duration "$duration" --warmup 1 --limit "$limit" --observability-interval 1 \
        --load-mode lazy --report target/sql-e2e-lazy.json
    python3 scripts/sql_e2e_load.py --duration "$duration" --warmup 1 --limit "$limit" --observability-interval 1 \
        --load-mode snapshot --report target/sql-e2e-snapshot.json
    python3 scripts/sql_e2e_load.py --duration "$duration" --warmup 1 --limit "$limit" --observability-interval 1 \
        --load-mode mixed --bump-serial --report target/sql-e2e-mixed.json
    python3 scripts/sql_e2e_load.py --duration "$duration" --warmup 1 --limit "$limit" --observability-interval 1 \
        --load-mode lazy --weighted-names-percent 50 --record-weights 5,0,7 \
        --report target/sql-e2e-weighted.json
}

nacos_ready() {
    "$runtime" logs "$1" 2>&1 | grep -i 'Nacos started successfully'
}

run_nacos() {
    ensure_runtime
    local nacos="doggy-e2e-${suffix}-nacos"
    containers+=("$nacos")
    "$runtime" run -d --name "$nacos" \
        -e MODE=standalone -e NACOS_AUTH_ENABLE=false \
        -e JVM_XMS=512m -e JVM_XMX=512m \
        -p 127.0.0.1:9848:9848 \
        "$NACOS_IMAGE" >/dev/null
    if ! wait_until nacos nacos_ready "$nacos"; then
        "$runtime" logs "$nacos" >&2 || true
        return 1
    fi
    local -x DOGGY_NACOS_ADDR=127.0.0.1:8848
    local rc=0
    cargo test --test nacos_e2e_test -- --ignored --nocapture || rc=1
    if ((rc == 0)); then
        cargo test --test runtime_smoke_test nacos_config::live_configuration_subscription \
            -- --ignored --nocapture || rc=1
    fi
    if ((rc != 0)); then
        "$runtime" logs "$nacos" >&2 || true
    fi
    return "$rc"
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
    sql-load)
        run_sql_load
        ;;
    views)
        run_views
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
        run_views
        run_sql_load
        if ! run_recursive; then
            echo "warning: skipped recursive hermetic e2e (needs Linux + root)" >&2
        fi
        ;;
    *)
        usage
        ;;
esac
