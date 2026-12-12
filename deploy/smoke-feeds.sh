#!/bin/bash
set -euo pipefail

cd "$(dirname "$0")/.."
: "${GLITCH_WEB_DIR:?set GLITCH_WEB_DIR to the pinned Web checkout}"
export GLITCH_WEB_DIR
export GLITCH_FEEDS_HOST=glitch.test GLITCH_LAB_HOST=lab.test
export GLITCH_MARKET_REPLAY_FILE= GLITCH_MARKET_REPLAY_RELOAD=false GLITCH_MARKET_SPOT_PAIRS= GLITCH_MARKET_COINBASE_TAKER_BPS=
export COMPOSE_PROJECT_NAME=glitch-feeds-ci-$$
export GLITCH_PROXY_NETWORK="$COMPOSE_PROJECT_NAME"
work=$(mktemp -d)
export GLITCH_FEEDS_PROXY_TOKEN_FILE="$work/feeds-token"
export GLITCH_LAB_PROXY_TOKEN_FILE="$work/lab-token"
compose=(docker compose --env-file /dev/null --profile lab --profile smoke -f compose.yaml -f deploy/proxy.compose.yaml
    -f deploy/smoke-proxy.compose.yaml -f deploy/smoke-feeds.compose.yaml)

cleanup() {
    local status=$?
    if (( status != 0 )); then "${compose[@]}" logs --tail 60 feeds lab smoke-proxy || true; fi
    "${compose[@]}" down --volumes --remove-orphans || status=$?
    if [[ ${network_created:-} == yes ]]; then docker network rm "$GLITCH_PROXY_NETWORK" >/dev/null || status=$?; fi
    rm -rf -- "$work"
    exit "$status"
}
trap cleanup EXIT

openssl rand -hex 32 > "$GLITCH_FEEDS_PROXY_TOKEN_FILE"
openssl rand -hex 32 > "$GLITCH_LAB_PROXY_TOKEN_FILE"
chmod 0444 "$GLITCH_FEEDS_PROXY_TOKEN_FILE" "$GLITCH_LAB_PROXY_TOKEN_FILE"
docker network create --internal "$GLITCH_PROXY_NETWORK" >/dev/null
network_created=yes

"${compose[@]}" build feeds lab smoke-browser
"${compose[@]}" run --rm --no-deps -T --entrypoint /bin/true lab
"${compose[@]}" run --rm --no-deps -T -v "${COMPOSE_PROJECT_NAME}_lab-data:/var/lib/glitch-lab" \
    --entrypoint glitch-lab feeds init --home /var/lib/glitch-lab
"${compose[@]}" up --wait --wait-timeout 120 feeds lab smoke-proxy
"${compose[@]}" run --rm --no-deps -T smoke-browser
