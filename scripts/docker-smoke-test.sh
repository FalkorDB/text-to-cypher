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

# FalkorDB can come up a moment after the REST API; retry the first write for up to a minute.
write_deadline=$((SECONDS + 60))
while true; do
    reply=$(graph_query "CREATE (:SmokePerson {name: 'Ann'})-[:KNOWS]->(:SmokePerson {name: 'Bob'})") ||
        reply='{"error":"write query request failed"}'
    grep -q '"error"' <<<"$reply" || break
    [ "$SECONDS" -lt "$write_deadline" ] || fail "write query failed: $reply"
    sleep 1
done
echo "✅ Write query ran"

reply=$(graph_query "MATCH (p:SmokePerson) RETURN p.name ORDER BY p.name") || fail "read query request failed"
{ grep -q '"Ann"' <<<"$reply" && grep -q '"Bob"' <<<"$reply"; } || fail "read query returned: $reply"
echo "✅ Read query returned the data"

schema=$("${CURL[@]}" "$BASE/get_schema/$GRAPH") || fail "/get_schema request failed"
grep -q 'SmokePerson' <<<"$schema" || fail "schema is missing the SmokePerson label: $schema"
echo "✅ Schema discovered"

graphs=$("${CURL[@]}" "$BASE/list_graphs") || fail "/list_graphs request failed"
grep -q "$GRAPH" <<<"$graphs" || fail "/list_graphs does not list $GRAPH: $graphs"
echo "✅ Graph listed"

# /load_csv reads files from FalkorDB's import folder, as Snowflake uses it.
docker exec "$NAME" sh -c 'printf "name\nCarol\n" > /var/lib/FalkorDB/import/smoke.csv && chown appuser /var/lib/FalkorDB/import/smoke.csv' ||
    fail "could not write the test CSV into the import folder"
body=$(jq -cn --arg g "$GRAPH" '{data: [[0, {graph_name: $g, csv_file: "smoke.csv",
    cypher_query: "LOAD CSV WITH HEADERS FROM '\''file://smoke.csv'\'' AS row CREATE (p:SmokePerson {name: row.name}) RETURN p.name"}]]}')
reply=$("${CURL[@]}" -X POST "$BASE/load_csv" -H 'Content-Type: application/json' -d "$body") || fail "/load_csv request failed"
grep -q '"Carol"' <<<"$reply" || fail "/load_csv returned: $reply"
echo "✅ /load_csv loaded a file from the import folder"

# A FalkorDB crash leaves no "exited:" line in the logs: the database browser that run.sh starts
# in the background keeps the logging pipe open, so the wrapper never exits. Query the database
# once more so one that died during the test fails here.
reply=$(graph_query "MATCH (p:SmokePerson {name: 'Carol'}) RETURN p.name") || fail "final query request failed"
grep -q '"Carol"' <<<"$reply" || fail "FalkorDB stopped answering during the test: $reply"
echo "✅ FalkorDB still answers"

[ "$(docker inspect -f '{{.State.Running}}' "$NAME")" = "true" ] || fail "container stopped during the test"
# Both supervised programs are meant to run for the container's lifetime, so any "exited:"
# line means one stopped during the test, even one supervisord restarted. The exit status
# can't tell a crash apart: each program runs as `bash -c 'exec <program> | while read ...'`
# without pipefail, so the wrapper reports the logging loop's status 0 ("exit status 0;
# expected") when the program itself fails. A program that kept crashing also enters FATAL.
# The logs are read in full before searching them: piping them into `grep -q` would let grep
# stop at the first match, fail `docker logs` with a broken pipe, and with pipefail turn the
# match into a pass.
logs=$(docker logs "$NAME" 2>&1)
if crashes=$(grep -E 'entered FATAL state|exited: ' <<<"$logs"); then
    fail "a supervised program crashed:
$crashes"
fi
echo "✅ Container still running, no program crashed"

echo "🎉 Smoke test passed for $IMAGE"
