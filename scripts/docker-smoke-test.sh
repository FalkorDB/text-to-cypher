#!/usr/bin/env bash
# Starts a built text-to-cypher image and checks that it actually works:
# FalkorDB and the REST API come up, queries run, the schema is discovered and
# /load_csv reads from the import folder. No LLM key is needed.
#
# Usage: scripts/docker-smoke-test.sh <image> [platform]
#   scripts/docker-smoke-test.sh text-to-cypher:v0.3.1
#   scripts/docker-smoke-test.sh falkordb/text-to-cypher:v0.3.1 linux/arm64
set -euo pipefail

IMAGE="${1:?usage: $0 <image> [platform]}"
PLATFORM="${2:-}"
NAME="t2c-smoke-$$"
GRAPH="smoke_test"
PORT="${SMOKE_REST_PORT:-18080}"
BASE="http://127.0.0.1:${PORT}"
# Emulated platforms (arm64 under QEMU) start much slower.
STARTUP_TIMEOUT="${SMOKE_STARTUP_TIMEOUT:-120}"
# Every request has a deadline, so an image that accepts connections but never answers can't
# hold the release job open.
CURL=(curl -sS --connect-timeout 5 --max-time 30)

fail() {
    echo "❌ $*"
    exit 1
}

# On any failure, including a command that set -e stops at, print the container's logs before
# removing it. A successful run cleans up silently.
cleanup() {
    local status=$?
    if [ "$status" -ne 0 ]; then
        echo "---- container logs ----"
        docker logs "$NAME" 2>&1 | tail -n 80 || true
    fi
    docker rm -f "$NAME" >/dev/null 2>&1 || true
}
trap cleanup EXIT

# Runs one /graph_query row and prints the JSON reply.
graph_query() {
    local body
    body=$(jq -cn --arg g "$GRAPH" --arg q "$1" '{data: [[0, {graph_name: $g, query: $q}]]}')
    "${CURL[@]}" -X POST "$BASE/graph_query" -H 'Content-Type: application/json' -d "$body"
}

echo "🚀 Starting $IMAGE ${PLATFORM:+($PLATFORM)}"
docker run -d --name "$NAME" ${PLATFORM:+--platform "$PLATFORM"} -p "127.0.0.1:${PORT}:8080" "$IMAGE" >/dev/null

echo "⏳ Waiting up to ${STARTUP_TIMEOUT}s for the REST API"
deadline=$((SECONDS + STARTUP_TIMEOUT))
until [ "$(curl -s --connect-timeout 2 --max-time 5 -o /dev/null -w '%{http_code}' "$BASE/list_graphs")" = "200" ]; do
    [ "$(docker inspect -f '{{.State.Running}}' "$NAME")" = "true" ] || fail "container exited during startup"
    [ "$SECONDS" -lt "$deadline" ] || fail "REST API did not answer within ${STARTUP_TIMEOUT}s"
    sleep 1
done
echo "✅ REST API is up"

# FalkorDB can come up a moment after the REST API; retry the first write.
for ((i = 0; i < 30; i++)); do
    reply=$(graph_query "CREATE (:SmokePerson {name: 'Ann'})-[:KNOWS]->(:SmokePerson {name: 'Bob'})") ||
        reply='{"error":"write query request failed"}'
    echo "$reply" | grep -q '"error"' || break
    sleep 1
done
echo "$reply" | grep -q '"error"' && fail "write query failed: $reply"
echo "✅ Write query ran"

reply=$(graph_query "MATCH (p:SmokePerson) RETURN p.name ORDER BY p.name") || fail "read query request failed"
echo "$reply" | grep -q '"Ann"' && echo "$reply" | grep -q '"Bob"' || fail "read query returned: $reply"
echo "✅ Read query returned the data"

schema=$("${CURL[@]}" "$BASE/get_schema/$GRAPH") || fail "/get_schema request failed"
echo "$schema" | grep -q 'SmokePerson' || fail "schema is missing the SmokePerson label: $schema"
echo "✅ Schema discovered"

"${CURL[@]}" "$BASE/list_graphs" | grep -q "$GRAPH" || fail "/list_graphs does not list $GRAPH"
echo "✅ Graph listed"

# /load_csv reads files from FalkorDB's import folder, as Snowflake uses it.
docker exec "$NAME" sh -c 'printf "name\nCarol\n" > /var/lib/FalkorDB/import/smoke.csv && chown appuser /var/lib/FalkorDB/import/smoke.csv' ||
    fail "could not write the test CSV into the import folder"
body=$(jq -cn --arg g "$GRAPH" '{data: [[0, {graph_name: $g, csv_file: "smoke.csv",
    cypher_query: "LOAD CSV WITH HEADERS FROM '\''file://smoke.csv'\'' AS row CREATE (p:SmokePerson {name: row.name}) RETURN p.name"}]]}')
reply=$("${CURL[@]}" -X POST "$BASE/load_csv" -H 'Content-Type: application/json' -d "$body") || fail "/load_csv request failed"
echo "$reply" | grep -q '"Carol"' || fail "/load_csv returned: $reply"
echo "✅ /load_csv loaded a file from the import folder"

[ "$(docker inspect -f '{{.State.Running}}' "$NAME")" = "true" ] || fail "container stopped during the test"
if docker logs "$NAME" 2>&1 | grep -q 'entered FATAL state'; then
    fail "a supervised program entered the FATAL state"
fi
echo "✅ Container still running, no FATAL programs"

echo "🎉 Smoke test passed for $IMAGE"
