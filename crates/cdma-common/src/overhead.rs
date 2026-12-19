use serde::{Deserialize, Serialize};

const DEFAULT_RAND_ROTATION_SECS: u64 = 600;

/// Cell-level overhead parameters broadcast on the sync and paging channels.
///
/// These configure the overhead message train (SPM, APM, NLM, CCLM, ESPM)
/// and sync channel content. In the target architecture the BTS owns these
/// values and generates the overhead train locally from JSON config.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct OverheadParameters {
    pub sid: u16,
    pub nid: u16,
    pub base_id: u16,
    pub reg_zone: u16,
    pub total_zones: u8,
    pub zone_timer: u8,
    pub max_slot_cycle_index: u8,
    pub page_chan: u8,
    pub config_seq: u8,
    pub acc_config_seq: u8,
    pub power_up_reg: bool,
    pub parameter_reg: bool,
    /// AUTH broadcast in the Access Parameters Message. When omitted, AUTH
    /// follows the MSC: '01' while its authentication mode is not off, '00'
    /// otherwise and before the first enrollment. When set, it is broadcast
    /// as given.
    pub auth_mode: Option<u8>,
    /// Seconds between global-challenge RAND rotations while AUTH is
    /// nonzero. Zero keeps the current RAND.
    pub rand_rotation_secs: u64,
    pub t1b_ms: u64,
    pub p_rev: u8,
    pub min_p_rev: u8,
    pub ltm_off: i8,
    pub daylt: u8,
    /// `PRAT`. `None` → derive from the paging channel data rate.
    pub prat: Option<u8>,
    /// `CDMA_FREQ`. `None` → derive from BTS `ChannelPlan`.
    pub cdma_freq: Option<u16>,
    /// `EXT_CDMA_FREQ`. `None` → derive from BTS `ChannelPlan`.
    pub ext_cdma_freq: Option<u16>,
    /// `BAND_CLASS`. `None` → derive from BTS `ChannelPlan`. Override only
    /// when the broadcast band class must differ from the operating band
    /// (e.g. handoff redirect to another carrier).
    pub band_class: Option<u8>,
}

impl Default for OverheadParameters {
    fn default() -> Self {
        Self {
            sid: 1,
            nid: 1,
            base_id: 1,
            reg_zone: 0,
            total_zones: 1,
            zone_timer: 0,
            max_slot_cycle_index: 0,
            page_chan: 1,
            config_seq: 24,
            acc_config_seq: 2,
            power_up_reg: true,
            parameter_reg: false,
            auth_mode: None,
            rand_rotation_secs: DEFAULT_RAND_ROTATION_SECS,
            t1b_ms: 1280,
            p_rev: 11,
            min_p_rev: 1,
            ltm_off: 0,
            daylt: 0,
            prat: None,
            cdma_freq: None,
            ext_cdma_freq: None,
            band_class: None,
        }
    }
}
