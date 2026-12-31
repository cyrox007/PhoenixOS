# Ограниченный DHCPv4 bootstrap (0.4)

Поверх принятого закрытого виртуального Ethernet-контура #369 и guard #379 (develop `99b483c3`). Пункт TASKS «DHCPv4 и DNS»
единый: данный срез не увеличивает 6/11 до проверки DNS. Не изменяет реальную
сетевую конфигурацию, адреса, маршруты, резолвер или физический адаптер.

## Контракт

- Один явно созданный клиент, MAC данного адаптера, ненулевой XID.
  Вызывающий отвечает за свежесть XID и монотонные миллисекунды.
- DORA: DISCOVER → SELECTING → OFFERED → REQUEST → REQUESTING → ACK → BOUND.
  Только после ACK выдаётся копируемое значение Lease (IPv4, маска, server ID,
  ограниченный срок аренды 1..30 суток и абсолютный deadline).
  По RFC 2131 §4.4.1 deadline считается от успешной исходной отправки
  DHCPREQUEST, а не от получения ACK; уже истёкший ACK не выдаёт Lease.
  Нет автоматического применения, назначения адреса, фонового таймера.
- Bootstrap использует существующие Ethernet/UDP/IPv4 wire-кодеки. Их raw
  адресные функции crate-private; публичному unicast IPv4/UDP не добавлены
  broadcast/unspecified адреса. DHCP разрешает только Ethernet broadcast,
  0.0.0.0:68 → 255.255.255.255:67 и обратный broadcast с unicast IPv4 сервера.
  Не принимает relay, фрагменты, IPv4 options и неподходящие порты.
- BOOTP op/htype/hlen/hops, flags, cookie, XID, chaddr, нулевые ciaddr/giaddr,
  при наличии Ethernet client-ID проверяются; options TLV без выделения,
  обязательный END, PAD, отклонение усечённых/дублированных критичных опций,
  option-overload не поддержан. Неизвестные проверенные по длине опции
  пропускаются. Маска строго contiguous /1..30, разные host IP в одной подсети.
- OFFER не является арендуемым адресом. ACK/NAK должен быть от выбранного
  server-ID/source IPv4/MAC; ACK не может подменить IP/маску. Невалидный ответ
  не заменяет предложение. NAK завершает попытку, поздние ответы не оживляют её.
- Неблокирующая передача: при WouldBlock состояние не продвигается. Окно
  ожидания 4 с на SELECTING/OFFERED и 4 с на REQUESTING, timeout/expiry по
  монотонному времени. После timeout/lease expiry необходим новый клиент
  с новым XID. Renewal/rebinding/T1/T2, backoff/retransmission, DEFEND/ACD и
  маршрутизация — вне этого базового DORA среза. Router/DNS опции не импортируются.
- DHCP сам по себе не аутентифицирует сервер. Проверка связности полей и
  выбранного сервера не защищает от злонамеренного сервера или подделки
  всех полей на общей сети. Поэтому допустим только закрытый лабораторный
  контур; автоматическое применение аренды в рабочей сети запрещено.

## Проверки

Модульные тесты: DORA, checksum/границы/адреса, XID/client-ID, malformed
и дублированные опции, server-id/source/MAC/yiaddr, NAK, timeout/expiry,
монотонное время, backpressure, отсутствие broadcast в публичном IPv4 API.

Обязательный hosted QEMU/KVM тест использует прежнюю наследуемую UNIX
socketpair (без NAT/TAP/bridge/Internet). Независимый Python fixture проверяет
полные байты DISCOVER/REQUEST и второго DISCOVER, посылает неверный XID,
дублированную option, валидный OFFER, чужие server ID и MAC, подмену адреса,
валидный ACK, запоздалый OFFER. Таймер DHCP испытывается переданными
виртуальными миллисекундами, не wall-clock. После срока аренды проверяется
отсутствие конфигурации; после timeout — отказ запоздалому ответу.
Финальный quiet gate требует отсутствия новых данных и EOF до разрешения
сброса. Все прежние сетевые/CPL3/GPU/NVMe/USB и diagnostic gates сохранены.

Фактический hosted QEMU/KVM [CI №52860772988 / job 163641440447](https://github.com/cyrox007/PhoenixOS/actions/runs/52860772988/job/163641440447)
на exact code HEAD 37891a43ac9a9bfc8043c0e60ae0233bca8aa981 (tree
69fb0504d02d682c4f0f4ce38e38ed7697faaa44) подтвердил девять стадий после
прежних raw/ARP/ICMP/UDP/TCP и девяти socket CPL3 стадий: три TX,
девять RX включая финальный gate. Bad XID/duplicate option/foreign
server/MAC/подмена адреса отклонены, действительный ACK дал аренду,
срок аренды/timeout проверен по синтетическим монотонным миллисекундам,
поздний OFFER отклонён. Финальный quiet gate проверен до сброса:
`virtio net shutdown: OK pages=8 tx=40 rx=47 wrap=1 arp=2 icmp=2 udp=2 tcp=2 sockets=3 dhcp=1 invalid_rx=9 wrong_port=1`.
Прежние NVMe/PhoenixFS generation=5 commands=107, возврат 6 DMA-страниц,
GPU/USB/user mode, три пассивных diagnostic режима прошли. IOMMU
[№52860773001](https://github.com/cyrox007/PhoenixOS/actions/runs/52860773001),
IVRS [№52860773111](https://github.com/cyrox007/PhoenixOS/actions/runs/52860773111)
успешны; локально Rust 590/590 (62 network, 8 DHCP), 14 host fixture tests,
полный UEFI (5 308 416 B SHA256
be90747f13eaa533df190655b561e67904ffc44e8866f8d96b847235b33f282b).
Постоянный kernel_main stack 0xd000+0x188 идентичен #369; DHCP helper
0x7e8, guarded stack не увеличен. Физических испытаний не было.
Только временные additive pull_request
triggers для базы feat/socket-abi-0-4: после слияния предков retarget на develop,
удалить временные stacked base triggers и повторно пройти обязательные CI.

**Review R01:** две регрессии воспроизвели продление аренды на задержку ACK и выдачу уже истёкшей короткой аренды. Успешная отправка REQUEST в t=4, ACK в t=8; обновлённый KVM сценарий требует expiry t=60004, до t=60003 аренда доступна, после — нет. T1/T2 и renewal по-прежнему вне среза. Повторная hosted KVM приёмка на exact code HEAD `bdc1c97e385251fd2444ff59e5788a2614d83566`, tree `4137008afc9d55efb085a84c39e20a28d208f312`: [CI/KVM №52942032700](https://github.com/cyrox007/PhoenixOS/actions/runs/52942032700/job/163910369320), [IOMMU №52942032701](https://github.com/cyrox007/PhoenixOS/actions/runs/52942032701), [IVRS №52942032697](https://github.com/cyrox007/PhoenixOS/actions/runs/52942032697) — 3/3 SUCCESS. Сырой журнал подтверждает реальные 9 стадий DORA, fail-fast expiry t60004, fresh Discover, поздний OFFER/timeout и quiet gate; 40TX/47RX, 8 DMA pages. Прежние CPL3/TCP13/NVMe/GPU/USB/user mode, 3 read-only diagnostics complete/authorized=false сохранены. Rust598/598, оба delayed ACK tests pass. Независимое ревью R01 APPROVE без P0–P2, P3 — актуализация статуса. Новая CI объединённой ревизии с #379: [CI/KVM №52944413387](https://github.com/cyrox007/PhoenixOS/actions/runs/52944413387/job/163918317566) на `2d2c74d9` 3/3 SUCCESS; #370 принят и слит в develop `405419d0`.
