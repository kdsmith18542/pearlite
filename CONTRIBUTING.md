# Contributing

Contributions are welcome. This project is built around a few core principles:

1. **No Hardware Lock-In:** Consensus-critical compute must remain deterministic and executable on consumer GPUs (NVIDIA RTX, AMD RDNA, Intel Arc) via open standards (`wgpu`/Vulkan) alongside optional vendor backends.
2. **Simplicity & Safety:** Keep the Rust workspace clean, modular, and free of unnecessary FFI complexity.
3. **Verifiable Determinism:** Any new PoUW kernel or optimization must produce bit-exact results matching the CPU reference implementation.

## Development Workflow

1. Fork the repository and create a feature branch (`git checkout -b feat/my-change`).
2. Format code: `cargo fmt --all -- --check`.
3. Lint: `cargo clippy -j 8 --locked --workspace --all-targets -- -D warnings`.
4. Test: `cargo test -j 8 --locked --workspace`.
5. Open a pull request that explains the change and why it improves the protocol.

See [AGENTS.md](AGENTS.md) for the invariants every change must keep, including
bit-exact GPU determinism and Pearlite naming. Report security issues as described
in [SECURITY.md](SECURITY.md), not in a public issue.
