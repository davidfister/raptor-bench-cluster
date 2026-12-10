#!/bin/bash
# Submits bench-java.sh and bench-rust.sh for every CPU count, one job after the other:
# each job waits until the previous one has ended (afterany), so no two run at the same time.
#
# usage: make bench PARTITION=cpu-genoa CPUS=192,128,64
#        scripts/dispatch.sh cpu-genoa 192,128,64
# Order: java 192, rust 192, java 128, rust 128, ...

PARTITION=$1
CPUS_LIST=$2

set -euo pipefail
mkdir -p logs/java logs/rust

dependency=""
for cpus in ${CPUS_LIST//,/ }; do
    for server in java rust; do
        job=$(sbatch --parsable --partition="$PARTITION" $dependency "scripts/bench-$server.sh" "$cpus" "$TAG")
        echo "bench-$server CPUS=$cpus: job $job"
        dependency="--dependency=afterany:$job"
    done
done

