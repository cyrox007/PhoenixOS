//! Bounded, explicitly configured single-neighbor NS/NA address resolution.
//! No RA/RS, DAD, routing, MLD, SLAAC, full NUD, timers or background service.
use crate::{MacAddress, NetworkDevice, NetworkError, NetworkInterface, ethernet, icmpv6, ipv6};
use ipv6::{Address, Peer, WireDestination};

const NS: u8 = 135;
const NA: u8 = 136;
const MESSAGE_LEN: usize = 32;
const SOLICITED_OVERRIDE: u8 = 0x60;
const HOP: u8 = 255;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Packet(ipv6::Error),
    Frame(ethernet::EthernetError),
    Network(NetworkError),
    WrongInterface,
    WrongPeer,
    WrongType,
    Hop,
    Code,
    Checksum,
    Length,
    Flags,
    Option,
    Unexpected,
    NotResolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Resolved(MacAddress),
    Replied,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    Pending,
    Resolved(MacAddress),
}

pub struct Resolver {
    local: Address,
    local_mac: MacAddress,
    remote: Address,
    state: State,
}
fn multicast_mac(target: Address) -> [u8; 6] {
    let a = target.octets();
    [0x33, 0x33, 0xff, a[13], a[14], a[15]]
}
fn message(
    ty: u8,
    source: Address,
    destination: WireDestination,
    target: Address,
    mac: MacAddress,
) -> [u8; MESSAGE_LEN] {
    let mut b = [0; MESSAGE_LEN];
    b[0] = ty;
    if ty == NA {
        b[4] = SOLICITED_OVERRIDE;
    }
    b[8..24].copy_from_slice(&target.octets());
    b[24] = if ty == NS { 1 } else { 2 };
    b[25] = 1;
    b[26..32].copy_from_slice(&mac.octets());
    let c = icmpv6::checksum(source.octets(), destination.octets(), &b);
    b[2..4].copy_from_slice(&c.to_be_bytes());
    b
}
impl Resolver {
    pub fn new(local: Address, local_mac: MacAddress, remote: Address) -> Result<Self, Error> {
        if local == remote {
            return Err(Error::WrongPeer);
        }
        Ok(Self {
            local,
            local_mac,
            remote,
            state: State::Idle,
        })
    }
    // Explicit caller reset: no implicit retries, unsolicited changes or indefinite TX.
    pub fn reset(&mut self) {
        self.state = State::Idle;
    }
    pub fn peer(&self) -> Result<Peer, Error> {
        let State::Resolved(mac) = self.state else {
            return Err(Error::NotResolved);
        };
        Peer::new(self.local, self.local_mac, self.remote, mac).map_err(|_| Error::WrongPeer)
    }
    fn check<D: NetworkDevice>(&self, interface: &NetworkInterface<D>) -> Result<(), Error> {
        if interface.info().mac_address() != self.local_mac {
            return Err(Error::WrongInterface);
        }
        Ok(())
    }
    fn transmit<D: NetworkDevice>(
        &self,
        interface: &mut NetworkInterface<D>,
        ty: u8,
        dst: WireDestination,
        dst_mac: [u8; 6],
        target: Address,
    ) -> Result<(), Error> {
        let msg = message(ty, self.local, dst, target, self.local_mac);
        let mut packet = [0; ipv6::HEADER_LEN + MESSAGE_LEN];
        let n = ipv6::write_wire(
            self.local,
            dst,
            0,
            0,
            icmpv6::NEXT_HEADER,
            HOP,
            &msg,
            &mut packet,
        )
        .map_err(Error::Packet)?;
        let mut frame = [0; ethernet::MIN_WIRE_FRAME_LEN + MESSAGE_LEN];
        let n = ethernet::write_frame(
            dst_mac,
            self.local_mac,
            ethernet::ETHERTYPE_IPV6,
            &packet[..n],
            &mut frame,
        )
        .map_err(Error::Frame)?;
        interface.transmit(&frame[..n]).map_err(Error::Network)
    }
    pub fn solicit<D: NetworkDevice>(
        &mut self,
        interface: &mut NetworkInterface<D>,
    ) -> Result<(), Error> {
        self.check(interface)?;
        if self.state != State::Idle {
            return Err(Error::Unexpected);
        }
        self.transmit(
            interface,
            NS,
            WireDestination::SolicitedNode(self.remote),
            multicast_mac(self.remote),
            self.remote,
        )?;
        self.state = State::Pending;
        Ok(())
    }
    /// Receive one already-polled Ethernet frame. Only a solicited, exact NA
    /// after a successful NS can populate the cache; an NS does not learn.
    pub fn receive<D: NetworkDevice>(
        &mut self,
        interface: &mut NetworkInterface<D>,
        bytes: &[u8],
    ) -> Result<Outcome, Error> {
        self.check(interface)?;
        let f = ethernet::Frame::parse(bytes).map_err(Error::Frame)?;
        if f.ether_type != ethernet::ETHERTYPE_IPV6 {
            return Err(Error::WrongType);
        }
        if f.source == self.local_mac {
            return Err(Error::WrongPeer);
        }
        let (h, m) = ipv6::parse_wire(f.payload, Some(self.local)).map_err(Error::Packet)?;
        if h.next_header != icmpv6::NEXT_HEADER {
            return Err(Error::WrongType);
        }
        if h.source != self.remote {
            return Err(Error::WrongPeer);
        }
        if h.hop_limit != HOP {
            return Err(Error::Hop);
        }
        if m.len() != MESSAGE_LEN {
            return Err(Error::Length);
        }
        if m[1] != 0 {
            return Err(Error::Code);
        }
        if icmpv6::checksum(h.source.octets(), h.destination, m) != 0 {
            return Err(Error::Checksum);
        }
        let (target, option, flags, dest, dest_mac) = match m[0] {
            NS => (
                self.local,
                1,
                0,
                ipv6::solicited_node(self.local),
                multicast_mac(self.local),
            ),
            NA => (
                self.remote,
                2,
                SOLICITED_OVERRIDE,
                self.local.octets(),
                self.local_mac.octets(),
            ),
            _ => return Err(Error::WrongType),
        };
        if h.destination != dest || f.destination != dest_mac || m[8..24] != target.octets() {
            return Err(Error::WrongPeer);
        }
        if m[4] != flags || m[5..8] != [0; 3] {
            return Err(Error::Flags);
        }
        if m[24] != option || m[25] != 1 || m[26..32] != f.source.octets() {
            return Err(Error::Option);
        }
        if m[0] == NA {
            if self.state != State::Pending {
                return Err(Error::Unexpected);
            }
            self.state = State::Resolved(f.source);
            Ok(Outcome::Resolved(f.source))
        } else {
            if matches!(self.state,State::Resolved(mac) if mac!=f.source) {
                return Err(Error::WrongPeer);
            }
            self.transmit(
                interface,
                NA,
                WireDestination::Unicast(self.remote),
                f.source.octets(),
                self.local,
            )?;
            Ok(Outcome::Replied)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LinkState, NetworkDeviceInfo};
    fn ip(last: u8) -> Address {
        Address::new([0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, last]).unwrap()
    }
    fn mac(last: u8) -> MacAddress {
        MacAddress::new([2, 0, 0, 0, 0, last]).unwrap()
    }
    struct Device {
        mac: MacAddress,
        bytes: [u8; 128],
        len: usize,
        tx: usize,
        busy: bool,
    }
    impl NetworkDevice for Device {
        fn info(&self) -> NetworkDeviceInfo {
            NetworkDeviceInfo::new(self.mac, 128).unwrap()
        }
        fn link_state(&self) -> LinkState {
            LinkState::Up
        }
        fn poll_receive(&mut self, _: &mut [u8]) -> Result<Option<usize>, NetworkError> {
            Ok(None)
        }
        fn transmit(&mut self, b: &[u8]) -> Result<(), NetworkError> {
            if self.busy {
                return Err(NetworkError::WouldBlock);
            }
            self.bytes[..b.len()].copy_from_slice(b);
            self.len = b.len();
            self.tx += 1;
            Ok(())
        }
    }
    fn device(last: u8) -> NetworkInterface<Device> {
        NetworkInterface::new(Device {
            mac: mac(last),
            bytes: [0; 128],
            len: 0,
            tx: 0,
            busy: false,
        })
    }
    fn incoming(ty: u8) -> [u8; 86] {
        let dst = if ty == NS {
            WireDestination::SolicitedNode(ip(1))
        } else {
            WireDestination::Unicast(ip(1))
        };
        let target = if ty == NS { ip(1) } else { ip(2) };
        let dmac = if ty == NS {
            multicast_mac(ip(1))
        } else {
            mac(1).octets()
        };
        let msg = message(ty, ip(2), dst, target, mac(2));
        let mut packet = [0; 72];
        ipv6::write_wire(ip(2), dst, 0, 0, 58, 255, &msg, &mut packet).unwrap();
        let mut b = [0; 86];
        ethernet::write_frame(dmac, mac(2), ethernet::ETHERTYPE_IPV6, &packet, &mut b).unwrap();
        b
    }
    fn fix_checksum(b: &mut [u8; 86]) {
        b[56..58].fill(0);
        let c = icmpv6::checksum(
            b[22..38].try_into().unwrap(),
            b[38..54].try_into().unwrap(),
            &b[54..],
        );
        b[56..58].copy_from_slice(&c.to_be_bytes());
    }
    #[test]
    fn exact_solicited_multicast_and_no_public_relaxation() {
        let mut r = Resolver::new(ip(1), mac(1), ip(2)).unwrap();
        let mut d = device(1);
        assert!(matches!(r.peer(), Err(Error::NotResolved)));
        r.solicit(&mut d).unwrap();
        assert_eq!(r.solicit(&mut d), Err(Error::Unexpected));
        let raw = d.into_device();
        assert_eq!(raw.tx, 1);
        assert_eq!(
            raw.bytes[..14],
            [0x33, 0x33, 0xff, 0, 0, 2, 2, 0, 0, 0, 0, 1, 0x86, 0xdd]
        );
        assert_eq!(
            raw.bytes[38..54],
            [0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, 0, 0, 2]
        );
        assert_eq!(
            ipv6::Packet::parse(&raw.bytes[14..raw.len]),
            Err(ipv6::Error::InvalidAddress)
        );
        let mut d = NetworkInterface::new(raw);
        assert_eq!(
            r.receive(&mut d, &incoming(NA)),
            Ok(Outcome::Resolved(mac(2)))
        );
        assert_eq!(
            r.peer(),
            Peer::new(ip(1), mac(1), ip(2), mac(2)).map_err(|_| Error::WrongPeer)
        );
        assert_eq!(r.receive(&mut d, &incoming(NA)), Err(Error::Unexpected));
        assert_eq!(r.receive(&mut d, &incoming(NS)), Ok(Outcome::Replied));
        let raw = d.into_device();
        assert_eq!(raw.tx, 2);
        assert_eq!(&raw.bytes[..6], &mac(2).octets());
        r.reset();
        assert_eq!(r.peer(), Err(Error::NotResolved));
    }
    #[test]
    fn no_learning_on_unsolicited_or_failed_tx_or_ns() {
        let mut r = Resolver::new(ip(1), mac(1), ip(2)).unwrap();
        let mut d = device(1);
        assert_eq!(r.receive(&mut d, &incoming(NA)), Err(Error::Unexpected));
        assert_eq!(r.receive(&mut d, &incoming(NS)), Ok(Outcome::Replied));
        assert_eq!(r.peer(), Err(Error::NotResolved));
        let mut raw = d.into_device();
        raw.busy = true;
        let mut d = NetworkInterface::new(raw);
        assert_eq!(
            r.solicit(&mut d),
            Err(Error::Network(NetworkError::WouldBlock))
        );
        assert_eq!(r.receive(&mut d, &incoming(NA)), Err(Error::Unexpected));
        let mut wrong = device(3);
        assert_eq!(r.solicit(&mut wrong), Err(Error::WrongInterface));
    }
    #[test]
    fn all_invalid_frames_leave_cache_pending_and_no_tx() {
        let mut r = Resolver::new(ip(1), mac(1), ip(2)).unwrap();
        let mut d = device(1);
        r.solicit(&mut d).unwrap();
        let good = incoming(NA);
        for n in 0..good.len() {
            assert!(r.receive(&mut d, &good[..n]).is_err());
        }
        for (i, v, error, recompute) in [
            (56, good[56] ^ 1, Error::Checksum, false),
            (21, 254, Error::Hop, false),
            (55, 1, Error::Code, true),
            (61, 1, Error::Flags, true),
            (69, 3, Error::WrongPeer, true),
            (79, 0, Error::Option, true),
            (11, 3, Error::Option, false),
            (5, 3, Error::WrongPeer, false),
        ] {
            let mut b = good;
            b[i] = v;
            if recompute {
                fix_checksum(&mut b)
            }
            assert_eq!(r.receive(&mut d, &b), Err(error));
            assert_eq!(r.peer(), Err(Error::NotResolved));
        }
        assert_eq!(d.into_device().tx, 1);
    }
    #[test]
    fn private_path_rejects_other_multicast_or_non_ndp() {
        let mut b = incoming(NS);
        b[53] = 3;
        assert_eq!(
            ipv6::parse_wire(&b[14..], Some(ip(1))),
            Err(ipv6::Error::InvalidAddress)
        );
        b = incoming(NS);
        b[20] = 253;
        assert_eq!(
            ipv6::parse_wire(&b[14..], Some(ip(1))),
            Err(ipv6::Error::InvalidAddress)
        );
    }
}
