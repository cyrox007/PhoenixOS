# ICMPv6/NDP: ограниченный on-link срез 0.5

База #375 `a1d147292f25909f5e2b080eebe3a4db03615fc0`. IPv6 wire-профиль
и его статический unicast peer сохраняются. Составная 0.4 — 10/11,
physical Ethernet открыт, DMA 15/17. Develop не меняется.

## Контракт

- ICMPv6 Echo Request/Reply (128/129, code 0): no_std, 8-byte header,
  ID/sequence/data без изменений, 40-byte IPv6 pseudoheader checksum
  через прежний Internet checksum; данные до 1452 B, строгие длины и
  целостность, short buffer не изменяется. Только unicast echo.
- Ограниченный NDP: один явно заданный on-link IPv6 сосед, NS (135)
  с адресом solicited-node multicast `ff02::1:ffXX:XXXX` и Ethernet
  `33:33:ff:XX:XX:XX`, solicited unicast NA (136) с S/O flags.
  Частный wire-путь разрешает только solicited-node адрес ровно цели
  NS, hop255 и Next Header58; публичные `Address`, `Packet`, `Peer`
  сохраняют строгий unicast. Не общий IPv6 multicast.
- Для узкого профиля принимается ровно один 8-byte SLLA/TLLA option
  (длина 1), строго совпадающий с Ethernet source, hop255, code0,
  checksum, полный размер 32B, целевой/исходный/назначения IP/MAC,
  NS reserved=0, NA flags=0x60; все другие комбинации отклоняются.
  Успешная отправка NS переводит Idle→Pending; только корректный
  solicited NA в Pending создаёт одно соответствие. NS отвечает,
  но не обучает кэш; unsolicited/duplicate NA, bad frames, failed TX
  не создают и не заменяют соответствие. Echo получает проверенную
  пару через существующий Peer. Явный reset очищает resolver; нет
  скрытых автоматических повторов, таймеров или фоновой службы.
  Это локальная функциональная модель, не криптографическое доверие:
  NDP не аутентифицирует MAC, нет защиты от установленного on-link
  spoofing, устаревшие копии Peer не отзываются автоматически.
- Не реализуются RA/RS, DAD, SLAAC/DHCPv6, NUD/MLD, общие multicast,
  маршрутизация, forwarding, IPv6 sockets, физическая сеть, аппаратное
  изменение драйвера/DMA. Никаких изменений guards.

## Приёмка

RFC [4443](https://www.rfc-editor.org/rfc/rfc4443.html),
[4861](https://www.rfc-editor.org/rfc/rfc4861.html),
[2464](https://www.rfc-editor.org/info/rfc2464/) — основа ограниченного
профиля, не заявление полной совместимости RFC.

Тестируется один QEMU socketpair, документальные `2001:db8::1`
↔ `2001:db8::2`. После прежних IPv6 stages: 15 независимых host
stages, 4 TX / 15 RX; unsolicited NA, bad checksum, hop, option,
target, truncated, MAC mismatch, flags, bad echo checksum —
9 отрицательных кадров без нежелательного TX. Реально проверяются
multicast NS в обоих направлениях, solicited NA, echo odd/even data,
явные gate-пакеты с точными 14-byte Ethernet заголовками, payload
и нулевым padding, запрет EOF/лишнего TX до разрешения.
Ожидаемый общий итог 50 TX / 84 RX, invalid_rx=31 и возврат 8 DMA
pages. Весь ранее подтверждённый boot NVMe/PhoenixFS/GPU/USB/user,
3 отдельные read-only диагностические загрузки и virtual EDU DMA
с отказом physical-asus обязательны.

Локальные Rust/host fixture и сборка не заменяют реальный hosted
KVM. Критерий пока не отмечен; нужен полный exact CI3/3 и сырой лог
реального multicast exchange, затем documentation-only final CI.
