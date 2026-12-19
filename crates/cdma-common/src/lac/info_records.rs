use crate::bits::Bitstream;
use crate::error::Error;

use super::paging_messages::{InfoRecordType, InformationRecord, PartyNumberRecord};

const RECORD_HEADER_BITS: usize = 16;
const MAX_RECORD_LEN: usize = u8::MAX as usize;
const MAX_PDU_PADDING_BITS: usize = 7;
const ASCII_MASK: u8 = 0x7f;

/// Ordered information records as they appear in AWIM, FWIM, FNM and the A1
/// MS Information Records IE. Each record is RECORD_TYPE(8) RECORD_LEN(8) and
/// RECORD_LEN octets (C.S0005-E 3.7.3.3.2.3 and 3.7.3.3.2.14).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InfoRecordList(pub Vec<InformationRecord>);

impl InfoRecordList {
    pub fn to_bits(&self) -> Result<Bitstream, Error> {
        let mut bits = Bitstream::new();
        for record in &self.0 {
            if record.data.len() > MAX_RECORD_LEN {
                return Err(format!(
                    "information record 0x{:02X} has {} octets, at most {MAX_RECORD_LEN} fit in RECORD_LEN",
                    record.record_type,
                    record.data.len()
                )
                .into());
            }
            bits.write_u8(record.record_type, 8);
            bits.write_u8(record.data.len() as u8, 8);
            for &byte in &record.data {
                bits.write_u8(byte, 8);
            }
        }
        Ok(bits)
    }

    /// Reads records until fewer than 16 bits remain, then requires zero padding.
    pub fn from_bits(bs: &mut Bitstream) -> Result<Self, Error> {
        let mut records = Vec::new();
        while bs.len() >= RECORD_HEADER_BITS {
            let record_type = bs.read_bits(8)? as u8;
            let record_len = bs.read_bits(8)? as usize;
            if bs.len() < record_len * 8 {
                return Err(format!(
                    "information record 0x{record_type:02X} needs {record_len} octets, {} bits remain",
                    bs.len()
                )
                .into());
            }
            let mut data = Vec::with_capacity(record_len);
            for _ in 0..record_len {
                data.push(bs.read_bits(8)? as u8);
            }
            records.push(InformationRecord { record_type, data });
        }
        if bs.len() > MAX_PDU_PADDING_BITS || bs.bits().iter().any(|bit| *bit != 0) {
            return Err("information record list ends in non-zero padding".into());
        }
        let rest = bs.len();
        if rest > 0 {
            bs.read_bits(rest)?;
        }
        Ok(Self(records))
    }

    pub fn first(&self, record_type: u8) -> Option<&InformationRecord> {
        self.0
            .iter()
            .find(|record| record.record_type == record_type)
    }

    pub fn push(&mut self, record: InformationRecord) {
        self.0.push(record);
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &InformationRecord> {
        self.0.iter()
    }
}

/// C.S0005-E Table 2.7.4-1, the record types a mobile may put in a flash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ReverseInfoRecordType {
    KeypadFacility = 0x03,
    CalledPartyNumber = 0x04,
    CallingPartyNumber = 0x05,
    ConnectedNumber = 0x0B,
    CalledPartySubaddress = 0x14,
    CallingPartySubaddress = 0x15,
    ConnectedSubaddress = 0x16,
    GlobalEmergencyCall = 0x20,
}

impl ReverseInfoRecordType {
    pub fn from_wire(raw: u8) -> Option<Self> {
        Some(match raw {
            0x03 => Self::KeypadFacility,
            0x04 => Self::CalledPartyNumber,
            0x05 => Self::CallingPartyNumber,
            0x0B => Self::ConnectedNumber,
            0x14 => Self::CalledPartySubaddress,
            0x15 => Self::CallingPartySubaddress,
            0x16 => Self::ConnectedSubaddress,
            0x20 => Self::GlobalEmergencyCall,
            _ => return None,
        })
    }
}

/// C.S0005-E 2.7.4.2. Each character is ASCII with the MSB cleared.
pub fn decode_keypad_facility(content: &[u8]) -> Result<String, Error> {
    if content.is_empty() {
        return Err("Keypad Facility record has no characters".into());
    }
    if content.iter().any(|&byte| byte & !ASCII_MASK != 0) {
        return Err("Keypad Facility character has its MSB set".into());
    }
    Ok(content.iter().map(|&byte| byte as char).collect())
}

pub fn encode_keypad_facility(chars: &str) -> Result<Vec<u8>, Error> {
    if chars.is_empty() || chars.len() > MAX_RECORD_LEN {
        return Err(format!("Keypad Facility takes 1 to {MAX_RECORD_LEN} characters").into());
    }
    if !chars.is_ascii() {
        return Err("Keypad Facility characters must be ASCII".into());
    }
    Ok(chars.bytes().collect())
}

/// C.S0005-E 2.7.4.3. NUMBER_TYPE(3) NUMBER_PLAN(4) CHARi(8)* RESERVED(1), the
/// same layout as the forward Called Party Number record.
pub fn decode_reverse_called_party_number(content: &[u8]) -> Result<PartyNumberRecord, Error> {
    super::paging_messages::decode_party_number_content(InfoRecordType::CalledPartyNumber, content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keypad_facility_round_trip() {
        let content = encode_keypad_facility("5551234").unwrap();
        assert_eq!(content, [0x35, 0x35, 0x35, 0x31, 0x32, 0x33, 0x34]);
        assert_eq!(decode_keypad_facility(&content).unwrap(), "5551234");
        assert!(decode_keypad_facility(&[0xB5]).is_err());
    }

    #[test]
    fn record_list_round_trips_and_rejects_non_zero_padding() {
        let list = InfoRecordList(vec![InformationRecord {
            record_type: ReverseInfoRecordType::KeypadFacility as u8,
            data: b"2".to_vec(),
        }]);
        let mut bits = list.to_bits().unwrap();
        assert_eq!(bits.to_packed_bytes(), [0x03, 0x01, 0x32]);
        bits.write_u8(0, 3);
        assert_eq!(InfoRecordList::from_bits(&mut bits).unwrap(), list);

        let mut padded = list.to_bits().unwrap();
        padded.write_u8(1, 3);
        assert!(InfoRecordList::from_bits(&mut padded).is_err());
    }

    #[test]
    fn reverse_called_party_number_decodes_digits() {
        let mut bits = Bitstream::new();
        bits.write_u8(0, 3);
        bits.write_u8(1, 4);
        for &digit in b"5551234" {
            bits.write_u8(digit, 8);
        }
        bits.write_u8(0, 1);
        let record = decode_reverse_called_party_number(&bits.to_packed_bytes()).unwrap();
        assert_eq!((record.number_plan, record.digits.as_str()), (1, "5551234"));
    }
}
