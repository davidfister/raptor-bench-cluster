JAR := parallel-qsim-berlin-*.jar
BV := v6.4

RUST_BASE_LIBS := ../matsim-rust
RUST_BASE := ./src/main/rust
RUST_BIN := berlin

MEMORY ?= 20G
PCT := 1

MODE ?= cargo

HORIZON := 600

JVM_ARGS_EXTRA :=

java_prepare := java -Xmx$(MEMORY) -XX:+UseG1GC -cp $(JAR) org.matsim.prepare.RunParallelQSimBerlinPreparation
# prefer local DTDs to avoid network access (i.e. on hpc clusters)
java_router := java -Xmx$(MEMORY) -XX:+UseG1GC $(JVM_ARGS_EXTRA) -Dmatsim.preferLocalDtds=true -cp $(JAR) org.matsim.routing.ph.RoutingServerPH

SHARED_SVN_BASE:=~/shared-svn
SHARED_SVN_FOLDER:=/projects/rust-qsim

#p := ./input/$(BV)
p := $(SHARED_SVN_BASE)$(SHARED_SVN_FOLDER)
op := ./output/$(BV)/$(PCT)pct

.PHONY: prepare download-qsim-rust download-submodule

# ===== JAVA =====
$(JAR):
	./mvnw clean package -DskipTests -Dmaven.test.skip=true

rebuild-jar:
	find . -name $(JAR) -type f -delete
	./mvnw clean package -DskipTests -Dmaven.test.skip=true

# ===== MISC =====
download-qsim-rust:
	git clone https://github.com/matsim-vsp/matsim-rust.git ../matsim-rust

download-submodule:
	git submodule deinit -f --all
	git submodule update --init --recursive

mk-output-folders:
	mkdir -p $(op)/binpb

clean:
	rm -rf $(op)

# ===== ORIGINAL INPUT_FILES =====

$(op)/berlin-$(BV)-$(PCT)pct.plans-filtered.xml.gz: $(op)/berlin-$(BV)-$(PCT)pct.plans.xml.gz $(JAR)
	$(java_prepare) prepare prepare-population\
		--input $<\
		--modes car,walk,ride,bike,freight,truck,pt

$(op)/berlin-$(BV)-$(PCT)pct.plans.xml.gz:
	curl https://svn.vsp.tu-berlin.de/repos/public-svn/matsim/scenarios/countries/de/berlin/berlin-$(BV)/input/$(notdir $@) -o $@

$(op)/berlin-$(BV)-transitSchedule.xml.gz:
	curl https://svn.vsp.tu-berlin.de/repos/public-svn/matsim/scenarios/countries/de/berlin/berlin-$(BV)/input/$(notdir $@) -o $@

$(op)/berlin-$(BV)-transitVehicles.xml.gz:
	curl https://svn.vsp.tu-berlin.de/repos/public-svn/matsim/scenarios/countries/de/berlin/berlin-$(BV)/input/$(notdir $@) -o $@

$(op)/berlin-$(BV)-vehicleTypes.xml:
	curl https://raw.githubusercontent.com/matsim-scenarios/matsim-berlin/refs/heads/main/input/$(BV)/$(notdir $@) -o $@

$(op)/berlin-$(BV)-network-with-pt.xml.gz:
	curl https://svn.vsp.tu-berlin.de/repos/public-svn/matsim/scenarios/countries/de/berlin/berlin-$(BV)/input/berlin-$(BV)-network-with-pt.xml.gz -o $@

$(op)/berlin-$(BV)-$(PCT)pct.config.xml:
	curl https://raw.githubusercontent.com/matsim-scenarios/matsim-berlin/refs/heads/main/input/$(BV)/berlin-$(BV)-$(PCT)pct.config.xml -o $@

$(op)/berlin-$(BV)-facilities.xml.gz:
	curl https://svn.vsp.tu-berlin.de/repos/public-svn/matsim/scenarios/countries/de/berlin/berlin-$(BV)/input/berlin-$(BV)-facilities.xml.gz -o $@

$(op)/berlin-$(BV).counts-vmz.xml.gz:
	curl https://svn.vsp.tu-berlin.de/repos/public-svn/matsim/scenarios/countries/de/berlin/berlin-$(BV)/input/berlin-$(BV).counts-vmz.xml.gz -o $@

# ===== CONVERT TO BINARY PROTOBUF =====

$(op)/binpb/berlin-$(BV)-$(PCT)pct.ids.binpb: $(op)/berlin-$(BV)-transitVehicles.xml.gz $(op)/berlin-$(BV)-facilities.xml.gz $(op)/berlin-$(BV)-$(PCT)pct.config.xml $(op)/berlin-$(BV)-$(PCT)pct.plans-filtered.xml.gz $(op)/berlin-$(BV)-vehicleTypes.xml $(op)/berlin-$(BV)-network-with-pt.xml.gz $(op)/berlin-$(BV)-transitSchedule.xml.gz
	RUNNER="cargo run --release --bin convert_to_binary --manifest-path $(RUST_BASE_LIBS)/Cargo.toml --"; \
	eval "$$RUNNER \
		--network $(op)/berlin-$(BV)-network-with-pt.xml.gz\
		--population $(op)/berlin-$(BV)-$(PCT)pct.plans-filtered.xml.gz\
		--vehicles $(op)/berlin-$(BV)-vehicleTypes.xml\
		--transit-schedule $(op)/berlin-$(BV)-transitSchedule.xml.gz\
		--output-dir $(op)\
		--run-id binpb/berlin-$(BV)-$(PCT)pct"

prepare: download-qsim-rust download-submodule mk-output-folders $(op)/binpb/berlin-$(BV)-$(PCT)pct.ids.binpb

# ===== RUN SIMULATION =====
# Used variables:
#   N         Number of partitions
#   MODE      "bin" to use compiled binary, "cargo" to use cargo run
#   RUST_BIN  Name of the rust binary to run (default: local_qsim)
#   ARGS      Additional arguments to pass to the simulation

run: # prepare
	@if [ -n "$(N)" ]; then \
		EXTRA="--set partitioning.num_parts=$(N)"; \
	else \
		EXTRA=""; \
	fi; \
	if [ "$(MODE)" = "bin" ]; then \
		RUNNER="$(RUST_BASE)/target/release/$(RUST_BIN)"; \
	else \
		RUNNER="cargo run --release --bin $(RUST_BIN) --manifest-path $(RUST_BASE)/Cargo.toml --"; \
	fi; \
	CMD="$$RUNNER --config $p/berlin-v6.4.$(PCT)pct.config.yml $$EXTRA $(ARGS) --set output.output_dir=$(op)/$(RUN_ID)"; \
	echo "$$CMD"; \
	eval "$$CMD"

run-routing: #prepare
	@if [ -n "$(URL)" ]; then \
		ROUTER_URL="$(URL)"; \
	else \
		ROUTER_URL="http://localhost:50051"; \
	fi; \
	$(MAKE) run \
		ARGS="$(ARGS) \
		--set routing.mode=ad-hoc \
		--horizon $(HORIZON) \
		--router-ip $$ROUTER_URL"

# ===== POST_PROCESSING =====

convert-events:
	if [ "$(MODE)" = "bin" ]; then \
  	    RUNNER="$(RUST_BASE)/target/release/proto2xml"; \
  	else \
  		RUNNER="cargo run --release --bin proto2xml --manifest-path $(RUST_BASE)/Cargo.toml --"; \
  	fi; \
	eval "$$RUNNER \
		--path $(op)/ \
		--id-store $(op)/binpb/berlin-$(BV)-$(PCT)pct.ids.binpb \
		--num-parts $(N)"

#convert-network:
#	if [ "$(MODE)" = "bin" ]; then \
#		RUNNER="$(RUST_BASE)/target/release/convert_to_xml"; \
#	else \
#		RUNNER="cargo run --release --bin convert_to_xml --manifest-path $(RUST_BASE)/Cargo.toml --"; \
#	fi; \
#	eval "$$RUNNER \
#		--ids $(op)/binpb/berlin-$(BV)-$(PCT)pct.ids.binpb\
#		--network $(op)/berlin-$(BV)-$(PCT)pct.network.$(N).binpb\
#		--vehicles $(op)/binpb/berlin-$(BV)-$(PCT)pct.vehicles.binpb"

# ===== ROUTER =====

router:
	@if [ -n "$(THREADS)" ]; then \
		EXTRA="--threads $(THREADS)"; \
	else \
		EXTRA=""; \
	fi; \
	CMD="$(java_router) --config $(p)/$(PCT)pct/berlin-$(BV)-$(PCT)pct.config.xml --output $(op)/$(RUN_ID)/routing $$EXTRA --localFiles"; \
	echo "$$CMD"; \
	eval "$$CMD"
