# Ограниченный DNS A/IN (0.4)

Срез после #370 (DHCPv4), входит в общий критерий TASKS «DHCPv4 и DNS».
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
Доказательства actual KVM добавляются только после фактического успеха;
6/11 до приёмки этого среза. Physical DMA 15/17 неизменны.

Временные additive pull_request triggers для stacked base feat/dhcpv4-0-4;
после слияния предков retarget на develop, удалить временные triggers и
повторно выполнить обязательный CI.
