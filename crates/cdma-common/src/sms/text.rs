use super::{
    SmsCodecError,
    wire::{Reader, Writer},
};
use serde::{Deserialize, Serialize};

pub mod msg_encoding {
    pub const OCTET: u8 = 0x00;
    pub const IS91_EXT: u8 = 0x01;
    pub const ASCII_7BIT: u8 = 0x02;
    pub const IA5: u8 = 0x03;
    pub const UNICODE: u8 = 0x04;
    pub const SHIFT_JIS: u8 = 0x05;
    pub const KOREAN: u8 = 0x06;
    pub const LATIN_HEBREW: u8 = 0x07;
    pub const LATIN: u8 = 0x08;
    pub const GSM_7BIT: u8 = 0x09;
    pub const GSM_DCS: u8 = 0x0A;
}

pub fn decode_user_data(
    msg_encoding: u8,
    encoding_message_type: Option<u8>,
    num_fields: u8,
    bits: &[u8],
) -> String {
    use msg_encoding::*;
    match msg_encoding {
        OCTET | IS91_EXT => decode_octet_user_data(num_fields, bits),
        ASCII_7BIT | IA5 => decode_msb_7bit_user_data(num_fields, bits),
        UNICODE => decode_unicode_user_data(num_fields, bits),
        SHIFT_JIS | KOREAN => decode_octet_user_data(num_fields, bits),
        LATIN_HEBREW | LATIN => decode_latin1_user_data(num_fields, bits),
        GSM_7BIT => {
            // Septets packed LSB-first inside CHARi per 3GPP TS 23.038.
            decode_gsm7_user_data(num_fields, bits)
        }
        GSM_DCS => {
            // MESSAGE_TYPE specifies the SMS Data-Coding-Scheme.
            decode_gsm_dcs_user_data(encoding_message_type.unwrap_or(0), num_fields, bits)
        }
        _ => decode_octet_user_data(num_fields, bits),
    }
}

fn decode_msb_7bit_user_data(num_fields: u8, bits: &[u8]) -> String {
    let mut text = String::new();
    let mut offset = 0;
    for _ in 0..num_fields {
        if offset + 7 > bits.len() {
            break;
        }
        let ch = bits_to_u8(&bits[offset..offset + 7]);
        offset += 7;
        text.push(ch as char);
    }
    text
}

fn decode_latin1_user_data(num_fields: u8, bits: &[u8]) -> String {
    read_octets(bits, num_fields as usize)
        .into_iter()
        .map(|b| b as char)
        .collect()
}

fn decode_octet_user_data(num_fields: u8, bits: &[u8]) -> String {
    String::from_utf8_lossy(&read_octets(bits, num_fields as usize)).to_string()
}

fn decode_unicode_user_data(num_fields: u8, bits: &[u8]) -> String {
    char::decode_utf16(
        bits.chunks_exact(16)
            .take(usize::from(num_fields))
            .map(bits_to_u16),
    )
    .map(|value| value.unwrap_or(char::REPLACEMENT_CHARACTER))
    .collect()
}

fn decode_gsm_dcs_user_data(dcs: u8, num_fields: u8, bits: &[u8]) -> String {
    // General Data Coding indication: bits 3..2 select alphabet
    // 00 GSM 7-bit, 01 8-bit data, 10 UCS2. Other DCS groups are treated
    // conservatively as GSM 7-bit unless they explicitly select another alphabet.
    if dcs & 0xC0 == 0x00 {
        match (dcs >> 2) & 0x03 {
            0x00 => decode_gsm7_user_data(num_fields, bits),
            0x01 => decode_octet_user_data(num_fields, bits),
            0x02 => decode_unicode_user_data(num_fields, bits),
            _ => decode_gsm7_user_data(num_fields, bits),
        }
    } else {
        decode_gsm7_user_data(num_fields, bits)
    }
}

fn decode_gsm7_user_data(num_fields: u8, bits: &[u8]) -> String {
    let bytes = bits_to_packed_octets(bits);
    let mut text = String::new();
    let mut septet_index = 0usize;

    while septet_index < usize::from(num_fields) {
        let Some(septet) = read_gsm7_septet(&bytes, septet_index) else {
            break;
        };
        septet_index += 1;

        if septet == 0x1B {
            if septet_index >= usize::from(num_fields) {
                break;
            }
            let Some(extension) = read_gsm7_septet(&bytes, septet_index) else {
                break;
            };
            septet_index += 1;
            text.push(gsm7_extension_char(extension).unwrap_or('?'));
        } else {
            text.push(gsm7_default_char(septet).unwrap_or('?'));
        }
    }
    text
}

fn read_gsm7_septet(bytes: &[u8], septet_index: usize) -> Option<u8> {
    let bit_offset = septet_index.checked_mul(7)?;
    if bit_offset + 7 > bytes.len().checked_mul(8)? {
        return None;
    }

    let mut value = 0u8;
    for bit in 0..7 {
        let absolute = bit_offset + bit;
        let byte = bytes[absolute / 8];
        if ((byte >> (absolute % 8)) & 1) != 0 {
            value |= 1 << bit;
        }
    }
    Some(value)
}

fn read_octets(bits: &[u8], max_octets: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut offset = 0;
    for _ in 0..max_octets {
        if offset + 8 > bits.len() {
            break;
        }
        bytes.push(bits_to_u8(&bits[offset..offset + 8]));
        offset += 8;
    }
    bytes
}

fn bits_to_packed_octets(bits: &[u8]) -> Vec<u8> {
    bits.chunks(8)
        .map(|chunk| {
            let mut byte = 0u8;
            for (i, &bit) in chunk.iter().enumerate() {
                byte |= (bit & 1) << (7 - i);
            }
            byte
        })
        .collect()
}

fn gsm7_default_char(value: u8) -> Option<char> {
    let ch = match value {
        0x00 => '@',
        0x01 => '\u{00A3}',
        0x02 => '$',
        0x03 => '\u{00A5}',
        0x04 => '\u{00E8}',
        0x05 => '\u{00E9}',
        0x06 => '\u{00F9}',
        0x07 => '\u{00EC}',
        0x08 => '\u{00F2}',
        0x09 => '\u{00C7}',
        0x0A => '\n',
        0x0B => '\u{00D8}',
        0x0C => '\u{00F8}',
        0x0D => '\r',
        0x0E => '\u{00C5}',
        0x0F => '\u{00E5}',
        0x10 => '\u{0394}',
        0x11 => '_',
        0x12 => '\u{03A6}',
        0x13 => '\u{0393}',
        0x14 => '\u{039B}',
        0x15 => '\u{03A9}',
        0x16 => '\u{03A0}',
        0x17 => '\u{03A8}',
        0x18 => '\u{03A3}',
        0x19 => '\u{0398}',
        0x1A => '\u{039E}',
        0x1B => return None,
        0x1C => '\u{00C6}',
        0x1D => '\u{00E6}',
        0x1E => '\u{00DF}',
        0x1F => '\u{00C9}',
        0x20..=0x3F => value as char,
        0x40 => '\u{00A1}',
        0x41..=0x5A => value as char,
        0x5B => '\u{00C4}',
        0x5C => '\u{00D6}',
        0x5D => '\u{00D1}',
        0x5E => '\u{00DC}',
        0x5F => '\u{00A7}',
        0x60 => '\u{00BF}',
        0x61..=0x7A => value as char,
        0x7B => '\u{00E4}',
        0x7C => '\u{00F6}',
        0x7D => '\u{00F1}',
        0x7E => '\u{00FC}',
        0x7F => '\u{00E0}',
        _ => return None,
    };
    Some(ch)
}

fn gsm7_extension_char(value: u8) -> Option<char> {
    let ch = match value {
        0x0A => '\u{000C}',
        0x14 => '^',
        0x28 => '{',
        0x29 => '}',
        0x2F => '\\',
        0x3C => '[',
        0x3D => '~',
        0x3E => ']',
        0x40 => '|',
        0x65 => '\u{20AC}',
        _ => return None,
    };
    Some(ch)
}

fn bits_to_u8(bits: &[u8]) -> u8 {
    let mut v = 0u8;
    for &b in bits {
        v = (v << 1) | (b & 1);
    }
    v
}

fn bits_to_u16(bits: &[u8]) -> u16 {
    let mut v = 0u16;
    for &b in bits {
        v = (v << 1) | ((b & 1) as u16);
    }
    v
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MsgEncoding {
    Octet,
    Is91Ext,
    Ascii7,
    Ia5,
    Unicode,
    ShiftJis,
    Korean,
    LatinHebrew,
    Latin,
    Gsm7,
    GsmDcs,
    Unknown(u8),
}
impl MsgEncoding {
    pub fn code(self) -> u8 {
        match self {
            Self::Octet => 0,
            Self::Is91Ext => 1,
            Self::Ascii7 => 2,
            Self::Ia5 => 3,
            Self::Unicode => 4,
            Self::ShiftJis => 5,
            Self::Korean => 6,
            Self::LatinHebrew => 7,
            Self::Latin => 8,
            Self::Gsm7 => 9,
            Self::GsmDcs => 10,
            Self::Unknown(code) => code,
        }
    }
    pub fn from_code(code: u8) -> Self {
        match code {
            0 => Self::Octet,
            1 => Self::Is91Ext,
            2 => Self::Ascii7,
            3 => Self::Ia5,
            4 => Self::Unicode,
            5 => Self::ShiftJis,
            6 => Self::Korean,
            7 => Self::LatinHebrew,
            8 => Self::Latin,
            9 => Self::Gsm7,
            10 => Self::GsmDcs,
            code => Self::Unknown(code),
        }
    }
    pub fn is_text(self) -> bool {
        matches!(
            self,
            Self::Ascii7
                | Self::Ia5
                | Self::Unicode
                | Self::Latin
                | Self::LatinHebrew
                | Self::Gsm7
                | Self::GsmDcs
        )
    }
    fn width(self, message_type: Option<u8>) -> Result<usize, SmsCodecError> {
        match self {
            Self::Ascii7 | Self::Ia5 | Self::Gsm7 => Ok(7),
            Self::Unicode => Ok(16),
            Self::Is91Ext => match message_type {
                Some(0x82 | 0x83 | 0x85) => Ok(6),
                Some(0x84) => Ok(4),
                _ => Err(SmsCodecError::UnsupportedEncoding(self.code())),
            },
            Self::GsmDcs => match (message_type.unwrap_or(0) >> 2) & 3 {
                0 => Ok(7),
                2 => Ok(16),
                _ => Ok(8),
            },
            _ => Ok(8),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncodedUserData {
    pub encoding: MsgEncoding,
    pub encoding_message_type: Option<u8>,
    pub num_fields: u8,
    pub chari: Vec<u8>,
    pub chari_bits: usize,
}
impl EncodedUserData {
    pub fn octets(bytes: &[u8]) -> Result<Self, SmsCodecError> {
        Ok(Self {
            encoding: MsgEncoding::Octet,
            encoding_message_type: None,
            num_fields: super::wire::length("user data", bytes.len())?,
            chari: bytes.to_vec(),
            chari_bits: bytes.len() * 8,
        })
    }
    pub fn encode(&self) -> Result<Vec<u8>, SmsCodecError> {
        let mut writer = Writer::default();
        self.write(&mut writer, true)?;
        Ok(writer.finish())
    }
    pub fn decode(bytes: &[u8]) -> Result<Self, SmsCodecError> {
        Self::read(&mut Reader::new(bytes), true)
    }
    pub(super) fn write(
        &self,
        writer: &mut Writer,
        optional_type: bool,
    ) -> Result<(), SmsCodecError> {
        let width = self.encoding.width(self.encoding_message_type)?;
        if self.encoding.code() > 31 {
            return Err(SmsCodecError::UnsupportedEncoding(self.encoding.code()));
        }
        let required = usize::from(self.num_fields) * width;
        let packed_gsm = self.encoding == MsgEncoding::Gsm7
            || (self.encoding == MsgEncoding::GsmDcs && width == 7);
        let expected = if packed_gsm {
            required.div_ceil(8) * 8
        } else {
            required
        };
        if self.chari_bits != expected || self.chari.len() * 8 < expected {
            return Err(SmsCodecError::InvalidField {
                field: "CHARi length",
                value: self.chari_bits as u32,
            });
        }
        writer.put(u32::from(self.encoding.code()), 5);
        if optional_type && matches!(self.encoding, MsgEncoding::Is91Ext | MsgEncoding::GsmDcs) {
            writer.put(
                u32::from(self.encoding_message_type.ok_or(SmsCodecError::Truncated)?),
                8,
            );
        }
        writer.put(u32::from(self.num_fields), 8);
        writer.append(&self.chari, self.chari_bits);
        Ok(())
    }
    pub(super) fn read(
        reader: &mut Reader<'_>,
        optional_type: bool,
    ) -> Result<Self, SmsCodecError> {
        let encoding = MsgEncoding::from_code(reader.get(5)? as u8);
        let encoding_message_type =
            if optional_type && matches!(encoding, MsgEncoding::Is91Ext | MsgEncoding::GsmDcs) {
                Some(reader.get(8)? as u8)
            } else {
                None
            };
        let num_fields = reader.get(8)? as u8;
        let width = encoding.width(encoding_message_type)?;
        let required = usize::from(num_fields) * width;
        let packed_gsm =
            encoding == MsgEncoding::Gsm7 || (encoding == MsgEncoding::GsmDcs && width == 7);
        let chari_bits = if packed_gsm && reader.remaining() >= required.div_ceil(8) * 8 {
            required.div_ceil(8) * 8
        } else {
            required
        };
        let chari = reader.take(chari_bits)?;
        Ok(Self {
            encoding,
            encoding_message_type,
            num_fields,
            chari,
            chari_bits,
        })
    }
    pub fn text(&self) -> String {
        let bits = crate::bits::Bitstream::new_bytes(&self.chari);
        decode_user_data(
            self.encoding.code(),
            self.encoding_message_type,
            self.num_fields,
            bits.bits(),
        )
    }
}

fn gsm_code(character: char) -> Option<(u8, Option<u8>)> {
    for value in 0..=0x7f {
        if gsm7_default_char(value) == Some(character) {
            return Some((value, None));
        }
    }
    for value in 0..=0x7f {
        if gsm7_extension_char(value) == Some(character) {
            return Some((0x1b, Some(value)));
        }
    }
    None
}

pub fn fits(encoding: MsgEncoding, text: &str) -> bool {
    text.chars().all(|ch| match encoding {
        MsgEncoding::Ascii7 | MsgEncoding::Ia5 => {
            ch.is_ascii() && (!ch.is_ascii_control() || matches!(ch, '\r' | '\n'))
        }
        MsgEncoding::Latin => u32::from(ch) <= 0xff,
        MsgEncoding::Unicode => true,
        MsgEncoding::Gsm7 => gsm_code(ch).is_some(),
        _ => false,
    })
}

pub fn field_count(encoding: MsgEncoding, text: &str) -> usize {
    match encoding {
        MsgEncoding::Unicode => text.encode_utf16().count(),
        MsgEncoding::Gsm7 => text
            .chars()
            .map(|ch| {
                usize::from(gsm_code(ch).is_some_and(|(_, extension)| extension.is_some())) + 1
            })
            .sum(),
        _ => text.chars().count(),
    }
}

pub fn encode_text(encoding: MsgEncoding, text: &str) -> Result<EncodedUserData, SmsCodecError> {
    if !fits(encoding, text) {
        let character = text
            .chars()
            .find(|ch| !fits(encoding, &ch.to_string()))
            .unwrap_or('\0');
        return Err(SmsCodecError::Unencodable {
            encoding,
            character,
        });
    }
    let num_fields = super::wire::length("characters", field_count(encoding, text))?;
    let mut writer = Writer::default();
    match encoding {
        MsgEncoding::Ascii7 | MsgEncoding::Ia5 => {
            for ch in text.bytes() {
                writer.put(u32::from(ch), 7);
            }
        }
        MsgEncoding::Latin => {
            for ch in text.chars() {
                writer.put(u32::from(ch), 8);
            }
        }
        MsgEncoding::Unicode => {
            for unit in text.encode_utf16() {
                writer.put(u32::from(unit), 16);
            }
        }
        MsgEncoding::Gsm7 => {
            let mut septets = Vec::new();
            for ch in text.chars() {
                let (value, extension) = gsm_code(ch).ok_or(SmsCodecError::Unencodable {
                    encoding,
                    character: ch,
                })?;
                septets.push(value);
                septets.extend(extension);
            }
            let mut packed = vec![0; (septets.len() * 7).div_ceil(8)];
            for (index, value) in septets.iter().enumerate() {
                for shift in 0..7 {
                    let bit = index * 7 + shift;
                    packed[bit / 8] |= ((value >> shift) & 1) << (bit % 8);
                }
            }
            writer.append(&packed, packed.len() * 8);
        }
        _ => return Err(SmsCodecError::UnsupportedEncoding(encoding.code())),
    }
    let chari_bits = writer.bits;
    Ok(EncodedUserData {
        encoding,
        encoding_message_type: None,
        num_fields,
        chari: writer.finish(),
        chari_bits,
    })
}

pub fn encode_default_text(text: &str) -> Result<EncodedUserData, SmsCodecError> {
    encode_text(
        if fits(MsgEncoding::Ascii7, text) {
            MsgEncoding::Ascii7
        } else {
            MsgEncoding::Unicode
        },
        text,
    )
}

pub fn encode_text_with_header(
    encoding: MsgEncoding,
    text: &str,
    header: Option<&super::udh::UserDataHeader>,
) -> Result<EncodedUserData, SmsCodecError> {
    let Some(header) = header else {
        return encode_text(encoding, text);
    };
    let header = header.encode()?;
    let width = encoding.width(None)?;
    let overhead_fields = (header.len() * 8).div_ceil(width);
    let data = encode_text(encoding, text)?;
    let num_fields = super::wire::length(
        "characters with header",
        overhead_fields + usize::from(data.num_fields),
    )?;
    if encoding == MsgEncoding::Gsm7 {
        let mut chari = vec![0; (usize::from(num_fields) * 7).div_ceil(8)];
        chari[..header.len()].copy_from_slice(&header);
        for bit in 0..usize::from(data.num_fields) * 7 {
            let dest = overhead_fields * 7 + bit;
            chari[dest / 8] |= ((data.chari[bit / 8] >> (bit % 8)) & 1) << (dest % 8);
        }
        let chari_bits = chari.len() * 8;
        return Ok(EncodedUserData {
            encoding,
            encoding_message_type: None,
            num_fields,
            chari,
            chari_bits,
        });
    }
    let mut writer = Writer::default();
    writer.append(&header, header.len() * 8);
    for _ in header.len() * 8..overhead_fields * width {
        writer.put(0, 1);
    }
    writer.append(&data.chari, data.chari_bits);
    let chari_bits = writer.bits;
    Ok(EncodedUserData {
        encoding,
        encoding_message_type: None,
        num_fields,
        chari: writer.finish(),
        chari_bits,
    })
}

pub fn decode_text(
    data: &EncodedUserData,
    header_ind: bool,
) -> Result<(Option<super::udh::UserDataHeader>, String), SmsCodecError> {
    if !header_ind {
        return Ok((
            None,
            if data.encoding.is_text() {
                data.text()
            } else {
                String::new()
            },
        ));
    }
    let (header, header_length) = super::udh::UserDataHeader::decode(&data.chari)?;
    let width = data.encoding.width(data.encoding_message_type)?;
    let overhead_fields = (header_length * 8).div_ceil(width);
    let remaining = usize::from(data.num_fields)
        .checked_sub(overhead_fields)
        .ok_or(SmsCodecError::Truncated)?;
    let mut body = data.clone();
    body.num_fields = remaining as u8;
    if data.encoding == MsgEncoding::Gsm7 {
        let mut chari = vec![0; (remaining * 7).div_ceil(8)];
        for bit in 0..remaining * 7 {
            let source = overhead_fields * 7 + bit;
            if source / 8 >= data.chari.len() {
                return Err(SmsCodecError::Truncated);
            }
            chari[bit / 8] |= ((data.chari[source / 8] >> (source % 8)) & 1) << (bit % 8);
        }
        body.chari_bits = chari.len() * 8;
        body.chari = chari;
    } else {
        let mut reader = Reader::new(&data.chari);
        reader.take(overhead_fields * width)?;
        body.chari_bits = remaining * width;
        body.chari = reader.take(body.chari_bits)?;
    }
    Ok((
        Some(header),
        if body.encoding.is_text() {
            body.text()
        } else {
            String::new()
        },
    ))
}
