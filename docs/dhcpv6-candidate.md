# DHCPv6: первая ограниченная транзакция IA_NA этапа 0.5

База #377 `37623ef09485f5ead4d998f01b95863048d9bce7`. Прежние
IPv6 wire, ICMPv6/NDP и SLAAC остаются; в тесте DHCPv6 получает именно
link-local адрес, прошедший фактический SLAAC DAD. Virtual 0.4 —
10/11, физический Ethernet открыт, DMA15/17. Develop не изменяется.

## Контракт

- Один программный no_std клиент, одна IA_NA с одним IAADDR,
  Solicit/Advertise/Request/Reply. Explicit fixture DUID-LL Ethernet
  client/server, один IAID, две различные ненулевые 24-bit XID для
  Solicit и Request; новая попытка с новыми XID. Не алгоритм генерации
  идентичности/случайности, не постоянное хранение.
- Только private DHCPv6 UDP путь: source — проверенный link-local,
  destination ff02::1:2 / Ethernet 33:33:00:01:00:02,
  source/destination ports546/547, hop1, exact length. Mandatory IPv6
  40-byte pseudoheader Internet checksum; wire zero отвергается,
  вычисленный zero записывается ffff. Общая IPv6 checksum функция
  переиспользуется ICMPv6 без изменения его поведения. Public IPv6
  Address/Packet/Peer остаются unicast-only, нет UDPv6 socket/общей
  multicast поддержки.
- Unicast ответ только от заданной fixture пары link-local IP/MAC и
  соответствующего server DUID. Точный client DUID/IAID/XID/type,
  строгий TLV bounds, без дублей/неизвестных options, одно IA_NA с
  ровно одним IAADDR global-unicast 2000::/3; конечные lifetimes
  0<T1<T2<valid, 0<preferred<=valid. Advertise не выдаёт candidate,
  Request содержит selected server, IAADDR hint с нулевыми lifetimes,
  elapsed zero для первого пакета каждой транзакции. Reply принимается
  только к текущему Request и тому же адресу, новое значение сроков
  вычисляется checked_add от caller monotonic времени. Отвергнутые
  кадры не меняют состояние/candidate; failed TX не запускает ожидание.
- Ограниченный timeout4000ms, поздний Reply не воскрешает Failed;
  retry — новый объект с новыми XID, отвергает старые ответы. Только
  точный Reply создаёт **unassigned LeaseCandidate** со сроками
  renew/rebind/preferred/valid; valid expiry удаляет candidate.
  Никакой интерфейс/route/DNS/MTU/router install, отправка из
  candidate address, RA trigger/config, auto retry/renew/rebind/release,
  relay, PD, Rapid Commit, full status/options, реальная сеть
  или аппаратное изменение не реализованы.
- RFC9915 требует DAD перед использованием назначенного адреса.
  DHCPv6 DAD/Decline для самого LeaseCandidate **не выполнен** в
  данном срезе; кандидат никогда не становится используемым адресом.
  Полный DHCPv6 не закрывается этой транзакцией. Pinned peer/DUID —
  локальная fixture policy, не аутентификация.

RFC [9915](https://www.rfc-editor.org/rfc/rfc9915.html) (2026) и
[8200](https://www.rfc-editor.org/rfc/rfc8200.html) — основа ограниченного
профиля, не заявление полной совместимости.

## Проверки

20 host stages, 4 TX / 20 RX, actual SOLICIT/ADVERTISE/REQUEST/REPLY,
15 отказов: wrong XID, zero/bad UDP checksum, wrong ports, MAC/IP,
client/server DUID, IAID/options/address, wrong Reply address/lifetime,
late Reply, stale Advertise. One actual 4.05s quiet gate before
logical timeout, retry with distinct XID, candidate/expiry and final
quiet gate; no assigned address. Ожидаемые общие счётчики
61TX/119RX, invalid_rx=53, dhcpv6_candidate=1 и возврат 8 DMA pages.
Вся прежняя сеть/SLAAC DAD, полный boot NVMe/PhoenixFS/GPU/USB/user,
3 read-only diagnostics и virtual EDU DMA physical-asus denied
обязательны.

## Доказательства hosted KVM (transaction-only candidate)

Точный HEAD `9c5dd3a864ed7328ea0b9ab9e1677335e6f16d8c`,
tree `f78cd43487f882039d1eb50ba30c5de064ebe605`:

- [CI/KVM №52926307535 / job 163858146837](https://github.com/cyrox007/PhoenixOS/actions/runs/52926307535/job/163858146837)
  — SUCCESS; [IOMMU №52926307533](https://github.com/cyrox007/PhoenixOS/actions/runs/52926307533),
  [IVRS №52926307521](https://github.com/cyrox007/PhoenixOS/actions/runs/52926307521)
  — SUCCESS (3/3).
- В сыром логе реальной гостевой загрузки (не host unit test): stages
  1–20, 15 отрицательных кадров, включая mandatory zero/bad UDP
  checksum, strict peer/IDs/options/ports/addresses/lifetimes,
  stage15 quiet=4.05, request timeout, late/stale rejection и новый
  XID retry, `dhcpv6 unassigned candidate expiry: OK`,
  `dhcpv6 final quiet gate: OK`. Итог
  `virtio net shutdown: OK pages=8 tx=61 rx=119 wrap=1 ... dhcpv6_candidate=1 invalid_rx=53 wrong_port=1`.
- Полная предшествующая сеть: raw10, ARP/ICMP/UDP, TCP13, CPL3 socket9,
  loopback/netcfg quiet, DHCP9/DNS11/IPv6 9/ICMPv6/NDP15/SLAAC15
  включая реальный SLAAC DAD. NVMe/PhoenixFS, снимки GPU, xHCI USB,
  user mode, штатное завершение, три read-only диагностики (12 CPU
  в том числе). Отдельный QEMU EDU DMA
  `physical-asus=denied iommu-domain=unverified`.
- Локально pinned nightly Rust634/634 (network102), host fixture21/21,
  10 platform suites, formatting/serial/C, target check/release/UEFI.
  GPT primary/backup CRC и FAT16 ESP проверены: embedded ELF
  SHA256 `0d48f27a030d9040507e8ee9b18d15df1f46813da5b997b377c7405041c4f15f`
  байт-в-байт compiler artifact; UEFI
  SHA256 `d447f64a037d8eacd573590e9ff36ecda7f4b7e82d840bfaecf5c7cb98fe4a2b`.
  Embedded kernel_main stack60184B, SLAAC helper6200B/new DHCPv6
  helper7000B; boot stack256KiB и guards unchanged.

Только ограниченная DHCPv6 transaction proof подтверждена в stacked
#378. Верхний DHCPv6 criterion намеренно оставлен незакрытым:
RFC9915 требует DAD перед использованием адреса, и DAD самого
DHCPv6 IAADDR в этом срезе не выполнен. Никакого usable/assigned address
не получено, 0.5 целиком не завершён; virtual 0.4 10/11, physical
Ethernet открыт, DMA15/17, develop unchanged. После документационной
правки весь официальный CI повторяется до Ready.
