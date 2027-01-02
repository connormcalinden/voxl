# voxl for Linux

A native Linux client for voxl. Each machine gets a tab, and you can give any one of
them a full-screen window of its own. The app uses Rust, GTK 4 and libadwaita, decodes
H.264 with FFmpeg and plays and records sound through PipeWire. It speaks the same
WebSocket protocol as the browser client.

## Install on CachyOS x86-64

Download `voxl-client-cachyos-x86_64.tar.gz`, `SHA256SUMS` and `SHA256SUMS.sig` from the
[Linux viewer release](https://github.com/connormcalinden/voxl/releases/tag/linux-client-v0.1.1).
In a new directory containing all three files, run the following as your desktop user.

```sh
cat >viewer.pub <<'EOF'
-----BEGIN PUBLIC KEY-----
MCowBQYDK2VwAyEANZ9VdWoENdV3rH+rEOQNvz0KNGWeaj1RBRdgEytfkSM=
-----END PUBLIC KEY-----
EOF
openssl pkeyutl -verify -pubin -inkey viewer.pub -rawin -in SHA256SUMS -sigfile SHA256SUMS.sig &&
sha256sum -c SHA256SUMS &&
tar -xzf voxl-client-cachyos-x86_64.tar.gz &&
cd voxl-client &&
./voxl-client --version &&
./install.sh --auto-update
```

Open **voxl** from the applications menu. Add a machine using the address and
password you use in the browser. The app starts on the machine overview.
Closing the last tab returns there. To restore open tabs at launch, turn on
**Reopen Tabs at Start** in the menu.

The download uses CachyOS system libraries including FFmpeg 9, GTK 4,
libadwaita, PipeWire and Opus. If a required library is missing or you use
another distribution, build from source below.

## Software updates

On CachyOS x86-64, `./install.sh --auto-update` enables a systemd user timer.
It needs Python 3.10+, OpenSSL 3 and the default `~/.local` installation.
To keep a new install manual, use `./install.sh`. You can change the schedule
setting or choose **Update Now** in **Software Updates…**. If you have 0.1.0,
install this package once to get the updater.

Every three hours the timer checks this fork for stable `linux-client-vX.Y.Z`
releases, even when the viewer is closed. A missed check runs at the next login.
The updater verifies GitHub digests, the Ed25519 signature and signed checksum,
then checks that the executable reports the expected version. It replaces just
the viewer executable. Quit and reopen voxl to use it. Existing sessions keep
running, and the host has its own update schedule.

```sh
~/.local/bin/voxl-client-update status
~/.local/bin/voxl-client-update check     # report availability
~/.local/bin/voxl-client-update apply     # check and install
~/.local/bin/voxl-client-update disable   # use enable to resume
~/.local/bin/voxl-client-update rollback  # restore the previous automatic install
journalctl --user -u voxl-client-update.service
```

Rollback skips the rejected version until a newer release arrives. You can
reinstall a package manually to restore that version or refresh the helper,
icons and launcher. Other distributions and custom prefixes use manual updates.

## Building

The client needs GTK 4.14 and libadwaita 1.5 or later. The Rust bindings require
Rust 1.92 or later. On Arch or CachyOS, install the build tools and libraries with

```sh
sudo pacman -S --needed base-devel rustup clang gtk4 libadwaita ffmpeg opus \
    libpipewire wayland libglvnd
```

On Ubuntu 24.04, use

```sh
sudo apt install build-essential pkg-config rustup clang libclang-dev libgtk-4-dev \
    libadwaita-1-dev libavcodec-dev libavutil-dev libswscale-dev libopus-dev libpipewire-0.3-dev \
    libwayland-dev libegl-dev
```

If you already have a recent Rust toolchain, leave `rustup` out of the package list
and skip the first command below. From `clients/linux`, run

```sh
rustup default stable
./build.sh                        # target/release/voxl-client and dist/voxl-client.tar.gz
./install.sh                      # just for this user
~/.local/bin/voxl-client          # or open voxl from the applications menu
cargo test                        # both crates
cargo test -p voxl-client-core    # just the tests that need no desktop libraries
```

`dist/voxl-client/` also works on its own. Unpack the archive on a computer with the
same architecture and compatible system libraries, then run `./install.sh` inside
the unpacked folder. It needs neither Rust nor the checkout. Build on the system
you'll run it on if the two have different versions of FFmpeg or GTK.

Run the installer again to upgrade. A running copy keeps working until you quit it.
`./install.sh --uninstall` removes the program, launcher, icons, app metadata,
viewer timer, updater and its backup.
Your machines, settings and passwords stay put. Both commands accept `PREFIX`
(default `~/.local`). The server's `voxl` command, service and settings are separate.

### Publishing a viewer release

Bump the workspace version and lockfile, then run `./build.sh --sign` on
CachyOS x86-64. Keep the release key in `~/.config/voxl-signing/linux-client.pem`
outside the checkout. The build verifies the signature with the public key in the
updater. Publish the three named files from `dist/` together under the printed
tag. Use `--latest=false` so the host updater still sees the desktop release.
Run `python3 -B tests/client_update.py` for offline update tests. To exercise
the menu, run `./test-desktop.sh tests/update_dialog.sh <test-binary>` with
the voxl-client test executable from `cargo test --no-run`.

## Layout

| Path | |
| --- | --- |
| `app/src/ui` | windows, tabs, switcher, machine editor, overview and file panel |
| `app/src/video` | H.264 decoder and desktop view |
| `app/src` | sessions, input, clipboard, sound, microphone, transfers, tray and passwords |
| `core/src` | protocol, connections, certificates, files and saved machines, without GTK |
| `data/app` | desktop launcher, AppStream metadata and icons |

## Shortcuts

When a machine has the keyboard, voxl keeps these shortcuts. Press **Ctrl+Alt**
with the key in the first column.

| Key | |
| --- | --- |
| 1–9 | Go to a tab |
| Left / Right | Previous / next tab |
| T | Add a machine |
| K | Open the switcher |
| O | Show all machines |
| L | Show files |
| M | Turn the microphone on or off |
| C | Turn the camera on or off |
| S | Open Session Settings |
| U | Sharpen upscaled video |
| F | Toggle full screen |
| Return | Move the machine to a window of its own, or back |
| W | Close the tab |
| Escape | Release the keyboard, or take it again |
| Q | Quit voxl |

## Behaviour worth knowing

- Open **Add Machine** and enter the server's address. If you leave out the scheme,
  voxl checks for HTTPS. It asks before sending a password over plain HTTP to another
  computer or trusting a self-signed certificate. If the certificate changes, it asks again.
- Machines and settings live in `$XDG_CONFIG_HOME/voxl-client` (normally
  `~/.config/voxl-client`). Passwords go to the desktop's Secret Service, such as
  KWallet or GNOME Keyring. The keyring needs to be available to read a saved password.
- An open tab stays connected when you switch away. Its video and sound pause.
  **Show All Machines** uses the open connections for previews. It leaves closed
  machines alone until you choose one. You can also open it from the launcher's
  menu or with `voxl-client --show-all`. Use the arrows and Return to choose a
  machine, or Escape to go back.
- Closing a machine's own window puts it back among the tabs without reconnecting.
  In full screen, rest the pointer at the top edge to bring back the title bar.
  If the tray icon is active, closing the main window leaves the connections open.
  Use **Ctrl+Alt+Q** to quit.
- On Wayland, voxl asks the compositor to send even Alt+Tab and Super to the machine.
  Use **Ctrl+Alt+Escape** to get this computer's shortcuts back. On a remote Mac,
  Super is Command, Alt is Option and Ctrl is Control.
- **Ctrl+V** pastes text or an image from this computer. Use **Ctrl+Shift+V** for
  a Linux terminal. Dropping files or folders on the picture sends them to the
  machine. **Show Files** opens its upload folder.
- Only one machine can use this computer's microphone at a time. The server needs
  `--microphone-enabled`. The microphone stays on across tab changes and turns off
  on disconnect. Turn it on again after reconnecting. Use headphones for calls
  because there is no echo cancellation.

## Reading the connection statistics

Press **Ctrl+Alt+S** and choose **Connection**. The three graphs show the last
30 seconds. Use the overlay to watch key readings while you work.

- **Frames drawn** counts fresh video frames drawn by the app. Compare it
  with the decoded rate, the requested limit and the local screen refresh rate.
  A still desktop can send few or no frames. If motion looks uneven, check
  whether the decoder queue or skipped updates are increasing.
- **Skipped stripe updates** counts individual parts of a frame. The decoder
  can discard updates during recovery. The display can replace an update with
  a newer one before drawing it. Neither count measures network packet loss.
- **RTT jitter** is the mean absolute change between successive round trips.
  The worst reading is the longest round trip in the same 30-second window.
  The delay table uses the last 10 seconds and estimates network time.
- **Video received** counts H.264 video packets, including Voxl packet headers.
  Peak bitrate is the busiest full second of the current connection. Audio,
  file transfers and transport overhead are excluded. Reconnecting resets
  the video counters and graphs. The disconnect count lasts for the tab.
