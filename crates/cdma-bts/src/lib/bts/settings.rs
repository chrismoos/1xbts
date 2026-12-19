//! BTS runtime and PHY channel settings.
//!
//! In-memory settings the TX synth and RX path operate on: per-channel PHY
//! configuration (pilot/sync/paging/overhead, downlink/uplink), interleaver and
//! spreading parameters, and `RxSettings`. Distinct from the operator-facing
//! `BtsNodeConfig` in `super::config`, which is the `config/bts.json` node
//! configuration loaded and resolved into these runtime settings.

use std::{
    collections::HashMap, path::PathBuf, sync::Arc, sync::Mutex as StdMutex, sync::mpsc as std_mpsc,
};

use cdma_abis::udp_bearer::UdpBearerDatagram;
use cdma_common::band_class::BandClass;
use cdma_common::error::Error;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

use super::handle::{HrpdTrafficRxQueue, TrafficChannelPool};
use super::handle::{RxMetrics, TrafficRxPool, TrafficRxRemovals};
use super::{BtsPowerControlRegistry, TxRxAnchor};

use crate::{
    lac::paging_messages::{
        AccessParametersMessage, AlternativeHrpdNeighborRecord,
        AlternativeHrpdNeighborSubnetColorCode, AlternativeHrpdRadioInterface,
        AlternativeTechnologiesInformationMessage, AlternativeTechnologyRadioInterfaceRecord,
        CdmaChannelListMessage, ExtendedNeighborListMessage, ExtendedSystemParametersDefaults,
        ExtendedSystemParametersMessage, GeneralPageMessage, NeighborListMessage, OrderMessage,
        PagingChannelMessage, PagingMessageDefaults, PagingMessageKind, SystemParametersMessage,
    },
    phy::coding::block_interleaver::{InterleaverParams, SR1_PARAMS_128, SR1_PARAMS_384},
};

use super::evdo::Evdo1xAdvertisement;

use cdma_common::consts::SR1_CHIP_RATE_HZ;
const SR1_SHORT_CODE_LENGTH_CHIPS: usize = 32_768;
const SR1_WALSH_LENGTH: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpreadingRate {
    Sr1,
    Sr3,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct InterleaverSettings {
    pub block_size: usize,
    pub m: usize,
    pub j: usize,
}

impl Default for InterleaverSettings {
    fn default() -> Self {
        let p = SR1_PARAMS_128;
        Self {
            block_size: p.block_size,
            m: p.m,
            j: p.j,
        }
    }
}

impl InterleaverSettings {
    pub(crate) fn as_params(&self) -> InterleaverParams {
        InterleaverParams {
            block_size: self.block_size,
            m: self.m,
            j: self.j,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PilotChannelSettings {
    pub walsh_code: usize,
    /// Share of total forward power carried by the pilot.
    pub power_fraction: f32,
}

impl Default for PilotChannelSettings {
    fn default() -> Self {
        Self {
            walsh_code: 0,
            power_fraction: PILOT_POWER_FRACTION,
        }
    }
}

/// C.S0010-C Table 6.5.2-1 test-model power fractions.
pub const PILOT_POWER_FRACTION: f32 = 0.2000;
/// Rounding slack for the four-decimal table values, which sum to 1.0000.
const POWER_FRACTION_SUM_TOLERANCE: f32 = 1e-3;
pub const SYNC_POWER_FRACTION: f32 = 0.0471;
pub const PAGING_POWER_FRACTION: f32 = 0.1882;
/// One traffic channel never takes more than the pilot's share.
pub const TRAFFIC_MAX_CHANNEL_POWER_FRACTION: f32 = PILOT_POWER_FRACTION;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncChannelSettings {
    pub walsh_code: usize,
    pub walsh_repetition: usize,
    pub data_rate_bps: usize,
    pub symbol_repeat: usize,
    pub interleaver: InterleaverSettings,
    /// Share of total forward power carried by the sync channel.
    pub power_fraction: f32,
    /// Bits per sync channel frame. `None` → derive from `data_rate_bps`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub availability_max_size_bits: Option<usize>,
}

impl SyncChannelSettings {
    /// Bits in one 26.667 ms sync channel frame.
    pub fn availability_bits(&self) -> usize {
        self.availability_max_size_bits
            .unwrap_or(self.data_rate_bps * 2 / SYNC_FRAMES_PER_TWO_SECONDS)
    }
}

impl Default for SyncChannelSettings {
    fn default() -> Self {
        let p = SR1_PARAMS_128;
        Self {
            walsh_code: 32,
            walsh_repetition: 4,
            data_rate_bps: 1200,
            symbol_repeat: 2,
            interleaver: InterleaverSettings {
                block_size: p.block_size,
                m: p.m,
                j: p.j,
            },
            power_fraction: SYNC_POWER_FRACTION,
            availability_max_size_bits: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PagingChannelSettings {
    pub walsh_code: usize,
    pub paging_channel_number: u8,
    pub data_rate_bps: usize,
    pub interleaver: InterleaverSettings,
    /// Share of total forward power carried by the paging channel.
    pub power_fraction: f32,
    /// Bits per paging channel half-frame. `None` → derive from
    /// `data_rate_bps`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub availability_max_size_bits: Option<usize>,
    pub bypass_long_code: bool,
    pub force_zero_payload_bits: bool,
    pub message_defaults: PagingMessageDefaults,
}

impl Default for PagingChannelSettings {
    fn default() -> Self {
        let p = SR1_PARAMS_384;
        Self {
            walsh_code: 1,
            paging_channel_number: 1,
            data_rate_bps: 9600,
            interleaver: InterleaverSettings {
                block_size: p.block_size,
                m: p.m,
                j: p.j,
            },
            power_fraction: PAGING_POWER_FRACTION,
            availability_max_size_bits: None,
            bypass_long_code: false,
            force_zero_payload_bits: false,
            message_defaults: PagingMessageDefaults::default(),
        }
    }
}

impl PagingChannelSettings {
    /// Bits in one 10 ms paging channel half-frame at `data_rate_bps`.
    pub fn half_frame_bits(&self) -> usize {
        self.data_rate_bps / PAGING_HALF_FRAMES_PER_SECOND
    }

    pub fn availability_bits(&self) -> usize {
        self.availability_max_size_bits
            .unwrap_or_else(|| self.half_frame_bits())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TrafficPowerSettings {
    /// Share of total forward power for all traffic channels together. When
    /// unset, traffic takes the power the other channels leave, with the
    /// Quick Paging Channel counted with every indicator on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub power_fraction: Option<f32>,
    /// Upper bound on any single traffic channel's share of total power.
    pub max_channel_power_fraction: f32,
}

impl Default for TrafficPowerSettings {
    fn default() -> Self {
        Self {
            power_fraction: None,
            max_channel_power_fraction: TRAFFIC_MAX_CHANNEL_POWER_FRACTION,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DownlinkSettings {
    pub pilot: PilotChannelSettings,
    pub sync: SyncChannelSettings,
    pub paging: PagingChannelSettings,
    pub traffic: TrafficPowerSettings,
    pub quick_paging: QuickPagingChannelSettings,
}

/// Quick Paging Channel 1 (C.S0002-E 3.1.3.6). The Extended System
/// Parameters Message QPCH fields are derived from this block.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuickPagingChannelSettings {
    pub enabled: bool,
    /// Paging indicator rate, 4800 or 9600.
    pub indicator_rate_bps: u32,
    /// Paging indicator level relative to the pilot, -5 to 2 dB.
    pub power_level_page_db: i8,
    /// Sets the configuration change indicators after an overhead change.
    pub config_change_indicators: bool,
    /// Configuration change indicator level relative to the pilot, -5 to 2 dB.
    pub power_level_config_db: i8,
}

/// Lowest QPCH_POWER_LEVEL in dB. The ESPM field is the level minus this
/// value (C.S0005-E 3.7.2.3.2.13).
pub const QPCH_POWER_LEVEL_MIN_DB: i8 = -5;
pub const QPCH_POWER_LEVEL_MAX_DB: i8 = 2;
/// Quick Paging Channel 1 uses Walsh code 80 of length 128 (C.S0002-E
/// 3.1.3.1.15), which occupies code 16 of length 64.
pub const QPCH_WALSH_CODE_128: usize = 80;
pub const QPCH_WALSH_CODE_64: u8 = 16;
/// The QPCH is first defined in P_REV 6 (C.S0005-E 1.1).
const QPCH_MIN_P_REV: u8 = 6;

impl Default for QuickPagingChannelSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            indicator_rate_bps: 4800,
            power_level_page_db: -3,
            config_change_indicators: false,
            power_level_config_db: -3,
        }
    }
}

impl QuickPagingChannelSettings {
    pub fn indicator_rate(&self) -> Option<cdma_common::paging::QpchIndicatorRate> {
        cdma_common::paging::QpchIndicatorRate::from_bps(self.indicator_rate_bps)
    }

    /// Amplitude of an ON indicator relative to the pilot amplitude.
    pub fn amplitude(level_db: i8) -> f32 {
        10f32.powf(f32::from(level_db) / 20.0)
    }

    /// Power of the channel with every indicator ON, as a share of total power.
    pub fn all_on_power_fraction(&self, pilot_power_fraction: f32) -> f32 {
        if !self.enabled {
            return 0.0;
        }
        let page = Self::amplitude(self.power_level_page_db).powi(2);
        let config = Self::amplitude(self.power_level_config_db).powi(2);
        pilot_power_fraction * page.max(config)
    }

    /// Checks the P_REV the cell broadcasts against the QPCH.
    pub fn validate_p_rev(&self, p_rev: u8) -> Result<(), Error> {
        if self.enabled && p_rev < QPCH_MIN_P_REV {
            return Err(format!(
                "downlink.quick_paging needs overhead.p_rev {QPCH_MIN_P_REV} or higher"
            )
            .into());
        }
        Ok(())
    }

    fn validate(&self, espm_scheduled: bool) -> Result<(), Error> {
        if !self.enabled {
            return Ok(());
        }
        if self.indicator_rate().is_none() {
            return Err("downlink.quick_paging.indicator_rate_bps must be 4800 or 9600".into());
        }
        for (name, level) in [
            ("power_level_page_db", self.power_level_page_db),
            ("power_level_config_db", self.power_level_config_db),
        ] {
            if !(QPCH_POWER_LEVEL_MIN_DB..=QPCH_POWER_LEVEL_MAX_DB).contains(&level) {
                return Err(format!(
                    "downlink.quick_paging.{name} must be between {QPCH_POWER_LEVEL_MIN_DB} and {QPCH_POWER_LEVEL_MAX_DB} dB"
                )
                .into());
            }
        }
        if !espm_scheduled {
            return Err(
                "downlink.quick_paging needs the Extended System Parameters Message in the paging schedule"
                    .into(),
            );
        }
        Ok(())
    }

    /// Writes the QPCH fields of the Extended System Parameters Message.
    pub fn apply_to_espm(&self, espm: &mut ExtendedSystemParametersDefaults) {
        espm.qpch_supported = self.enabled;
        if !self.enabled {
            return;
        }
        espm.num_qpch = 1;
        espm.qpch_rate = self
            .indicator_rate()
            .map_or(0, |rate| rate.qpch_rate_field());
        espm.qpch_power_level_page = (self.power_level_page_db - QPCH_POWER_LEVEL_MIN_DB) as u8;
        espm.qpch_cci_supported = self.config_change_indicators;
        espm.qpch_power_level_config = (self.power_level_config_db - QPCH_POWER_LEVEL_MIN_DB) as u8;
    }

    /// The block the deprecated ESPM `qpch_*` keys describe, when they enable
    /// the QPCH.
    pub fn from_legacy_espm(espm: &ExtendedSystemParametersDefaults) -> Option<Self> {
        espm.qpch_supported.then(|| Self {
            enabled: true,
            indicator_rate_bps: match espm.qpch_rate {
                1 => 9600,
                _ => 4800,
            },
            power_level_page_db: cdma_common::paging::qpch_power_level_db(
                espm.qpch_power_level_page,
            ),
            config_change_indicators: espm.qpch_cci_supported,
            power_level_config_db: cdma_common::paging::qpch_power_level_db(
                espm.qpch_power_level_config,
            ),
        })
    }
}

impl DownlinkSettings {
    /// Applies the `quick_paging` block to the ESPM fields. When the block is
    /// disabled and the deprecated ESPM `qpch_*` keys enable the QPCH, the
    /// block is built from them. Returns true in that case.
    pub fn resolve_quick_paging(&mut self) -> bool {
        let espm = &mut self.paging.message_defaults.extended_system_parameters;
        let legacy = !self.quick_paging.enabled
            && match QuickPagingChannelSettings::from_legacy_espm(espm) {
                Some(settings) => {
                    self.quick_paging = settings;
                    true
                }
                None => false,
            };
        self.quick_paging.apply_to_espm(espm);
        legacy
    }

    /// Total power fraction committed to the configured channel types. The
    /// composite RMS level relative to full scale is the square root of this
    /// times `tx_digital_backoff`.
    pub fn total_power_fraction(&self) -> f32 {
        self.overhead_power_fraction() + self.traffic_power_fraction()
    }

    /// Power fraction of the pilot, sync, paging and Quick Paging channels,
    /// with every quick paging indicator on.
    pub fn overhead_power_fraction(&self) -> f32 {
        self.pilot.power_fraction
            + self.sync.power_fraction
            + self.paging.power_fraction
            + self
                .quick_paging
                .all_on_power_fraction(self.pilot.power_fraction)
    }

    /// The configured traffic power fraction, or the power the overhead
    /// channels leave when it is unset.
    pub fn traffic_power_fraction(&self) -> f32 {
        self.traffic
            .power_fraction
            .unwrap_or_else(|| (1.0 - self.overhead_power_fraction()).max(0.0))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct UplinkSettings {
    pub access_channels_per_paging_channel: usize,
    pub access_channel_numbers: Vec<u8>,
    pub access_channel_rate_bps: usize,
    pub access_frame_ms: usize,
    pub require_r_csch_f_csch_arq_ack: bool,
    pub arq_ack_timeout_ms: usize,
    /// Thread pool size for parallel reverse-access finger feeding.
    /// Falls back to `global_finger_pool_size` when not set (0).
    pub reverse_access_finger_pool_size: usize,
    /// Default thread pool size for finger feeding on all other channels
    /// (reverse traffic, etc.).
    pub global_finger_pool_size: usize,
}

impl Default for UplinkSettings {
    fn default() -> Self {
        Self {
            access_channels_per_paging_channel: 1,
            access_channel_numbers: vec![0],
            access_channel_rate_bps: 4800,
            access_frame_ms: 20,
            require_r_csch_f_csch_arq_ack: true,
            arq_ack_timeout_ms: 400,
            reverse_access_finger_pool_size: 8,
            global_finger_pool_size: 1,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct OverheadSettings {
    pub fragment_availability_interval_chips: usize,
    pub sync_superframe_interval_chips: usize,
    pub t1b_ms: usize,
    /// System AUTH_MODE from the serving overhead state.
    pub auth_mode: u8,
    /// Serving P_REV_IN_USE used to interpret conditionally-present reverse
    /// access-channel fields.
    pub p_rev_in_use: u8,
    pub require_spm: bool,
    pub require_apm: bool,
    pub require_cclm: bool,
    pub require_espm: bool,
}

impl Default for OverheadSettings {
    fn default() -> Self {
        Self {
            fragment_availability_interval_chips: 32_768,
            sync_superframe_interval_chips: 98_304,
            t1b_ms: 640,
            auth_mode: 0,
            p_rev_in_use: 11,
            require_spm: true,
            require_apm: true,
            require_cclm: true,
            require_espm: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RealtimeSettings {
    /// Request real-time scheduling for radio and baseband threads.
    pub enabled: bool,
    /// Linux SCHED_FIFO priority for the TX thread.
    pub tx_priority: i32,
    /// Linux SCHED_FIFO priority for the RX thread.
    pub rx_priority: i32,
    /// Linux SCHED_FIFO priority used while radio drivers create workers.
    pub driver_priority: i32,
    /// Optional Linux CPU index for the TX thread.
    pub tx_cpu: Option<usize>,
    /// Optional Linux CPU index for the RX thread.
    pub rx_cpu: Option<usize>,
    /// Optional Linux CPU index inherited by radio-driver workers.
    pub driver_cpu: Option<usize>,
}

impl Default for RealtimeSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            tx_priority: 80,
            rx_priority: 75,
            driver_priority: 70,
            tx_cpu: None,
            rx_cpu: None,
            driver_cpu: None,
        }
    }
}

impl RealtimeSettings {
    fn validate(&self) -> Result<(), Error> {
        if self.enabled {
            for (name, priority) in [
                ("tx_priority", self.tx_priority),
                ("rx_priority", self.rx_priority),
                ("driver_priority", self.driver_priority),
            ] {
                if !(1..=99).contains(&priority) {
                    return Err(format!("runtime.realtime.{name} must be in 1..=99").into());
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BtsRuntimeSettings {
    pub spreading_rate: SpreadingRate,
    pub orthogonal_code_length: usize,
    pub chip_rate_hz: usize,
    #[serde(skip)]
    pub tx_sample_rate_hz: usize,
    #[serde(skip)]
    pub tx_bandwidth_hz: usize,
    /// TX-frequency override; `None` → derive from `BtsNodeConfig.channel`.
    #[serde(default)]
    pub tx_freq_hz_override: Option<usize>,
    /// Hardware TX LO offset in Hz. The SDR is tuned to
    /// `<resolved_tx_center_hz> + tx_lo_offset_hz`, and the baseband is
    /// digitally rotated by the negative offset so the on-air carrier
    /// remains centered at the resolved TX frequency.
    pub tx_lo_offset_hz: i64,
    pub tx_digital_backoff: f32,
    /// Logical synthesis step in chip-rate samples. The BTS evaluates paging,
    /// sync, and traffic timing at this granularity.
    pub block_size_chips: usize,
    /// Number of chip-rate samples to coalesce into one SDR write. Must be a
    /// positive multiple of `block_size_chips`.
    pub tx_batch_chips: usize,
    pub short_code_length_chips: usize,
    pub downlink: DownlinkSettings,
    pub uplink: UplinkSettings,
    pub overhead: OverheadSettings,
    /// Maximum TX lookahead in milliseconds.  The TX loop will sleep at
    /// paging-frame boundaries when it is more than this far ahead of the
    /// hardware playout clock.  This ensures FPch content decisions are
    /// made close to real-time so that BSC-enqueued PDUs are picked up
    /// promptly.  Set to 0 to disable the cap (old behaviour).
    pub max_tx_lookahead_ms: u32,
    pub realtime: RealtimeSettings,
}

impl Default for BtsRuntimeSettings {
    fn default() -> Self {
        Self {
            spreading_rate: SpreadingRate::Sr1,
            orthogonal_code_length: SR1_WALSH_LENGTH,
            chip_rate_hz: SR1_CHIP_RATE_HZ as usize,
            tx_sample_rate_hz: SR1_CHIP_RATE_HZ as usize * 4,
            tx_bandwidth_hz: 1_500_000,
            tx_freq_hz_override: None,
            tx_lo_offset_hz: 0,
            tx_digital_backoff: 0.15,
            block_size_chips: 64,
            tx_batch_chips: 3_072,
            short_code_length_chips: SR1_SHORT_CODE_LENGTH_CHIPS,
            downlink: DownlinkSettings::default(),
            uplink: UplinkSettings::default(),
            overhead: OverheadSettings::default(),
            max_tx_lookahead_ms: 5,
            realtime: RealtimeSettings::default(),
        }
    }
}

impl BtsRuntimeSettings {
    pub fn validate(&self) -> Result<(), Error> {
        self.realtime.validate()?;
        if self.spreading_rate != SpreadingRate::Sr1 {
            return Err("only spreading_rate=sr1 is currently implemented".into());
        }
        if self.orthogonal_code_length != SR1_WALSH_LENGTH {
            return Err("only orthogonal_code_length=64 is currently implemented".into());
        }
        if self.chip_rate_hz != SR1_CHIP_RATE_HZ as usize {
            return Err("only chip_rate_hz=1228800 is currently implemented".into());
        }
        if self.short_code_length_chips != SR1_SHORT_CODE_LENGTH_CHIPS {
            return Err("only short_code_length_chips=32768 is currently implemented".into());
        }
        if self.tx_lo_offset_hz.unsigned_abs() as usize >= self.tx_sample_rate_hz / 2 {
            return Err(
                "tx_lo_offset_hz magnitude must be less than half the TX sample rate".into(),
            );
        }
        if self.block_size_chips == 0 || self.chip_rate_hz % self.block_size_chips != 0 {
            return Err("block_size_chips must be > 0 and divide chip_rate_hz".into());
        }
        if self.tx_batch_chips == 0 || self.tx_batch_chips % self.block_size_chips != 0 {
            return Err(
                "tx_batch_chips must be > 0 and an integer multiple of block_size_chips".into(),
            );
        }
        if self.chip_rate_hz % 50 != 0 {
            return Err(
                "chip_rate_hz must support exact 20ms boundaries (chip_rate_hz % 50 == 0)".into(),
            );
        }
        if (self.chip_rate_hz / 50) % self.block_size_chips != 0 {
            return Err("20ms paging frame interval must be divisible by block_size_chips".into());
        }
        if self.overhead.fragment_availability_interval_chips == 0
            || self.overhead.fragment_availability_interval_chips % self.block_size_chips != 0
        {
            return Err(
                "overhead.fragment_availability_interval_chips must be > 0 and divisible by block_size_chips".into(),
            );
        }
        if self.overhead.auth_mode > 3 {
            return Err("overhead.auth_mode must be in 0..=3".into());
        }
        if self.overhead.sync_superframe_interval_chips
            != self.overhead.fragment_availability_interval_chips * 3
        {
            return Err(
                "overhead.sync_superframe_interval_chips must equal 3 * overhead.fragment_availability_interval_chips".into(),
            );
        }
        if self.downlink.sync.symbol_repeat == 0 {
            return Err("downlink.sync.symbol_repeat must be > 0".into());
        }
        if self.downlink.sync.walsh_repetition == 0 {
            return Err("downlink.sync.walsh_repetition must be > 0".into());
        }
        if self.downlink.sync.availability_bits() == 0 {
            return Err("downlink.sync.availability_max_size_bits must be > 0".into());
        }
        if self.downlink.paging.paging_channel_number == 0
            || self.downlink.paging.paging_channel_number > 7
        {
            return Err("downlink.paging.paging_channel_number must be in 1..=7".into());
        }
        let paging_rate = self.downlink.paging.data_rate_bps;
        if paging_rate != 9600 && paging_rate != 4800 {
            return Err("downlink.paging.data_rate_bps must be 9600 or 4800".into());
        }
        let half_frame_bits = self.downlink.paging.half_frame_bits();
        if self.downlink.paging.availability_bits() != half_frame_bits {
            return Err(format!(
                "for downlink.paging.data_rate_bps={paging_rate}, availability_max_size_bits must be {half_frame_bits} (one half-frame with SCI)"
            )
            .into());
        }
        if self.downlink.pilot.walsh_code >= self.orthogonal_code_length {
            return Err("downlink.pilot.walsh_code is out of range".into());
        }
        if self.downlink.sync.walsh_code >= self.orthogonal_code_length {
            return Err("downlink.sync.walsh_code is out of range".into());
        }
        if self.downlink.paging.walsh_code >= self.orthogonal_code_length {
            return Err("downlink.paging.walsh_code is out of range".into());
        }
        if self.tx_digital_backoff <= 0.0 || self.tx_digital_backoff > 1.0 {
            return Err("tx_digital_backoff must be in (0, 1]".into());
        }
        let d = &self.downlink;
        if d.pilot.power_fraction < 0.0
            || d.sync.power_fraction < 0.0
            || d.paging.power_fraction < 0.0
            || d.traffic
                .power_fraction
                .is_some_and(|fraction| fraction < 0.0)
            || d.traffic.max_channel_power_fraction < 0.0
        {
            return Err("downlink power fractions must be non-negative".into());
        }
        if d.pilot.power_fraction <= 0.0 {
            return Err("downlink.pilot.power_fraction must be > 0".into());
        }
        let qpch_power = d.quick_paging.all_on_power_fraction(d.pilot.power_fraction);
        if d.traffic.power_fraction.is_none()
            && d.overhead_power_fraction() > 1.0 + POWER_FRACTION_SUM_TOLERANCE
        {
            return Err(format!(
                "pilot, sync, paging and Quick Paging power fractions sum to {:.4}, leaving no power for traffic. They must not exceed 1.0",
                d.overhead_power_fraction()
            )
            .into());
        }
        if qpch_power > 0.0 && d.total_power_fraction() > 1.0 + POWER_FRACTION_SUM_TOLERANCE {
            return Err(format!(
                "downlink power fractions sum to {:.4} with the Quick Paging Channel at {qpch_power:.4} when every indicator is on. Lower downlink.traffic.power_fraction by at least {:.4}, or remove it so traffic takes the remaining power",
                d.total_power_fraction(),
                d.total_power_fraction() - 1.0
            )
            .into());
        }
        if d.total_power_fraction() > 1.0 + POWER_FRACTION_SUM_TOLERANCE {
            return Err(format!(
                "downlink power fractions sum to {:.4}; they must not exceed 1.0",
                d.total_power_fraction()
            )
            .into());
        }
        d.quick_paging.validate(
            d.paging
                .message_defaults
                .schedule
                .contains(&PagingMessageKind::ExtendedSystemParameters),
        )?;
        self.downlink
            .paging
            .message_defaults
            .extended_system_parameters
            .validate()?;
        validate_extended_neighbor_list(
            &self.downlink.paging.message_defaults.extended_neighbor_list,
        )?;
        Ok(())
    }
}

fn validate_extended_neighbor_list(
    defaults: &cdma_common::lac::paging_messages::ExtendedNeighborListDefaults,
) -> Result<(), Error> {
    if !(1..=15).contains(&defaults.pilot_inc) {
        return Err("extended_neighbor_list.pilot_inc must be in 1..=15".into());
    }
    if defaults.neighbors.len() > 40 {
        return Err("extended_neighbor_list must not contain more than 40 neighbors".into());
    }
    for (index, neighbor) in defaults.neighbors.iter().enumerate() {
        if neighbor.nghbr_config > 0b011 {
            return Err(format!(
                "extended_neighbor_list.neighbors[{index}].nghbr_config must be in 0..=3"
            )
            .into());
        }
        if neighbor.nghbr_pn > 0x01ff {
            return Err(format!(
                "extended_neighbor_list.neighbors[{index}].nghbr_pn must fit in 9 bits"
            )
            .into());
        }
        if neighbor.search_priority > 0b11 {
            return Err(format!(
                "extended_neighbor_list.neighbors[{index}].search_priority must be in 0..=3"
            )
            .into());
        }
        match (neighbor.nghbr_band, neighbor.nghbr_freq) {
            (Some(band), Some(freq)) => {
                if band > 0x1f {
                    return Err(format!(
                        "extended_neighbor_list.neighbors[{index}].nghbr_band must fit in 5 bits"
                    )
                    .into());
                }
                if freq > 0x07ff {
                    return Err(format!(
                        "extended_neighbor_list.neighbors[{index}].nghbr_freq must fit in 11 bits"
                    )
                    .into());
                }
            }
            (None, None) => {}
            _ => {
                return Err(format!(
                    "extended_neighbor_list.neighbors[{index}] must provide both nghbr_band and nghbr_freq, or neither"
                )
                .into());
            }
        }
    }
    Ok(())
}

/// Resolve the Paging Channel overhead family and SPM indicators from the
/// actual serving band. C.S0005-E uses NLM only for BC0 and ENLM for other
/// band classes; BC1/BC4 additionally require BASE_CLASS=0001.
pub fn resolve_band_specific_paging(
    paging: &mut PagingChannelSettings,
    band_class: BandClass,
) -> Result<(), Error> {
    let defaults = &mut paging.message_defaults;
    defaults.system_parameters.base_class =
        u8::from(matches!(band_class, BandClass::Bc1 | BandClass::Bc4));

    let uses_extended_neighbors = band_class != BandClass::Bc0;
    defaults.system_parameters.ext_nghbr_lst = uses_extended_neighbors;

    let mut resolved = Vec::with_capacity(defaults.schedule.len() + 1);
    for kind in defaults.schedule.iter().copied() {
        let kind = match (uses_extended_neighbors, kind) {
            (true, PagingMessageKind::NeighborList) => PagingMessageKind::ExtendedNeighborList,
            (false, PagingMessageKind::ExtendedNeighborList) => PagingMessageKind::NeighborList,
            _ => kind,
        };
        if !resolved.contains(&kind) {
            resolved.push(kind);
        }
    }
    let required = if uses_extended_neighbors {
        PagingMessageKind::ExtendedNeighborList
    } else {
        PagingMessageKind::NeighborList
    };
    if !resolved.contains(&required) {
        resolved.push(required);
    }
    defaults.schedule = resolved;
    validate_extended_neighbor_list(&defaults.extended_neighbor_list)
}

const PAGING_HALF_FRAMES_PER_SECOND: usize = 100;
/// Sync channel frames are 26.667 ms, 75 every two seconds (C.S0002-E 3.1.3.4).
const SYNC_FRAMES_PER_TWO_SECONDS: usize = 75;
const MAX_GENERAL_NEIGHBORS: usize = 40;
const MAX_NGHBR_SRCH_MODE: u8 = 0b11;
const MAX_SRCH_WIN: u8 = 0x0f;
const MAX_ECCLM_FREQS: usize = 15;
const MAX_ECCLM_ADDITIONAL_BANDS: usize = 7;
const MAX_CDMA_CHANNEL: u16 = 0x07ff;

fn validate_general_neighbor_list(
    defaults: &cdma_common::lac::paging_messages::GeneralNeighborListDefaults,
) -> Result<(), Error> {
    if !(1..=15).contains(&defaults.pilot_inc) {
        return Err("general_neighbor_list.pilot_inc must be in 1..=15".into());
    }
    if defaults.nghbr_srch_mode > MAX_NGHBR_SRCH_MODE {
        return Err("general_neighbor_list.nghbr_srch_mode must be in 0..=3".into());
    }
    if defaults.neighbors.len() > MAX_GENERAL_NEIGHBORS {
        return Err(format!(
            "general_neighbor_list must not contain more than {MAX_GENERAL_NEIGHBORS} neighbors"
        )
        .into());
    }
    // NGHBR_SRCH_MODE '01' and '11' send SEARCH_PRIORITY, '10' and '11'
    // send SRCH_WIN_NGHBR (C.S0005-E 3.7.2.3.2.22).
    let wants_priority = defaults.nghbr_srch_mode & 0b01 != 0;
    let wants_window = defaults.nghbr_srch_mode & 0b10 != 0;
    for (index, n) in defaults.neighbors.iter().enumerate() {
        let field = |name: &str| format!("general_neighbor_list.neighbors[{index}].{name}");
        if n.nghbr_config > 0b011 {
            return Err(format!("{} must be in 0..=3", field("nghbr_config")).into());
        }
        if n.nghbr_pn > 0x01ff {
            return Err(format!("{} must fit in 9 bits", field("nghbr_pn")).into());
        }
        if n.search_priority.is_some() != wants_priority
            || n.search_priority.is_some_and(|p| p > 0b11)
        {
            return Err(format!(
                "{} must be in 0..=3 when nghbr_srch_mode is 1 or 3, and absent otherwise",
                field("search_priority")
            )
            .into());
        }
        if n.srch_win_nghbr.is_some() != wants_window
            || n.srch_win_nghbr.is_some_and(|w| w > MAX_SRCH_WIN)
        {
            return Err(format!(
                "{} must be in 0..=15 when nghbr_srch_mode is 2 or 3, and absent otherwise",
                field("srch_win_nghbr")
            )
            .into());
        }
        match (n.nghbr_band, n.nghbr_freq) {
            (Some(band), Some(freq)) if band <= 0x1f && freq <= MAX_CDMA_CHANNEL => {}
            (None, None) => {}
            _ => {
                return Err(format!(
                    "general_neighbor_list.neighbors[{index}] must provide a 5-bit nghbr_band and an 11-bit nghbr_freq, or neither"
                )
                .into());
            }
        }
    }
    Ok(())
}

/// Schedules the General Neighbor List and Extended CDMA Channel List
/// Messages when they have content. The NLM or ENLM and the CCLM stay
/// scheduled for mobiles that do not read the newer messages, so the CCLM
/// and the ECCLM must list the same serving-band channels.
pub fn resolve_neighbor_and_channel_lists(
    paging: &mut PagingChannelSettings,
    serving: &cdma_common::band_class::ChannelPlan,
) -> Result<(), Error> {
    let defaults = &mut paging.message_defaults;
    let gnlm_listed = defaults
        .schedule
        .contains(&PagingMessageKind::GeneralNeighborList);
    if gnlm_listed || !defaults.general_neighbor_list.neighbors.is_empty() {
        if defaults.general_neighbor_list.neighbors.is_empty() {
            return Err(
                "general_neighbor_list must list neighbors when it is in the schedule".into(),
            );
        }
        validate_general_neighbor_list(&defaults.general_neighbor_list)?;
        if !gnlm_listed {
            defaults
                .schedule
                .push(PagingMessageKind::GeneralNeighborList);
        }
    }

    let ecclm = &defaults.extended_cdma_channel_list;
    let ecclm_listed = defaults
        .schedule
        .contains(&PagingMessageKind::ExtendedCdmaChannelList);
    if !ecclm_listed && ecclm.channels.is_empty() && ecclm.additional_bands.is_empty() {
        return Ok(());
    }
    let serving_channels = |channels: &[u16]| -> Vec<u16> {
        let mut channels = if channels.is_empty() {
            vec![serving.cdma_channel]
        } else {
            channels.to_vec()
        };
        channels.sort_unstable();
        channels
    };
    if ecclm.channels.len() > MAX_ECCLM_FREQS
        || ecclm.channels.iter().any(|c| *c > MAX_CDMA_CHANNEL)
    {
        return Err(format!(
            "extended_cdma_channel_list.channels must list at most {MAX_ECCLM_FREQS} 11-bit channels"
        )
        .into());
    }
    if ecclm.additional_bands.len() > MAX_ECCLM_ADDITIONAL_BANDS {
        return Err(format!(
            "extended_cdma_channel_list.additional_bands must not exceed {MAX_ECCLM_ADDITIONAL_BANDS}"
        )
        .into());
    }
    for (index, band) in ecclm.additional_bands.iter().enumerate() {
        if band.band_class > 0x1f
            || band.band_class == serving.band_class.field_value()
            || band.channels.len() > MAX_ECCLM_FREQS
            || band.channels.iter().any(|c| *c > MAX_CDMA_CHANNEL)
        {
            return Err(format!(
                "extended_cdma_channel_list.additional_bands[{index}] must be another 5-bit band class with at most {MAX_ECCLM_FREQS} 11-bit channels"
            )
            .into());
        }
    }
    if serving_channels(&ecclm.channels) != serving_channels(&defaults.cdma_channel_list.channels) {
        return Err(
            "extended_cdma_channel_list.channels must match cdma_channel_list.channels".into(),
        );
    }
    if !ecclm_listed {
        defaults
            .schedule
            .push(PagingMessageKind::ExtendedCdmaChannelList);
    }
    if !defaults
        .schedule
        .contains(&PagingMessageKind::CdmaChannelList)
    {
        defaults.schedule.push(PagingMessageKind::CdmaChannelList);
    }
    Ok(())
}

/// Schedules both global redirection messages when global redirection is
/// enabled, and removes them otherwise. Mobiles below P_REV 6 follow the
/// GSRDM and the others the EGSRDM, so sending only one would leave part of
/// the population on the cell.
pub fn resolve_global_redirection(
    paging: &mut PagingChannelSettings,
    serving: &cdma_common::band_class::ChannelPlan,
) -> Result<(), Error> {
    use cdma_common::lac::paging_messages::{
        MAX_ACCESS_OVERLOAD_CLASS, MAX_ADDITIONAL_REDIRECTION_TARGETS,
    };
    let defaults = &mut paging.message_defaults;
    defaults.schedule.retain(|kind| {
        !matches!(
            kind,
            PagingMessageKind::GlobalServiceRedirection
                | PagingMessageKind::ExtendedGlobalServiceRedirection
        )
    });
    let redirection = &defaults.global_redirection;
    if !redirection.enabled {
        return Ok(());
    }
    if redirection.access_overload_classes.is_empty()
        || redirection
            .access_overload_classes
            .iter()
            .any(|class| *class > MAX_ACCESS_OVERLOAD_CLASS)
    {
        return Err(format!(
            "global_redirection.access_overload_classes must list classes in 0..={MAX_ACCESS_OVERLOAD_CLASS}"
        )
        .into());
    }
    if redirection.additional_targets.len() > MAX_ADDITIONAL_REDIRECTION_TARGETS {
        return Err(format!(
            "global_redirection.additional_targets must not exceed {MAX_ADDITIONAL_REDIRECTION_TARGETS}"
        )
        .into());
    }
    for target in std::iter::once(&redirection.target).chain(&redirection.additional_targets) {
        target
            .record()
            .to_parts()
            .map_err(|error| format!("global_redirection target: {error}"))?;
        if target.expected_sid > MAX_SID {
            return Err(format!("global_redirection expected_sid must be in 0..={MAX_SID}").into());
        }
        if target.band_class == serving.band_class.field_value()
            && target.channels.contains(&serving.cdma_channel)
        {
            return Err(
                "global_redirection must not redirect to the serving band class and channel".into(),
            );
        }
    }
    defaults
        .schedule
        .push(PagingMessageKind::GlobalServiceRedirection);
    defaults
        .schedule
        .push(PagingMessageKind::ExtendedGlobalServiceRedirection);
    Ok(())
}

/// SID is 15 bits.
const MAX_SID: u16 = 0x7fff;

pub use cdma_common::events::AccessChannelEvent;
use cdma_common::hrpd::air::{HrpdAccessIndication, HrpdTrafficEvent};

pub use cdma_common::metrics::{RxMeasurement, RxMeasurementKey};

/// Shared store of per-mobile access channel signal quality.
pub type RxMeasurementStore = Arc<StdMutex<HashMap<RxMeasurementKey, RxMeasurement>>>;

#[derive(Clone)]
pub struct RxSettings {
    pub sample_rate_hz: usize,
    pub rx_center_frequency_hz: Option<usize>,
    /// Internal mode-derived gate for all 1x reverse-link processing.
    pub one_x_enabled: bool,
    pub one_x_reverse_frequency_hz: Option<usize>,
    pub one_x_rx_shift_hz: i64,
    pub hrpd_reverse_frequency_hz: Option<usize>,
    pub hrpd_rx_shift_hz: Option<i64>,
    pub global_challenge: Arc<super::global_challenge::GlobalChallenge>,
    /// Serving P_REV_IN_USE for exact decode of reverse access-channel tails.
    pub p_rev_in_use: u8,
    pub capture_iq_wav: Option<PathBuf>,
    pub capture_seconds: Option<f64>,
    pub access_channel_number: u8,
    /// PAM_SZ broadcast in the Access Parameters Message.
    pub access_pam_sz: u8,
    pub paging_channel_number: u8,
    pub base_id: u16,
    pub pilot_pn: u16,
    pub chip_rate_hz: usize,
    pub absolute_chip_start: u64,
    pub hardware_start_time_ns: u64,
    pub tick_rate: u64,
    /// Optional channel for surfacing decoded access events to the BSC.
    pub access_event_tx: Option<mpsc::UnboundedSender<AccessChannelEvent>>,
    /// Optional channel for sending decoded HRPD access events to the AN.
    pub hrpd_access_event_tx: Option<mpsc::UnboundedSender<HrpdAccessIndication>>,
    /// Optional channel for sending decoded HRPD traffic events to the AN.
    pub hrpd_traffic_event_tx: Option<mpsc::UnboundedSender<HrpdTrafficEvent>>,
    /// HRPD Access Channel cycle used to derive the reverse access long-code mask.
    pub hrpd_access_cycle_number: u8,
    /// Least-significant 24 bits of the HRPD SectorID used in the reverse access long-code mask.
    pub hrpd_access_sector_id_lsb: u32,
    /// HRPD ColorCode used in QuickConfig and the reverse access long-code mask.
    pub hrpd_access_color_code: u8,
    /// AccessParameters `PreambleLength` (in frames) the reverse-access RX
    /// finger despreads the capsule at. Sourced from the broadcast
    /// AccessParameters, defaulting to the spec value.
    pub hrpd_access_preamble_frames: usize,
    /// Enables 19.2/38.4 kbps HRPD access capsule decode hypotheses. Mirrors
    /// the broadcast AccessParameters: set when the sector advertises an
    /// enhanced `SectorAccessMaxRate` above 9.6 kbps. Default false (Rev 0).
    pub hrpd_access_enhanced_rates: bool,
    /// Optional datagram sender for reverse traffic frames carried on the Abis UDP bearer.
    pub reverse_bearer_tx: Option<std_mpsc::Sender<UdpBearerDatagram>>,
    /// Optional channel for publishing RX pipeline metrics to the BtsHandle.
    pub rx_metrics_tx: Option<Arc<watch::Sender<RxMetrics>>>,
    /// Re-anchor the correlator's absolute sample origin on every block
    /// using the hardware timestamp, correcting for SDR overflow drift.
    pub reanchor_origin: bool,
    /// Shared pool of active reverse traffic channel receivers.
    /// The BSC populates this dynamically; the RX loop feeds IQ to each receiver.
    pub traffic_rx_pool: Option<TrafficRxPool>,
    /// Lock-free HRPD reverse traffic worker lifecycle command queue, drained
    /// by the RX loop to spawn and stop per-UATI workers.
    pub hrpd_traffic_rx_queue: Option<HrpdTrafficRxQueue>,
    /// Shared HRPD H-ARQ event bus between the forward scheduler (on the
    /// BTS synth thread) and the per-MAC reverse traffic RX workers.
    /// Optional; when `None`, the RX workers fall back to gated-mask ACK
    /// decoding and the scheduler runs the no-feedback `unknown_retx`
    /// fallback exclusively.
    pub hrpd_harq_bus: Option<std::sync::Arc<crate::bts::hrpd::HarqBus>>,
    /// Assignment-scoped HRPD reverse-packet outer-loop power control.
    pub hrpd_power_control: Option<crate::bts::hrpd::HrpdPowerControlRegistry>,
    /// Shared pool of active forward traffic channels, used by BTS-local
    /// reverse power control to schedule PCBs on the TX timeline.
    pub traffic_channels: Option<TrafficChannelPool>,
    /// BTS-local reverse power-control registry.
    pub power_control: Option<BtsPowerControlRegistry>,
    /// Shared list of Walsh codes whose traffic RX receivers should be removed.
    pub traffic_rx_removals: Option<TrafficRxRemovals>,
    /// Thread pool size for reverse-access finger feeding.
    pub reverse_access_finger_pool_size: usize,
    /// Default thread pool size for other channels (traffic, etc.).
    pub global_finger_pool_size: usize,
    /// Overhead MCC for IMSI class-0 forward address resolution.
    pub overhead_mcc: u16,
    /// Overhead IMSI_11_12 for IMSI class-0 forward address resolution.
    pub overhead_imsi_11_12: u8,
    /// TX-to-RX loop delay of the radio in nanoseconds. It is subtracted from each
    /// RX timestamp, so a received sample is labeled with the absolute sample it was
    /// transmitted at. The BTS sets it from the radio once the streams are open.
    pub rx_delay_ns: i64,
    /// Shared TX→RX timing anchor. When `Some`, the RX thread waits for TX to
    /// publish its (tick, chip) anchor before processing samples — until then it
    /// just drains to prevent overflow. `None` for the injected-RX test path.
    pub tx_rx_anchor: Option<Arc<TxRxAnchor>>,
    /// Optional channel for forwarding reverse-traffic ACK_SEQ to the BTS
    /// traffic LAC. Carries (walsh_code, ack_seq) pairs.
    pub traffic_ack_seq_tx: Option<mpsc::Sender<(u8, u8)>>,
    /// Shared store for access-channel signal quality measurements, read by BSC.
    pub rx_measurements: Option<RxMeasurementStore>,
}

pub use cdma_common::overhead::OverheadParameters;

fn build_evdo_atim(
    pilot_offset: usize,
    overhead: &OverheadParameters,
    evdo: Evdo1xAdvertisement,
) -> PagingChannelMessage {
    PagingChannelMessage::AlternativeTechnologiesInformation(
        AlternativeTechnologiesInformationMessage {
            pilot_pn: pilot_offset as u16,
            config_msg_seq: overhead.config_seq,
            radio_interfaces: vec![AlternativeTechnologyRadioInterfaceRecord::hrpd(
                &AlternativeHrpdRadioInterface {
                    subnet_color_code: Some(evdo.hrpd_color_code),
                    neighbors: vec![AlternativeHrpdNeighborRecord {
                        nghbr_pn: evdo.hrpd_pn,
                        freq_same_as_prev: false,
                        nghbr_band: Some(evdo.hrpd_band_class),
                        nghbr_freq: Some(evdo.hrpd_channel),
                        pn_association_ind: true,
                        data_association_ind: true,
                        subnet_color_code: AlternativeHrpdNeighborSubnetColorCode::SameAsCommon,
                    }],
                },
            )],
        },
    )
}

/// Build an overhead or GPM paging channel message from parameters.
pub fn build_scheduled_message(
    kind: PagingMessageKind,
    pilot_offset: usize,
    overhead: &OverheadParameters,
    paging: &PagingChannelSettings,
    evdo_advertisement: Option<Evdo1xAdvertisement>,
) -> PagingChannelMessage {
    match kind {
        PagingMessageKind::SystemParameters => {
            let defaults = &paging.message_defaults.system_parameters;
            let advertises_atim = evdo_advertisement.is_some();
            PagingChannelMessage::SystemParameters(SystemParametersMessage {
                pilot_pn: pilot_offset as u16,
                config_msg_seq: overhead.config_seq,
                sid: overhead.sid,
                nid: overhead.nid,
                reg_zone: overhead.reg_zone,
                total_zones: overhead.total_zones,
                zone_timer: overhead.zone_timer,
                mult_sids: defaults.mult_sids,
                mult_nids: defaults.mult_nids,
                base_id: overhead.base_id,
                base_class: defaults.base_class,
                page_chan: overhead.page_chan,
                max_slot_cycle_index: overhead.max_slot_cycle_index,
                home_reg: defaults.home_reg,
                for_sid_reg: defaults.for_sid_reg,
                for_nid_reg: defaults.for_nid_reg,
                power_up_reg: overhead.power_up_reg,
                power_down_reg: defaults.power_down_reg,
                parameter_reg: overhead.parameter_reg,
                reg_prd: defaults.reg_prd,
                base_lat: defaults.base_lat,
                base_long: defaults.base_long,
                reg_dist: defaults.reg_dist,
                srch_win_a: defaults.srch_win_a,
                srch_win_n: defaults.srch_win_n,
                srch_win_r: defaults.srch_win_r,
                nghbr_max_age: defaults.nghbr_max_age,
                pwr_rep_thresh: defaults.pwr_rep_thresh,
                pwr_rep_frames: defaults.pwr_rep_frames,
                pwr_thresh_enable: defaults.pwr_thresh_enable,
                pwr_period_enable: defaults.pwr_period_enable,
                pwr_rep_delay: defaults.pwr_rep_delay,
                rescan: defaults.rescan,
                t_add: defaults.t_add,
                t_drop: defaults.t_drop,
                t_comp: defaults.t_comp,
                t_tdrop: defaults.t_tdrop,
                ext_sys_parameter: defaults.ext_sys_parameter,
                ext_nghbr_lst: defaults.ext_nghbr_lst,
                gen_nghbr_lst: defaults.gen_nghbr_lst
                    || paging
                        .message_defaults
                        .schedule
                        .contains(&PagingMessageKind::GeneralNeighborList),
                global_redirect: paging.message_defaults.global_redirection.enabled,
                pri_nghbr_lst: defaults.pri_nghbr_lst,
                user_zone_id: defaults.user_zone_id,
                ext_global_redirect: paging.message_defaults.global_redirection.enabled,
                ext_chan_lst: paging
                    .message_defaults
                    .schedule
                    .contains(&PagingMessageKind::ExtendedCdmaChannelList),
                // SPM tail per C.S0005-E §3.7.2.3.2.1, mandatory at P_REV >= 6.
                t_tdrop_range_incl: false,
                t_tdrop_range: 0,
                neg_slot_cycle_index_sup: false,
                crrm_msg_ind: false,
                num_opt_msg_bits: if advertises_atim { 6 } else { 0 },
                ap_pilot_info: false,
                ap_idt: false,
                ap_id_text: false,
                gen_ovhd_inf_ind: false,
                fd_chan_lst_ind: false,
                atim_ind: advertises_atim,
                appim_period_index: 0,
                gen_ovhd_cycle_index: 0,
                atim_cycle_index: 0,
                add_loc_info_incl: false,
            })
        }
        PagingMessageKind::AccessParameters => {
            let defaults = &paging.message_defaults.access_parameters;
            PagingChannelMessage::AccessParameters(AccessParametersMessage {
                pilot_pn: pilot_offset as u16,
                acc_msg_seq: overhead.acc_config_seq,
                acc_chan: defaults.acc_chan,
                nom_pwr: defaults.nom_pwr,
                init_pwr: defaults.init_pwr,
                pwr_step: defaults.pwr_step,
                num_step: defaults.num_step,
                max_cap_sz: defaults.max_cap_sz,
                pam_sz: defaults.pam_sz,
                psist_0_9: defaults.psist_0_9,
                psist_10: defaults.psist_10,
                psist_11: defaults.psist_11,
                psist_12: defaults.psist_12,
                psist_13: defaults.psist_13,
                psist_14: defaults.psist_14,
                psist_15: defaults.psist_15,
                msg_psist: defaults.msg_psist,
                reg_psist: defaults.reg_psist,
                probe_pn_ran: defaults.probe_pn_ran,
                acc_tmo: defaults.acc_tmo,
                probe_bkoff: defaults.probe_bkoff,
                bkoff: defaults.bkoff,
                max_req_seq: defaults.max_req_seq,
                max_rsp_seq: defaults.max_rsp_seq,
                auth: defaults.auth,
                rand: defaults.rand,
                nom_pwr_ext: defaults.nom_pwr_ext,
                psist_emg_incl: defaults.psist_emg_incl,
                psist_emg: defaults.psist_emg,
                acct_incl: defaults.acct_incl,
                acct_incl_emg: defaults.acct_incl_emg,
                acct_aoc_bitmap_incl: defaults.acct_aoc_bitmap_incl,
                acct_so_records: defaults.acct_so_records.clone(),
                acct_so_grp_records: defaults.acct_so_grp_records.clone(),
            })
        }
        PagingMessageKind::NeighborList => {
            let defaults = &paging.message_defaults.neighbor_list;
            PagingChannelMessage::NeighborList(NeighborListMessage {
                pilot_pn: pilot_offset as u16,
                config_msg_seq: overhead.config_seq,
                pilot_inc: defaults.pilot_inc,
                neighbors: defaults.neighbors.clone(),
            })
        }
        PagingMessageKind::ExtendedNeighborList => {
            let defaults = &paging.message_defaults.extended_neighbor_list;
            PagingChannelMessage::ExtendedNeighborList(ExtendedNeighborListMessage {
                pilot_pn: pilot_offset as u16,
                config_msg_seq: overhead.config_seq,
                pilot_inc: defaults.pilot_inc,
                neighbors: defaults.neighbors.clone(),
            })
        }
        PagingMessageKind::CdmaChannelList => {
            let defaults = &paging.message_defaults.cdma_channel_list;
            // Default to the operating channel when no explicit list.
            let channels = if defaults.channels.is_empty() {
                vec![
                    overhead
                        .cdma_freq
                        .expect("cdma_freq resolved by BTS launcher"),
                ]
            } else {
                defaults.channels.clone()
            };
            PagingChannelMessage::CdmaChannelList(CdmaChannelListMessage {
                pilot_pn: pilot_offset as u16,
                config_msg_seq: overhead.config_seq,
                channels,
            })
        }
        PagingMessageKind::ExtendedSystemParameters => {
            let defaults = &paging.message_defaults.extended_system_parameters;
            PagingChannelMessage::ExtendedSystemParameters(ExtendedSystemParametersMessage {
                pilot_pn: pilot_offset as u16,
                config_msg_seq: overhead.config_seq,
                delete_for_tmsi: defaults.delete_for_tmsi,
                use_tmsi: defaults.use_tmsi,
                pref_msid_type: defaults.pref_msid_type,
                mcc: defaults.mcc,
                imsi_11_12: defaults.imsi_11_12,
                tmsi_zone: defaults.tmsi_zone.clone(),
                bcast_index: defaults.bcast_index,
                imsi_t_supported: defaults.imsi_t_supported,
                p_rev: overhead.p_rev,
                min_p_rev: overhead.min_p_rev,
                soft_slope: defaults.soft_slope,
                add_intercept: defaults.add_intercept,
                drop_intercept: defaults.drop_intercept,
                packet_zone_id: defaults.packet_zone_id,
                max_num_alt_so: defaults.max_num_alt_so,
                reselect_included: defaults.reselect_included,
                ec_thresh: defaults.ec_thresh,
                ec_io_thresh: defaults.ec_io_thresh,
                pilot_report: defaults.pilot_report,
                nghbr_set_entry_info: defaults.nghbr_set_entry_info,
                acc_ent_ho_order: defaults.acc_ent_ho_order,
                nghbr_set_access_info: defaults.nghbr_set_access_info,
                access_ho: defaults.access_ho,
                access_ho_msg_rsp: defaults.access_ho_msg_rsp,
                access_probe_ho: defaults.access_probe_ho,
                acc_ho_list_upd: defaults.acc_ho_list_upd,
                acc_probe_ho_other_msg: defaults.acc_probe_ho_other_msg,
                max_num_probe_ho: defaults.max_num_probe_ho,
                nghbr_set_size: defaults.nghbr_set_size,
                access_entry_ho: defaults.access_entry_ho.clone(),
                access_ho_allowed: defaults.access_ho_allowed.clone(),
                broadcast_gps_asst: defaults.broadcast_gps_asst,
                qpch_supported: defaults.qpch_supported,
                num_qpch: defaults.num_qpch,
                qpch_rate: defaults.qpch_rate,
                qpch_power_level_page: defaults.qpch_power_level_page,
                qpch_cci_supported: defaults.qpch_cci_supported,
                qpch_power_level_config: defaults.qpch_power_level_config,
                sdb_supported: defaults.sdb_supported,
                rlgain_traffic_pilot: defaults.rlgain_traffic_pilot,
                rev_pwr_cntl_delay_incl: defaults.rev_pwr_cntl_delay_incl,
                rev_pwr_cntl_delay: defaults.rev_pwr_cntl_delay,
                auto_msg_supported: defaults.auto_msg_supported,
                auto_msg_interval: defaults.auto_msg_interval,
                mob_qos: defaults.mob_qos,
                enc_supported: defaults.enc_supported,
                sig_encrypt_sup: defaults.sig_encrypt_sup,
                ui_encrypt_sup: defaults.ui_encrypt_sup,
                use_sync_id: defaults.use_sync_id,
                cs_supported: defaults.cs_supported,
                bcch_supported: defaults.bcch_supported,
                ms_init_pos_loc_sup_ind: defaults.ms_init_pos_loc_sup_ind,
                pilot_info_req_supported: defaults.pilot_info_req_supported,
                ext_pref_msid_type: defaults.ext_pref_msid_type,
                meid_reqd: defaults.meid_reqd,
            })
        }
        PagingMessageKind::GeneralPage => {
            let defaults = &paging.message_defaults.general_page;
            PagingChannelMessage::GeneralPage(GeneralPageMessage {
                config_msg_seq: overhead.config_seq,
                acc_msg_seq: overhead.acc_config_seq,
                class_0_done: defaults.class_0_done,
                class_1_done: defaults.class_1_done,
                tmsi_done: defaults.tmsi_done,
                ordered_tmsis: defaults.ordered_tmsis,
                broadcast_done: defaults.broadcast_done,
                reserved: defaults.reserved,
                add_pfield: defaults.add_pfield.clone(),
                page_records: defaults.page_records.clone(),
            })
        }
        PagingMessageKind::Order => {
            let defaults = &paging.message_defaults.order;
            PagingChannelMessage::Order(OrderMessage {
                order: defaults.order,
                ordq: defaults.ordq,
                order_specific_fields: Vec::new(),
            })
        }
        PagingMessageKind::AlternativeTechnologiesInformation => build_evdo_atim(
            pilot_offset,
            overhead,
            evdo_advertisement
                .expect("ATIM schedule entry requires a resolved EV-DO advertisement"),
        ),
        PagingMessageKind::GlobalServiceRedirection => {
            PagingChannelMessage::GlobalServiceRedirection(
                paging
                    .message_defaults
                    .global_redirection
                    .gsrdm(pilot_offset as u16, overhead.config_seq)
                    .expect("global redirection validated by resolve_global_redirection"),
            )
        }
        PagingMessageKind::ExtendedGlobalServiceRedirection => {
            PagingChannelMessage::ExtendedGlobalServiceRedirection(
                paging
                    .message_defaults
                    .global_redirection
                    .egsrdm(pilot_offset as u16, overhead.config_seq),
            )
        }
        PagingMessageKind::GeneralNeighborList => PagingChannelMessage::GeneralNeighborList(
            paging
                .message_defaults
                .general_neighbor_list
                .message(pilot_offset as u16, overhead.config_seq),
        ),
        PagingMessageKind::ExtendedCdmaChannelList => {
            PagingChannelMessage::ExtendedCdmaChannelList(
                paging.message_defaults.extended_cdma_channel_list.message(
                    pilot_offset as u16,
                    overhead.config_seq,
                    overhead
                        .band_class
                        .expect("band_class resolved by BTS launcher"),
                    overhead
                        .cdma_freq
                        .expect("cdma_freq resolved by BTS launcher"),
                ),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evdo_advertisement() -> Evdo1xAdvertisement {
        Evdo1xAdvertisement {
            hrpd_pn: 0,
            hrpd_band_class: 0,
            hrpd_channel: 425,
            hrpd_color_code: 26,
        }
    }

    #[test]
    fn realtime_priorities_must_be_valid_when_enabled() {
        let mut runtime = BtsRuntimeSettings::default();
        runtime.realtime.tx_priority = 0;
        assert!(runtime.validate().is_err());

        runtime.realtime.enabled = false;
        assert!(runtime.validate().is_ok());
    }

    #[test]
    fn bc1_resolves_required_extended_neighbor_overhead() {
        let mut paging = PagingChannelSettings::default();
        resolve_band_specific_paging(&mut paging, BandClass::Bc1).unwrap();

        let defaults = &paging.message_defaults;
        assert_eq!(defaults.system_parameters.base_class, 1);
        assert!(defaults.system_parameters.ext_nghbr_lst);
        assert!(
            defaults
                .schedule
                .contains(&PagingMessageKind::ExtendedNeighborList)
        );
        assert!(!defaults.schedule.contains(&PagingMessageKind::NeighborList));
    }

    #[test]
    fn bc0_resolves_legacy_neighbor_overhead() {
        let mut paging = PagingChannelSettings::default();
        paging
            .message_defaults
            .schedule
            .push(PagingMessageKind::ExtendedNeighborList);
        resolve_band_specific_paging(&mut paging, BandClass::Bc0).unwrap();

        let defaults = &paging.message_defaults;
        assert_eq!(defaults.system_parameters.base_class, 0);
        assert!(!defaults.system_parameters.ext_nghbr_lst);
        assert!(defaults.schedule.contains(&PagingMessageKind::NeighborList));
        assert!(
            !defaults
                .schedule
                .contains(&PagingMessageKind::ExtendedNeighborList)
        );
    }

    #[test]
    fn global_redirection_schedules_both_messages_and_sets_the_spm_bits() {
        use cdma_common::band_class::ChannelPlan;
        use cdma_common::bits::Bitstream;
        let serving = ChannelPlan {
            band_class: BandClass::Bc1,
            band_subclass: 0,
            cdma_channel: 50,
        };
        let mut paging = PagingChannelSettings::default();
        resolve_global_redirection(&mut paging, &serving).unwrap();
        assert!(
            !paging
                .message_defaults
                .schedule
                .contains(&PagingMessageKind::GlobalServiceRedirection)
        );
        let redirection = &mut paging.message_defaults.global_redirection;
        redirection.enabled = true;
        redirection.access_overload_classes = vec![0, 9];
        redirection.target.channels = vec![50];
        assert!(resolve_global_redirection(&mut paging, &serving).is_err());
        paging.message_defaults.global_redirection.target.channels = vec![75];
        resolve_global_redirection(&mut paging, &serving).unwrap();
        let schedule = &paging.message_defaults.schedule;
        assert!(schedule.contains(&PagingMessageKind::GlobalServiceRedirection));
        assert!(schedule.contains(&PagingMessageKind::ExtendedGlobalServiceRedirection));

        let overhead = OverheadParameters::default();
        let PagingChannelMessage::GlobalServiceRedirection(gsrdm) = build_scheduled_message(
            PagingMessageKind::GlobalServiceRedirection,
            7,
            &overhead,
            &paging,
            None,
        ) else {
            panic!("expected GSRDM");
        };
        assert_eq!(gsrdm.redirect_accolc, 0x8040);
        assert!(gsrdm.excl_p_rev_ms);
        let decoded = cdma_common::lac::paging_messages::GlobalServiceRedirectionMessage::from_sdu(
            &mut Bitstream::new_init(gsrdm.to_sdu().bits()),
        )
        .unwrap();
        assert_eq!(
            decoded.redirection_record().unwrap(),
            paging.message_defaults.global_redirection.target.record()
        );
        let PagingChannelMessage::SystemParameters(spm) = build_scheduled_message(
            PagingMessageKind::SystemParameters,
            7,
            &overhead,
            &paging,
            None,
        ) else {
            panic!("expected SPM");
        };
        assert!(spm.global_redirect && spm.ext_global_redirect);
    }

    #[test]
    fn general_neighbor_and_extended_channel_lists_are_scheduled_with_their_spm_bits() {
        use cdma_common::band_class::ChannelPlan;
        use cdma_common::bits::Bitstream;
        use cdma_common::lac::paging_messages::{
            ExtendedCdmaChannelListMessage, ExtendedChannelBandConfig, GeneralNeighborConfig,
            GeneralNeighborListMessage,
        };
        let serving = ChannelPlan {
            band_class: BandClass::Bc1,
            band_subclass: 0,
            cdma_channel: 50,
        };
        let mut paging = PagingChannelSettings::default();
        resolve_neighbor_and_channel_lists(&mut paging, &serving).unwrap();
        let schedule = &paging.message_defaults.schedule;
        assert!(!schedule.contains(&PagingMessageKind::GeneralNeighborList));
        assert!(!schedule.contains(&PagingMessageKind::ExtendedCdmaChannelList));

        let defaults = &mut paging.message_defaults;
        defaults.general_neighbor_list.nghbr_srch_mode = 0b11;
        defaults.general_neighbor_list.neighbors = vec![GeneralNeighborConfig {
            nghbr_config: 0,
            nghbr_pn: 108,
            search_priority: Some(2),
            srch_win_nghbr: None,
            nghbr_band: Some(0),
            nghbr_freq: Some(283),
        }];
        assert!(
            resolve_neighbor_and_channel_lists(&mut paging, &serving).is_err(),
            "mode 3 needs a search window"
        );
        paging.message_defaults.general_neighbor_list.neighbors[0].srch_win_nghbr = Some(8);
        paging.message_defaults.extended_cdma_channel_list.channels = vec![50, 75];
        assert!(
            resolve_neighbor_and_channel_lists(&mut paging, &serving).is_err(),
            "the CCLM lists only the serving channel"
        );
        paging.message_defaults.cdma_channel_list.channels = vec![75, 50];
        paging
            .message_defaults
            .extended_cdma_channel_list
            .additional_bands = vec![ExtendedChannelBandConfig {
            band_class: 0,
            channels: vec![283],
        }];
        resolve_neighbor_and_channel_lists(&mut paging, &serving).unwrap();
        let schedule = &paging.message_defaults.schedule;
        assert!(schedule.contains(&PagingMessageKind::GeneralNeighborList));
        assert!(schedule.contains(&PagingMessageKind::ExtendedCdmaChannelList));
        assert!(schedule.contains(&PagingMessageKind::CdmaChannelList));

        let overhead = OverheadParameters {
            band_class: Some(1),
            cdma_freq: Some(50),
            ..OverheadParameters::default()
        };
        let build = |kind| build_scheduled_message(kind, 7, &overhead, &paging, None);
        let PagingChannelMessage::GeneralNeighborList(gnlm) =
            build(PagingMessageKind::GeneralNeighborList)
        else {
            panic!("expected GNLM");
        };
        let decoded =
            GeneralNeighborListMessage::from_sdu(&mut Bitstream::new_init(gnlm.to_sdu().bits()))
                .unwrap();
        assert_eq!(decoded.neighbors[0].nghbr_pn, Some(108));
        assert_eq!(decoded.neighbors[0].srch_win_nghbr, Some(8));
        assert_eq!(decoded.neighbors[0].nghbr_freq, Some(283));
        let PagingChannelMessage::ExtendedCdmaChannelList(ecclm) =
            build(PagingMessageKind::ExtendedCdmaChannelList)
        else {
            panic!("expected ECCLM");
        };
        let decoded = ExtendedCdmaChannelListMessage::from_sdu(&mut Bitstream::new_init(
            ecclm.to_sdu().bits(),
        ))
        .unwrap();
        assert_eq!(decoded.cdma_band, 1);
        assert_eq!(decoded.cdma_freqs, vec![50, 75]);
        assert_eq!(
            decoded.additional_bands[0].frequencies[0].add_cdma_freq,
            283
        );
        let PagingChannelMessage::SystemParameters(spm) =
            build(PagingMessageKind::SystemParameters)
        else {
            panic!("expected SPM");
        };
        assert!(spm.gen_nghbr_lst && spm.ext_chan_lst);
    }

    #[test]
    fn empty_extended_neighbor_list_is_scheduled_and_decodable() {
        let mut paging = PagingChannelSettings::default();
        resolve_band_specific_paging(&mut paging, BandClass::Bc1).unwrap();
        let mut overhead = OverheadParameters::default();
        overhead.config_seq = 5;

        let message = build_scheduled_message(
            PagingMessageKind::ExtendedNeighborList,
            0,
            &overhead,
            &paging,
            None,
        );
        let mut sdu = message.to_sdu();
        let decoded = ExtendedNeighborListMessage::from_sdu(&mut sdu).unwrap();
        assert_eq!(decoded.pilot_pn, 0);
        assert_eq!(decoded.config_msg_seq, 5);
        assert_eq!(decoded.pilot_inc, 4);
        assert!(decoded.neighbors.is_empty());
    }

    #[test]
    fn extended_neighbor_list_validation_rejects_invalid_configuration() {
        let mut runtime = BtsRuntimeSettings::default();
        runtime
            .downlink
            .paging
            .message_defaults
            .extended_neighbor_list
            .pilot_inc = 0;
        assert!(runtime.validate().is_err());
    }

    #[test]
    fn system_parameters_sets_atim_indicator_when_evdo_is_advertised() {
        let mut overhead = OverheadParameters::default();
        overhead.config_seq = 5;
        let message = build_scheduled_message(
            PagingMessageKind::SystemParameters,
            0,
            &overhead,
            &PagingChannelSettings::default(),
            Some(evdo_advertisement()),
        );

        let PagingChannelMessage::SystemParameters(spm) = message else {
            panic!("expected SPM");
        };
        assert_eq!(spm.config_msg_seq, 5);
        assert_eq!(spm.num_opt_msg_bits, 6);
        assert!(!spm.ap_pilot_info);
        assert!(!spm.ap_idt);
        assert!(!spm.ap_id_text);
        assert!(!spm.gen_ovhd_inf_ind);
        assert!(!spm.fd_chan_lst_ind);
        assert!(spm.atim_ind);
        assert_eq!(spm.atim_cycle_index, 0);
    }

    #[test]
    fn evdo_atim_advertises_hrpd_frequency_pn_and_color_code() {
        let mut overhead = OverheadParameters::default();
        overhead.config_seq = 5;
        let message = build_scheduled_message(
            PagingMessageKind::AlternativeTechnologiesInformation,
            0,
            &overhead,
            &PagingChannelSettings::default(),
            Some(evdo_advertisement()),
        );

        let PagingChannelMessage::AlternativeTechnologiesInformation(atim) = message else {
            panic!("expected ATIM");
        };
        assert_eq!(atim.pilot_pn, 0);
        assert_eq!(atim.config_msg_seq, 5);
        assert_eq!(atim.radio_interfaces.len(), 1);
        let sdu = atim.to_sdu();
        assert_eq!(sdu.len(), 97);
        assert_eq!(
            sdu.to_packed_bytes(),
            vec![
                0x00, 0x0a, 0x24, 0x04, 0x0c, 0x68, 0x02, 0x30, 0x00, 0x06, 0xa7, 0x40, 0x00,
            ]
        );
        match &atim.radio_interfaces[0] {
            AlternativeTechnologyRadioInterfaceRecord::Hrpd { fields } => {
                assert_eq!(
                    fields,
                    &vec![0x18, 0xD0, 0x04, 0x60, 0x00, 0x0D, 0x4E, 0x80]
                );
            }
            _ => panic!("expected HRPD radio-interface record"),
        }

        let hrpd = atim.radio_interfaces[0]
            .hrpd_fields()
            .expect("ATIM HRPD radio-interface should decode")
            .expect("ATIM should contain HRPD fields");
        assert_eq!(hrpd.subnet_color_code, Some(26));
        assert_eq!(hrpd.neighbors.len(), 1);
        let neighbor = &hrpd.neighbors[0];
        assert_eq!(neighbor.nghbr_pn, 0);
        assert!(!neighbor.freq_same_as_prev);
        assert_eq!(neighbor.nghbr_band, Some(0));
        assert_eq!(neighbor.nghbr_freq, Some(425));
        assert!(neighbor.pn_association_ind);
        assert!(neighbor.data_association_ind);
        assert_eq!(
            neighbor.subnet_color_code,
            AlternativeHrpdNeighborSubnetColorCode::SameAsCommon
        );
    }

    #[test]
    fn downlink_power_fractions_default_to_the_test_model_and_sum_to_one() {
        let s = BtsRuntimeSettings::default();
        assert!((s.downlink.total_power_fraction() - 1.0).abs() < 1e-3);
        assert!((s.downlink.pilot.power_fraction - 0.2).abs() < 1e-6);
        s.validate().unwrap();
    }

    #[test]
    fn quick_paging_fills_the_espm_fields_and_counts_against_the_power_budget() {
        let mut s = BtsRuntimeSettings::default();
        s.downlink.quick_paging = QuickPagingChannelSettings {
            enabled: true,
            indicator_rate_bps: 9600,
            power_level_page_db: -3,
            config_change_indicators: true,
            power_level_config_db: 0,
        };
        assert!(!s.downlink.resolve_quick_paging());
        let espm = &s
            .downlink
            .paging
            .message_defaults
            .extended_system_parameters;
        assert!(espm.qpch_supported);
        assert_eq!(espm.num_qpch, 1);
        assert_eq!(espm.qpch_rate, 1);
        assert_eq!(espm.qpch_power_level_page, 2);
        assert!(espm.qpch_cci_supported);
        assert_eq!(espm.qpch_power_level_config, 5);
        s.validate().unwrap();
        assert!((s.downlink.total_power_fraction() - 1.0).abs() < 1e-3);
        assert!((s.downlink.traffic_power_fraction() - 0.3647).abs() < 1e-3);

        s.downlink.traffic.power_fraction = Some(0.5647);
        let error = s.validate().unwrap_err().to_string();
        assert!(error.contains("traffic.power_fraction"), "{error}");
        s.downlink.traffic.power_fraction = Some(0.3647);
        s.validate().unwrap();
        assert!(s.downlink.quick_paging.validate_p_rev(5).is_err());
        s.downlink.quick_paging.validate_p_rev(6).unwrap();
    }

    #[test]
    fn deprecated_espm_qpch_keys_enable_the_quick_paging_channel() {
        let mut s = BtsRuntimeSettings::default();
        let espm = &mut s
            .downlink
            .paging
            .message_defaults
            .extended_system_parameters;
        espm.qpch_supported = true;
        espm.qpch_rate = 0;
        espm.qpch_power_level_page = 3;
        assert!(s.downlink.resolve_quick_paging());
        assert!(s.downlink.quick_paging.enabled);
        assert_eq!(s.downlink.quick_paging.indicator_rate_bps, 4800);
        assert_eq!(s.downlink.quick_paging.power_level_page_db, -2);
    }

    #[test]
    fn quick_paging_rejects_rates_and_levels_out_of_range() {
        let mut s = BtsRuntimeSettings::default();
        s.downlink.quick_paging.enabled = true;
        s.downlink.quick_paging.indicator_rate_bps = 2400;
        assert!(s.validate().is_err());
        s.downlink.quick_paging.indicator_rate_bps = 4800;
        s.downlink.quick_paging.power_level_page_db = 3;
        assert!(s.validate().is_err());
        s.downlink.quick_paging.power_level_page_db = -5;
        s.validate().unwrap();
    }

    #[test]
    fn availability_sizes_follow_the_channel_rates_unless_set() {
        let mut s = BtsRuntimeSettings::default();
        assert_eq!(s.downlink.sync.availability_bits(), 32);
        assert_eq!(s.downlink.paging.availability_bits(), 96);
        s.downlink.paging.data_rate_bps = 4800;
        assert_eq!(s.downlink.paging.availability_bits(), 48);
        s.validate().unwrap();
        s.downlink.paging.availability_max_size_bits = Some(96);
        assert!(s.validate().is_err());
    }

    #[test]
    fn downlink_power_fractions_over_one_are_rejected() {
        let mut s = BtsRuntimeSettings::default();
        s.downlink.traffic.power_fraction = Some(0.7);
        assert!(s.validate().is_err());
        s.downlink.traffic.power_fraction = Some(0.0);
        s.validate().unwrap();
        s.downlink.pilot.power_fraction = 0.0;
        assert!(s.validate().is_err());
    }

    #[test]
    fn unset_traffic_power_takes_the_remainder_and_overhead_over_one_is_rejected() {
        let mut s = BtsRuntimeSettings::default();
        s.downlink.paging.power_fraction = 0.6;
        s.validate().unwrap();
        assert!((s.downlink.traffic_power_fraction() - 0.1529).abs() < 1e-3);
        s.downlink.paging.power_fraction = 0.8;
        assert_eq!(s.downlink.traffic_power_fraction(), 0.0);
        let error = s.validate().unwrap_err().to_string();
        assert!(error.contains("leaving no power for traffic"), "{error}");
    }
}
