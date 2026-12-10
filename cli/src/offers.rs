use crate::cli::Cli;
use clap::{Args, Subcommand};
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_servers::desktop_profile::AppPaths;
use dg_xch_wallet::accounts::{Account, WalletSession};
use dg_xch_wallet::assets::parse_asset_hash;
use dg_xch_wallet::offers::{OfferAmount, OfferAsset};
use std::{
    io::{Error, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, Args)]
pub struct OfferArgs {
    /// ID of an encrypted account in this profile (not required for review).
    #[arg(long)]
    pub account: Option<String>,
    #[arg(long, default_value_t = 0)]
    pub fee: u64,
    #[command(subcommand)]
    pub action: OfferCommand,
}

#[derive(Debug, Subcommand)]
pub enum OfferCommand {
    List,
    Review {
        file: PathBuf,
    },
    Create {
        /// xch, a CAT2 asset ID, or nft:LAUNCHER_ID.
        #[arg(long)]
        give: String,
        #[arg(long)]
        give_amount: u64,
        #[arg(long)]
        receive: String,
        #[arg(long)]
        receive_amount: u64,
        #[arg(long)]
        output: PathBuf,
    },
    Take {
        file: PathBuf,
    },
    Cancel {
        #[arg(value_parser = parse_asset_hash)]
        id: Bytes32,
    },
}

fn read_offer(path: &Path) -> Result<String, Error> {
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(1024 * 1024 + 1)
        .read_to_string(&mut text)?;
    if text.len() > 1024 * 1024 {
        return Err(Error::other("offer exceeds size limit"));
    }
    Ok(text)
}

fn amount(asset: &str, amount: u64) -> Result<OfferAmount, Error> {
    let asset = if asset.eq_ignore_ascii_case("xch") {
        OfferAsset::Xch
    } else if let Some(id) = asset.strip_prefix("nft:") {
        OfferAsset::Nft1(parse_asset_hash(id)?)
    } else {
        OfferAsset::Cat2(parse_asset_hash(asset)?)
    };
    Ok(OfferAmount { asset, amount })
}

pub async fn run(args: &OfferArgs, root: &Path, cli: &Cli) -> Result<(), Error> {
    if let OfferCommand::Review { file } = &args.action {
        println!(
            "{}",
            serde_json::to_string_pretty(&dg_xch_wallet::offers::review(&read_offer(file)?)?)?
        );
        return Ok(());
    }
    let paths = AppPaths::from_config(root)?;
    let _wallet_lock = paths.lock()?;
    let mut settings = paths.load()?;
    if cli
        .network
        .as_ref()
        .is_some_and(|name| name != &settings.network)
    {
        return Err(Error::other(
            "--network differs from the wallet profile network",
        ));
    }
    if let Some(host) = cli
        .fullnode_host
        .clone()
        .or_else(|| std::env::var("FULLNODE_HOST").ok())
    {
        settings.node_host = host;
    }
    if let Some(port) = cli.fullnode_port {
        settings.node_port = port;
    } else if let Ok(port) = std::env::var("FULLNODE_PORT") {
        settings.node_port = port.parse().map_err(Error::other)?;
    }
    if let Some(ssl) = &cli.ssl_path {
        settings.certificate = format!("{ssl}/full_node/private_full_node.crt");
        settings.private_key = format!("{ssl}/full_node/private_full_node.key");
        settings.certificate_authority = format!("{ssl}/ca/private_ca.crt");
    }
    let client = settings.client_with_timeout(cli.timeout.unwrap_or(60))?;
    let id = args
        .account
        .as_deref()
        .ok_or_else(|| Error::other("--account is required"))?;
    let account = Account::load(&paths.accounts(), id)?;
    if account.network != settings.network {
        return Err(Error::other("account belongs to another network"));
    }
    let constants = settings.constants()?;
    let genesis = settings.trusted_genesis()?;
    let password = zeroize::Zeroizing::new(
        dialoguer::Password::new()
            .with_prompt("Account password")
            .interact()
            .map_err(Error::other)?,
    );
    let secret = account.unlock_for_profile(&password, constants.signature_profile)?;
    drop(password);
    let mut session = WalletSession::new_with_secret_and_mode(
        secret,
        client,
        Arc::new(constants),
        genesis,
        paths.database(id, genesis),
        settings.wallet_sync_mode,
    )
    .await?;
    match &args.action {
        OfferCommand::List => {
            for transaction in session
                .transactions()
                .iter()
                .filter(|transaction| transaction.offer.is_some())
            {
                let mut item = serde_json::to_value(transaction)?;
                item["id"] = serde_json::to_value(transaction.bundle.name()?)?;
                println!("{item}");
            }
        }
        OfferCommand::Create {
            give,
            give_amount,
            receive,
            receive_amount,
            output,
        } => {
            // Check output destination before reserving coins; never overwrite an existing offer.
            let parent = output
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            if output.exists() {
                return Err(Error::other("output file already exists"));
            }
            let mut file = tempfile::NamedTempFile::new_in(parent)?;
            let (id, offer) = session
                .create_offer_with_id(
                    amount(give, *give_amount)?,
                    amount(receive, *receive_amount)?,
                    args.fee,
                )
                .await?;
            use std::io::Write;
            file.write_all(offer.as_bytes())?;
            file.as_file().sync_all()?;
            file.persist_noclobber(output).map_err(Error::other)?;
            println!(
                "Offer {id} saved to {} and retained in the wallet journal",
                output.display()
            );
        }
        OfferCommand::Take { file } => {
            let text = read_offer(file)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&dg_xch_wallet::offers::review(&text)?)?
            );
            if !dialoguer::Confirm::new()
                .with_prompt("Accept this offer and broadcast the transaction?")
                .default(false)
                .interact()
                .map_err(Error::other)?
            {
                return Ok(());
            }
            println!("{}", session.take_offer(&text, args.fee).await?);
        }
        OfferCommand::Cancel { id } => {
            println!("{}", session.cancel_offer(*id, args.fee).await?);
        }
        OfferCommand::Review { .. } => unreachable!(),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[tokio::test]
    async fn account_commands_pin_the_profile_network_and_review_is_offline() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let data = root.join("data");
        dg_xch_servers::app_config::AppConfig {
            version: 1,
            data_dir: data,
            plot_directories: vec![root.join("plots")],
        }
        .save_new(root)
        .unwrap();
        std::fs::write(root.join("desktop.json"),
            r#"{"network":"testnet11","wallet_sync_mode":"Untrusted","certificate":"missing.crt","private_key":"missing.key","certificate_authority":"missing-ca.crt"}"#).unwrap();
        let cli = Cli::try_parse_from([
            "dgx",
            "--config-dir",
            root.to_str().unwrap(),
            "--network",
            "mainnet",
            "offers",
            "list",
        ])
        .unwrap();
        let error = crate::run_cli_with(cli).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("differs from the wallet profile")
        );
        let offer = root.join("sale.offer");
        let invalid = "invalid offer";
        std::fs::write(&offer, invalid).unwrap();
        let cli = Cli::try_parse_from([
            "dgx",
            "--config-dir",
            root.to_str().unwrap(),
            "offers",
            "review",
            offer.to_str().unwrap(),
        ])
        .unwrap();
        let error = crate::run_cli_with(cli).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            dg_xch_wallet::offers::review(invalid)
                .unwrap_err()
                .to_string()
        );
    }

    #[test]
    fn cat_nft_and_cancellation_ids_require_all_32_bytes() {
        let id = "ab".repeat(32);
        let bytes = Bytes32::from([0xab; 32]);
        assert_eq!(
            amount(&format!("0x{id}"), 7).unwrap().asset,
            OfferAsset::Cat2(bytes)
        );
        assert_eq!(
            amount(&format!("nft:{id}"), 1).unwrap().asset,
            OfferAsset::Nft1(bytes)
        );
        assert!(amount("ab", 1).is_err());
        assert!(amount("nft:ab", 1).is_err());
        assert!(Cli::try_parse_from(["dgx", "offers", "cancel", &id]).is_ok());
        assert!(Cli::try_parse_from(["dgx", "offers", "cancel", "ab"]).is_err());
    }
}
