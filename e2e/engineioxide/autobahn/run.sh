#!/usr/bin/env bash
# Runs the permessage-deflate sections of the Autobahn test suite
# against the websocket layer of engineioxide. It requires docker and jq.
set -euo pipefail
cd "$(dirname "$0")"

cargo build -r -p engineioxide-e2e --bin engineioxide-ws-echo -F ws-echo
../../../target/release/engineioxide-ws-echo &
trap "kill $!" EXIT
ports=$(jq -r '.servers[].url | split(":")[2]' fuzzingclient.json)
for port in $ports; do
    timeout 30 bash -c "until (echo > /dev/tcp/127.0.0.1/$port) 2>/dev/null; do sleep 0.1; done"
done

docker run --rm --network host -v "$PWD:/autobahn" crossbario/autobahn-testsuite:25.10.1 \
    wstest -m fuzzingclient -s /autobahn/fuzzingclient.json

# A server that declines the extension is reported as UNIMPLEMENTED, so every case must be OK.
jq -r --slurpfile config fuzzingclient.json '
    ($config[0].servers | map(.agent)) as $agents
    | [$agents[] as $agent | (.[$agent] // {} | to_entries[]) | {agent: $agent, case: .key} + .value] as $cases
    | ($cases | map(select(.behavior != "OK" or .behaviorClose != "OK"))) as $failed
    | ($agents | map(select(. as $agent | $cases | any(.agent == $agent) | not))) as $missing
    | ($failed[] | "\(.agent) \(.case): \(.behavior), close: \(.behaviorClose)"),
      ($missing[] | "\(.): no result"),
      "\($cases | length - ($failed | length))/\($cases | length) cases passed",
      (if ($failed + $missing | length) > 0 then halt_error(1) else empty end)
' reports/index.json
