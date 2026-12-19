//! Overhead settings a BSC manages for this cell: the neighbor list and the
//! registration zone. Each change advances CONFIG_MSG_SEQ so idle mobiles
//! read the overhead again.

use cdma_common::lac::paging_messages::{
    ExtendedNeighborRecord, GeneralNeighborListMessage, GeneralNeighborPilotInfo,
    GeneralNeighborRecord, PagingMessageKind,
};
use log::{info, warn};

use super::settings::{OverheadParameters, PagingChannelSettings};

/// CONFIG_MSG_SEQ is 6 bits (C.S0005 3.7.2.3.2.1).
const CONFIG_MSG_SEQ_MODULUS: u16 = 64;
/// NGHBR_CONFIG '000': the neighbor has a Primary Paging Channel on its
/// frequency assignment (C.S0005 Table 3.7.2.3.2.3-1).
const NGHBR_CONFIG_PRIMARY_PAGING: u8 = 0b000;
/// SEARCH_PRIORITY '10', high (C.S0005 Table 3.7.2.3.2.14-2). Matches the
/// priority a mobile assigns to Neighbor List Message entries.
const SEARCH_PRIORITY_HIGH: u8 = 0b10;
/// NGHBR_SRCH_MODE '00': no per-neighbor search priority or window.
const NGHBR_SRCH_MODE_NONE: u8 = 0b00;
const BAND_CLASS_0: u8 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManagedNeighbor {
    pub pilot_pn: u16,
    pub band_class: u8,
    pub cdma_channel: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedNeighbors {
    pub pilot_inc: u8,
    pub neighbors: Vec<ManagedNeighbor>,
}

/// One update from the BSC. A `None` field leaves that setting unchanged.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManagedOverheadUpdate {
    pub neighbors: Option<ManagedNeighbors>,
    pub reg_zone: Option<u16>,
    pub total_zones: Option<u8>,
    pub zone_timer: Option<u8>,
}

#[derive(Clone, Debug)]
pub struct EffectiveOverhead {
    pub overhead: OverheadParameters,
    pub paging: PagingChannelSettings,
    /// Sent when a BC0 cell has a neighbor on another carrier, which the
    /// Neighbor List Message cannot describe.
    pub general_neighbor_list: Option<GeneralNeighborListMessage>,
}

#[derive(Clone, Debug, Default)]
pub struct ManagedOverheadState {
    current: ManagedOverheadUpdate,
    generation: u16,
    own_band_class: u8,
    own_cdma_channel: u16,
    configured_reg_zone: u16,
    neighbors_pinned: bool,
}

impl ManagedOverheadState {
    /// `neighbors_pinned` is true when the cell's own configuration sets a
    /// neighbor list, which then takes precedence over the BSC's.
    pub fn new(
        own_band_class: u8,
        own_cdma_channel: u16,
        configured_reg_zone: u16,
        neighbors_pinned: bool,
    ) -> Self {
        Self {
            own_band_class,
            own_cdma_channel,
            configured_reg_zone,
            neighbors_pinned,
            ..Self::default()
        }
    }

    pub fn generation(&self) -> u16 {
        self.generation
    }

    /// Merges `update` into the current settings. Returns true when what the
    /// cell broadcasts changes.
    pub fn apply(&mut self, update: ManagedOverheadUpdate) -> bool {
        let mut next = self.current.clone();
        if let Some(neighbors) = update.neighbors {
            if !self.neighbors_pinned {
                next.neighbors = Some(neighbors);
            }
        }
        if let Some(reg_zone) = update.reg_zone {
            if reg_zone != self.configured_reg_zone && self.current.reg_zone != Some(reg_zone) {
                warn!(
                    "BTS overhead: REG_ZONE {} from the BSC replaces {} from the BTS configuration",
                    reg_zone, self.configured_reg_zone
                );
            }
            next.reg_zone = Some(reg_zone);
        }
        next.total_zones = update.total_zones.or(next.total_zones);
        next.zone_timer = update.zone_timer.or(next.zone_timer);
        if next == self.current {
            return false;
        }
        self.current = next;
        self.generation = self.generation.wrapping_add(1);
        info!(
            "BTS overhead: BSC settings applied (neighbors={:?} reg_zone={:?} total_zones={:?} zone_timer={:?})",
            self.current.neighbors.as_ref().map(|list| list
                .neighbors
                .iter()
                .map(|n| n.pilot_pn)
                .collect::<Vec<_>>()),
            self.current.reg_zone,
            self.current.total_zones,
            self.current.zone_timer,
        );
        true
    }

    pub fn effective_overhead(&self, base_overhead: &OverheadParameters) -> OverheadParameters {
        let mut overhead = base_overhead.clone();
        overhead.config_seq = ((u16::from(base_overhead.config_seq) + self.generation)
            % CONFIG_MSG_SEQ_MODULUS) as u8;
        if let Some(reg_zone) = self.current.reg_zone {
            overhead.reg_zone = reg_zone;
        }
        if let Some(total_zones) = self.current.total_zones {
            overhead.total_zones = total_zones;
        }
        if let Some(zone_timer) = self.current.zone_timer {
            overhead.zone_timer = zone_timer;
        }
        overhead
    }

    pub fn effective(
        &self,
        base_overhead: &OverheadParameters,
        base_paging: &PagingChannelSettings,
        pilot_offset: usize,
    ) -> EffectiveOverhead {
        let overhead = self.effective_overhead(base_overhead);
        let mut paging = base_paging.clone();
        let mut general_neighbor_list = None;
        if let Some(list) = &self.current.neighbors {
            let defaults = &mut paging.message_defaults;
            // Managed neighbors replace the configured General Neighbor List.
            defaults
                .schedule
                .retain(|kind| *kind != PagingMessageKind::GeneralNeighborList);
            let is_same_carrier = |n: &ManagedNeighbor| {
                n.band_class == self.own_band_class && n.cdma_channel == self.own_cdma_channel
            };
            if self.own_band_class == BAND_CLASS_0 {
                defaults.neighbor_list.pilot_inc = list.pilot_inc;
                defaults.neighbor_list.neighbors = list
                    .neighbors
                    .iter()
                    .filter(|n| is_same_carrier(n))
                    .map(|n| n.pilot_pn)
                    .collect();
                let other_carrier = list.neighbors.iter().any(|n| !is_same_carrier(n));
                defaults.system_parameters.gen_nghbr_lst = other_carrier;
                if other_carrier {
                    general_neighbor_list = Some(general_neighbor_list_message(
                        list,
                        pilot_offset,
                        overhead.config_seq,
                        is_same_carrier,
                    ));
                }
            } else {
                defaults.extended_neighbor_list.pilot_inc = list.pilot_inc;
                defaults.extended_neighbor_list.neighbors = list
                    .neighbors
                    .iter()
                    .map(|n| {
                        let other = !is_same_carrier(n);
                        ExtendedNeighborRecord {
                            nghbr_config: NGHBR_CONFIG_PRIMARY_PAGING,
                            nghbr_pn: n.pilot_pn,
                            search_priority: SEARCH_PRIORITY_HIGH,
                            nghbr_band: other.then_some(n.band_class),
                            nghbr_freq: other.then_some(n.cdma_channel),
                        }
                    })
                    .collect();
            }
        }
        EffectiveOverhead {
            overhead,
            paging,
            general_neighbor_list,
        }
    }
}

/// C.S0005 3.7.2.3.2.22. Lists every neighbor, because a mobile that reads
/// this message replaces its neighbor set with it. Same-carrier neighbors
/// omit the frequency.
fn general_neighbor_list_message(
    list: &ManagedNeighbors,
    pilot_offset: usize,
    config_msg_seq: u8,
    is_same_carrier: impl Fn(&ManagedNeighbor) -> bool,
) -> GeneralNeighborListMessage {
    let neighbors: Vec<GeneralNeighborRecord> = list
        .neighbors
        .iter()
        .map(|n| {
            let other = !is_same_carrier(n);
            GeneralNeighborRecord {
                nghbr_config: Some(NGHBR_CONFIG_PRIMARY_PAGING),
                nghbr_pn: Some(n.pilot_pn),
                search_priority: None,
                srch_win_nghbr: None,
                nghbr_band: other.then_some(n.band_class),
                nghbr_freq: other.then_some(n.cdma_channel),
                timing: None,
            }
        })
        .collect();
    GeneralNeighborListMessage {
        pilot_pn: pilot_offset as u16,
        config_msg_seq,
        pilot_inc: list.pilot_inc,
        nghbr_srch_mode: NGHBR_SRCH_MODE_NONE,
        nghbr_config_pn_incl: true,
        freq_fields_incl: true,
        use_timing: false,
        global_timing: None,
        pilot_info: neighbors
            .iter()
            .map(|_| GeneralNeighborPilotInfo {
                pilot_record: None,
                srch_offset_nghbr: None,
            })
            .collect(),
        pdch_supported: vec![false; neighbors.len()],
        neighbors,
        analog_neighbors: Vec::new(),
        srch_offset_incl: false,
        bcch_support: None,
        resq: None,
        hrpd_neighbors: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN_CHANNEL: u16 = 691;
    const OTHER_CHANNEL: u16 = 649;
    const BAND_CLASS_1: u8 = 1;

    fn neighbor(pilot_pn: u16, cdma_channel: u16) -> ManagedNeighbor {
        ManagedNeighbor {
            pilot_pn,
            band_class: BAND_CLASS_0,
            cdma_channel,
        }
    }

    fn update(neighbors: Vec<ManagedNeighbor>) -> ManagedOverheadUpdate {
        ManagedOverheadUpdate {
            neighbors: Some(ManagedNeighbors {
                pilot_inc: 4,
                neighbors,
            }),
            ..ManagedOverheadUpdate::default()
        }
    }

    fn base() -> (OverheadParameters, PagingChannelSettings) {
        let overhead = OverheadParameters {
            config_seq: 5,
            reg_zone: 0,
            ..OverheadParameters::default()
        };
        (overhead, PagingChannelSettings::default())
    }

    #[test]
    fn a_change_advances_config_msg_seq_and_a_repeat_does_not() {
        let (overhead, paging) = base();
        let mut state = ManagedOverheadState::new(BAND_CLASS_0, OWN_CHANNEL, 0, false);
        assert!(state.apply(update(vec![neighbor(12, OWN_CHANNEL)])));
        assert!(!state.apply(update(vec![neighbor(12, OWN_CHANNEL)])));
        let effective = state.effective(&overhead, &paging, 4);
        assert_eq!(effective.overhead.config_seq, 6);
        assert_eq!(
            effective.paging.message_defaults.neighbor_list.neighbors,
            vec![12]
        );
        assert!(effective.general_neighbor_list.is_none());
    }

    #[test]
    fn config_msg_seq_wraps_at_six_bits() {
        let (mut overhead, paging) = base();
        overhead.config_seq = 63;
        let mut state = ManagedOverheadState::new(BAND_CLASS_0, OWN_CHANNEL, 0, false);
        state.apply(update(vec![neighbor(12, OWN_CHANNEL)]));
        assert_eq!(
            state.effective(&overhead, &paging, 4).overhead.config_seq,
            0
        );
    }

    #[test]
    fn a_bc0_neighbor_on_another_carrier_is_sent_in_the_general_neighbor_list() {
        let (overhead, paging) = base();
        let mut state = ManagedOverheadState::new(BAND_CLASS_0, OWN_CHANNEL, 0, false);
        state.apply(update(vec![
            neighbor(12, OWN_CHANNEL),
            neighbor(8, OTHER_CHANNEL),
        ]));
        let effective = state.effective(&overhead, &paging, 4);
        let defaults = &effective.paging.message_defaults;
        assert_eq!(defaults.neighbor_list.neighbors, vec![12]);
        assert!(defaults.system_parameters.gen_nghbr_lst);
        let gnlm = effective
            .general_neighbor_list
            .expect("GNLM for the other carrier");
        assert_eq!(gnlm.config_msg_seq, effective.overhead.config_seq);
        assert_eq!(gnlm.neighbors.len(), 2);
        assert_eq!(gnlm.neighbors[0].nghbr_freq, None);
        assert_eq!(gnlm.neighbors[1].nghbr_band, Some(BAND_CLASS_0));
        assert_eq!(gnlm.neighbors[1].nghbr_freq, Some(OTHER_CHANNEL));
        assert!(!gnlm.to_sdu().is_empty());
    }

    #[test]
    fn outside_bc0_neighbors_go_in_the_extended_neighbor_list() {
        let (overhead, paging) = base();
        let mut state = ManagedOverheadState::new(BAND_CLASS_1, 50, 0, false);
        state.apply(ManagedOverheadUpdate {
            neighbors: Some(ManagedNeighbors {
                pilot_inc: 4,
                neighbors: vec![
                    ManagedNeighbor {
                        pilot_pn: 12,
                        band_class: BAND_CLASS_1,
                        cdma_channel: 50,
                    },
                    ManagedNeighbor {
                        pilot_pn: 16,
                        band_class: BAND_CLASS_1,
                        cdma_channel: 75,
                    },
                ],
            }),
            ..ManagedOverheadUpdate::default()
        });
        let records = state
            .effective(&overhead, &paging, 4)
            .paging
            .message_defaults
            .extended_neighbor_list
            .neighbors;
        assert_eq!(records.len(), 2);
        assert_eq!((records[0].nghbr_band, records[0].nghbr_freq), (None, None));
        assert_eq!(
            (records[1].nghbr_band, records[1].nghbr_freq),
            (Some(BAND_CLASS_1), Some(75))
        );
    }

    #[test]
    fn a_configured_neighbor_list_ignores_the_bsc_list_but_takes_its_zone() {
        let (overhead, paging) = base();
        let mut state = ManagedOverheadState::new(BAND_CLASS_0, OWN_CHANNEL, 0, true);
        let mut pushed = update(vec![neighbor(12, OWN_CHANNEL)]);
        assert!(!state.apply(pushed.clone()));
        pushed.reg_zone = Some(3);
        assert!(state.apply(pushed));
        let effective = state.effective(&overhead, &paging, 4);
        assert!(
            effective
                .paging
                .message_defaults
                .neighbor_list
                .neighbors
                .is_empty()
        );
        assert_eq!(effective.overhead.reg_zone, 3);
    }

    #[test]
    fn absent_fields_keep_earlier_settings() {
        let (overhead, paging) = base();
        let mut state = ManagedOverheadState::new(BAND_CLASS_0, OWN_CHANNEL, 0, false);
        state.apply(ManagedOverheadUpdate {
            reg_zone: Some(2),
            total_zones: Some(1),
            zone_timer: Some(3),
            ..update(vec![neighbor(12, OWN_CHANNEL)])
        });
        assert!(!state.apply(ManagedOverheadUpdate::default()));
        let effective = state.effective(&overhead, &paging, 4);
        assert_eq!(
            (
                effective.overhead.reg_zone,
                effective.overhead.total_zones,
                effective.overhead.zone_timer
            ),
            (2, 1, 3)
        );
        assert_eq!(
            effective.paging.message_defaults.neighbor_list.neighbors,
            vec![12]
        );
    }
}
