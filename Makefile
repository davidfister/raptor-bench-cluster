.PHONY: tools logs build-rust bench-rust bench-java responses-java responses-rust compare-responses bench-all

tools: tools/ghz tools/grpcurl

tools/ghz:
	mkdir -p .tools
	GOBIN="$(CURDIR)/.tools" go install github.com/bojand/ghz/cmd/ghz@latest

tools/grpcurl:
	mkdir -p .tools
	GOBIN="$(CURDIR)/.tools" go install github.com/fullstorydev/grpcurl/cmd/grpcurl@latest

logs:
	mkdir -p logs

prepare-java-once:
	$(MAKE) -C external/parallel-qsim-berlin -f ../Makefile prepare
	
build-java:
	$(MAKE) -C external/parallel-qsim-berlin -f ../Makefile rebuild-jar

build-rust:
	$(MAKE) -C vulture-matsim build

CPUS ?= 1
PARTITION ?= cpu-genoa

bench-rust: tools/ghz logs
	sbatch --partition=$(PARTITION) scripts/bench-rust.sh $(CPUS) $(TAG)

bench-java: tools/ghz logs
	sbatch --partition=$(PARTITION) scripts/bench-java.sh $(CPUS) $(TAG)

#make bench-all PARTITION=cpu-genoa CPUS=192,128,64 TAG=tag
bench-all: tools/ghz logs build-rust
	bash scripts/dispatch.sh $(PARTITION) $(CPUS) $(TAG) $(TAG)

N ?= 500

responses-java: tools/grpcurl logs
	sbatch --partition=$(PARTITION) scripts/run-requests.sh java $(N)

responses-rust: tools/grpcurl logs
	sbatch --partition=$(PARTITION) scripts/run-requests.sh rust $(N)

compare-responses:
	scripts/compare-responses.sh
