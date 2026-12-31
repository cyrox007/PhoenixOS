# Консольная настройка сети 0.4: локальный ограниченный профиль

Следующий пункт TASKS после software-only loopback (#372). Существующая
CPL3 оболочка `phxsh -c` использует kernel socket service; никакого
удалённого/слушающего shell, неавторизованных команд или сетевого сервиса.
Отдельное runtime состояние принадлежит только текущему bounded Service,
нет постоянной конфигурации, переназначения реального адреса/маршрута,
DHCP lease, настройки DNS, внешнего ping или аппаратного управления.

## Команды

- `phxsh -c 'net status'` — действительные local/peer IPv4 заданной
  on-link пары, фактическое состояние software route 127.0.0.1 и
  LinkState существующего адаптера (up/down/unknown). Не выдумывает
  счётчиков или доступность Internet. Три register-only чтения, не
  глобальный атомарный snapshot; нет сведений о чужих сокетах.
- `phxsh -c 'net loopback off'` — отключить только software loopback
  route, если нет живых loopback descriptors. При занятых endpoints
  отказ EAGAIN/NotReady, без закрытия handle/потери данных. Обычный
  on-link UDP/TCP путь не изменяется. Пока off, connect/listen
  127.0.0.1 отклоняются с AccessDenied; bind/create не меняются.
- `phxsh -c 'net loopback on'` — восстановить software route; enabled
  по умолчанию. Операции идемпотентны; настройка не применяется к NIC.

Строгий разбор ровно известных команд/числа аргументов. Неподдерживаемые
адреса, ping, route, remote и лишние параметры — usage error (2) без
конфигурационного вызова. Ошибка полномочий/занятости/отсутствия service
возвращается как ненулевой exit (1), не как ложный успех.

## Native ABI и права

`SYSCALL_NETWORK_CONTROL = 0x148`, registers:
capability, operation, value, 0, 0, 0. GET_STATUS=0, GET_LOCAL_IPV4=1,
GET_PEER_IPV4=2 требуют value=0 и READ отдельной
`NETWORK_CONFIG_CAPABILITY_OBJECT` (Device); SET_LOOPBACK=3 принимает
только 0/1 и READ|WRITE того же объекта. Socket capability имеет иной
ObjectId и не даёт прав управления/чтения configuration. Kernel проверяет
актуальный ProcessCapabilitySet, generation, type, rights, object на
каждом запросе. PHOENIX_NET_CONFIG_CAP в окружении лишь передаёт handle,
не выдаёт полномочия; kernel-authorized запуск предоставляет grant.
GET_STATUS bit0 enabled, bits1..2 LinkState (0 unknown,1 down,2 up),
остальные нули; IP возвращаются BE u32. Rust wrapper строго декодирует
значения, C runtime предоставляет register-only function.
Нет новых пользовательских указателей, DMA, socket descriptor-table или
глобальной конфигурационной подсистемы. Соединения и прежние capability/
owner/generation ограничения сохранены.

## Проверки

Модульные: service enable/disable, busy retained data/restore, unaffected
on-link path, ABI register/decode, shell exact status/arguments/denial.
Actual hosted KVM: существующий kernel CPL3 runner запускает настоящий
phxsh ELF с READ, обычной SOCKET capability (отказ), READ-only mutation
(отказ), malformed command, RW busy mutation while peer slot retains data
(отказ), RW off, READ status off, обычный CPL3 socket connect/listen
(denied, ordinary capability set/read denied), RW on, READ status on,
настоящий CPL3 self datagram после восстановления. Проверяется count
после process_exit и возврат page frames отдельно для всех processes.
Separate host quiet gate после completion: zero TX и EOF до gate
считается ошибкой; один дополнительный входящий frame синхронизации.
Прежние loopback/socket/TCP/UDP/ICMP/ARP/raw/DHCP/DNS/boot и три read-only
diagnostics должны пройти. Embedded UEFI boot stack baseline сохраняется.

Фактический [QEMU/KVM №52868280304 / job 163666948619](https://github.com/cyrox007/PhoenixOS/actions/runs/52868280304/job/163666948619)
на exact code HEAD d4c840f4916dbf9e08fec9bae86dc0194a4c0ce5, tree
f2643cb943c0cbfe183f19f4d80dd564a5b44d8e подтвердил настоящий phxsh:
`net status loopback=on local=192.0.2.1 peer=192.0.2.2 link=unknown` (действительный LinkState),
отказ обычной socket capability и READ-only mutation, usage invalid
command, busy refusal с сохранением RX, `net loopback=off` и status off,
отказ настоящему CPL3 socket connect/listen при off, `net loopback=on`
и status on, self datagram после восстановления, cleanup.
Независимый `network console host quiet: OK tx=0 gate=1`; прежние
socket/loopback и новый network console final quiet gates пройдены.
`virtio net shutdown: OK pages=8 tx=44 rx=60 wrap=1 arp=3 icmp=2 udp=2 tcp=2 sockets=3 loopback=1 netcfg=1 dhcp=1 dns=1 invalid_rx=16 wrong_port=1`.
Raw10/TCP13/socket9/DHCP9/DNS11 и loopback сохранились; NVMe/PhoenixFS
generation5 commands107/возврат 6 DMA pages, GPU/USB/user mode и три
read-only diagnostic пройдены. [IOMMU №52868280298](https://github.com/cyrox007/PhoenixOS/actions/runs/52868280298),
[IVRS №52868280300](https://github.com/cyrox007/PhoenixOS/actions/runs/52868280300)
успешны; локально Rust 609/609 (77 network, 11 shell, 18 ABI, 12 runtime),
17 host fixture tests, full UEFI 5 308 416 B SHA256
290d71758230e7e7de5e4693a3db56cc2c705db11505574e2f2be7b39e6114d2,
embedded ELF SHA256 8bc60e16b1790ab133d57fe8a0fa87dbf3e2a78e91ecb247546518fe9a767a11,
kernel_main constant stack exact #372 60 184 B (0xe000+0xb18);
guard 256 KiB и NVMe неизменны.

**9/11 в stacked-кандидате #373**, минимальная консольная настройка
только software loopback принята; полноценная IP/route/DNS
конфигурация и произвольная service daemon остаются более широким
функционалом, не заявленным готовым. Не слито, physical DMA 15/17 неизменны.

Временные additive pull_request triggers для stacked base feat/loopback-0-4;
после слияния предков retarget на develop, убрать временные условия и
повторить обязательный CI.
