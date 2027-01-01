# Contributing

Contributions are welcome.

## Principles

1. **No hardware lock-in.** Consensus-critical compute must run on consumer GPUs
   from any vendor through open standards (`wgpu`). Vendor backends are optional.
2. **Bit-exact results.** Every kernel must produce the same output as the CPU
   reference implementation.
3. **Simplicity.** Keep the Rust workspace clean and modular, and avoid
   unnecessary FFI.

## Workflow

1. Fork the repository and create a branch: `git checkout -b feat/my-change`.
2. Make your change and add tests for it.
3. Run the checks:

   ```bash
   cargo fmt --all -- --check
   cargo clippy -j 8 --locked --workspace --all-targets -- -D warnings
   cargo test -j 8 --locked --workspace -- --test-threads=4
   ```

4. Open a pull request that describes the change and why it is needed.

[AGENTS.md](AGENTS.md) lists the invariants that every change must keep, and
[ARCHITECTURE.md](ARCHITECTURE.md) section 2.5 lists the project's naming.

Use [GitHub Discussions](https://github.com/kdsmith18542/pearlite/discussions)
for questions and ideas, and issues for confirmed bugs or scoped proposals.

Report security issues as described in [SECURITY.md](SECURITY.md), not in a
public issue or discussion.
