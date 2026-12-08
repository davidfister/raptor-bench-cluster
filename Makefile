.PHONY: tools logs build-rust bench-rust bench-java

tools: tools/ghz

tools/ghz:
	mkdir -p .tools
	GOBIN="$(CURDIR)/.tools" go install github.com/bojand/ghz/cmd/ghz@latest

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
	sbatch --partition=$(PARTITION) scripts/bench-rust.sh $(CPUS)

bench-java: tools/ghz logs
	sbatch --partition=$(PARTITION) scripts/bench-java.sh $(CPUS)
