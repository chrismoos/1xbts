use std::{
    net::SocketAddr,
    sync::Arc,
    sync::mpsc::{Receiver as StdReceiver, channel},
};

use cdma_abis::udp_bearer::UdpBearerDatagram;
use cdma_common::error::Error;
use log::{error, info, warn};
use tokio::sync::{broadcast, mpsc};

use crate::{
    lac,
    mac::{self, Layer2MacRef},
    receiver::sync::SyncChannelMessage,
    sdr::Radio,
};

#[cfg(test)]
use crate::sdr::NoopRadio;

use super::{
    Bts, BtsHandle, BtsNodeConfig, Config, OverheadParameters, PagingChannelSettings, RadioConfig,
    RealtimeSettings, ReverseRxTarget, RxSettings, TrafficResourceController,
    abis_agent::{AbisAgent, AbisAgentConfig, AbisAgentEvent},
    global_challenge::{AUTH_MODE_NONE, GlobalChallenge, randc},
    paging_supplier::{PagingRetryConfig, PagingSupplierState, build_bts_paging_supplier},
};

/// The Serving One Way Delay unit is 100 ns (A.S0003-A §7.24).
const ONE_WAY_DELAY_UNITS_PER_SECOND: f64 = 10_000_000.0;

/// AUTHs `00`: the base station does not request authentication (C.S0005-E §3.7.2.3.2.2).

pub struct RadioBuildOptions {
    pub null_radio: bool,
    pub configure_rx: bool,
    pub tx_sample_rate_hz: usize,
    pub rx_sample_rate_hz: usize,
    pub rx_bandwidth_hz: usize,
    pub rx_read_batch_samples: usize,
    pub realtime: RealtimeSettings,
}

#[derive(Clone, Debug)]
pub struct ReverseRxPlan {
    pub configure_rx: bool,
    pub target: ReverseRxTarget,
    pub one_x_enabled: bool,
    pub center_frequency_hz: usize,
    pub sample_rate_hz: usize,
    pub bandwidth_hz: usize,
    pub one_x_reverse_frequency_hz: usize,
    pub one_x_rx_shift_hz: i64,
    pub hrpd_reverse_frequency_hz: Option<usize>,
    pub hrpd_rx_shift_hz: Option<i64>,
    pub required_bandwidth_hz: Option<usize>,
}

pub fn resolve_reverse_rx_plan(bts_config: &BtsNodeConfig) -> Result<ReverseRxPlan, Error> {
    let one_x_reverse_frequency_hz = bts_config.channel.uplink_hz() as usize;
    let sample_rate_hz = bts_config.rf.rx_sample_rate_hz;
    let bandwidth_hz = bts_config.rf.rx_bandwidth_hz;
    let radio_has_rx = bts_config.radio.has_rx();
    let resolved_target = if !bts_config.evdo.enabled {
        ReverseRxTarget::OneX
    } else {
        match bts_config.evdo.tx_mode() {
            super::evdo::EvdoTxMode::AdjacentComposite => ReverseRxTarget::Composite,
            super::evdo::EvdoTxMode::HrpdOnly => ReverseRxTarget::Hrpd,
        }
    };
    let one_x_enabled = resolved_target != ReverseRxTarget::Hrpd;
    let configure_rx = radio_has_rx;
    let mut plan = ReverseRxPlan {
        configure_rx,
        target: ReverseRxTarget::OneX,
        one_x_enabled,
        center_frequency_hz: one_x_reverse_frequency_hz,
        sample_rate_hz,
        bandwidth_hz,
        one_x_reverse_frequency_hz,
        one_x_rx_shift_hz: 0,
        hrpd_reverse_frequency_hz: None,
        hrpd_rx_shift_hz: None,
        required_bandwidth_hz: None,
    };
    if !configure_rx || !bts_config.evdo.enabled {
        return Ok(plan);
    }

    let Some(evdo) = super::evdo::resolve_evdo_config(
        &bts_config.evdo,
        bts_config.pilot_offset,
        bts_config.channel,
        bts_config.runtime.tx_sample_rate_hz,
        bts_config.runtime.tx_bandwidth_hz,
    )?
    else {
        return Ok(plan);
    };

    if resolved_target == ReverseRxTarget::Hrpd {
        let hrpd_reverse_frequency_hz = evdo.evdo_reverse_frequency_hz;
        plan.target = ReverseRxTarget::Hrpd;
        plan.center_frequency_hz = hrpd_reverse_frequency_hz;
        plan.one_x_rx_shift_hz =
            one_x_reverse_frequency_hz as i64 - hrpd_reverse_frequency_hz as i64;
        plan.hrpd_reverse_frequency_hz = Some(hrpd_reverse_frequency_hz);
        plan.hrpd_rx_shift_hz = Some(0);
        return Ok(plan);
    }

    if resolved_target != ReverseRxTarget::Composite {
        return Ok(plan);
    }

    let hrpd_reverse_frequency_hz = evdo.evdo_reverse_frequency_hz;
    let carrier_separation_hz = one_x_reverse_frequency_hz.abs_diff(hrpd_reverse_frequency_hz);
    let required_bandwidth_hz = carrier_separation_hz + super::evdo::SR1_OCCUPIED_BANDWIDTH_HZ;
    if sample_rate_hz < required_bandwidth_hz {
        return Err(format!(
            "rx: EV-DO reverse composite requires rx_sample_rate_hz >= {} to capture 1x reverse {} Hz and HRPD reverse {} Hz (separation={} Hz, occupied half-BW={} Hz); configured rx_sample_rate_hz={}",
            required_bandwidth_hz,
            one_x_reverse_frequency_hz,
            hrpd_reverse_frequency_hz,
            carrier_separation_hz,
            super::evdo::SR1_OCCUPIED_HALF_BW_HZ,
            sample_rate_hz,
        )
        .into());
    }
    if bandwidth_hz < required_bandwidth_hz {
        return Err(format!(
            "rx: EV-DO reverse composite requires rx_bandwidth_hz >= {} to capture 1x reverse {} Hz and HRPD reverse {} Hz; configured rx_bandwidth_hz={}",
            required_bandwidth_hz,
            one_x_reverse_frequency_hz,
            hrpd_reverse_frequency_hz,
            bandwidth_hz,
        )
        .into());
    }

    let center_frequency_hz = (one_x_reverse_frequency_hz + hrpd_reverse_frequency_hz) / 2;
    plan.target = ReverseRxTarget::Composite;
    plan.center_frequency_hz = center_frequency_hz;
    plan.one_x_rx_shift_hz = one_x_reverse_frequency_hz as i64 - center_frequency_hz as i64;
    plan.hrpd_reverse_frequency_hz = Some(hrpd_reverse_frequency_hz);
    plan.hrpd_rx_shift_hz = Some(hrpd_reverse_frequency_hz as i64 - center_frequency_hz as i64);
    plan.required_bandwidth_hz = Some(required_bandwidth_hz);
    Ok(plan)
}

pub fn build_radio_from_config(
    radio_config: &RadioConfig,
    options: RadioBuildOptions,
) -> Result<Box<dyn Radio>, Error> {
    let _driver_priority = super::realtime::DriverPriorityGuard::enter(
        "radio-driver-init",
        &options.realtime,
        super::realtime::ThreadBudget::rx_io(
            options.rx_read_batch_samples,
            options.rx_sample_rate_hz,
        ),
    );
    let mut config = radio_config.hardware_config()?;
    let calibration = config.device.calibration();
    if options.null_radio {
        config.device = sdr_hal::config::DeviceConfig::Noop {};
    }
    config.tx_sample_rate_hz = options.tx_sample_rate_hz;
    config.rx_sample_rate_hz = options.configure_rx.then_some(options.rx_sample_rate_hz);
    config.rx_bandwidth_hz = options.configure_rx.then_some(options.rx_bandwidth_hz);
    config.calibrate_loop_delay = radio_config.calibrates_loop_delay();
    let radio = config.open()?;
    if options.null_radio {
        Ok(Box::new(sdr_hal::CalibratedRadio::new(radio, calibration)?))
    } else {
        Ok(radio)
    }
}

pub struct BtsLaunchOptions {
    pub paging_ack_timeout_ms: u64,
    pub paging_max_retries: u32,
}

pub struct BtsLaunchParts {
    pub bts: Bts,
    pub handle: BtsHandle,
    pub resource_controller: Arc<TrafficResourceController>,
    pub lac_layer: lac::Layer2LacRef,
    pub mac_layer: Layer2MacRef,
    pub reverse_bearer_rx: StdReceiver<UdpBearerDatagram>,
    pub traffic_ack_seq_rx: mpsc::Receiver<(u8, u8)>,
    pub paging_state: Arc<parking_lot::Mutex<PagingSupplierState>>,
    pub pch_transmit_tx: broadcast::Sender<super::paging_supplier::PchTransmitEvent>,
    pub overhead: OverheadParameters,
    pub paging_settings: PagingChannelSettings,
}

/// Log the open-loop reverse transmit budget an access probe starts from.
///
/// C.S0005-E 2.1.2.3.2: the mobile's first probe is
/// `Tx = -Rx + NOM_PWR - 16 * NOM_PWR_EXT + INIT_PWR - offset`, where `Rx` is
/// the total received power at the mobile and the offset is band-dependent.
/// An operator reads this to check NOM_PWR and INIT_PWR against the coverage
/// they expect before blaming the receiver for missing probes.
fn log_open_loop_power_init(
    access: &cdma_common::lac::paging_messages::AccessParametersDefaults,
    band_class: u8,
) {
    // C.S0057-F Table 2.3.1-1: these bands use -76 dB for an SR1 Access
    // Channel. The remaining implemented bands use -73 dB.
    const OPEN_LOOP_OFFSET_76DB_BANDS: &[u8] = &[1, 4, 6, 8, 13, 14, 15, 16, 20];
    const OPEN_LOOP_OFFSET_76DB: i32 = 76;
    const OPEN_LOOP_OFFSET_73DB: i32 = 73;
    const NOM_PWR_EXT_STEP_DB: i32 = 16;

    let open_loop_offset = if OPEN_LOOP_OFFSET_76DB_BANDS.contains(&band_class) {
        OPEN_LOOP_OFFSET_76DB
    } else {
        OPEN_LOOP_OFFSET_73DB
    };
    let base_offset = i32::from(access.nom_pwr)
        - NOM_PWR_EXT_STEP_DB * i32::from(access.nom_pwr_ext)
        + i32::from(access.init_pwr);
    let max_ramp = i32::from(access.pwr_step) * i32::from(access.num_step.saturating_sub(1));
    info!(
        "BTS: open-loop reverse TX init: band_class={} NOM_PWR={} dB NOM_PWR_EXT={} INIT_PWR={} dB \
         \u{2192} Tx = -Rx - {} dBm (probe 1); ramp +{} dB/probe over {} probes \
         (final probe Tx = -Rx - {} dBm)",
        band_class,
        access.nom_pwr,
        access.nom_pwr_ext,
        access.init_pwr,
        open_loop_offset - base_offset,
        access.pwr_step,
        access.num_step,
        open_loop_offset - base_offset - max_ramp,
    );
}

/// Fill in the overhead frequency fields implied by the channel plan, leaving
/// any explicitly configured value alone.
///
/// `CDMA_FREQ`, `EXT_CDMA_FREQ` and `BAND_CLASS` reach the air in the Extended
/// Channel Assignment Message, and the operations plane serves them to the BSC
/// that builds it, so they have to be resolved before anything reads the
/// config.
fn build_time_source(setting: super::TimeSourceSetting) -> Box<dyn super::SystemTimeSource> {
    match setting {
        super::TimeSourceSetting::Auto => Box::new(super::AutoSource::new()),
        super::TimeSourceSetting::Host => Box::new(super::HostClockSource::new()),
        super::TimeSourceSetting::Radio => Box::new(super::RadioReferenceSource::new()),
        super::TimeSourceSetting::Gps => Box::new(super::GpsReferenceSource::new()),
    }
}

pub fn apply_derived_channel_overhead(bts_config: &mut BtsNodeConfig) {
    let channel_plan = bts_config.channel;
    let derived_cdma_freq = channel_plan.cdma_freq_field();
    let derived_band_class = channel_plan.band_class.field_value();
    if bts_config.overhead.cdma_freq.is_none() {
        bts_config.overhead.cdma_freq = Some(derived_cdma_freq);
    }
    if bts_config.overhead.ext_cdma_freq.is_none() {
        bts_config.overhead.ext_cdma_freq = Some(derived_cdma_freq);
    }
    if bts_config.overhead.band_class.is_none() {
        bts_config.overhead.band_class = Some(derived_band_class);
    }
    if bts_config.overhead.prat.is_none() {
        bts_config.overhead.prat =
            super::prat_for_paging_rate(bts_config.runtime.downlink.paging.data_rate_bps);
    }
}

pub fn build_bts_launch_parts(
    mut bts_config: BtsNodeConfig,
    radio: Box<dyn Radio>,
    options: BtsLaunchOptions,
) -> Result<BtsLaunchParts, Error> {
    let initial_auth_mode = bts_config.overhead.auth_mode.unwrap_or(AUTH_MODE_NONE);
    bts_config.runtime.overhead.auth_mode = initial_auth_mode;
    let global_challenge = Arc::new(GlobalChallenge::with_auth(initial_auth_mode));
    bts_config.runtime.overhead.p_rev_in_use = bts_config.overhead.p_rev;
    if bts_config.runtime.downlink.resolve_quick_paging() {
        warn!(
            "BTS config: the extended_system_parameters qpch_* keys are deprecated. Move them to runtime.downlink.quick_paging"
        );
    }
    bts_config
        .runtime
        .downlink
        .quick_paging
        .validate_p_rev(bts_config.overhead.p_rev)?;

    let reverse_rx_plan = resolve_reverse_rx_plan(&bts_config)?;
    let hrpd_rx_overhead = if bts_config.evdo.enabled {
        Some(bts_config.evdo.overhead.resolve()?)
    } else {
        None
    };
    let has_rx = reverse_rx_plan.configure_rx;
    let (reverse_bearer_tx, reverse_bearer_rx) = channel();
    let (traffic_ack_seq_tx, traffic_ack_seq_rx) = mpsc::channel::<(u8, u8)>(256);
    let rx = if has_rx {
        Some(RxSettings {
            sample_rate_hz: reverse_rx_plan.sample_rate_hz,
            rx_center_frequency_hz: Some(reverse_rx_plan.center_frequency_hz),
            one_x_enabled: reverse_rx_plan.one_x_enabled,
            one_x_reverse_frequency_hz: reverse_rx_plan
                .one_x_enabled
                .then_some(reverse_rx_plan.one_x_reverse_frequency_hz),
            one_x_rx_shift_hz: reverse_rx_plan.one_x_rx_shift_hz,
            hrpd_reverse_frequency_hz: reverse_rx_plan.hrpd_reverse_frequency_hz,
            hrpd_rx_shift_hz: reverse_rx_plan.hrpd_rx_shift_hz,
            global_challenge: global_challenge.clone(),
            p_rev_in_use: bts_config.overhead.p_rev,
            capture_iq_wav: None,
            capture_seconds: None,
            access_channel_number: bts_config
                .runtime
                .uplink
                .access_channel_numbers
                .first()
                .copied()
                .unwrap_or(0),
            access_pam_sz: bts_config
                .runtime
                .downlink
                .paging
                .message_defaults
                .access_parameters
                .pam_sz,
            paging_channel_number: bts_config.runtime.downlink.paging.paging_channel_number,
            base_id: bts_config.overhead.base_id,
            pilot_pn: bts_config.pilot_offset as u16,
            chip_rate_hz: bts_config.runtime.chip_rate_hz,
            absolute_chip_start: 0,
            hardware_start_time_ns: 0,
            tick_rate: radio.tick_rate(),
            access_event_tx: None,
            hrpd_access_event_tx: None,
            hrpd_traffic_event_tx: None,
            hrpd_access_cycle_number: 0,
            hrpd_access_sector_id_lsb: hrpd_rx_overhead
                .as_ref()
                .map(|o| o.sector_id24())
                .unwrap_or(0),
            hrpd_access_color_code: hrpd_rx_overhead.as_ref().map(|o| o.color_code).unwrap_or(0),
            hrpd_access_preamble_frames: hrpd_rx_overhead
                .as_ref()
                .map(|o| o.access_preamble_frames())
                .unwrap_or(crate::receiver::hrpd::access::HRPD_DEFAULT_ACCESS_PREAMBLE_FRAMES),
            hrpd_access_enhanced_rates: hrpd_rx_overhead
                .as_ref()
                .map(|o| o.enhanced_access_rates())
                .unwrap_or(false),
            reverse_bearer_tx: reverse_rx_plan.one_x_enabled.then_some(reverse_bearer_tx),
            rx_metrics_tx: None,
            reanchor_origin: true,
            traffic_rx_pool: None,
            hrpd_traffic_rx_queue: None,
            hrpd_harq_bus: None,
            hrpd_power_control: None,
            traffic_channels: None,
            power_control: None,
            traffic_rx_removals: None,
            overhead_mcc: bts_config
                .runtime
                .downlink
                .paging
                .message_defaults
                .extended_system_parameters
                .mcc,
            overhead_imsi_11_12: bts_config
                .runtime
                .downlink
                .paging
                .message_defaults
                .extended_system_parameters
                .imsi_11_12,
            rx_delay_ns: 0,
            tx_rx_anchor: None,
            reverse_access_finger_pool_size: bts_config
                .runtime
                .uplink
                .reverse_access_finger_pool_size,
            global_finger_pool_size: bts_config.runtime.uplink.global_finger_pool_size,
            traffic_ack_seq_tx: reverse_rx_plan.one_x_enabled.then_some(traffic_ack_seq_tx),
            rx_measurements: None,
        })
    } else {
        None
    };

    let (mac_to_lac_tx, mac_to_lac_rx) = channel();
    let (lac_to_mac_tx, lac_to_mac_rx) = channel();
    let lac_layer = lac::Layer2Lac::new(lac_to_mac_tx, mac_to_lac_rx);
    let mac_layer = mac::Layer2Mac::new(lac_to_mac_rx, mac_to_lac_tx);

    let channel_plan = bts_config.channel;
    let tx_override = bts_config.runtime.tx_freq_hz_override;
    let tx_center_frequency_hz = tx_override.unwrap_or_else(|| channel_plan.downlink_hz() as usize);
    let rx_center_frequency_hz = reverse_rx_plan.center_frequency_hz;
    info!(
        "channel plan: band_class={} subclass={} cdma_channel={} tx={:.4} MHz ({} Hz) rx_center={:.4} MHz ({} Hz) tx_override={}",
        channel_plan.band_class.as_str(),
        channel_plan.band_subclass,
        channel_plan.cdma_channel,
        tx_center_frequency_hz as f64 / 1_000_000.0,
        tx_center_frequency_hz,
        rx_center_frequency_hz as f64 / 1_000_000.0,
        rx_center_frequency_hz,
        tx_override
            .map(|hz| format!("{hz}"))
            .unwrap_or_else(|| "none".into()),
    );
    if let Some(hrpd_reverse_frequency_hz) = reverse_rx_plan.hrpd_reverse_frequency_hz {
        match reverse_rx_plan.target {
            ReverseRxTarget::Hrpd => info!(
                "rx: EV-DO reverse direct HRPD center {:.4} MHz; HRPD reverse {:.4} MHz shift {:+.3} kHz; 1x RX disabled; rate {:.4} MHz bw {:.4} MHz",
                reverse_rx_plan.center_frequency_hz as f64 / 1_000_000.0,
                hrpd_reverse_frequency_hz as f64 / 1_000_000.0,
                reverse_rx_plan.hrpd_rx_shift_hz.unwrap_or(0) as f64 / 1_000.0,
                reverse_rx_plan.sample_rate_hz as f64 / 1_000_000.0,
                reverse_rx_plan.bandwidth_hz as f64 / 1_000_000.0,
            ),
            _ => info!(
                "rx: EV-DO reverse composite center {:.4} MHz; 1x reverse {:.4} MHz shift {:+.3} kHz; HRPD reverse {:.4} MHz shift {:+.3} kHz; rate {:.4} MHz bw {:.4} MHz required {:.4} MHz",
                reverse_rx_plan.center_frequency_hz as f64 / 1_000_000.0,
                reverse_rx_plan.one_x_reverse_frequency_hz as f64 / 1_000_000.0,
                reverse_rx_plan.one_x_rx_shift_hz as f64 / 1_000.0,
                hrpd_reverse_frequency_hz as f64 / 1_000_000.0,
                reverse_rx_plan.hrpd_rx_shift_hz.unwrap_or(0) as f64 / 1_000.0,
                reverse_rx_plan.sample_rate_hz as f64 / 1_000_000.0,
                reverse_rx_plan.bandwidth_hz as f64 / 1_000_000.0,
                reverse_rx_plan.required_bandwidth_hz.unwrap_or(0) as f64 / 1_000_000.0,
            ),
        }
    }
    apply_derived_channel_overhead(&mut bts_config);
    let derived_cdma_freq = channel_plan.cdma_freq_field();
    let cdma_freq = bts_config.overhead.cdma_freq.unwrap_or(derived_cdma_freq);
    let ext_cdma_freq = bts_config
        .overhead
        .ext_cdma_freq
        .unwrap_or(derived_cdma_freq);
    let evdo_config = super::evdo::resolve_evdo_config(
        &bts_config.evdo,
        bts_config.pilot_offset,
        bts_config.channel,
        bts_config.runtime.tx_sample_rate_hz,
        bts_config.runtime.tx_bandwidth_hz,
    )?;
    if let Some(evdo) = &evdo_config {
        match evdo.tx_mode {
            super::evdo::EvdoTxMode::AdjacentComposite => info!(
                "EV-DO TX mode: single-RF composite; composite center {:.04} MHz, 1x shift {:+.03} kHz, HRPD shift {:+.03} kHz",
                evdo.composite_center_frequency_hz as f64 / 1_000_000.0,
                evdo.one_x_shift_hz as f64 / 1_000.0,
                evdo.evdo_shift_hz as f64 / 1_000.0,
            ),
            super::evdo::EvdoTxMode::HrpdOnly => info!(
                "EV-DO TX mode: HRPD-only (unsupported/untested); HRPD bc{} ch{} {:.04} MHz, reverse {:.04} MHz; 1x TX/RX disabled",
                evdo.evdo_band_class,
                evdo.evdo_channel,
                evdo.evdo_frequency_hz as f64 / 1_000_000.0,
                evdo.evdo_reverse_frequency_hz as f64 / 1_000_000.0,
            ),
        }
    }
    let _ = cdma_freq; // legacy CDMA_FREQ field still used in overhead encoding
    let mut paging_settings = bts_config.runtime.downlink.paging.clone();
    super::settings::resolve_band_specific_paging(&mut paging_settings, channel_plan.band_class)?;
    super::settings::resolve_global_redirection(&mut paging_settings, &channel_plan)?;
    super::settings::resolve_neighbor_and_channel_lists(&mut paging_settings, &channel_plan)?;
    info!(
        "paging overhead: band_class={} BASE_CLASS={} EXT_NGHBR_LST={} schedule={:?}",
        channel_plan.band_class.field_value(),
        paging_settings
            .message_defaults
            .system_parameters
            .base_class,
        paging_settings
            .message_defaults
            .system_parameters
            .ext_nghbr_lst,
        paging_settings.message_defaults.schedule,
    );
    let mac_layer_for_bts = mac_layer.clone();
    let rx_power_adj = bts_config.radio.rx_power_adj();
    let (bts, handle) = Bts::new_with_settings(
        radio,
        Config {
            tx_center_frequency_hz,
            pilot_offset: bts_config.pilot_offset,
            mac_layer: mac_layer_for_bts,
            time_source: Some(build_time_source(bts_config.time.source)),
            time: bts_config.time.clone(),
            sync_channel_template: Some(SyncChannelMessage {
                pd: 0,
                msg_type: 1,
                p_rev: bts_config.overhead.p_rev,
                min_p_rev: bts_config.overhead.min_p_rev,
                sid: bts_config.overhead.sid,
                nid: bts_config.overhead.nid,
                pilot_pn: bts_config.pilot_offset as u16,
                lc_state: 0,
                sys_time: 0,
                lp_sec: 0,
                ltm_off: bts_config.overhead.ltm_off,
                daylt: bts_config.overhead.daylt,
                prat: bts_config.overhead.prat.unwrap_or_default(),
                cdma_freq,
                ext_cdma_freq,
                sr1_bcch_non_td_incl: false,
                sr1_td_incl: false,
                sr3_incl: false,
                ds_incl: false,
            }),
            timezone: bts_config.timezone.clone(),
            overhead: bts_config.overhead.clone(),
            rx,
            evdo: evdo_config.clone(),
        },
        bts_config.runtime.clone(),
    );
    handle.power_control.set_rx_power_adj_dbfs(rx_power_adj);
    info!(
        "rx: power-control dBFS threshold adjustment={:+.2} dB",
        rx_power_adj
    );

    let overhead = bts_config.overhead.clone();
    let (pch_transmit_tx, _pch_transmit_rx) =
        broadcast::channel::<super::paging_supplier::PchTransmitEvent>(256);
    let paging_state = {
        let mut state = PagingSupplierState::new_with_retry_config(
            PagingRetryConfig {
                ack_timeout_ms: options.paging_ack_timeout_ms,
                max_retries: options.paging_max_retries,
            },
            paging_settings
                .message_defaults
                .extended_system_parameters
                .mcc,
            paging_settings
                .message_defaults
                .extended_system_parameters
                .imsi_11_12,
        );
        state.set_pch_transmit_tx(pch_transmit_tx.clone());
        match overhead.auth_mode {
            Some(auth) => info!(
                "BTS global challenge: AUTH={auth} set by configuration, RAND=0x{:08X}",
                global_challenge.current()
            ),
            None => info!("BTS global challenge: AUTH follows the MSC, off until enrollment"),
        }
        state.set_global_challenge(global_challenge);
        let defaults = &paging_settings.message_defaults;
        let neighbors_pinned = !defaults.neighbor_list.neighbors.is_empty()
            || !defaults.extended_neighbor_list.neighbors.is_empty();
        if neighbors_pinned {
            warn!(
                "BTS overhead: the neighbor list is set in the BTS configuration, so neighbor lists from the BSC are ignored"
            );
        }
        if let Some(planner) = super::qpch_planner::QpchPlanner::new(
            &bts_config.runtime.downlink.quick_paging,
            overhead.max_slot_cycle_index,
            cdma_common::consts::SR1_CHIP_RATE_HZ,
            handle.qpch_plans.clone(),
        ) {
            state.set_qpch_planner(planner);
        }
        state.set_managed_overhead(super::managed_overhead::ManagedOverheadState::new(
            channel_plan.band_class.field_value(),
            channel_plan.cdma_channel,
            overhead.reg_zone,
            neighbors_pinned,
        ));
        Arc::new(parking_lot::Mutex::new(state))
    };
    log_open_loop_power_init(
        &paging_settings.message_defaults.access_parameters,
        channel_plan.band_class.field_value(),
    );
    let paging_supplier = build_bts_paging_supplier(
        overhead.clone(),
        paging_settings.clone(),
        bts_config.pilot_offset,
        evdo_config.as_ref().and_then(|evdo| evdo.advertisement()),
        paging_state.clone(),
    );
    lac_layer.set_paging_supplier(paging_supplier);
    lac_layer.set_paging_rate(bts_config.runtime.downlink.paging.data_rate_bps);
    lac_layer.set_paging_occupancy(handle.paging_occupancy.clone());
    if bts_config.runtime.downlink.quick_paging.enabled {
        let paging_state = paging_state.clone();
        lac_layer.set_fpch_frame_tick(Box::new(move |frame_chip| {
            paging_state
                .lock()
                .qpch_frame_tick(frame_chip, cdma_common::consts::SR1_CHIP_RATE_HZ);
        }));
    }
    info!("BTS-local paging supplier installed on LAC layer");

    let resource_controller = Arc::new(
        TrafficResourceController::from_pools(
            handle.walsh_allocator.clone(),
            handle.traffic_channels.clone(),
            handle.traffic_rx_pool.clone(),
            handle.traffic_rx_removals.clone(),
            handle.power_control.clone(),
        )
        .with_air_clock(handle.air_clock.clone()),
    );

    Ok(BtsLaunchParts {
        bts,
        handle,
        resource_controller,
        lac_layer,
        mac_layer,
        reverse_bearer_rx,
        traffic_ack_seq_rx,
        paging_state,
        pch_transmit_tx,
        overhead,
        paging_settings,
    })
}

pub struct LocalAbisEndpointConfig {
    pub bind_addr: SocketAddr,
    pub bearer_bind_addr: SocketAddr,
    pub bearer_remote_addr: SocketAddr,
    pub pilot_pn: u16,
    pub cell_id: cdma_abis::control::typed::CellId,
    pub mscid: u32,
    pub radio_link_loss_release: bool,
    pub probe_pn_ran: u8,
}

/// A running Abis endpoint: the listener the BSC connects to, and the bearer
/// transport carrying traffic frames for it. The transport is returned so the
/// operations plane can report its counters.
pub struct LocalAbisEndpoint {
    pub bind_addr: SocketAddr,
    pub bearer: Arc<cdma_abis::bearer_transport::BearerTransport>,
    /// Whether a BSC currently holds the Abis signaling connection. The
    /// operations plane reports the cell in service only while this is set.
    pub connected: Arc<std::sync::atomic::AtomicBool>,
}

pub async fn spawn_local_abis_endpoint(
    config: LocalAbisEndpointConfig,
    controller: Arc<TrafficResourceController>,
    reverse_bearer_rx: StdReceiver<UdpBearerDatagram>,
    mut traffic_ack_seq_rx: mpsc::Receiver<(u8, u8)>,
    paging_state: Arc<parking_lot::Mutex<PagingSupplierState>>,
    mut access_events: mpsc::UnboundedReceiver<super::AccessChannelEvent>,
) -> Result<LocalAbisEndpoint, Error> {
    let bearer_config = cdma_abis::bearer_transport::BearerTransportConfig {
        role: cdma_abis::bearer_transport::BearerRole::Bts,
        bind_addr: config.bearer_bind_addr,
        remote_addr: config.bearer_remote_addr,
    };
    let bearer = Arc::new(
        cdma_abis::bearer_transport::BearerTransport::new(&bearer_config)
            .map_err(|e| Error::from(format!("failed to create BTS bearer transport: {e}")))?,
    );
    super::bearer_agent::spawn_bts_bearer_agent(
        bearer.clone(),
        controller.clone(),
        reverse_bearer_rx,
    );

    let global_challenge = paging_state.lock().global_challenge();
    let listener = tokio::net::TcpListener::bind(config.bind_addr)
        .await
        .map_err(|e| {
            Error::from(format!(
                "failed to bind BTS Abis listener at {}: {e}",
                config.bind_addr
            ))
        })?;
    let bind_addr = listener
        .local_addr()
        .map_err(|e| Error::from(format!("failed to read BTS Abis listener address: {e}")))?;
    let probe_pn_ran = config.probe_pn_ran;
    let agent_config = AbisAgentConfig {
        pilot_pn: config.pilot_pn,
        cell_id: config.cell_id,
        mscid: config.mscid,
        radio_link_loss_release: config.radio_link_loss_release,
    };
    let controller_for_agent = controller.clone();
    let controller_for_frames = controller.clone();
    let bearer_for_agent = bearer.clone();
    let agent_cell_id = config.cell_id;
    let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let connected_for_agent = connected.clone();
    tokio::spawn(async move {
        // One BSC at a time, but the listener outlives any single connection:
        // a BSC restart must not leave the cell unreachable until the BTS
        // process is restarted.
        loop {
            // Transient accept errors retry with backoff inside
            // accept_with_retry. An error out of it means the listener is
            // gone for good, and a BTS with no control plane must not keep
            // radiating as if healthy.
            let (sender, mut events_rx) =
                match cdma_abis::transport::accept_with_retry(&listener).await {
                    Ok(pair) => pair,
                    Err(e) => {
                        error!("BTS Abis listener failed permanently, exiting: {e}");
                        std::process::exit(1);
                    }
                };
            // Relaxed is enough: no other memory is ordered against this flag.
            connected_for_agent.store(true, std::sync::atomic::Ordering::Relaxed);
            let mut agent = AbisAgent::new(agent_config.clone(), controller_for_agent.clone());
            agent.set_paging_state(paging_state.clone());
            agent.set_bearer_transport(bearer_for_agent.clone());
            let mut tick_interval = tokio::time::interval(std::time::Duration::from_secs(1));
            tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut radio_link_interval =
                tokio::time::interval(super::abis_agent::RADIO_LINK_CHECK_INTERVAL);
            radio_link_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            let deliver_agent_events = |events: Vec<AbisAgentEvent>,
                                        ctrl: &Arc<TrafficResourceController>|
             -> Vec<cdma_abis::control::AbisMessage> {
                let mut abis_responses = Vec::new();
                for event in events {
                    match event {
                        AbisAgentEvent::ForwardTrafficFrames { walsh_code, frames } => {
                            if let Some(slot) = ctrl.traffic_channels_pool().lookup(walsh_code) {
                                for frame in frames {
                                    slot.channel.send_signaling_bits(frame.bits().to_vec());
                                }
                            } else {
                                warn!("BTS: ForwardTrafficFrames for unknown walsh={}", walsh_code);
                            }
                        }
                        AbisAgentEvent::TrafficConnected { ccr, walsh_code } => {
                            info!("BTS: TrafficConnected ccr={:?} walsh={}", ccr, walsh_code);
                        }
                        AbisAgentEvent::TrafficReleased { ccr, walsh_code } => {
                            info!("BTS: TrafficReleased ccr={:?} walsh={}", ccr, walsh_code);
                        }
                        AbisAgentEvent::BtsReleaseInitiated { ccr, walsh_code } => {
                            info!("BTS: requested release ccr={:?} walsh={}", ccr, walsh_code);
                        }
                        AbisAgentEvent::PagingRetryFailed { responses } => {
                            abis_responses.extend(responses);
                        }
                    }
                }
                abis_responses
            };

            let mut traffic_ack_open = true;
            let mut access_open = true;
            loop {
                tokio::select! {
                    event = events_rx.recv() => {
                        match event {
                            Some(cdma_abis::transport::TransportEvent::Message(msg)) => {
                                let (responses, events) = agent.handle_message(&msg);
                                for response in responses {
                                    if let Err(e) = sender.send(&response).await {
                                        warn!("BTS Abis send failed: {e}");
                                    }
                                }
                                let abis_responses = deliver_agent_events(events, &controller_for_frames);
                                for resp in abis_responses {
                                    if let Err(e) = sender.send(&resp).await {
                                        warn!("BTS Abis send failed: {e}");
                                    }
                                }
                            }
                            Some(cdma_abis::transport::TransportEvent::Disconnected(e)) => {
                                warn!("BTS Abis disconnected: {e}");
                                break;
                            }
                            None => break,
                        }
                    }
                    ack = traffic_ack_seq_rx.recv(), if traffic_ack_open => {
                        let Some((walsh_code, ack_seq)) = ack else {
                            traffic_ack_open = false;
                            continue;
                        };
                        let events = agent.handle_reverse_ack_seq(walsh_code, ack_seq);
                        let abis_responses = deliver_agent_events(events, &controller_for_frames);
                        for resp in abis_responses {
                            if let Err(e) = sender.send(&resp).await {
                                warn!("BTS Abis send failed: {e}");
                            }
                        }
                    }
                    _ = radio_link_interval.tick() => {
                        let (link_responses, link_events) = agent.check_radio_links(std::time::Instant::now());
                        for resp in link_responses {
                            if let Err(e) = sender.send(&resp).await {
                                warn!("BTS Abis send failed: {e}");
                            }
                        }
                        let _ = deliver_agent_events(link_events, &controller_for_frames);
                    }
                    _ = tick_interval.tick() => {
                        let events = agent.tick_all_sessions();
                        let abis_responses = deliver_agent_events(events, &controller_for_frames);
                        for resp in abis_responses {
                            if let Err(e) = sender.send(&resp).await {
                                warn!("BTS Abis send failed: {e}");
                            }
                        }
                        let paging_events = agent.tick_paging_retries();
                        let paging_abis_responses = deliver_agent_events(paging_events, &controller_for_frames);
                        for resp in paging_abis_responses {
                            if let Err(e) = sender.send(&resp).await {
                                warn!("BTS Abis send failed: {e}");
                            }
                        }
                    }
                    access = access_events.recv(), if access_open => {
                        let Some(access_event) = access else {
                            access_open = false;
                            continue;
                        };
                        agent.record_access_msg_seq(&access_event);
                        let l2_ack_responses = agent.check_access_ack_notify(&access_event);
                        for resp in l2_ack_responses {
                            if let Err(e) = sender.send(&resp).await {
                                warn!("BTS Abis L2 ack send failed: {e}");
                            }
                        }
                        let page_response_acks = agent.check_page_response_cancel(&access_event);
                        for resp in page_response_acks {
                            if let Err(e) = sender.send(&resp).await {
                                warn!("BTS Abis page-response ack send failed: {e}");
                            }
                        }
                        let raw_bits = match &access_event.raw_pdu_bits {
                            Some(bits) => bits.clone(),
                            None => continue,
                        };
                        let msg_type = access_event
                            .message_id
                            .wire_type(crate::lac::message_types::WireChannel::ReverseCommon)
                            .unwrap_or(0);
                        let octets: Vec<u8> = raw_bits
                            .chunks(8)
                            .map(|chunk| {
                                let mut byte = 0u8;
                                for (i, &bit) in chunk.iter().enumerate() {
                                    byte |= (bit & 1) << (7 - i);
                                }
                                byte
                            })
                            .collect();
                        let mut mobile_ids = Vec::new();
                        if let Some(imsi) = access_event.imsi.as_ref() {
                            mobile_ids.push(cdma_abis::control::typed::MobileIdentity::Imsi(
                                imsi.clone(),
                            ));
                        }
                        if let Some(esn) = access_event.esn {
                            mobile_ids.push(cdma_abis::control::typed::MobileIdentity::Esn(esn));
                        }
                        let authentication_challenge_parameter = global_challenge
                            .as_ref()
                            .and_then(|rand| {
                                let randc_value = access_randc(&raw_bits)?;
                                let matched = rand.rand_for_randc(randc_value);
                                if matched.is_none() {
                                    warn!(
                                        "BTS: RANDC 0x{randc_value:02X} matches no broadcast RAND"
                                    );
                                }
                                matched
                            })
                            .map(|rand| {
                                cdma_abis::control::typed::AuthenticationChallengeParameter::new(
                                    rand.to_be_bytes(),
                                )
                            })
                            .filter(|_| !mobile_ids.is_empty());
                        let ach = cdma_abis::control::AchMessageTransferMessage {
                            correlation_id: None,
                            mobile_identities: mobile_ids,
                            cell_identifier: Some(agent_cell_id),
                            bts_l2_termination: None,
                            air_interface_message: Some(
                                cdma_abis::control::typed::AirInterfaceMessagePayload {
                                    message_type: msg_type,
                                    message: octets,
                                },
                            ),
                            cdma_serving_one_way_delay:
                                cdma_abis::control::typed::CdmaServingOneWayDelay {
                                    cell: agent_cell_id,
                                    delay_100ns: access_one_way_delay_100ns(
                                        access_event.access_signal.arrival_delay_chips,
                                        access_event.esn,
                                        probe_pn_ran,
                                    ),
                                },
                            authentication_challenge_parameter,
                        };
                        match ach.encode() {
                            Ok(bytes) => match cdma_abis::control::decode(&bytes) {
                                Ok(abis_msg) => {
                                    info!(
                                        "BTS→BSC Abis ACH Msg Transfer: {}",
                                        access_event.msg_type_name
                                    );
                                    if let Err(e) = sender.send(&abis_msg).await {
                                        warn!("BTS Abis ACH send failed: {e}");
                                    }
                                }
                                Err(e) => {
                                    warn!("BTS Abis ACH decode failed: {e}");
                                }
                            },
                            Err(e) => {
                                warn!("BTS Abis ACH encode failed: {e}");
                            }
                        }
                    }
                }
            }
            connected_for_agent.store(false, std::sync::atomic::Ordering::Relaxed);
            // Nothing will send the Remove that frees these, so do it here.
            agent.release_all();
            info!("BTS Abis: connection closed, listening for a new BSC");
        }
    });

    Ok(LocalAbisEndpoint {
        bind_addr,
        bearer,
        connected,
    })
}

/// The one-way delay to report for an access probe. The probe arrives late
/// by the mobile's PN randomization plus the round trip (C.S0003-E
/// §2.2.1.1.2.2.3). The measurement also includes the radio's fixed receive
/// latency, which a soft handoff leg's traffic receiver sees as well.
fn access_one_way_delay_100ns(
    arrival_delay_chips: Option<f32>,
    esn: Option<u32>,
    probe_pn_ran: u8,
) -> u16 {
    let Some(arrival_chips) = arrival_delay_chips else {
        return 0;
    };
    let randomization_chips = esn.map_or(0, |esn| {
        cdma_common::paging::pn_randomization_chips(esn, probe_pn_ran)
    });
    let one_way_chips = (f64::from(arrival_chips) - randomization_chips as f64).max(0.0) / 2.0;
    let one_way_100ns = one_way_chips * ONE_WAY_DELAY_UNITS_PER_SECOND
        / cdma_common::consts::SR1_CHIP_RATE_HZ as f64;
    one_way_100ns.round().min(f64::from(u16::MAX)) as u16
}

pub async fn spawn_configured_local_abis_endpoint(
    bts_config: &BtsNodeConfig,
    resource_controller: Arc<TrafficResourceController>,
    reverse_bearer_rx: StdReceiver<UdpBearerDatagram>,
    traffic_ack_seq_rx: mpsc::Receiver<(u8, u8)>,
    paging_state: Arc<parking_lot::Mutex<PagingSupplierState>>,
    access_events: mpsc::UnboundedReceiver<cdma_common::events::AccessChannelEvent>,
) -> Result<LocalAbisEndpoint, Error> {
    let global_challenge = paging_state.lock().global_challenge();
    if let Some(rand) = global_challenge
        && bts_config.overhead.rand_rotation_secs > 0
    {
        spawn_rand_rotation(
            rand,
            std::time::Duration::from_secs(bts_config.overhead.rand_rotation_secs),
        );
    }
    spawn_local_abis_endpoint(
        LocalAbisEndpointConfig {
            bind_addr: bts_config.abis.bind_addr,
            bearer_bind_addr: bts_config.bearer.bind_addr,
            bearer_remote_addr: bts_config.bearer.remote_addr,
            pilot_pn: bts_config.pilot_offset as u16,
            cell_id: cdma_abis::control::typed::CellId {
                cell: bts_config.overhead.base_id,
                sector: bts_config.sector,
            },
            mscid: bts_config.overhead.sid as u32,
            radio_link_loss_release: bts_config.abis.radio_link_loss_release,
            probe_pn_ran: bts_config
                .runtime
                .downlink
                .paging
                .message_defaults
                .access_parameters
                .probe_pn_ran,
        },
        resource_controller,
        reverse_bearer_rx,
        traffic_ack_seq_rx,
        paging_state,
        access_events,
    )
    .await
}

/// RANDC from the r-csch PDU authentication fields, one bit per element MSB first.
fn access_randc(raw_bits: &[u8]) -> Option<u8> {
    use crate::receiver::access_pdu::ReverseAccessPdu;
    let pdu = ReverseAccessPdu::decode(&cdma_common::bits::Bitstream::new_init(raw_bits)).ok()?;
    let authentication = match &pdu {
        ReverseAccessPdu::Pd00Legacy(p) => p.authentication.as_ref(),
        ReverseAccessPdu::Pd01PRev6(p) => p.authentication.as_ref(),
        ReverseAccessPdu::Pd10Modern { .. } => None,
    }?;
    authentication.randc
}

fn spawn_rand_rotation(rand: Arc<GlobalChallenge>, period: std::time::Duration) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(period);
        interval.tick().await;
        loop {
            interval.tick().await;
            if !rand.enabled() {
                continue;
            }
            rand.rotate();
            info!(
                "BTS global challenge RAND rotated to 0x{:08X} (RANDC 0x{:02X})",
                rand.current(),
                randc(rand.current())
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture_path(relative: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative)
    }

    #[test]
    fn the_access_delay_less_pn_randomization_is_halved_into_100ns_units() {
        const ESN: u32 = 0x4cdc_1d09;
        const PROBE_PN_RAN: u8 = 9;
        // The probe arrived RN = 159 chips plus a 24.5-chip round trip late.
        assert_eq!(
            access_one_way_delay_100ns(Some(183.5), Some(ESN), PROBE_PN_RAN),
            100
        );
        assert_eq!(access_one_way_delay_100ns(Some(24.5), Some(ESN), 0), 100);
        assert_eq!(
            access_one_way_delay_100ns(Some(100.0), Some(ESN), PROBE_PN_RAN),
            0
        );
        assert_eq!(access_one_way_delay_100ns(None, Some(ESN), PROBE_PN_RAN), 0);
    }

    #[test]
    fn bts_launch_parts_build_from_default_config() {
        let mut config = BtsNodeConfig::default();
        config.radio = RadioConfig::Noop;
        let parts = build_bts_launch_parts(
            config,
            Box::new(NoopRadio::new(
                cdma_common::consts::SR1_CHIP_RATE_HZ as usize * 8,
            )),
            BtsLaunchOptions {
                paging_ack_timeout_ms: 100,
                paging_max_retries: 0,
            },
        )
        .expect("default launch parts should build");
        assert_eq!(parts.overhead.cdma_freq, Some(384));
        assert_eq!(parts.paging_settings.paging_channel_number, 1);
    }

    #[test]
    fn hrpd_only_mode_infers_direct_hrpd_uplink_capture() {
        let mut bts = BtsNodeConfig::default();
        bts.radio = RadioConfig::Noop;
        bts.channel.cdma_channel = 777;
        bts.evdo.enabled = true;
        bts.evdo.channel = Some(630);
        bts.evdo.mode = super::super::evdo::EvdoMode::HrpdOnly;
        bts.evdo.overhead.sector_id = Some(super::super::evdo::HrpdSectorId::new([0; 16]));
        bts.evdo.overhead.subnet_mask = Some(26);
        bts.evdo.overhead.color_code = Some(26);
        bts.rf = crate::bts::config::BtsRfProfile::derive(bts.channel, &bts.evdo)
            .expect("derive HRPD-only RF profile");
        bts.runtime.tx_sample_rate_hz = bts.rf.tx_sample_rate_hz;
        bts.runtime.tx_bandwidth_hz = bts.rf.tx_bandwidth_hz;

        let plan = resolve_reverse_rx_plan(&bts).expect("resolve reverse RX plan");
        assert!(plan.configure_rx);
        assert_eq!(plan.target, ReverseRxTarget::Hrpd);
        assert!(!plan.one_x_enabled);
        assert_eq!(plan.center_frequency_hz, 843_900_000);
        assert_eq!(plan.one_x_reverse_frequency_hz, 848_310_000);
        assert_eq!(plan.one_x_rx_shift_hz, 4_410_000);
        assert_eq!(plan.hrpd_reverse_frequency_hz, Some(843_900_000));
        assert_eq!(plan.hrpd_rx_shift_hz, Some(0));
        assert_eq!(plan.sample_rate_hz, 4_915_200);
        assert_eq!(plan.bandwidth_hz, 1_500_000);
        assert_eq!(plan.required_bandwidth_hz, None);

        let parts = build_bts_launch_parts(
            bts,
            Box::new(NoopRadio::new(
                cdma_common::consts::SR1_CHIP_RATE_HZ as usize * 8,
            )),
            BtsLaunchOptions {
                paging_ack_timeout_ms: 100,
                paging_max_retries: 0,
            },
        )
        .expect("build HRPD-only launch parts");
        let rx = parts.bts.config.rx.as_ref().expect("HRPD RX settings");
        assert_eq!(rx.one_x_reverse_frequency_hz, None);
        assert_eq!(rx.hrpd_reverse_frequency_hz, Some(843_900_000));
        assert!(rx.reverse_bearer_tx.is_none());
        assert!(rx.traffic_ack_seq_tx.is_none());
    }

    #[test]
    fn reverse_rx_plan_centers_explicit_composite_uplink_capture() {
        // EV-DO ships disabled by default; this test covers the composite plan.
        let bts = BtsNodeConfig::load_evdo_enabled_for_test(&fixture_path("../../config/bts.json"))
            .expect("load BTS config");

        let plan = resolve_reverse_rx_plan(&bts).expect("resolve reverse RX plan");
        assert!(plan.configure_rx);
        assert_eq!(plan.target, ReverseRxTarget::Composite);
        assert_eq!(plan.center_frequency_hz, 844_815_000);
        assert_eq!(plan.one_x_reverse_frequency_hz, 845_730_000);
        assert_eq!(plan.one_x_rx_shift_hz, 915_000);
        assert_eq!(plan.hrpd_reverse_frequency_hz, Some(843_900_000));
        assert_eq!(plan.hrpd_rx_shift_hz, Some(-915_000));
        assert_eq!(plan.sample_rate_hz, 4_915_200);
        assert_eq!(plan.bandwidth_hz, 3_310_000);
        assert_eq!(plan.required_bandwidth_hz, Some(3_310_000));
    }

    #[test]
    fn default_null_radio_resolves_composite_evdo_reverse_plan() {
        // With no radio configured, bts.json falls back to the null radio,
        // which is treated as RX-capable so the EV-DO reverse composite
        // pipeline runs against the dummy RX without hardware. EV-DO ships
        // disabled by default, so load it enabled for the composite plan.
        let bts = BtsNodeConfig::load_evdo_enabled_for_test(&fixture_path("../../config/bts.json"))
            .expect("load BTS config");
        assert!(matches!(bts.radio, RadioConfig::Noop));

        let plan = resolve_reverse_rx_plan(&bts).expect("resolve reverse RX plan");
        assert!(plan.configure_rx);
        assert_eq!(plan.target, ReverseRxTarget::Composite);
        assert_eq!(plan.hrpd_reverse_frequency_hz, Some(843_900_000));
        assert_eq!(plan.sample_rate_hz, 4_915_200);
        assert_eq!(plan.bandwidth_hz, 3_310_000);
        assert_eq!(plan.required_bandwidth_hz, Some(3_310_000));
    }

    #[test]
    fn network_radio_captures_the_composite_evdo_reverse_link() {
        let mut bts =
            BtsNodeConfig::load_evdo_enabled_for_test(&fixture_path("../../config/bts.json"))
                .expect("load BTS config");
        bts.radio = RadioConfig::Network {
            addr: "127.0.0.1:50710".to_string(),
            data_host: None,
            samples_per_packet: crate::sdr::network::wire::DEFAULT_SAMPLES_PER_PACKET,
            transport: crate::sdr::network::wire::Transport::default(),
            tick_rate: None,
            rx_enabled: true,
            rx_antenna: None,
            rx_gain_db: None,
            rx_power_adj: 0.0,
            rx_to_tx_delay_ns: None,
            calibrate_loop_delay: false,
        };

        let plan = resolve_reverse_rx_plan(&bts).expect("resolve reverse RX plan");
        assert!(plan.configure_rx);
        assert_eq!(plan.target, ReverseRxTarget::Composite);
        assert_eq!(plan.center_frequency_hz, 844_815_000);
        assert_eq!(plan.hrpd_reverse_frequency_hz, Some(843_900_000));
        assert_eq!(plan.sample_rate_hz, 4_915_200);
        assert_eq!(plan.bandwidth_hz, 3_310_000);
    }

    #[test]
    fn network_radio_with_rx_disabled_skips_the_reverse_plan() {
        let mut bts =
            BtsNodeConfig::load_evdo_enabled_for_test(&fixture_path("../../config/bts.json"))
                .expect("load BTS config");
        bts.radio = RadioConfig::Network {
            addr: "127.0.0.1:50710".to_string(),
            data_host: None,
            samples_per_packet: crate::sdr::network::wire::DEFAULT_SAMPLES_PER_PACKET,
            transport: crate::sdr::network::wire::Transport::default(),
            tick_rate: None,
            rx_enabled: false,
            rx_antenna: None,
            rx_gain_db: None,
            rx_power_adj: 0.0,
            rx_to_tx_delay_ns: None,
            calibrate_loop_delay: false,
        };

        let plan = resolve_reverse_rx_plan(&bts).expect("resolve reverse RX plan");
        assert!(!plan.configure_rx);
        assert_eq!(plan.target, ReverseRxTarget::OneX);
        assert_eq!(plan.hrpd_reverse_frequency_hz, None);
    }
}
