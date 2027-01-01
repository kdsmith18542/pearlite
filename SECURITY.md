# Security policy

## Supported versions

Pearlite is pre-launch and has not been audited. There is no mainnet and no
published release yet. Security fixes go into the `main` branch and the current
testnet deployment. Older commits and testnets don't get separate fixes. Once a
release is published, fixes will go into the newest release.

## Reporting a vulnerability

Please don't report a vulnerability in a public issue, pull request or
discussion. [Report it privately on GitHub](https://github.com/kdsmith18542/pearlite/security/advisories/new)
instead. You need a GitHub account, and only you and the maintainer can see the
report.

Please include:

- the commit, the operating system, and the Rust or GPU driver version you used
- the commands, transactions or code that show the problem, and any files they need
- what an attacker could do with it

Don't send a real wallet key, pool key or seed phrase. Make a new key with
`wallet keygen --out test.key` for the example.

The maintainer will answer in the report, and you can work on the fix together
there. Please keep the problem private until a fix is out. The published advisory
can credit you if you like.

## What counts as a vulnerability

For example:

- a block, transaction, challenge or reorg that passes validation when it
  shouldn't, or a valid one that fails
- a consensus split between nodes or GPU backends on the same inputs
- a coin that can be created, spent, locked or refunded outside the consensus rules
- a signature, key or canonical encoding check that accepts a forged value
- a remote peer, RPC request, pool share or job payload that crashes the node,
  uses unbounded memory or writes outside its data directory
- a pool payout that credits the wrong worker or pays a share twice
- a signing key that leaks into output, logs or error messages
- a malformed file that runs code, writes outside the chosen output path or uses
  up memory

A run or benchmark that gives different results on two machines is normally a
bug, so open a [public issue](https://github.com/kdsmith18542/pearlite/issues)
for it. Report it privately if it could make a false block, proof or payout pass.

These limits are known and documented, so they aren't vulnerabilities by
themselves:

- Pearlite is pre-launch, testnet-only and unaudited. Don't use it to hold value.
- Mining is synthetic matrix work, not buyer work; see
  [README.md](README.md#features) and [docs/FORGE_TICKET.md](docs/FORGE_TICKET.md).
- The chain is public, so transactions reveal their inputs, outputs and payloads.
- Keys are plain files read by path, never command-line values. Protecting the
  files is up to the operator.
- Block rewards and job claims are locked for 720 blocks and can be challenged
  during that window. A lost key cannot be recovered.
