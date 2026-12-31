//! Ethernet II без FCS, VLAN и выделения памяти.

use crate::{ETHERNET_HEADER_LEN, MacAddress};

pub const MIN_WIRE_FRAME_LEN: usize = 60;
pub const MAX_FRAME_LEN: usize = 1514;
pub const BROADCAST: [u8; 6] = [0xff; 6];
pub const ETHERTYPE_ARP: u16 = 0x0806;
pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_IPV6: u16 = 0x86dd;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EthernetError {
    Truncated,
    TooLong,
    InvalidSource,
    InvalidDestination,
    NotEthernetII,
    UnsupportedVlan,
    BufferTooSmall { required: usize },
}

fn validate_header(destination: [u8; 6], ether_type: u16) -> Result<(), EthernetError> {
    if destination == [0; 6] {
        return Err(EthernetError::InvalidDestination);
    }
    if ether_type < 0x0600 {
        return Err(EthernetError::NotEthernetII);
    }
    if matches!(ether_type, 0x8100 | 0x88a8) {
        return Err(EthernetError::UnsupportedVlan);
    }
    Ok(())
}

/// Представление заимствованного полного Ethernet II кадра. Padding не
/// интерпретируется: протокол выше выбирает свою значимую длину.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame<'a> {
    pub destination: [u8; 6],
    pub source: MacAddress,
    pub ether_type: u16,
    pub payload: &'a [u8],
}

impl<'a> Frame<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, EthernetError> {
        if bytes.len() < ETHERNET_HEADER_LEN {
            return Err(EthernetError::Truncated);
        }
        if bytes.len() > MAX_FRAME_LEN {
            return Err(EthernetError::TooLong);
        }
        let destination = bytes[..6].try_into().unwrap();
        let source = MacAddress::new(bytes[6..12].try_into().unwrap())
            .map_err(|_| EthernetError::InvalidSource)?;
        let ether_type = u16::from_be_bytes([bytes[12], bytes[13]]);
        validate_header(destination, ether_type)?;
        Ok(Self {
            destination,
            source,
            ether_type,
            payload: &bytes[ETHERNET_HEADER_LEN..],
        })
    }
}

/// Записать целый кадр без FCS. Нулевой padding до 60 байт исключает передачу
/// мусора из буфера. При ошибке выходной буфер остаётся неизменным.
pub fn write_frame(
    destination: [u8; 6],
    source: MacAddress,
    ether_type: u16,
    payload: &[u8],
    output: &mut [u8],
) -> Result<usize, EthernetError> {
    validate_header(destination, ether_type)?;
    if payload.len() > MAX_FRAME_LEN - ETHERNET_HEADER_LEN {
        return Err(EthernetError::TooLong);
    }
    let body_end = ETHERNET_HEADER_LEN + payload.len();
    let length = body_end.max(MIN_WIRE_FRAME_LEN);
    if output.len() < length {
        return Err(EthernetError::BufferTooSmall { required: length });
    }
    output[..6].copy_from_slice(&destination);
    output[6..12].copy_from_slice(&source.octets());
    output[12..14].copy_from_slice(&ether_type.to_be_bytes());
    output[ETHERNET_HEADER_LEN..body_end].copy_from_slice(payload);
    output[body_end..length].fill(0);
    Ok(length)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> MacAddress {
        MacAddress::new([2, 0, 0, 0, 0, 1]).unwrap()
    }

    #[test]
    fn serialize_and_parse_network_order_zero_padding() {
        let mut bytes = [0xa5; 64];
        let length =
            write_frame(BROADCAST, source(), ETHERTYPE_ARP, &[1, 2, 3], &mut bytes).unwrap();
        assert_eq!(length, 60);
        assert_eq!(
            &bytes[..14],
            &[255, 255, 255, 255, 255, 255, 2, 0, 0, 0, 0, 1, 8, 6]
        );
        assert_eq!(&bytes[14..17], &[1, 2, 3]);
        assert!(bytes[17..60].iter().all(|byte| *byte == 0));
        assert_eq!(&bytes[60..], &[0xa5; 4]);
        let frame = Frame::parse(&bytes[..length]).unwrap();
        assert_eq!(frame.destination, BROADCAST);
        assert_eq!(frame.source, source());
        assert_eq!(frame.ether_type, ETHERTYPE_ARP);
        assert_eq!(&frame.payload[..3], &[1, 2, 3]);
    }

    #[test]
    fn rejects_invalid_source_destination_and_non_ethernet_ii() {
        let mut bytes = [0; 60];
        write_frame(BROADCAST, source(), ETHERTYPE_ARP, &[], &mut bytes).unwrap();
        bytes[6] = 1;
        assert_eq!(Frame::parse(&bytes), Err(EthernetError::InvalidSource));
        bytes[6] = 2;
        bytes[..6].fill(0);
        assert_eq!(Frame::parse(&bytes), Err(EthernetError::InvalidDestination));
        bytes[..6].fill(255);
        bytes[12..14].copy_from_slice(&1500_u16.to_be_bytes());
        assert_eq!(Frame::parse(&bytes), Err(EthernetError::NotEthernetII));
        bytes[12..14].copy_from_slice(&0x8100_u16.to_be_bytes());
        assert_eq!(Frame::parse(&bytes), Err(EthernetError::UnsupportedVlan));
    }

    #[test]
    fn checks_all_lengths_and_never_partially_writes() {
        for length in 0..14 {
            assert_eq!(
                Frame::parse(&[0; 14][..length]),
                Err(EthernetError::Truncated)
            );
        }
        assert_eq!(Frame::parse(&[0; 1515]), Err(EthernetError::TooLong));
        let mut bytes = [0xa5; 59];
        assert_eq!(
            write_frame(BROADCAST, source(), ETHERTYPE_ARP, &[], &mut bytes),
            Err(EthernetError::BufferTooSmall { required: 60 })
        );
        assert_eq!(bytes, [0xa5; 59]);
        assert_eq!(
            write_frame(BROADCAST, source(), ETHERTYPE_ARP, &[0; 1501], &mut bytes),
            Err(EthernetError::TooLong)
        );
        assert_eq!(bytes, [0xa5; 59]);
        let mut maximum = [0; 1514];
        assert_eq!(
            write_frame(BROADCAST, source(), 0x88b5, &[0; 1500], &mut maximum),
            Ok(1514)
        );
        assert_eq!(Frame::parse(&maximum).unwrap().payload.len(), 1500);
    }
}
