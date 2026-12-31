# Обратный интерфейс 0.4: software-only socket route

Пункт TASKS «обратный интерфейс» и раздел адресации docs/networking.md.
Минимальный локальный путь 127.0.0.1 через тот же ограниченный native socket
ABI, не реализация произвольного IP routing/raw packet loopback adapter,
не POSIX, не весь 127/8 и не IPv6. Никаких внешних/физических сетей,
изменения маршрутов, ARP, frame serialization или DMA в loopback пути.

## Контракт

- Существующие create/bind/connect/listen/accept/send/recv/close и Device
  network capability READ|WRITE, ProcessCapabilitySet.owner, те же
  поколения, 4 global slots / 2 owner / 512 B per RX. Новых syscall
  номеров, таблиц дескрипторов или глобальной очереди нет. Connect/listen
  выбирает software loopback только по точному [127,0,0,1]. Остальные 127/8
  отклоняются действующим unicast IPv4 parser; в Ethernet/ARP тип не добавлен.
- Bind существующего ABI принимает только port; до выбора route порт
  эксклюзивен в пределах протокола во всей таблице (консервативная
  совместимость с on-link, no wildcard/address reuse). После выбора
  route нельзя переключить подключённый endpoint на внешний peer.
- Datagram: explicit reciprocal ports, первый endpoint может ожидать
  второй; отдельный случай self datagram (local=peer), одна неделимая
  датаграмма ≤512 B, zero-length сохранена; при отсутствии пары/места
  EAGAIN без потери данных, short receive не потребляет сообщение.
- Stream: один явно заданный reciprocal listener и client, connect
  без listener EAGAIN, accept one-shot меняет generation и атомарно
  обновляет peer handle; send до accept EAGAIN. Локальная парная доставка
  bytes (не TCP wire simulation), один outstanding write в каждом
  направлении ≤512 B; доступный prefix recv с прежним peek/copy/consume.
- Внутренний peer handle всегда pin конкретного generation и взаимной
  пары. Чужой descriptor не разрешается. Close/exit освобождает только
  собственный slot, сообщает peer Reset; уже доставленные в его RX bytes
  принадлежат конкретному receiver generation и доступны до drain,
  после — Reset. Новая выдача того же slot/port не перенаправляет
  старого peer, stale listener и stale handle недействительны.
  После Reset требуется создать новые endpoints, нет автоматического
  переподключения. Никаких скрытых timer/retry/queue.
- Existing syscall user memory/copyout validation до доступа к transport
  сохранена, no bypass. Software loopback операция не вызывает physical
  pump, tx или rx; physical pump никогда не доставляет входящий Ethernet
  в loopback entry. Нет изменения физического драйвера/PCIe/DMA.

## Проверки

Модульные: self UDP (512B/overflow/short/zero/stale), cross-owner reciprocal
datagrams и peer close/rebind, local stream handshake/accept generation/
backpressure/prefix/reverse/reset, инъекция настоящего Ethernet UDP в
loopback port (не доставляется, pending wire не потребляется локальным
send/recv). Существующие тесты on-link TCP/UDP/owner/cleanup должны пройти.

Реальные CPL3 probes используют прежний process context/security/ELF
runner. Self process создаёт UDP self и два stream descriptors штатными
syscalls: capability denial, invalid port/address/size/read-only memory,
backpressure, short receive, self loop, accept/stale generation, stream
partial/reverse, close/reset. Два дополнительных независимых owner
address spaces последовательны (нет simultaneous scheduler): kernel
предвыделяет receiver UDP и stream pair штатными methods, owner A создаёт
свой UDP через syscall, реально посылает UDP/stream в пользовательском
режиме; process_exit освобождает оба его descriptor. Owner B в другом
реальном CPL3 context читает ранее доставленные bytes обоих протоколов,
проверяет Reset после drain и собственный exit cleanup. Handle B закрыть
или читать из A запрещено. Kernel проверяет count до guard fallback и
возврат всех page frames; не заявляется independent scheduler.

Фактический [QEMU/KVM №52866119113 / job 163659686078](https://github.com/cyrox007/PhoenixOS/actions/runs/52866119113/job/163659686078)
на exact code HEAD 0a153eafe7ec0edb6641af17b0a30e67f9b93d26, tree
d5aafec310b51393b79106572346c233527bced8 подтвердил реальные CPL3 markers:
`loopback userspace self UDP: OK`, `loopback userspace self stream: OK`,
`loopback userspace cross owner send: OK`, `loopback sender exit cleanup: OK`,
`loopback userspace cross owner receive: OK`,
`loopback CPL3 owner delivery cleanup: OK`.
Независимый host `loopback host quiet: OK tx=0 gate=1`, прежний socket
final quiet gate и loopback final quiet gate пройдены.
`virtio net shutdown: OK pages=8 tx=44 rx=59 wrap=1 arp=3 icmp=2 udp=2 tcp=2 sockets=3 loopback=1 dhcp=1 dns=1 invalid_rx=16 wrong_port=1`.
Один дополнительный *входящий* gate frame служит синхронизацией, локальные
loopback операции не создают исходящих Ethernet кадров. Raw10/TCP13/
socket9/DHCP9/DNS11, NVMe/PhoenixFS generation5 commands107/возврат 6
DMA pages, GPU/USB/user mode и три read-only diagnostic режима прошли.
[IOMMU №52866119162](https://github.com/cyrox007/PhoenixOS/actions/runs/52866119162),
[IVRS №52866119211](https://github.com/cyrox007/PhoenixOS/actions/runs/52866119211)
успешны; локально Rust 604/604 (76 network, 5 loopback), 16 host fixture
tests, full UEFI 5 308 416 B SHA256
a68149947e4fe9108a6aaf3aec5349aaf72fc02be38364e6881c1b0920e3e2b4,
embedded UEFI kernel SHA256
17c0cac1707119a7fb1cd42d79ffa64c4ba3a13fa59bfec9227fb0aee3e53540,
постоянный kernel_main stack exact #371 60 184 B (0xe000+0xb18);
guard 256 KiB и NVMe неизменны. Все прежние 8 образов byte-exact.

Минимальный software-only socket loopback исторически проверен: **7/11 в
develop, #372 R01 кандидат на 8/11 после свежей CI и слияния**, не слито; нет raw/IP packet loopback adapter,
POSIX, самостоятельного сетевого сервиса или физической сети.
Physical DMA 15/17 неизменны.

R01: guarded unlink с ранними возвратами; сохранены exact reciprocal
generation, retained RX, отсутствие физического TX. На develop `e9f506ac`
внешние RX UDP/TCP исключают loopback до обработки; принятые pinned MAC,
MSS Length и deferred tick сохранены. Временные triggers удалены;
новая обязательная CI ожидается.
