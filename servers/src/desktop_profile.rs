use dg_xch_clients::ClientSSLConfig;
use dg_xch_clients::rpc::full_node::FullnodeClient;
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::consensus::chain_definition::ChainSelection;
use dg_xch_core::consensus::constants::{ChiaNetwork, ConsensusConstants};
use serde::{Deserialize, Serialize};
use std::io::{Error, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Theme {
    Midnight,
    #[default]
    Daylight,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpuBackend {
    #[default]
    Auto,
    Cuda,
    Vulkan,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub version: u32,
    pub theme: Theme,
    pub node_host: String,
    pub wallet_sync_mode: dg_xch_core::blockchain::wallet_sync::SyncMode,
    pub node_port: u16,
    pub network: String,
    pub genesis_header_hash: String,
    pub chain_definition_path: String,
    pub custom_chain: bool,
    pub certificate: String,
    pub private_key: String,
    pub certificate_authority: String,
    pub farmer_config: String,
    pub farmer_ws_host: String,
    pub farmer_ws_port: u16,
    pub farmer_ssl_root: String,
    pub farmer_payout_address: String,
    pub cuda_executable: String,
    pub cuda_device: usize,
    pub gpu_backend: GpuBackend,
    pub vulkan_device: usize,
    pub plot_directories: Vec<PathBuf>,
    pub poll_seconds: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: 1,
            theme: Theme::Daylight,
            node_host: "localhost".into(),
            wallet_sync_mode: dg_xch_core::blockchain::wallet_sync::SyncMode::Trusted,
            node_port: 8555,
            network: "mainnet".into(),
            genesis_header_hash: ChiaNetwork::Mainnet
                .genesis_header_hash()
                .map(hex::encode)
                .unwrap_or_default(),
            chain_definition_path: String::new(),
            custom_chain: false,
            certificate: String::new(),
            private_key: String::new(),
            certificate_authority: String::new(),
            farmer_config: String::new(),
            cuda_executable: String::new(),
            cuda_device: 0,
            gpu_backend: GpuBackend::Auto,
            vulkan_device: 0,
            plot_directories: Vec::new(),
            poll_seconds: 15,
            farmer_ws_host: "localhost".into(),
            farmer_ws_port: 8444,
            farmer_ssl_root: String::new(),
            farmer_payout_address: String::new(),
        }
    }
}

#[derive(Clone)]
pub struct AppPaths {
    pub config: PathBuf,
    pub data: PathBuf,
}

impl AppPaths {
    pub fn discover() -> Result<Self, Error> {
        let config = crate::app_config::config_dir(None)?;
        Self::from_config(&config)
    }

    pub fn from_config(config: &Path) -> Result<Self, Error> {
        let profile = crate::app_config::AppConfig::load(config)?;
        Ok(Self {
            config: config.to_owned(),
            data: profile.data_dir,
        })
    }

    pub fn lock(&self) -> Result<std::fs::File, Error> {
        std::fs::create_dir_all(&self.data)?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options.open(self.data.join("desktop.lock"))?;
        lock.try_lock().map_err(|error| {
            Error::other(format!(
                "another desktop or offer command is using this wallet profile: {error}"
            ))
        })?;
        Ok(lock)
    }

    pub fn database(&self, account_id: &str, genesis: Bytes32) -> PathBuf {
        self.data
            .join("wallets")
            .join(account_id)
            .join(format!("{}.sqlite", hex::encode(genesis)))
    }

    pub fn accounts(&self) -> PathBuf {
        self.data.join("accounts")
    }

    pub fn load(&self) -> Result<Settings, Error> {
        let file = match std::fs::File::open(self.config.join("desktop.json")) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Settings::default()),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(1_048_577).read_to_end(&mut bytes)?;
        if bytes.len() > 1_048_576 {
            return Err(Error::other("settings file is too large"));
        }
        let mut settings: Settings = serde_json::from_slice(&bytes).map_err(Error::other)?;
        settings.normalize_network()?;
        settings.validate()?;
        Ok(settings)
    }

    pub fn save(&self, settings: &Settings) -> Result<(), Error> {
        let mut normalized = settings.clone();
        normalized.normalize_network()?;
        let settings = &normalized;
        settings.validate()?;
        std::fs::create_dir_all(&self.config)?;
        let mut output = tempfile::NamedTempFile::new_in(&self.config)?;
        output.write_all(&serde_json::to_vec_pretty(settings).map_err(Error::other)?)?;
        output.as_file().sync_all()?;
        output
            .persist(self.config.join("desktop.json"))
            .map_err(|error| error.error)?;
        Ok(())
    }
}

impl Settings {
    pub fn is_custom_chain(&self) -> bool {
        self.custom_chain || !self.chain_definition_path.is_empty()
    }

    pub fn trusted_genesis(&self) -> Result<Bytes32, Error> {
        if self.is_custom_chain() {
            let hash = self.genesis_header_hash.trim();
            let hash = hash.strip_prefix("0x").unwrap_or(hash);
            if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(Error::other(
                    "enter the custom chain's 64-digit genesis block header hash",
                ));
            }
            Bytes32::from_str(hash).map_err(|_| {
                Error::other("enter the custom chain's trusted genesis block header hash")
            })
        } else {
            ChiaNetwork::from_str(&self.network).map_err(Error::other)?
                .genesis_header_hash().ok_or_else(|| Error::other("no bundled genesis header hash for this retired network; use a custom chain definition"))
        }
    }

    pub fn normalize_network(&mut self) -> Result<(), Error> {
        if self.is_custom_chain() {
            if self.chain_definition_path.trim().is_empty() {
                return Err(Error::other("select a custom chain definition JSON file"));
            }
            let chain =
                crate::chain_config::read_selection(Path::new(&self.chain_definition_path))?
                    .resolve()
                    .map_err(Error::other)?;
            self.network = chain.network_id;
            self.custom_chain = true;
        } else {
            self.genesis_header_hash = hex::encode(self.trusted_genesis()?);
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), Error> {
        if self.version != 1
            || self.node_port == 0
            || self.node_host.is_empty()
            || self.node_host.contains(['/', '@', '?', '#'])
            || !(5..=300).contains(&self.poll_seconds)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "invalid settings version, host, port or polling interval",
            ));
        }
        self.constants()?;
        self.trusted_genesis()?;
        Ok(())
    }

    pub fn constants(&self) -> Result<ConsensusConstants, Error> {
        if self.is_custom_chain() && self.chain_definition_path.trim().is_empty() {
            return Err(Error::other("select a custom chain definition JSON file"));
        }
        let selection = if self.chain_definition_path.is_empty() {
            ChainSelection::from_config(&self.network, None).map_err(Error::other)?
        } else {
            crate::chain_config::read_selection(Path::new(&self.chain_definition_path))?
        };
        let chain = selection.resolve().map_err(Error::other)?;
        if chain.network_id != self.network {
            return Err(Error::other(
                "chain definition does not match selected network",
            ));
        }
        Ok(chain.constants)
    }

    pub fn client(&self) -> Result<FullnodeClient, Error> {
        self.client_with_timeout(15)
    }

    pub fn client_with_timeout(&self, timeout: u64) -> Result<FullnodeClient, Error> {
        self.validate()?;
        let supplied = [
            &self.certificate,
            &self.private_key,
            &self.certificate_authority,
        ]
        .iter()
        .filter(|value| !value.is_empty())
        .count();
        let ssl = match supplied {
            0 => None,
            3 => Some(ClientSSLConfig {
                ssl_crt_path: self.certificate.clone(),
                ssl_key_path: self.private_key.clone(),
                ssl_ca_crt_path: self.certificate_authority.clone(),
            }),
            _ => return Err(Error::other("provide all three TLS paths or none")),
        };
        FullnodeClient::new_verified(&self.node_host, self.node_port, timeout, ssl, &None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_networks_pin_header_hashes_not_challenges() {
        for network in ["mainnet", "testnet11"] {
            let mut settings = Settings {
                network: network.into(),
                genesis_header_hash: "ff".repeat(32),
                ..Settings::default()
            };
            let trusted = settings.trusted_genesis().unwrap();
            assert_ne!(trusted, settings.constants().unwrap().genesis_challenge);
            assert_ne!(hex::encode(trusted), "ff".repeat(32));
            settings.normalize_network().unwrap();
            assert_eq!(settings.genesis_header_hash, hex::encode(trusted));
            settings.validate().unwrap();
        }
        let settings = Settings {
            network: "testnet10".into(),
            ..Settings::default()
        };
        assert!(settings.trusted_genesis().is_err());
    }

    #[test]
    fn custom_network_requires_definition_and_trusted_header() {
        let directory = tempfile::tempdir().unwrap();
        let definition = directory.path().join("chain.json");
        std::fs::write(
            &definition,
            serde_json::to_vec(&dg_xch_core::consensus::chain_definition::ChainDefinition::dgx())
                .unwrap(),
        )
        .unwrap();
        let mut settings = Settings {
            custom_chain: true,
            genesis_header_hash: String::new(),
            ..Settings::default()
        };
        assert!(settings.normalize_network().is_err());
        settings.chain_definition_path = definition.display().to_string();
        settings.normalize_network().unwrap();
        assert_eq!(settings.network, "dgx");
        assert!(settings.validate().is_err());
        settings.genesis_header_hash = "12".into();
        assert!(settings.validate().is_err());
        settings.genesis_header_hash = "zz".repeat(32);
        assert!(settings.validate().is_err());
        settings.genesis_header_hash = "12".repeat(32);
        settings.validate().unwrap();
        assert_eq!(
            settings.trusted_genesis().unwrap(),
            Bytes32::const_new([0x12; 32])
        );
    }

    #[test]
    fn old_profile_receives_network_specific_builtin_anchor() {
        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths {
            config: directory.path().to_path_buf(),
            data: directory.path().join("data"),
        };
        std::fs::write(
            paths.config.join("desktop.json"),
            br#"{"network":"testnet11","genesis_header_hash":""}"#,
        )
        .unwrap();
        let settings = paths.load().unwrap();
        assert_eq!(
            settings.genesis_header_hash,
            "3068458e6ce87dbb5e2ace5378bb84185cb0638da84ab28c39153f665e7b2c97"
        );
        assert!(!settings.is_custom_chain());
        paths.save(&settings).unwrap();
        assert_eq!(
            paths.load().unwrap().genesis_header_hash,
            settings.genesis_header_hash
        );
    }

    #[test]
    fn settings_round_trip_and_fail_closed() {
        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths {
            config: directory.path().join("config"),
            data: directory.path().join("data"),
        };
        let mut settings = paths.load().unwrap();
        settings.theme = Theme::Daylight;
        paths.save(&settings).unwrap();
        assert!(paths.load().unwrap().theme == Theme::Daylight);
        settings.network = "typo".into();
        assert!(paths.save(&settings).is_err());
        std::fs::write(paths.config.join("desktop.json"), b"broken").unwrap();
        assert!(paths.load().is_err());
    }

    #[test]
    fn gpu_defaults_to_auto_and_preserves_explicit_legacy_selection() {
        assert!(Settings::default().theme == Theme::Daylight);
        assert!(Theme::default() == Theme::Daylight);
        assert!(Settings::default().gpu_backend == GpuBackend::Auto);
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert!(settings.gpu_backend == GpuBackend::Auto);
        let settings: Settings =
            serde_json::from_str(r#"{"gpu_backend":"Cuda","cuda_device":2,"vulkan_device":1}"#)
                .unwrap();
        assert!(settings.gpu_backend == GpuBackend::Cuda);
        assert_eq!(settings.cuda_device, 2);
        assert_eq!(settings.vulkan_device, 1);
    }
}
