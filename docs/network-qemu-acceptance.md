# Сводная виртуальная приёмка сети 0.4

## Граница и исходные доказательства

- Испытанный финальный HEAD #373: `627903a88b7b93127f155083b9343f292470a004`, tree `2002942f05cc472b3de72c4f30a8e8ccc86371ed`. [Основной CI/KVM 52868916284, job 163669091234](https://github.com/cyrox007/PhoenixOS/actions/runs/52868916284/job/163669091234); [IOMMU 52868916336](https://github.com/cyrox007/PhoenixOS/actions/runs/52868916336), [IVRS 52868916280](https://github.com/cyrox007/PhoenixOS/actions/runs/52868916280): SUCCESS 3/3.
- Это одна реальная виртуальная машина с современным VirtIO-net PCIe, не реальная физическая сеть. Независимый Python-хост и гость обмениваются точными сетевыми кадрами через наследуемую закрытую UNIX stream socketpair. Нет внешнего адреса сокета, TAP, bridge, NAT, Интернета или отправки на настоящий интерфейс.
- Существующие `scripts/run-qemu-ci.sh`, `scripts/qemu-hotplug.py`, `tests/qemu/bootstrap.markers`, `tests/platform/test-modern-profile.py` являются единственным стендом. Никаких новых тестовых механизмов, сценариев загрузки или изменений реализации. Основная проверка не заменяется наличием строк: host fixture сверяет реальные кадры и порядок всех стадий, обязательные маркеры и завершение полного boot; при пропуске, неожиданном кадре или преждевременном EOF проверка падает.
- Документ фиксирует **уже пройденную** границу QEMU; новый документационный PR должен пройти весь неизменный CI повторно, до Ready. Временно добавлена только точная stacked base `feat/network-console-0-4` в три существующих pull_request branch filters; после слияния предков при retarget убрать временные фильтры и повторить CI.

## Матрица фактической виртуальной регрессии

| Слой | Положительная проверка | Отказ / защита |
|---|---|---|
| VirtIO-net / общий интерфейс | 10 двусторонних точных 64B кадров seq 0–9, оборачивание кольца, возврат всех 8 DMA-страниц | короткий RX-буфер сохраняет кадр; завершение TX, сброс до освобождения |
| Ethernet II / ARP | 60B request/reply в двух направлениях, cache hit, разрешение DNS peer | bounded cache/timeout и разбор пакетов в модульных тестах |
| IPv4 / ICMP | Echo odd13/even10, независимый checksum | пакет с неверной checksum отвергнут; options/fragments/length/version/TTL в модульных тестах |
| UDP | real odd11/even8 request/reply | неверные checksum и порт отклонены; length/pseudoheader в модульных тестах |
| TCP | 13 упорядоченных host stages: handshake, данные, FIN/TIME_WAIT, второй passive handshake/RST | duplicate ACK, gap/future ACK, неверная checksum, foreign reset, повторный FIN; bounded retransmission/timeout в модульных тестах |
| Сокеты | 9 host stages, настоящие CPL3 процессы, UDP/TCP и one-shot accept, exit cleanup | capability/owner/generation, stale handle, short/readonly/cross-page buffers, bounded quotas; quiet gate |
| Loopback | реальные CPL3 self UDP/stream и cross-owner send/read с заранее выделенным counterpart | чужой/stale handle, backpressure, partial/short read, reset/cleanup; independent host quiet tx=0 |
| Консоль | реальный phxsh status, off/on, настоящее восстановление self delivery | socket/READ-only capability deny, busy retains RX, invalid usage, disabled route deny; independent host quiet tx=0 |
| DHCPv4 | 9 stages, DORA, expiry и fresh discover | wrong XID/options/server/MAC/address, timeout/late reply, строгий gate; не применяется конфигурация интерфейса |
| DNS | 11 stages, ARP и запросы A/IN, два compressed A/TTL, NXDOMAIN | wrong peer/ID/question, TC, compression loop, owner, timeout/late reply, строгий gate |

Последовательность проверок гостя и хоста в [финальном журнале](https://github.com/cyrox007/PhoenixOS/actions/runs/52868916284/job/163669091234) содержит фактический итог:

```text
loopback host quiet: OK tx=0 gate=1
network console host quiet: OK tx=0 gate=1
virtio net shutdown: OK pages=8 tx=44 rx=60 wrap=1 arp=3 icmp=2 udp=2 tcp=2 sockets=3 loopback=1 netcfg=1 dhcp=1 dns=1 invalid_rx=16 wrong_port=1
```

Счётчики относятся ко всему испытательному сеансу, включая отрицательные входы и разрешающие gate-кадры, а не только полезные запросы. После безопасного завершения сети прошли прежние NVMe/PhoenixFS/GPU/USB/user-mode проверки и три независимых read-only diagnostic boot (`diagnostic DMA gate: authorized=false ... readonly=1`, `diagnostic complete: OK`). Три workflow прошли целиком. Модульные проверки отдельно: 609 Rust, 77 network, 17 modern-profile/host fixture, десять platform suites, C header syntax, fmt, полная UEFI сборка. Синтетические unit/host tests не подменяют фактический KVM.

Локальный проверенный UEFI артефакт **кода** #373 (source tree `f2643cb943c0cbfe183f19f4d80dd564a5b44d8e`, финальный #373 отличается только документацией): 5 308 416 B, SHA-256 `290d71758230e7e7de5e4693a3db56cc2c705db11505574e2f2be7b39e6114d2`; встроенный, а не отдельный release ELF, SHA-256 `8bc60e16b1790ab133d57fe8a0fa87dbf3e2a78e91ecb247546518fe9a767a11`, постоянный frame `kernel_main` 60 184 B (0xe000+0xb18), ровно предыдущая граница. Guarded stack 256 KiB и диагностика не изменены. Это локальная идентичность артефакта, не заявка на SHA двоичного файла hosted runner.

## Не принято этим результатом

- Только **10/11** начальных программных/виртуальных критериев в составной ветке; физический Ethernet всё ещё открытый 11-й критерий. Фактический develop не изменён до последовательного слияния и повторной проверки.
- Нет разрешения на аппаратные испытания: DMA ASUS остаётся **15/17**; не запускать этот результат на физическом ПК.
- Нет универсального TCP/IP, POSIX, параллельного планировщика сокетов, внешних маршрутов, общего DHCP/DNS конфигурирования и удалённой консоли. Ограничения каждого слоя остаются в профильных контрактах.
- Долгосрочная [стратегия](networking.md) дополнительно включает связь нескольких ВМ, IPv6, TLS, HTTP и регрессии пропускной способности/задержек. Ни эти возможности, ни их приёмка не заявляются завершёнными.
