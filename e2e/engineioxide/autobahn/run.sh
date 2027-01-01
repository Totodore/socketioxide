#!/usr/bin/env bash
# Runs the permessage-deflate sections of the Autobahn test suite
# against the websocket layer of engineioxide. It requires docker and jq.
set -euo pipefail
cd "$(dirname "$0")"

cargo build -r -p engineioxide-e2e --bin engineioxide-ws-echo -F ws-echo
../../../target/release/engineioxide-ws-echo &
trap "kill $!" EXIT
for port in $(jq -r '.servers[].url | split(":")[2]' fuzzingclient.json); do
    timeout 30 bash -c "until (echo > /dev/tcp/127.0.0.1/$port) 2>/dev/null; do sleep 0.1; done"
done

# The fuzzing client keeps the traffic of a whole run in memory, which is more than 16GB
# for all these cases. So each section is a run of its own, with its own spec and report.
# It is also the bottleneck, so the agents are tested in parallel.
rm -rf reports && mkdir reports
for section in $(jq -r '.cases[] | rtrimstr(".*")' fuzzingclient.json); do
    pids=()
    for agent in $(jq -r '.servers[].agent' fuzzingclient.json); do
        run="$section-$agent"
        jq --arg section "$section" --arg agent "$agent" --arg run "$run" '
            .cases = ["\($section).*"] | .servers |= map(select(.agent == $agent)) | .outdir += "/\($run)"
        ' fuzzingclient.json > "reports/$run.json"
        docker run --rm --network host --user "$(id -u):$(id -g)" -v "$PWD:/autobahn" \
            crossbario/autobahn-testsuite:25.10.1 \
            wstest -m fuzzingclient -s "/autobahn/reports/$run.json" &
        pids+=($!)
    done
    for pid in "${pids[@]}"; do
        wait "$pid"
    done
done

# A server that declines the extension is reported as UNIMPLEMENTED, so every case must be OK.
jq -r -s --slurpfile config fuzzingclient.json '
    (reduce .[] as $report ({}; . * $report)) as $report
    | ($config[0].servers | map(.agent)) as $agents
    | [$agents[] as $agent | ($report[$agent] // {} | to_entries[]) | {agent: $agent, case: .key} + .value] as $cases
    | ($cases | map(select(.behavior != "OK" or .behaviorClose != "OK"))) as $failed
    | ($agents | map(select(. as $agent | $cases | any(.agent == $agent) | not))) as $missing
    | ($failed[] | "\(.agent) \(.case): \(.behavior), close: \(.behaviorClose)"),
      ($missing[] | "\(.): no result"),
      "\(($cases | length) - ($failed | length))/\($cases | length) cases passed",
      (if ($failed + $missing | length) > 0 then "" | halt_error(1) else empty end)
' reports/*/index.json
