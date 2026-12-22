# Evidence

Raw output of the checks behind the demo, printed by the scripts in this repository. All of it
was made on 22 December 2026 from commit `ce2f581`, which is also what the demo server ran. The
Zcash suite needed the test file added in `4a4cdcf`, and no other code changed between the two.
Local folder names were shortened to `.`, and nothing else was changed.

| Claim | Raw output | Made by |
| --- | --- | --- |
| Moving 100 coins takes 1,100 signatures in 34 transactions when each coin is signed separately, and 11 signatures in one transaction when they share them | [compare-100-mac.txt](compare-100-mac.txt) | `python3 tests/compare.py 100` |
| Deposits, withdrawals and replacing signers work, and the coins held match the tokens issued after every step | [lifecycle-mac.txt](lifecycle-mac.txt), [lifecycle-server.txt](lifecycle-server.txt) | `python3 tests/lifecycle.py [URL]` |
| Ten signatures are not enough: the withdrawal waits, and the Zcash node refuses a transaction that has only ten | the same two files | the same script |
| Signers refuse a payment that the contract did not approve | the same two files | the same script |
| Twenty visitors can use the demo at once. Right after a restart, starting a bridge took up to 13 minutes, because the signers' keys must be made again | [rehearsal-server-after-restart.txt](rehearsal-server-after-restart.txt) | `python3 tests/rehearse.py URL 20 1` |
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
  live demo, a 4-core server with 8 GB. Counts, sizes and fees do not depend on the machine, but
  times do. All signers share that machine, so the times say little about a real committee.
- Sharing signatures needs NU9, which no public Zcash network has adopted.
- With separate signatures, three coins fit in one transaction, because Zakura does not relay
  transactions over 320,000 bytes.

The measurements behind the Bonsai signature scheme itself are in
[valargroup/sphincs-evidence](https://github.com/valargroup/sphincs-evidence).
