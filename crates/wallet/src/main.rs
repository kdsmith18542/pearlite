use anyhow::{ensure, Result};
use clap::{Parser, Subcommand};
use consensus::generate_matrices;
use pouw_miner::ComputeJobPayload;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use utxo::{
    OutPoint, OutputLock, SigType, SigningKey, Transaction, TxInput, TxKind, TxOutput,
    DEFAULT_MIN_VRAM_MB,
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
        #[arg(long)]
        key: String,
        #[arg(long)]
        txid: String,
        #[arg(long, default_value_t = 0)]
        vout: u32,
        #[arg(long)]
        amount: u64,
        #[arg(long, default_value_t = 10_000)]
        fee: u64,
    },
}

#[derive(Deserialize)]
struct UtxoEntry {
    outpoint: OutPoint,
    output: TxOutput,
}

fn rpc_call(addr: &str, method: &str, params: Value) -> Result<Value> {
    let body = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    }))?;
    let req = format!(
        "POST / HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(addr)?;
    stream.write_all(req.as_bytes())?;
    let mut resp_str = String::new();
    stream.read_to_string(&mut resp_str)?;
    let resp_body = resp_str
        .split("\r\n\r\n")
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("malformed HTTP response"))?;
    let v: Value = serde_json::from_str(resp_body)?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        anyhow::bail!("RPC error: {err}");
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

fn load_key(key_or_path: &str) -> Result<SigningKey> {
    let hex_str = if std::path::Path::new(key_or_path).exists() {
        std::fs::read_to_string(key_or_path)?.trim().to_string()
    } else {
        key_or_path.trim().to_string()
    };
    let bytes: [u8; 32] = hex::decode(hex_str)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("secret key must be a 32-byte ML-DSA seed"))?;
    Ok(SigningKey::from_seed(&bytes))
}

fn select_utxos(
    rpc: &str,
    addr_hex: &str,
    needed: u64,
    current_height: u64,
) -> Result<(Vec<TxInput>, u64)> {
    let raw = rpc_call(rpc, "getutxos", json!([addr_hex]))?;
    let entries: Vec<UtxoEntry> = serde_json::from_value(raw)?;
    let mut inputs = Vec::new();
    let mut total = 0u64;

    for e in entries {
        let spendable = match e.output.lock {
            OutputLock::PqcHash(_) | OutputLock::PubKeyHash(_) => true,
            OutputLock::ChallengeLocked { unlock_height, .. } => current_height >= unlock_height,
            OutputLock::BlockReward { unlock_height, .. } => current_height >= unlock_height,
            _ => false,
        };
        if !spendable {
            continue;
        }
        inputs.push(TxInput {
            prev_out: e.outpoint,
            sig_type: SigType::MlDsa44,
            pubkey: Vec::new(),
            signature: vec![],
        });
        total += e.output.amount;
        if total >= needed {
            break;
        }
    }
    ensure!(
        total >= needed,
        "insufficient spendable balance: have {total}, need {needed}"
    );
    Ok((inputs, total))
}

/// Write a secret key file readable only by its owner (0600 on Unix).
/// `create_new` refuses to overwrite an existing key.
fn write_secret_file(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)?.write_all(contents.as_bytes())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Keygen { out } => {
            let key = SigningKey::generate();
            let pk = key.public_key();
            let addr = key.address();
            let sk_hex = hex::encode(key.to_seed());
            if let Some(path) = out {
                write_secret_file(&path, &sk_hex)?;
                println!("Saved secret key to {}", path.display());
            } else {
                println!("Secret Key: {sk_hex}");
            }
            println!("Public Key: {}", hex::encode(pk));
            println!("Address:    {}", hex::encode(addr));
        }
        Commands::Balance { rpc, address } => {
            let res = rpc_call(&rpc, "getbalance", json!([address]))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        Commands::Send {
            rpc,
            key,
            to,
            amount,
            fee,
        } => {
            let sk = load_key(&key)?;
            let my_addr = sk.address();
            let my_hex = hex::encode(my_addr);
            let to_bytes: [u8; 32] = hex::decode(to)?
                .try_into()
                .map_err(|_| anyhow::anyhow!("recipient address must be 32 bytes hex"))?;
            let info = rpc_call(&rpc, "getinfo", json!([]))?;
            let height = info["height"].as_u64().unwrap_or(0) + 1;

            let needed = amount + fee;
            let (inputs, total_in) = select_utxos(&rpc, &my_hex, needed, height)?;
            let mut outputs = vec![TxOutput {
                amount,
                lock: OutputLock::PqcHash(to_bytes),
            }];
            if total_in > needed {
                outputs.push(TxOutput {
                    amount: total_in - needed,
                    lock: OutputLock::PqcHash(my_addr),
                });
            }

            let mut tx = Transaction {
                kind: TxKind::Transfer,
                inputs,
                outputs,
            };
            tx.sign_all(&sk);
            let res = rpc_call(&rpc, "sendrawtx", json!([tx]))?;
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
            let sk = load_key(&key)?;
            let my_addr = sk.address();
            let my_hex = hex::encode(my_addr);
            let info = rpc_call(&rpc, "getinfo", json!([]))?;
            let height = info["height"].as_u64().unwrap_or(0) + 1;

            let seed: [u8; 32] = rand::random();
            let (a, b) = generate_matrices(&seed, dim);
            let payload = ComputeJobPayload {
                dim,
                layers,
                weights_a: a,
                input_b: b,
            };
            let model_hash = payload.model_hash();
            let input_hash = payload.input_hash();

            let needed = amount + fee;
            let (inputs, total_in) = select_utxos(&rpc, &my_hex, needed, height)?;
            let mut outputs = vec![TxOutput {
                amount,
                lock: OutputLock::JobEscrow {
                    model_hash,
                    input_hash,
                    work_units: 2 * (dim as u64).pow(3) * (layers as u64),
                    expiry_height: height + 100,
                    buyer_pubkey_hash: my_addr,
                    min_vram_mb,
                },
            }];
            if total_in > needed {
                outputs.push(TxOutput {
                    amount: total_in - needed,
                    lock: OutputLock::PqcHash(my_addr),
                });
            }

            let mut tx = Transaction {
                kind: TxKind::JobEscrow,
                inputs,
                outputs,
            };
            tx.sign_all(&sk);
            // Escrow first: nodes only relay a payload once an escrow pays for it.
            let res = rpc_call(&rpc, "sendrawtx", json!([tx]))?;
            let _ = rpc_call(&rpc, "submitjobpayload", json!([payload]))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        Commands::Jobs { rpc } => {
            let res = rpc_call(&rpc, "getjobs", json!([]))?;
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
            let sk = load_key(&key)?;
            let my_addr = sk.address();
            let txid_bytes: [u8; 32] = hex::decode(txid)?
                .try_into()
                .map_err(|_| anyhow::anyhow!("txid must be 32 bytes hex"))?;
            ensure!(amount > fee, "amount must exceed fee");
            let mut tx = Transaction {
                kind: TxKind::JobRefund,
                inputs: vec![TxInput {
                    prev_out: OutPoint {
                        txid: txid_bytes,
                        vout,
                    },
                    sig_type: SigType::MlDsa44,
                    pubkey: Vec::new(),
                    signature: vec![],
                }],
                outputs: vec![TxOutput {
                    amount: amount - fee,
                    lock: OutputLock::PqcHash(my_addr),
                }],
            };
            tx.sign_all(&sk);
            let res = rpc_call(&rpc, "sendrawtx", json!([tx]))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
    }
    Ok(())
}
