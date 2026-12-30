# Security Policy

Pearlite is pre-launch and has not been audited. Do not use it to hold value.
Its post-quantum signatures use the `ml-dsa` crate, whose maintainers state that
it has not been independently audited either.

## Reporting a vulnerability

Report vulnerabilities privately through GitHub: open the **Security** tab of
this repository and choose **Report a vulnerability**. Do not open a public issue
for a security problem.

Include:

* the affected crate and commit,
* steps to reproduce,
* the impact you expect.

You will get an acknowledgement, and a fix will be coordinated before details are
published.

## Scope

* Consensus rules, fork choice and reorg handling
* UTXO covenants (`JobEscrow`, `JobClaim`, `JobRefund`, `Challenge`, `BlockReward`, `BlockChallenge`)
* Signature handling, canonical encoding and domain separation
* P2P and mempool resource limits
* JSON-RPC access control
* Pool share verification and payout accounting
* GPU kernel determinism
* Wallet key handling
