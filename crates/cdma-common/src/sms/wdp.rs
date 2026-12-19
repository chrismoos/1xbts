//! WAP-259 §6.5 WDP SMS segmentation. Port numbers occur in segment zero only.
use super::SmsCodecError;

const WDP_MESSAGE_TYPE: u8 = 0;
const WDP_HEADER_OCTETS: usize = 3;
const WDP_PORTS_OCTETS: usize = 4;
pub const WDP_FIRST_HEADER_OCTETS: usize = WDP_HEADER_OCTETS + WDP_PORTS_OCTETS;

pub fn segment_datagram(
    payload: &[u8],
    segment_octets: usize,
    max_segments: usize,
) -> Result<Vec<Vec<u8>>, SmsCodecError> {
    if payload.len() <= segment_octets {
        return Ok(vec![payload.to_vec()]);
    }
    if payload.len() < WDP_FIRST_HEADER_OCTETS {
        return Err(SmsCodecError::Truncated);
    }
    if payload[0] != WDP_MESSAGE_TYPE || payload[1] != 1 || payload[2] != 0 {
        if payload.len() <= segment_octets {
            return Ok(vec![payload.to_vec()]);
        }
        return Err(SmsCodecError::InvalidField {
            field: "WDP segment framing",
            value: u32::from(payload[1]),
        });
    }
    if segment_octets <= WDP_FIRST_HEADER_OCTETS
        || max_segments == 0
        || max_segments > usize::from(u8::MAX)
    {
        return Err(SmsCodecError::InvalidField {
            field: "WDP segment budget",
            value: segment_octets as u32,
        });
    }
    let mut data = &payload[WDP_FIRST_HEADER_OCTETS..];
    let mut segments = Vec::new();
    loop {
        let index = segments.len();
        if index == max_segments {
            return Err(SmsCodecError::TooManySegments { max: max_segments });
        }
        let header_octets = if index == 0 {
            WDP_FIRST_HEADER_OCTETS
        } else {
            WDP_HEADER_OCTETS
        };
        let mut segment = vec![WDP_MESSAGE_TYPE, 0, index as u8];
        if index == 0 {
            segment.extend_from_slice(&payload[WDP_HEADER_OCTETS..WDP_FIRST_HEADER_OCTETS]);
        }
        let length = data.len().min(segment_octets - header_octets);
        segment.extend_from_slice(&data[..length]);
        data = &data[length..];
        segments.push(segment);
        if data.is_empty() {
            break;
        }
    }
    let total = segments.len() as u8;
    for segment in &mut segments {
        segment[1] = total;
    }
    Ok(segments)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn long_datagram_preserves_ports_order_and_all_octets() {
        let data: Vec<u8> = (0..600).map(|index| index as u8).collect();
        let mut framed = vec![0, 1, 0, 0x23, 0xf0, 0x0b, 0x84];
        framed.extend_from_slice(&data);
        let segments = segment_datagram(&framed, 140, 10).unwrap();
        assert_eq!(segments.len(), 5);
        assert_eq!(&segments[0][..7], &[0, 5, 0, 0x23, 0xf0, 0x0b, 0x84]);
        let mut received = Vec::new();
        for (index, segment) in segments.iter().enumerate() {
            assert!(segment.len() <= 140);
            assert_eq!(&segment[..3], &[0, 5, index as u8]);
            received.extend_from_slice(&segment[if index == 0 { 7 } else { 3 }..]);
        }
        assert_eq!(received, data);
        assert!(matches!(
            segment_datagram(&framed, 140, 4),
            Err(SmsCodecError::TooManySegments { max: 4 })
        ));
    }
}
