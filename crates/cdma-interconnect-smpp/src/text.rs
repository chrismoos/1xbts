use smpp_core::{
    MessageBody,
    text::{IA5, UCS2},
};

pub(crate) fn encode(text: &str) -> (u8, Vec<u8>) {
    if text.is_ascii() {
        (IA5, text.as_bytes().to_vec())
    } else {
        (
            UCS2,
            text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
        )
    }
}
pub(crate) fn decode(body: &MessageBody) -> smpp_core::Result<String> {
    if body.data_coding != UCS2 {
        return smpp_core::text::decode(body);
    }
    if !body.text.len().is_multiple_of(std::mem::size_of::<u16>()) {
        return Err(smpp_core::Error::InvalidValue {
            context: "SMPP text",
            reason: "odd UTF-16 byte count",
        });
    }
    let units = body
        .text
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]));
    Ok(char::decode_utf16(units)
        .map(|result| result.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unicode_supports_surrogate_pairs_and_rejects_truncated_octets() {
        for text in ["Hello", "Zażółć gęślą jaźń 你好 😀", "👩‍💻"] {
            let (data_coding, text_bytes) = encode(text);
            let body = MessageBody {
                data_coding,
                text: text_bytes,
                ..Default::default()
            };
            assert_eq!(decode(&body).unwrap(), text);
        }
        assert!(
            decode(&MessageBody {
                data_coding: UCS2,
                text: vec![0],
                ..Default::default()
            })
            .is_err()
        );
    }
}

pub(crate) fn strip_header(
    body: &mut MessageBody,
) -> smpp_core::Result<Option<cdma_interconnect::ConcatPart>> {
    let invalid = || smpp_core::Error::InvalidValue {
        context: "SMPP concatenation",
        reason: "invalid multipart header",
    };
    let mut concat = match (body.sar_reference, body.sar_total, body.sar_sequence) {
        (Some(reference), Some(total), Some(sequence)) => Some(cdma_interconnect::ConcatPart {
            reference,
            total,
            sequence,
        }),
        (None, None, None) => None,
        _ => return Err(invalid()),
    };
    if body.esm_class & smpp_core::esm_class::UDHI != 0 {
        let size = usize::from(*body.text.first().ok_or_else(invalid)?) + 1;
        if size > body.text.len() {
            return Err(invalid());
        }
        let mut offset = 1;
        while offset < size {
            if offset + 2 > size {
                return Err(invalid());
            }
            let id = body.text[offset];
            let length = usize::from(body.text[offset + 1]);
            offset += 2;
            if offset + length > size {
                return Err(invalid());
            }
            let data = &body.text[offset..offset + length];
            offset += length;
            let part = match (id, length) {
                (0, 3) => Some(cdma_interconnect::ConcatPart {
                    reference: u16::from(data[0]),
                    total: data[1],
                    sequence: data[2],
                }),
                (8, 4) => Some(cdma_interconnect::ConcatPart {
                    reference: u16::from_be_bytes([data[0], data[1]]),
                    total: data[2],
                    sequence: data[3],
                }),
                (0 | 8, _) => return Err(invalid()),
                _ => None,
            };
            if let Some(part) = part {
                if concat.is_some() {
                    return Err(invalid());
                }
                concat = Some(part);
            }
        }
        body.text.drain(..size);
    }
    if concat
        .is_some_and(|part| part.total == 0 || part.sequence == 0 || part.sequence > part.total)
    {
        return Err(invalid());
    }
    Ok(concat)
}

#[cfg(test)]
mod concatenation_tests {
    use super::*;
    #[test]
    fn removes_udh_before_unicode_decode_and_accepts_sar() {
        let mut bytes = vec![5, 0, 3, 42, 2, 1];
        bytes.extend("你好 😀".encode_utf16().flat_map(u16::to_be_bytes));
        let mut body = MessageBody {
            data_coding: UCS2,
            esm_class: smpp_core::esm_class::UDHI,
            text: bytes,
            ..Default::default()
        };
        assert_eq!(
            strip_header(&mut body).unwrap(),
            Some(cdma_interconnect::ConcatPart {
                reference: 42,
                total: 2,
                sequence: 1
            })
        );
        assert_eq!(decode(&body).unwrap(), "你好 😀");
        let mut sar = MessageBody {
            sar_reference: Some(256),
            sar_total: Some(2),
            sar_sequence: Some(2),
            text: b"last".to_vec(),
            ..Default::default()
        };
        assert_eq!(strip_header(&mut sar).unwrap().unwrap().reference, 256);
        assert_eq!(sar.text, b"last");
    }
    #[test]
    fn rejects_missing_conflicting_and_out_of_range_part_metadata() {
        for mut body in [
            MessageBody {
                sar_reference: Some(42),
                ..Default::default()
            },
            MessageBody {
                sar_reference: Some(42),
                sar_total: Some(2),
                sar_sequence: Some(3),
                ..Default::default()
            },
            MessageBody {
                esm_class: smpp_core::esm_class::UDHI,
                text: vec![5, 0, 3],
                ..Default::default()
            },
            MessageBody {
                esm_class: smpp_core::esm_class::UDHI,
                text: vec![5, 0, 3, 42, 2, 1],
                sar_reference: Some(42),
                sar_total: Some(2),
                sar_sequence: Some(1),
                ..Default::default()
            },
        ] {
            assert!(strip_header(&mut body).is_err());
        }
    }
}
