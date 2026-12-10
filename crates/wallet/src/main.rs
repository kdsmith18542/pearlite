use anyhow::Result;
use clap::{Parser, Subcommand};
use ed25519_dalek::SigningKey;
use rand::rngs::OsRng;
use utxo::pubkey_hash;

#[derive(Parser)]
#[command(name = "wallet", about = "PoUW L1 CLI Wallet")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Generate a new Ed25519 keypair and address.
    Keygen,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Keygen => {
            let key = SigningKey::generate(&mut OsRng);
            let pk = key.verifying_key().to_bytes();
            let addr = pubkey_hash(&pk);
            println!("Secret Key: {}", hex::encode(key.to_bytes()));
            println!("Public Key: {}", hex::encode(pk));
            println!("Address:    {}", hex::encode(addr));
        }
    }
    Ok(())
}
