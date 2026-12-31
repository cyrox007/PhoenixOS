//! ICMPv6 Echo Request/Reply on a fixed unicast peer. No error messages,
//! routing, multicast echo, automatic service or heap.
use crate::{ipv4, ipv6};
use ipv6::Address;

pub const NEXT_HEADER: u8 = 58;
pub const HEADER_LEN: usize = 8;
pub const MAX_DATA_LEN: usize = ipv6::MAX_PAYLOAD_LEN - HEADER_LEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Truncated,
    TooLong,
    UnsupportedType,
    InvalidCode,
    Checksum,
    BufferTooSmall { required: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Request,
    Reply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Echo<'a> {
    pub kind: Kind,
    pub identifier: u16,
    pub sequence: u16,
    pub data: &'a [u8],
}

/// The even-sized IPv6 pseudoheader and message share the same Internet
/// checksum fold as IPv4, including an odd final message byte.
pub(crate) fn checksum(source: [u8; 16], destination: [u8; 16], bytes: &[u8]) -> u16 {
    debug_assert!(bytes.len() <= ipv6::MAX_PAYLOAD_LEN);
    let mut pseudo = [0; 40];
    pseudo[..16].copy_from_slice(&source);
    pseudo[16..32].copy_from_slice(&destination);
    pseudo[32..36].copy_from_slice(&(bytes.len() as u32).to_be_bytes());
    pseudo[39] = NEXT_HEADER;
    let sum = u32::from(!ipv4::checksum(&pseudo)) + u32::from(!ipv4::checksum(bytes));
    !(((sum & 0xffff) + (sum >> 16)) as u16)
}
impl<'a> Echo<'a> {
    pub fn parse(source: Address, destination: Address, bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() < HEADER_LEN {
            return Err(Error::Truncated);
        }
        if bytes.len() > ipv6::MAX_PAYLOAD_LEN {
            return Err(Error::TooLong);
        }
        let kind = match bytes[0] {
            128 => Kind::Request,
            129 => Kind::Reply,
            _ => return Err(Error::UnsupportedType),
        };
        if bytes[1] != 0 {
            return Err(Error::InvalidCode);
        }
        if checksum(source.octets(), destination.octets(), bytes) != 0 {
            return Err(Error::Checksum);
        }
        Ok(Self {
            kind,
            identifier: u16::from_be_bytes([bytes[4], bytes[5]]),
            sequence: u16::from_be_bytes([bytes[6], bytes[7]]),
            data: &bytes[8..],
        })
    }
    pub fn write(
        self,
        source: Address,
        destination: Address,
        output: &mut [u8],
    ) -> Result<usize, Error> {
        if self.data.len() > MAX_DATA_LEN {
            return Err(Error::TooLong);
        }
        let n = HEADER_LEN + self.data.len();
        if output.len() < n {
            return Err(Error::BufferTooSmall { required: n });
        }
        output[0] = if self.kind == Kind::Request { 128 } else { 129 };
        output[1..4].fill(0);
        output[4..6].copy_from_slice(&self.identifier.to_be_bytes());
        output[6..8].copy_from_slice(&self.sequence.to_be_bytes());
        output[8..n].copy_from_slice(self.data);
        let sum = checksum(source.octets(), destination.octets(), &output[..n]);
        output[2..4].copy_from_slice(&sum.to_be_bytes());
        Ok(n)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn ip(last: u8) -> Address {
        Address::new([0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, last]).unwrap()
    }
    #[test]
    fn odd_even_checksum_and_addresses() {
        for data in [b"abc".as_slice(), b"abcd".as_slice()] {
            let e = Echo {
                kind: Kind::Request,
                identifier: 0x1234,
                sequence: 1,
                data,
            };
            let mut out = [0xa5; 16];
            let n = e.write(ip(1), ip(2), &mut out).unwrap();
            assert_eq!(Echo::parse(ip(1), ip(2), &out[..n]), Ok(e));
            assert_eq!(Echo::parse(ip(1), ip(3), &out[..n]), Err(Error::Checksum));
            assert_eq!(out[n], 0xa5);
            out[n - 1] ^= 1;
            assert_eq!(Echo::parse(ip(1), ip(2), &out[..n]), Err(Error::Checksum));
        }
    }
    #[test]
    fn transactional_bounds_and_header() {
        let e = Echo {
            kind: Kind::Reply,
            identifier: 1,
            sequence: 2,
            data: b"abc",
        };
        let mut b = [0xa5; 10];
        assert_eq!(
            e.write(ip(1), ip(2), &mut b),
            Err(Error::BufferTooSmall { required: 11 })
        );
        assert_eq!(b, [0xa5; 10]);
        for n in 0..8 {
            assert_eq!(Echo::parse(ip(1), ip(2), &b[..n]), Err(Error::Truncated));
        }
        assert_eq!(Echo::parse(ip(1), ip(2), &b), Err(Error::UnsupportedType));
        b[0] = 128;
        assert_eq!(Echo::parse(ip(1), ip(2), &b), Err(Error::InvalidCode));
    }
}
