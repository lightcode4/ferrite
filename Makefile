# Ferrite — developer chores.
#
# Xcode is installed but its licence is not accepted on the build box, so every cargo invocation
# needs the Command Line Tools explicitly; without this, `cc` cannot find an SDK and linking
# fails. Override with `make DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer` on a
# machine whose Xcode is set up.

DEVELOPER_DIR ?= /Library/Developer/CommandLineTools
export DEVELOPER_DIR

CARGO ?= cargo
STRESS ?= 6
SWIFTC ?= xcrun swiftc

.PHONY: all test quick spec bench fmt clippy clean bridge bridge-check

all: spec test

# The full suite. `STRESS=<secs>` shortens F-308's concurrency window.
test:
	FERRITE_STRESS_SECS=$(STRESS) $(CARGO) test

# Same suite minus the long allocation stress test, for the inner loop.
quick:
	FERRITE_STRESS_SECS=$(STRESS) $(CARGO) test --lib --tests -- --skip t_302_alloc_extend_overwrite

# INV-7: every feature has exactly one test, and that test exists.
spec:
	$(CARGO) run -q -p xtask -- spec-lint --strict

# Timing on the create/read/enumerate/unlink paths (includes WAL commits).
bench:
	$(CARGO) run -q --release -p xtask -- bench

fmt:
	$(CARGO) fmt --all

clippy:
	$(CARGO) clippy --all-targets -- -D warnings

# The Swift face of the C ABI (Part 2). Compiles the bridge and runs it against a real image:
# format it with the CLI, then walk write/read/list/paginate/stat/statfs/rename/truncate/remove
# and the error codes through Swift. No mounting, no extension host, no signing.
bridge:
	$(CARGO) build -p ferrite-ffi
	mkdir -p target/bridge
	$(SWIFTC) -O -import-objc-header crates/ferrite-ffi/include/ferrite_ffi.h \
		FerriteFSModule/Bridge/FerriteBridge.swift FerriteFSModule/Bridge/main.swift \
		-L target/debug -lferrite_ffi -o target/bridge/bridge-check

bridge-check: bridge
	rm -rf target/bridge/run && mkdir -p target/bridge/run
	$(CARGO) run -q -p ferrite-cli -- format target/bridge/run/volume.img --size 32MiB --force
	DYLD_LIBRARY_PATH=target/debug target/bridge/bridge-check \
		target/bridge/run/volume.img target/bridge/run/wal

clean:
	$(CARGO) clean
	rm -rf target/bridge
