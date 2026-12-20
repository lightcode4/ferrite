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

.PHONY: all test quick spec bench fmt clippy clean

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

clean:
	$(CARGO) clean
