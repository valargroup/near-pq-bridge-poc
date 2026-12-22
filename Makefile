# Runs the demo on this machine. See README.md for what `bin` and `res` need.
.PHONY: demo stack test

demo: stack
	deploy/demo.sh $(CURDIR)/work/run 18800

stack:
	cd stack && cargo build --release --bins
	mkdir -p bin
	cp stack/target/release/signer stack/target/release/coordinator bin/

test:
	cd stack && cargo test
	cd contracts && cargo test --manifest-path contracts/satoshi-bridge/Cargo.toml \
	  --no-default-features --features demo-chain,test-fixtures --lib committee
