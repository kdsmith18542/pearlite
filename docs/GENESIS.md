# Genesis Parameters (candidate)

Status: **candidate, not frozen**. These are the values compiled into the
current build. The public testnet and mainnet will get a fresh genesis after the
audit; changing any value below is a chain reset.

## 1. Network

| Parameter | Value | Source |
| :--- | :--- | :--- |
| Name / ticker | Pearlite / `PRLT` | README, ARCHITECTURE |
| Minor unit | `nacre` (1 PRLT = 1,000,000 nacre) | `consensus::DECIMALS = 6` |
| Target block time | 60 s | `TARGET_BLOCK_TIME_SECS` |
| Difficulty | LWMA 60 on the window's average target, full 256-bit targets | `LWMA_WINDOW`, `retarget_difficulty_target` |
| Timestamp rules | 11-header MTP lower bound, never older than the parent, +120 s future drift | `MEDIAN_TIME_PAST_WINDOW`, `MAX_FUTURE_DRIFT_SECS` |
| Work dimension | 64×64 `INT8 × INT8 → INT32` | `POUW_MATRIX_DIM` |
| Challenge window | 720 blocks (12 h) | `utxo::CHALLENGE_WINDOW` |
| Max block size | 2,000,000 canonical bytes | `MAX_BLOCK_BYTES` |
| Max job txs/block | 100 | `MAX_JOB_TXS_PER_BLOCK` |
| Max txs/block | 10,000 | `MAX_TXS_PER_BLOCK` |
| Min relay fee | 1 nacre/byte (node policy) | `MIN_RELAY_FEE_PER_BYTE` |
| Job fee burn | 5% | `utxo::JOB_FEE_BURN_BPS = 500` |
| Signatures | ML-DSA-44; Ed25519 sunset at height 1 | `ED25519_SUNSET_HEIGHT` |
| Hashing | BLAKE3-256 | canonical encodings |
| Premine / VC | 0% / 0% | ARCHITECTURE section 5 |

## 2. Emission

| Parameter | Value |
| :--- | :--- |
| Initial reward after ramp | 347 PRLT/block (`INITIAL_BLOCK_REWARD`) |
| Launch ramp | 0 → full over 30,000 blocks (`LAUNCH_RAMP_BLOCKS`); unpaid not minted |
| Decay | fixed-point half-life of about 2,000,000 blocks (`HALVING_INTERVAL_BLOCKS`; the 32-bit decay factor realizes 1,999,358, pinned by a consensus test) |
| Tail | 10 PRLT/block permanent (`TAIL_BLOCK_REWARD`), intentionally uncapped |
| Decay-curve total | pinned to the 1B band by `test_emission_schedule_is_integer_and_hits_1b` |

## 3. Candidate genesis

Second reset (2026-12-11): future-drift bound cut to two block times, solve-time clamp cut to 2x the target, timestamps must not go backwards, and the coinbase bond rule is no longer waivable on a live chain.

Reset `a14a1e9` + hardening (2026-12-10, solo testing): `PRLT-WORK-SEED-V2`,
`PRLT-HEADER-V2`, bincode chain store, distinct testnet/devnet genesis.
Old DBs are refused (genesis mismatch + bincode decode).

Reset 2026-12-11: the LWMA retarget applies its ratio to the window's average
target instead of the last block's target, which had compounded corrections
and swung difficulty about 140-fold on a single miner. New testnet and devnet
genesis timestamps; the mainnet candidate is unchanged.

| Item | Value |
| :--- | :--- |
| Height | 0 |
| Timestamp | `1_700_000_000` (placeholder; set to launch time for the real genesis) |
| Genesis coinbase | 0 nacre to the fixed burn address `[0u8; 32]` (no premine, node-key independent) |
| Genesis hash | `fca18cc92a2213a69658ca14c7d8c13a93c8270069d2f65f5fdc61aa1273a29b` |
| Testnet genesis (reset 2026-12-11, second reset) | timestamp `1_797_048_385`, lock `0x7e…7e`, hash `fe00f66b6fc0cd298869e0d7c0254931e0ec25b19d59bca802808b1122e6d047` |
| Devnet genesis (reset 2026-12-11, second reset) | timestamp `1_797_048_445`, lock `0x7d…7d` (distinct from testnet) |

The genesis hash **will change** when the placeholder timestamp is replaced. Do
not publish this hash as the mainnet genesis.

## 4. Starting difficulty (planned, not yet applied)

The genesis target is currently the easy placeholder `0x1f ff…ff` (about 8
attempts per block). Block 1 inherits it, and the LWMA can raise difficulty by
at most about 2% per block once it is far off, so a chain started this way
mines several hundred near-instant blocks before block times reach 60 s. The
2026-12-11 testnet reset produced about 550 such blocks with one GPU, minting
their rewards almost at once.

Plan:

1. Add a consensus constant `GENESIS_WORK_PER_BLOCK` (attempts per block) and
   derive the genesis target as `U256::MAX / GENESIS_WORK_PER_BLOCK`. The
   genesis block uses it on every network, so testnet stays identical to
   mainnet.
2. Set it to about half the expected launch hashrate times 60 s. Starting low
   costs only a few fast blocks; starting high costs slow blocks at launch.
   Simulated with one GPU-class miner (about 331k attempts/s, 20M per block),
   averaged over five runs:

   | Start, relative to the right difficulty | Blocks until near 60 s | Time |
   | :--- | ---: | ---: |
   | today's placeholder (about 1/2,500,000) | about 620 | 37 min |
   | 1/100 | about 130 | 32 min |
   | 1/2 | about 3 | 2 min |
   | 1 | about 5 | 6 min |
   | 10 | about 10 | 34 min |

   The value is measured, not guessed: run `node bench` on the reference
   consumer GPUs in HARDWARE_COMPATIBILITY.md shortly before launch and use
   half the expected number of launch miners' combined rate.
3. Tests: block 1 inherits the genesis target; the genesis hash changes with
   the constant; a simulated launch at the chosen value reaches 60 s blocks
   within 20 blocks.
4. Testnet adopts it at its next reset, after the reward maturity and first
   payout checks around block 721 on the current chain. Like any genesis
   change, it is a reset (TESTNET.md section 2).

## 5. Freeze checklist

- [ ] Set the genesis timestamp to the announced launch time.
- [ ] Set `GENESIS_WORK_PER_BLOCK` from launch measurements (section 4).
- [ ] Confirm the genesis pays no `PubKeyHash` output: after the Ed25519 sunset
      such an output can never be spent, and block admission rejects any coinbase
      that mints one.
- [ ] Publish release binaries + SHA-256 checksums.
- [ ] Run `node verify` on a fresh chain built from the frozen genesis.
- [ ] Record the genesis hash in the README and the release notes.
- [ ] Repeat the drills in [DRILLS.md](DRILLS.md).
