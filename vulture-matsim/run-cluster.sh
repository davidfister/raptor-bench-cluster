#!/bin/bash --login
#SBATCH -N2 -n2
#SBATCH --partition=cpu-genoa
#SBATCH --cpus-per-task=32
#SBATCH --time=00:10:00
#SBATCH --job-name=ghz-vulture
#SBATCH --output=logs/run-raptor_%j.log
#SBATCH --mem=150G

#START FROM MAKEFILE DIR

export SRUN_CPUS_PER_TASK=$SLURM_CPUS_PER_TASK #TODO do i need this?

set -euo pipefail

LOG_DIR=logs

nodes=($(scontrol show hostnames "$SLURM_NODELIST"))
server_node="${nodes[0]}"
client_node="${nodes[1]}"

PORT=50052

host="$server_node$IB_DOMAIN"
CONFIG_TAG="ghz-vulture"
THREADS=$(( SRUN_CPUS_PER_TASK > 2 ? SRUN_CPUS_PER_TASK - 2 : 1 ))
MAX_CONN=${MAX_CONN:-$SRUN_CPUS_PER_TASK}
(
srun -N1 -n1 -w "$server_node" \
	--output="$LOG_DIR/${SLURM_JOB_ID}_server.log" \
	make run ARGS="$THREADS"
) &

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
		.tools/ghz --insecure \
	  	--proto proto/raptor.proto \
		--call routing.RoutingService/GetRoute \
		-D payload.json \
	  	"$@"\
		"$host:$PORT"
}

#warmup
ghz -c 4 -n 2000 > /dev/null

while (( i <= ${SLURM_CPUS_PER_TASK:-1} * 4 )); do
    list+=("$i")
    i=$((i * 2))
done

for c in "${list[@]}"; do
	conn=$(( c < MAX_CONN ? c : MAX_CONN ))
	
	ghz -c "$c" --connections="$conn" -z 10s -O pretty -o "$LOG_DIR/cpus${SLURM_CPUS_PER_TASK}_threads${THREADS}_concurrency${c}_${SLURM_JOB_ID}.json"
done


echo "Run completed for configuration: $CONFIG_TAG"

kill "$server_pid" 2>/dev/null || true # replace with serverside shutdown later
wait "$server_pid" 2>/dev/null || true
