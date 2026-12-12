//! `wallet`: the Pearlite (`PRLT`) command-line wallet.
//!
//! This binary is a thin clap front end; all signing, coin selection and fee
//! logic lives in the `wallet` library so the native desktop wallet uses the
//! same code paths.

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use serde_json::json;
use std::path::PathBuf;
use utxo::{OutputLock, SigningKey, TxKind, TxOutput, DEFAULT_MIN_VRAM_MB};
use wallet::{
    build_funded_tx, build_job_escrow_tx, build_refund_tx, job_payload, load_key, next_height,
    secret_hex, write_secret_file, NodeRpc, TcpNodeRpc,
};

#[derive(Parser)]
#[command(name = "wallet", about = "Pearlite (PRLT) CLI Wallet")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Generate a new ML-DSA-44 keypair and address.
    Keygen {
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Query balance for a 32-byte hex address via JSON-RPC.
    Balance {
        #[arg(long, default_value = "127.0.0.1:9332")]
        rpc: String,
        #[arg(long)]
        address: String,
    },
    /// Send PRLT to a recipient address.
    Send {
        #[arg(long, default_value = "127.0.0.1:9332")]
        rpc: String,
        /// Path to the secret key file (from `keygen`).
        #[arg(long)]
        key: String,
        #[arg(long)]
        to: String,
        #[arg(long)]
        amount: u64,
        #[arg(long, default_value_t = 10_000)]
        fee: u64,
    },
    /// Submit a deterministic INT8 AI compute job + JobEscrow transaction.
    SubmitJob {
        #[arg(long, default_value = "127.0.0.1:9332")]
        rpc: String,
        /// Path to the secret key file (from `keygen`).
        #[arg(long)]
        key: String,
        #[arg(long)]
        amount: u64,
        #[arg(long, default_value_t = 32)]
        dim: u32,
        #[arg(long, default_value_t = 2)]
        layers: u32,
        #[arg(long, default_value_t = 10_000)]
        fee: u64,
        /// Minimum worker VRAM the job requires (MB).
        #[arg(long, default_value_t = DEFAULT_MIN_VRAM_MB)]
        min_vram_mb: u64,
    },
    /// List open JobEscrow tasks on the node.
    Jobs {
        #[arg(long, default_value = "127.0.0.1:9332")]
        rpc: String,
    },
    /// Reclaim an expired JobEscrow UTXO.
    RefundJob {
        #[arg(long, default_value = "127.0.0.1:9332")]
        rpc: String,
        /// Path to the secret key file (from `keygen`).
        #[arg(long)]
        key: String,
        #[arg(long)]
        txid: String,
        #[arg(long, default_value_t = 0)]
        vout: u32,
        /// Optional check: the escrow amount you expect to refund.
        #[arg(long)]
        amount: Option<u64>,
        #[arg(long, default_value_t = 10_000)]
        fee: u64,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Keygen { out } => {
            let key = SigningKey::generate();
            let pk = key.public_key();
            let addr = key.address();
            let sk_hex = secret_hex(&key);
            if let Some(path) = out {
                write_secret_file(&path, &sk_hex)?;
                println!("Saved secret key to {}", path.display());
            } else {
                eprintln!("WARNING: printing secret key to stdout; prefer `--out <file>` (0600) to avoid shell history exposure");
                println!("Secret Key: {}", sk_hex.as_str());
            }
            println!("Public Key: {}", hex::encode(pk));
            println!("Address:    {}", hex::encode(addr));
        }
        Commands::Balance { rpc, address } => {
            let rpc = TcpNodeRpc::new(rpc);
            let res = rpc.call("getbalance", json!([address]))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        Commands::Send {
            rpc,
            key,
            to,
            amount,
            fee,
        } => {
            let rpc = TcpNodeRpc::new(rpc);
            let sk = load_key(&key)?;
            let to_bytes: [u8; 32] = hex::decode(to)?
                .try_into()
                .map_err(|_| anyhow!("recipient address must be 32 bytes hex"))?;
            let height = next_height(&rpc)?;
            let outputs = vec![TxOutput {
                amount,
                lock: OutputLock::PqcHash(to_bytes),
            }];
            let tx = build_funded_tx(&rpc, &sk, TxKind::Transfer, outputs, fee, height)?;
            let res = rpc.call("sendrawtx", json!([tx]))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        Commands::SubmitJob {
            rpc,
            key,
            amount,
            dim,
            layers,
            fee,
            min_vram_mb,
        } => {
            let rpc = TcpNodeRpc::new(rpc);
            let sk = load_key(&key)?;
            let height = next_height(&rpc)?;
            // Validates `dim`/`layers` against the consensus bounds first, so a
            // huge --dim is an error rather than a multi-gigabyte allocation.
            let payload = job_payload(dim, layers)?;
            let tx = build_job_escrow_tx(&rpc, &sk, &payload, amount, min_vram_mb, fee, height)?;
            // Escrow first: nodes only relay a payload once an escrow pays for it.
            let res = rpc.call("sendrawtx", json!([tx]))?;
            let _ = rpc.call("submitjobpayload", json!([payload]))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        Commands::Jobs { rpc } => {
            let rpc = TcpNodeRpc::new(rpc);
            let res = rpc.call("getjobs", json!([]))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        Commands::RefundJob {
            rpc,
            key,
            txid,
            vout,
            amount,
            fee,
        } => {
            let rpc = TcpNodeRpc::new(rpc);
            let sk = load_key(&key)?;
            let tx = build_refund_tx(&rpc, &sk, &txid, vout, amount, fee)?;
            let res = rpc.call("sendrawtx", json!([tx]))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
    }
    Ok(())
}
