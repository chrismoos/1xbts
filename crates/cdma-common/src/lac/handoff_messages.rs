//! Forward traffic channel messages that change the mobile station's Active
//! Set and neighbor list during a call.

use crate::bits::Bitstream;

const HDM_SEQ_BITS: usize = 2;
const ACTION_TIME_BITS: usize = 6;
const PILOT_PN_BITS: usize = 9;
const OCTET_BITS: usize = 8;

const UHDM_FPC_SUBCHAN_GAIN_BITS: usize = 5;
const UHDM_CH_IND_BITS: usize = 3;
/// CH_IND for a Fundamental Channel, with the continuous Reverse Pilot
/// Channel above RC2 (C.S0005 Table 3.7.3.3.2.36-1).
const UHDM_CH_IND_FCH: u8 = 0b101;
const UHDM_ACTIVE_SET_REC_LEN_BITS: usize = 8;
const UHDM_NUM_PILOTS_BITS: usize = 3;
const UHDM_CODE_CHAN_FCH_BITS: usize = 11;
const UHDM_QOF_MASK_ID_BITS: usize = 2;
const UHDM_REV_PWR_CNTL_DELAY_BITS: usize = 2;
/// Protocol revision from which the message has fields after
/// REV_PWR_CNTL_DELAY.
const UHDM_TRAILER_P_REV: u8 = 7;
/// Every field after REV_PWR_CNTL_DELAY is either a one-bit indicator or is
/// included only when an indicator is set. Zeros select no optional field in
/// any revision, and this many cover the indicators through C.S0005-E.
const UHDM_TRAILER_ZERO_BITS: usize = 32;
pub const UHDM_MAX_PILOTS: usize = 6;

const EHDM_ADD_LENGTH_BITS: usize = 3;
const EHDM_CODE_CHAN_BITS: usize = 8;
const EHDM_PILOT_RECORD_BITS: usize = PILOT_PN_BITS + 1 + EHDM_CODE_CHAN_BITS;

const NLUM_PILOT_INC_BITS: usize = 4;
pub const NLUM_MAX_NEIGHBORS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveSetPilot {
    /// Pilot PN offset in units of 64 chips.
    pub pilot_pn: u16,
    /// The pilot's power control bits equal those of the pilot listed before
    /// it. Pilots of different base stations send independent bits.
    pub pwr_comb_ind: bool,
    /// Walsh code of the Forward Fundamental Channel on this pilot.
    pub code_chan: u16,
}

/// Which Handoff Direction Message a mobile station can decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffDirectionKind {
    /// Extended Handoff Direction Message (C.S0005 3.7.3.3.2.17).
    Extended,
    /// Universal Handoff Direction Message (C.S0005 3.7.3.3.2.36).
    Universal,
}

impl HandoffDirectionKind {
    /// Lowest P_REV_IN_USE whose mobile stations decode the Universal Handoff
    /// Direction Message.
    pub const UNIVERSAL_MIN_P_REV: u8 = 6;

    pub fn for_p_rev_in_use(p_rev_in_use: u8) -> Self {
        if p_rev_in_use >= Self::UNIVERSAL_MIN_P_REV {
            Self::Universal
        } else {
            Self::Extended
        }
    }
}

/// A Handoff Direction Message for a soft handoff: the Active Set changes and
/// every other call parameter stays as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffDirectionMessage {
    pub kind: HandoffDirectionKind,
    /// System Time in units of 80 ms modulo 64 at which the handoff takes
    /// effect, or `None` for the implicit action time.
    pub action_time: Option<u8>,
    pub hdm_seq: u8,
    pub pilots: Vec<ActiveSetPilot>,
    /// Universal only. In units of 0.25 dB.
    pub fpc_subchan_gain: u8,
    /// Universal only.
    pub rev_fch_gating_mode: bool,
    /// Universal only. Sets how many zero bits follow the last release 0
    /// field.
    pub p_rev_in_use: u8,
}

impl HandoffDirectionMessage {
    pub fn to_ftch_sdu(&self) -> Result<Bitstream, String> {
        if self.pilots.is_empty() {
            return Err("Handoff Direction Message needs at least one pilot".to_string());
        }
        if self.hdm_seq >= 1 << HDM_SEQ_BITS {
            return Err(format!("HDM_SEQ {} exceeds 2 bits", self.hdm_seq));
        }
        if self.pilots[0].pwr_comb_ind {
            return Err("PWR_COMB_IND of the first pilot must be 0".to_string());
        }
        for pilot in &self.pilots {
            if pilot.pilot_pn >= 1 << PILOT_PN_BITS {
                return Err(format!("PILOT_PN {} exceeds 9 bits", pilot.pilot_pn));
            }
        }
        match self.kind {
            HandoffDirectionKind::Extended => self.encode_extended(),
            HandoffDirectionKind::Universal => self.encode_universal(),
        }
    }

    fn encode_extended(&self) -> Result<Bitstream, String> {
        let mut bs = Bitstream::new();
        bs.write_u8(u8::from(self.action_time.is_some()), 1); // USE_TIME
        bs.write_u8(self.action_time.unwrap_or(0), ACTION_TIME_BITS);
        bs.write_u8(self.hdm_seq, HDM_SEQ_BITS);
        bs.write_u8(0, 1); // SEARCH_INCLUDED
        bs.write_u8(0, 1); // HARD_INCLUDED
        bs.write_u8(0, EHDM_ADD_LENGTH_BITS);
        for pilot in &self.pilots {
            if pilot.code_chan >= 1 << EHDM_CODE_CHAN_BITS {
                return Err(format!("CODE_CHAN {} exceeds 8 bits", pilot.code_chan));
            }
            bs.write_u32(u32::from(pilot.pilot_pn), PILOT_PN_BITS);
            bs.write_u8(u8::from(pilot.pwr_comb_ind), 1);
            bs.write_u32(u32::from(pilot.code_chan), EHDM_CODE_CHAN_BITS);
        }
        Ok(bs)
    }

    fn encode_universal(&self) -> Result<Bitstream, String> {
        if self.pilots.len() > UHDM_MAX_PILOTS {
            return Err(format!(
                "Universal Handoff Direction Message holds at most {UHDM_MAX_PILOTS} pilots"
            ));
        }
        if self.fpc_subchan_gain >= 1 << UHDM_FPC_SUBCHAN_GAIN_BITS {
            return Err(format!(
                "FPC_SUBCHAN_GAIN {} exceeds 5 bits",
                self.fpc_subchan_gain
            ));
        }
        let mut active_set = Bitstream::new();
        active_set.write_u8(self.pilots.len() as u8, UHDM_NUM_PILOTS_BITS);
        active_set.write_u8(0, 1); // SRCH_OFFSET_INCL
        for pilot in &self.pilots {
            if pilot.code_chan >= 1 << UHDM_CODE_CHAN_FCH_BITS {
                return Err(format!("CODE_CHAN_FCH {} exceeds 11 bits", pilot.code_chan));
            }
            active_set.write_u32(u32::from(pilot.pilot_pn), PILOT_PN_BITS);
            active_set.write_u8(0, 1); // ADD_PILOT_REC_INCL
            active_set.write_u8(u8::from(pilot.pwr_comb_ind), 1);
            active_set.write_u32(u32::from(pilot.code_chan), UHDM_CODE_CHAN_FCH_BITS);
            active_set.write_u8(0, UHDM_QOF_MASK_ID_BITS);
        }
        let reserved = (OCTET_BITS - active_set.len() % OCTET_BITS) % OCTET_BITS;
        active_set.write_u8(0, reserved);

        let mut bs = Bitstream::new();
        bs.write_u8(u8::from(self.action_time.is_some()), 1); // USE_TIME
        if let Some(action_time) = self.action_time {
            bs.write_u8(action_time, ACTION_TIME_BITS);
        }
        bs.write_u8(self.hdm_seq, HDM_SEQ_BITS);
        bs.write_u8(0, 1); // PARMS_INCL
        bs.write_u8(0, 1); // SEARCH_INCLUDED
        bs.write_u8(0, 1); // EXTRA_PARMS
        bs.write_u8(0, 1); // USE_PWR_CNTL_STEP
        bs.write_u8(0, 1); // CLEAR_RETRY_DELAY
        bs.write_u8(0, 1); // SCH_INCL
        bs.write_u8(self.fpc_subchan_gain, UHDM_FPC_SUBCHAN_GAIN_BITS);
        bs.write_u8(0, 1); // USE_PC_TIME
        bs.write_u8(UHDM_CH_IND_FCH, UHDM_CH_IND_BITS);
        bs.write_u8(
            (active_set.len() / OCTET_BITS) as u8,
            UHDM_ACTIVE_SET_REC_LEN_BITS,
        );
        bs.extend(&active_set);
        bs.write_u8(u8::from(self.rev_fch_gating_mode), 1);
        if self.rev_fch_gating_mode {
            bs.write_u8(0, 1); // REV_PWR_CNTL_DELAY_INCL
        }
        if self.p_rev_in_use >= UHDM_TRAILER_P_REV {
            bs.write_u32(0, UHDM_TRAILER_ZERO_BITS);
        }
        Ok(bs)
    }

    /// Decodes the message this module encodes. A message that changes
    /// search, hard handoff or Supplemental Channel parameters is an error.
    pub fn from_ftch_sdu(kind: HandoffDirectionKind, bs: &mut Bitstream) -> Result<Self, String> {
        match kind {
            HandoffDirectionKind::Extended => Self::decode_extended(bs),
            HandoffDirectionKind::Universal => Self::decode_universal(bs),
        }
    }

    fn decode_extended(bs: &mut Bitstream) -> Result<Self, String> {
        let use_time = read(bs, 1, "USE_TIME")? != 0;
        let action_time = read(bs, ACTION_TIME_BITS, "ACTION_TIME")? as u8;
        let hdm_seq = read(bs, HDM_SEQ_BITS, "HDM_SEQ")? as u8;
        if read(bs, 1, "SEARCH_INCLUDED")? != 0 {
            return Err("EHDM search parameters are not supported".to_string());
        }
        if read(bs, 1, "HARD_INCLUDED")? != 0 {
            return Err("EHDM hard handoff parameters are not supported".to_string());
        }
        let add_length = read(bs, EHDM_ADD_LENGTH_BITS, "ADD_LENGTH")? as usize;
        if bs.len() < add_length * OCTET_BITS {
            return Err("EHDM additional fields exceed the message".to_string());
        }
        bs.drain(0..add_length * OCTET_BITS);
        let mut pilots = Vec::new();
        while bs.len() >= EHDM_PILOT_RECORD_BITS {
            pilots.push(ActiveSetPilot {
                pilot_pn: read(bs, PILOT_PN_BITS, "PILOT_PN")? as u16,
                pwr_comb_ind: read(bs, 1, "PWR_COMB_IND")? != 0,
                code_chan: read(bs, EHDM_CODE_CHAN_BITS, "CODE_CHAN")? as u16,
            });
        }
        if pilots.is_empty() {
            return Err("EHDM has no pilot record".to_string());
        }
        Ok(Self {
            kind: HandoffDirectionKind::Extended,
            action_time: use_time.then_some(action_time),
            hdm_seq,
            pilots,
            fpc_subchan_gain: 0,
            rev_fch_gating_mode: false,
            p_rev_in_use: 0,
        })
    }

    fn decode_universal(bs: &mut Bitstream) -> Result<Self, String> {
        let use_time = read(bs, 1, "USE_TIME")? != 0;
        let action_time = if use_time {
            Some(read(bs, ACTION_TIME_BITS, "ACTION_TIME")? as u8)
        } else {
            None
        };
        let hdm_seq = read(bs, HDM_SEQ_BITS, "HDM_SEQ")? as u8;
        for field in [
            "PARMS_INCL",
            "SEARCH_INCLUDED",
            "EXTRA_PARMS",
            "USE_PWR_CNTL_STEP",
        ] {
            if read(bs, 1, field)? != 0 {
                return Err(format!("UHDM {field}=1 is not supported"));
            }
        }
        read(bs, 1, "CLEAR_RETRY_DELAY")?;
        if read(bs, 1, "SCH_INCL")? != 0 {
            return Err("UHDM Supplemental Channel parameters are not supported".to_string());
        }
        let fpc_subchan_gain = read(bs, UHDM_FPC_SUBCHAN_GAIN_BITS, "FPC_SUBCHAN_GAIN")? as u8;
        if read(bs, 1, "USE_PC_TIME")? != 0 {
            read(bs, ACTION_TIME_BITS, "PC_ACTION_TIME")?;
        }
        let ch_ind = read(bs, UHDM_CH_IND_BITS, "CH_IND")? as u8;
        if ch_ind != UHDM_CH_IND_FCH {
            return Err(format!("UHDM CH_IND {ch_ind:03b} is not supported"));
        }
        let record_bits =
            read(bs, UHDM_ACTIVE_SET_REC_LEN_BITS, "ACTIVE_SET_REC_LEN")? as usize * OCTET_BITS;
        if bs.len() < record_bits {
            return Err("UHDM Active Set record exceeds the message".to_string());
        }
        let mut record = bs.drain(0..record_bits);
        let num_pilots = read(&mut record, UHDM_NUM_PILOTS_BITS, "NUM_PILOTS")? as usize;
        if read(&mut record, 1, "SRCH_OFFSET_INCL")? != 0 {
            return Err("UHDM SRCH_OFFSET is not supported".to_string());
        }
        let mut pilots = Vec::with_capacity(num_pilots);
        for _ in 0..num_pilots {
            let pilot_pn = read(&mut record, PILOT_PN_BITS, "PILOT_PN")? as u16;
            if read(&mut record, 1, "ADD_PILOT_REC_INCL")? != 0 {
                return Err("UHDM additional pilot records are not supported".to_string());
            }
            let pwr_comb_ind = read(&mut record, 1, "PWR_COMB_IND")? != 0;
            let code_chan = read(&mut record, UHDM_CODE_CHAN_FCH_BITS, "CODE_CHAN_FCH")? as u16;
            read(&mut record, UHDM_QOF_MASK_ID_BITS, "QOF_MASK_ID_FCH")?;
            pilots.push(ActiveSetPilot {
                pilot_pn,
                pwr_comb_ind,
                code_chan,
            });
        }
        if pilots.is_empty() {
            return Err("UHDM has no pilot record".to_string());
        }
        let rev_fch_gating_mode = read(bs, 1, "REV_FCH_GATING_MODE")? != 0;
        if rev_fch_gating_mode && read(bs, 1, "REV_PWR_CNTL_DELAY_INCL")? != 0 {
            read(bs, UHDM_REV_PWR_CNTL_DELAY_BITS, "REV_PWR_CNTL_DELAY")?;
        }
        let p_rev_in_use = if bs.len() >= UHDM_TRAILER_ZERO_BITS {
            UHDM_TRAILER_P_REV
        } else {
            HandoffDirectionKind::UNIVERSAL_MIN_P_REV
        };
        Ok(Self {
            kind: HandoffDirectionKind::Universal,
            action_time,
            hdm_seq,
            pilots,
            fpc_subchan_gain,
            rev_fch_gating_mode,
            p_rev_in_use,
        })
    }
}

/// Neighbor List Update Message (C.S0005 3.7.3.3.2.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeighborListUpdateMessage {
    pub pilot_inc: u8,
    /// Neighbor pilot PN offsets in units of 64 chips.
    pub neighbor_pns: Vec<u16>,
}

impl NeighborListUpdateMessage {
    pub fn to_ftch_sdu(&self) -> Result<Bitstream, String> {
        if self.neighbor_pns.is_empty() || self.neighbor_pns.len() > NLUM_MAX_NEIGHBORS {
            return Err(format!(
                "Neighbor List Update Message holds 1 to {NLUM_MAX_NEIGHBORS} neighbors, got {}",
                self.neighbor_pns.len()
            ));
        }
        if self.pilot_inc >= 1 << NLUM_PILOT_INC_BITS {
            return Err(format!("PILOT_INC {} exceeds 4 bits", self.pilot_inc));
        }
        let mut bs = Bitstream::new();
        bs.write_u8(self.pilot_inc, NLUM_PILOT_INC_BITS);
        for &pn in &self.neighbor_pns {
            if pn >= 1 << PILOT_PN_BITS {
                return Err(format!("NGHBR_PN {pn} exceeds 9 bits"));
            }
            bs.write_u32(u32::from(pn), PILOT_PN_BITS);
        }
        Ok(bs)
    }

    pub fn from_ftch_sdu(bs: &mut Bitstream) -> Result<Self, String> {
        let pilot_inc = read(bs, NLUM_PILOT_INC_BITS, "PILOT_INC")? as u8;
        let mut neighbor_pns = Vec::new();
        while bs.len() >= PILOT_PN_BITS && neighbor_pns.len() < NLUM_MAX_NEIGHBORS {
            neighbor_pns.push(read(bs, PILOT_PN_BITS, "NGHBR_PN")? as u16);
        }
        if neighbor_pns.is_empty() {
            return Err("NLUM has no neighbor".to_string());
        }
        Ok(Self {
            pilot_inc,
            neighbor_pns,
        })
    }
}

fn read(bs: &mut Bitstream, bits: usize, field: &str) -> Result<u64, String> {
    if bits == 0 {
        return Ok(0);
    }
    bs.read_bits(bits)
        .map_err(|error| format!("{field}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bit_string(bs: &Bitstream) -> String {
        bs.bits().iter().map(|bit| char::from(b'0' + bit)).collect()
    }

    fn two_pilots(kind: HandoffDirectionKind) -> HandoffDirectionMessage {
        HandoffDirectionMessage {
            kind,
            action_time: None,
            hdm_seq: 2,
            pilots: vec![
                ActiveSetPilot {
                    pilot_pn: 4,
                    pwr_comb_ind: false,
                    code_chan: 10,
                },
                ActiveSetPilot {
                    pilot_pn: 12,
                    pwr_comb_ind: false,
                    code_chan: 33,
                },
            ],
            fpc_subchan_gain: 12,
            rev_fch_gating_mode: false,
            p_rev_in_use: 6,
        }
    }

    #[test]
    fn universal_handoff_direction_matches_the_field_table() {
        let sdu = two_pilots(HandoffDirectionKind::Universal)
            .to_ftch_sdu()
            .unwrap();
        let expected = [
            "0",           // USE_TIME
            "10",          // HDM_SEQ
            "0",           // PARMS_INCL
            "0",           // SEARCH_INCLUDED
            "0",           // EXTRA_PARMS
            "0",           // USE_PWR_CNTL_STEP
            "0",           // CLEAR_RETRY_DELAY
            "0",           // SCH_INCL
            "01100",       // FPC_SUBCHAN_GAIN
            "0",           // USE_PC_TIME
            "101",         // CH_IND
            "00000111",    // ACTIVE_SET_REC_LEN
            "010",         // NUM_PILOTS
            "0",           // SRCH_OFFSET_INCL
            "000000100",   // PILOT_PN
            "0",           // ADD_PILOT_REC_INCL
            "0",           // PWR_COMB_IND
            "00000001010", // CODE_CHAN_FCH
            "00",          // QOF_MASK_ID_FCH
            "000001100",   // PILOT_PN
            "0",           // ADD_PILOT_REC_INCL
            "0",           // PWR_COMB_IND
            "00000100001", // CODE_CHAN_FCH
            "00",          // QOF_MASK_ID_FCH
            "0000",        // RESERVED
            "0",           // REV_FCH_GATING_MODE
        ]
        .concat();
        assert_eq!(bit_string(&sdu), expected);
    }

    #[test]
    fn extended_handoff_direction_matches_the_field_table() {
        let sdu = two_pilots(HandoffDirectionKind::Extended)
            .to_ftch_sdu()
            .unwrap();
        let expected = [
            "0",         // USE_TIME
            "000000",    // ACTION_TIME
            "10",        // HDM_SEQ
            "0",         // SEARCH_INCLUDED
            "0",         // HARD_INCLUDED
            "000",       // ADD_LENGTH
            "000000100", // PILOT_PN
            "0",         // PWR_COMB_IND
            "00001010",  // CODE_CHAN
            "000001100", // PILOT_PN
            "0",         // PWR_COMB_IND
            "00100001",  // CODE_CHAN
        ]
        .concat();
        assert_eq!(bit_string(&sdu), expected);
    }

    #[test]
    fn handoff_direction_round_trips_with_octet_padding() {
        for kind in [
            HandoffDirectionKind::Universal,
            HandoffDirectionKind::Extended,
        ] {
            let mut message = two_pilots(kind);
            message.action_time = Some(37);
            message.rev_fch_gating_mode = kind == HandoffDirectionKind::Universal;
            let mut sdu = message.to_ftch_sdu().unwrap();
            let padding = (OCTET_BITS - sdu.len() % OCTET_BITS) % OCTET_BITS;
            sdu.write_u8(0, padding);
            let decoded = HandoffDirectionMessage::from_ftch_sdu(kind, &mut sdu).unwrap();
            if kind == HandoffDirectionKind::Extended {
                message.fpc_subchan_gain = 0;
                message.p_rev_in_use = 0;
            }
            assert_eq!(decoded, message);
        }
    }

    #[test]
    fn a_later_revision_gets_zeroed_trailing_indicators() {
        let mut message = two_pilots(HandoffDirectionKind::Universal);
        let base = message.to_ftch_sdu().unwrap().len();
        message.p_rev_in_use = 7;
        let mut sdu = message.to_ftch_sdu().unwrap();
        assert_eq!(sdu.len(), base + UHDM_TRAILER_ZERO_BITS);
        assert!(sdu.bits()[base..].iter().all(|bit| *bit == 0));
        let decoded =
            HandoffDirectionMessage::from_ftch_sdu(HandoffDirectionKind::Universal, &mut sdu)
                .unwrap();
        assert_eq!(decoded, message);
    }

    #[test]
    fn the_message_kind_follows_the_protocol_revision_in_use() {
        assert_eq!(
            HandoffDirectionKind::for_p_rev_in_use(6),
            HandoffDirectionKind::Universal
        );
        assert_eq!(
            HandoffDirectionKind::for_p_rev_in_use(5),
            HandoffDirectionKind::Extended
        );
        assert_eq!(
            HandoffDirectionKind::for_p_rev_in_use(1),
            HandoffDirectionKind::Extended
        );
    }

    #[test]
    fn invalid_handoff_direction_fields_are_rejected() {
        let mut message = two_pilots(HandoffDirectionKind::Universal);
        message.pilots[0].pwr_comb_ind = true;
        assert!(message.to_ftch_sdu().is_err());
        let mut message = two_pilots(HandoffDirectionKind::Extended);
        message.pilots[1].code_chan = 256;
        assert!(message.to_ftch_sdu().is_err());
        let mut message = two_pilots(HandoffDirectionKind::Universal);
        message.pilots.clear();
        assert!(message.to_ftch_sdu().is_err());
    }

    #[test]
    fn neighbor_list_update_matches_the_field_table() {
        let message = NeighborListUpdateMessage {
            pilot_inc: 4,
            neighbor_pns: vec![4, 12],
        };
        let mut sdu = message.to_ftch_sdu().unwrap();
        assert_eq!(bit_string(&sdu), "0100000000100000001100");
        sdu.write_u8(0, 2);
        assert_eq!(
            NeighborListUpdateMessage::from_ftch_sdu(&mut sdu).unwrap(),
            message
        );
    }
}
