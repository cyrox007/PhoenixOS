//! One isolated DHCPv6 IA_NA Solicit/Advertise/Request/Reply transaction.
//! Result is an unassigned candidate ONLY, not a usable interface address.
//! DAD is required before use but is not performed by this transaction.
use crate::{MacAddress, NetworkDevice, NetworkError, NetworkInterface, ethernet, ipv6};
use ipv6::Address;

const CLIENT_PORT: u16 = 546;
const SERVER_PORT: u16 = 547;
const SOLICIT: u8 = 1;
const ADVERTISE: u8 = 2;
const REQUEST: u8 = 3;
const REPLY: u8 = 7;
pub const TIMEOUT_MS: u64 = 4000;
const MAX_MESSAGE: usize = 96;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Initial,
    Selecting,
    Offered,
    Requesting,
    Candidate,
    Failed,
    Expired,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    State,
    Time,
    Expired,
    Interface,
    Identity,
    Peer,
    Packet,
    Length,
    Ports,
    Checksum,
    Type,
    Xid,
    Options,
    Iaid,
    Address,
    Lifetime,
    Network(NetworkError),
}
/// DUID-LL (Ethernet) test identity. Caller controls its origin; not a privacy
/// identity scheme or persistence implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Duid([u8; 10]);
impl Duid {
    pub fn ethernet(mac: MacAddress) -> Self {
        let mut b = [0; 10];
        b[..4].copy_from_slice(&[0, 3, 0, 1]);
        b[4..].copy_from_slice(&mac.octets());
        Self(b)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Offer {
    address: Address,
    t1: u32,
    t2: u32,
    preferred: u32,
    valid: u32,
}
/// Unassigned server response; there is deliberately no address installation,
/// source-address selection or usable lease API. Caller must perform DAD first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseCandidate {
    pub address: Address,
    pub renew_at_ms: u64,
    pub rebind_at_ms: u64,
    pub preferred_until_ms: u64,
    pub valid_until_ms: u64,
}
pub struct Client {
    local: Address,
    mac: MacAddress,
    server: Address,
    server_mac: MacAddress,
    client_duid: Duid,
    server_duid: Duid,
    iaid: u32,
    solicit_xid: [u8; 3],
    request_xid: [u8; 3],
    state: State,
    last_ms: u64,
    deadline: u64,
    offer: Option<Offer>,
    candidate: Option<LeaseCandidate>,
}
fn tlv(out: &mut [u8], i: &mut usize, kind: u16, body: &[u8]) -> Result<(), Error> {
    let n = 4 + body.len();
    let dst = out.get_mut(*i..*i + n).ok_or(Error::Length)?;
    dst[..2].copy_from_slice(&kind.to_be_bytes());
    dst[2..4].copy_from_slice(&(body.len() as u16).to_be_bytes());
    dst[4..].copy_from_slice(body);
    *i += n;
    Ok(())
}
fn next<'a>(bytes: &mut &'a [u8]) -> Result<(u16, &'a [u8]), Error> {
    let hdr = bytes.get(..4).ok_or(Error::Options)?;
    let kind = u16::from_be_bytes([hdr[0], hdr[1]]);
    let n = usize::from(u16::from_be_bytes([hdr[2], hdr[3]]));
    let end = 4 + n;
    let body = bytes.get(4..end).ok_or(Error::Options)?;
    *bytes = &bytes[end..];
    Ok((kind, body))
}
fn parse_ia(body: &[u8], iaid: u32) -> Result<Offer, Error> {
    if body.len() < 12 {
        return Err(Error::Options);
    }
    if body[..4] != iaid.to_be_bytes() {
        return Err(Error::Iaid);
    }
    let t1 = u32::from_be_bytes(body[4..8].try_into().unwrap());
    let t2 = u32::from_be_bytes(body[8..12].try_into().unwrap());
    let mut options = &body[12..];
    let (kind, a) = next(&mut options)?;
    if kind != 5 || a.len() != 24 || !options.is_empty() {
        return Err(Error::Options);
    }
    if a[0] & 0xe0 != 0x20 {
        return Err(Error::Address);
    }
    let address = Address::new(a[..16].try_into().unwrap()).map_err(|_| Error::Address)?;
    let preferred = u32::from_be_bytes(a[16..20].try_into().unwrap());
    let valid = u32::from_be_bytes(a[20..24].try_into().unwrap());
    if t1 == 0
        || t1 >= t2
        || t2 >= valid
        || preferred == 0
        || preferred > valid
        || valid == u32::MAX
    {
        return Err(Error::Lifetime);
    }
    Ok(Offer {
        address,
        t1,
        t2,
        preferred,
        valid,
    })
}
fn write_udp(source: Address, msg: &[u8], output: &mut [u8]) -> Result<usize, Error> {
    if msg.len() > MAX_MESSAGE {
        return Err(Error::Length);
    }
    let n = 8 + msg.len();
    if output.len() < n {
        return Err(Error::Length);
    }
    output[..2].copy_from_slice(&CLIENT_PORT.to_be_bytes());
    output[2..4].copy_from_slice(&SERVER_PORT.to_be_bytes());
    output[4..6].copy_from_slice(&(n as u16).to_be_bytes());
    output[6..8].fill(0);
    output[8..n].copy_from_slice(msg);
    let c = ipv6::transport_checksum(source.octets(), ipv6::DHCPV6_SERVERS, 17, &output[..n]);
    output[6..8].copy_from_slice(&(if c == 0 { 0xffff } else { c }).to_be_bytes());
    Ok(n)
}
fn parse_udp(source: Address, dst: Address, bytes: &[u8]) -> Result<&[u8], Error> {
    if bytes.len() < 8
        || bytes.len() > MAX_MESSAGE + 8
        || usize::from(u16::from_be_bytes([bytes[4], bytes[5]])) != bytes.len()
    {
        return Err(Error::Length);
    }
    if bytes[..2] != SERVER_PORT.to_be_bytes() || bytes[2..4] != CLIENT_PORT.to_be_bytes() {
        return Err(Error::Ports);
    }
    if bytes[6..8] == [0; 2]
        || ipv6::transport_checksum(source.octets(), dst.octets(), 17, bytes) != 0
    {
        return Err(Error::Checksum);
    }
    Ok(&bytes[8..])
}
impl Client {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        local: Address,
        mac: MacAddress,
        server: Address,
        server_mac: MacAddress,
        client_duid: Duid,
        server_duid: Duid,
        iaid: u32,
        solicit_xid: [u8; 3],
        request_xid: [u8; 3],
        now: u64,
    ) -> Result<Self, Error> {
        if !ipv6::is_link_local(local)
            || !ipv6::is_link_local(server)
            || local == server
            || mac == server_mac
        {
            return Err(Error::Identity);
        }
        if client_duid == server_duid
            || client_duid != Duid::ethernet(mac)
            || server_duid != Duid::ethernet(server_mac)
            || solicit_xid == [0; 3]
            || request_xid == [0; 3]
            || solicit_xid == request_xid
        {
            return Err(Error::Identity);
        }
        Ok(Self {
            local,
            mac,
            server,
            server_mac,
            client_duid,
            server_duid,
            iaid,
            solicit_xid,
            request_xid,
            state: State::Initial,
            last_ms: now,
            deadline: now,
            offer: None,
            candidate: None,
        })
    }
    pub const fn state(&self) -> State {
        self.state
    }
    pub fn advance(&mut self, now: u64) -> Result<(), Error> {
        if now < self.last_ms {
            return Err(Error::Time);
        }
        self.last_ms = now;
        if matches!(
            self.state,
            State::Selecting | State::Offered | State::Requesting
        ) && now >= self.deadline
        {
            self.state = State::Failed;
            self.offer = None;
            return Err(Error::Expired);
        }
        if self.state == State::Candidate && now >= self.deadline {
            self.state = State::Expired;
            self.offer = None;
            self.candidate = None;
            return Err(Error::Expired);
        }
        Ok(())
    }
    pub fn candidate(&mut self, now: u64) -> Result<Option<LeaseCandidate>, Error> {
        self.advance(now)?;
        Ok(self.candidate)
    }
    fn send<D: NetworkDevice>(
        &self,
        interface: &mut NetworkInterface<D>,
        request: bool,
    ) -> Result<(), Error> {
        if interface.info().mac_address() != self.mac {
            return Err(Error::Interface);
        }
        let mut msg = [0; MAX_MESSAGE];
        msg[0] = if request { REQUEST } else { SOLICIT };
        msg[1..4].copy_from_slice(&if request {
            self.request_xid
        } else {
            self.solicit_xid
        });
        let mut i = 4;
        tlv(&mut msg, &mut i, 1, &self.client_duid.0)?;
        if request {
            tlv(&mut msg, &mut i, 2, &self.server_duid.0)?;
        }
        tlv(&mut msg, &mut i, 8, &[0; 2])?;
        let mut ia = [0; 40];
        ia[..4].copy_from_slice(&self.iaid.to_be_bytes());
        let n = if request {
            let offered = self.offer.ok_or(Error::State)?;
            ia[12..16].copy_from_slice(&[0, 5, 0, 24]);
            ia[16..32].copy_from_slice(&offered.address.octets());
            40
        } else {
            12
        };
        tlv(&mut msg, &mut i, 3, &ia[..n])?;
        let mut udp = [0; MAX_MESSAGE + 8];
        let n = write_udp(self.local, &msg[..i], &mut udp)?;
        let mut ip = [0; MAX_MESSAGE + 8 + 40];
        let n = ipv6::write_dhcpv6(self.local, &udp[..n], &mut ip).map_err(|_| Error::Packet)?;
        let mut frame = [0; MAX_MESSAGE + 8 + 40 + 14];
        let n = ethernet::write_frame(
            [0x33, 0x33, 0, 1, 0, 2],
            self.mac,
            ethernet::ETHERTYPE_IPV6,
            &ip[..n],
            &mut frame,
        )
        .map_err(|_| Error::Packet)?;
        interface.transmit(&frame[..n]).map_err(Error::Network)
    }
    pub fn solicit<D: NetworkDevice>(
        &mut self,
        interface: &mut NetworkInterface<D>,
        now: u64,
    ) -> Result<(), Error> {
        self.advance(now)?;
        if self.state != State::Initial {
            return Err(Error::State);
        }
        let deadline = now.checked_add(TIMEOUT_MS).ok_or(Error::Time)?;
        self.send(interface, false)?;
        self.state = State::Selecting;
        self.deadline = deadline;
        Ok(())
    }
    pub fn request<D: NetworkDevice>(
        &mut self,
        interface: &mut NetworkInterface<D>,
        now: u64,
    ) -> Result<(), Error> {
        self.advance(now)?;
        if self.state != State::Offered {
            return Err(Error::State);
        }
        let deadline = now.checked_add(TIMEOUT_MS).ok_or(Error::Time)?;
        self.send(interface, true)?;
        self.state = State::Requesting;
        self.deadline = deadline;
        Ok(())
    }
    pub fn receive(&mut self, bytes: &[u8], now: u64) -> Result<(), Error> {
        self.advance(now)?;
        let (ty, xid) = match self.state {
            State::Selecting => (ADVERTISE, self.solicit_xid),
            State::Requesting => (REPLY, self.request_xid),
            _ => return Err(Error::State),
        };
        let f = ethernet::Frame::parse(bytes).map_err(|_| Error::Packet)?;
        if f.ether_type != ethernet::ETHERTYPE_IPV6
            || f.source != self.server_mac
            || f.destination != self.mac.octets()
        {
            return Err(Error::Peer);
        }
        let p = ipv6::Packet::parse(f.payload).map_err(|_| Error::Packet)?;
        if p.header.source != self.server || p.header.destination != self.local {
            return Err(Error::Peer);
        }
        if p.header.next_header != 17 {
            return Err(Error::Type);
        }
        let msg = parse_udp(self.server, self.local, p.payload)?;
        if msg.len() < 4 || msg[0] != ty {
            return Err(Error::Type);
        }
        if msg[1..4] != xid {
            return Err(Error::Xid);
        }
        let mut options = &msg[4..];
        let mut client = false;
        let mut server = false;
        let mut ia = None;
        while !options.is_empty() {
            let (kind, b) = next(&mut options)?;
            match kind {
                1 if !client => {
                    if b != self.client_duid.0 {
                        return Err(Error::Identity);
                    }
                    client = true;
                }
                2 if !server => {
                    if b != self.server_duid.0 {
                        return Err(Error::Identity);
                    }
                    server = true;
                }
                3 if ia.is_none() => {
                    ia = Some(parse_ia(b, self.iaid)?);
                }
                _ => return Err(Error::Options),
            }
        }
        if !client || !server {
            return Err(Error::Options);
        }
        let offer = ia.ok_or(Error::Options)?;
        if ty == ADVERTISE {
            self.offer = Some(offer);
            self.state = State::Offered;
            return Ok(());
        }
        if self.offer.ok_or(Error::State)?.address != offer.address {
            return Err(Error::Address);
        }
        let time = |secs: u32| now.checked_add(u64::from(secs) * 1000).ok_or(Error::Time);
        let c = LeaseCandidate {
            address: offer.address,
            renew_at_ms: time(offer.t1)?,
            rebind_at_ms: time(offer.t2)?,
            preferred_until_ms: time(offer.preferred)?,
            valid_until_ms: time(offer.valid)?,
        };
        self.deadline = c.valid_until_ms;
        self.candidate = Some(c);
        self.state = State::Candidate;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LinkState, NetworkDeviceInfo};
    fn mac(n: u8) -> MacAddress {
        MacAddress::new([2, 0, 0, 0, 0, n]).unwrap()
    }
    fn link(n: u8) -> Address {
        Address::new([0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, n]).unwrap()
    }
    fn address(n: u8) -> Address {
        Address::new([0x20, 1, 0x0d, 0xb8, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, n]).unwrap()
    }
    const ID: u32 = 0x12345678;
    const X1: [u8; 3] = [1, 2, 3];
    const X2: [u8; 3] = [4, 5, 6];
    fn client() -> Client {
        Client::new(
            link(1),
            mac(1),
            link(2),
            mac(2),
            Duid::ethernet(mac(1)),
            Duid::ethernet(mac(2)),
            ID,
            X1,
            X2,
            0,
        )
        .unwrap()
    }
    struct Device {
        bytes: [u8; 160],
        len: usize,
        tx: u8,
        busy: bool,
    }
    impl NetworkDevice for Device {
        fn info(&self) -> NetworkDeviceInfo {
            NetworkDeviceInfo::new(mac(1), 160).unwrap()
        }
        fn link_state(&self) -> LinkState {
            LinkState::Up
        }
        fn poll_receive(&mut self, _: &mut [u8]) -> Result<Option<usize>, NetworkError> {
            Ok(None)
        }
        fn transmit(&mut self, bytes: &[u8]) -> Result<(), NetworkError> {
            if self.busy {
                return Err(NetworkError::WouldBlock);
            }
            self.bytes[..bytes.len()].copy_from_slice(bytes);
            self.len = bytes.len();
            self.tx += 1;
            Ok(())
        }
    }
    fn device() -> NetworkInterface<Device> {
        NetworkInterface::new(Device {
            bytes: [0; 160],
            len: 0,
            tx: 0,
            busy: false,
        })
    }
    fn response(ty: u8, xid: [u8; 3], addr: Address) -> ([u8; 160], usize) {
        let mut m = [0; 96];
        m[0] = ty;
        m[1..4].copy_from_slice(&xid);
        let mut i = 4;
        tlv(&mut m, &mut i, 1, &Duid::ethernet(mac(1)).0).unwrap();
        tlv(&mut m, &mut i, 2, &Duid::ethernet(mac(2)).0).unwrap();
        let mut ia = [0; 40];
        ia[..4].copy_from_slice(&ID.to_be_bytes());
        ia[4..8].copy_from_slice(&20_u32.to_be_bytes());
        ia[8..12].copy_from_slice(&40_u32.to_be_bytes());
        ia[12..16].copy_from_slice(&[0, 5, 0, 24]);
        ia[16..32].copy_from_slice(&addr.octets());
        ia[32..36].copy_from_slice(&50_u32.to_be_bytes());
        ia[36..40].copy_from_slice(&60_u32.to_be_bytes());
        tlv(&mut m, &mut i, 3, &ia).unwrap();
        let mut u = [0; 104];
        u[..2].copy_from_slice(&SERVER_PORT.to_be_bytes());
        u[2..4].copy_from_slice(&CLIENT_PORT.to_be_bytes());
        u[4..6].copy_from_slice(&((i + 8) as u16).to_be_bytes());
        u[8..8 + i].copy_from_slice(&m[..i]);
        let sum = ipv6::transport_checksum(link(2).octets(), link(1).octets(), 17, &u[..i + 8]);
        u[6..8].copy_from_slice(&(if sum == 0 { 0xffff } else { sum }).to_be_bytes());
        let mut packet = [0; 144];
        let n = ipv6::write_packet(
            ipv6::Header {
                source: link(2),
                destination: link(1),
                traffic_class: 0,
                flow_label: 0,
                next_header: 17,
                hop_limit: 64,
            },
            &u[..i + 8],
            &mut packet,
        )
        .unwrap();
        let mut f = [0; 160];
        let n = ethernet::write_frame(
            mac(1).octets(),
            mac(2),
            ethernet::ETHERTYPE_IPV6,
            &packet[..n],
            &mut f,
        )
        .unwrap();
        (f, n)
    }
    fn fix(f: &mut [u8]) {
        f[60..62].fill(0);
        let s = ipv6::transport_checksum(
            f[22..38].try_into().unwrap(),
            f[38..54].try_into().unwrap(),
            17,
            &f[54..],
        );
        f[60..62].copy_from_slice(&(if s == 0 { 0xffff } else { s }).to_be_bytes());
    }
    #[test]
    fn exact_solicit_request_candidate_expiry() {
        let mut c = client();
        let mut d = device();
        c.solicit(&mut d, 0).unwrap();
        let raw = d.into_device();
        assert_eq!(raw.tx, 1);
        assert_eq!(
            &raw.bytes[..14],
            &[0x33, 0x33, 0, 1, 0, 2, 2, 0, 0, 0, 0, 1, 0x86, 0xdd]
        );
        assert_eq!(&raw.bytes[38..54], &ipv6::DHCPV6_SERVERS);
        assert_eq!(
            ipv6::Packet::parse(&raw.bytes[14..raw.len]),
            Err(ipv6::Error::InvalidAddress)
        );
        let mut d = NetworkInterface::new(raw);
        let (f, n) = response(ADVERTISE, X1, address(3));
        c.receive(&f[..n], 1).unwrap();
        assert_eq!(c.candidate(1), Ok(None));
        c.request(&mut d, 1).unwrap();
        let raw = d.into_device();
        assert_eq!(raw.tx, 2);
        assert_eq!(&raw.bytes[62..66], &[3, 4, 5, 6]);
        assert_eq!(&raw.bytes[raw.len - 8..raw.len], &[0; 8]);
        let (f, n) = response(REPLY, X2, address(3));
        c.receive(&f[..n], 2).unwrap();
        let cfg = c.candidate(2).unwrap().unwrap();
        assert_eq!(cfg.address, address(3));
        assert_eq!(
            (
                cfg.renew_at_ms,
                cfg.rebind_at_ms,
                cfg.preferred_until_ms,
                cfg.valid_until_ms
            ),
            (20002, 40002, 50002, 60002)
        );
        assert_eq!(c.candidate(60001), Ok(Some(cfg)));
        assert_eq!(c.candidate(60002), Err(Error::Expired));
        assert_eq!(c.state(), State::Expired);
        assert_eq!(c.candidate(60003), Ok(None));
    }
    #[test]
    fn wrong_frames_do_not_create_offer_or_candidate() {
        let mut c = client();
        let mut d = device();
        c.solicit(&mut d, 0).unwrap();
        let (good, n) = response(ADVERTISE, X1, address(3));
        for i in 0..n {
            assert!(c.receive(&good[..i], 1).is_err());
        }
        for (i, v, error, recompute) in [
            (63, 9, Error::Xid, true),
            (54, 9, Error::Ports, true),
            (60, good[60] ^ 1, Error::Checksum, false),
            (11, 3, Error::Peer, false),
            (37, 3, Error::Peer, true),
            (79, 0xff, Error::Identity, true),
            (93, 0xff, Error::Identity, true),
            (101, 0xff, Error::Iaid, true),
            (95, 0xff, Error::Options, true),
            (114, 0xfe, Error::Address, true),
        ] {
            let mut f = good;
            f[i] = v;
            if recompute {
                fix(&mut f[..n]);
            }
            assert_eq!(c.receive(&f[..n], 1), Err(error));
            assert_eq!(c.state(), State::Selecting);
            assert_eq!(c.candidate(1), Ok(None));
        }
        let mut f = good;
        f[60..62].fill(0);
        assert_eq!(c.receive(&f[..n], 1), Err(Error::Checksum));
    }
    #[test]
    fn timeout_late_reply_and_fresh_xids() {
        let mut c = client();
        let mut d = device();
        c.solicit(&mut d, 0).unwrap();
        let (f, n) = response(ADVERTISE, X1, address(3));
        c.receive(&f[..n], 1).unwrap();
        c.request(&mut d, 1).unwrap();
        assert_eq!(c.advance(4001), Err(Error::Expired));
        assert_eq!(c.state(), State::Failed);
        let (f, n) = response(REPLY, X2, address(3));
        assert_eq!(c.receive(&f[..n], 4002), Err(Error::State));
        let mut c = Client::new(
            link(1),
            mac(1),
            link(2),
            mac(2),
            Duid::ethernet(mac(1)),
            Duid::ethernet(mac(2)),
            ID,
            [7, 8, 9],
            [10, 11, 12],
            4002,
        )
        .unwrap();
        c.solicit(&mut d, 4002).unwrap();
        let (f, n) = response(ADVERTISE, X1, address(3));
        assert_eq!(c.receive(&f[..n], 4003), Err(Error::Xid));
        assert_eq!(c.candidate(4003), Ok(None));
        assert_eq!(c.advance(4002), Err(Error::Time));
    }
    #[test]
    fn reply_must_match_offer_and_lifetimes() {
        let mut c = client();
        let mut d = device();
        c.solicit(&mut d, 0).unwrap();
        let (f, n) = response(ADVERTISE, X1, address(3));
        c.receive(&f[..n], 1).unwrap();
        c.request(&mut d, 1).unwrap();
        let (f, n) = response(REPLY, X2, address(4));
        assert_eq!(c.receive(&f[..n], 2), Err(Error::Address));
        let (mut f, n) = response(REPLY, X2, address(3));
        f[130..134].copy_from_slice(&61_u32.to_be_bytes());
        fix(&mut f[..n]);
        assert_eq!(c.receive(&f[..n], 2), Err(Error::Lifetime));
        assert_eq!(c.candidate(2), Ok(None));
        assert_eq!(c.state(), State::Requesting);
    }
    #[test]
    fn failed_tx_does_not_change_state_and_checked_time() {
        let mut c = client();
        let mut raw = device().into_device();
        raw.busy = true;
        let mut d = NetworkInterface::new(raw);
        assert_eq!(
            c.solicit(&mut d, 0),
            Err(Error::Network(NetworkError::WouldBlock))
        );
        assert_eq!(c.state(), State::Initial);
        assert_eq!(c.solicit(&mut d, u64::MAX), Err(Error::Time));
        assert_eq!(c.state(), State::Initial);
    }
    #[test]
    fn mandatory_udp6_zero_result_encoded_as_ffff() {
        let mut u = [0; 10];
        for v in 0..=u16::MAX {
            let msg = v.to_be_bytes();
            write_udp(link(1), &msg, &mut u).unwrap();
            if u[6..8] == [0xff; 2] {
                assert_eq!(
                    ipv6::transport_checksum(link(1).octets(), ipv6::DHCPV6_SERVERS, 17, &u),
                    0
                );
                return;
            }
        }
        panic!("no checksum-zero vector");
    }
}
