# Evidence

Raw output of the checks behind the demo, printed by the scripts in this repository. All of it
was made on 22 December 2026. The three `contract-` files come from commit `ce2f581`, plus the test
file added in `4a4cdcf` for the Zcash suite. The contracts have not changed since. The `server`
files come from commit `6477a48`, and the `mac` files and the unit tests from `da2bfde`. Only
settings in `deploy/` changed between those two. Local folder names were shortened to `.`, and
nothing else was changed. `page-server.txt` joins the output of three runs, with a line above each.

| Claim | Raw output | Made by |
| --- | --- | --- |
| Moving 100 coins takes 1,100 signatures in 34 transactions when each coin is signed separately, and 11 signatures in one transaction when they share them | [compare-100-mac.txt](compare-100-mac.txt) | `python3 tests/compare.py 100` |
| Deposits, withdrawals and replacing signers work, and the coins held match the tokens issued after every step | [lifecycle-mac.txt](lifecycle-mac.txt), [lifecycle-server.txt](lifecycle-server.txt) | `python3 tests/lifecycle.py [URL]` |
| Ten signatures are not enough: the withdrawal waits, and the Zcash node refuses a transaction that has only ten | the same two files | the same script |
| Signers refuse a payment that the contract did not approve | the same two files | the same script |
| Twenty people can go through the whole page at the same time. In three runs of twenty browser windows, no wait was longer than 13 seconds | [page-server.txt](page-server.txt) | `node tests/page.mjs PAGE_URL 20 1 OUT_DIR`, three times |
| Twenty visitors can follow each other without a pause. Fewer bridges are then ready, so starting one took up to 17 seconds, after up to 29 seconds for a place that a closed page still held | [rehearsal-server.txt](rehearsal-server.txt) | `python3 tests/rehearse.py URL 20 3` |
| After a restart, the first bridge is ready in about half a minute, and twenty are ready in about 7 minutes. Until then, a crowd has to wait longer | [restart-server.txt](restart-server.txt) | reading `prepared` from `/api/status` after the server was switched on |
| The demo keeps to its limits, and closed pages make room for new visitors | [limits-mac.txt](limits-mac.txt) | `python3 tests/limits.py URL` |
| The contract accepts only what the committee may do | [contract-committee-tests.txt](contract-committee-tests.txt) | the `committee` tests in `contracts/` with the `demo-chain` feature |
| NEAR's own tests still pass with our change in place | [contract-zcash-suite.txt](contract-zcash-suite.txt), [contract-bitcoin-suite.txt](contract-bitcoin-suite.txt) | `cargo nextest run` in `contracts/`, once per chain |
| The signers and the coordinator read and rebuild transactions correctly | [stack-unit-tests.txt](stack-unit-tests.txt) | `cargo test --release` in `stack/` |

The ID and public details of a mined transaction that spends 100 coins with 11 shared signatures,
from an earlier run, are in
[nu9_shared_vault_spend.json](../contracts/contracts/satoshi-bridge/tests/data/nu9_shared_vault_spend.json).
The contract's tests rebuild that transaction and check that NEAR computes the same ID as Zakura.

## Reading the numbers

- Fees are in zatoshi: 100,000,000 make one ZEC. `confirmation_gas` is what NEAR charged to
  confirm the transactions through its light client.
- `mac` files come from an Apple M4 Max with 16 cores and 128 GB. `server` files come from the
  live demo, an 8-core server with 32 GB. Counts, sizes and fees do not depend on the machine, but
  times do. All signers share that machine, so the times say little about a real committee.
- Sharing signatures needs NU9, which no public Zcash network has adopted.
- With separate signatures, three coins fit in one transaction, because Zakura does not relay
  transactions over 320,000 bytes.

The measurements behind the Bonsai signature scheme itself are in
[valargroup/sphincs-evidence](https://github.com/valargroup/sphincs-evidence).
