# Ferrite — developer chores.
#
# Xcode is installed but its licence is not accepted on the build box, so every cargo invocation
# needs the Command Line Tools explicitly; without this, `cc` cannot find an SDK and linking
# fails. Override with `make DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer` on a
# machine whose Xcode is set up.

DEVELOPER_DIR ?= /Library/Developer/CommandLineTools
export DEVELOPER_DIR

# The Rust half must promise the same macOS as the Swift half, or the static library is compiled for
# the SDK's own version (27.0 here) and the linker has to warn that it is older than we claim.
# `t_602` checks the plists against MACOS_MIN; this makes the objects agree with both.
MACOS_MIN ?= 15.4
export MACOSX_DEPLOYMENT_TARGET = $(MACOS_MIN)

CARGO ?= cargo
STRESS ?= 6
SWIFTC ?= xcrun swiftc

.PHONY: all test quick check spec bench fmt clippy clean bridge bridge-check appex app appcheck helpercheck licensecheck updatecheck dist distcheck devicecheck

all: spec test

# The full suite. `STRESS=<secs>` shortens F-308's concurrency window.
test:
	FERRITE_STRESS_SECS=$(STRESS) $(CARGO) test

# Same suite minus the long allocation stress test, for the inner loop.
quick:
	FERRITE_STRESS_SECS=$(STRESS) $(CARGO) test --lib --tests -- --skip t_302_alloc_extend_overwrite

# The same gates CI runs on a push (.github/workflows/ci.yml), for when the answer is wanted now.
check:
	$(CARGO) fmt --all --check
	$(CARGO) clippy --all-targets -- -D warnings
	$(CARGO) test --workspace
	$(CARGO) run -q -p xtask -- spec-lint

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

# The FSKit extension bundle (Part 2). Built by hand rather than by an Xcode project: the sources
# are four Swift files, the ABI is a header and a static library, and the bundle layout is three
# directories. The rule proves four things: it links (against FSKit and the Rust engine), both
# plists are valid, the signature verifies, and the binary is a bundle that carries the extension
# class. One thing it cannot prove with an ad-hoc identity is the restricted entitlement, so it says
# so instead of pretending: an MH_BUNDLE signed with `-` silently loses its entitlements, which is
# why loading a module needs a paid team's provisioning profile (see PROGRESS.md).
SDK ?= $(shell xcrun --sdk macosx --show-sdk-path)
APPEX := target/appex/Ferrite.appex
APPEX_BIN := $(APPEX)/Contents/MacOS/FerriteFSModule

# Both slices here too (F-626 for the archive, F-627 for this bundle): the archive claims to be
# universal, and a link step that silently follows the host produced an arm64 bundle that an Intel
# runner could not even link, let alone ship. The static library has to be built per triple as well,
# because `libferrite_ffi.a` is one architecture per `cargo build`.
APPEX_TRIPLES := aarch64-apple-darwin x86_64-apple-darwin

appex:
	for triple in $(APPEX_TRIPLES); do $(CARGO) build -p ferrite-ffi --target $$triple; done
	rm -rf $(APPEX) target/appex/slices
	mkdir -p $(APPEX)/Contents/MacOS target/appex/slices
	$(SWIFTC) -target arm64-apple-macos$(MACOS_MIN) -sdk "$(SDK)" -swift-version 5 \
		-module-name FerriteFSModule -parse-as-library -emit-library -Xlinker -bundle \
		-import-objc-header crates/ferrite-ffi/include/ferrite_ffi.h \
		FerriteFSModule/Bridge/FerriteBridge.swift FerriteFSModule/Sources/*.swift \
		target/aarch64-apple-darwin/debug/libferrite_ffi.a -o target/appex/slices/FerriteFSModule-arm64
	$(SWIFTC) -target x86_64-apple-macos$(MACOS_MIN) -sdk "$(SDK)" -swift-version 5 \
		-module-name FerriteFSModule -parse-as-library -emit-library -Xlinker -bundle \
		-import-objc-header crates/ferrite-ffi/include/ferrite_ffi.h \
		FerriteFSModule/Bridge/FerriteBridge.swift FerriteFSModule/Sources/*.swift \
		target/x86_64-apple-darwin/debug/libferrite_ffi.a -o target/appex/slices/FerriteFSModule-x86_64
	lipo -create target/appex/slices/FerriteFSModule-arm64 \
		target/appex/slices/FerriteFSModule-x86_64 -output $(APPEX_BIN)
	cp FerriteFSModule/Resources/Info.plist $(APPEX)/Contents/Info.plist
	plutil -lint $(APPEX)/Contents/Info.plist FerriteFSModule/FerriteFSModule.entitlements
	codesign --force --sign - --entitlements "$(PWD)/FerriteFSModule/FerriteFSModule.entitlements" \
		--timestamp=none $(APPEX)
	codesign --verify --strict $(APPEX)
	lipo -info $(APPEX_BIN) | grep -q "x86_64 arm64"
	otool -L $(APPEX_BIN) | grep -q FSKit.framework
	nm $(APPEX_BIN) | grep -q "_TtC15FerriteFSModule16FerriteExtension"
	codesign -d --entitlements :- $(APPEX) 2>&1 | sed '/^warning:/d' > target/appex/signature.txt
	@if grep -q com.apple.developer.fskit.fsmodule target/appex/signature.txt; then \
		echo "appex: $(APPEX) built; the signature carries the FSKit entitlement"; \
	else \
		echo "appex: $(APPEX) built and signature verified; an ad-hoc identity cannot carry"; \
		echo "       com.apple.developer.fskit.fsmodule, so this build will not load - sign with"; \
		echo "       an Apple Development identity for team <paid team> to mount it"; \
	fi

# The device path (F-636): build a volume, attach it so the kernel has a /dev node, rebuild the
# journal macOS writes over on the way in, mount read-write, write through the mount point, verify
# deep, read back, detach. One command, because by hand it is six whose failures are silent.
devicecheck:
	scripts/device-roundtrip.sh

# The menu-bar app (Part 3). A SwiftUI shell over `apps/Ferrite/Sources/VolumeModel.swift`, built
# as a real bundle: no Xcode project, three files, an Info.plist with LSUIElement (no Dock icon).
# `make appcheck` runs the model headlessly — no window server, no mount, no signed module — because
# that is the part of the app that can be wrong about the machine.
APP := target/app/Ferrite.app

appcheck:
	mkdir -p target/appcheck
	$(SWIFTC) -target arm64-apple-macos$(MACOS_MIN) -sdk "$(SDK)" -swift-version 5 \
		apps/Ferrite/Sources/VolumeModel.swift apps/Ferrite/Sources/DiskCatalog.swift \
		apps/Ferrite/Tests/main.swift \
		-o target/appcheck/appcheck
	target/appcheck/appcheck

# Universal on purpose (F-626): the Intel Macs are the ones with the most NTFS drives plugged in,
# and an arm64-only download simply does not start there. Both slices are built here and joined with
# `lipo`, because `swiftc` emits one architecture per invocation.
app:
	rm -rf $(APP)
	mkdir -p $(APP)/Contents/MacOS target/app-slices
	$(SWIFTC) -target arm64-apple-macos$(MACOS_MIN) -sdk "$(SDK)" -swift-version 5 \
		-module-name Ferrite -parse-as-library -emit-executable \
		apps/Ferrite/Sources/*.swift -o target/app-slices/Ferrite-arm64
	$(SWIFTC) -target x86_64-apple-macos$(MACOS_MIN) -sdk "$(SDK)" -swift-version 5 \
		-module-name Ferrite -parse-as-library -emit-executable \
		apps/Ferrite/Sources/*.swift -o target/app-slices/Ferrite-x86_64
	lipo -create target/app-slices/Ferrite-arm64 target/app-slices/Ferrite-x86_64 \
		-output $(APP)/Contents/MacOS/Ferrite
	cp apps/Ferrite/Resources/Info.plist $(APP)/Contents/Info.plist
	plutil -lint $(APP)/Contents/Info.plist
	codesign --force --sign - --timestamp=none $(APP)
	codesign --verify --strict $(APP)
	lipo -info $(APP)/Contents/MacOS/Ferrite | grep -q "x86_64 arm64"
	@echo "app: $(APP) built and signed (ad-hoc, universal; notarisation needs a Developer ID, F-602)"

# The privileged helper's policy (F-111): pure functions, so the whole least-privilege argument is
# checkable without root, XPC or a signature. Installing the daemon itself is F-604.
helpercheck:
	mkdir -p target/helpercheck
	$(SWIFTC) -target arm64-apple-macos$(MACOS_MIN) -sdk "$(SDK)" -swift-version 5 \
		apps/FerriteHelper/Sources/HelperPolicy.swift apps/FerriteHelper/Tests/main.swift \
		-o target/helpercheck/helpercheck
	target/helpercheck/helpercheck

# The licence policy (F-112): a trial clock, an offline Ed25519 licence, and the rule that neither
# may ever block a read, an in-flight write or an unmount. Pure functions, so it runs headlessly.
licensecheck:
	mkdir -p target/licensecheck
	$(SWIFTC) -target arm64-apple-macos$(MACOS_MIN) -sdk "$(SDK)" -swift-version 5 \
		apps/Ferrite/Sources/LicensePolicy.swift apps/Ferrite/Tests/License/main.swift \
		-o target/licensecheck/licensecheck
	target/licensecheck/licensecheck

# The update policy (F-113): a signed package, a veto while anything is mounted, and a journal that
# resumes correctly after being killed at any step. Pure decisions, so it runs headlessly.
updatecheck:
	mkdir -p target/updatecheck
	$(SWIFTC) -target arm64-apple-macos$(MACOS_MIN) -sdk "$(SDK)" -swift-version 5 \
		apps/Ferrite/Sources/UpdatePolicy.swift apps/Ferrite/Tests/Update/main.swift \
		-o target/updatecheck/updatecheck
	target/updatecheck/updatecheck

# The distributable (F-116): release CLI + app + dormant extension, checksummed, zipped with `ditto`
# so the signatures survive. No notarization, no answer to be had from Apple — see RELEASE.md.
dist:
	./scripts/dist.sh $(if $(OUT),--out $(OUT),)

# Proves the archive above is what it says: contents, checksums, ad-hoc signatures, a dry-run
# installer that writes nothing, and a binary that runs outside the build tree.
# The same build as a disk image: drag-and-drop, still ad-hoc signed, still not notarized (F-614).
dmg:
	./scripts/dmg.sh $(if $(OUT),--out $(OUT),)

distcheck:
	$(CARGO) test -p ferrite-cli --test dist -- --ignored --test-threads=1

# Everything that mounts a real volume through the kernel client: the NFS end-to-end suite and the
# CLI tests that drive a mount (automount, the app's state). They are `#[ignore]` so `make check`
# stays hermetic, and they are the only proof of the product's actual loop, so they have a target
# rather than a line in a document.
gate-e2e:
	$(CARGO) test -p ferrite-nfs --test e2e_mount -- --ignored --test-threads=1
	$(CARGO) test -p ferrite-cli --test cli -- --ignored --test-threads=1

clean:
	$(CARGO) clean
	rm -rf target/bridge
