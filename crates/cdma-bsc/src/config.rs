//! BSC node configuration and management plane configuration.
//!
//! Loaded from `config/bsc.json` and `config/management.json`.
//!
//! Voice/circuit policy now lives in `cdma-msc::config`; BSC runtime code
//! imports the MSC-owned policy types directly where radio execution needs
//! them.

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    path::PathBuf,
};

use cdma_common::error::Error;
use cdma_common::sch::{DEFAULT_RC3_F_SCH_RATE_BPS, Rc3FschProfile};
// VoiceConfig, VoiceGatewayConfig, and MediaRingbackType are MSC-owned types
// defined in cdma_msc::config. BSC code that needs them imports from cdma_msc
// directly rather than re-exporting through cdma_bsc::config.
use serde::{Deserialize, Serialize};

// The config directory and the BTS filename are defined by the BTS crate so
// both elements name the same file.
pub use cdma_bts::bts::validate_page_chan_alignment;
pub use cdma_bts::startup::BTS_CONFIG_FILENAME;
pub use cdma_common::startup::DEFAULT_CONFIG_DIR;

// Default per-node config filenames within the configured config directory.

/// Filename of the standalone BSC node config inside the config directory.
pub const BSC_CONFIG_FILENAME: &str = "bsc.json";
/// Filename of the standalone MSC node config inside the config directory.
pub const MSC_CONFIG_FILENAME: &str = "msc.json";
/// Filename of the standalone PCF node config inside the config directory.
pub const PCF_CONFIG_FILENAME: &str = "pcf.json";
/// Filename of the standalone PDSN node config inside the config directory.
pub const PDSN_CONFIG_FILENAME: &str = "pdsn.json";
/// Filename of the standalone HLR node config inside the config directory.
pub const HLR_CONFIG_FILENAME: &str = "hlr.json";
/// Filename of the standalone SMSC node config inside the config directory.
pub const SMSC_CONFIG_FILENAME: &str = "smsc.json";
/// Filename of the management plane config inside the config directory.
pub const MANAGEMENT_CONFIG_FILENAME: &str = "management.json";
/// Filename of the aggregated event bus config inside the config directory.
pub const EVENTS_CONFIG_FILENAME: &str = "events.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RcPairConfig {
    pub for_rc: u8,
    pub rev_rc: u8,
}

impl RcPairConfig {
    pub const fn new(for_rc: u8, rev_rc: u8) -> Self {
        Self { for_rc, rev_rc }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TrafficAssignmentConfig {
    pub supported_for_rcs: Vec<u8>,
    pub supported_rev_rcs: Vec<u8>,
    pub preferred_pairs: Vec<RcPairConfig>,
    /// Tear down a traffic channel after this many seconds of inactivity
    /// (no RX messages received). Applies to all traffic channels including
    /// voice calls stuck in setup. Default: 15 seconds.
    #[serde(default = "default_traffic_idle_timeout_s")]
    pub idle_timeout_s: u64,
    /// Tear down a traffic channel if the MS does not acknowledge the BS Ack
    /// Order sent after reverse preamble detection. Default: 5 seconds.
    #[serde(default = "default_ms_ack_timeout_ms")]
    pub ms_ack_timeout_ms: u64,
    /// Tear down a packet-data traffic channel if the MS does not respond
    /// to a Service Connect Message with a Service Connect Completion
    /// Message within this window. Default: 5 seconds. Voice sessions
    /// use the MSC voice policy's `service_connect_timeout_ms` instead.
    #[serde(default = "default_packet_service_connect_timeout_ms")]
    pub packet_service_connect_timeout_ms: u64,
    /// Enable reverse-FCH gating when the assigned RC supports it and the
    /// mobile requests it. Disabled assignments use the 800 bps FPC cadence.
    #[serde(default)]
    pub rev_fch_gating_mode: bool,
    /// Enable F-SCH for eligible SO33 RC3 packet calls. Disabled calls stay
    /// FCH-only regardless of mobile capability.
    #[serde(default)]
    pub enable_f_sch: bool,
    /// Target RC3 F-SCH rate. Supported values: 19200, 38400, 76800, 153600.
    #[serde(default = "default_f_sch_rate_bps")]
    pub f_sch_rate_bps: u32,
    /// ECAM `RLGAIN_ADJ` in dB for RC1 and RC2 assignments: the mobile's
    /// initial Reverse Traffic Channel power relative to its last access
    /// probe. Values outside -8..=7 are clamped to that range.
    #[serde(default = "default_rc12_rlgain_adj_db")]
    pub rc12_rlgain_adj_db: i8,
    /// Sets BYPASS_ALERT_ANSWER on mobile-terminated voice assignments, so the
    /// called mobile connects without ringing. Default false. An RC1
    /// assignment on band class 0 uses the basic Channel Assignment Message,
    /// which has no such field, so that mobile still alerts.
    #[serde(default)]
    pub bypass_alert_answer: bool,
    /// Seconds between alert re-sends to a ringing mobile, each of which restarts
    /// its 65 s answer timer (C.S0005-E T53m). Keep it under 65. 0 disables the
    /// refresh. Default 50.
    #[serde(default = "default_mt_alert_refresh_s")]
    pub mt_alert_refresh_s: u64,
    pub soft_handoff: SoftHandoffConfig,
    /// The carrier an origination or page response is sent to, with an
    /// Extended Channel Assignment Message, when the serving cell has no free
    /// traffic channel. When unset the attempt fails.
    #[serde(default)]
    pub overflow_carrier: Option<OverflowCarrierConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverflowCarrierConfig {
    pub band_class: u8,
    pub channel: u16,
    /// Pilots on that carrier the mobile may acquire, 1 to 64.
    pub pilot_pns: Vec<u16>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SoftHandoffConfig {
    /// Most cells one call uses at once, 1 to 6. 1 disables soft handoff.
    pub max_active_set: u8,
    /// How many 20 ms frames ahead of the current frame the BSC schedules each
    /// forward frame of every call, 1 to 6. A frame is stamped at any point in
    /// the current frame, so 2 is the least that still reaches a cell before
    /// its transmit lookahead. Each cell of a call then sends it in the same
    /// frame. Each frame of lead adds 20 ms of forward voice delay.
    pub forward_lead_frames: u8,
    /// Milliseconds to wait for a Handoff Completion Message before the
    /// Handoff Direction Message is sent again.
    pub completion_timeout_ms: u64,
    /// Times a Handoff Direction Message is sent before the handoff is
    /// abandoned.
    pub max_direction_attempts: u8,
    /// Milliseconds an added cell may go without a good reverse frame before
    /// it is dropped from the call.
    pub leg_acquire_timeout_ms: u64,
}

const DEFAULT_MAX_ACTIVE_SET: u8 = 2;
const DEFAULT_FORWARD_LEAD_FRAMES: u8 = 2;
const DEFAULT_COMPLETION_TIMEOUT_MS: u64 = 2_000;
const DEFAULT_MAX_DIRECTION_ATTEMPTS: u8 = 3;
const DEFAULT_LEG_ACQUIRE_TIMEOUT_MS: u64 = 3_000;

impl Default for SoftHandoffConfig {
    fn default() -> Self {
        Self {
            max_active_set: DEFAULT_MAX_ACTIVE_SET,
            forward_lead_frames: DEFAULT_FORWARD_LEAD_FRAMES,
            completion_timeout_ms: DEFAULT_COMPLETION_TIMEOUT_MS,
            max_direction_attempts: DEFAULT_MAX_DIRECTION_ATTEMPTS,
            leg_acquire_timeout_ms: DEFAULT_LEG_ACQUIRE_TIMEOUT_MS,
        }
    }
}

impl Default for TrafficAssignmentConfig {
    fn default() -> Self {
        Self {
            supported_for_rcs: vec![1, 2, 3],
            supported_rev_rcs: vec![1, 2, 3],
            preferred_pairs: vec![
                RcPairConfig::new(1, 1),
                RcPairConfig::new(2, 2),
                RcPairConfig::new(3, 3),
            ],
            idle_timeout_s: default_traffic_idle_timeout_s(),
            ms_ack_timeout_ms: default_ms_ack_timeout_ms(),
            packet_service_connect_timeout_ms: default_packet_service_connect_timeout_ms(),
            rev_fch_gating_mode: false,
            enable_f_sch: false,
            f_sch_rate_bps: default_f_sch_rate_bps(),
            rc12_rlgain_adj_db: default_rc12_rlgain_adj_db(),
            bypass_alert_answer: false,
            mt_alert_refresh_s: default_mt_alert_refresh_s(),
            soft_handoff: SoftHandoffConfig::default(),
            overflow_carrier: None,
        }
    }
}

fn default_mt_alert_refresh_s() -> u64 {
    50
}

fn default_f_sch_rate_bps() -> u32 {
    DEFAULT_RC3_F_SCH_RATE_BPS
}

fn default_rc12_rlgain_adj_db() -> i8 {
    cdma_common::lac::paging_messages::RC1_RC2_INITIAL_TRAFFIC_GAIN_ADJ_DB
}

fn default_traffic_idle_timeout_s() -> u64 {
    15
}

fn default_ms_ack_timeout_ms() -> u64 {
    5000
}

fn default_packet_service_connect_timeout_ms() -> u64 {
    5000
}

fn default_traffic_ack_timeout_ms() -> u64 {
    400 // T1m per C.S0004-E Annex A
}

fn default_traffic_max_retries() -> u32 {
    3
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TrafficRetryConfig {
    #[serde(default = "default_traffic_ack_timeout_ms")]
    pub ack_timeout_ms: u64,
    #[serde(default = "default_traffic_max_retries")]
    pub max_retries: u32,
}

impl Default for TrafficRetryConfig {
    fn default() -> Self {
        Self {
            ack_timeout_ms: default_traffic_ack_timeout_ms(),
            max_retries: default_traffic_max_retries(),
        }
    }
}

fn default_service_connect_timeout_ms() -> u64 {
    20000
}

fn default_voice_release_timeout_ms() -> u64 {
    5000
}

/// Supervision timers for a voice traffic channel. They apply only to voice
/// calls. Assignment delivery and MS Ack are supervised for every traffic
/// type by `traffic_retry` and `paging_retry`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceTimeoutConfig {
    /// How long a voice channel may sit assigned before service negotiation
    /// is treated as failed.
    #[serde(default = "default_service_connect_timeout_ms")]
    pub service_connect_timeout_ms: u64,
    /// How long to wait for the release to complete before forcing teardown.
    #[serde(default = "default_voice_release_timeout_ms")]
    pub release_timeout_ms: u64,
}

impl Default for VoiceTimeoutConfig {
    fn default() -> Self {
        Self {
            service_connect_timeout_ms: default_service_connect_timeout_ms(),
            release_timeout_ms: default_voice_release_timeout_ms(),
        }
    }
}

fn default_paging_ack_timeout_ms() -> u64 {
    1000
}

fn default_paging_max_retries() -> u32 {
    3
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PagingRetryConfig {
    #[serde(default = "default_paging_ack_timeout_ms")]
    pub ack_timeout_ms: u64,
    #[serde(default = "default_paging_max_retries")]
    pub max_retries: u32,
}

impl Default for PagingRetryConfig {
    fn default() -> Self {
        Self {
            ack_timeout_ms: default_paging_ack_timeout_ms(),
            max_retries: default_paging_max_retries(),
        }
    }
}

/// BSC-owned Abis timers per A.S0003-A §8 Table 8-1.
///
/// All values in milliseconds. Granularity is 100 ms; ranges are 0–1000 ms
/// except `tsetupb_ms` (0–500). Configurable per BSC within the spec range.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct BscAbisTimers {
    /// §8.2 — BSC-side timer for `Abis-BTS Setup`. Default 100 ms (range 0–500).
    pub tsetupb_ms: u64,
    /// §8.3 — BSC-side timer for `Abis-Traffic Channel Status`. Default 500 ms.
    pub tchanstatb_ms: u64,
    /// §8.5 — BSC-side timer for `Abis-BTS Release Ack`. Default 500 ms.
    pub tdrptgtb_ms: u64,
    /// §8.6 — BSC-side timer for `Abis-Burst Response`. Default 500 ms.
    pub tbstreqb_ms: u64,
}

impl Default for BscAbisTimers {
    fn default() -> Self {
        Self {
            tsetupb_ms: 100,
            tchanstatb_ms: 500,
            tdrptgtb_ms: 500,
            tbstreqb_ms: 500,
        }
    }
}

/// Default BTS OAM gRPC endpoint for a single-host run.
pub const DEFAULT_BTS_OAM_ENDPOINT: &str = "http://127.0.0.1:17024";
/// Default MSC A1 signaling address.
pub const DEFAULT_A1_BIND_ADDR: &str = "127.0.0.1:14001";
/// Default HLR gRPC endpoint.
pub const DEFAULT_HLR_ENDPOINT: &str = "http://127.0.0.1:17019";
/// Default SMSC gRPC endpoint.
pub const DEFAULT_SMSC_ENDPOINT: &str = "http://127.0.0.1:17020";
fn default_bts_oam_endpoint() -> String {
    DEFAULT_BTS_OAM_ENDPOINT.to_string()
}

fn default_a1_bind_addr() -> SocketAddr {
    DEFAULT_A1_BIND_ADDR
        .parse()
        .expect("valid default A1 address")
}

fn default_hlr_endpoint() -> String {
    DEFAULT_HLR_ENDPOINT.to_string()
}

fn default_smsc_endpoint() -> String {
    DEFAULT_SMSC_ENDPOINT.to_string()
}

fn default_bts_bearer_bind_addr() -> SocketAddr {
    SocketAddr::new(
        std::net::IpAddr::V4(Ipv4Addr::LOCALHOST),
        cdma_abis::transport::ABIS_BSC_BEARER_PORT,
    )
}

fn default_bts_bearer_remote_addr() -> SocketAddr {
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
}

fn default_bts_abis_addr() -> SocketAddr {
    SocketAddr::new(
        std::net::IpAddr::V4(Ipv4Addr::LOCALHOST),
        cdma_abis::transport::ABIS_SIGNALING_PORT,
    )
}

fn default_bts_peers() -> Vec<BtsPeerConfig> {
    vec![BtsPeerConfig::default()]
}

/// One BTS this BSC attaches to. Membership is BSC-owned. The radio
/// parameters for the cell come from the BTS itself at enrollment.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct BtsPeerConfig {
    /// Stable, opaque identifier the management API and UI address this peer
    /// by, independent of the cell it enrolls with. Defaults to
    /// `oam_endpoint` when unset. Must be unique across peers.
    #[serde(default)]
    pub id: Option<String>,
    /// BTS OAM gRPC endpoint. The BSC calls `Enroll` here before bringing
    /// up Abis, and again on every re-attach.
    #[serde(default = "default_bts_oam_endpoint")]
    pub oam_endpoint: String,
    /// BTS Abis signaling (TCP) address. Default `127.0.0.1:5604`.
    #[serde(default = "default_bts_abis_addr")]
    pub abis_addr: SocketAddr,
    /// Local UDP address this BSC binds for the peer's Abis bearer.
    /// Default `127.0.0.1:17022`.
    #[serde(default = "default_bts_bearer_bind_addr")]
    pub bearer_bind_addr: SocketAddr,
    /// The port is not used.
    #[serde(default = "default_bts_bearer_remote_addr")]
    pub bearer_remote_addr: SocketAddr,
    /// Neighbor groups this cell belongs to. Each cell broadcasts every other
    /// attached cell that shares a group with it. Defaults to one unnamed
    /// group, so every cell is a neighbor of every other.
    #[serde(default = "default_neighbor_groups")]
    pub neighbor_groups: Vec<String>,
    /// REG_ZONE the cell broadcasts. When omitted, the cell keeps the zone in
    /// its own configuration.
    pub reg_zone: Option<u16>,
}

fn default_neighbor_groups() -> Vec<String> {
    vec![String::new()]
}

impl Default for BtsPeerConfig {
    fn default() -> Self {
        Self {
            id: None,
            oam_endpoint: default_bts_oam_endpoint(),
            abis_addr: default_bts_abis_addr(),
            bearer_bind_addr: default_bts_bearer_bind_addr(),
            bearer_remote_addr: default_bts_bearer_remote_addr(),
            neighbor_groups: default_neighbor_groups(),
            reg_zone: None,
        }
    }
}

impl BtsPeerConfig {
    /// The stable id the management API addresses this peer by: the explicit
    /// `id` when set, otherwise the OAM endpoint.
    pub fn peer_id(&self) -> &str {
        self.id.as_deref().unwrap_or(&self.oam_endpoint)
    }
}

/// Standalone BSC node configuration (loaded from `config/bsc.json`).
///
/// Carries the BTS peers to attach, radio-resource assignment policy, traffic
/// retry and voice supervision timers, and the BSC-side Abis timers. Cell
/// broadcast and paging policy live with the BTS and arrive at enrollment.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct BscNodeConfig {
    /// Radio configuration / service-option policy applied during traffic
    /// channel assignment.
    pub traffic_assignment: TrafficAssignmentConfig,
    /// Forward-traffic ACK timing and retry budget.
    pub traffic_retry: TrafficRetryConfig,
    pub voice_timeouts: VoiceTimeoutConfig,
    /// Evict idle registered mobiles (no access activity and no active
    /// traffic channel) after this many seconds. Default: 3600 (1 hour).
    /// Set to 0 to disable.
    #[serde(default = "default_mobile_idle_timeout_s")]
    pub mobile_idle_timeout_s: u64,
    /// BSC-side Abis timers per A.S0003-A §8 Table 8-1.
    pub abis_timers: BscAbisTimers,
    /// The BTSs this BSC serves, one entry per cell.
    #[serde(default = "default_bts_peers")]
    pub bts_peers: Vec<BtsPeerConfig>,
    /// TOTAL_ZONES every cell broadcasts. When omitted, each cell keeps its own.
    pub total_zones: Option<u8>,
    /// ZONE_TIMER every cell broadcasts. When omitted, each cell keeps its own.
    pub zone_timer: Option<u8>,
    /// Address the A1 signaling listener accepts the MSC on. The MSC learns
    /// it from enrollment and dials in.
    #[serde(default = "default_a1_bind_addr")]
    pub a1_bind_addr: SocketAddr,
    #[serde(default)]
    pub a1p: cdma_ios::transport::A1pConfig,
    /// HLR gRPC endpoint.
    #[serde(default = "default_hlr_endpoint")]
    pub hlr_endpoint: String,
    /// SMSC gRPC endpoint.
    #[serde(default = "default_smsc_endpoint")]
    pub smsc_endpoint: String,
    pub events_endpoint: Option<String>,
    /// Local IP that voice bearer UDP sockets bind to.
    /// Defaults to 127.0.0.1. Set to the host's network-facing IP when the
    /// BSC and voice gateway are on separate hosts.
    #[serde(default = "default_voice_bearer_bind_ip")]
    pub voice_bearer_bind_ip: Ipv4Addr,
    /// Stable identifier for this BSC node written to the HLR on every
    /// registration and included in management events. Must be unique
    /// across all BSC instances. Defaults to "bsc".
    #[serde(default = "default_node_id")]
    pub node_id: String,
    /// Omit to disable A21.
    #[serde(default = "default_a21")]
    pub a21: Option<crate::bsc::hrpd_coord::A21Config>,
    #[serde(default)]
    pub packet_a9: crate::a9_edge::PacketA9Config,
    /// Seconds the cells' system time is ahead of UTC. Zero for cells on a
    /// host-clock time source. Set to the leap seconds the cells broadcast
    /// when they run on GPS time.
    #[serde(default)]
    pub system_time_leap_seconds: u8,
}

fn default_a21() -> Option<crate::bsc::hrpd_coord::A21Config> {
    Some(crate::bsc::hrpd_coord::A21Config::default())
}

const DEFAULT_EVENTS_ENDPOINT: &str = "http://127.0.0.1:17023";

fn default_node_id() -> String {
    "bsc".to_string()
}

fn default_voice_bearer_bind_ip() -> Ipv4Addr {
    Ipv4Addr::LOCALHOST
}

impl Default for BscNodeConfig {
    fn default() -> Self {
        Self {
            traffic_assignment: TrafficAssignmentConfig::default(),
            traffic_retry: TrafficRetryConfig::default(),
            voice_timeouts: VoiceTimeoutConfig::default(),
            mobile_idle_timeout_s: default_mobile_idle_timeout_s(),
            abis_timers: BscAbisTimers::default(),
            bts_peers: default_bts_peers(),
            total_zones: None,
            zone_timer: None,
            a1_bind_addr: default_a1_bind_addr(),
            a1p: cdma_ios::transport::A1pConfig::default(),
            hlr_endpoint: default_hlr_endpoint(),
            smsc_endpoint: default_smsc_endpoint(),
            events_endpoint: Some(DEFAULT_EVENTS_ENDPOINT.to_string()),
            voice_bearer_bind_ip: default_voice_bearer_bind_ip(),
            node_id: default_node_id(),
            a21: default_a21(),
            packet_a9: Default::default(),
            system_time_leap_seconds: 0,
        }
    }
}

fn default_mobile_idle_timeout_s() -> u64 {
    3600
}

impl BscNodeConfig {
    /// Load and validate a `BscNodeConfig` from a JSON file.
    pub fn load_from_path(path: &Path) -> Result<Self, Error> {
        Self::load_from_path_with_profile(path, None)
    }

    /// Loads `path` and its local override, then the profile at
    /// `profile_path` and its local override on top.
    pub fn load_from_path_with_profile(
        path: &Path,
        profile_path: Option<&Path>,
    ) -> Result<Self, Error> {
        let mut merged = cdma_common::config_load::load_json_with_local_override(path)?;
        if let Some(profile_path) = profile_path {
            let profile = cdma_common::config_load::load_json_or_local_only(profile_path)?;
            cdma_common::config_load::merge_json(&mut merged, profile);
        }
        warn_on_removed_keys(&merged);
        let cfg: Self = serde_json::from_value(merged)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate self-contained BSC invariants.
    pub fn validate(&self) -> Result<(), Error> {
        validate_traffic_assignment(&self.traffic_assignment)?;
        validate_bts_peers(&self.bts_peers)?;
        validate_zone_field(
            "bsc.total_zones",
            self.total_zones.map(u16::from),
            ZONE_COUNT_MAX,
        )?;
        validate_zone_field(
            "bsc.zone_timer",
            self.zone_timer.map(u16::from),
            ZONE_TIMER_MAX,
        )?;
        Ok(())
    }
}

/// Warn about keys that moved out of `bsc.json`, which serde would skip
/// silently.
fn warn_on_removed_keys(merged: &serde_json::Value) {
    const REMOVED: [(&str, &str); 5] = [
        (
            "abis",
            "its address now lives in a `bts_peers` entry's `abis_addr`",
        ),
        (
            "bearer",
            "its addresses now live in a `bts_peers` entry's `bearer_bind_addr` and `bearer_remote_addr`",
        ),
        (
            "paging_retry",
            "the BTS owns it and supplies it at enrollment; move any tuned value to `bts.json`",
        ),
        ("an_a21_addr", "set `a21.an_addr` instead"),
        (
            "msc_a1_addr",
            "the MSC now dials this BSC. Set `a1_bind_addr` to the address it should accept the MSC on",
        ),
    ];
    let Some(map) = merged.as_object() else {
        return;
    };
    for (key, hint) in REMOVED {
        if map.contains_key(key) {
            log::warn!("config: bsc.json key {key:?} is no longer read — {hint}");
        }
    }
}

/// Every peer needs its own OAM endpoint and bearer socket, so duplicates are
/// rejected at load rather than at attach time.
/// Field limits from C.S0005 3.7.2.3.2.1: REG_ZONE is 12 bits, TOTAL_ZONES
/// and ZONE_TIMER are 3 bits.
const REG_ZONE_MAX: u16 = 0xFFF;
const ZONE_COUNT_MAX: u16 = 7;
const ZONE_TIMER_MAX: u16 = 7;

fn validate_zone_field(name: &str, value: Option<u16>, max: u16) -> Result<(), Error> {
    match value {
        Some(value) if value > max => Err(format!("{name} {value} is above {max}").into()),
        _ => Ok(()),
    }
}

fn validate_bts_peers(peers: &[BtsPeerConfig]) -> Result<(), Error> {
    for (index, peer) in peers.iter().enumerate() {
        validate_zone_field(
            &format!("bsc.bts_peers[{index}].reg_zone"),
            peer.reg_zone,
            REG_ZONE_MAX,
        )?;
        if let Some(other) = peers[..index]
            .iter()
            .position(|earlier| earlier.oam_endpoint == peer.oam_endpoint)
        {
            return Err(format!(
                "bsc.bts_peers[{index}].oam_endpoint {} duplicates bts_peers[{other}]",
                peer.oam_endpoint
            )
            .into());
        }
        if let Some(other) = peers[..index]
            .iter()
            .position(|earlier| earlier.bearer_bind_addr == peer.bearer_bind_addr)
        {
            return Err(format!(
                "bsc.bts_peers[{index}].bearer_bind_addr {} duplicates bts_peers[{other}]",
                peer.bearer_bind_addr
            )
            .into());
        }
        // The effective peer id shares one namespace whether it comes from an
        // explicit `id` or defaults to the OAM endpoint, so check them together.
        if let Some(other) = peers[..index]
            .iter()
            .position(|earlier| earlier.peer_id() == peer.peer_id())
        {
            return Err(format!(
                "bsc.bts_peers[{index}] peer id {:?} duplicates bts_peers[{other}]",
                peer.peer_id()
            )
            .into());
        }
    }
    Ok(())
}

fn default_iq_capture_dir() -> PathBuf {
    PathBuf::from("capture-iq-wav")
}

/// mTLS configuration for the management plane. When `None` on
/// `ManagementConfig`, the management server is plaintext and accepts any
/// client.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MtlsConfig {
    /// Path to the PEM-encoded server certificate.
    pub cert_path: PathBuf,
    /// Path to the PEM-encoded server private key.
    pub key_path: PathBuf,
    /// Path to the PEM-encoded CA bundle used to verify client
    /// certificates (mutual TLS).
    pub client_ca_path: PathBuf,
}

/// Management plane configuration (loaded from `config/management.json`).
///
/// The management plane is the only place gRPC is used in this
/// architecture; all standards interfaces use their spec-defined transports.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManagementConfig {
    /// Operator/UI gRPC listen address.
    pub grpc_listen_addr: SocketAddr,
    /// Optional mTLS configuration. `None` (default) = plaintext server,
    /// accept any client. Required for multi-host deployments.
    #[serde(default)]
    pub mtls: Option<MtlsConfig>,
    /// Directory where IQ capture files are written. BTS management RPCs
    /// reference this path.
    #[serde(default = "default_iq_capture_dir")]
    pub iq_capture_dir: PathBuf,
}

impl ManagementConfig {
    /// Load a `ManagementConfig` from a JSON file. Missing fields fall
    /// back to defaults (no mTLS, plaintext server, console disabled).
    pub fn load_from_path(path: &Path) -> Result<Self, Error> {
        let merged = cdma_common::config_load::load_json_with_local_override(path)?;
        let cfg: Self = serde_json::from_value(merged)?;
        Ok(cfg)
    }
}

fn validate_traffic_assignment(cfg: &TrafficAssignmentConfig) -> Result<(), Error> {
    if let Some(carrier) = &cfg.overflow_carrier {
        let assignment = cdma_common::lac::paging_messages::EcamPagingChannelAssignment {
            respond: true,
            band_class_and_freq: Some((carrier.band_class, carrier.channel)),
            pilot_pns: carrier.pilot_pns.clone(),
        };
        cdma_common::lac::paging_messages::ExtendedChannelAssignmentMessage::new_paging_channel_assignment(&assignment)
            .map_err(|error| format!("bsc.traffic_assignment.overflow_carrier: {error}"))?;
    }
    const MAX_ACTIVE_SET: u8 = 6;
    const MAX_FORWARD_LEAD_FRAMES: u8 = 6;
    let handoff = &cfg.soft_handoff;
    if !(1..=MAX_ACTIVE_SET).contains(&handoff.max_active_set) {
        return Err(Error::from(format!(
            "bsc.traffic_assignment.soft_handoff.max_active_set={} must be 1 to {MAX_ACTIVE_SET}",
            handoff.max_active_set
        )));
    }
    if !(1..=MAX_FORWARD_LEAD_FRAMES).contains(&handoff.forward_lead_frames) {
        return Err(Error::from(format!(
            "bsc.traffic_assignment.soft_handoff.forward_lead_frames={} must be 1 to {MAX_FORWARD_LEAD_FRAMES}",
            handoff.forward_lead_frames
        )));
    }
    if handoff.max_direction_attempts == 0 {
        return Err(Error::from(
            "bsc.traffic_assignment.soft_handoff.max_direction_attempts must be at least 1",
        ));
    }
    if cfg.enable_f_sch && Rc3FschProfile::from_rate_bps(cfg.f_sch_rate_bps).is_none() {
        return Err(format!(
            "bsc.traffic_assignment.f_sch_rate_bps={} is unsupported; F-SCH is supplemental-channel data, not the 9600 bps FCH data rate; supported RC3 F-SCH rates are 19200, 38400, 76800, and 153600",
            cfg.f_sch_rate_bps
        )
        .into());
    }

    for &rc in &cfg.supported_for_rcs {
        if !matches!(rc, 1 | 2 | 3) {
            return Err(format!(
                "bsc.traffic_assignment.supported_for_rcs contains unsupported RC {}; only 1, 2, and 3 are currently implemented",
                rc
            )
            .into());
        }
    }

    for &rc in &cfg.supported_rev_rcs {
        if !matches!(rc, 1 | 2 | 3) {
            return Err(format!(
                "bsc.traffic_assignment.supported_rev_rcs contains unsupported RC {}; only 1, 2, and 3 are currently implemented",
                rc
            )
            .into());
        }
    }

    for pair in &cfg.preferred_pairs {
        if !matches!((pair.for_rc, pair.rev_rc), (1, 1) | (2, 2) | (3, 3)) {
            return Err(format!(
                "bsc.traffic_assignment.preferred_pairs contains unsupported pair ({}, {}); only (1,1), (2,2), and (3,3) are currently implemented",
                pair.for_rc, pair.rev_rc
            )
            .into());
        }
    }

    let supports_rc1 = cfg.supported_for_rcs.contains(&1) && cfg.supported_rev_rcs.contains(&1);
    let supports_rc2 = cfg.supported_for_rcs.contains(&2) && cfg.supported_rev_rcs.contains(&2);
    let supports_rc3 = cfg.supported_for_rcs.contains(&3) && cfg.supported_rev_rcs.contains(&3);
    if !supports_rc1 && !supports_rc2 && !supports_rc3 {
        return Err(
            "bsc.traffic_assignment must allow at least one implemented RC pair: (1,1), (2,2), or (3,3)"
                .into(),
        );
    }

    for pair in &cfg.preferred_pairs {
        let allowed = cfg.supported_for_rcs.contains(&pair.for_rc)
            && cfg.supported_rev_rcs.contains(&pair.rev_rc);
        if !allowed {
            return Err(format!(
                "bsc.traffic_assignment.preferred_pairs contains pair ({}, {}) that is excluded by supported_for_rcs/supported_rev_rcs",
                pair.for_rc, pair.rev_rc
            )
            .into());
        }
    }

    Ok(())
}

/// Resolve `CDMA_FREQ`: `overhead.cdma_freq` if set, else derive from
/// the BTS `ChannelPlan`.
pub fn resolved_cdma_freq(
    overhead: &cdma_common::overhead::OverheadParameters,
    channel: cdma_common::band_class::ChannelPlan,
) -> u16 {
    overhead
        .cdma_freq
        .unwrap_or_else(|| channel.cdma_freq_field())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdma_freq_resolves_from_channel_plan() {
        use cdma_common::band_class::{BandClass, ChannelPlan};
        let plan = ChannelPlan::new(BandClass::Bc0, 0, 384);
        let mut overhead = cdma_common::overhead::OverheadParameters::default();
        overhead.cdma_freq = None;
        assert_eq!(resolved_cdma_freq(&overhead, plan), 384);
        overhead.cdma_freq = Some(100);
        assert_eq!(resolved_cdma_freq(&overhead, plan), 100);
    }

    #[test]
    fn abis_timer_defaults_match_spec_table_8_1() {
        let timers = BscAbisTimers::default();
        assert_eq!(timers.tsetupb_ms, 100);
        assert_eq!(timers.tchanstatb_ms, 500);
        assert_eq!(timers.tdrptgtb_ms, 500);
        assert_eq!(timers.tbstreqb_ms, 500);
    }

    #[test]
    fn f_sch_rate_accepts_supported_supplemental_tiers() {
        for f_sch_rate_bps in [19_200, 38_400, 76_800, 153_600] {
            let mut cfg = TrafficAssignmentConfig::default();
            cfg.enable_f_sch = true;
            cfg.f_sch_rate_bps = f_sch_rate_bps;
            validate_traffic_assignment(&cfg).expect("supported F-SCH rate");
        }
    }

    #[test]
    fn f_sch_rate_rejects_fch_data_rate() {
        let mut cfg = TrafficAssignmentConfig::default();
        cfg.enable_f_sch = true;
        cfg.f_sch_rate_bps = 9_600;

        let err = validate_traffic_assignment(&cfg).expect_err("9600 is FCH data rate, not F-SCH");
        let msg = err.to_string();
        assert!(msg.contains("not the 9600 bps FCH data rate"));
        assert!(msg.contains("19200, 38400, 76800, and 153600"));
    }

    #[test]
    fn f_sch_rate_is_ignored_when_f_sch_disabled() {
        let mut cfg = TrafficAssignmentConfig::default();
        cfg.enable_f_sch = false;
        cfg.f_sch_rate_bps = 9_600;

        validate_traffic_assignment(&cfg).expect("disabled F-SCH ignores rate field");
    }

    #[test]
    fn reverse_fch_gating_is_supported_with_dynamic_fpc_cadence() {
        let mut cfg = TrafficAssignmentConfig::default();
        cfg.rev_fch_gating_mode = true;

        validate_traffic_assignment(&cfg).expect("RC3 gated FPC cadence is supported");
    }

    #[test]
    fn a_single_cell_run_needs_no_peer_configuration() {
        let cfg = BscNodeConfig::default();
        assert_eq!(cfg.bts_peers.len(), 1);
        assert_eq!(
            cfg.bts_peers[0].abis_addr,
            "127.0.0.1:5604".parse().unwrap()
        );
        assert_eq!(cfg.bts_peers[0].oam_endpoint, DEFAULT_BTS_OAM_ENDPOINT);
        assert_eq!(cfg.a1_bind_addr, DEFAULT_A1_BIND_ADDR.parse().unwrap());
    }

    #[test]
    fn a_peer_entry_fills_the_addresses_it_omits() {
        let cfg: BscNodeConfig = serde_json::from_str(
            r#"{ "bts_peers": [{ "abis_addr": "10.0.0.2:5604" }, { "abis_addr": "10.0.0.3:5604" }] }"#,
        )
        .expect("deserialize bsc config");
        assert_eq!(cfg.bts_peers.len(), 2);
        assert_eq!(cfg.bts_peers[1].abis_addr, "10.0.0.3:5604".parse().unwrap());
        assert_eq!(cfg.bts_peers[1].oam_endpoint, DEFAULT_BTS_OAM_ENDPOINT);
    }

    #[test]
    fn two_peers_may_not_share_an_oam_endpoint_or_a_bearer_socket() {
        let mut cfg = BscNodeConfig::default();
        cfg.bts_peers = vec![BtsPeerConfig::default(), BtsPeerConfig::default()];
        let error = cfg
            .validate()
            .expect_err("both peers default to one address");
        assert!(error.to_string().contains("oam_endpoint"), "{error}");

        cfg.bts_peers[1].oam_endpoint = "http://127.0.0.1:17124".to_string();
        let error = cfg
            .validate()
            .expect_err("both peers still bind one bearer socket");
        assert!(error.to_string().contains("bearer_bind_addr"), "{error}");

        cfg.bts_peers[1].bearer_bind_addr = "127.0.0.1:17122".parse().unwrap();
        cfg.validate().expect("distinct peers validate");
    }

    #[test]
    fn shipped_bsc_config_admits_rc2() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/bsc.json");
        let cfg: BscNodeConfig =
            serde_json::from_slice(&std::fs::read(path).expect("read config/bsc.json"))
                .expect("parse config/bsc.json");
        assert!(cfg.traffic_assignment.supported_for_rcs.contains(&2));
        assert!(cfg.traffic_assignment.supported_rev_rcs.contains(&2));
        validate_traffic_assignment(&cfg.traffic_assignment).expect("valid traffic policy");
    }

    #[test]
    fn shipped_one_radio_profile_lists_three_cells() {
        let config_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
        let dir = std::env::temp_dir().join(format!("bsc-one-radio-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("one-radio")).expect("create config dir");
        for file in ["bsc.json", "one-radio/bsc.json"] {
            std::fs::copy(config_dir.join(file), dir.join(file)).expect("copy config");
        }
        let profile_path = cdma_common::config_load::resolve_profile_path(&dir, "bsc", "one-radio")
            .expect("valid profile");
        let cfg =
            BscNodeConfig::load_from_path_with_profile(&dir.join("bsc.json"), Some(&profile_path))
                .expect("load one-radio profile");
        let ids: Vec<_> = cfg.bts_peers.iter().map(|peer| peer.id.clone()).collect();
        assert_eq!(
            ids,
            [Some("cell-1"), Some("cell-2"), Some("cell-3")].map(|id| id.map(String::from))
        );
        let zones: Vec<_> = cfg.bts_peers.iter().map(|peer| peer.reg_zone).collect();
        assert_eq!(zones, [Some(0), Some(1), Some(2)]);
        assert_eq!(cfg.total_zones, Some(1));
        assert!(
            cfg.traffic_assignment.supported_for_rcs.contains(&2),
            "base settings are kept"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn management_default_is_no_mtls() {
        let cfg = ManagementConfig {
            grpc_listen_addr: "127.0.0.1:17016".parse().unwrap(),
            mtls: None,
            iq_capture_dir: "capture-iq-wav".into(),
        };
        assert!(cfg.mtls.is_none());
    }
}
