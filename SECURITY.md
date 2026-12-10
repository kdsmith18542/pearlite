# Security Policy

Pearlite is pre-launch and has not been audited. Do not use it to hold value.

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub's private vulnerability
reporting (the **Security** tab of this repository, then **Report a
vulnerability**). Do not open a public issue for a security problem.

Include the affected crate, the commit, steps to reproduce, and the impact you
expect. You will get an acknowledgement, and a fix will be coordinated before
details are published.

## Scope

In scope: consensus rules, UTXO covenants, signature handling, P2P and mempool
resource limits, JSON-RPC access control, pool share and payout accounting, and
GPU kernel determinism. The planned audit scope is in
[docs/AUDIT_SCOPE.md](docs/AUDIT_SCOPE.md).
