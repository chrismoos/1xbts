//! SMSC node configuration (loaded from `config/smsc.json`).

use std::{net::SocketAddr, path::Path};

use serde::{Deserialize, Serialize};

/// SMSC node configuration (loaded from `config/smsc.json`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SmscNodeConfig {
    #[serde(default)]
    pub events_endpoint: Option<String>,
    #[serde(default)]
    pub text_options: TextOptions,
    /// SMSC gRPC listen address.
    pub grpc_listen_addr: SocketAddr,
    #[serde(default)]
    pub postgres_dsn: Option<String>,
    #[serde(default = "default_hlr_endpoint")]
    pub hlr_endpoint: String,
    #[serde(default)]
    pub sweep: SweepSettings,
    #[serde(default)]
    pub smpp: Option<cdma_interconnect::InterconnectConfig>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SweepSettings {
    #[serde(default = "default_sweep_enabled")]
    pub enabled: bool,
    #[serde(default = "default_retry_after_secs")]
    pub retry_after_secs: u64,
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
    /// Timeout for an in-flight delivery whose MSC has not reported an outcome.
    #[serde(default = "default_stale_after_secs")]
    pub stale_after_secs: u64,
}

fn default_sweep_enabled() -> bool {
    true
}

fn default_retry_after_secs() -> u64 {
    10
}

fn default_interval_secs() -> u64 {
    10
}

fn default_stale_after_secs() -> u64 {
    120
}

impl Default for SweepSettings {
    fn default() -> Self {
        Self {
            enabled: default_sweep_enabled(),
            retry_after_secs: default_retry_after_secs(),
            interval_secs: default_interval_secs(),
            stale_after_secs: default_stale_after_secs(),
        }
    }
}

impl From<&SweepSettings> for crate::scheduler::SweepConfig {
    fn from(settings: &SweepSettings) -> Self {
        Self {
            enabled: settings.enabled,
            retry_after: std::time::Duration::from_secs(settings.retry_after_secs),
            interval: std::time::Duration::from_secs(settings.interval_secs),
            stale_after: std::time::Duration::from_secs(settings.stale_after_secs),
        }
    }
}

fn default_hlr_endpoint() -> String {
    "http://127.0.0.1:17019".to_string()
}

impl SmscNodeConfig {
    /// Load an `SmscNodeConfig` from a JSON file.
    pub fn load_from_path(path: &Path) -> Result<Self, std::io::Error> {
        let merged = cdma_common::config_load::load_json_with_local_override(path)?;
        let config: Self = serde_json::from_value(merged)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        config.text_options.validate()?;
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> SmscNodeConfig {
        SmscNodeConfig {
            events_endpoint: None,
            text_options: TextOptions::default(),
            grpc_listen_addr: "127.0.0.1:17020".parse().unwrap(),
            postgres_dsn: None,
            hlr_endpoint: default_hlr_endpoint(),
            sweep: SweepSettings::default(),
            smpp: None,
        }
    }

    #[test]
    fn default_has_no_dsn() {
        let cfg = test_config();
        assert!(cfg.postgres_dsn.is_none());
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextEncoding {
    #[default]
    Auto,
    Ascii,
    Latin,
    Unicode,
    Gsm7,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnencodablePolicy {
    #[default]
    Reject,
    Replace,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConcatPolicy {
    Header,
    #[default]
    TextPrefix,
    Off,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimestampPolicy {
    #[default]
    Local,
    Utc,
    Off,
}

/// Bearer user data octets per MT segment.
pub const SEGMENT_OCTETS: usize = cdma_common::sms::segment::DEFAULT_SEGMENT_OCTETS;
/// A multi-part MO message still missing parts after this time is delivered
/// with the parts that arrived.
pub const REASSEMBLY_TIMEOUT_SECS: i64 = 180;
/// Expiry of a WAP push or WDP datagram without its own validity period.
pub const WAP_TTL_SECS: i64 = 60;
/// Expiry of a message sent with the immediate relative validity.
pub const IMMEDIATE_TTL_SECS: i64 = 30;
/// Time the MSC waits for the handset's SMS Acknowledge.
pub const TRANSPORT_ACK_TIMEOUT_SECS: u64 = 20;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TextOptions {
    pub encoding: TextEncoding,
    pub unencodable: UnencodablePolicy,
    pub concat: ConcatPolicy,
    pub max_segments: usize,
    pub timestamp: TimestampPolicy,
    pub utc_offset_minutes: Option<i32>,
    pub request_transport_ack: bool,
    pub traffic_channel_min_segments: usize,
}
impl Default for TextOptions {
    fn default() -> Self {
        Self {
            encoding: TextEncoding::Auto,
            unencodable: UnencodablePolicy::Reject,
            concat: ConcatPolicy::TextPrefix,
            max_segments: 10,
            timestamp: TimestampPolicy::Local,
            utc_offset_minutes: None,
            request_transport_ack: false,
            traffic_channel_min_segments: 3,
        }
    }
}
impl TextOptions {
    pub fn validate(&self) -> Result<(), std::io::Error> {
        if !(1..=255).contains(&self.max_segments)
            || self
                .utc_offset_minutes
                .is_some_and(|offset| !(-1439..=1439).contains(&offset))
            || !(1..=255).contains(&self.traffic_channel_min_segments)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Invalid SMS text_options",
            ));
        }
        Ok(())
    }
}
