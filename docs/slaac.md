# SLAAC: первый ограниченный жизненный цикл адреса 0.5

База #376 `c0f460e2f093b82d71fc6167fdb2c02d4f9e82f0`. Прежние
IPv6 wire и NDP сохраняются. Виртуальная 0.4 — 10/11, физический
Ethernet открыт, DMA15/17. Develop не меняется.

## Контракт

- Один программный клиент no_std, явный caller-supplied 64-bit IID
  (не MAC/EUI-64 и не реализация RFC7217), link-local fe80::/64,
  затем ровно один глобальный unicast /64 из 2000::/3. Без фоновых
  потоков, выделения памяти или изменения конфигурации интерфейса.
- DAD: реальный NS с source ::, точным solicited-node destination и
  соответствующим Ethernet multicast, hop255/код0/checksum, reserved0,
  без SLLA, одна успешная передача и 1000 ms явного monotonic времени.
  Только после обработки входящих кадров и вызова advance адрес
  перестаёт быть tentative. Даже чтение на точном deadline не
  подтверждает адрес. Допустимое конфликтное NS (source::, target exact,
  no options) или NA (source=target, all-nodes, S=0, TLLA matches) от
  другого MAC прекращает попытку, адрес не выдаётся; чужая цель,
  неверный checksum/hop/type/options/MAC не прекращают DAD.
  Явный reset, повтор всей процедуры, нет автоматического выбора IID.
- После link-local DAD: RS с SLLA к all-routers ff02::2. Разрешён
  только unicast RA в ответ на текущий RS, от явно заданной пары
  link-local router IP/MAC, к точному link-local/MAC клиента. Hop255,
  code0/checksum, flags0, ровно один SLLA и один PIO (любого порядка),
  строгая длина, /64, A=1, reserved0, canonical network bits,
  valid>0 и preferred<=valid; бесконечная valid lifetime в этом
  профиле не принимается. Prefix route flag, router lifetime,
  suggested hop/MTU, DNS и любые другие настройки не применяются.
  Успешный разбор создаёт только tentative candidate, даже до отправки
  global DAD адрес не выдаётся. RA timeout 4000 ms; поздние и
  повторные RA после первого accepted не меняют состояние.
- Monotonic caller clock, checked_add. Successful global DAD делает
  адрес Preferred, после preferred lifetime Deprecated, после valid
  lifetime address unavailable/Expired. Не реализуется RA refresh и
  двухчасовое правило, обновление адресов, несколько prefix/interface,
  криптографическое доверие, реальные timers/entropy/privacy или
  маршрутизация. Router pin — локальная тестовая политика, не SEND.
  Не DHCPv6/MLD, не полная RFC-реализация. Сохраняются только
  специально узкие private DAD/RS wire paths; public Address/Packet/Peer
  по-прежнему не принимают multicast/unspecified source.

RFC [4861](https://www.rfc-editor.org/rfc/rfc4861.html),
[4862](https://www.rfc-editor.org/rfc/rfc4862.html),
[7217](https://www.rfc-editor.org/info/rfc7217/) — основа проверок,
не заявление полной совместимости.

## Проверки

15 host stages, 7 TX / 15 RX в одном изолированном QEMU socketpair.
Два реальных конфликта (link-local NS и global NA), затем reset и
успешная попытка с другим /64. Actual multicast NS/RS/NA, точная RA,
шесть отвергнутых RA и конфликт чужой цели с тем же solicited group,
неизменность tentative до явного advance. Три success DAD quiet gates
проверяют реальные 1.05 s отсутствие TX/EOF, затем caller logical
clock проверяет точные пороги; это не реализация аппаратного таймера.
Global address, preferred/deprecated/expired в госте; последняя quiet
gate. Ожидаемые общие счётчики 57TX/99RX, invalid_rx=38,
dad_conflicts=2, возврат 8 DMA pages; прежний полный boot и 3 read-only
diagnostics, virtual EDU DMA physical-asus denied обязательны.

## Доказательства hosted KVM (scoped candidate)

Точный HEAD `4b5ef8ba363774ac946a4044ac9979b980945313`,
tree `6570095094d793366ea132e1619051b2cb1e7d40`:

- [CI/KVM №52923601225 / job 163849330101](https://github.com/cyrox007/PhoenixOS/actions/runs/52923601225/job/163849330101)
  — SUCCESS; [IOMMU №52923601229](https://github.com/cyrox007/PhoenixOS/actions/runs/52923601229),
  [IVRS №52923601254](https://github.com/cyrox007/PhoenixOS/actions/runs/52923601254)
  — SUCCESS (3/3).
- В сыром логе реальной гостевой загрузки (не host unit test): stages
  1–15, link DAD competing NS → duplicate/retry, RA global-candidate
  DAD conflicting NA → duplicate/reset, иной /64 успешно проходит
  DAD. Шесть плохих RA и чужая цель с тем же solicited group отклонены.
  Три stage quiet=1.05 (2,11,14), затем caller logical clock;
  `slaac preferred deprecated expired lifecycle: OK`,
  `slaac final quiet gate: OK`. Итог
  `virtio net shutdown: OK pages=8 tx=57 rx=99 wrap=1 ... slaac=1 dad_conflicts=2 invalid_rx=38 wrong_port=1`.
- Полная предшествующая сеть: raw10, ARP/ICMP/UDP, TCP13, CPL3 socket9,
  loopback/netcfg quiet, DHCP9/DNS11/IPv6 9/ICMPv6/NDP15; NVMe/PhoenixFS,
  снимки GPU, xHCI USB, user mode, штатное завершение, три read-only
  диагностики (12 CPU в том числе). Отдельный QEMU EDU DMA
  `physical-asus=denied iommu-domain=unverified`.
- Локально pinned nightly Rust628/628 (network96), host fixture20/20,
  10 platform suites, formatting/serial/C, target check/release/UEFI.
  GPT primary/backup CRC и FAT16 ESP проверены: embedded ELF
  SHA256 `fb9798e5e732f5f208dd3d68bd2d6150796bf6db089b08ed40d3e95dd17e8d82`
  байт-в-байт compiler artifact; UEFI
  SHA256 `c98fb46ef224c5122142e3f72771efad6de3fd3aed860344a77b6b3638f2b620`.
  Embedded kernel_main stack 60184B, IPv6 helper4568B, ICMPv6/NDP
  helper6088B, новый SLAAC helper5688B; boot stack 256KiB и guards
  не изменялись.

Только первый ограниченный SLAAC-критерий отмечен в stacked #377.
0.5 целиком не завершён; virtual 0.4 10/11, physical Ethernet открыт,
DMA15/17, develop unchanged. После документационной правки весь
официальный CI повторяется до Ready.
