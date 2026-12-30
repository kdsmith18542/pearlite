# Genesis Parameters

These are the values compiled into the current build. They are **candidates and
not frozen**: the mainnet genesis will be fixed before launch. Changing a
consensus value or a genesis block resets the chain.

## 1. Consensus and node limits

| Parameter | Value | Constant |
| :--- | :--- | :--- |
| Minor unit | nacre (1 PRLT = 1,000,000 nacre) | `DECIMALS = 6` |
| Target block time | 60 s | `TARGET_BLOCK_TIME_SECS` |
| Difficulty | LWMA over 60 blocks on the window's average target, 256-bit | `LWMA_WINDOW` |
| Timestamp lower bound | Later than the median of the last 11 blocks, and not older than the parent | `MEDIAN_TIME_PAST_WINDOW` |
| Timestamp upper bound | 120 s ahead of the local clock | `MAX_FUTURE_DRIFT_SECS` |
| Work dimension | 64×64 `INT8 × INT8 → INT32` | `POUW_MATRIX_DIM` |
| Challenge window | 720 blocks (about 12 hours) | `CHALLENGE_WINDOW` |
| Maximum reorg depth | 720 blocks | `MAX_REORG_DEPTH` |
| Maximum block size | 2,000,000 canonical bytes | `MAX_BLOCK_BYTES` |
| Maximum transactions per block | 10,000 | `MAX_TXS_PER_BLOCK` |
| Maximum job transactions per block | 100 | `MAX_JOB_TXS_PER_BLOCK` |
| Maximum job work per block | 8,388,608 MACs | `MAX_JOB_MACS_PER_BLOCK` |
| Maximum job size | Dimension 64, 16 layers | `MAX_JOB_DIM`, `MAX_JOB_LAYERS` |
| Minimum job-challenge bond | 10,000 nacre | `MIN_CHALLENGE_BOND` |
| Job fee burn | 5% | `JOB_FEE_BURN_BPS = 500` |
| Minimum relay fee (node policy) | 1 nacre per byte | `MIN_RELAY_FEE_PER_BYTE` |
| Signatures | ML-DSA-44; Ed25519 is rejected from height 1 | `ED25519_SUNSET_HEIGHT` |
| Hash function | BLAKE3-256 | |

## 2. Emission

| Parameter | Value |
| :--- | :--- |
| Premine and investor allocation | None |
| Starting reward | 347 PRLT per block (`INITIAL_BLOCK_REWARD`) |
| Launch ramp | Linear from zero over 30,000 blocks (`LAUNCH_RAMP_BLOCKS`); the unpaid part is never minted |
| Decay | Integer fixed-point, halving about every 2,000,000 blocks (`HALVING_INTERVAL_BLOCKS`; 1,999,358 after rounding) |
| Tail emission | 10 PRLT per block, permanent (`TAIL_BLOCK_REWARD`) |
| Total from the decay curve | About 1,000,000,000 PRLT |

## 3. Genesis blocks

Each network has its own genesis block at height 0. Its coinbase pays 0 nacre to a
fixed burn address, so the hash does not depend on any node's key.

| Network | Timestamp | Burn address | Genesis hash |
| :--- | :--- | :--- | :--- |
| Mainnet (placeholder) | `1_700_000_000` | `0x00…00` | `fca18cc92a2213a69658ca14c7d8c13a93c8270069d2f65f5fdc61aa1273a29b` |
| Testnet | `1_797_048_385` | `0x7e…7e` | `fe00f66b6fc0cd298869e0d7c0254931e0ec25b19d59bca802808b1122e6d047` |
| Devnet | `1_797_048_445` | `0x7d…7d` | `0811bb1dbde59196e33f5753430865fa1cbd9e6bff2c293a0a4da40a9eed1c8e` |

The mainnet timestamp is a placeholder that will be replaced by the launch time,
so the mainnet hash **will change**. Do not publish it as the mainnet genesis.

## 4. Starting difficulty

The genesis target is currently `0x1fff…ff`, about 8 attempts per block. Difficulty
can rise by only about 2% per block, so a new chain produces several hundred
near-instant blocks before block times reach 60 s.

**Planned change.** A consensus constant, `GENESIS_WORK_PER_BLOCK`, will set the
genesis target to `U256::MAX / GENESIS_WORK_PER_BLOCK` on every network. Its value
will be about half of the expected launch hashrate times 60 s, measured with
`node bench` on the reference GPUs in
[HARDWARE_COMPATIBILITY.md](HARDWARE_COMPATIBILITY.md) shortly before launch.
Testnet will adopt it at its next reset.

A start below the right value costs little; a start above it causes slow blocks.
Simulated for one miner at 331,000 attempts per second (about 20 million attempts
per block), averaged over five runs:

| Start, relative to the right difficulty | Blocks until near 60 s | Time |
| :--- | ---: | ---: |
| 1/2,500,000 (current placeholder) | about 620 | 37 min |
| 1/100 | about 130 | 32 min |
| 1/2 | about 3 | 2 min |
| 1 | about 5 | 6 min |
| 10 | about 10 | 34 min |

The steps to freeze these values are in
[LAUNCH_CHECKLIST.md](LAUNCH_CHECKLIST.md).
