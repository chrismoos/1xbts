//! Broadcast SMS reception on the Paging Channel (C.S0015-B §2.4.1.2.1,
//! C.S0005-E §2.6.2.1.1.3.4 and §2.6.2.1.1.3.5).

use std::collections::{HashMap, VecDeque};

use cdma_common::consts::BURST_TYPE_SMS;
use cdma_common::sms_broadcast::{SmsBroadcastAddress, service_category};

/// Paging slots in one slot cycle at index 0 (C.S0005-E §2.6.2.1.1.3.3.1).
const SLOTS_PER_CYCLE_UNIT: u64 = 16;
/// The broadcast paging cycle is B + 3 slots.
const BROADCAST_CYCLE_EXTRA_SLOTS: u64 = 3;
/// With periodic broadcast paging the discard window is 4 × (B + 3) slots.
const PERIODIC_DISCARD_CYCLES: u64 = 4;
/// One 80 ms paging slot.
pub const SLOT_CHIPS: u64 = cdma_common::consts::SR1_CHIPS_PER_80MS;
/// The Relay Layer accepts only MSG_NUMBER = 1 and NUM_MSGS = 1 (C.S0015-B §2.4.1.2.1).
const SINGLE_SEGMENT: u8 = 1;
/// CMAS categories 0x1000 to 0x10FF (C.R1001-G Table 9.3.3-1).
const CMAS_RANGE: std::ops::RangeInclusive<u16> = 0x1000..=0x10FF;
const CMAS_IDENTIFIER_HISTORY: usize = 64;

/// Why a broadcast Data Burst was not delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BroadcastDiscard {
    NotSms,
    Segmented,
    NoFields,
    BadAddress,
    CategoryDisabled,
    /// The slot's General Page Message had BROADCAST_DONE = 1, so a slotted
    /// mobile had already stopped monitoring (C.S0004-E §2.1.2.2.2.4).
    AfterBroadcastDone,
    Duplicate,
}

/// The categories the simulator receives and its duplicate state.
#[derive(Debug, Clone)]
pub struct BroadcastReception {
    categories: Vec<u16>,
    last_seen: HashMap<(u8, Vec<u8>), u64>,
    /// The slot in which a General Page Message had BROADCAST_DONE = 1. The
    /// field covers only that slot.
    broadcast_done_slot: Option<u64>,
    cmas_identifiers: VecDeque<u16>,
}

impl Default for BroadcastReception {
    fn default() -> Self {
        let mut categories = vec![service_category::EMERGENCY_BROADCASTS];
        categories.extend(CMAS_RANGE);
        Self::with_categories(categories)
    }
}

impl BroadcastReception {
    pub fn with_categories(categories: Vec<u16>) -> Self {
        Self {
            categories,
            last_seen: HashMap::new(),
            broadcast_done_slot: None,
            cmas_identifiers: VecDeque::new(),
        }
    }

    /// A CMAS alert already presented is discarded by its `CMAE_identifier`,
    /// whatever the broadcast discard window says (TIA-1149-0 §4.3).
    pub fn first_cmas_presentation(&mut self, identifier: u16) -> bool {
        if self.cmas_identifiers.contains(&identifier) {
            return false;
        }
        if self.cmas_identifiers.len() == CMAS_IDENTIFIER_HISTORY {
            self.cmas_identifiers.pop_front();
        }
        self.cmas_identifiers.push_back(identifier);
        true
    }

    pub fn accepts_category(&self, service_category: u16) -> bool {
        self.categories.contains(&service_category)
    }

    /// Records BROADCAST_DONE from the slot's General Page Message.
    pub fn on_general_page(&mut self, broadcast_done: bool, now_chips: u64) {
        self.broadcast_done_slot = broadcast_done.then_some(now_chips / SLOT_CHIPS);
    }

    /// Decides whether a Data Burst addressed to `bc_addr` is delivered.
    /// `window_slots` is the discard window from [`discard_window_slots`].
    pub fn accept(
        &mut self,
        bc_addr: &[u8],
        burst: BroadcastBurst<'_>,
        now_chips: u64,
        window_slots: u64,
    ) -> Result<SmsBroadcastAddress, BroadcastDiscard> {
        if burst.burst_type != BURST_TYPE_SMS {
            return Err(BroadcastDiscard::NotSms);
        }
        if burst.msg_number != SINGLE_SEGMENT || burst.num_msgs != SINGLE_SEGMENT {
            return Err(BroadcastDiscard::Segmented);
        }
        if burst.fields.is_empty() {
            return Err(BroadcastDiscard::NoFields);
        }
        let address =
            SmsBroadcastAddress::from_octets(bc_addr).map_err(|_| BroadcastDiscard::BadAddress)?;
        if !self.accepts_category(address.service) {
            return Err(BroadcastDiscard::CategoryDisabled);
        }
        if self.broadcast_done_slot == Some(now_chips / SLOT_CHIPS) {
            return Err(BroadcastDiscard::AfterBroadcastDone);
        }
        let key = (burst.burst_type, bc_addr.to_vec());
        let window_chips = window_slots.saturating_mul(SLOT_CHIPS);
        if let Some(&seen) = self.last_seen.get(&key)
            && now_chips.saturating_sub(seen) < window_chips
        {
            return Err(BroadcastDiscard::Duplicate);
        }
        self.last_seen
            .retain(|_, seen| now_chips.saturating_sub(*seen) < window_chips);
        self.last_seen.insert(key, now_chips);
        Ok(address)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BroadcastBurst<'a> {
    pub msg_number: u8,
    pub burst_type: u8,
    pub num_msgs: u8,
    pub fields: &'a [u8],
}

/// 16 × 2^`MAX_SLOT_CYCLE_INDEX` slots when `BCAST_INDEX` is 0, otherwise
/// 4 × (B + 3) slots with B = 16 × 2^`BCAST_INDEX`.
pub fn discard_window_slots(bcast_index: u8, max_slot_cycle_index: u8) -> u64 {
    if bcast_index == 0 {
        SLOTS_PER_CYCLE_UNIT << max_slot_cycle_index
    } else {
        PERIODIC_DISCARD_CYCLES
            * ((SLOTS_PER_CYCLE_UNIT << bcast_index) + BROADCAST_CYCLE_EXTRA_SLOTS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WEATHER: [u8; 5] = [0x01, 0x00, 0x00, 0x14, 0x01];
    const EMERGENCY: [u8; 5] = [0xC5, 0x00, 0x00, 0x01, 0x01];
    const FIELDS: [u8; 1] = [0x01];

    fn burst() -> BroadcastBurst<'static> {
        BroadcastBurst {
            msg_number: 1,
            burst_type: BURST_TYPE_SMS,
            num_msgs: 1,
            fields: &FIELDS,
        }
    }

    #[test]
    fn duplicate_inside_the_window_is_discarded() {
        let mut rx = BroadcastReception::default();
        let window = discard_window_slots(0, 0);
        assert!(rx.accept(&EMERGENCY, burst(), 0, window).is_ok());
        assert_eq!(
            rx.accept(&EMERGENCY, burst(), 15 * SLOT_CHIPS, window),
            Err(BroadcastDiscard::Duplicate)
        );
        assert!(
            rx.accept(&EMERGENCY, burst(), 16 * SLOT_CHIPS, window)
                .is_ok()
        );
    }

    #[test]
    fn disabled_category_is_discarded() {
        let mut rx = BroadcastReception::default();
        assert_eq!(
            rx.accept(&WEATHER, burst(), 0, 16),
            Err(BroadcastDiscard::CategoryDisabled)
        );
        let mut rx = BroadcastReception::with_categories(vec![service_category::LOCAL_WEATHER]);
        assert!(rx.accept(&WEATHER, burst(), 0, 16).is_ok());
    }

    #[test]
    fn segmented_or_empty_bursts_are_discarded() {
        let mut rx = BroadcastReception::default();
        let segmented = BroadcastBurst {
            num_msgs: 2,
            ..burst()
        };
        assert_eq!(
            rx.accept(&EMERGENCY, segmented, 0, 16),
            Err(BroadcastDiscard::Segmented)
        );
        let empty = BroadcastBurst {
            fields: &[],
            ..burst()
        };
        assert_eq!(
            rx.accept(&EMERGENCY, empty, 0, 16),
            Err(BroadcastDiscard::NoFields)
        );
    }

    #[test]
    fn broadcast_after_broadcast_done_is_discarded() {
        let mut rx = BroadcastReception::default();
        rx.on_general_page(true, 0);
        assert_eq!(
            rx.accept(&EMERGENCY, burst(), 0, 16),
            Err(BroadcastDiscard::AfterBroadcastDone)
        );
        rx.on_general_page(false, 0);
        assert!(rx.accept(&EMERGENCY, burst(), 0, 16).is_ok());
    }

    #[test]
    fn broadcast_done_does_not_carry_into_the_next_slot() {
        let mut rx = BroadcastReception::default();
        rx.on_general_page(true, 3 * SLOT_CHIPS + 10);
        assert!(
            rx.accept(&EMERGENCY, burst(), 4 * SLOT_CHIPS + 10, 16)
                .is_ok()
        );
    }

    #[test]
    fn window_follows_bcast_index() {
        assert_eq!(discard_window_slots(0, 1), 32);
        assert_eq!(discard_window_slots(1, 1), 4 * 35);
    }
}
