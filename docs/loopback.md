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

Actual hosted KVM должен подтвердить все перечисленные CPL3 markers,
независимый host quiet gate без исходящих кадров и EOF до разрешения,
прежние socket/TCP/UDP/ICMP/ARP/raw/DHCP/DNS/boot и три read-only diagnostic.
Только один дополнительный *входящий* gate frame служит синхронизацией
проверки. Физических испытаний нет, hardware DMA 15/17. До actual KVM
прогресс остаётся 7/11.

Stacked base feat/dns-a-0-4, временные additive pull_request triggers;
после слияния предков retarget на develop, убрать временные условия и
повторить обязательный CI.
