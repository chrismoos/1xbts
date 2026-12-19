//! C.S0015-B §4.5.1 HEADER_IND and the SMS user-data header.
use super::SmsCodecError;
use serde::{Deserialize, Serialize};

pub const IEI_CONCAT_8BIT: u8 = 0x00;
pub const IEI_PORTS_8BIT: u8 = 0x04;
pub const IEI_PORTS_16BIT: u8 = 0x05;
pub const IEI_CONCAT_16BIT: u8 = 0x08;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConcatInfo {
    pub reference: u16,
    pub total: u8,
    pub sequence: u8,
}
impl ConcatInfo {
    pub fn validate(self) -> Result<Self, SmsCodecError> {
        if self.total == 0 || self.sequence == 0 || self.sequence > self.total {
            return Err(SmsCodecError::InvalidField {
                field: "concatenation sequence",
                value: u32::from(self.sequence),
            });
        }
        Ok(self)
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeaderElement {
    pub identifier: u8,
    pub data: Vec<u8>,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserDataHeader {
    pub elements: Vec<HeaderElement>,
}
impl UserDataHeader {
    pub fn concatenation(info: ConcatInfo) -> Result<Self, SmsCodecError> {
        let info = info.validate()?;
        let element = if info.reference <= u16::from(u8::MAX) {
            HeaderElement {
                identifier: IEI_CONCAT_8BIT,
                data: vec![info.reference as u8, info.total, info.sequence],
            }
        } else {
            let mut data = info.reference.to_be_bytes().to_vec();
            data.extend([info.total, info.sequence]);
            HeaderElement {
                identifier: IEI_CONCAT_16BIT,
                data,
            }
        };
        Ok(Self {
            elements: vec![element],
        })
    }
    pub fn concat(&self) -> Result<Option<ConcatInfo>, SmsCodecError> {
        let mut found = None;
        for element in &self.elements {
            let info = match element.identifier {
                IEI_CONCAT_8BIT if element.data.len() == 3 => Some(ConcatInfo {
                    reference: u16::from(element.data[0]),
                    total: element.data[1],
                    sequence: element.data[2],
                }),
                IEI_CONCAT_16BIT if element.data.len() == 4 => Some(ConcatInfo {
                    reference: u16::from_be_bytes([element.data[0], element.data[1]]),
                    total: element.data[2],
                    sequence: element.data[3],
                }),
                IEI_CONCAT_8BIT | IEI_CONCAT_16BIT => return Err(SmsCodecError::Truncated),
                _ => None,
            };
            if let Some(info) = info {
                if found.is_some() {
                    return Err(SmsCodecError::DuplicateParameter(element.identifier));
                }
                found = Some(info.validate()?);
            }
        }
        Ok(found)
    }
    pub fn has_extended_content(&self) -> bool {
        self.elements
            .iter()
            .any(|e| !matches!(e.identifier, IEI_CONCAT_8BIT | IEI_CONCAT_16BIT))
    }
    pub fn encode(&self) -> Result<Vec<u8>, SmsCodecError> {
        self.concat()?;
        let mut body = Vec::new();
        for element in &self.elements {
            super::wire::tlv(&mut body, element.identifier, &element.data)?;
        }
        let mut bytes = vec![super::wire::length("user data header", body.len())?];
        bytes.extend(body);
        Ok(bytes)
    }
    pub fn decode(bytes: &[u8]) -> Result<(Self, usize), SmsCodecError> {
        let (&length, _) = bytes.split_first().ok_or(SmsCodecError::Truncated)?;
        let length = usize::from(length) + 1;
        if bytes.len() < length {
            return Err(SmsCodecError::Truncated);
        }
        let elements = super::wire::records(&bytes[1..length])?
            .into_iter()
            .map(|(identifier, data)| HeaderElement {
                identifier,
                data: data.to_vec(),
            })
            .collect();
        let header = Self { elements };
        header.concat()?;
        Ok((header, length))
    }
}
