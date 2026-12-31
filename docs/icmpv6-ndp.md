# ICMPv6/NDP: ограниченный on-link срез 0.5

База #375 `a1d147292f25909f5e2b080eebe3a4db03615fc0`. IPv6 wire-профиль
и его статический unicast peer сохраняются. Составная 0.4 — 10/11,
physical Ethernet открыт, DMA 15/17. Develop не меняется.

## Контракт

- ICMPv6 Echo Request/Reply (128/129, code 0): no_std, 8-byte header,
  ID/sequence/data без изменений, 40-byte IPv6 pseudoheader checksum
  через прежний Internet checksum; данные до 1452 B, строгие длины и
  целостность, short buffer не изменяется. Только unicast echo.
- Ограниченный NDP: один явно заданный on-link IPv6 сосед, NS (135)
  с адресом solicited-node multicast `ff02::1:ffXX:XXXX` и Ethernet
  `33:33:ff:XX:XX:XX`, solicited unicast NA (136) с S/O flags.
  Частный wire-путь разрешает только solicited-node адрес ровно цели
  NS, hop255 и Next Header58; публичные `Address`, `Packet`, `Peer`
  сохраняют строгий unicast. Не общий IPv6 multicast.
- Для узкого профиля принимается ровно один 8-byte SLLA/TLLA option
  (длина 1), строго совпадающий с Ethernet source, hop255, code0,
  checksum, полный размер 32B, целевой/исходный/назначения IP/MAC,
  NS reserved=0, NA flags=0x60; все другие комбинации отклоняются.
  Успешная отправка NS переводит Idle→Pending; только корректный
  solicited NA в Pending создаёт одно соответствие. NS отвечает,
  но не обучает кэш; unsolicited/duplicate NA, bad frames, failed TX
  не создают и не заменяют соответствие. Echo получает проверенную
  пару через существующий Peer. Явный reset очищает resolver; нет
  скрытых автоматических повторов, таймеров или фоновой службы.
  Это локальная функциональная модель, не криптографическое доверие:
  NDP не аутентифицирует MAC, нет защиты от установленного on-link
  spoofing, устаревшие копии Peer не отзываются автоматически.
- Не реализуются RA/RS, DAD, SLAAC/DHCPv6, NUD/MLD, общие multicast,
  маршрутизация, forwarding, IPv6 sockets, физическая сеть, аппаратное
  изменение драйвера/DMA. Никаких изменений guards.

## Приёмка

RFC [4443](https://www.rfc-editor.org/rfc/rfc4443.html),
[4861](https://www.rfc-editor.org/rfc/rfc4861.html),
[2464](https://www.rfc-editor.org/info/rfc2464/) — основа ограниченного
профиля, не заявление полной совместимости RFC.

Тестируется один QEMU socketpair, документальные `2001:db8::1`
↔ `2001:db8::2`. После прежних IPv6 stages: 15 независимых host
stages, 4 TX / 15 RX; unsolicited NA, bad checksum, hop, option,
target, truncated, MAC mismatch, flags, bad echo checksum —
9 отрицательных кадров без нежелательного TX. Реально проверяются
multicast NS в обоих направлениях, solicited NA, echo odd/even data,
явные gate-пакеты с точными 14-byte Ethernet заголовками, payload
и нулевым padding, запрет EOF/лишнего TX до разрешения.
Ожидаемый общий итог 50 TX / 84 RX, invalid_rx=31 и возврат 8 DMA
pages. Весь ранее подтверждённый boot NVMe/PhoenixFS/GPU/USB/user,
3 отдельные read-only диагностические загрузки и virtual EDU DMA
с отказом physical-asus обязательны.

## Доказательства hosted KVM (scoped candidate)

Точный HEAD `8985ceae951972350fb1a3a37647290879e9eafa`,
tree `ec41c61ba1f4b7ad5ade0bcef9568fc4ba49ddd0`:

- [CI/KVM №52920868205 / job 163840359285](https://github.com/cyrox007/PhoenixOS/actions/runs/52920868205/job/163840359285)
  — SUCCESS; [IOMMU №52920868039](https://github.com/cyrox007/PhoenixOS/actions/runs/52920868039),
  [IVRS №52920868021](https://github.com/cyrox007/PhoenixOS/actions/runs/52920868021)
  — SUCCESS (3/3).
- В сыром логе реальной гостевой загрузки (не host unit test): stages
  1–15, фактическое multicast NS в обоих направлениях и solicited NA,
  9 отклонений (включая unsolicited NA), Echo с odd/even payload и
  финальный `icmpv6 ndp final quiet gate: OK`; итог
  `virtio net shutdown: OK pages=8 tx=50 rx=84 wrap=1 ... ipv6=2 ndp=2 icmpv6=2 invalid_rx=31 wrong_port=1`.
- Полная предшествующая сеть: raw10, ARP/ICMP/UDP, TCP13, CPL3 socket9,
  loopback/netcfg quiet, DHCP9/DNS11/IPv6 9; NVMe/PhoenixFS, снимки GPU,
  xHCI USB, user mode, штатное завершение, 3 read-only диагностические
  загрузки (12 CPU в том числе). Отдельный QEMU EDU DMA
  `physical-asus=denied iommu-domain=unverified`.
- Локально pinned nightly Rust622/622 (network90), host fixture19/19,
  10 platform suites, formatting/serial/C, target check/release/UEFI.
  GPT primary/backup CRC и FAT16 ESP проверены: embedded ELF
  SHA256 `8532741bb8c2fcfce04158595f80832bc0f872dff0e9b7159c0fac08e896d130`
  байт-в-байт compiler artifact; UEFI
  SHA256 `3f3a2e17220841e3b6c3070f2f6353d4398a216bdcde88fdee735ecde25eaedc`.
  Embedded kernel_main stack 60184B, IPv6 helper 4568B, новый
  noinline ICMPv6/NDP helper 5656B; boot stack config 256KiB и guards
  не изменялись.

Только первый ограниченный ICMPv6/NDP-критерий отмечен в составном
кандидате #376. 0.5 целиком не завершён; virtual 0.4 10/11, physical
Ethernet открыт, физический DMA15/17, develop unchanged. После этой
документационной правки весь официальный CI повторяется до Ready.
