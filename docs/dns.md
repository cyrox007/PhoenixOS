# Ограниченный DNS A/IN (0.4)

Срез после принятого #370 (DHCPv4) и guard #379, на develop `405419d0`; входит в общий критерий TASKS «DHCPv4 и DNS».
В лабораторном QEMU используется статическая пара TEST-NET; полученная
DHCP-аренда не применяется к интерфейсу. Никаких внешних серверов,
системной настройки DNS, маршрутов, реальных интерфейсов или глобального кеша.

## Контракт

- Один явно созданный клиент, локальный IPv4/MAC и заданный неповторяющийся
  для попытки XID/source port (49152..65535); on-link сервер IPv4/MAC, UDP53.
  Fresh transaction ID и порт — ответственность вызывающего.
- Переиспользуется существующий ARP Resolver и UDP Endpoint; проверяется
  соответствие resolved MAC заданному серверу до отправки. Неблокирующее
  ожидание ARP/WouldBlock оставляет состояние Initial, когда UDP реально
  отправлен — Waiting. Deadline 4 с включает ARP, не продлевается при
  плохих ответах или повторах. Время монотонное от вызывающего.
- DNS query ровно A/IN, QDCOUNT=1, RD; ASCII hostname с метками 1..63,
  canonical lowercase (case-insensitive comparison), optional trailing dot,
  wire name ≤255 B. Нет поисковых суффиксов, IDNA или произвольных binary names.
- Ответ от указанного MAC/IP и UDP53 на конкретный порт, XID/QR/opcode/TC/Z,
  QDCOUNT, точное canonical имя, тип и класс вопроса. TC отклоняется без
  использования частичного ответа. RCODE возвращается как терминальная
  ошибка после структурной валидации. Валидный пустой ответ — NoAnswer.
- UDP DNS ≤512 B, ≤16 записей во всех секциях; не более 4 различных A/IN
  IPv4 адресов с TTL. Повторный IP объединяется с меньшим TTL. Только
  точный owner запроса из ANSWER; authority/additional RDATA непрозрачны,
  проверяются границы записей и длина A, никакие адреса из них не выдаются.
  CNAME, AAAA, произвольные answer types, TCP fallback, EDNS, DNSSEC,
  iterative/recursive resolver и автоматическое кеширование не поддержаны.
- Compression pointer разрешён только назад на уже подтверждённую границу
  ранее разобранного имени, в пределах DNS сообщения и выше заголовка.
  До 16 переходов без рекурсии, expanded name ≤255 B; forward/self/loop/
  out-of-bounds, pointer внутрь неизвестного RDATA/полей отклоняются.
  Отклоняются усечённый/лишний payload, invalid lengths/labels/records.
- Ошибочный пакет не изменяет ожидающую транзакцию; timeout или валидный
  терминальный результат не может быть оживлён поздним/дублированным ответом.
  DNS UDP не аутентифицирует сервер. Совпадение транспортного адреса/XID/
  вопроса не защищает от полного spoofing на общей сети; no trust
  гарантии, кеша нет, фактическое разрешение внешних доменов не выполняется.

## Проверки

Модульные тесты: точные байты query, case-fold, пределы имени, normal/compressed
answer, multiple/dedup TTL, безопасная цепочка указателей и негативы, все
префиксы усечённого пакета, флаги/ID/question/owner/class/type/length, RCODE/empty,
отсутствие доверия additional, capacity, ARP/source IP/MAC/port/UDP, backpressure
и монотонный deadline, отрицательный результат и late reply.

Hosted QEMU/KVM обязателен. Прежняя закрытая UNIX socketpair проверяет
ARP-запрос/ответ, exact DNS query к example.test, чужой source port/XID/question,
TC, self-pointer, чужой owner, затем два адреса с TTL и цепочкой compressed
owners; отдельные NXDOMAIN и timeout/late reply, строгий финальный quiet gate
до сброса. Никаких системных DNS запросов со стороны хоста. Все прежние
DHCP/CPL3/TCP/UDP/ICMP/ARP/raw и boot/diagnostic критерии сохраняются.
Фактический [QEMU/KVM №52863665955 / job 163651296588](https://github.com/cyrox007/PhoenixOS/actions/runs/52863665955/job/163651296588)
на exact code HEAD 3dc3a420eb311ae919cc77dafa7d278de4be3543, tree
be4d20c9c92674f54e2d8d4285eb66bdd5d86871: все 11 DNS host stages (4 TX/11 RX
с gate), exact DORA (9 стадий) и предшествующие raw10/ARP/ICMP/UDP/TCP13/
CPL3 socket9. Неверные peer/XID/question/TC/loop/owner отвергнуты, два A
с compression и TTL подтверждены, NXDOMAIN/timeout/late reply и строгий
quiet gate. `virtio net shutdown: OK pages=8 tx=44 rx=58 wrap=1 arp=3 icmp=2 udp=2 tcp=2 sockets=3 dhcp=1 dns=1 invalid_rx=16 wrong_port=1`.
NVMe/PhoenixFS generation5 commands107 и возврат 6 DMA pages, GPU/USB/user
mode, три passive diagnostic режима прошли. [IOMMU №52863666030](https://github.com/cyrox007/PhoenixOS/actions/runs/52863666030),
[IVRS №52863666059](https://github.com/cyrox007/PhoenixOS/actions/runs/52863666059)
успешны. Локально Rust 599/599 (71 network, 9 DNS), host fixture 15/15,
полный UEFI 5 308 416 B SHA256
2425e3d38d35dc0aa83b09a2cce8f1f2bf77b3b1d2678c6a7b23c2eea77d6440.

R01: исходный [CI №52862929968](https://github.com/cyrox007/PhoenixOS/actions/runs/52862929968/job/163648767689)
прошёл все DNS стадии и reset, но после NVMe fault model возник double
fault при RSP 0x18000000f58. Сравнение именно встроенных UEFI Cargo artifact
ELF (не прямого release kernel) показало: постоянная рама kernel_main
#370 60 184 B (0xe000+0xb18), исходный #371 61 048 B (0xe000+0xe78),
рост 864 B. R01 оставил второй ownership transfer в отдельном DHCP helper,
после неизменного quiet gate, и вернул ровно 60 184 B; embedded ELF SHA256
1d03d721db3eb6466ff2da21d8e6bfda18c63fa057487ee5295d2d617a585e18.
Guarded stack 256 KiB и NVMe не менялись. Полная фактическая загрузка
R01 успешно завершилась без ослабления проверок.

Общий минимальный виртуальный критерий DHCPv4/DNS принят: **7/11 в develop**, нет назначения адресов/резолвера, DNS cache/renewal или внешней сети. Physical DMA 15/17 неизменны.

[CI/KVM №53019227260](https://github.com/cyrox007/PhoenixOS/actions/runs/53019227260/job/164168004061), IOMMU №53019227255 и IVRS №53019227251 — 3/3 SUCCESS на develop `e9f506ac`; независимое ревью #371 APPROVE, PR слит. Сырой журнал подтвердил DNS11, DHCP9, TCP13, socket9, 44TX/58RX и возврат 8 DMA pages, полный boot и 3 диагностики authorized=false. Embedded kernel_main stack 60 280 B на принятом #371, guard 256 KiB неизменён.
