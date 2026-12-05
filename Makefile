# This exists as this is too small a project for using xtasks.

.PHONY: all

all: coverage lint

.PHONY: coverage
coverage:
	cargo llvm-cov -q --all-features --workspace --lcov --output-path lcov.info
	cargo llvm-cov report

.PHONY: lint
lint:
	cargo clippy -q --all-targets -- -D warnings
