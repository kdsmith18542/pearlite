# Pearlite Roadmap

Pearlite is pre-launch. The protocol, node, pool, wallets and explorer are
implemented, and a testnet is running.

## Completed

**Protocol**

- [x] Deterministic `INT8 × INT8 → INT32` work with full verification on every node
- [x] Proof-of-work chain weight and bonded block rewards with block challenges
- [x] Paid compute jobs: escrow, claim, refund and challenge
- [x] ML-DSA-44 (FIPS 204) signatures bound to the chain and the spent outputs
- [x] Integer-only emission and difficulty adjustment
- [x] Canonical binary encoding for headers, transactions and signatures

**Mining**

- [x] Cross-vendor `wgpu` backend (Vulkan, Metal, DX12) that runs the whole attempt on the GPU
- [x] Optional CUDA backend
- [x] CPU fallback and bit-exact checks against the CPU reference
- [x] Stratum-PRLT pool with fully verified shares and per-block payouts

**Node and tools**

- [x] Persistent chain storage, fork-point sync and bounded reorgs
- [x] P2P gossip, JSON-RPC and a separate read-only RPC listener
- [x] Challenge watcher and offline chain verification
- [x] Command-line and desktop wallets
- [x] Homepage, block explorer and pool page

## In progress

- [ ] **Starting difficulty** set from launch measurements ([GENESIS.md](GENESIS.md) section 4)
- [ ] **Hardware testing** on AMD, Intel and Apple GPUs ([HARDWARE_COMPATIBILITY.md](HARDWARE_COMPATIBILITY.md))
- [ ] **Desktop wallet** testing by hand against a live node

## Planned

- [ ] **AMD ROCm/HIP backend**, optional, to be built and tested on AMD hardware
- [ ] **Vendor tensor paths**, optional, only if they match the CPU reference bit for bit
- [ ] **More job types**: per-layer scaling and integer activation functions ([INFERENCE_SPEC.md](INFERENCE_SPEC.md))
- [ ] **INT8 useful-work lottery**, so that buyers' work also secures the chain. A prototype exists; activation depends on a security analysis ([FORGE_TICKET.md](FORGE_TICKET.md))

## Launch

The full list of launch steps is in [LAUNCH_CHECKLIST.md](LAUNCH_CHECKLIST.md).

1. **Public testnet** across NVIDIA, AMD, Intel and Apple GPUs
2. **Genesis freeze** with final parameters and launch time
3. **Fair-launch mainnet** with no premine and no investor allocation
