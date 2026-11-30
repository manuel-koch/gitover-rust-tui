REPO_ROOT := $(realpath $(dir $(abspath $(firstword $(MAKEFILE_LIST)))))
VERBOSE   := false

ifeq ($(CARGO_TARGET_DIR),)
export CARGO_TARGET_DIR := $(REPO_ROOT)/target
endif

# Minimum line coverage for testable files; enforced by `make test-coverage`
# and `make test-coverage-missing`. `ui.rs` and `main.rs` are excluded because
# they require a live terminal and cannot be unit-tested without a full
# terminal emulator harness.
COVERAGE_THRESHOLD := 80

# Run cargo check/clippy and report all warnings
.PHONY: lint
lint:
	cargo check $(if $(filter true,$(strip $(VERBOSE))),,--quiet)
	cargo clippy $(if $(filter true,$(strip $(VERBOSE))),,--quiet)

# Run cargo fmt to enforce consistent formatting
.PHONY: format
format:
	cargo fmt

# Build debug binary (output: target/debug/gitover)
.PHONY: build-debug
build-debug:
	cargo build
	@echo "Built: $(CARGO_TARGET_DIR)/debug/gitover"

# Build debug binary and launch it
.PHONY: build-debug-and-run
build-debug-and-run:
	cargo run

# Build debug binary and launch it with logging
.PHONY: build-debug-and-run-with-logs
build-debug-and-run-with-logs:
	cargo run -- --debug-log gitover_$(shell date +%s).log

.PHONY: build-debug-and-run-with-sandbox-repos
build-debug-and-run-with-sandbox-repos: build-debug
	mkdir -p ~/tmp/gitover-sandbox
	./create-sandbox-repos.sh ~/tmp/gitover-sandbox
	cd ~/tmp/gitover-sandbox && $(CARGO_TARGET_DIR)/debug/gitover --state gitover.state.yaml

# Build optimized release binary (output: ${CARGO_TARGET_DIR}/release/gitover)
.PHONY: build-release
build-release:
	cargo build --release
	@echo "Built: $(CARGO_TARGET_DIR)/release/gitover"

# Build optimized release binary
.PHONY: build-release-and-run
build-release-and-run: build-release
	$(CARGO_TARGET_DIR)/release/gitover

# Build optimized release binary and install it `~/.cargo/bin`
.PHONY: install
install:
	cargo install --path .

# Run all unit and integration tests
.PHONY: test
test:
	cargo test $(if $(filter true,$(strip $(VERBOSE))),,--quiet)

# Run all tests and print a per-file coverage summary.
# Fails if total line coverage of testable files drops below $(COVERAGE_THRESHOLD).
# ui.rs and main.rs are excluded: they require a live terminal (ratatui/crossterm)
# and cannot be unit-tested without a full terminal emulator harness.
# Requires: cargo install cargo-llvm-cov
#           rustup component add llvm-tools-preview
.PHONY: test-coverage
test-coverage:
	cargo llvm-cov \
		--ignore-filename-regex "(ui|main)\.rs" \
		$(if $(filter true,$(strip $(VERBOSE))),,--quiet) \
		--fail-under-lines $(COVERAGE_THRESHOLD)

# Same as test-coverage but also prints uncovered line numbers per file.
# Useful for finding exactly which lines to target with new tests.
# Still enforces the coverage threshold — use this variant when you want the
# line-level hint and the build to fail below $(COVERAGE_THRESHOLD)%.
.PHONY: test-coverage-missing
test-coverage-missing:
	cargo llvm-cov \
		--ignore-filename-regex "(ui|main)\.rs" \
		$(if $(filter true,$(strip $(VERBOSE))),,--quiet) \
		--fail-under-lines $(COVERAGE_THRESHOLD) \
		--show-missing-lines

# Show available dependency upgrades (within semver bounds)
.PHONY: outdated-dependencies
outdated-dependencies:
	cargo update --dry-run

# Apply dependency upgrades to Cargo.lock (within semver bounds)
.PHONY: upgrade-dependencies
upgrade-dependencies:
	cargo update

.PHONY: audit
audit:
	cargo audit --quiet

.PHONY: graphify-update
graphify-update:
	graphify update .
	graphify export html
	graphify export callflow-html

.PHONY: graphify-watch
graphify-watch:
	graphify watch

# Tag HEAD with the version from Cargo.toml (e.g. v0.2.0)
.PHONY: tag-version
tag-version:
	$(eval VERSION := $(shell grep -m1 '^version' Cargo.toml | sed 's/.*"\(.*\)".*/\1/'))
	git tag v$(VERSION) HEAD
	@echo "Tagged HEAD as v$(VERSION)"
