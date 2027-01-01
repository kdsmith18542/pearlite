## Summary
Brief description of the changes in this PR.

## Checklist
- [ ] `cargo fmt --all -- --check` passes
- [ ] `cargo clippy -j 8 --locked --workspace --all-targets -- -D warnings` passes
- [ ] `cargo test -j 8 --locked --workspace -- --test-threads=4` passes
- [ ] Preserves cross-vendor GPU determinism (bit-exact match with CPU reference)
- [ ] Security problems were not reported in this pull request (see [SECURITY.md](https://github.com/kdsmith18542/pearlite/blob/main/SECURITY.md))
