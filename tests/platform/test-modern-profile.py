#!/usr/bin/env python3
"""Проверки запрета возврата BIOS/IDE/PATA и старого USB в QEMU."""

import importlib.util
import socket
import struct
from pathlib import Path
import unittest


ROOT = Path(__file__).resolve().parents[2]
QEMU_SCRIPT = ROOT / "scripts" / "qemu-hotplug.py"
BUILD_SCRIPT = ROOT / "build.rs"


def load_qemu():
    specification = importlib.util.spec_from_file_location("phoenix_qemu_hotplug", QEMU_SCRIPT)
    if specification is None or specification.loader is None:
        raise RuntimeError("Нельзя загрузить сценарий проверки QEMU")
    module = importlib.util.module_from_spec(specification)
    specification.loader.exec_module(module)
    return module


QEMU = load_qemu()


class ModernProfileTests(unittest.TestCase):
    def setUp(self):
        self.arguments = QEMU.build_qemu_command(
            "phoenixos-uefi.img",
            "OVMF_CODE.fd",
            "OVMF_VARS.fd",
            "phoenix-nvme.img",
            "monitor.sock",
        )

    def check_rejected(self, arguments):
        with self.assertRaises(ValueError):
            QEMU.validate_modern_qemu_profile(arguments)

    def without_device(self, device):
        arguments = list(self.arguments)
        index = arguments.index(device)
        self.assertEqual(arguments[index - 1], "-device")
        del arguments[index - 1:index + 1]
        return arguments

    def test_uefi_boot_and_modern_devices(self):
        QEMU.validate_modern_qemu_profile(self.arguments)
        text = BUILD_SCRIPT.read_text(encoding="utf-8")
        self.assertIn("bootloader::UefiBoot::new(&kernel)", text)
        self.assertNotIn("bootloader::BiosBoot", text)
        self.assertTrue(any("drive=phoenix-boot" in item and "bootindex=1" in item for item in self.arguments))

    def test_implicit_legacy_devices_are_forbidden(self):
        self.check_rejected([part for part in self.arguments if part != "-nodefaults"])
        self.check_rejected(self.arguments + ["-hda", "old-disk.img"])
        self.check_rejected(self.arguments + ["-bios", "legacy.rom"])

    def test_ide_and_pata_are_not_reintroduced(self):
        self.check_rejected(self.arguments + ["-drive", "if=ide,format=raw,file=old.img"])
        self.check_rejected(self.arguments + ["-device", "ide-hd,drive=old"])
        self.check_rejected(self.arguments + ["-device", "piix3-ide"])
        self.check_rejected(self.arguments + ["-drive", "file=old.img,format=raw"])

    def test_uhci_ohci_and_ehci_are_not_reintroduced(self):
        for name in ("usb-uhci", "usb-ohci", "usb-ehci", "ich9-ehci1", "ich9-uhci1"):
            with self.subTest(controller=name):
                self.check_rejected(self.arguments + ["-device", name + ",id=old-usb"])

    def test_requires_modern_q35_nvme_xhci_and_nvme_boot(self):
        modern = list(self.arguments)
        machine = modern.index("-machine") + 1
        modern[machine] = "pc,accel=kvm"
        self.check_rejected(modern)

        self.check_rejected(
            self.without_device("qemu-xhci,id=phoenix-xhci")
        )
        self.check_rejected(
            self.without_device("nvme,id=phoenix-boot-nvme,serial=PhoenixBoot01,drive=phoenix-boot,bootindex=1")
        )
        self.check_rejected(
            self.without_device("nvme,id=phoenix-nvme,serial=PhoenixNVM01,drive=phoenix-nvm")
        )

    def test_only_isolated_modern_network_backend(self):
        i = self.arguments.index("-netdev") + 1
        for backend in ("user,id=phoenix-net", "tap,id=phoenix-net", "bridge,id=phoenix-net",
                        "socket,id=phoenix-net,listen=:8080", "socket,id=phoenix-net,fd=3,other=4"):
            with self.subTest(backend=backend):
                args = list(self.arguments)
                args[i] = backend
                self.check_rejected(args)
        self.check_rejected(self.arguments + ["-nic", "user"])
        self.check_rejected(self.arguments + ["-netdev", "user,id=other"])
        args = list(self.arguments)
        index = next(i for i, part in enumerate(args) if part.startswith("virtio-net-pci,"))
        args[index] = args[index].replace("disable-legacy=on", "disable-legacy=off")
        self.check_rejected(args)

    def test_host_exchange_checks_bytes_and_returns_exact_reply(self):
        guest_mac = bytes.fromhex("525400123456")
        host_mac = bytes.fromhex("020000000002")
        sequence = 9
        payload = bytes(sequence ^ i for i in range(14, 64))
        frame = host_mac + guest_mac + b"\x88\xb5" + payload
        host, guest = socket.socketpair()
        with host, guest:
            host.settimeout(1)
            guest.settimeout(1)
            guest.sendall(struct.pack("!I", len(frame)) + frame)
            QEMU.exchange_net_frame(host, sequence)
            self.assertEqual(QEMU.read_exact(guest, 4), struct.pack("!I", 64))
            self.assertEqual(QEMU.read_exact(guest, 64), guest_mac + host_mac + b"\x88\xb5" + bytes(b ^ 0xa5 for b in payload))
            guest.sendall(struct.pack("!I", len(frame)) + bytes(64))
            with self.assertRaises(RuntimeError):
                QEMU.exchange_net_frame(host, sequence)

    def test_host_arp_exact_request_and_reply(self):
        guest_mac = bytes.fromhex("525400123456")
        host_mac = bytes.fromhex("020000000002")
        guest_ip, host_ip = bytes([192, 0, 2, 1]), bytes([192, 0, 2, 2])
        # Independent literal request bytes including deterministic zero padding.
        request = bytes.fromhex("ffffffffffff52540012345608060001080006040001525400123456c0000201000000000000c0000202") + bytes(18)
        host, guest = socket.socketpair()
        with host, guest:
            host.settimeout(1)
            guest.settimeout(1)
            QEMU.send_net_frame(guest, request)
            QEMU.exchange_arp_request(host)
            QEMU.expect_net_frame(guest, QEMU.arp_frame(host_mac, host_ip, guest_mac, guest_ip, 2), "fixture reply")
            QEMU.send_arp_request_to_guest(host)
            QEMU.expect_net_frame(guest, QEMU.arp_frame(host_mac, host_ip, bytes(6), guest_ip, 1), "fixture request")
            QEMU.send_net_frame(guest, QEMU.arp_frame(guest_mac, guest_ip, host_mac, host_ip, 2))
            QEMU.expect_guest_arp_reply(host)
            # A retransmitted old request is not an accepted reply.
            QEMU.send_net_frame(guest, request)
            with self.assertRaises(RuntimeError):
                QEMU.expect_guest_arp_reply(host)

    def test_host_icmp_exact_checksum_and_negative_frame(self):
        self.assertEqual(QEMU.internet_checksum(bytes.fromhex("0001f203f4f5f6f7")), 0x220d)
        self.assertEqual(QEMU.internet_checksum(b"\x01"), 0xfeff)
        guest_mac = bytes.fromhex("525400123456")
        host_mac = bytes.fromhex("020000000002")
        guest_ip, host_ip = bytes([192, 0, 2, 1]), bytes([192, 0, 2, 2])
        request = QEMU.icmp_frame(guest_mac, host_mac, guest_ip, host_ip, 0x2301, 8, 0x1234, 1, b"phoenix-icmp!")
        self.assertEqual(len(request), 60)
        self.assertEqual(request[14:24], bytes.fromhex("45000029230140004001"))
        self.assertEqual(QEMU.internet_checksum(request[14:34]), 0)
        self.assertEqual(QEMU.internet_checksum(request[34:55]), 0)
        self.assertEqual(request[55:], bytes(5))
        host, guest = socket.socketpair()
        with host, guest:
            host.settimeout(1)
            guest.settimeout(1)
            QEMU.send_net_frame(guest, request)
            QEMU.exchange_icmp_request(host)
            QEMU.expect_net_frame(guest, QEMU.icmp_frame(host_mac, guest_mac, host_ip, guest_ip, 0x4301, 0, 0x1234, 1, b"phoenix-icmp!"), "fixture reply")
            QEMU.send_icmp_request_to_guest(host, corrupt=True)
            self.assertEqual(QEMU.read_exact(guest, 4), struct.pack("!I", 60))
            invalid = QEMU.read_exact(guest, 60)
            self.assertNotEqual(QEMU.internet_checksum(invalid[34:52]), 0)
            self.assertEqual(invalid[38:42], bytes.fromhex("dead0003"))
            QEMU.send_icmp_request_to_guest(host)
            QEMU.expect_net_frame(guest, QEMU.icmp_frame(host_mac, guest_mac, host_ip, guest_ip, 0x4303, 8, 0x4321, 2, b"host-echo\x00"), "fixture request")
            QEMU.send_net_frame(guest, QEMU.icmp_frame(guest_mac, host_mac, guest_ip, host_ip, 0x2302, 0, 0x4321, 2, b"host-echo\x00"))
            QEMU.expect_guest_icmp_reply(host)
            QEMU.send_net_frame(guest, QEMU.icmp_frame(guest_mac, host_mac, guest_ip, host_ip, 0x2302, 0, 0xdead, 3, b"host-echo\x00"))
            with self.assertRaises(RuntimeError):
                QEMU.expect_guest_icmp_reply(host)
            QEMU.send_net_frame(guest, request)
            with self.assertRaises(RuntimeError):
                QEMU.expect_guest_icmp_reply(host)

    def test_host_udp_exact_checksum_and_negative_frames(self):
        guest_mac = bytes.fromhex("525400123456")
        host_mac = bytes.fromhex("020000000002")
        guest_ip, host_ip = bytes([192, 0, 2, 1]), bytes([192, 0, 2, 2])
        request = QEMU.udp_frame(guest_mac, host_mac, guest_ip, host_ip, 0x2401, 9000, 9001, b"phoenix-udp")
        self.assertEqual(len(request), 60)
        self.assertEqual(request[14:24], bytes.fromhex("45000027240140004011"))
        self.assertEqual(QEMU.internet_checksum(request[14:34]), 0)
        self.assertEqual(QEMU.internet_checksum(guest_ip + host_ip + bytes.fromhex("00110013") + request[34:53]), 0)
        self.assertEqual(request[53:], bytes(7))
        host, guest = socket.socketpair()
        with host, guest:
            host.settimeout(1)
            guest.settimeout(1)
            QEMU.send_net_frame(guest, request)
            QEMU.exchange_udp_request(host)
            QEMU.expect_net_frame(guest, QEMU.udp_frame(host_mac, guest_mac, host_ip, guest_ip, 0x4401, 9001, 9000, b"phoenix-udp"), "fixture reply")
            QEMU.send_udp_request_to_guest(host, "corrupt")
            self.assertEqual(QEMU.read_exact(guest, 4), struct.pack("!I", 60))
            invalid = QEMU.read_exact(guest, 60)
            self.assertNotEqual(QEMU.internet_checksum(host_ip + guest_ip + bytes.fromhex("00110010") + invalid[34:50]), 0)
            QEMU.send_udp_request_to_guest(host, "wrong-port")
            QEMU.expect_net_frame(guest, QEMU.udp_frame(host_mac, guest_mac, host_ip, guest_ip, 0x4403, 9001, 9002, b"bad-port"), "fixture wrong port")
            QEMU.send_udp_request_to_guest(host, "valid")
            QEMU.expect_net_frame(guest, QEMU.udp_frame(host_mac, guest_mac, host_ip, guest_ip, 0x4404, 9001, 9000, b"host-udp"), "fixture request")
            QEMU.send_net_frame(guest, QEMU.udp_frame(guest_mac, host_mac, guest_ip, host_ip, 0x2402, 9000, 9001, b"host-udp"))
            QEMU.expect_guest_udp_reply(host)
            QEMU.send_net_frame(guest, QEMU.udp_frame(guest_mac, host_mac, guest_ip, host_ip, 0x2402, 9000, 9001, b"bad-data"))
            with self.assertRaises(RuntimeError):
                QEMU.expect_guest_udp_reply(host)

    def test_host_tcp_exact_handshake_data_close_and_negative_frames(self):
        request = QEMU.tcp_frame(True, 0x2501, 100, 0, 2)
        self.assertEqual(len(request), 60)
        self.assertEqual(request[14:24], bytes.fromhex("45000028250140004006"))
        self.assertEqual(QEMU.internet_checksum(request[14:34]), 0)
        self.assertEqual(QEMU.internet_checksum(bytes([192,0,2,1,192,0,2,2])+bytes.fromhex("00060014")+request[34:54]), 0)
        self.assertEqual(request[54:], bytes(6))
        host, guest = socket.socketpair()
        with host, guest:
            host.settimeout(1)
            guest.settimeout(1)
            tx=rx=0
            for index, (_, outgoing, incoming) in enumerate(QEMU.TCP_STAGES):
                for fields in outgoing:
                    QEMU.send_net_frame(guest, QEMU.tcp_frame(True, *fields))
                    tx += 1
                QEMU.exchange_tcp_stage(host, index)
                if incoming is not None:
                    expected = QEMU.tcp_frame(False, *incoming)
                    QEMU.expect_net_frame(guest, expected, "fixture RX")
                    segment_len = int.from_bytes(expected[16:18],"big") - 20
                    checksum = QEMU.internet_checksum(bytes([192,0,2,2,192,0,2,1])+struct.pack("!BBH",0,6,segment_len)+expected[34:34+segment_len])
                    self.assertEqual(checksum == 0, not incoming[5])
                    rx += 1
            self.assertEqual((tx, rx), (11,12))
            QEMU.send_net_frame(guest, request)
            with self.assertRaises(RuntimeError):
                QEMU.exchange_tcp_stage(host, len(QEMU.TCP_STAGES)-1)

    def test_host_socket_cpl3_transcript(self):
        guest_mac = bytes.fromhex("525400123456")
        host_mac = bytes.fromhex("020000000002")
        guest_ip, host_ip = bytes([192,0,2,1]), bytes([192,0,2,2])
        self.assertEqual(QEMU.socket_gate()[:14],guest_mac+host_mac+bytes.fromhex("88b5"))
        self.assertEqual(len(QEMU.socket_gate()),60)
        self.assertEqual(QEMU.socket_end_gate()[14:24],b"socket-end")
        self.assertEqual(len(QEMU.socket_end_gate()),60)
        def tcp(to_host, ipid, seq, ack, flags, data=b"", ports=(9300,9301)):
            return QEMU.tcp_frame(to_host,ipid,seq,ack,flags,data,ports=ports)
        txs={
            0:[QEMU.udp_frame(guest_mac,host_mac,guest_ip,host_ip,0x2601,9200,9201,b"socket-udp")],
            2:[tcp(True,0x2602,1000,0,2)],
            3:[tcp(True,0x2603,1001,2001,16),tcp(True,0x2604,1001,2001,24,b"socket-tcp")],
            4:[tcp(True,0x2605,1011,2009,16),tcp(True,0x2606,1011,2009,20)],
            5:[tcp(True,0x2607,66536,3001,18,ports=(9400,9401))],
            6:[tcp(True,0x2608,66537,3008,16,ports=(9400,9401)),tcp(True,0x2609,66537,3008,24,b"accepted",ports=(9400,9401)),tcp(True,0x260a,66545,3008,20,ports=(9400,9401))]
        }
        rxs={
            0:[QEMU.udp_frame(host_mac,guest_mac,host_ip,guest_ip,0x4601,9201,9200,b"peer-udp")],
            2:[tcp(False,0x4602,2000,1001,18)],
            3:[tcp(False,0x4603,2001,1011,24,b"peer-tcp")],
            5:[tcp(False,0x4604,3000,0,2,ports=(9400,9401)),tcp(False,0x4605,3001,66537,24,b"passive",ports=(9400,9401))]
        }
        host,guest=socket.socketpair()
        with host,guest:
            host.settimeout(1)
            guest.settimeout(1)
            for stage in range(len(QEMU.SOCKET_MARKERS)):
                for frame in txs.get(stage,[]):QEMU.send_net_frame(guest,frame)
                QEMU.exchange_socket_stage(host,stage)
                for frame in rxs.get(stage,[]):QEMU.expect_net_frame(guest,frame,"fixture socket RX")
            self.assertEqual(sum(map(len,txs.values())),10)
            self.assertEqual(sum(map(len,rxs.values())),5)
            QEMU.send_net_frame(guest,txs[0][0])
            with self.assertRaisesRegex(RuntimeError,"неожиданный TX.*prefix="):QEMU.exchange_socket_stage(host,8)
        host,guest=socket.socketpair()
        with host:
            guest.close()
            with self.assertRaisesRegex(RuntimeError,"EOF до разрешения"):QEMU.exchange_socket_stage(host,8)

    def test_host_dhcp_dora_transcript(self):
        tx = {0:QEMU.dhcp_frame(1,0x2701),3:QEMU.dhcp_frame(3,0x2702),
              7:QEMU.dhcp_frame(1,0x2703,xid=0x10203041)}
        rx = [QEMU.dhcp_frame(2,0x4701,xid=0x10203042),
              QEMU.dhcp_frame(2,0x4702,bad_options=True),
              QEMU.dhcp_frame(2,0x4703),
              QEMU.dhcp_frame(5,0x4704,source=bytes([192,0,2,3])),
              QEMU.dhcp_frame(5,0x4705,mac=bytes.fromhex("020000000003")),
              QEMU.dhcp_frame(5,0x4706,address=bytes([192,0,2,11])),
              QEMU.dhcp_frame(5,0x4707),
              QEMU.dhcp_frame(2,0x4708,xid=0x10203041),QEMU.dhcp_end_gate()]
        host,guest=socket.socketpair()
        with host,guest:
            host.settimeout(1)
            guest.settimeout(1)
            for stage in range(len(QEMU.DHCP_MARKERS)):
                if stage in tx:
                    frame=tx[stage]
                    self.assertEqual(frame[:6],bytes([255]*6))
                    self.assertEqual(frame[26:34],bytes(4)+bytes([255]*4))
                    self.assertEqual(struct.unpack("!HH",frame[34:38]),(68,67))
                    self.assertEqual(QEMU.internet_checksum(frame[14:34]),0)
                    pseudo=frame[26:34]+struct.pack("!BBH",0,17,len(frame)-34)
                    self.assertEqual(QEMU.internet_checksum(pseudo+frame[34:]),0)
                    self.assertEqual(frame[42+236:42+240],bytes([99,130,83,99]))
                    QEMU.send_net_frame(guest,frame)
                QEMU.exchange_dhcp_stage(host,stage)
                QEMU.expect_net_frame(guest,rx[stage],"fixture DHCP RX")
            self.assertEqual(len(tx),3)
            self.assertEqual(len(rx),9)
            QEMU.send_net_frame(guest,tx[0])
            with self.assertRaisesRegex(RuntimeError,"неожиданный TX prefix="):
                QEMU.exchange_dhcp_stage(host,8)
        host,guest=socket.socketpair()
        with host:
            guest.close()
            with self.assertRaisesRegex(RuntimeError,"EOF до разрешения"):
                QEMU.exchange_dhcp_stage(host,8)

    def test_host_dns_exact_transcript(self):
        guest,host=bytes.fromhex("525400123456"),bytes.fromhex("020000000002")
        guest_ip,host_ip=bytes([192,0,2,1]),bytes([192,0,2,2])
        tx={0:QEMU.arp_frame(guest,guest_ip,bytes(6),host_ip,1),1:QEMU.dns_frame(True,0x2801),
            8:QEMU.dns_frame(True,0x2802,xid=0x3413,port=53001),
            9:QEMU.dns_frame(True,0x2803,xid=0x3414,port=53002)}
        rx=[QEMU.arp_frame(host,host_ip,guest,guest_ip,2),
            QEMU.dns_frame(False,0x4801,source_port=54),QEMU.dns_frame(False,0x4802,xid=0x3415),
            QEMU.dns_frame(False,0x4803,mode="question"),QEMU.dns_frame(False,0x4804,mode="tc"),
            QEMU.dns_frame(False,0x4805,mode="loop"),QEMU.dns_frame(False,0x4806,mode="owner"),
            QEMU.dns_frame(False,0x4807),QEMU.dns_frame(False,0x4808,xid=0x3413,port=53001,mode="nxdomain"),
            QEMU.dns_frame(False,0x4809,xid=0x3414,port=53002),QEMU.dns_end_gate()]
        a,b=socket.socketpair()
        with a,b:
            a.settimeout(1);b.settimeout(1)
            for stage in range(len(QEMU.DNS_MARKERS)):
                if stage in tx:
                    f=tx[stage]
                    if stage:
                        self.assertEqual(f[:6],host)
                        self.assertEqual(f[26:34],guest_ip+host_ip)
                        self.assertEqual(struct.unpack("!HH",f[34:38]),(53000 if stage==1 else 53001 if stage==8 else 53002,53))
                        self.assertEqual(QEMU.internet_checksum(f[14:34]),0)
                        pseudo=f[26:34]+struct.pack("!BBH",0,17,len(f)-34)
                        self.assertEqual(QEMU.internet_checksum(pseudo+f[34:]),0)
                        self.assertEqual(f[44:54],struct.pack("!5H",0x0100,1,0,0,0))
                        self.assertEqual(f[54:],b"\x07example\x04test\x00\x00\x01\x00\x01")
                    QEMU.send_net_frame(b,f)
                QEMU.exchange_dns_stage(a,stage)
                QEMU.expect_net_frame(b,rx[stage],"fixture DNS RX")
            self.assertEqual((len(tx),len(rx)),(4,11))
            # The valid reply has two complete A entries with compressed owner.
            data=rx[7][42:]
            self.assertEqual(data[30:32],b"\xc0\x0c")
            self.assertEqual(data[46:48],b"\xc0\x1e")
            self.assertEqual(data[42:46],bytes([192,0,2,20]))
            self.assertEqual(data[58:62],bytes([192,0,2,21]))
            QEMU.send_net_frame(b,tx[1])
            with self.assertRaisesRegex(RuntimeError,"неожиданный TX prefix="):
                QEMU.exchange_dns_stage(a,10)
        a,b=socket.socketpair()
        with a:
            b.close()
            with self.assertRaisesRegex(RuntimeError,"EOF до разрешения"):
                QEMU.exchange_dns_stage(a,10)

    def test_host_dhcpv6_candidate_transcript(self):
        tx,rx=QEMU.dhcpv6_frames()
        self.assertEqual(len(tx),4);self.assertEqual(len(rx),20)
        self.assertEqual(tx[0][:14],bytes.fromhex("33330001000252540012345686dd"))
        self.assertEqual(tx[0][22:38],QEMU.SLAAC_LINK)
        self.assertEqual(tx[0][38:54],QEMU.DHCPV6_SERVERS)
        self.assertEqual(tx[0][54:58],struct.pack("!HH",546,547))
        self.assertEqual(rx[11][54:58],struct.pack("!HH",547,546))
        self.assertEqual(tx[0][62:66],bytes([1,1,2,3]))
        self.assertEqual(tx[12][62:66],bytes([3,4,5,6]))
        self.assertEqual(tx[16][62:66],bytes([1,7,8,9]))
        self.assertEqual(tx[18][62:66],bytes([3,10,11,12]))
        self.assertEqual(tx[12][-8:],bytes(8)) # IAADDR hint lifetimes zero
        for f in (*tx.values(),rx[11],rx[15],rx[17],rx[18]):
            self.assertNotEqual(f[60:62],bytes(2))
            self.assertEqual(QEMU.internet_checksum(f[22:54]+struct.pack("!I3xB",len(f)-54,17)+f[54:]),0)
        self.assertEqual(rx[1][60:62],bytes(2))
        self.assertNotEqual(QEMU.internet_checksum(rx[2][22:54]+struct.pack("!I3xB",len(rx[2])-54,17)+rx[2][54:]),0)
        a,b=socket.socketpair()
        with a,b:
            a.settimeout(5);b.settimeout(5)
            for stage in range(len(QEMU.DHCPV6_MARKERS)):
                if stage in tx:QEMU.send_net_frame(b,tx[stage])
                QEMU.exchange_dhcpv6_stage(a,stage)
                QEMU.expect_net_frame(b,rx[stage],"DHCPv6 fixture")
            QEMU.send_net_frame(b,tx[0])
            with self.assertRaisesRegex(RuntimeError,"неожиданный TX prefix="):
                QEMU.exchange_dhcpv6_stage(a,19)
            QEMU.expect_net_frame(a,tx[0],"discard intentional unexpected TX")
        a,b=socket.socketpair()
        with a:
            b.close()
            with self.assertRaisesRegex(RuntimeError,"EOF до разрешения"):
                QEMU.exchange_dhcpv6_stage(a,19)

    def test_host_slaac_lifecycle_transcript(self):
        tx,rx=QEMU.slaac_frames()
        self.assertEqual(len(tx),7)
        self.assertEqual(len(rx),15)
        self.assertEqual(tx[0][:14],bytes.fromhex("3333ffbcdef052540012345686dd"))
        self.assertEqual(tx[0][22:38],bytes(16))
        self.assertEqual(tx[0][38:54],bytes.fromhex("ff0200000000000000000001ffbcdef0"))
        self.assertEqual(len(tx[0]),78)
        self.assertEqual(tx[2][:14],bytes.fromhex("33330000000252540012345686dd"))
        self.assertEqual(tx[2][22:38],QEMU.SLAAC_LINK)
        self.assertEqual(rx[9][:6],bytes.fromhex("333300000001"))
        self.assertEqual(rx[9][58],0x20)
        self.assertEqual(rx[8][54],134)
        for f in (*tx.values(),rx[0],rx[8],rx[9],rx[11],rx[12]):
            self.assertEqual(QEMU.internet_checksum(f[22:54]+struct.pack("!I3xB",len(f)-54,58)+f[54:]),0)
        self.assertNotEqual(QEMU.internet_checksum(rx[4][22:54]+struct.pack("!I3xB",len(rx[4])-54,58)+rx[4][54:]),0)
        a,b=socket.socketpair()
        with a,b:
            a.settimeout(2);b.settimeout(2)
            for stage in range(len(QEMU.SLAAC_MARKERS)):
                if stage in tx:QEMU.send_net_frame(b,tx[stage])
                QEMU.exchange_slaac_stage(a,stage)
                QEMU.expect_net_frame(b,rx[stage],"SLAAC fixture")
            QEMU.send_net_frame(b,tx[0])
            with self.assertRaisesRegex(RuntimeError,"неожиданный TX prefix="):
                QEMU.exchange_slaac_stage(a,14)
            QEMU.expect_net_frame(a,tx[0],"discard intentional unexpected TX")
        a,b=socket.socketpair()
        with a:
            b.close()
            with self.assertRaisesRegex(RuntimeError,"EOF до разрешения"):
                QEMU.exchange_slaac_stage(a,14)

    def test_host_icmpv6_ndp_exact_transcript(self):
        tx,rx=QEMU.icmpv6_ndp_frames()
        self.assertEqual(len(tx),4)
        self.assertEqual(len(rx),15)
        self.assertEqual(tx[1][:14],bytes.fromhex("3333ff00000252540012345686dd"))
        self.assertEqual(rx[9][:14],bytes.fromhex("3333ff00000102000000000286dd"))
        self.assertEqual(tx[1][38:54],bytes.fromhex("ff0200000000000000000001ff000002"))
        self.assertEqual(rx[9][38:54],bytes.fromhex("ff0200000000000000000001ff000001"))
        self.assertEqual(tx[1][54],135);self.assertEqual(tx[10][54],136)
        self.assertEqual(tx[1][21],255);self.assertEqual(tx[10][21],255)
        for f in (*tx.values(),rx[8],rx[9],rx[10],rx[13]):
            self.assertEqual(QEMU.internet_checksum(f[22:54]+struct.pack("!I3xB",len(f)-54,58)+f[54:]),0)
        self.assertNotEqual(QEMU.internet_checksum(rx[12][22:54]+struct.pack("!I3xB",len(rx[12])-54,58)+rx[12][54:]),0)
        a,b=socket.socketpair()
        with a,b:
            a.settimeout(1);b.settimeout(1)
            for stage in range(len(QEMU.ICMPV6_NDP_MARKERS)):
                if stage in tx:QEMU.send_net_frame(b,tx[stage])
                QEMU.exchange_icmpv6_ndp_stage(a,stage)
                QEMU.expect_net_frame(b,rx[stage],"ICMPv6/NDP fixture")
            QEMU.send_net_frame(b,tx[1])
            with self.assertRaisesRegex(RuntimeError,"неожиданный TX prefix="):
                QEMU.exchange_icmpv6_ndp_stage(a,14)
            QEMU.expect_net_frame(a,tx[1],"discard intentional unexpected TX")
        a,b=socket.socketpair()
        with a:
            b.close()
            with self.assertRaisesRegex(RuntimeError,"EOF до разрешения"):
                QEMU.exchange_icmpv6_ndp_stage(a,14)

    def test_host_ipv6_exact_transcript(self):
        # Independent literal request/response headers (Ethernet + 40 B IPv6).
        guest="525400123456"
        host="020000000002"
        guest_ip="20010db8000000000000000000000001"
        host_ip="20010db8000000000000000000000002"
        request=bytes.fromhex(host+guest+"86dd"+"6ab543210006fd40"+guest_ip+host_ip)+b"phx-v6"
        reply=bytes.fromhex(host+guest+"86dd"+"612abcde0007fd30"+guest_ip+host_ip)+b"echo-v6"
        self.assertEqual(QEMU.ipv6_frame(True,b"phx-v6",0xab,0x54321,64),request)
        self.assertEqual(QEMU.ipv6_frame(True,b"echo-v6",0x12,0xabcde,48),reply)
        incoming=[QEMU.ipv6_frame(False,b"peer6",0x3c,0x12345,32,mode)
                  for mode in ("mac","address","version","length","extension","padding","valid")]
        incoming += [QEMU.ipv6_frame(False,b"hello-v6",0,0x34567,64),QEMU.ipv6_end_gate()]
        valid=bytes.fromhex(guest+host+"86dd"+"63c123450005fd20"+host_ip+guest_ip)+b"peer6\x00"
        self.assertEqual(incoming[6],valid)
        self.assertEqual(incoming[0][6:12],bytes.fromhex("020000000003"))
        self.assertEqual(incoming[1][37],3)
        self.assertEqual(incoming[2][14]>>4,4)
        self.assertEqual(incoming[3][18:20],b"\x00\x07")
        self.assertEqual(incoming[4][20],44)
        self.assertEqual(incoming[5][-1],1)
        tx={0:request,8:reply}
        a,b=socket.socketpair()
        with a,b:
            a.settimeout(1);b.settimeout(1)
            for stage in range(len(QEMU.IPV6_MARKERS)):
                if stage in tx:
                    QEMU.send_net_frame(b,tx[stage])
                QEMU.exchange_ipv6_stage(a,stage)
                QEMU.expect_net_frame(b,incoming[stage],"fixture IPv6 RX")
            self.assertEqual((len(tx),len(incoming)),(2,9))
            QEMU.send_net_frame(b,request)
            with self.assertRaisesRegex(RuntimeError,"неожиданный TX prefix="):
                QEMU.exchange_ipv6_stage(a,7)
            QEMU.expect_net_frame(a,request,"fixture unexpected frame drain")
            QEMU.send_net_frame(b,reply)
            QEMU.send_net_frame(b,request)
            with self.assertRaisesRegex(RuntimeError,"неожиданный TX prefix="):
                QEMU.exchange_ipv6_stage(a,8)
        a,b=socket.socketpair()
        with a:
            b.close()
            with self.assertRaisesRegex(RuntimeError,"EOF до разрешения"):
                QEMU.exchange_ipv6_stage(a,7)

    def test_host_loopback_quiet_gate(self):
        a,b=socket.socketpair()
        with a,b:
            a.settimeout(1);b.settimeout(1)
            QEMU.exchange_loopback_quiet(a)
            QEMU.expect_net_frame(b,QEMU.loopback_end_gate(),"fixture loopback gate")
            self.assertEqual(QEMU.loopback_end_gate()[14:22],b"loop-end")
            self.assertEqual(len(QEMU.loopback_end_gate()),60)
            QEMU.send_net_frame(b,b"unexpected")
            with self.assertRaisesRegex(RuntimeError,"неожиданный TX prefix="):
                QEMU.exchange_loopback_quiet(a)
        a,b=socket.socketpair()
        with a:
            b.close()
            with self.assertRaisesRegex(RuntimeError,"EOF до разрешения"):
                QEMU.exchange_loopback_quiet(a)

    def test_host_netconsole_quiet_gate(self):
        a,b=socket.socketpair()
        with a,b:
            a.settimeout(1);b.settimeout(1)
            QEMU.exchange_netconsole_quiet(a)
            QEMU.expect_net_frame(b,QEMU.netconsole_end_gate(),"fixture netconsole gate")
            self.assertEqual(QEMU.netconsole_end_gate()[14:24],b"netcfg-end")
            self.assertEqual(len(QEMU.netconsole_end_gate()),60)
            QEMU.send_net_frame(b,b"unexpected")
            with self.assertRaisesRegex(RuntimeError,"неожиданный TX prefix="):
                QEMU.exchange_netconsole_quiet(a)
        a,b=socket.socketpair()
        with a:
            b.close()
            with self.assertRaisesRegex(RuntimeError,"EOF до разрешения"):
                QEMU.exchange_netconsole_quiet(a)

    def test_pflash_required_for_both_firmware_regions(self):
        missing = list(self.arguments)
        index = next(
            i for i, value in enumerate(missing) if value.startswith("if=pflash") and "unit=1" in value
        )
        del missing[index - 1:index + 1]
        self.check_rejected(missing)


if __name__ == "__main__":
    unittest.main(verbosity=2)
