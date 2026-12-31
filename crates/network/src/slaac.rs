//! One isolated SLAAC lifecycle: opaque caller-provided IID, link-local DAD,
//! RS, pinned RA with one /64 PIO, global DAD, and finite address lifetimes.
//! No interface mutation, routes, DNS, RA refresh, MLD, DHCPv6 or background tasks.
use crate::{MacAddress, NetworkDevice, NetworkError, NetworkInterface, ethernet, icmpv6, ipv6};
use ipv6::Address;

pub const DAD_WAIT_MS: u64 = 1000;
pub const RA_WAIT_MS: u64 = 4000;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Initial,
    LinkTentative,
    LinkReady,
    AwaitRa,
    GlobalPending,
    GlobalTentative,
    Bound,
    Duplicate,
    Expired,
    Failed,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    State,
    Time,
    Interface,
    Address,
    Ethernet,
    Packet,
    Peer,
    Type,
    Checksum,
    Options,
    Prefix,
    Lifetime,
    Network(NetworkError),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Preferred,
    Deprecated,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Configuration {
    pub address: Address,
    pub preferred_until_ms: u64,
    pub valid_until_ms: u64,
    pub status: Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Candidate {
    address: Address,
    preferred_until_ms: u64,
    valid_until_ms: u64,
}
pub struct Client {
    mac: MacAddress,
    iid: [u8; 8],
    link: Address,
    router: Address,
    router_mac: MacAddress,
    state: State,
    last_ms: u64,
    deadline: u64,
    candidate: Option<Candidate>,
}
fn combine(prefix: [u8; 8], iid: [u8; 8]) -> Result<Address, Error> {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&prefix);
    bytes[8..].copy_from_slice(&iid);
    Address::new(bytes).map_err(|_| Error::Address)
}
fn solicited_mac(target: Address) -> [u8; 6] {
    let b = target.octets();
    [0x33, 0x33, 0xff, b[13], b[14], b[15]]
}
impl Client {
    /// IID supplied by the caller; fixture values are not EUI-64 or a privacy
    /// address-generation algorithm. Router pins are local test policy, not authentication.
    pub fn new(
        mac: MacAddress,
        iid: [u8; 8],
        router: Address,
        router_mac: MacAddress,
        now: u64,
    ) -> Result<Self, Error> {
        if iid == [0; 8] || iid == [0xff; 8] || !ipv6::is_link_local(router) || mac == router_mac {
            return Err(Error::Address);
        }
        let link = combine([0xfe, 0x80, 0, 0, 0, 0, 0, 0], iid)?;
        if link == router {
            return Err(Error::Address);
        }
        Ok(Self {
            mac,
            iid,
            link,
            router,
            router_mac,
            state: State::Initial,
            last_ms: now,
            deadline: now,
            candidate: None,
        })
    }
    pub const fn state(&self) -> State {
        self.state
    }
    fn time(&mut self, now: u64) -> Result<(), Error> {
        if now < self.last_ms {
            return Err(Error::Time);
        }
        self.last_ms = now;
        Ok(())
    }
    fn check<D: NetworkDevice>(&self, interface: &NetworkInterface<D>) -> Result<(), Error> {
        if interface.info().mac_address() != self.mac {
            return Err(Error::Interface);
        }
        Ok(())
    }
    pub fn reset(&mut self, now: u64) -> Result<(), Error> {
        self.time(now)?;
        self.state = State::Initial;
        self.deadline = now;
        self.candidate = None;
        Ok(())
    }
    fn expire(&mut self, now: u64) -> Result<(), Error> {
        self.time(now)?;
        if matches!(
            self.state,
            State::GlobalPending | State::GlobalTentative | State::Bound
        ) && self.candidate.is_some_and(|c| now >= c.valid_until_ms)
        {
            self.state = State::Expired;
            self.candidate = None;
        } else if self.state == State::AwaitRa && now >= self.deadline {
            self.state = State::Failed;
        }
        Ok(())
    }
    /// Caller drains received frames before advancing past the DAD deadline.
    /// No background time source; a failed transmit never starts DAD.
    pub fn advance(&mut self, now: u64) -> Result<State, Error> {
        self.expire(now)?;
        if self.state == State::LinkTentative && now >= self.deadline {
            self.state = State::LinkReady;
        } else if self.state == State::GlobalTentative && now >= self.deadline {
            self.state = State::Bound;
        }
        Ok(self.state)
    }
    pub fn link_local(&mut self, now: u64) -> Result<Option<Address>, Error> {
        self.expire(now)?;
        Ok(
            if matches!(
                self.state,
                State::LinkReady
                    | State::AwaitRa
                    | State::GlobalPending
                    | State::GlobalTentative
                    | State::Bound
                    | State::Expired
            ) {
                Some(self.link)
            } else {
                None
            },
        )
    }
    pub fn configuration(&mut self, now: u64) -> Result<Option<Configuration>, Error> {
        self.expire(now)?;
        Ok(if self.state == State::Bound {
            self.candidate.map(|c| Configuration {
                address: c.address,
                preferred_until_ms: c.preferred_until_ms,
                valid_until_ms: c.valid_until_ms,
                status: if now < c.preferred_until_ms {
                    Status::Preferred
                } else {
                    Status::Deprecated
                },
            })
        } else {
            None
        })
    }
    fn dad<D: NetworkDevice>(
        &self,
        interface: &mut NetworkInterface<D>,
        target: Address,
    ) -> Result<(), Error> {
        let mut m = [0; 24];
        m[0] = 135;
        m[8..24].copy_from_slice(&target.octets());
        let c = icmpv6::checksum([0; 16], ipv6::solicited_node(target), &m);
        m[2..4].copy_from_slice(&c.to_be_bytes());
        let mut packet = [0; 64];
        let n = ipv6::write_dad(target, &m, &mut packet).map_err(|_| Error::Packet)?;
        self.send(interface, solicited_mac(target), &packet[..n])
    }
    fn send<D: NetworkDevice>(
        &self,
        interface: &mut NetworkInterface<D>,
        dest: [u8; 6],
        packet: &[u8],
    ) -> Result<(), Error> {
        let mut frame = [0; 96];
        let n = ethernet::write_frame(dest, self.mac, ethernet::ETHERTYPE_IPV6, packet, &mut frame)
            .map_err(|_| Error::Ethernet)?;
        interface.transmit(&frame[..n]).map_err(Error::Network)
    }
    pub fn start_link<D: NetworkDevice>(
        &mut self,
        interface: &mut NetworkInterface<D>,
        now: u64,
    ) -> Result<(), Error> {
        self.check(interface)?;
        self.time(now)?;
        if self.state != State::Initial {
            return Err(Error::State);
        }
        let deadline = now.checked_add(DAD_WAIT_MS).ok_or(Error::Time)?;
        self.dad(interface, self.link)?;
        self.deadline = deadline;
        self.state = State::LinkTentative;
        Ok(())
    }
    pub fn solicit_router<D: NetworkDevice>(
        &mut self,
        interface: &mut NetworkInterface<D>,
        now: u64,
    ) -> Result<(), Error> {
        self.check(interface)?;
        self.expire(now)?;
        if self.state != State::LinkReady {
            return Err(Error::State);
        }
        let deadline = now.checked_add(RA_WAIT_MS).ok_or(Error::Time)?;
        let mut m = [0; 16];
        m[0] = 133;
        m[8] = 1;
        m[9] = 1;
        m[10..].copy_from_slice(&self.mac.octets());
        let c = icmpv6::checksum(self.link.octets(), ipv6::ALL_ROUTERS, &m);
        m[2..4].copy_from_slice(&c.to_be_bytes());
        let mut p = [0; 56];
        let n = ipv6::write_rs(self.link, &m, &mut p).map_err(|_| Error::Packet)?;
        self.send(interface, [0x33, 0x33, 0, 0, 0, 2], &p[..n])?;
        self.deadline = deadline;
        self.state = State::AwaitRa;
        Ok(())
    }
    /// Only a pinned unicast RA responding to the current RS. No route, DNS,
    /// router lifetime, MTU, flags or other option is installed.
    pub fn receive_ra(&mut self, bytes: &[u8], now: u64) -> Result<(), Error> {
        self.expire(now)?;
        if self.state != State::AwaitRa {
            return Err(Error::State);
        }
        let frame = ethernet::Frame::parse(bytes).map_err(|_| Error::Ethernet)?;
        if frame.ether_type != ethernet::ETHERTYPE_IPV6
            || frame.source != self.router_mac
            || frame.destination != self.mac.octets()
        {
            return Err(Error::Peer);
        }
        let p = ipv6::Packet::parse(frame.payload).map_err(|_| Error::Packet)?;
        if p.header.source != self.router || p.header.destination != self.link {
            return Err(Error::Peer);
        }
        if p.header.next_header != 58 || p.header.hop_limit != 255 {
            return Err(Error::Type);
        }
        let m = p.payload;
        if m.len() != 56 || m[0] != 134 || m[1] != 0 || m[5] != 0 {
            return Err(Error::Type);
        }
        if icmpv6::checksum(self.router.octets(), self.link.octets(), m) != 0 {
            return Err(Error::Checksum);
        }
        let mut off = 16;
        let mut slla = false;
        let mut candidate = None;
        while off < m.len() {
            let hdr = m.get(off..off + 2).ok_or(Error::Options)?;
            let n = usize::from(hdr[1]) * 8;
            if n == 0 {
                return Err(Error::Options);
            }
            let opt = m.get(off..off + n).ok_or(Error::Options)?;
            match (hdr[0], n) {
                (1, 8) if !slla => {
                    if opt[2..] != self.router_mac.octets() {
                        return Err(Error::Peer);
                    }
                    slla = true;
                }
                (3, 32) if candidate.is_none() => {
                    if opt[2] != 64
                        || opt[3] & 0x40 == 0
                        || opt[3] & 0x3f != 0
                        || opt[12..16] != [0; 4]
                        || opt[24..32] != [0; 8]
                    {
                        return Err(Error::Prefix);
                    }
                    // First bounded global-unicast profile, /64 network bits only.
                    if opt[16] & 0xe0 != 0x20 {
                        return Err(Error::Prefix);
                    }
                    let valid = u32::from_be_bytes(opt[4..8].try_into().unwrap());
                    let preferred = u32::from_be_bytes(opt[8..12].try_into().unwrap());
                    if valid == 0 || preferred > valid || valid == u32::MAX {
                        return Err(Error::Lifetime);
                    }
                    let address = combine(opt[16..24].try_into().unwrap(), self.iid)?;
                    let valid_until_ms = now
                        .checked_add(u64::from(valid) * 1000)
                        .ok_or(Error::Time)?;
                    let preferred_until_ms = now
                        .checked_add(u64::from(preferred) * 1000)
                        .ok_or(Error::Time)?;
                    candidate = Some(Candidate {
                        address,
                        valid_until_ms,
                        preferred_until_ms,
                    });
                }
                _ => return Err(Error::Options),
            }
            off += n;
        }
        if !slla || candidate.is_none() {
            return Err(Error::Options);
        }
        self.candidate = candidate;
        self.state = State::GlobalPending;
        Ok(())
    }
    pub fn start_global<D: NetworkDevice>(
        &mut self,
        interface: &mut NetworkInterface<D>,
        now: u64,
    ) -> Result<(), Error> {
        self.check(interface)?;
        self.expire(now)?;
        if self.state != State::GlobalPending {
            return Err(Error::State);
        }
        let c = self.candidate.ok_or(Error::State)?;
        let deadline = now.checked_add(DAD_WAIT_MS).ok_or(Error::Time)?;
        if deadline >= c.valid_until_ms {
            return Err(Error::Lifetime);
        }
        self.dad(interface, c.address)?;
        self.deadline = deadline;
        self.state = State::GlobalTentative;
        Ok(())
    }
    /// DAD duplicate detection. No new address is exposed until the caller has
    /// drained frames and advanced past the deadline. A received valid
    /// conflict while still tentative fails even at the exact deadline.
    pub fn receive_conflict(&mut self, bytes: &[u8], now: u64) -> Result<(), Error> {
        self.time(now)?;
        let target = match self.state {
            State::LinkTentative => self.link,
            State::GlobalTentative => self.candidate.ok_or(Error::State)?.address,
            _ => return Err(Error::State),
        };
        let frame = ethernet::Frame::parse(bytes).map_err(|_| Error::Ethernet)?;
        if frame.ether_type != ethernet::ETHERTYPE_IPV6 || frame.source == self.mac {
            return Err(Error::Peer);
        }
        let (source, dest, m) =
            ipv6::parse_dad(frame.payload, target).map_err(|_| Error::Packet)?;
        if m.len() < 24 || m[1] != 0 || m[8..24] != target.octets() {
            return Err(Error::Type);
        }
        if icmpv6::checksum(source, dest, m) != 0 {
            return Err(Error::Checksum);
        }
        match m[0] {
            135 if m.len() == 24
                && m[4..8] == [0; 4]
                && frame.destination == solicited_mac(target) => {}
            136 if m.len() == 32
                && source == target.octets()
                && matches!(m[4], 0 | 0x20)
                && m[5..8] == [0; 3]
                && m[24..26] == [2, 1]
                && m[26..32] == frame.source.octets()
                && frame.destination == [0x33, 0x33, 0, 0, 0, 1] => {}
            _ => return Err(Error::Type),
        }
        self.candidate = None;
        self.state = State::Duplicate;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LinkState, NetworkDeviceInfo};
    const IID: [u8; 8] = [0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0];
    fn mac(n: u8) -> MacAddress {
        MacAddress::new([2, 0, 0, 0, 0, n]).unwrap()
    }
    fn router() -> Address {
        Address::new([0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]).unwrap()
    }
    fn link() -> Address {
        combine([0xfe, 0x80, 0, 0, 0, 0, 0, 0], IID).unwrap()
    }
    fn prefix(n: u8) -> [u8; 8] {
        [0x20, 1, 0x0d, 0xb8, 0, 0, 0, n]
    }
    struct Device {
        bytes: [u8; 128],
        len: usize,
        tx: u8,
        busy: bool,
    }
    impl NetworkDevice for Device {
        fn info(&self) -> NetworkDeviceInfo {
            NetworkDeviceInfo::new(mac(1), 128).unwrap()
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
    fn device() -> NetworkInterface<Device> {
        NetworkInterface::new(Device {
            bytes: [0; 128],
            len: 0,
            tx: 0,
            busy: false,
        })
    }
    fn client() -> Client {
        Client::new(mac(1), IID, router(), mac(2), 0).unwrap()
    }
    fn ra(n: u8) -> [u8; 110] {
        let mut m = [0; 56];
        m[0] = 134;
        m[4] = 64;
        m[16] = 1;
        m[17] = 1;
        m[18..24].copy_from_slice(&mac(2).octets());
        m[24..28].copy_from_slice(&[3, 4, 64, 0xc0]);
        m[28..32].copy_from_slice(&60_u32.to_be_bytes());
        m[32..36].copy_from_slice(&20_u32.to_be_bytes());
        m[40..48].copy_from_slice(&prefix(n));
        let c = icmpv6::checksum(router().octets(), link().octets(), &m);
        m[2..4].copy_from_slice(&c.to_be_bytes());
        let mut p = [0; 96];
        ipv6::write_packet(
            ipv6::Header {
                source: router(),
                destination: link(),
                traffic_class: 0,
                flow_label: 0,
                next_header: 58,
                hop_limit: 255,
            },
            &m,
            &mut p,
        )
        .unwrap();
        let mut f = [0; 110];
        ethernet::write_frame(
            mac(1).octets(),
            mac(2),
            ethernet::ETHERTYPE_IPV6,
            &p,
            &mut f,
        )
        .unwrap();
        f
    }
    fn fix_ra(f: &mut [u8; 110]) {
        f[56..58].fill(0);
        let c = icmpv6::checksum(
            f[22..38].try_into().unwrap(),
            f[38..54].try_into().unwrap(),
            &f[54..],
        );
        f[56..58].copy_from_slice(&c.to_be_bytes());
    }
    fn ns(target: Address) -> [u8; 78] {
        let mut m = [0; 24];
        m[0] = 135;
        m[8..].copy_from_slice(&target.octets());
        let c = icmpv6::checksum([0; 16], ipv6::solicited_node(target), &m);
        m[2..4].copy_from_slice(&c.to_be_bytes());
        let mut p = [0; 64];
        ipv6::write_dad(target, &m, &mut p).unwrap();
        let mut f = [0; 78];
        ethernet::write_frame(
            solicited_mac(target),
            mac(2),
            ethernet::ETHERTYPE_IPV6,
            &p,
            &mut f,
        )
        .unwrap();
        f
    }
    fn await_ra(c: &mut Client, d: &mut NetworkInterface<Device>) {
        c.start_link(d, 0).unwrap();
        assert_eq!(c.link_local(999), Ok(None));
        assert_eq!(c.link_local(1000), Ok(None));
        assert_eq!(c.solicit_router(d, 1000), Err(Error::State));
        assert_eq!(c.advance(1000), Ok(State::LinkReady));
        assert_eq!(c.link_local(1000), Ok(Some(link())));
        c.solicit_router(d, 1000).unwrap();
    }
    #[test]
    fn exact_dad_and_public_unicast_still_rejects_unspecified() {
        let mut c = client();
        let mut d = device();
        c.start_link(&mut d, 0).unwrap();
        let raw = d.into_device();
        assert_eq!(raw.len, 78);
        assert_eq!(&raw.bytes[..6], &solicited_mac(link()));
        assert_eq!(&raw.bytes[22..38], &[0; 16]);
        assert_eq!(&raw.bytes[54..56], &[135, 0]);
        assert_eq!(
            ipv6::Packet::parse(&raw.bytes[14..78]),
            Err(ipv6::Error::InvalidAddress)
        );
        let (src, dst, m) = ipv6::parse_dad(&raw.bytes[14..78], link()).unwrap();
        assert_eq!(icmpv6::checksum(src, dst, m), 0);
        assert_eq!(m.len(), 24);
        assert_eq!(c.receive_conflict(&ns(link()), 1000), Ok(()));
        assert_eq!(c.advance(1000), Ok(State::Duplicate));
        assert_eq!(c.link_local(1000), Ok(None));
    }
    #[test]
    fn lifecycle_no_tentative_exposure_and_exact_lifetimes() {
        let mut c = client();
        let mut d = device();
        await_ra(&mut c, &mut d);
        c.receive_ra(&ra(2), 1001).unwrap();
        assert_eq!(c.configuration(1001), Ok(None));
        c.start_global(&mut d, 1001).unwrap();
        assert_eq!(c.configuration(2001), Ok(None));
        assert_eq!(c.advance(2001), Ok(State::Bound));
        let cfg = c.configuration(2001).unwrap().unwrap();
        assert_eq!(cfg.address, combine(prefix(2), IID).unwrap());
        assert_eq!(
            (cfg.preferred_until_ms, cfg.valid_until_ms, cfg.status),
            (21001, 61001, Status::Preferred)
        );
        assert_eq!(c.receive_ra(&ra(1), 2002), Err(Error::State));
        assert_eq!(
            c.configuration(21001).unwrap().unwrap().status,
            Status::Deprecated
        );
        assert_eq!(c.configuration(21000), Err(Error::Time));
        assert_eq!(c.configuration(61001), Ok(None));
        assert_eq!(c.state(), State::Expired);
    }
    #[test]
    fn invalid_ra_no_state_change_and_timeout() {
        let mut c = client();
        let mut d = device();
        await_ra(&mut c, &mut d);
        let good = ra(1);
        for n in 0..good.len() {
            assert!(c.receive_ra(&good[..n], 1001).is_err())
        }
        for (i, v, error, fix) in [
            (11, 3, Error::Peer, false),
            (21, 254, Error::Type, false),
            (56, good[56] ^ 1, Error::Checksum, false),
            (71, 0, Error::Options, true),
            (80, 63, Error::Prefix, true),
            (81, 0x80, Error::Prefix, true),
            (89, 61, Error::Lifetime, true),
            (94, 0xff, Error::Prefix, true),
        ] {
            let mut b = good;
            b[i] = v;
            if fix {
                fix_ra(&mut b)
            }
            assert_eq!(c.receive_ra(&b, 1001), Err(error));
            assert_eq!(c.state(), State::AwaitRa);
            assert_eq!(c.configuration(1001), Ok(None));
        }
        assert_eq!(c.receive_ra(&good, 5000), Err(Error::State));
        assert_eq!(c.state(), State::Failed);
    }
    #[test]
    fn global_conflict_reset_and_foreign_target_collision() {
        let mut c = client();
        let mut d = device();
        await_ra(&mut c, &mut d);
        c.receive_ra(&ra(1), 1001).unwrap();
        c.start_global(&mut d, 1001).unwrap();
        assert_eq!(
            c.receive_conflict(&ns(combine(prefix(2), IID).unwrap()), 1002),
            Err(Error::Type)
        );
        assert_eq!(c.configuration(1002), Ok(None));
        assert_eq!(
            c.receive_conflict(&ns(combine(prefix(1), IID).unwrap()), 1003),
            Ok(())
        );
        assert_eq!(c.state(), State::Duplicate);
        assert_eq!(c.configuration(1003), Ok(None));
        c.reset(1004).unwrap();
        assert_eq!(c.state(), State::Initial);
        assert_eq!(c.link_local(1004), Ok(None));
    }
    #[test]
    fn exact_na_conflict_and_invalid_solicited_flag() {
        let mut c = client();
        let mut d = device();
        await_ra(&mut c, &mut d);
        c.receive_ra(&ra(1), 1001).unwrap();
        c.start_global(&mut d, 1001).unwrap();
        let target = combine(prefix(1), IID).unwrap();
        // Independent literal IPv6/NA all-nodes multicast test frame.
        let mut f = [0; 86];
        f[..6].copy_from_slice(&[0x33, 0x33, 0, 0, 0, 1]);
        f[6..12].copy_from_slice(&mac(2).octets());
        f[12..14].copy_from_slice(&0x86dd_u16.to_be_bytes());
        f[14..22].copy_from_slice(&[0x60, 0, 0, 0, 0, 32, 58, 255]);
        f[22..38].copy_from_slice(&target.octets());
        f[38..54].copy_from_slice(&ipv6::ALL_NODES);
        f[54] = 136;
        f[58] = 0x60;
        f[62..78].copy_from_slice(&target.octets());
        f[78..80].copy_from_slice(&[2, 1]);
        f[80..86].copy_from_slice(&mac(2).octets());
        let fix = |b: &mut [u8; 86]| {
            b[56..58].fill(0);
            let sum = icmpv6::checksum(target.octets(), ipv6::ALL_NODES, &b[54..]);
            b[56..58].copy_from_slice(&sum.to_be_bytes());
        };
        fix(&mut f);
        assert_eq!(c.receive_conflict(&f, 1002), Err(Error::Type));
        f[58] = 0x20;
        fix(&mut f);
        assert_eq!(
            ipv6::Packet::parse(&f[14..]),
            Err(ipv6::Error::InvalidAddress)
        );
        assert_eq!(c.receive_conflict(&f, 1003), Ok(()));
        assert_eq!(c.state(), State::Duplicate);
        assert_eq!(c.configuration(1003), Ok(None));
    }

    #[test]
    fn failed_tx_and_overflow_do_not_start_probe() {
        let mut c = client();
        let mut raw = device().into_device();
        raw.busy = true;
        let mut d = NetworkInterface::new(raw);
        assert_eq!(
            c.start_link(&mut d, 0),
            Err(Error::Network(NetworkError::WouldBlock))
        );
        assert_eq!(c.state(), State::Initial);
        assert_eq!(c.start_link(&mut d, u64::MAX), Err(Error::Time));
        assert_eq!(c.state(), State::Initial);
    }
}
