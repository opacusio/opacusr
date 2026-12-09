# OpacusR

[![Release](https://img.shields.io/github/v/release/opacusio/opacusr)](https://github.com/opacusio/opacusr/releases/latest)
[![CI](https://github.com/opacusio/opacusr/actions/workflows/ci.yml/badge.svg)](https://github.com/opacusio/opacusr/actions/workflows/ci.yml)
[![Release build](https://github.com/opacusio/opacusr/actions/workflows/release.yml/badge.svg)](https://github.com/opacusio/opacusr/actions/workflows/release.yml)
[![License](https://img.shields.io/github/license/opacusio/opacusr)](LICENSE)

**Открытый удалённый рабочий стол** — трансляция экрана, управление, передача файлов, чат и терминал поверх самохостинговой инфраструктуры. Написано на Rust: аналог TeamViewer / AnyDesk, где серверы — *ваши*.

> 🇬🇧 English documentation: [README.md](README.md)

- **Лицензия:** AGPL-3.0
- **Статус:** v0.19.1 — снова открываются «Настройки» и «Контакты» на всех платформах (после перехода на egui 0.35 они рисовались под домашним экраном — теперь один общий корневой Ui), возвращены баннер обновлений и Android app bar/системные insets; iOS-вьювер (неподписанный IPA), захват macOS через ScreenCaptureKit + настоящие per-app фигуры курсора, multi-monitor Wayland + Unicode-ввод через IME, стабильные ID устройств, закалено, активная разработка
- **Платформы:** Linux (X11 / Wayland через PipeWire), Windows (DXGI/GDI), macOS (CoreGraphics), Android/iOS (каркас)
- **Репозиторий:** [github.com/opacusio](https://github.com/opacusio)

---

## Зачем OpacusR

Коммерческие системы удалённого доступа проводят сессии через облако вендора. OpacusR устроен так, что **signaling- и relay-серверы — ваши**: один небольшой бинарник (или два Docker-контейнера), WebRTC data channels для прямого трафика peer-to-peer и зашифрованный TCP-relay как автоматический запасной вариант, когда прямое соединение невозможно.

### Возможности (MVP, реализовано)

| Функция | Состояние |
| --- | --- |
| Трансляция экрана — H.264 (Cisco OpenH264, настройки под экран) с фолбэком на JPEG, opt-in AV1 (rav1e/rav1d, `codec = "av1"` — на 26-70 % меньше байт на экранном контенте, но кодирование в ~10 раз медленнее; см. [docs/codecs.md](docs/codecs.md)); настройка качества / масштаба / fps | ✅ |
| **Адаптивное качество** — тир-контроллер по RTT/FPS: быстрое снижение, осторожное повышение, ручные настройки в приоритете; именованные пресеты (Авто / Лучшее / Баланс / Экономно / Текст) возвращают управление, не убивая контроллер до конца сессии | ✅ |
| **Панель статистики сессии** — уровень адаптива, приём-vs-цель fps, битрейт, RTT, время кодирования/захвата на хосте (EWMA, отчёты раз в 5 с), счётчик потерянных кадров (гэпы seq) | ✅ |
| **LAN-обнаружение (mDNS)** — хосты анонсируют `_opacusr._tcp.local.`; на вкладке подключения появляется список — ни URL сервера, ни ID вводить не нужно | ✅ |
| **Мульти-монитор** — список мониторов и переключение на лету (X11 RandR, GDI, DXGI) | ✅ |
| **Синхронизация буфера обмена** — в обе стороны с защитой от эха | ✅ |
| **View-only режим + ACL** — полный доступ / только просмотр / отказ — на сессию и на зрителя, с криптографическими отпечатками устройств (протокол v13) | ✅ |
| **Аудио** — Windows: системный звук (WASAPI loopback); Linux/macOS: микрофон; Opus 48 кГц моно ~32 кбит/с | ✅ |
| Управление мышью и клавиатурой | ✅ |
| Передача файлов (чанками, с докачкой, проверка SHA-256) | ✅ |
| **Удалённая печать (протокол v12)** — спул-каталог хоста → локальный принтер вьюера, с явным подтверждением каждого задания (SHA-256, лимит 100 МиБ); перплатформенный виртуальный принтер (`opacusr-agent printer install`) кормит спул прямо из диалога печати любого приложения | ✅ |
| Чат | ✅ |
| Интерактивный терминал (PTY: ConPTY / openpty) | ✅ |
| Unattended-доступ (пароль, challenge-response) | ✅ |
| Пароль в OS-keychain (Windows Credential Manager / macOS Keychain / Linux Secret Service), фолбэк на файл 0600 | ✅ |
| WebRTC-транспорт (webrtc-rs, DTLS-каналы) | ✅ |
| TCP-relay fallback + прямой TCP в LAN | ✅ |
| Сквозное шифрование на любом транспорте (ChaCha20-Poly1305) | ✅ |
| Самохостинговый сервер signaling + relay | ✅ |
| Docker Compose (signaling + coturn) | ✅ |
| Пакеты: deb (agent + viewer, systemd unit, .desktop) · MSI (WiX) · release-CI | ✅ |
| Захват: DXGI Desktop Duplication (Windows), X11 (Linux), Wayland через PipeWire-портал (в стандартной сборке) | ✅ |

## Быстрый старт

### 1. Запустите сервер (самохостинг)

```bash
# из исходников
cargo run --release -p opacusr-server
# signaling : ws://0.0.0.0:8080/signal
# health    : http://0.0.0.0:8080/health
# metrics   : http://0.0.0.0:8080/metrics (формат Prometheus)
# tcp relay : 0.0.0.0:8081

# или через Docker (сервер + coturn STUN/TURN)
cd docker
sed -i "s/CHANGE_ME_opacusr_turn_secret/$(openssl rand -hex 32)/" turnserver.conf
docker compose up -d
```

**Кластер из нескольких узлов** (вместо одной машины): узлы делят общий
справочник пиров и маршрутизируют сигналинг друг другу через mesh-связи —
зритель, подключенный к узлу A, достаёт хост, зарегистрированный на узле
B, и каждый узел несёт свой TCP-релей (тикет действителен только на
выпустившем его узле, поэтому оба пира подключаются к узлу хоста). По
умолчанию справочник в памяти и обслуживает один узел; общая
маршрутизация требует Redis и стабильной идентичности на каждом узле:

```bash
export OPACUSR_NODE_SECRET=$(openssl rand -hex 32)   # одно значение на развёртывание
export OPACUSR_REDIS_URL=redis://redis-host:6379     # общий справочник (сборка с --features store-redis)
export OPACUSR_NODE_ID=eu-1                          # стабильный id узла
export OPACUSR_REGION=eu-central                     # виден на GET /nodes
export OPACUSR_PUBLIC_URL=ws://eu-1.example.org:8080 # адрес для mesh-связей других узлов
export OPACUSR_PUBLIC_RELAY=eu-1.example.org:8081    # рекламируемый адрес релея внутри тикетов
export OPACUSR_NODES=ws://us-1.example.org:8080      # опционально: URL пиров для probe до обнаружения
```

Без переменных ничего не меняется — сервер остаётся обычным одиночным
узлом. `GET /nodes` показывает живой кластер (id, регионы, mesh-URL,
адреса релеев) для geo-DNS/балансировщиков; метрики
`opacusr_node_forwards_total`, `opacusr_node_forward_errors_total` и
`opacusr_node_links` наблюдают mesh. Модель маршрутизации —
[architecture.md](docs/architecture.md) §5.1.

**TLS везде** (встроенный `wss://`): сервер терминирует TLS сам — парой
своих сертификатов или автоматическим выпуском Let's Encrypt (HTTP-01,
challenge-порт 80 по умолчанию):

```bash
opacusr-server --acme-domain wss.example.org --acme-contact admin@example.org
# signaling : wss://0.0.0.0:8080/signal   (TLS терминируется в процессе)
# health    : https://0.0.0.0:8080/health
# tcp relay : 0.0.0.0:8081                (plain: payload шифруется E2E)
# acme      : кэш ./acme, обновление подменяет сертификат без разрыва соединений
```

или `--tls-cert/--tls-key` (env `OPACUSR_TLS_CERT`/`OPACUSR_TLS_KEY` — тот
же набор читает embedded-listener агента), или одна команда Caddy перед
сервером (`caddy reverse-proxy --from wss.example.org --to 127.0.0.1:8080`).
Пробный выпуск — сначала с `--acme-staging`. Подробности —
[serverless.md](docs/serverless.md) §8.

**Админ-панель** (`GET /admin`): самодостаточная страница оператора — пиры
онлайн (id, имя, платформа, агент/зритель, свежесть heartbeat, возраст
подключения), живые релейные каналы со скоростями по направлениям,
ожидающие тикеты и счётчики Prometheus карточками, обновление раз в 2 с.
Содержимое сессий остаётся невидимым (оно шифруется E2E и через сервер не
проходит). Снимок открыт, как `/metrics`, пока не задан
`export OPACUSR_ADMIN_TOKEN=$(openssl rand -hex 16)` — тогда страница один
раз спросит токен (хранит в браузере) и шлёт его bearer-заголовком.
Embedded-listener агента обслуживает ту же панель и читает ту же
переменную. Подробности — [serverless.md](docs/serverless.md) §9.

### 2. Сторона хоста (управляемая машина)

```bash
cargo run --release -p opacusr-agent -- run --server ws://your-server:8080/signal

# unattended-доступ
opacusr-agent passwd            # задать пароль
opacusr-agent id                # показать ID этого хоста
opacusr-agent config            # путь к конфигу и сводка

# виртуальный принтер, кормящий спул печати (Windows: elevated-запрос;
# Linux/macOS: под sudo)
opacusr-agent printer install   # принтер "OpacusR-Print" → спул-каталог
opacusr-agent printer status
```

Настройки лежат в `~/.config/opacusr/agent.toml` (Linux), `%APPDATA%\opacusr\agent.toml` (Windows), `~/Library/Application Support/opacusr/agent.toml` (macOS). Ключевые поля: `server_url`, `name`, `password` / `password_in_keychain`, `fps`, `jpeg_quality`, `scale_percent`, `auto_accept_files`, `download_dir`, `lan_port`, `allow_lan` (прямые `ip:port`-сессии на `lan_port` + анонс их через mDNS-запись `lan`; по умолчанию выключено; сессии всё равно требуют пароль), `ice_urls` (STUN/TURN), `proxy` (исходящий прокси для интернет-путей — signaling-WebSocket и TCP-релей: `socks5://[user:pass@]host:port` (порт по умолчанию 1080) или `http://[user:pass@]host:port` (порт обязателен); пусто = напрямую; LAN/прямые соединения идут мимо прокси, WebRTC ICE/UDP через TCP-прокси не проходит — за строгими файрволами лестница транспорта приходит к релейному TCP-пути), `codec` (`auto` | `h264` | `jpeg` | `av1`), `clipboard_sync`, `adaptive_quality`, `incremental_encode` (H.264 incremental/region encode, протокол v11: пока экран пиксельно не меняется, хост не отправляет ничего, малые изменения уходят dirty-region-патчами, которые зритель вписывает в свою картинку — включено по умолчанию), `region_max_percent` (максимальная доля кадра, которую может занимать патч до отката к полному кадру; по умолчанию 25), `audio`, `audio_device` (подстрока имени входного устройства; пусто = системный звук на Linux — монитор дефолтного выхода — и loopback дефолтного выхода на Windows), `capture` (`auto` | `gdi` | `dxgi`, Windows), `default_permission` (`full` | `view-only` | `deny`), `acl_rules` (переопределения по зрителям: `peer` матчит самоотчётное имя до handshake; `peer_fingerprint` матчит challenge-подписанный Ed25519-ключ устройства зрителя — нижний hex SHA-256 публичного ключа, применяется после handshake: `deny` обрывает уже аутентифицированную сессию, `view-only` переводит её в режим просмотра; именное правило не может расширить право, суженное fingerprint-правилом; отпечаток зрителя пишется в лог хоста на каждой сессии), `privacy_mode` (режим приватности: на время сессии зритель получает отдельный виртуальный дисплей — Xvfb на Linux, виртуальный монитор opacusr IddCx на Windows (`driver/iddcx/`, выбирается автоматически по бренду адаптера), `privacy_display = auto | off | xvfb:ШxВ`, отдельный рабочий стол, который физические экраны хоста никогда не показывают; если виртуальный дисплей недоступен — физические дисплеи гасятся: сосед видит тёмный монитор, а зритель продолжает работать; Windows `SC_MONITORPOWER` / X11 `xset dpms force off` / macOS `pmset displaysleepnow`; захват продолжается, fail-open), блокировка подбора пароля: `auth_max_attempts` / `auth_window_secs` / `auth_lockout_secs` (по умолчанию 5 / 300 / 60; `0` — отключить), `turn_api` (получение временных TURN-кредов с `GET /turn` сервера; включено по умолчанию), `mdns_advertise` (анонсирование signaling-эндпоинта по mDNS, чтобы зрители в этой сети находили хост без ввода URL; включено по умолчанию, `--no-mdns` отключает).

### 3. Сторона зрителя (кто управляет)

```bash
cargo run --release -p opacusr-app
```

В GUI: введите URL signaling-сервера, подключитесь, выберите хост из списка (или введите его ID), введите пароль доступа — откроется удалённый рабочий стол. В окне сессии есть видеопоток, чат, панели передачи файлов и терминала.

### Установка (пакеты)

**Скачивание:** [последний релиз](https://github.com/opacusio/opacusr/releases/latest) — `.deb` для Debian/Ubuntu, `.msi` / `.zip` для Windows, `.tar.gz` для macOS и портативного Linux. У каждого файла есть SHA-256 контрольная сумма в `SHA256SUMS` (проверка: `sha256sum -c SHA256SUMS`).

| Платформа | Пакет | Примечания |
| --- | --- | --- |
| Debian/Ubuntu | `opacusr-app_*.deb`, `opacusr-agent_*.deb` | у зрителя — `.desktop` и иконка; у агента — systemd **user**-юнит (`systemctl --user enable --now opacusr-agent`) |
| Windows | `opacusr-*-x64.msi` | ставит viewer + agent + server в `Program Files\OpacusR\bin`, ярлык в меню Пуск, иконка вшита в exe |
| macOS / portable | `.tar.gz` из релизов | распаковать и запустить |
| Android (зритель) | `opacusr-*-android-arm64.apk` | arm64-v8a (Android 7+): скачайте APK, разрешите «установку из неизвестных источников» и откройте файл. Телефон работает зрителем: тот же интерфейс, подключение по ID или `ip:port` |

Артефакты собираются автоматически на каждый тег `v*` ([.github/workflows/release.yml](.github/workflows/release.yml): Linux deb + tar.gz, Windows MSI + zip, macOS tar.gz, Android APK). Локально: `cargo deb -p opacusr-app -p opacusr-agent` (нужен `cargo install cargo-deb`); MSI — см. шапку `wix/main.wxs`; APK — `cargo install cargo-apk` и `cargo apk build -p opacusr-android --release` (нужен Android SDK + NDK).

#### Windows: агент как служба

Чтобы unattended-доступ переживал перезагрузки, зарегистрируйте встроенную службу Windows из консоли с правами администратора:

```bat
opacusr-agent passwd              :: сначала задайте unattended-пароль
opacusr-agent service install     :: регистрирует OpacusRAgent (автозапуск)
sc start OpacusRAgent
```

Служба — это тонкий супервизор в сессии 0: когда в консоли есть залогиненный пользователь, он запускает обычный `opacusr-agent` **внутри этой сессии** (с токеном, окружением и кейчейном пользователя — конфиг и unattended-пароль остаются пользовательскими) и останавливает экземпляр при выходе из системы, смене сессии или остановке службы. Захват и ввод всегда живут в интерактивной сессии, а не в сессии 0. Прочие подкоманды: `service status`, `service uninstall`. Роль этой службы на Linux играет systemd user-юнит.

#### macOS: агент как launchd-агент

`opacusr-agent service install` регистрирует пользовательский **LaunchAgent** (`io.opacusr.agent`): старт при логине, launchd перезапускает агента при падении; `service status` / `service uninstall` управляют им:

```bash
opacusr-agent passwd              # сначала задайте unattended-пароль
opacusr-agent service install     # пишет ~/Library/LaunchAgents/io.opacusr.agent.plist и загружает его
opacusr-agent service status
```

Агент уже живёт в интерактивной GUI-сессии, поэтому захват и ввод работают напрямую — топология «супервизор + дочерний процесс», как в Windows, не нужна. Логи — в `~/Library/Logs/opacusr-agent.log`. При первом запуске macOS попросит разрешения **Запись экрана** и **Универсальный доступ** (Системные настройки → Конфиденциальность и безопасность) — выдайте их один раз для бинарника, дальше агент переживает перезагрузки.

#### Обновление

Оба бинарника при старте проверяют GitHub и показывают плашку (отключается `OPACUSR_NO_UPDATE_CHECK=1`). Само обновление — только по явному действию:

- **Зритель**: кнопка **Update now** на жёлтом баннере — приложение скачивает артефакт релиза под вашу платформу, сверяет SHA-256 с `SHA256SUMS` релиза, убирает работающий бинарник в сторону (`opacusr.opacusr-old` — предыдущая версия для отката) и просит перезапустить.
- **Агент**: `opacusr-agent update` (или `--yes` для скриптов) — тот же поток скачать/проверить/заменить.

Контрольная сумма приходит по HTTPS из того же канала релиза — она защищает от повреждённой загрузки, но не является кодовой подписью. Переносимые установки (tarball) обновляются на месте; для deb-установок используйте `apt`/`dpkg` (self-update отказывается работать с путями `/usr` и `/opt`); на Windows работающий exe переименовывается, а не удаляется.

#### Проверка загрузок (все ОС)

К каждому релизу прилагается `SHA256SUMS` — контрольная сумма для каждого файла. Проверьте загрузку, прежде что-либо запускать:

- Linux: `sha256sum -c SHA256SUMS` (в папке со скачанными файлами).
- macOS: `shasum -a 256 -c SHA256SUMS` (там же).
- Windows (PowerShell): `Get-FileHash -Algorithm SHA256 .\opacusr-<ver>-x64.msi` и сравните хеш со строкой в `SHA256SUMS`; либо `certutil -hashfile opacusr-<ver>-x64.msi SHA256` в cmd.

#### macOS: первый запуск (Gatekeeper)

Бинарники из релиза подписаны **ad-hoc**: перед упаковкой release-workflow
выполняет `codesign --force --sign -` для каждого Mach-O. Без Apple Developer ID
и без нотаризации (это AGPL-проект без платного сертификата подписи). Валидная
подпись — даже ad-hoc — на Apple Silicon обязательна: macOS на arm64 убивает
процесс, чей бинарник не подписан или изменён после подписи (например, strip).
Остаётся стандартная однократная проверка Gatekeeper при первом запуске
скачанного файла: «не удаётся открыть opacusr-agent, так как не удаётся
проверить разработчика». Любой из способов снимает блокировку:

```bash
xattr -cr opacusr-*-macos-aarch64/   # снять карантинную метку с распакованных файлов
```

- Правый клик по бинарнику → **Открыть** → ещё раз **Открыть** в диалоге
  (обход предлагается только при первом запуске).
- Или: Системные настройки → **Конфиденциальность и безопасность** →
  предупреждение о заблокированном файле → **Открыть в любом случае**.
- Или: выполнить команду `xattr -cr` выше — после этого бинарник запускается
  как обычный локально собранный.

Подпись едет внутри `.tar.gz`; предупреждение вызывает только карантинная
метка, которую ставит браузер при скачивании. `sha256sum -c SHA256SUMS`
работает как обычно.

#### Windows: первый запуск (SmartScreen)

MSI и zip не подписаны Authenticode (платный сертификат подписи отсутствует — это AGPL-проект), поэтому первый запуск установщика может вызвать SmartScreen: «Система Windows защитила ваш компьютер». Это ожидаемое поведение для любой неподписанной загрузки, а не признак проблемы. Чтобы продолжить: **Подробнее** → **Выполнить в любом случае**. Якоря доверия, по убыванию силы: сверить контрольную сумму `SHA256SUMS` (см. выше) или собрать из исходников — `cargo build --release`. После первого подтверждённого запуска Windows запоминает выбор для этого файла.

### Сборка

```bash
cargo build --release          # всё
cargo test  --workspace        # 40 тестов, включая полный E2E-цикл (уже с H.264)
```

Rust 1.75+ (edition 2021). Для сборки на Linux нужны клиентские библиотеки X11 (`libx11-dev`, `libxi-dev` на Debian/Ubuntu), `libasound2-dev` (аудио) и `libpipewire-0.3-dev` + `libspa-0.2-dev` (захват через PipeWire-портал для Wayland, входит в стандартный набор фич; в рантайме нужна только `libpipewire-0.3.so.0` — предустановлена на любом десктопном дистрибутиве). NASM опционален (ускоряет встроенный OpenH264). Захват на Windows — DXGI Desktop Duplication с фолбэком на GDI (`--capture gdi` — принудительно); macOS — core-graphics там, где доступно (см. [docs/platforms.md](docs/platforms.md)).

Опциональные сборки:

```bash
cargo build --release --no-default-features                 # без аудио (например, кросс-сборка windows-gnu)
cargo build --release -p opacusr-capture --no-default-features  # без захвата X11/PipeWire (stub-бэкенд)
```

## Архитектура за минуту

```
┌──────────┐  signaling (WS)  ┌────────────┐  signaling (WS)  ┌──────────┐
│  Viewer  │◄────────────────►│  opacusr-  │◄────────────────►│   Host   │
│  (GUI)   │                  │   server   │                  │  (agent) │
│          │   WebRTC data channels (предпочтительно, DTLS)  │          │
│          │◄═══════════════════════════════════════════════►│          │
│          │   TCP напрямую (LAN) или TCP relay :8081 (фолбэк)│         │
└──────────┘◄═══════════════════════════════════════════════►└──────────┘
```

- **Signaling** только знакомит участников: хосты делают `Register`, зрители — `RequestSession`, SDP/ICE обе стороны получают через сервер.
- **WebRTC** несёт два канала данных: `Control` (auth, ввод, чат, файлы, терминал) и `Media` (кадры видео), чтобы всплеск кадров не задерживал ввод.
- **TCP relay** — запасной вариант: тот же формат потока, мультиплексирование 16-байтными тикетами; сервер копирует байты в обе стороны, не читая их (они уже зашифрованы сквозным шифрованием).
- **Всё над транспортом зашифровано сквозным шифрованием**: Argon2id выводит PSK из пароля доступа, зритель доказывает знание пароля через HMAC-SHA256-ответ на challenge, HKDF выводит ключ сессии ChaCha20-Poly1305 со счётчиками nonce и защитой от повторов.

Подробности: [docs/architecture.md](docs/architecture.md) · формат потока: [docs/protocol.md](docs/protocol.md) · модель угроз: [docs/security.md](docs/security.md).

## Состав workspace

| Крейт | Назначение |
| --- | --- |
| `opacusr-proto` | Сообщения, framing, signaling-пакеты (bincode) |
| `opacusr-crypto` | Вывод PSK, challenge-response, сессионная криптография |
| `opacusr-transport` | Транспорты WebRTC / TCP / relay, чанкинг, защищённая сессия, движок передачи файлов, signaling-клиент |
| `opacusr-capture` | Захват экрана: X11 (RandR, мультимонитор), DXGI Desktop Duplication + GDI (Windows), PipeWire-портал (Wayland, дефолтная фича), тестовый источник |
| `opacusr-codec` | JPEG + H.264 (OpenH264) + AV1 (rav1e/rav1d) за трейтом `VideoEncoder/Decoder` |
| `opacusr-input` | Ввод (enigo), воркер буфера обмена, тестовые дубли |
| `opacusr-server` | axum WebSocket signaling + TCP relay hub |
| `opacusr-agent` | Хост-демон: сессии, PTY, захват аудио, адаптивное качество, ACL, CLI |
| `opacusr-client` | Машина состояний сессии зрителя (кадры, ввод, аудио, буфер обмена) |
| `opacusr-app` | Десктопный GUI eframe/egui (зритель + панель хоста) |

## Заметки о безопасности (кратко)

- Пароль никогда не передаётся; хост проверяет HMAC-доказательство знания пароля для одноразового nonce.
- Ключи сессии уникальны для каждой сессии (сессионные соли); счётчики nonce защищают от повторов.
- Relay-сервер не видит открытый текст — он пересылает запечатанные кадры.
- Пароль unattended-доступа хранится в OS-keychain (Windows Credential Manager / macOS Keychain / Linux Secret Service); если keychain недоступен — в конфиге с правами `0600`.
- Конфиги с учётными данными записываются с правами `0600`.

Полная модель угроз и планы (TURN-учётные данные, rate limiting) — в [docs/security.md](docs/security.md).

## Документация

| Документ | Содержание |
| --- | --- |
| [docs/architecture.md](docs/architecture.md) | Крейты, потоки данных, транспорты, модель потоков |
| [docs/protocol.md](docs/protocol.md) | Framing, signaling-рукопожатие, сессионное рукопожатие, справочник сообщений |
| [docs/security.md](docs/security.md) | Криптографическая схема, модель угроз, известные ограничения |
| [docs/serverless.md](docs/serverless.md) | Сеть без арендованных серверов: подключение и автоматический выбор пути |
| [docs/platforms.md](docs/platforms.md) | Статус захвата/ввода по платформам, заметки о сборке |
| [docs/roadmap.md](docs/roadmap.md) | Планы: VP9/AV1, маршрутизация аудио, мобильный UI… |
| [docs/comparison.md](docs/comparison.md) | Сравнение с TeamViewer / AnyDesk: пробелы и приоритеты улучшений |

## Участие в разработке

PR приветствуются: [github.com/opacusio/opacusr](https://github.com/opacusio/opacusr). Перед отправкой выполните `cargo fmt` и `cargo clippy --workspace`; CI проверяет их и тесты на Linux, Windows и macOS.

## Лицензия

AGPL-3.0 — см. [LICENSE](LICENSE). Отправляя изменения, вы соглашаетесь лицензировать их на тех же условиях.
