MAKEFILE_DIR :=  $(shell dirname $(realpath $(lastword $(MAKEFILE_LIST))))
#INT_OPTIONS = -D warnings -D clippy::pedantic -A clippy::must_use_candidate -A clippy::used_underscore_binding -A clippy::needless_range_loop //TODO: enable it later
BRIDGE_MANIFEST := $(MAKEFILE_DIR)/contracts/satoshi-bridge/Cargo.toml

RFLAGS="-C link-arg=-s"

# Bridge wasm: panics abort immediately instead of formatting a message, which
# drops std's panic machinery and every panic location from the binary. Needs a
# std rebuilt with that strategy (.cargo/config.toml), so unstable flags are
# enabled on the pinned stable toolchain. require!/env::panic_str/near_expect
# messages are unaffected; Rust's own panics (overflow, indexing) become a bare
# wasm trap.
WASM_ENV = --env 'RUSTFLAGS=-C link-arg=-s -Zunstable-options -Cpanic=immediate-abort' --env RUSTC_BOOTSTRAP=1

FEATURES = bitcoin zcash

# Tests additionally need the Orchard proving circuit for the bundle fixtures.
TEST_FEATURES_bitcoin = bitcoin
TEST_FEATURES_zcash = zcash,test-fixtures

release: $(addprefix build-,$(FEATURES)) release-nbtc

release-nbtc:
	$(call build_release_wasm,nbtc,nbtc)

build-local: $(addprefix build-local-,$(FEATURES)) nbtc mock-chain-signatures mock-btc-light-client mock-dapp mock-refund-rejector

lint: $(addprefix clippy-,$(FEATURES)) $(addprefix fmt-,$(FEATURES))
	@cargo fmt --all
	@cargo clippy -- $(LINT_OPTIONS)

test: build-local $(addprefix test-,$(FEATURES))

$(foreach feature,$(FEATURES), \
	$(eval build-$(feature): ; \
		cargo near build reproducible-wasm --variant "$(feature)" --manifest-path $(BRIDGE_MANIFEST) && \
		mkdir -p res && mv ./target/near/satoshi_bridge/satoshi_bridge.wasm ./res/$(feature)_bridge_release.wasm \
	) \
)

$(foreach feature,$(FEATURES), \
	$(eval build-local-$(feature): ; \
		cargo near build non-reproducible-wasm --no-default-features --features "$(feature)" --manifest-path $(BRIDGE_MANIFEST) --no-abi $(WASM_ENV) && \
		mkdir -p res && mv ./target/near/satoshi_bridge/satoshi_bridge.wasm ./res/$(feature)_bridge.wasm \
	) \
)

$(foreach feature,$(FEATURES), \
	$(eval clippy-$(feature): ; cargo clippy --all-targets --no-default-features --features "$(TEST_FEATURES_$(feature))" --manifest-path $(BRIDGE_MANIFEST) -- $(LINT_OPTIONS)) \
)

$(foreach feature,$(FEATURES), \
	$(eval fmt-$(feature): ; cargo fmt --all --check --manifest-path $(BRIDGE_MANIFEST)) \
)

$(foreach feature,$(FEATURES), \
	$(eval test-$(feature): ; cargo test --no-default-features --features "$(TEST_FEATURES_$(feature))" --manifest-path $(BRIDGE_MANIFEST)) \
)

# Per-feature CI target so the legs run as parallel jobs. nextest packs tests
# across binaries; -j8 is pinned, not core count. 8 measured fastest: 4 and
# 16 are both slower and 24 fails. build-local: test_upgrade needs both.
$(foreach feature,$(FEATURES), \
	$(eval test-ci-$(feature): build-local ; \
		cargo nextest run -j8 --no-fail-fast --no-default-features --features "$(TEST_FEATURES_$(feature))" --manifest-path $(BRIDGE_MANIFEST)) \
)


# Builds the bitcoin and zcash wasm and prints their size. Extra flags go
# through ARGS, e.g. ARGS="--out sizes.tsv" or ARGS="--baseline sizes.tsv";
# see scripts/wasm-size.sh --help.
wasm-size:
	@scripts/wasm-size.sh $(ARGS)

mock-dapp: contracts/mock-dapp
	$(call local_build_wasm,mock-dapp,mock_dapp)

mock-refund-rejector: contracts/mock-refund-rejector
	$(call local_build_wasm,mock-refund-rejector,mock_refund_rejector)

mock-chain-signatures: contracts/mock-chain-signatures
	$(call local_build_wasm,mock-chain-signatures,mock_chain_signatures)

mock-btc-light-client: contracts/mock-btc-light-client
	$(call local_build_wasm,mock-btc-light-client,mock_btc_light_client)

nbtc: contracts/nbtc
	$(call local_build_wasm,nbtc,nbtc)
	
define local_build_wasm
	$(eval PACKAGE_NAME := $(1))
	$(eval WASM_NAME := $(2))

	@mkdir -p res
	@rustup target add wasm32-unknown-unknown
	@cargo near build non-reproducible-wasm --manifest-path ./contracts/${PACKAGE_NAME}/Cargo.toml --locked --no-abi
	@cp target/near/${WASM_NAME}/$(WASM_NAME).wasm ./res/$(WASM_NAME).wasm
endef

define build_release_wasm
	$(eval PACKAGE_NAME := $(1))
	$(eval WASM_NAME := $(2))

	@mkdir -p res
	@rustup target add wasm32-unknown-unknown
	@cargo near build reproducible-wasm --manifest-path ./contracts/${PACKAGE_NAME}/Cargo.toml
	@cp target/near/${WASM_NAME}/$(WASM_NAME).wasm ./res/$(WASM_NAME)_release.wasm
endef

define build_release_zcash_wasm
	@mkdir -p res
	@rustup target add wasm32-unknown-unknown
	@cargo near build reproducible-wasm --manifest-path ./contracts/satoshi-bridge/Cargo.toml --variant zcash
	@cp target/near/satoshi_bridge/satoshi_bridge.wasm ./res/zcash_connector_release.wasm
endef

define local_build_zcash_wasm
    @mkdir -p res
    @rustup target add wasm32-unknown-unknown
    @cargo near build non-reproducible-wasm --manifest-path ./contracts/satoshi-bridge/Cargo.toml --locked --no-abi --no-default-features --features zcash
    @cp target/near/satoshi_bridge/satoshi_bridge.wasm ./res/zcash.wasm
endef
