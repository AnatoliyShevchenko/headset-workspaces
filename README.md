# headset-workspaces

Мониторы Hyprland в Meta Quest 3. Сервер создаёт на компьютере виртуальные
мониторы (до трёх), на них живут обычные воркспейсы Hyprland; шлем
показывает их на изогнутой дуге вокруг тебя — в смешанной реальности или в
тёмной пустоте. Физические мониторы на это время гаснут и потом
возвращаются со своими воркспейсами.

- видео HEVC через VA-API, 1080p/1440p, до 60 fps, по Wi-Fi почти без задержки;
- звук компа в шлеме и микрофон шлема как микрофон компа (PipeWire);
- ввод из шлема: луч контроллера — мышь, Gboard (или другая клавиатура
  Quest) — клавиатура компа, в том числе голосовой ввод; клавиатура сама
  открывается, когда фокус в текстовом поле;
- вне дома — через Tailscale: битрейт подстраивается под канал, на плохом
  канале — экономный режим;
- панель управления в шлеме: сервер и маршрут, мониторы и их режимы,
  размер, расстояние, изгиб, звук.

Подробности устройства и история решений — в
[`headset-workspaces-tz.md`](headset-workspaces-tz.md).

## Что нужно

- Arch Linux (или похожий) с **Hyprland 0.57+** (конфиг на Lua: сервер
  управляет мониторами через `hyprctl eval`).
- Видеокарта с **VA-API кодированием HEVC**: AMD или Intel (Mesa).
  NVIDIA пока не поддерживается.
- PipeWire с `pipewire-pulse` — для звука и микрофона.
- **Meta Quest 3 / 3S** в режиме разработчика.
- Шлем и компьютер в одной сети (или в одной сети Tailscale).

## Сервер

```sh
git clone https://github.com/AnatoliyShevchenko/headset-workspaces
cd headset-workspaces/packaging/arch
makepkg -si
systemctl --user enable --now headset-workspaces
```

PKGBUILD собирает ветку `main` с GitHub (не твою локальную копию).

Служба стартует вместе с сеансом пользователя, сама дожидается Hyprland и
находит его (даже если ей достались переменные окружения от прошлого
сеанса); если Hyprland перезапустился, служба перезапускается за ним.
Логи: `journalctl --user -u headset-workspaces -f`.

Открой порт **47800/udp** для домашней сети (и для Tailscale, если нужен),
например с ufw:

```sh
sudo ufw allow from 192.168.1.0/24 to any port 47800 proto udp
sudo ufw allow in on tailscale0 to any port 47800 proto udp
```

Токен для шлема и отпечаток сертификата сервера:

```sh
headset-workspaces-server token
```

Свои параметры (`--bitrate 30000`, `--mode 2560x1440@60`,
`--keep-physical` — не гасить физические мониторы, …):

```sh
systemctl --user edit headset-workspaces
```
```ini
[Service]
ExecStart=
ExecStart=/usr/bin/headset-workspaces-server serve --bitrate 30000
```

Остановка (`systemctl --user stop headset-workspaces` или Ctrl-C при
ручном запуске) возвращает физические мониторы, звук и микрофон.

## Шлем

1. Включи режим разработчика на Quest (приложение Meta Horizon на
   телефоне → устройство → режим разработчика).
2. Скачай `headset-workspaces-quest.apk` из
   [релизов](https://github.com/AnatoliyShevchenko/headset-workspaces/releases)
   и поставь: `adb install headset-workspaces-quest.apk`.
3. Положи в шлем конфиг с адресом сервера и токеном:

   ```sh
   cat > config <<EOF
   server.desktop=192.168.1.10, 100.64.0.10   # LAN, потом Tailscale
   token.desktop=<вывод headset-workspaces-server token>
   EOF
   adb push config /sdcard/Android/data/dev.headsetworkspaces.quest/files/config
   ```

   Серверов может быть несколько (`server.laptop=…`, `token.laptop=…`) —
   переключаются на панели. Прочие ключи (`filter`, `width`, `distance`,
   `curve`, `economy`, …) описаны в `crates/quest/src/config.rs`.
4. Запусти **headset-workspaces** в библиотеке (Неизвестные источники).
   При первом подключении шлем запоминает сертификат сервера; если
   сертификат сменится, шлем не подключится, пока не нажмёшь «Доверять
   новому» на панели.

## Управление в шлеме

| Что | Как |
|---|---|
| Панель управления | луч любого контроллера + курок; тык по строке статуса — свернуть в полосу, по полосе — развернуть; ≡ на левом контроллере |
| Мышь | палец на курке — луч ведёт курсор по монитору; курок — левая кнопка, grip + курок — правая, стик вверх/вниз — прокрутка |
| Клавиатура | кнопка «Клавиатура» на панели или сама, когда фокус в текстовом поле |
| Режим монитора | grip + A / grip + B (правый) или на панели |
| Добавить / убрать монитор | grip + X / grip + удерживать Y (левый) или на панели |
| Центрировать | нажать правый стик |
| Смешанная реальность | grip + правый стик или на панели |

## Сборка APK самому

Нужны Android SDK (build-tools, platform), NDK, `cargo-ndk`, цель Rust
`aarch64-linux-android` и JDK:

```sh
rustup target add aarch64-linux-android
cargo install cargo-ndk
crates/quest/build-apk.sh --install   # adb install; конфиг шлема сохраняется
```

## Отладка без шлема

`headset-workspaces-desktop` — тот же клиент для другого ПК, показывает
VR-1 через mpv:

```sh
HW_TOKEN=… headset-workspaces-desktop 192.168.1.10 \
  | mpv --profile=low-latency --untimed --demuxer-lavf-format=hevc -
```

## Лицензия

На выбор: [MIT](LICENSE-MIT) или [Apache-2.0](LICENSE-APACHE).
