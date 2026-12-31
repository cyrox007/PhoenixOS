# SLAAC: первый ограниченный жизненный цикл адреса 0.5

База #376 `c0f460e2f093b82d71fc6167fdb2c02d4f9e82f0`. Прежние
IPv6 wire и NDP сохраняются. Виртуальная 0.4 — 10/11, физический
Ethernet открыт, DMA15/17. Develop не меняется.

## Контракт

- Один программный клиент no_std, явный caller-supplied 64-bit IID
  (не MAC/EUI-64 и не реализация RFC7217), link-local fe80::/64,
  затем ровно один глобальный unicast /64 из 2000::/3. Без фоновых
  потоков, выделения памяти или изменения конфигурации интерфейса.
- DAD: реальный NS с source ::, точным solicited-node destination и
  соответствующим Ethernet multicast, hop255/код0/checksum, reserved0,
  без SLLA, одна успешная передача и 1000 ms явного monotonic времени.
  Только после обработки входящих кадров и вызова advance адрес
  перестаёт быть tentative. Даже чтение на точном deadline не
  подтверждает адрес. Допустимое конфликтное NS (source::, target exact,
  no options) или NA (source=target, all-nodes, S=0, TLLA matches) от
  другого MAC прекращает попытку, адрес не выдаётся; чужая цель,
  неверный checksum/hop/type/options/MAC не прекращают DAD.
  Явный reset, повтор всей процедуры, нет автоматического выбора IID.
- После link-local DAD: RS с SLLA к all-routers ff02::2. Разрешён
  только unicast RA в ответ на текущий RS, от явно заданной пары
  link-local router IP/MAC, к точному link-local/MAC клиента. Hop255,
  code0/checksum, flags0, ровно один SLLA и один PIO (любого порядка),
  строгая длина, /64, A=1, reserved0, canonical network bits,
  valid>0 и preferred<=valid; бесконечная valid lifetime в этом
  профиле не принимается. Prefix route flag, router lifetime,
  suggested hop/MTU, DNS и любые другие настройки не применяются.
  Успешный разбор создаёт только tentative candidate, даже до отправки
  global DAD адрес не выдаётся. RA timeout 4000 ms; поздние и
  повторные RA после первого accepted не меняют состояние.
- Monotonic caller clock, checked_add. Successful global DAD делает
  адрес Preferred, после preferred lifetime Deprecated, после valid
  lifetime address unavailable/Expired. Не реализуется RA refresh и
  двухчасовое правило, обновление адресов, несколько prefix/interface,
  криптографическое доверие, реальные timers/entropy/privacy или
  маршрутизация. Router pin — локальная тестовая политика, не SEND.
  Не DHCPv6/MLD, не полная RFC-реализация. Сохраняются только
  специально узкие private DAD/RS wire paths; public Address/Packet/Peer
  по-прежнему не принимают multicast/unspecified source.

RFC [4861](https://www.rfc-editor.org/rfc/rfc4861.html),
[4862](https://www.rfc-editor.org/rfc/rfc4862.html),
[7217](https://www.rfc-editor.org/info/rfc7217/) — основа проверок,
не заявление полной совместимости.

## Проверки

15 host stages, 7 TX / 15 RX в одном изолированном QEMU socketpair.
Два реальных конфликта (link-local NS и global NA), затем reset и
успешная попытка с другим /64. Actual multicast NS/RS/NA, точная RA,
шесть отвергнутых RA и конфликт чужой цели с тем же solicited group,
неизменность tentative до явного advance. Три success DAD quiet gates
проверяют реальные 1.05 s отсутствие TX/EOF, затем caller logical
clock проверяет точные пороги; это не реализация аппаратного таймера.
Global address, preferred/deprecated/expired в госте; последняя quiet
gate. Ожидаемые общие счётчики 57TX/99RX, invalid_rx=38,
dad_conflicts=2, возврат 8 DMA pages; прежний полный boot и 3 read-only
diagnostics, virtual EDU DMA physical-asus denied обязательны.

Локальные Rust/host fixture и сборка ещё не заменяют реальный hosted
KVM. Критерий пока не отмечен до полного exact CI3/3 и сырого лога
реальной загрузки; затем docs-only final CI.
