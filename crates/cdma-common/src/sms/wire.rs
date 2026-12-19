use super::SmsCodecError;

pub(super) const OCTET_BITS: usize = 8;
pub(super) const LENGTH_MAX: usize = u8::MAX as usize;

pub(super) fn length(field: &'static str, value: usize) -> Result<u8, SmsCodecError> {
    u8::try_from(value).map_err(|_| SmsCodecError::FieldTooLong {
        field,
        actual: value,
        max: LENGTH_MAX,
    })
}

pub(super) fn tlv(output: &mut Vec<u8>, id: u8, value: &[u8]) -> Result<(), SmsCodecError> {
    output.extend_from_slice(&[id, length("parameter", value.len())?]);
    output.extend_from_slice(value);
    Ok(())
}

pub(super) fn records(input: &[u8]) -> Result<Vec<(u8, &[u8])>, SmsCodecError> {
    let mut records = Vec::new();
    let mut rest = input;
    while !rest.is_empty() {
        if rest.len() < 2 {
            return Err(SmsCodecError::Truncated);
        }
        let len = usize::from(rest[1]);
        if rest.len() < len + 2 {
            return Err(SmsCodecError::Truncated);
        }
        records.push((rest[0], &rest[2..len + 2]));
        rest = &rest[len + 2..];
    }
    Ok(records)
}

#[derive(Default)]
pub(super) struct Writer {
    bytes: Vec<u8>,
    pub bits: usize,
}
impl Writer {
    pub fn put(&mut self, value: u32, width: usize) {
        for shift in (0..width).rev() {
            if self.bits.is_multiple_of(OCTET_BITS) {
                self.bytes.push(0);
            }
            let byte = self.bits / OCTET_BITS;
            self.bytes[byte] |= (((value >> shift) & 1) as u8) << (7 - self.bits % OCTET_BITS);
            self.bits += 1;
        }
    }
    pub fn append(&mut self, bytes: &[u8], bits: usize) {
        for bit in 0..bits {
            self.put(
                u32::from((bytes[bit / OCTET_BITS] >> (7 - bit % OCTET_BITS)) & 1),
                1,
            );
        }
    }
    pub fn finish(self) -> Vec<u8> {
        self.bytes
    }
}

pub(super) struct Reader<'a> {
    bytes: &'a [u8],
    bit: usize,
}
impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, bit: 0 }
    }
    pub fn remaining(&self) -> usize {
        self.bytes.len() * OCTET_BITS - self.bit
    }
    pub fn get(&mut self, width: usize) -> Result<u32, SmsCodecError> {
        if width > 32 || width > self.remaining() {
            return Err(SmsCodecError::Truncated);
        }
        let mut value = 0;
        for _ in 0..width {
            value = (value << 1)
                | u32::from((self.bytes[self.bit / OCTET_BITS] >> (7 - self.bit % OCTET_BITS)) & 1);
            self.bit += 1;
        }
        Ok(value)
    }
    pub fn take(&mut self, bits: usize) -> Result<Vec<u8>, SmsCodecError> {
        let mut writer = Writer::default();
        for _ in 0..bits {
            writer.put(self.get(1)?, 1);
        }
        Ok(writer.finish())
    }
}
