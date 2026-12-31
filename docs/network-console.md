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

До фактического success hosted KVM статус 8/11. Это минимальная
консольная настройка **только software loopback**; полноценная IP/route/DNS
конфигурация и произвольная service daemon остаются более широким
функционалом, не заявленным готовым. Physical DMA 15/17 неизменны.

Временные additive pull_request triggers для stacked base feat/loopback-0-4;
после слияния предков retarget на develop, убрать временные условия и
повторить обязательный CI.
