#!/bin/bash
# Compares responses/java/pN.json with responses/rust/pN.json, file by file.
# For each request it prints one of:
#   same                    identical responses
#   same arrival, other way different route, but arriving at the same time (a tie:
#                           equally good, the way doesn't matter)
#   DIFFERENT ARRIVAL       arrival times differ; the diff follows
# and a summary at the end.
#
# The "attributes" field (totalRouteCost) is removed before comparing:
# only the Rust server sends it, so it would make every file differ.
#
# usage: scripts/compare-responses.sh

ROOT=$(cd "$(dirname "$0")/.." && pwd)
JAVA="$ROOT/responses/java"
RUST="$ROOT/responses/rust"

# arrival time in seconds = departure + travel time of the last leg
arrival() {
    jq '.legs[-1] | ((.depTimeNs | tonumber) + (.travTimeNs | tonumber)) / 1e9' "$1"
}

same=0
tie=0
different=0

for java_file in "$JAVA"/p*.json; do
    name=$(basename "$java_file")
    rust_file="$RUST/$name"

    if diff <(jq 'del(.. | .attributes?)' "$java_file") \
            <(jq 'del(.. | .attributes?)' "$rust_file") > /dev/null; then
        echo "$name: same"
        same=$((same + 1))
    elif [ "$(arrival "$java_file")" = "$(arrival "$rust_file")" ]; then
        echo "$name: same arrival, other way"
        tie=$((tie + 1))
    else
        echo "$name: DIFFERENT ARRIVAL java=$(arrival "$java_file") rust=$(arrival "$rust_file") (< java, > rust)"
        diff <(jq 'del(.. | .attributes?)' "$java_file") \
             <(jq 'del(.. | .attributes?)' "$rust_file")
        echo
        different=$((different + 1))
    fi
done

echo "$same same, $tie same arrival but other way, $different different arrival"
