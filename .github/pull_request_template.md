## Summary
Brief description of the changes in this PR.

## Checklist
- [ ] `cargo fmt --all -- --check` passes
- [ ] `cargo clippy -j 8 --locked --workspace --all-targets -- -D warnings` passes
- [ ] `cargo test -j 8 --locked --workspace` passes
- [ ] Preserves cross-vendor GPU determinism (bit-exact match with CPU reference)
