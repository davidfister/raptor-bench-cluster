.PHONY: build test benchmark install-ghz run clear-logs

build:
	cargo build --release --locked

test:
	cargo test --locked

benchmark:
	./scripts/benchmark.sh

install-ghz:
	mkdir -p .tools
	GOBIN="$(CURDIR)/.tools" go install github.com/bojand/ghz/cmd/ghz@latest
run:
	cargo run --release -- $(ARGS)
clear-logs:
	rm -rf logs/*
