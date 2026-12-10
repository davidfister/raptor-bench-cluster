#!/bin/bash --login
#SBATCH -N2 -n2
#SBATCH --partition=cpu-genoa
#SBATCH --cpus-per-task=192
#SBATCH --time=00:30:00
#SBATCH --job-name=ghz-java
#SBATCH --output=logs/java/slurm_%j.log
#SBATCH --mem=600G

cd "$SLURM_SUBMIT_DIR"
ROOT="$PWD"

CPUS_FOR_SERVER=$1

export SRUN_CPUS_PER_TASK=$SLURM_CPUS_PER_TASK #TODO do i need this?

set -euo pipefail

TAG=${2:-untagged}
LOG_DIR="$ROOT/logs/java/$TAG/$SLURM_JOB_ID"
GHZ="$ROOT/.tools/ghz"
JAVA_DIR="$ROOT/external/parallel-qsim-berlin"
PROTO="$JAVA_DIR/src/main/proto/routing.proto"
PAYLOAD="$ROOT/scripts/payload.json"

nodes=($(scontrol show hostnames "$SLURM_NODELIST"))
server_node="${nodes[0]}"
client_node="${nodes[1]}"

PORT=50051

host="$server_node$IB_DOMAIN"
CONFIG_TAG="ghz-java"
THREADS=$(( CPUS_FOR_SERVER > 2 ? CPUS_FOR_SERVER - 2 : 1 ))

MAX_CONN=${MAX_CONN:-$SRUN_CPUS_PER_TASK}
JOB_SUFFIX=${SLURM_JOB_ID:-$(date +%s)}

 #----------------------------------------------------------------------
# Environment setup (Conda etc.) TODO: do i need this?

which conda
conda --version

set +u; conda activate routing; set -u

# Disable colored output for cleaner logs
export NO_COLOR=1

 #----------------------------------------------------------------------
# Start the server (Java gRPC router)
# #----------------------------------------------------------------------


NUMA=${NUMA:-"-XX:+UseNUMA"}
MEMORY=${MEMORY:-31G}
JAR=$(ls "$JAVA_DIR"/parallel-qsim-berlin-*.jar | head -n1)
srun -N1 -n1 -w "$server_node" --cpus-per-task="$CPUS_FOR_SERVER" \
    --chdir="$JAVA_DIR" \
    --output="$LOG_DIR/${CONFIG_TAG}_${JOB_SUFFIX}_server.log" \
	java -Xmx"$MEMORY" \
	 $NUMA \
	-Dmatsim.preferLocalDtds=true \
	-cp "$JAR" org.matsim.routing.ph.RoutingServerPH \
	--config "../config/berlin-v6.4-10pct.config.xml" \
	--output "$LOG_DIR/matsim_data_${SLURM_JOB_ID}" \
	--threads "$THREADS" \
	--localFiles &
	

server_pid=$!
trap 'kill "$server_pid" 2>/dev/null || true' EXIT

for _ in $(seq 120); do
    timeout 1 bash -c "</dev/tcp/$host/$PORT" 2>/dev/null && break
    sleep 1
done

i=1
list=()

ghz() {
	srun -N1 -n1 -w "$client_node" \
		"$GHZ" --insecure \
	  	--proto "$PROTO" \
		--call routing.RoutingService/GetRoute \
		-D "$PAYLOAD" \
	  	"$@" \
		"$host:$PORT"
}

#warmup
ghz -c 4 -n 2000 > /dev/null

while (( i <= ${CPUS_FOR_SERVER:-1} * 4 )); do
    list+=("$i")
    i=$((i * 2))
done

for c in "${list[@]}"; do
	conn=$(( c < MAX_CONN ? c : MAX_CONN ))
	
	ghz -c "$c" --connections="$conn" -z 10s -O pretty -o "$LOG_DIR/cpus${CPUS_FOR_SERVER}_threads${THREADS}_concurrency${c}_${SLURM_JOB_ID}.json"
done


echo "Run completed for configuration: $CONFIG_TAG"

kill "$server_pid" 2>/dev/null || true # replace with serverside shutdown later
wait "$server_pid" 2>/dev/null || true
