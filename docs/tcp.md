# TCP: ограниченный локальный транспорт 0.4 поверх IPv4

Предшествующая задача #367: UDP, проверенный host-only QEMU. Новый срез — TCP для одной заранее заданной пары IPv4/MAC/портов. Никакой физической сети, маршрутизации, Интернет, socket ABI или сервиса прослушивания. Удалённый адрес и ISN передаёт вызывающий; фиксированные ISN используются исключительно в синтетическом QEMU test. TCP не аутентифицирует peer, не шифрует данные. Прямой доступ к внешней сети не предоставляется.

**Codec.** Сетевой порядок, 20..60 байт заголовка; MTU IPv4 1500, payload ограничен фактическим header length, ненулевые порты, строгая длина и flags, reserved/urgent/ECE/CWR не поддерживаются. Обязательная checksum с IPv4-псевдозаголовком, совместная реализация с UDP через existing Internet checksum. Нулевое поле TCP не отключает проверку. Опции валидируются по длине EOL/NOP/length; MSS только в SYN, не ноль и не повтор, другие корректные опции не согласовываются (нет SACK/WS/timestamp). IPv4 options и fragmentation по-прежнему отклоняются. Отказ сериализации не изменяет buffer.

**Состояния.** Active/passive три этапа SYN/SYN-ACK/ACK, принимаются данные в последнем ACK; in-order data, cumulative ACK и partial ACK, wrapping sequence u32 с ограниченным outstanding диапазоном. Stop-and-wait: один неподтверждённый блок, до 512 B или согласованного peer MSS/окна (default MSS 536), no heap; peer advertised window учитывается при новом send/FIN. Данные не ставятся в скрытую очередь. Дубликаты/будущие ACK, gaps/out-of-window не доставляются; отправляется текущий ACK там, где допустимо; чужой RST не закрывает состояние, точный RST закрывает, локальный abort формирует RST+ACK. FIN активное/пассивное/одновременное закрытие, half-close, TIME_WAIT 60s, повтор FIN подтверждается; после expiry сеанс не оживает. Состояние/доставка фиксируются только после принятия исходящего сегмента адаптером. Busy/ARP pending/ошибки передаются вызывающему. Повтор одного pending сегмента по tick через 1s, максимум три успешных передачи (включая первую); idle 120s; монотонные ms caller-owned, tick должен вызываться регулярно. При исчерпании бюджета — локальное закрытие. Это минимальный локальный протокольный профиль, не полный TCP общего назначения: нет congestion control, RTT/RTO estimator, persist probes, reassembly/выходной очереди, SACK, scaling, timestamps/ECN, simultaneous open, сокетов и многосеансового реестра. Такие ограничения не скрываются под отметкой готовности универсального TCP.

**QEMU.** В существующем KVM boot и закрытой UNIX socketpair последовательно остаются raw10/ARP2/ICMP2/UDP2. Новый независимый Python host fixture сверяет байты TCP, checksum и state-specific sequence/ACK. 13 этапов, active handshake/данные 9/8 B, duplicate data ACK, плохой checksum, gap, future ACK и неверный RST, FIN/TIME_WAIT/repeated FIN, затем passive handshake и точный RST без ответа. Хост SYN включает MSS. Подтверждены 11 TCP TX/12 RX, общий счётчик 27 TX/31 RX, 8 DMA pages возвращены. Локальная проверка не подменяет KVM.

Исторически stacked base #367 ce12b80f зависел от #366/#365/#364. Предки #364–367 приняты и слиты; #368 теперь на develop cbfca9a6, временные три PR base triggers удалены, jobs/push/KVM-only guards прежние. Требуется новый CI для R01. Программный статус 5/11 относится только к предыдущей принятой виртуальной проверке; R01 ещё не принят. Универсальный стек и системный интерфейс сокетов не подтверждены. #368 не слит; физический DMA 15/17 неизменён.

**Приёмка:** [официальный KVM/CI №52852339062](https://github.com/cyrox007/PhoenixOS/actions/runs/52852339062/job/163612852598) на `0f70292f`: реальные 13 host stages, active/passive handshake с входящим MSS, данные 9/8 B, дубликат ACK без повторной доставки, bad checksum (stage5 tx=0), gap/future ACK/wrong RST, FIN/TIME_WAIT/repeated FIN и точный peer RST (stage13 tx=0 rx=0); `virtio net shutdown: OK pages=8 tx=27 rx=31 wrap=1 arp=2 icmp=2 udp=2 tcp=2 invalid_rx=3 wrong_port=1`. IOMMU №52852338994 и IVRS №52852339077 успешны; прежние 10 raw кадров, ARP/ICMP/UDP, обычная загрузка, три пассивные диагностики с `authorized=false` сохранены. Локально 576/576 Rust, 50/50 network, 10 platform suites, host fixture12/12, полный UEFI. Приёмка только ограниченного локального профиля, не произвольных TCP-сеансов внешней сети.

## R01 — повтор FIN с данными в TIME_WAIT

На исходном HEAD `d69356ae13e052d0176ebfa8b8f614997d2ef618` два
регрессионных Rust теста показали `Ignored` вместо повторной ACK:
фильтр TIME_WAIT принимал только пустой FIN|ACK. Исправление
учитывает полный sequence span (payload + FIN, wrapping, не более
WINDOW), допускает FIN|ACK и FIN|ACK|PSH, сохраняет точный ACK и
возвращает только Event::Ack после успешного TX. Повторный payload
не доставляется, receive_next не меняется. При отказе TX срок
TIME_WAIT не продлевается; при точном повторе начинается новое ожидание.
Wrong span, expiry и другие прежние guards сохраняются.

В существующем QEMU TCP-транскрипте peer посылает FIN|ACK|PSH
с `fin-tail` (8 B), независимо проверяет ACK=218 (seq209+8+1),
затем намеренно игнорирует доставку первого ACK и повторяет тот же
TCP сегмент (другой IPv4 ID). Требуется второй ACK=218, только
Event::Ack без повторного PeerClosed/Data, прежний deadline 60009
ещё не закрывает, новый 60010 закрывает. Host stage count прежние
13, TCP 11TX/12RX, всего 27TX/31RX и 8 DMA pages; прежний полный
boot/диагностики обязательны. До нового exact hosted KVM это локальная
R01 проверка, не новая принятая ревизия. #368 обновлён на develop; потомки пока остаются на прежних HEAD
до согласованной интеграции. R01 требует повторного независимого ревью
после полной новой CI.
