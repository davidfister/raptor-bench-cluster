#!/bin/bash --login
#SBATCH -N1 -n1
#SBATCH --cpus-per-task=4
#SBATCH --mem=32G
#SBATCH --time=00:10:00
#SBATCH --job-name=run-requests
#SBATCH --output=logs/run-requests_%j.log
# Starts the Java or the Rust routing server, sends it the first N requests
# of scripts/payload.json one by one and saves every response.
#
# usage, locally:      scripts/run-requests.sh java|rust [N]
#        on the cluster: make responses-java|responses-rust [N=...]   (sbatch, see Makefile)
#
# N defaults to 500. Needs grpcurl in .tools/ (make tools/grpcurl) and jq.
# Output: responses/<server>/p0.json ... p<N-1>.json, the server log and its profiling CSV.

SERVER=$1
N=${2:-500}
MEMORY=${MEMORY:-4G}   # Java heap

# under sbatch, $0 is a copy in Slurm's spool folder: use the folder the job was submitted from
ROOT=${SLURM_SUBMIT_DIR:-$(cd "$(dirname "$0")/.." && pwd)}
OUT="$ROOT/responses/$SERVER"
PAYLOAD="$ROOT/scripts/payload.json"
mkdir -p "$OUT"

# 1. Start the server in the background.
if [ "$SERVER" = java ]; then
    PORT=50051
    # on the cluster Java comes from the conda environment (like bench-java.sh)
    if [ -n "$SLURM_JOB_ID" ]; then conda activate routing; fi
    cd "$ROOT/external/parallel-qsim-berlin"
    java -Xmx"$MEMORY" -Dmatsim.preferLocalDtds=true \
        -cp parallel-qsim-berlin-*.jar org.matsim.routing.ph.RoutingServerPH \
        --config ../config/berlin-v6.4-10pct.config.xml --localFiles \
        --output "$OUT/profiling" --threads 1 \
        > "$OUT/server.log" 2>&1 &
else
    PORT=50052
    cd "$ROOT/vulture-matsim"   # the server's default input paths are relative to this folder
    # builds the release binary first if it is missing or out of date
    cargo run --release --locked -- --threads 1 --output "$OUT/profiling" \
        > "$OUT/server.log" 2>&1 &
fi
SERVER_PID=$!
cd "$ROOT"

grpc() {
    .tools/grpcurl -plaintext \
        -import-path external/parallel-qsim-berlin/src/main/proto -proto routing.proto \
        "$@"
}

echo "Waiting for the $SERVER server on port $PORT ..."
until (echo > /dev/tcp/localhost/$PORT) 2>/dev/null; do sleep 1; done

# 2. + 3. Send the requests one by one (one request per line), save each response.
i=0
jq -c ".[:$N][]" "$PAYLOAD" | while read -r request; do
    grpc -d "$request" localhost:$PORT routing.RoutingService/GetRoute > "$OUT/p$i.json"
    echo "p$i done"
    i=$((i + 1))
done

# 4. Shut the server down (it writes its profiling CSV) and wait until it has exited.
grpc localhost:$PORT routing.RoutingService/Shutdown
wait $SERVER_PID
echo "Responses are in $OUT"
