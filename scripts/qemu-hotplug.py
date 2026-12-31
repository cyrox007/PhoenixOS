#!/usr/bin/env python3
"""Аппаратная проверка USB-переподключения внутри работающей PhoenixOS/QEMU.

Первый цикл проверяет загрузочное отключение/подключение клавиатуры и ввод.
Второй повторяет переподключение и получение HID во время исполнения службы
под управлением системного планировщика. Все ответы QMP проверяются;
журнал последовательного порта сохраняется.
"""

import json
import os
import selectors
import socket
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def verify_gpu_screenshot(path, phase="initial"):
    """Сравнить настоящие пиксели снимка второго видеоконтроллера QEMU."""
    with open(path, "rb") as image:
        if image.readline().strip() != b"P6":
            raise RuntimeError("VirtIO-GPU: снимок не является двоичным PPM")
        geometry = image.readline()
        while geometry.startswith(b"#"):
            geometry = image.readline()
        dimensions = geometry.split()
        if len(dimensions) != 2:
            raise RuntimeError("VirtIO-GPU: неверные размеры снимка")
        width, height = map(int, dimensions)
        if width < 128 or height < 128 or image.readline().strip() != b"255":
            raise RuntimeError("VirtIO-GPU: нет ожидаемой области изображения")
        pixels = image.read()
    if len(pixels) != width * height * 3:
        raise RuntimeError("VirtIO-GPU: неполные данные снимка")

    def pixel(x, y):
        start = (y * width + x) * 3
        return tuple(pixels[start:start + 3])

    expected = [
        (124, 124, (255, 255, 255)),
        (50, 15, (24, 31, 46)),
        (50, 60, (229, 94, 54)),
        (50, 105, (44, 174, 152)),
    ]
    print(
        "Снимок VirtIO-GPU, проверочные цвета: "
        + ", ".join(f"({x},{y})={pixel(x,y)}" for x, y, _ in expected),
        flush=True,
    )
    if phase == "ready":
        expected.append((96, 20, (58, 108, 242)))
    elif phase == "complete":
        expected.append((96, 20, (21, 196, 117)))

    for x, y, color in expected:
        if pixel(x, y) != color:
            raise RuntimeError(
                f"VirtIO-GPU: пиксель ({x},{y}) = {pixel(x, y)}, ожидалось {color}"
            )
    print(f"Снимок VirtIO-GPU: OK {width}x{height}, проверено {len(expected)} пикселя", flush=True)


def verify_firmware_screenshot(path):
    """Проверить, что ранний буфер GOP не изменён при работе VirtIO-GPU."""
    with open(path, "rb") as image:
        if image.readline().strip() != b"P6":
            raise RuntimeError("GOP: снимок не является двоичным PPM")
        geometry = image.readline()
        while geometry.startswith(b"#"):
            geometry = image.readline()
        width, height = map(int, geometry.split())
        if width < 128 or height < 64 or image.readline().strip() != b"255":
            raise RuntimeError("GOP: некорректный размер раннего изображения")
        pixels = image.read()
    if len(pixels) != width * height * 3:
        raise RuntimeError("GOP: неполные пиксели раннего изображения")
    x, y = 16, 12
    start = (y * width + x) * 3
    observed = tuple(pixels[start:start + 3])
    if observed != (24, 31, 46):
        raise RuntimeError(f"GOP: панель была перерисована после передачи: {observed}")
    print(f"Сохранность раннего GOP: OK {width}x{height}", flush=True)


def read_guest_lines(process, total_seconds, idle_seconds):
    """Читать последовательный порт без зависания на неполной строке.

    Оба срока отсчитываются монотонными часами. Отдельное ограничение
    простоя отличает зависшую загрузку от медленного, но живого сценария.
    """
    start = time.monotonic()
    last_output = start
    pending = bytearray()
    with selectors.DefaultSelector() as selector:
        selector.register(process.stdout, selectors.EVENT_READ)
        while True:
            now = time.monotonic()
            if now - start >= total_seconds:
                raise TimeoutError(f"QEMU: превышен общий срок {total_seconds} с")
            if now - last_output >= idle_seconds:
                raise TimeoutError(f"QEMU: нет вывода {idle_seconds} с")
            remaining = min(1.0, total_seconds - (now - start),
                            idle_seconds - (now - last_output))
            if not selector.select(remaining):
                continue
            chunk = os.read(process.stdout.fileno(), 65536)
            if not chunk:
                if pending:
                    yield pending.decode("utf-8", errors="replace")
                return
            last_output = time.monotonic()
            pending.extend(chunk)
            if len(pending) > 1024 * 1024:
                raise RuntimeError("QEMU: строка последовательного порта слишком длинная")
            while b"\n" in pending:
                line, _, rest = pending.partition(b"\n")
                pending = bytearray(rest)
                yield line.decode("utf-8", errors="replace") + "\n"


def positive_timeout(name, default):
    """Проверить ограничение времени из окружения."""
    value = os.environ.get(name, str(default))
    if not value.isdecimal() or int(value) == 0:
        raise ValueError(f"Некорректное ограничение времени {name}: {value!r}")
    return int(value)


class Qmp:
    def __init__(self, path):
        self.path = path
        self.connection = None
        self.channel = None
        self.counter = 0

    def connect(self):
        self.connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.connection.settimeout(5)
        self.connection.connect(self.path)
        self.channel = self.connection.makefile("rwb", buffering=0)
        greeting = self.receive()
        if "QMP" not in greeting:
            raise RuntimeError("Монитор QEMU не прислал приветствие")
        self.execute("qmp_capabilities")

    def receive(self):
        line = self.channel.readline()
        if not line:
            raise RuntimeError("Монитор QEMU закрыл соединение")
        return json.loads(line.decode("utf-8"))

    def execute(self, command, arguments=None):
        self.counter += 1
        request = {"execute": command, "id": self.counter}
        if arguments is not None:
            request["arguments"] = arguments
        self.channel.write((json.dumps(request) + "\r\n").encode("utf-8"))
        for _ in range(50):
            response = self.receive()
            if response.get("id") == self.counter:
                if "error" in response:
                    raise RuntimeError(f"QMP {command}: {response['error']}")
                if "return" not in response:
                    raise RuntimeError(f"QMP {command}: нет подтверждения")
                return response["return"]
        raise RuntimeError(f"QMP {command}: слишком много посторонних событий")

    def close(self):
        if self.channel is not None:
            self.channel.close()
        if self.connection is not None:
            self.connection.close()


def build_qemu_command(image, code, vars_path, nvme_image, path, net_fd=3):
    """Явный набор UEFI и современных виртуальных устройств."""
    command = [
        "qemu-system-x86_64",
        "-machine", "q35,accel=kvm",
        # Не создавать старые устройства по умолчанию: загрузочный диск
        # привязан к отдельному контроллеру NVMe, не к IDE/PATA.
        "-nodefaults",
        "-cpu", "host",
        "-smp", "12",
        "-m", "512M",
        "-display", "none",
        "-serial", "stdio",
        "-no-reboot",
        "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
        # Второй видеоконтроллер для настоящего перечисления PCIe.
        # Стандартный UEFI-адаптер остаётся основным до запуска
        # собственного графического драйвера.
        "-vga", "std",
        "-device", "virtio-gpu-pci,id=phoenix-gpu",
        "-device", "edu,id=phoenix-edu",
        # Только наследуемый локальный socketpair, без NAT/TAP/bridge/Internet.
        "-netdev", f"socket,id=phoenix-net,fd={net_fd}",
        "-device", "virtio-net-pci,id=phoenix-net-device,netdev=phoenix-net,disable-legacy=on,mac=52:54:00:12:34:56",
        "-device", "qemu-xhci,id=phoenix-xhci",
        "-device", "usb-kbd,id=phoenix-keyboard,bus=phoenix-xhci.0",
        "-device", "usb-mouse,id=phoenix-mouse,bus=phoenix-xhci.0",
        "-drive", f"file={nvme_image},if=none,id=phoenix-nvm,format=raw",
        "-device", "nvme,id=phoenix-nvme,serial=PhoenixNVM01,drive=phoenix-nvm",
        "-qmp", f"unix:{path},server=on,wait=off",
        "-drive", f"if=pflash,format=raw,unit=0,file={code},readonly=on",
        "-drive", f"if=pflash,format=raw,unit=1,file={vars_path}",
        "-drive", f"if=none,id=phoenix-boot,format=raw,file={image},readonly=on",
        "-device", "nvme,id=phoenix-boot-nvme,serial=PhoenixBoot01,drive=phoenix-boot,bootindex=1",
    ]
    fault_log = os.environ.get("PHOENIXOS_QEMU_FAULT_LOG")
    if fault_log:
        command.extend(["-d", "guest_errors,int,cpu_reset", "-D", fault_log])
    return command


def validate_modern_qemu_profile(arguments):
    """Отвергнуть неявный IDE, BIOS/CSM и старые USB-контроллеры.

    Проверяет фактический список параметров, подаваемый QEMU, а не
    комментарии в исходниках. Наследуемый PIC самого чипсета остаётся
    только маскированным и не служит для обработки прерываний.
    """
    netdevs = [arguments[i + 1] for i, opt in enumerate(arguments[:-1]) if opt == "-netdev"]
    if len(netdevs) != 1 or not netdevs[0].startswith("socket,id=phoenix-net,fd=") or not netdevs[0].removeprefix("socket,id=phoenix-net,fd=").isdigit():
        raise ValueError("VirtIO-net: требуется закрытая локальная пара сокетов")
    if any(opt in arguments for opt in ("-net", "-nic")):
        raise ValueError("Запрещён неявный или внешний сетевой backend")
    if "-nodefaults" not in arguments:
        raise ValueError("Нужен режим QEMU без неявных старых устройств")

    forbidden_options = ("-bios", "-hda", "-hdb", "-hdc", "-hdd", "-fda", "-fdb", "-cdrom")
    if any(option in arguments for option in forbidden_options):
        raise ValueError("Запрещён старый способ загрузки BIOS/IDE")

    values = []
    for index, option in enumerate(arguments[:-1]):
        if option in ("-drive", "-device", "-machine"):
            values.append((option, str(arguments[index + 1]).lower()))

    if not any(key == "-machine" and value.startswith("q35,") for key, value in values):
        raise ValueError("Требуется современная виртуальная плата q35")

    drives = [value for key, value in values if key == "-drive"]
    devices = [value for key, value in values if key == "-device"]
    if not drives or not devices:
        raise ValueError("Не заданы устройства QEMU")

    if any("if=ide" in drive or "if=scsi" in drive or "if=floppy" in drive for drive in drives):
        raise ValueError("Загрузка с IDE/PATA и устаревших шин запрещена")
    if any(not ("if=none" in drive or "if=pflash" in drive) for drive in drives):
        raise ValueError("Каждый накопитель должен иметь явную современную шину")
    if len([drive for drive in drives if "if=pflash" in drive]) != 2:
        raise ValueError("UEFI должен использовать две явные области pflash")

    legacy_names = (
        "ide-hd", "ide-cd", "piix3-ide", "piix4-ide",
        "usb-uhci", "usb-ohci", "usb-ehci",
        "ich9-uhci", "ich9-ehci", "i82801b11-bridge", "i8259",
    )
    if any(name in device for device in devices for name in legacy_names):
        raise ValueError("Обнаружен устаревший контроллер в явной конфигурации")

    required_devices = ("nvme", "qemu-xhci", "virtio-net-pci")
    if any(not any(device.startswith(name) for device in devices) for name in required_devices):
        raise ValueError("Требуются NVMe и xHCI")

    expected_net = "virtio-net-pci,id=phoenix-net-device,netdev=phoenix-net,disable-legacy=on,mac=52:54:00:12:34:56"
    if devices.count(expected_net) != 1 or len([device for device in devices if "netdev=" in device]) != 1:
        raise ValueError("VirtIO-net: требуется единственное современное виртуальное устройство")

    if not any("id=phoenix-boot" in drive and "if=none" in drive for drive in drives):
        raise ValueError("Загрузочный образ должен идти через NVMe, не через IDE")
    if not any(device.startswith("nvme") and "drive=phoenix-boot" in device and "bootindex=1" in device for device in devices):
        raise ValueError("Не указан явный загрузочный NVMe-контроллер")
    if not any(device.startswith("nvme") and "drive=phoenix-nvm" in device for device in devices):
        raise ValueError("Нет отдельного NVMe для безопасного испытания PhoenixFS")


def read_exact(connection, length):
    data = bytearray()
    while len(data) < length:
        part = connection.recv(length - len(data))
        if not part:
            raise RuntimeError("VirtIO-net: сокет закрыт")
        data.extend(part)
    return bytes(data)


def expect_net_frame(connection, expected, label):
    length = struct.unpack("!I", read_exact(connection, 4))[0]
    if length != len(expected) or read_exact(connection, length) != expected:
        raise RuntimeError(f"VirtIO-net: несовпадение кадра {label}, длина {length}")


def send_net_frame(connection, frame):
    connection.sendall(struct.pack("!I", len(frame)) + frame)


def exchange_net_frame(connection, sequence):
    guest = bytes.fromhex("525400123456")
    host = bytes.fromhex("020000000002")
    payload = bytes(sequence ^ i for i in range(14, 64))
    expected = host + guest + b"\x88\xb5" + payload
    expect_net_frame(connection, expected, f"TX seq={sequence}")
    reply = guest + host + b"\x88\xb5" + bytes(byte ^ 0xa5 for byte in payload)
    send_net_frame(connection, reply)
    print(f"VirtIO-net host frame: OK seq={sequence} tx=64 rx=64", flush=True)


def arp_frame(sender_mac, sender_ip, target_mac, target_ip, opcode):
    """Independent exact Ethernet/ARP host fixture, no IP sockets or OS ARP."""
    destination = bytes([255] * 6) if opcode == 1 else target_mac
    header = destination + sender_mac + b"\x08\x06"
    payload = struct.pack("!HHBBH", 1, 0x0800, 6, 4, opcode)
    payload += sender_mac + sender_ip + target_mac + target_ip
    return (header + payload).ljust(60, b"\x00")


def exchange_arp_request(connection):
    guest = bytes.fromhex("525400123456")
    host = bytes.fromhex("020000000002")
    guest_ip, host_ip = bytes([192, 0, 2, 1]), bytes([192, 0, 2, 2])
    expect_net_frame(connection, arp_frame(guest, guest_ip, bytes(6), host_ip, 1), "ARP request")
    send_net_frame(connection, arp_frame(host, host_ip, guest, guest_ip, 2))
    print("ARP host request/reply: OK guest_request=60 host_reply=60", flush=True)


def send_arp_request_to_guest(connection):
    host = bytes.fromhex("020000000002")
    guest_ip, host_ip = bytes([192, 0, 2, 1]), bytes([192, 0, 2, 2])
    send_net_frame(connection, arp_frame(host, host_ip, bytes(6), guest_ip, 1))


def expect_guest_arp_reply(connection):
    guest = bytes.fromhex("525400123456")
    host = bytes.fromhex("020000000002")
    guest_ip, host_ip = bytes([192, 0, 2, 1]), bytes([192, 0, 2, 2])
    expect_net_frame(connection, arp_frame(guest, guest_ip, host, host_ip, 2), "ARP reply")
    print("ARP host verified guest reply: OK host_request=60 guest_reply=60", flush=True)


def internet_checksum(data):
    """Independent host fixture, one's-complement checksum including odd byte."""
    if len(data) % 2:
        data += b"\x00"
    total = sum(int.from_bytes(data[i:i + 2], "big") for i in range(0, len(data), 2))
    while total >> 16:
        total = (total & 0xffff) + (total >> 16)
    return (~total) & 0xffff


def icmp_frame(sender_mac, destination_mac, sender_ip, destination_ip, ip_id, kind, identifier, sequence, data, corrupt=False):
    message = struct.pack("!BBHHH", kind, 0, 0, identifier, sequence) + data
    message = message[:2] + struct.pack("!H", internet_checksum(message)) + message[4:]
    if corrupt:
        message = message[:2] + bytes([message[2] ^ 1]) + message[3:]
    header = struct.pack("!BBHHHBBH4s4s", 0x45, 0, 20 + len(message), ip_id, 0x4000, 64, 1, 0, sender_ip, destination_ip)
    header = header[:10] + struct.pack("!H", internet_checksum(header)) + header[12:]
    return (destination_mac + sender_mac + b"\x08\x00" + header + message).ljust(60, b"\x00")


def exchange_icmp_request(connection):
    guest, host = bytes.fromhex("525400123456"), bytes.fromhex("020000000002")
    guest_ip, host_ip = bytes([192, 0, 2, 1]), bytes([192, 0, 2, 2])
    data = b"phoenix-icmp!"
    expect_net_frame(connection, icmp_frame(guest, host, guest_ip, host_ip, 0x2301, 8, 0x1234, 1, data), "ICMP Echo Request")
    send_net_frame(connection, icmp_frame(host, guest, host_ip, guest_ip, 0x4301, 0, 0x1234, 1, data))
    print("ICMP host request/reply: OK odd_data=13 frames=60 checksum=1", flush=True)


def send_icmp_request_to_guest(connection, corrupt=False):
    guest, host = bytes.fromhex("525400123456"), bytes.fromhex("020000000002")
    guest_ip, host_ip = bytes([192, 0, 2, 1]), bytes([192, 0, 2, 2])
    # Distinct echo ID/sequence for the invalid packet: an incorrect reply
    # cannot be mistaken for the later valid reply by the host verifier.
    send_net_frame(connection, icmp_frame(host, guest, host_ip, guest_ip, 0x4302 if corrupt else 0x4303, 8, 0xdead if corrupt else 0x4321, 3 if corrupt else 2, b"host-echo\x00", corrupt))


def expect_guest_icmp_reply(connection):
    guest, host = bytes.fromhex("525400123456"), bytes.fromhex("020000000002")
    guest_ip, host_ip = bytes([192, 0, 2, 1]), bytes([192, 0, 2, 2])
    expect_net_frame(connection, icmp_frame(guest, host, guest_ip, host_ip, 0x2302, 0, 0x4321, 2, b"host-echo\x00"), "ICMP Echo Reply")
    print("ICMP host verified guest reply: OK even_data=10 frames=60 checksum=1", flush=True)


def udp_frame(sender_mac, destination_mac, sender_ip, destination_ip, ip_id, source_port, destination_port, data, corrupt=False):
    length = 8 + len(data)
    message = struct.pack("!HHHH", source_port, destination_port, length, 0) + data
    pseudo = sender_ip + destination_ip + struct.pack("!BBH", 0, 17, length)
    checksum = internet_checksum(pseudo + message) or 0xffff
    message = message[:6] + struct.pack("!H", checksum) + message[8:]
    if corrupt:
        message = message[:-1] + bytes([message[-1] ^ 1])
    header = struct.pack("!BBHHHBBH4s4s", 0x45, 0, 20 + length, ip_id, 0x4000, 64, 17, 0, sender_ip, destination_ip)
    header = header[:10] + struct.pack("!H", internet_checksum(header)) + header[12:]
    return (destination_mac + sender_mac + b"\x08\x00" + header + message).ljust(60, b"\x00")


def exchange_udp_request(connection):
    guest, host = bytes.fromhex("525400123456"), bytes.fromhex("020000000002")
    guest_ip, host_ip = bytes([192, 0, 2, 1]), bytes([192, 0, 2, 2])
    expect_net_frame(connection, udp_frame(guest, host, guest_ip, host_ip, 0x2401, 9000, 9001, b"phoenix-udp"), "UDP request")
    send_net_frame(connection, udp_frame(host, guest, host_ip, guest_ip, 0x4401, 9001, 9000, b"phoenix-udp"))
    print("UDP host request/reply: OK odd_data=11 checksum=1", flush=True)


def send_udp_request_to_guest(connection, mode):
    guest, host = bytes.fromhex("525400123456"), bytes.fromhex("020000000002")
    guest_ip, host_ip = bytes([192, 0, 2, 1]), bytes([192, 0, 2, 2])
    ip_id, port, data = {"corrupt": (0x4402, 9000, b"bad-data"), "wrong-port": (0x4403, 9002, b"bad-port"), "valid": (0x4404, 9000, b"host-udp")}[mode]
    send_net_frame(connection, udp_frame(host, guest, host_ip, guest_ip, ip_id, 9001, port, data, mode == "corrupt"))


def expect_guest_udp_reply(connection):
    guest, host = bytes.fromhex("525400123456"), bytes.fromhex("020000000002")
    guest_ip, host_ip = bytes([192, 0, 2, 1]), bytes([192, 0, 2, 2])
    expect_net_frame(connection, udp_frame(guest, host, guest_ip, host_ip, 0x2402, 9000, 9001, b"host-udp"), "UDP reply")
    print("UDP host verified guest reply: OK even_data=8 checksum=1", flush=True)


def tcp_frame(from_guest, ip_id, sequence, acknowledgement, flags, data=b"", corrupt=False, ports=(9100,9101)):
    """Фиксированная пара для закрытой socketpair; независимый checksum Python."""
    guest, host = bytes.fromhex("525400123456"), bytes.fromhex("020000000002")
    guest_ip, host_ip = bytes([192, 0, 2, 1]), bytes([192, 0, 2, 2])
    sender_mac, destination_mac = (guest, host) if from_guest else (host, guest)
    sender_ip, destination_ip = (guest_ip, host_ip) if from_guest else (host_ip, guest_ip)
    sport, dport = ports if from_guest else ports[::-1]
    options = bytes.fromhex("02040200") if not from_guest and flags & 2 else b""
    message = struct.pack("!HHIIBBHHH", sport, dport, sequence, acknowledgement, 0x60 if options else 0x50, flags, 512, 0, 0) + options + data
    pseudo = sender_ip + destination_ip + struct.pack("!BBH", 0, 6, len(message))
    message = message[:16] + struct.pack("!H", internet_checksum(pseudo + message)) + message[18:]
    if corrupt:
        message = message[:16] + bytes([message[16] ^ 1]) + message[17:]
    header = struct.pack("!BBHHHBBH4s4s", 0x45, 0, 20 + len(message), ip_id, 0x4000, 64, 6, 0, sender_ip, destination_ip)
    header = header[:10] + struct.pack("!H", internet_checksum(header)) + header[12:]
    return (destination_mac + sender_mac + b"\x08\x00" + header + message).ljust(60, b"\x00")


# Каждый отделённый этап проверяет точные TX, затем передаёт ровно один RX.
# Отрицательные пакеты имеют отдельные sequence/data; лишний ответ нарушит
# следующий точный matcher. За последним RST отдельно проверяем отсутствие TX.
TCP_STAGES = [
    ("virtio tcp syn ready: OK", [(0x2501, 100, 0, 2, b"")], (0x4501, 200, 101, 18, b"", False)),
    ("virtio tcp established data queued: OK", [(0x2502, 101, 201, 16, b""), (0x2503, 101, 201, 24, b"guest-tcp")], (0x4502, 201, 110, 24, b"host-tcp", False)),
    ("virtio tcp data received: OK", [(0x2504, 110, 209, 16, b"")], (0x4503, 201, 110, 24, b"host-tcp", False)),
    ("virtio tcp duplicate ack: OK", [(0x2505, 110, 209, 16, b"")], (0x4504, 209, 110, 24, b"bad", True)),
    ("virtio tcp checksum rejected: OK", [], (0x4505, 210, 110, 24, b"gap", False)),
    ("virtio tcp gap rejected: OK", [(0x2506, 110, 209, 16, b"")], (0x4506, 209, 111, 24, b"badack", False)),
    ("virtio tcp future ack rejected: OK", [(0x2507, 110, 209, 16, b"")], (0x4507, 210, 0, 4, b"", False)),
    ("virtio tcp foreign reset rejected fin queued: OK", [(0x2508, 110, 209, 17, b"")], (0x4508, 209, 111, 17, b"", False)),
    ("virtio tcp time wait: OK", [(0x2509, 111, 210, 16, b"")], (0x4509, 209, 111, 17, b"", False)),
    ("virtio tcp duplicate fin ack closed: OK", [(0x250a, 111, 210, 16, b"")], (0x450a, 300, 0, 2, b"", False)),
    ("virtio tcp passive synack ready: OK", [(0x250b, 500, 301, 18, b"")], (0x450b, 301, 501, 16, b"", False)),
    ("virtio tcp passive established: OK", [], (0x450c, 301, 0, 4, b"", False)),
    ("virtio tcp peer reset: OK", [], None),
]


def exchange_tcp_stage(connection, stage):
    marker, outgoing, incoming = TCP_STAGES[stage]
    for fields in outgoing:
        expect_net_frame(connection, tcp_frame(True, *fields), marker)
    if incoming is not None:
        send_net_frame(connection, tcp_frame(False, *incoming))
    else:
        import select
        if select.select([connection], [], [], 0.1)[0]:
            raise RuntimeError("TCP: неожиданный ответ после RST")
    print(f"TCP host stage: OK stage={stage + 1} tx={len(outgoing)} rx={int(incoming is not None)}", flush=True)


def socket_gate():
    return (bytes.fromhex("52540012345602000000000288b5") + b"socket-gate").ljust(60,b"\x00")

def socket_end_gate():
    return (bytes.fromhex("52540012345602000000000288b5") + b"socket-end").ljust(60,b"\x00")


SOCKET_MARKERS = [
    "socket userspace udp sent: OK",
    "socket userspace udp received stale denied: OK",
    "socket userspace tcp syn ready: OK",
    "socket userspace tcp data sent: OK",
    "socket userspace tcp received closed: OK",
    "socket userspace passive listening: OK",
    "socket userspace passive accepted: OK",
    "socket user process exit cleanup: OK",
    "socket CPL3 owner isolation cleanup: OK",
]


def exchange_socket_stage(connection, stage):
    guest, host = bytes.fromhex("525400123456"), bytes.fromhex("020000000002")
    guest_ip, host_ip = bytes([192,0,2,1]), bytes([192,0,2,2])
    def tx(ip_id, seq, ack, flags, data=b"",ports=(9300,9301)):
        expect_net_frame(connection,tcp_frame(True,ip_id,seq,ack,flags,data,ports=ports),SOCKET_MARKERS[stage])
    def rx(ip_id, seq, ack, flags, data=b"",ports=(9300,9301)):
        send_net_frame(connection,tcp_frame(False,ip_id,seq,ack,flags,data,ports=ports))
    if stage==0:
        expect_net_frame(connection,udp_frame(guest,host,guest_ip,host_ip,0x2601,9200,9201,b"socket-udp"),"socket UDP")
        send_net_frame(connection,udp_frame(host,guest,host_ip,guest_ip,0x4601,9201,9200,b"peer-udp"))
    elif stage==2:
        tx(0x2602,1000,0,2)
        rx(0x4602,2000,1001,18)
    elif stage==3:
        tx(0x2603,1001,2001,16)
        tx(0x2604,1001,2001,24,b"socket-tcp")
        rx(0x4603,2001,1011,24,b"peer-tcp")
    elif stage==4:
        tx(0x2605,1011,2009,16)
        tx(0x2606,1011,2009,20)
    elif stage==5:
        rx(0x4604,3000,0,2,ports=(9400,9401))
        tx(0x2607,66536,3001,18,ports=(9400,9401))
        rx(0x4605,3001,66537,24,b"passive",ports=(9400,9401))
    elif stage==6:
        tx(0x2608,66537,3008,16,ports=(9400,9401))
        tx(0x2609,66537,3008,24,b"accepted",ports=(9400,9401))
        tx(0x260a,66545,3008,20,ports=(9400,9401))
    elif stage==8:
        import select
        if select.select([connection],[],[],0.1)[0]:
            sample=connection.recv(4,socket.MSG_PEEK)
            if not sample:
                raise RuntimeError("socket: netdev EOF до разрешения финального gate")
            raise RuntimeError(f"socket: неожиданный TX после cleanup, prefix={sample.hex()}")
    print(f"socket host stage: OK stage={stage+1}",flush=True)


def loopback_end_gate():
    return (bytes.fromhex("52540012345602000000000288b5")+b"loop-end").ljust(60,b"\x00")


def exchange_loopback_quiet(connection):
    # All local syscalls completed; adapter is still live. Neither TX nor
    # EOF is acceptable before the host explicitly releases the gate.
    import select
    if select.select([connection],[],[],0.1)[0]:
        sample=connection.recv(4,socket.MSG_PEEK)
        if not sample:
            raise RuntimeError("loopback: EOF до разрешения gate")
        raise RuntimeError(f"loopback: неожиданный TX prefix={sample.hex()}")
    send_net_frame(connection,loopback_end_gate())
    print("loopback host quiet: OK tx=0 gate=1",flush=True)


def netconsole_end_gate():
    return (bytes.fromhex("52540012345602000000000288b5")+b"netcfg-end").ljust(60,b"\x00")


def exchange_netconsole_quiet(connection):
    # All real local phxsh operations finished; no external traffic allowed.
    import select
    if select.select([connection],[],[],0.1)[0]:
        sample=connection.recv(4,socket.MSG_PEEK)
        if not sample:
            raise RuntimeError("network console: EOF до разрешения gate")
        raise RuntimeError(f"network console: неожиданный TX prefix={sample.hex()}")
    send_net_frame(connection,netconsole_end_gate())
    print("network console host quiet: OK tx=0 gate=1",flush=True)


DHCP_MARKERS = [
    "dhcp discover sent: OK",
    "dhcp foreign xid rejected: OK",
    "dhcp bad options rejected: OK",
    "dhcp offer selected request sent: OK",
    "dhcp foreign server rejected: OK",
    "dhcp foreign mac rejected: OK",
    "dhcp substituted address rejected: OK",
    "dhcp lease expired fresh discover: OK",
    "dhcp timeout late reply rejected: OK",
]


def dhcp_frame(kind, ip_id, xid=0x10203040, source=bytes([192,0,2,2]),
               mac=bytes.fromhex("020000000002"), address=bytes([192,0,2,10]), bad_options=False):
    """Independent BOOTP/DHCP wire fixture through inherited QEMU socketpair only."""
    guest = bytes.fromhex("525400123456")
    m = bytearray(300)
    client = kind in (1,3)
    m[:4] = bytes([1 if client else 2,1,6,0])
    m[4:8] = struct.pack("!I",xid)
    m[10] = 0x80
    m[28:34] = guest
    m[236:240] = bytes([99,130,83,99])
    options = bytes([53,1,kind])
    if client:
        options += bytes([61,7,1])+guest
        if kind == 3:
            options += bytes([50,4])+address+bytes([54,4])+source
        options += bytes([55,1,1,255])
    else:
        m[16:20] = address
        options += bytes([54,4])+source+bytes([1,4,255,255,255,0,51,4,0,0,0,60])
        if bad_options:
            options += bytes([53,1,kind])
        options += bytes([255])
    m[240:240+len(options)] = options
    return udp_frame(guest if client else mac, bytes([255]*6),
                     bytes(4) if client else source, bytes([255]*4),
                     ip_id,68 if client else 67,67 if client else 68,bytes(m))


def dhcp_end_gate():
    return (bytes.fromhex("52540012345602000000000288b5")+b"dhcp-end").ljust(60,b"\x00")


def exchange_dhcp_stage(connection, stage):
    outgoing = {
        0:dhcp_frame(1,0x2701),
        3:dhcp_frame(3,0x2702),
        7:dhcp_frame(1,0x2703,xid=0x10203041),
    }
    incoming = {
        0:dhcp_frame(2,0x4701,xid=0x10203042),
        1:dhcp_frame(2,0x4702,bad_options=True),
        2:dhcp_frame(2,0x4703),
        3:dhcp_frame(5,0x4704,source=bytes([192,0,2,3])),
        4:dhcp_frame(5,0x4705,mac=bytes.fromhex("020000000003")),
        5:dhcp_frame(5,0x4706,address=bytes([192,0,2,11])),
        6:dhcp_frame(5,0x4707),
        7:dhcp_frame(2,0x4708,xid=0x10203041),
        8:dhcp_end_gate(),
    }
    if stage in outgoing:
        expect_net_frame(connection,outgoing[stage],DHCP_MARKERS[stage])
    else:
        import select
        if select.select([connection],[],[],0.1)[0]:
            sample=connection.recv(4,socket.MSG_PEEK)
            if not sample:
                raise RuntimeError("DHCP: EOF до разрешения gate")
            raise RuntimeError(f"DHCP: неожиданный TX prefix={sample.hex()}")
    send_net_frame(connection,incoming[stage])
    print(f"DHCP host stage: OK stage={stage+1} tx={int(stage in outgoing)} rx=1",flush=True)


DNS_MARKERS = [
    "dns arp request sent: OK",
    "dns query sent: OK",
    "dns wrong peer rejected: OK",
    "dns foreign id rejected: OK",
    "dns question rejected: OK",
    "dns truncated flag rejected: OK",
    "dns compression rejected: OK",
    "dns owner rejected: OK",
    "dns answer accepted next query: OK",
    "dns negative reply third query: OK",
    "dns timeout late reply rejected: OK",
]


def dns_frame(to_host, ip_id, xid=0x3412, port=53000, source_port=53, mode="valid"):
    """Local fixture, exact UDP bytes; no system resolver or network socket."""
    guest, host = bytes.fromhex("525400123456"),bytes.fromhex("020000000002")
    guest_ip, host_ip = bytes([192,0,2,1]),bytes([192,0,2,2])
    qname=b"\x07example\x04test\x00"
    if mode=="question":
        qname=b"\x07foreign\x04test\x00"
    question=qname+struct.pack("!HH",1,1)
    if to_host:
        data=struct.pack("!6H",xid,0x0100,1,0,0,0)+question
        return udp_frame(guest,host,guest_ip,host_ip,ip_id,port,53,data)
    flags=0x8180
    count=2
    if mode=="tc":
        flags|=0x0200
    if mode=="nxdomain":
        flags|=3
        count=0
    data=struct.pack("!6H",xid,flags,1,count,0,0)+question
    if count:
        # Owner is compressed to question; second owner points to previously
        # validated first compressed owner. Invalid modes each change one field.
        first=len(data)
        pointer=first if mode=="loop" else 20 if mode=="owner" else 12
        data+=struct.pack("!HHHIH4s",0xc000|pointer,1,1,60,4,bytes([192,0,2,20]))
        data+=struct.pack("!HHHIH4s",0xc000|first,1,1,120,4,bytes([192,0,2,21]))
    return udp_frame(host,guest,host_ip,guest_ip,ip_id,source_port,port,data)


def dns_end_gate():
    return (bytes.fromhex("52540012345602000000000288b5")+b"dns-end").ljust(60,b"\x00")


def exchange_dns_stage(connection, stage):
    guest,host=bytes.fromhex("525400123456"),bytes.fromhex("020000000002")
    guest_ip,host_ip=bytes([192,0,2,1]),bytes([192,0,2,2])
    outgoing={
        0:arp_frame(guest,guest_ip,bytes(6),host_ip,1),
        1:dns_frame(True,0x2801),
        8:dns_frame(True,0x2802,xid=0x3413,port=53001),
        9:dns_frame(True,0x2803,xid=0x3414,port=53002),
    }
    incoming={
        0:arp_frame(host,host_ip,guest,guest_ip,2),
        1:dns_frame(False,0x4801,source_port=54),
        2:dns_frame(False,0x4802,xid=0x3415),
        3:dns_frame(False,0x4803,mode="question"),
        4:dns_frame(False,0x4804,mode="tc"),
        5:dns_frame(False,0x4805,mode="loop"),
        6:dns_frame(False,0x4806,mode="owner"),
        7:dns_frame(False,0x4807),
        8:dns_frame(False,0x4808,xid=0x3413,port=53001,mode="nxdomain"),
        9:dns_frame(False,0x4809,xid=0x3414,port=53002),
        10:dns_end_gate(),
    }
    if stage in outgoing:
        expect_net_frame(connection,outgoing[stage],DNS_MARKERS[stage])
    else:
        import select
        if select.select([connection],[],[],0.1)[0]:
            sample=connection.recv(4,socket.MSG_PEEK)
            if not sample:
                raise RuntimeError("DNS: EOF до разрешения gate")
            raise RuntimeError(f"DNS: неожиданный TX prefix={sample.hex()}")
    send_net_frame(connection,incoming[stage])
    print(f"DNS host stage: OK stage={stage+1} tx={int(stage in outgoing)} rx=1",flush=True)


IPV6_MARKERS = [
    "ipv6 request sent: OK",
    "ipv6 wrong mac rejected: OK",
    "ipv6 wrong address rejected: OK",
    "ipv6 version rejected: OK",
    "ipv6 length rejected: OK",
    "ipv6 extension rejected: OK",
    "ipv6 padding rejected: OK",
    "ipv6 exact reply accepted: OK",
    "ipv6 host request answered: OK",
]


def ipv6_frame(to_host, payload, traffic_class, flow_label, hop_limit, mode="valid"):
    guest,host=bytes.fromhex("525400123456"),bytes.fromhex("020000000002")
    guest_ip,host_ip=(bytes.fromhex("20010db8000000000000000000000001"),
                      bytes.fromhex("20010db8000000000000000000000002"))
    source_mac,dest_mac=(guest,host) if to_host else (host,guest)
    source,dest=(guest_ip,host_ip) if to_host else (host_ip,guest_ip)
    if mode=="mac":
        source_mac=bytes.fromhex("020000000003")
    if mode=="address":
        source=source[:-1]+b"\x03"
    version=4 if mode=="version" else 6
    length=len(payload)+2 if mode=="length" else len(payload)
    next_header=44 if mode=="extension" else 253
    first=(version<<28)|(traffic_class<<20)|flow_label
    frame=(dest_mac+source_mac+b"\x86\xdd"+struct.pack("!IHBB",first,length,next_header,hop_limit)
           +source+dest+payload).ljust(60,b"\x00")
    if mode=="padding":
        frame=frame[:-1]+b"\x01"
    return frame


def ipv6_end_gate():
    return (bytes.fromhex("52540012345602000000000288b5")+b"ipv6-end").ljust(60,b"\x00")


def exchange_ipv6_stage(connection, stage):
    outgoing={
        0:ipv6_frame(True,b"phx-v6",0xab,0x54321,64),
        8:ipv6_frame(True,b"echo-v6",0x12,0xabcde,48),
    }
    incoming={i:ipv6_frame(False,b"peer6",0x3c,0x12345,32,mode)
              for i,mode in enumerate(("mac","address","version","length","extension","padding","valid"))}
    incoming[7]=ipv6_frame(False,b"hello-v6",0,0x34567,64)
    incoming[8]=ipv6_end_gate()
    if stage in outgoing:
        expect_net_frame(connection,outgoing[stage],IPV6_MARKERS[stage])
    import select
    if select.select([connection],[],[],0.1)[0]:
        sample=connection.recv(4,socket.MSG_PEEK)
        if not sample:
            raise RuntimeError("IPv6: EOF до разрешения gate")
        raise RuntimeError(f"IPv6: неожиданный TX prefix={sample.hex()}")
    send_net_frame(connection,incoming[stage])
    print(f"IPv6 host stage: OK stage={stage+1} tx={int(stage in outgoing)} rx=1",flush=True)

ICMPV6_NDP_MARKERS = [
    "ndp initial ready: OK",
    "ndp unsolicited rejected and solicitation sent: OK",
    "ndp checksum rejected: OK",
    "ndp hop rejected: OK",
    "ndp option rejected: OK",
    "ndp target rejected: OK",
    "ndp truncated rejected: OK",
    "ndp mac mismatch rejected: OK",
    "ndp flags rejected: OK",
    "ndp solicited neighbor accepted: OK",
    "ndp multicast solicitation answered: OK",
    "icmpv6 host echo answered: OK",
    "icmpv6 guest echo sent: OK",
    "icmpv6 checksum rejected: OK",
    "icmpv6 exact echo received: OK",
]

def icmpv6_ndp_frame(to_host,ty,mode="valid"):
    guest_mac,host_mac=bytes.fromhex("525400123456"),bytes.fromhex("020000000002")
    guest_ip,host_ip=(bytes.fromhex("20010db8000000000000000000000001"),
                      bytes.fromhex("20010db8000000000000000000000002"))
    source_mac,dest_mac=(guest_mac,host_mac) if to_host else (host_mac,guest_mac)
    source,dest=(guest_ip,host_ip) if to_host else (host_ip,guest_ip)
    hop=255 if ty in (135,136) else 64
    if mode=="hop":hop=254
    if ty in (135,136):
        target=dest if ty==135 else source
        if ty==135:
            dest=bytes.fromhex("ff0200000000000000000001ff")+target[-3:]
            dest_mac=bytes.fromhex("3333ff")+target[-3:]
        if mode=="target":target=target[:-1]+b"\x03"
        flags=0x60000000 if ty==136 else 0
        if mode=="flags":flags=0x20000000
        opt=1 if ty==135 else 2
        optlen=0 if mode=="option" else 1
        msg=bytearray(struct.pack("!BBHI",ty,0,0,flags)+target+bytes([opt,optlen])+source_mac)
        if mode=="mac":source_mac=bytes.fromhex("020000000003")
    else:
        token=b"odd" if (to_host and ty==128) or (not to_host and ty==129) else b"even"
        ident,seq=(0x1234,1) if token==b"odd" else (0x4321,2)
        msg=bytearray(struct.pack("!BBHHH",ty,0,0,ident,seq)+token)
    pseudo=source+dest+struct.pack("!I3xB",len(msg),58)
    checksum=internet_checksum(pseudo+msg)
    if mode=="checksum":checksum^=1
    msg[2:4]=struct.pack("!H",checksum)
    frame=(dest_mac+source_mac+b"\x86\xdd"+struct.pack("!IHBB",6<<28,len(msg),58,hop)
           +source+dest+msg)
    if mode=="truncated":frame=frame[:-1]
    return bytes(frame)

def icmpv6_ndp_gate(token):
    return (bytes.fromhex("52540012345602000000000288b5")+token).ljust(60,b"\x00")

def icmpv6_ndp_frames():
    tx={1:icmpv6_ndp_frame(True,135),10:icmpv6_ndp_frame(True,136),
        11:icmpv6_ndp_frame(True,129),12:icmpv6_ndp_frame(True,128)}
    rx={0:icmpv6_ndp_frame(False,136),
        **{i+1:icmpv6_ndp_frame(False,136,mode) for i,mode in enumerate(
            ("checksum","hop","option","target","truncated","mac","flags","valid"))},
        9:icmpv6_ndp_frame(False,135),10:icmpv6_ndp_frame(False,128),
        11:icmpv6_ndp_gate(b"ndp-ping"),12:icmpv6_ndp_frame(False,129,"checksum"),
        13:icmpv6_ndp_frame(False,129),14:icmpv6_ndp_gate(b"ndp-end")}
    return tx,rx

def exchange_icmpv6_ndp_stage(connection,stage):
    tx,rx=icmpv6_ndp_frames()
    if stage in tx:expect_net_frame(connection,tx[stage],ICMPV6_NDP_MARKERS[stage])
    import select
    if select.select([connection],[],[],0.1)[0]:
        sample=connection.recv(4,socket.MSG_PEEK)
        if not sample:raise RuntimeError("ICMPv6/NDP: EOF до разрешения gate")
        raise RuntimeError(f"ICMPv6/NDP: неожиданный TX prefix={sample.hex()}")
    send_net_frame(connection,rx[stage])
    print(f"ICMPv6/NDP host stage: OK stage={stage+1} tx={int(stage in tx)} rx=1",flush=True)

SLAAC_MARKERS=[
    "slaac link DAD sent: OK",
    "slaac link conflict rejected and DAD retried: OK",
    "slaac link ready and RS sent: OK",
    "slaac wrong router rejected: OK",
    "slaac hop rejected: OK",
    "slaac checksum rejected: OK",
    "slaac option rejected: OK",
    "slaac prefix rejected: OK",
    "slaac lifetime rejected: OK",
    "slaac RA accepted and global DAD sent: OK",
    "slaac global conflict rejected and reset: OK",
    "slaac retry link ready and RS sent: OK",
    "slaac retry RA accepted and global DAD sent: OK",
    "slaac foreign conflict rejected: OK",
    "slaac preferred deprecated expired lifecycle: OK",
]
SLAAC_GUEST=bytes.fromhex("525400123456")
SLAAC_ROUTER=bytes.fromhex("020000000002")
SLAAC_IID=bytes.fromhex("123456789abcdef0")
SLAAC_LINK=bytes.fromhex("fe80000000000000")+SLAAC_IID
SLAAC_ROUTER_IP=bytes.fromhex("fe800000000000000000000000000002")
SLAAC_PREFIX1=bytes.fromhex("20010db800000001")
SLAAC_PREFIX2=bytes.fromhex("20010db800000002")
SLAAC_ALL_NODES=bytes.fromhex("ff020000000000000000000000000001")
SLAAC_ALL_ROUTERS=bytes.fromhex("ff020000000000000000000000000002")

def slaac_frame(src_mac,dst_mac,src,dst,body,hop=255,bad_sum=False):
    msg=bytearray(body)
    msg[2:4]=struct.pack("!H",internet_checksum(src+dst+struct.pack("!I3xB",len(msg),58)+msg) ^ int(bad_sum))
    return dst_mac+src_mac+bytes.fromhex("86dd")+struct.pack("!IHBB",6<<28,len(msg),58,hop)+src+dst+msg

def slaac_ns(target,from_guest=True):
    dst=bytes.fromhex("ff0200000000000000000001ff")+target[-3:]
    return slaac_frame(SLAAC_GUEST if from_guest else SLAAC_ROUTER,
        bytes.fromhex("3333ff")+target[-3:],bytes(16),dst,
        struct.pack("!BBHI",135,0,0,0)+target)

def slaac_na(target):
    return slaac_frame(SLAAC_ROUTER,bytes.fromhex("333300000001"),
        target,SLAAC_ALL_NODES,struct.pack("!BBHI",136,0,0,0x20000000)
        +target+bytes([2,1])+SLAAC_ROUTER)

def slaac_rs():
    return slaac_frame(SLAAC_GUEST,bytes.fromhex("333300000002"),SLAAC_LINK,
        SLAAC_ALL_ROUTERS,struct.pack("!BBHI",133,0,0,0)+bytes([1,1])+SLAAC_GUEST)

def slaac_ra(prefix,mode="valid"):
    src=SLAAC_ROUTER_IP if mode!="router" else SLAAC_ROUTER_IP[:-1]+bytes([3])
    hop=254 if mode=="hop" else 255
    olen=0 if mode=="option" else 1
    flags=0x80 if mode=="prefix" else 0xc0
    valid,preferred=(10,20) if mode=="lifetime" else (60,20)
    msg=struct.pack("!BBHBBHII",134,0,0,64,0,0,0,0)
    msg+=bytes([1,olen])+SLAAC_ROUTER
    msg+=struct.pack("!BBBBIII",3,4,64,flags,valid,preferred,0)+prefix+bytes(8)
    return slaac_frame(SLAAC_ROUTER,SLAAC_GUEST,src,SLAAC_LINK,msg,hop,mode=="checksum")

def slaac_gate(token):
    return (SLAAC_GUEST+SLAAC_ROUTER+bytes.fromhex("88b5")+token).ljust(60,bytes(1))

def slaac_frames():
    tx={0:slaac_ns(SLAAC_LINK),1:slaac_ns(SLAAC_LINK),2:slaac_rs(),
        9:slaac_ns(SLAAC_PREFIX1+SLAAC_IID),10:slaac_ns(SLAAC_LINK),
        11:slaac_rs(),12:slaac_ns(SLAAC_PREFIX2+SLAAC_IID)}
    rx={0:slaac_ns(SLAAC_LINK,False),1:slaac_gate(b"slaac-l1"),
        **{i+2:slaac_ra(SLAAC_PREFIX1,mode) for i,mode in enumerate(
            ("router","hop","checksum","option","prefix","lifetime","valid"))},
        9:slaac_na(SLAAC_PREFIX1+SLAAC_IID),10:slaac_gate(b"slaac-l2"),
        11:slaac_ra(SLAAC_PREFIX2),12:slaac_ns(SLAAC_PREFIX1+SLAAC_IID,False),
        13:slaac_gate(b"slaac-g2"),14:slaac_gate(b"slaac-end")}
    return tx,rx

def exchange_slaac_stage(connection,stage):
    tx,rx=slaac_frames()
    if stage in tx:expect_net_frame(connection,tx[stage],SLAAC_MARKERS[stage])
    import select
    # Successful DAD gates require at least one actual quiet second, in
    # addition to the guest's explicit logical clock boundary assertions.
    quiet=1.05 if stage in (1,10,13) else 0.1
    if select.select([connection],[],[],quiet)[0]:
        sample=connection.recv(4,socket.MSG_PEEK)
        if not sample:raise RuntimeError("SLAAC: EOF до разрешения gate")
        raise RuntimeError(f"SLAAC: неожиданный TX prefix={sample.hex()}")
    send_net_frame(connection,rx[stage])
    print(f"SLAAC host stage: OK stage={stage+1} tx={int(stage in tx)} rx=1 quiet={quiet}",flush=True)

DHCPV6_MARKERS=[
    "dhcpv6 solicit sent: OK",
    "dhcpv6 wrong xid rejected: OK",
    "dhcpv6 zero checksum rejected: OK",
    "dhcpv6 checksum rejected: OK",
    "dhcpv6 ports rejected: OK",
    "dhcpv6 mac rejected: OK",
    "dhcpv6 ip rejected: OK",
    "dhcpv6 client duid rejected: OK",
    "dhcpv6 server duid rejected: OK",
    "dhcpv6 iaid rejected: OK",
    "dhcpv6 options rejected: OK",
    "dhcpv6 address rejected: OK",
    "dhcpv6 advertise accepted and request sent: OK",
    "dhcpv6 reply address rejected: OK",
    "dhcpv6 lifetime rejected: OK",
    "dhcpv6 request timeout: OK",
    "dhcpv6 late reply rejected and new solicit sent: OK",
    "dhcpv6 stale advertise rejected: OK",
    "dhcpv6 retry advertise accepted and request sent: OK",
    "dhcpv6 unassigned candidate expiry: OK",
]
DHCPV6_SERVERS=bytes.fromhex("ff020000000000000000000000010002")
DHCPV6_CDU=bytes.fromhex("00030001")+SLAAC_GUEST
DHCPV6_SDU=bytes.fromhex("00030001")+SLAAC_ROUTER
DHCPV6_IAID=0x12345678
DHCPV6_ADDR=bytes.fromhex("20010db8000000030000000000000003")

def dhcpv6_option(kind,body):
    return struct.pack("!HH",kind,len(body))+body

def dhcpv6_frame(ty,xid,mode="valid"):
    to_server=ty in (1,3)
    source,dest=(SLAAC_LINK,DHCPV6_SERVERS) if to_server else (SLAAC_ROUTER_IP,SLAAC_LINK)
    smac,dmac=(SLAAC_GUEST,bytes.fromhex("333300010002")) if to_server else (SLAAC_ROUTER,SLAAC_GUEST)
    if mode=="mac":smac=bytes.fromhex("020000000003")
    if mode=="ip":source=SLAAC_ROUTER_IP[:-1]+bytes([3])
    cdu=DHCPV6_CDU if mode!="client" else DHCPV6_CDU[:-1]+bytes([0x55])
    sdu=DHCPV6_SDU if mode!="server" else DHCPV6_SDU[:-1]+bytes([0x55])
    msg=bytes([ty])+xid+dhcpv6_option(1,cdu)
    if ty!=1:msg+=dhcpv6_option(2,sdu)
    if to_server:msg+=dhcpv6_option(8,bytes(2))
    iaid=DHCPV6_IAID if mode!="iaid" else DHCPV6_IAID+1
    ia=struct.pack("!III",iaid,0 if to_server else 20,0 if to_server else 40)
    if ty!=1:
        address=DHCPV6_ADDR
        if mode=="address":address=SLAAC_LINK
        if mode=="reply-address":address=DHCPV6_ADDR[:-1]+bytes([4])
        preferred,valid=(0,0) if to_server else (50,60)
        if mode=="lifetime":preferred=61
        ia+=dhcpv6_option(5,address+struct.pack("!II",preferred,valid))
    if mode=="options":
        msg+=struct.pack("!HH",3,len(ia)+1)+ia
    else:msg+=dhcpv6_option(3,ia)
    sport,dport=(546,547) if to_server else (547,546)
    if mode=="port":sport=548
    udp=bytearray(struct.pack("!HHHH",sport,dport,8+len(msg),0)+msg)
    c=internet_checksum(source+dest+struct.pack("!I3xB",len(udp),17)+udp)
    if c==0:c=0xffff
    if mode=="zero":c=0
    if mode=="checksum":c^=1
    udp[6:8]=struct.pack("!H",c)
    return dmac+smac+bytes.fromhex("86dd")+struct.pack("!IHBB",6<<28,len(udp),17,1 if to_server else 64)+source+dest+udp

def dhcpv6_gate(token):
    return (SLAAC_GUEST+SLAAC_ROUTER+bytes.fromhex("88b5")+token).ljust(60,bytes(1))

def dhcpv6_frames():
    xid1,xid2,xid3,xid4=bytes([1,2,3]),bytes([4,5,6]),bytes([7,8,9]),bytes([10,11,12])
    tx={0:dhcpv6_frame(1,xid1),12:dhcpv6_frame(3,xid2),16:dhcpv6_frame(1,xid3),18:dhcpv6_frame(3,xid4)}
    rx={0:dhcpv6_frame(2,xid3),
        **{i+1:dhcpv6_frame(2,xid1,mode) for i,mode in enumerate(
            ("zero","checksum","port","mac","ip","client","server","iaid","options","address","valid"))},
        12:dhcpv6_frame(7,xid2,"reply-address"),13:dhcpv6_frame(7,xid2,"lifetime"),
        14:dhcpv6_gate(b"dhcp6-timeout"),15:dhcpv6_frame(7,xid2),16:dhcpv6_frame(2,xid1),
        17:dhcpv6_frame(2,xid3),18:dhcpv6_frame(7,xid4),19:dhcpv6_gate(b"dhcp6-end")}
    return tx,rx

def exchange_dhcpv6_stage(connection,stage):
    tx,rx=dhcpv6_frames()
    if stage in tx:expect_net_frame(connection,tx[stage],DHCPV6_MARKERS[stage])
    import select
    quiet=4.05 if stage==14 else 0.1
    if select.select([connection],[],[],quiet)[0]:
        sample=connection.recv(4,socket.MSG_PEEK)
        if not sample:raise RuntimeError("DHCPv6: EOF до разрешения gate")
        raise RuntimeError(f"DHCPv6: неожиданный TX prefix={sample.hex()}")
    send_net_frame(connection,rx[stage])
    print(f"DHCPv6 host stage: OK stage={stage+1} tx={int(stage in tx)} rx=1 quiet={quiet}",flush=True)

def main():
    if len(sys.argv) != 5:
        raise SystemExit("Применение: qemu-hotplug.py <образ> <OVMF_CODE> <OVMF_VARS> <журнал>")
    image, code, vars_path, serial_log = sys.argv[1:]
    with tempfile.TemporaryDirectory(prefix="phoenixos-qmp-") as directory:
        path = str(Path(directory) / "monitor.sock")
        # Отдельный временный разреженный накопитель: его содержимое
        # не связано ни с образом загрузки, ни с файловой системой хоста.
        nvme_image = Path(directory) / "nvme-test.img"
        with nvme_image.open("wb") as disk:
            disk.truncate(16 * 1024 * 1024)
        net_host, net_guest = socket.socketpair()
        net_host.settimeout(5)
        command = build_qemu_command(image, code, vars_path, nvme_image, path, net_guest.fileno())
        validate_modern_qemu_profile(command)
        overall = positive_timeout("PHOENIXOS_QEMU_TIMEOUT_SECONDS", 180)
        idle = positive_timeout("PHOENIXOS_QEMU_IDLE_TIMEOUT_SECONDS", 60)
        print(f"QEMU: начало испытаний, предел {overall} с, простой {idle} с", flush=True)
        process = subprocess.Popen(
            command,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            bufsize=0,
            pass_fds=(net_guest.fileno(),),
        )
        net_guest.close()
        net_count = 0
        arp_stage = 0
        icmp_stage = 0
        udp_stage = 0
        tcp_stage = 0
        socket_stage = 0
        loopback_stage = 0
        netconsole_stage = 0
        dhcp_stage = 0
        dns_stage = 0
        ipv6_stage = 0
        ndp_stage = 0
        slaac_stage = 0
        dhcpv6_stage = 0
        monitor = Qmp(path)
        gpu_screen_verified = False
        gpu_ready_verified = False
        gpu_complete_verified = False
        firmware_held_verified = False
        ready = False
        detached = False
        attached = False
        hid_ready = False
        key_pressed = False
        key_released = False
        mouse_moved = False
        scheduled_ready = False
        scheduled_detached = False
        scheduled_attached = False
        scheduled_pressed = False
        scheduled_released = False
        scheduled_moved = False
        scheduled_stopped = False
        last_checkpoint = "последовательный порт ещё не ответил"
        try:
            with open(serial_log, "w", encoding="utf-8") as log:
                for line in read_guest_lines(process, overall, idle):
                    if ": OK" in line:
                        last_checkpoint = line.strip()
                    sys.stdout.write(line)
                    sys.stdout.flush()
                    log.write(line)
                    log.flush()
                    if "virtio net TX ready: seq=" in line:
                        sequence = int(line.rsplit("seq=", 1)[1].strip())
                        if sequence != net_count or sequence >= 10:
                            raise RuntimeError("VirtIO-net: повтор или нарушение порядка кадров")
                        exchange_net_frame(net_host, sequence)
                        net_count += 1
                    if "virtio arp request ready: OK" in line:
                        if net_count != 10 or arp_stage != 0:
                            raise RuntimeError("ARP: повтор или нарушение порядка запроса")
                        exchange_arp_request(net_host)
                        arp_stage = 1
                    if "virtio arp resolved: OK cached=1" in line:
                        if arp_stage != 1:
                            raise RuntimeError("ARP: нарушение порядка разрешения")
                        send_arp_request_to_guest(net_host)
                        arp_stage = 2
                    if "virtio arp reply queued: OK" in line:
                        if arp_stage != 2:
                            raise RuntimeError("ARP: повтор или преждевременный ответ")
                        expect_guest_arp_reply(net_host)
                        arp_stage = 3
                    if "virtio icmp request ready: OK" in line:
                        if arp_stage != 3 or icmp_stage != 0:
                            raise RuntimeError("ICMP: повтор или нарушение порядка запроса")
                        exchange_icmp_request(net_host)
                        icmp_stage = 1
                    if "virtio icmp reply received: OK" in line:
                        if icmp_stage != 1:
                            raise RuntimeError("ICMP: нарушение порядка ответа")
                        send_icmp_request_to_guest(net_host, corrupt=True)
                        icmp_stage = 2
                    if "virtio icmp invalid dropped: OK" in line:
                        if icmp_stage != 2:
                            raise RuntimeError("ICMP: нарушение порядка проверки checksum")
                        send_icmp_request_to_guest(net_host)
                        icmp_stage = 3
                    if "virtio icmp reply queued: OK" in line:
                        if icmp_stage != 3:
                            raise RuntimeError("ICMP: повтор или преждевременный ответ")
                        # Если повреждённый пакет вызвал ответ, он будет первой
                        # записью сокета: точная сверка не позволит принять его.
                        expect_guest_icmp_reply(net_host)
                        icmp_stage = 4
                    if "virtio udp request ready: OK" in line:
                        if icmp_stage != 4 or udp_stage != 0:
                            raise RuntimeError("UDP: неверный порядок запроса")
                        exchange_udp_request(net_host)
                        udp_stage = 1
                    if "virtio udp reply received: OK" in line:
                        if udp_stage != 1:
                            raise RuntimeError("UDP: неверный порядок ответа")
                        send_udp_request_to_guest(net_host, "corrupt")
                        udp_stage = 2
                    if "virtio udp invalid dropped: OK" in line:
                        if udp_stage != 2:
                            raise RuntimeError("UDP: неверный порядок checksum")
                        send_udp_request_to_guest(net_host, "wrong-port")
                        udp_stage = 3
                    if "virtio udp wrong port ignored: OK" in line:
                        if udp_stage != 3:
                            raise RuntimeError("UDP: неверный порядок port")
                        send_udp_request_to_guest(net_host, "valid")
                        udp_stage = 4
                    if "virtio udp reply queued: OK" in line:
                        if udp_stage != 4:
                            raise RuntimeError("UDP: преждевременный ответ")
                        expect_guest_udp_reply(net_host)
                        udp_stage = 5
                    if "virtio tcp " in line:
                        if udp_stage != 5 or tcp_stage >= len(TCP_STAGES) or TCP_STAGES[tcp_stage][0] not in line:
                            raise RuntimeError("TCP: повтор или нарушение порядка этапов")
                        exchange_tcp_stage(net_host, tcp_stage)
                        tcp_stage += 1
                        if tcp_stage==len(TCP_STAGES):
                            send_net_frame(net_host,socket_gate())
                    if any(marker in line for marker in SOCKET_MARKERS):
                        if tcp_stage!=len(TCP_STAGES) or socket_stage>=len(SOCKET_MARKERS) or SOCKET_MARKERS[socket_stage] not in line:
                            raise RuntimeError("socket: нарушение порядка этапов")
                        exchange_socket_stage(net_host,socket_stage)
                        socket_stage+=1
                        if socket_stage==len(SOCKET_MARKERS):
                            send_net_frame(net_host,socket_end_gate())
                    if "loopback CPL3 owner delivery cleanup: OK" in line:
                        if socket_stage!=len(SOCKET_MARKERS) or loopback_stage!=0:
                            raise RuntimeError("loopback: нарушение порядка этапов")
                        exchange_loopback_quiet(net_host)
                        loopback_stage=1
                    if "network console CPL3 config restored: OK" in line:
                        if loopback_stage!=1 or netconsole_stage!=0:
                            raise RuntimeError("network console: нарушение порядка этапов")
                        exchange_netconsole_quiet(net_host)
                        netconsole_stage=1
                    if any(marker in line for marker in DHCP_MARKERS):
                        if socket_stage!=len(SOCKET_MARKERS) or loopback_stage!=1 or netconsole_stage!=1 or dhcp_stage>=len(DHCP_MARKERS) or DHCP_MARKERS[dhcp_stage] not in line:
                            raise RuntimeError("DHCP: нарушение порядка этапов")
                        exchange_dhcp_stage(net_host,dhcp_stage)
                        dhcp_stage+=1
                    if any(marker in line for marker in DNS_MARKERS):
                        if dhcp_stage!=len(DHCP_MARKERS) or dns_stage>=len(DNS_MARKERS) or DNS_MARKERS[dns_stage] not in line:
                            raise RuntimeError("DNS: нарушение порядка этапов")
                        exchange_dns_stage(net_host,dns_stage)
                        dns_stage+=1
                    if any(marker in line for marker in IPV6_MARKERS):
                        if dns_stage!=len(DNS_MARKERS) or ipv6_stage>=len(IPV6_MARKERS) or IPV6_MARKERS[ipv6_stage] not in line:
                            raise RuntimeError("IPv6: нарушение порядка этапов")
                        exchange_ipv6_stage(net_host,ipv6_stage)
                        ipv6_stage+=1
                    if any(marker in line for marker in ICMPV6_NDP_MARKERS):
                        if ipv6_stage!=len(IPV6_MARKERS) or ndp_stage>=len(ICMPV6_NDP_MARKERS) or ICMPV6_NDP_MARKERS[ndp_stage] not in line:
                            raise RuntimeError("ICMPv6/NDP: нарушение последовательности")
                        exchange_icmpv6_ndp_stage(net_host,ndp_stage)
                        ndp_stage+=1
                    if any(marker in line for marker in SLAAC_MARKERS):
                        if ndp_stage!=len(ICMPV6_NDP_MARKERS) or slaac_stage>=len(SLAAC_MARKERS) or SLAAC_MARKERS[slaac_stage] not in line:
                            raise RuntimeError("SLAAC: нарушение последовательности")
                        exchange_slaac_stage(net_host,slaac_stage)
                        slaac_stage+=1
                    if any(marker in line for marker in DHCPV6_MARKERS):
                        if slaac_stage!=len(SLAAC_MARKERS) or dhcpv6_stage>=len(DHCPV6_MARKERS) or DHCPV6_MARKERS[dhcpv6_stage] not in line:
                            raise RuntimeError("DHCPv6: нарушение последовательности")
                        exchange_dhcpv6_stage(net_host,dhcpv6_stage)
                        dhcpv6_stage+=1
                    if "virtio gpu 2d: OK" in line and not gpu_screen_verified:
                        # GPU остаётся включённым до окончания USB-испытаний.
                        # Снимок строится самим QEMU из вторичного scanout,
                        # а не из буфера гостя или заранее созданного образца.
                        monitor.connect()
                        screenshot = Path(directory) / "virtio-gpu.ppm"
                        monitor.execute("screendump", {
                            "filename": str(screenshot),
                            "device": "phoenix-gpu",
                            "head": 0,
                        })
                        verify_gpu_screenshot(screenshot)
                        gpu_screen_verified = True
                    if "graphics native present: OK phase=ready" in line and not gpu_ready_verified:
                        screenshot = Path(directory) / "virtio-gpu-ready.ppm"
                        monitor.execute("screendump", {
                            "filename": str(screenshot),
                            "device": "phoenix-gpu",
                            "head": 0,
                        })
                        verify_gpu_screenshot(screenshot, phase="ready")
                        gpu_ready_verified = True

                        early_screenshot = Path(directory) / "gop-early.ppm"
                        monitor.execute("screendump", {"filename": str(early_screenshot)})
                        verify_firmware_screenshot(early_screenshot)
                        firmware_held_verified = True

                    if "graphics native present: OK phase=complete" in line and not gpu_complete_verified:
                        screenshot = Path(directory) / "virtio-gpu-complete.ppm"
                        monitor.execute("screendump", {
                            "filename": str(screenshot),
                            "device": "phoenix-gpu",
                            "head": 0,
                        })
                        verify_gpu_screenshot(screenshot, phase="complete")
                        gpu_complete_verified = True

                    if "xhci hotplug ready: OK" in line and not ready:
                        monitor.execute("device_del", {"id": "phoenix-keyboard"})
                        ready = True
                    if "xhci hotplug detached: OK" in line and not detached:
                        monitor.execute(
                            "device_add",
                            {"driver": "usb-kbd", "id": "phoenix-keyboard", "bus": "phoenix-xhci.0"},
                        )
                        detached = True
                    if "xhci hotplug attached: OK" in line:
                        attached = True
                    if "xhci hid ready: OK" in line and not hid_ready:
                        monitor.execute(
                            "input-send-event",
                            {"events": [
                                {"type": "key", "data": {
                                    "down": True,
                                    "key": {"type": "qcode", "data": "a"},
                                }}
                            ]},
                        )
                        hid_ready = True
                    if "xhci hid key pressed: OK" in line and not key_pressed:
                        monitor.execute(
                            "input-send-event",
                            {"events": [
                                {"type": "key", "data": {
                                    "down": False,
                                    "key": {"type": "qcode", "data": "a"},
                                }}
                            ]},
                        )
                        key_pressed = True
                    if "xhci hid key released: OK" in line and not key_released:
                        monitor.execute(
                            "input-send-event",
                            {"events": [
                                {"type": "rel", "data": {"axis": "x", "value": 12}},
                                {"type": "rel", "data": {"axis": "y", "value": -6}},
                            ]},
                        )
                        key_released = True
                    if "xhci hid mouse moved: OK" in line:
                        mouse_moved = True

                    # Вторая серия выполняется уже не загрузочным циклом, а
                    # двумя аппаратно планируемыми потоками. Тот же QMP-клиент
                    # обеспечивает причинный порядок отключения и ввода.
                    if "xhci scheduled ready: OK" in line and not scheduled_ready:
                        monitor.execute("device_del", {"id": "phoenix-keyboard"})
                        scheduled_ready = True
                    if "xhci scheduled detached: OK" in line and not scheduled_detached:
                        monitor.execute(
                            "device_add",
                            {"driver": "usb-kbd", "id": "phoenix-keyboard", "bus": "phoenix-xhci.0"},
                        )
                        scheduled_detached = True
                    if "xhci scheduled attached: OK" in line and not scheduled_attached:
                        monitor.execute(
                            "input-send-event",
                            {"events": [{
                                "type": "key",
                                "data": {"down": True, "key": {"type": "qcode", "data": "b"}},
                            }]},
                        )
                        scheduled_attached = True
                    if "xhci scheduled key pressed: OK" in line and not scheduled_pressed:
                        monitor.execute(
                            "input-send-event",
                            {"events": [{
                                "type": "key",
                                "data": {"down": False, "key": {"type": "qcode", "data": "b"}},
                            }]},
                        )
                        scheduled_pressed = True
                    if "xhci scheduled key released: OK" in line and not scheduled_released:
                        monitor.execute(
                            "input-send-event",
                            {"events": [
                                {"type": "rel", "data": {"axis": "x", "value": 7}},
                                {"type": "rel", "data": {"axis": "y", "value": 5}},
                            ]},
                        )
                        scheduled_released = True
                    if "xhci scheduled mouse moved: OK" in line:
                        scheduled_moved = True
                    if "xhci scheduled stopped: OK" in line:
                        scheduled_stopped = True
            result = process.wait(timeout=3)
            if net_count != 10 or arp_stage != 3 or icmp_stage != 4 or udp_stage != 5 or tcp_stage != len(TCP_STAGES) or socket_stage != len(SOCKET_MARKERS) or loopback_stage != 1 or netconsole_stage != 1 or dhcp_stage != len(DHCP_MARKERS) or dns_stage != len(DNS_MARKERS) or ipv6_stage != len(IPV6_MARKERS) or ndp_stage != len(ICMPV6_NDP_MARKERS) or slaac_stage != len(SLAAC_MARKERS) or dhcpv6_stage != len(DHCPV6_MARKERS):
                raise RuntimeError("VirtIO-net: нет десяти подтверждённых кадров хоста, полного ARP, ICMP, UDP, TCP, socket CPL3, loopback, network console, DHCP, DNS, IPv6, ICMPv6/NDP, SLAAC и DHCPv6 обмена")
            if not gpu_screen_verified or not gpu_ready_verified or not gpu_complete_verified:
                raise RuntimeError("Отсутствуют снимки двух штатных кадров VirtIO-GPU")
            if not firmware_held_verified:
                raise RuntimeError("Ранний буфер GOP не прошёл проверку сохранности")
            if not (ready and detached and attached):
                raise RuntimeError("Отсутствует подтверждение полного переподключения USB")
            if not (hid_ready and key_pressed and key_released and mouse_moved):
                raise RuntimeError("Отсутствуют отчёты клавиатуры или мыши")
            if not all((
                scheduled_ready,
                scheduled_detached,
                scheduled_attached,
                scheduled_pressed,
                scheduled_released,
                scheduled_moved,
                scheduled_stopped,
            )):
                raise RuntimeError("Постоянная USB-служба не завершила полный жизненный цикл")
            if result != 33:
                raise RuntimeError(f"QEMU завершился с кодом {result}, ожидается 33")
        except Exception as error:
            print(f"QEMU: отказ: {error}; последняя контрольная точка: "
                  f"{last_checkpoint}", file=sys.stderr, flush=True)
            if last_checkpoint == "последовательный порт ещё не ответил":
                # Подтверждаем, стартовала ли виртуальная машина вообще.
                # Отсутствие вывода ядра не является доказательством ошибки ядра.
                try:
                    if monitor.connection is None:
                        monitor.connect()
                    status = monitor.execute("query-status")
                    print(f"QEMU: состояние монитора при раннем отказе: {status}",
                          file=sys.stderr, flush=True)
                except Exception as diagnostic_error:
                    print(f"QEMU: монитор недоступен: {diagnostic_error}",
                          file=sys.stderr, flush=True)
                print(f"QEMU: код завершения процесса: {process.poll()}",
                      file=sys.stderr, flush=True)
            raise
        finally:
            net_host.close()
            monitor.close()
            if process.poll() is None:
                process.kill()
                process.wait(timeout=5)


if __name__ == "__main__":
    main()
