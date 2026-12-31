# IPv6: первый ограниченный срез этапа 0.5

База — #374 R01 `daa543eca65b06e96346a3017e5c3dcad67c02a8`. Составная
виртуальная сеть 0.4 остаётся 10/11, физический Ethernet не принят, DMA
15/17. Изменения не разрешают запуск штатного образа на реальном ASUS.

## Контракт

- `phoenix-network::ipv6` без std, выделения памяти и аппаратных вызовов:
  40-байтный базовый заголовок, traffic class (8 bit), flow label (20 bit),
  длина payload (16 bit, big endian), next header, ненулевой hop limit,
  два 128-битных адреса. Длина пакета до 1500 B, payload до 1460 B;
  ошибки короткого/длинного буфера, версии и длины однозначны.
- Ограниченный on-link unicast профиль **не** означает полный IPv6 address
  API: multicast, unspecified, loopback и IPv4-embedded адреса отклоняются.
  Оpaque payload допускается лишь для 6/17/58/253/254 с ненулевой длиной,
  No Next Header (59) — лишь с пустым payload. TCP/UDP/ICMPv6 не исполняются
  и их checksum не проверяется этим слоем. Extension headers,
  фрагментация, jumbograms и неизвестные next headers отклоняются.
- `Peer` — явная статическая пара адресов и MAC. Передаёт через существующие
  `ethernet::write_frame` и `NetworkInterface::transmit`, EtherType 0x86dd;
  принимает через `ethernet::Frame::parse`, строгая проверка обоих MAC и
  IPv6 адресов, типа, длины и нулевого padding только до 60 байт.
  `WouldBlock` и другие ошибки адаптера возвращаются без скрытых повторов.
  Статическое сопоставление не является криптографической аутентификацией.
- Нет маршрутов, ARP для IPv6, NDP, ICMPv6, SLAAC/DHCPv6, конфигурации
  интерфейса, транспортных IPv6 сокетов, forwarding или внешней сети.
  Никаких изменений PCIe/DMA/контроллеров, диагностического образа или
  профиля физической безопасности.

## Проверки

Модульные тесты охватывают точный wire format, максимальные размеры,
неизменность выходного буфера при отказе, границы адресов, truncation,
extension headers, hop limit и flow label, статического соседа, padding
и неблокирующую передачу. Host fixture — независимые literal wire headers
и локальная socketpair, проверка неожиданного TX и EOF до разрешения gate.

В накопительном QEMU/KVM сценарии после полного DNS probe, до исходного
safe reset, статический документальный IPv6 `2001:db8::1` ↔ `2001:db8::2`,
Next Header 253 (экспериментальная полезная нагрузка только для fixture).
Хост должен сверить точные request и response; гость проверяет обратный
ответ и запрос. Шесть отрицательных кадров (MAC, IP, version, длина,
extension header, padding) не должны вызвать TX; финальный quiet gate
проверяет живой сокет без лишнего TX/EOF. Девять host stages, +2 TX/+9 RX
к прежнему профилю, ожидаемый итог 46 TX / 69 RX и возврат 8 DMA pages.
Прежние проверки QEMU, включая полную загрузку NVMe/PhoenixFS/GPU/USB/user
mode и три отдельные read-only диагностические загрузки, обязательны.

## Доказательства hosted KVM (ограниченный кандидат)

Первый hosted прогон #375 `b6774d46eb30c4c9ad38f9e7f5d275710229d826`
[№52917843656](https://github.com/cyrox007/PhoenixOS/actions/runs/52917843656/job/163830579640)
подтвердил stages 1–9, но штатная загрузка остановилась на 13-байтной
константе ожидаемого 14-байтного Ethernet заголовка quiet gate (пропущен
нулевой октет MAC). R01 исправляет ровно ожидаемый заголовок и задаёт ему
тип `[u8; 14]`; проверки типа, полного размера, payload и padding не
ослаблены.

На точном R01 `b63d9569ca0bf16c2a3965d7064d0bf12c4efa9b`, tree
`da6691518c10abc2833944b9af28e03be2aaff65`:

- [CI/KVM №52918434105 / job 163832500555](https://github.com/cyrox007/PhoenixOS/actions/runs/52918434105/job/163832500555)
  — SUCCESS; [IOMMU №52918434104](https://github.com/cyrox007/PhoenixOS/actions/runs/52918434104)
  и [IVRS №52918434188](https://github.com/cyrox007/PhoenixOS/actions/runs/52918434188)
  также SUCCESS (3/3).
- Реальный host IPv6 stages 1–9, все шесть отклонений, проверка exact
  reply/request и `ipv6 final quiet gate: OK`; итог
  `virtio net shutdown: OK pages=8 tx=46 rx=69 wrap=1 ... ipv6=2 invalid_rx=22 wrong_port=1`.
- Полная предшествующая сеть, NVMe/PhoenixFS, снимки GPU, xHCI USB,
  CPL3/user mode, штатное завершение, три независимых read-only
  диагностических загрузки, включая 12 CPU, и отдельный QEMU EDU DMA
  с `physical-asus=denied iommu-domain=unverified` повторно подтверждены.
- Локально 616/616 Rust-тестов (84 network), 18/18 host fixture,
  10 platform suites, formatting/serial/C, target check/release/UEFI.
  Из фактического GPT/FAT16 ESP извлечён kernel ELF SHA256
  `0e5e86be4fd28143adaec3f056dc4ec70eb8b49cff28a3a33b2ba25fbddcf468`
  (байт-в-байт compiler artifact); полного UEFI-образа
  `27e7e2dce248a57a24b817d10d57f3cad4f3d8d8bc8caab79532f23fd4c58de2`.
  Стек embedded kernel_main 60184 B, как у #374; guards неизменны.

Только первый ограниченный IPv6 wire-критерий принят в составной
stacked-ветке, не полноценный IPv6 или этап 0.5. Физический Ethernet
0.4 открыт, виртуальная 0.4 остаётся 10/11, DMA 15/17, develop неизменён.
После этой документационной правки весь официальный CI повторяется до
перевода PR в Ready.
