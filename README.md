# NEAR bridge held by a Bonsai multisig

A demo of NEAR's Zcash bridge whose coins are held by an 11-of-16 multisig of Bonsai keys, with
no ECC key. It runs NEAR's own contracts on a private NEAR chain and an unmodified Zakura node on
a private Zcash chain.

- **Try it:** [bonsai.zakura.com/mpc-multi-sig](https://bonsai.zakura.com/mpc-multi-sig)
- **Results:** [evidence/](evidence/) has the raw output of every check, and what each one shows.
- **Our change to NEAR's contract:** [committee.rs](contracts/contracts/satoshi-bridge/src/zcash_utils/committee.rs)
  has most of it.

This is a proof of concept. The coins are worthless, one machine runs every signer, blocks are
mined without proof of work, and nothing here is audited.

## How it works

- **Vault.** All 16 public keys are in the bridge contract. The vault's address is a plain
  11-of-16 script over them.
- **Deposits.** Each account gets its own address: the vault script behind a 32-byte tag. The
  contract computes it from public data, so no key derivation is needed. Moving deposits into the
  vault costs 11 signatures each.
- **Withdrawals.** The user gives tokens to the contract, and the contract records one exact
  Zcash transaction. Each signer reads that record from NEAR itself, rebuilds the transaction and
  signs only if they match. The coordinator joins 11 signatures and sends it. It cannot make the
  signers sign anything else.
- **Confirmation.** A Zcash transaction ID does not depend on signatures, so NEAR never stores
  them. The contract closes a withdrawal when NEAR's light client confirms that ID was mined.
- **Replacing signers.** The contract keeps numbered committees. New deposits and change go to
  the newest vault, the old committee moves the old coins, and late deposits to an old address
  still count.
- **Shared signatures.** NU9 would let coins at one address share one set of signatures. The
  private chain runs NU9. No public network has adopted it.

## Layout

| Folder | What it holds |
| --- | --- |
| `contracts/` | NEAR's [btc-bridge](https://github.com/Near-One/btc-bridge/tree/de9e030b) at `de9e030b` with our change (MIT, see `contracts/LICENSE`). The change is behind the `demo-chain` feature; most of it is in `zcash_utils/committee.rs`. |
| `stack/` | The signer, and the coordinator that serves the page, relays headers and mines blocks |
| `deploy/` | Runs the demo here or on [the server](deploy/README.md) |
| `scripts/` | Gets the nodes into `bin/` and builds the contracts into `res/` |
| `tests/` | End-to-end tests against a running demo |
| `evidence/` | Raw output of the tests and measurements |

NEAR's [light client](https://github.com/Near-One/btc-light-client-contract/tree/ac30f6a) has no
licence, so its source is fetched at a pinned commit and must not be added to this repository.

## Run it

It needs Rust, `cargo-near`, `jq` and an LLVM that can target wasm32.

```bash
scripts/nodes.sh && scripts/contracts.sh
make demo
```

Then, in another terminal:

```bash
python3 tests/lifecycle.py        # every operation, checking the books after each one
python3 tests/compare.py 100      # 100 coins, signed separately and together
```

`tests/rehearse.py` plays many visitors at once. `tests/page.mjs` does the same in real browser
windows on the web page. `tests/limits.py` says how to start a demo for it.
