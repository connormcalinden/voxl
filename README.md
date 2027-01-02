# voxl

[![crates.io](https://img.shields.io/crates/v/voxl-server.svg)](https://crates.io/crates/voxl-server)

<p>
 <a href="https://www.star-history.com/tembo/voxl">
  <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/badge?repo=tembo/voxl&type=trending&theme=dark" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/badge?repo=tembo/voxl&type=trending" />
   <img alt="GitHub Trending Repository of the Day" src="https://api.star-history.com/badge?repo=tembo/voxl&type=trending" />
  </picture>
 </a>
</p>

Low-latency desktop streaming for the browser, written in Rust. voxl streams an X11
display, a Mac's screen or a Windows desktop as H.264 over a WebSocket to a small web
client that decodes with WebCodecs, with input, clipboard, audio, microphone, file and
folder transfer and dynamic resolution. Where the browser can reach the host directly,
video and sound can use QUIC instead, which copes better with lost packets.

## Native Linux viewer

[Download the CachyOS x86-64 viewer](https://github.com/connormcalinden/voxl/releases/tag/linux-client-v0.1.1)
to connect to your Voxl hosts in tabs. The [Linux client guide](clients/linux/README.md)
covers installation, automatic updates, shortcuts, statistics and building for other distributions.
The [desktop host packages](https://github.com/connormcalinden/voxl/releases/latest)
are separate and let you share a computer.

## Quick start

```sh
cargo install voxl-server   # needs x264, libyuv, Opus, PulseAudio and esbuild (see Usage)
DISPLAY=:1 voxl             # streams display :1 and prints a link that signs you in
```

With Nix on x86_64 Linux, `DISPLAY=:1 nix run github:tembo/voxl` builds and runs it in
one step (see [Usage](#usage)).

Open the link it prints. On a Mac or a Windows PC, `voxl` streams that machine's own
screen instead; see [macOS](#macos) and [Windows](#windows).

## Benchmarks

https://github.com/user-attachments/assets/acdf3f31-64fc-4acf-b5c5-ff173d7100a8

In every test below voxl averages 60 FPS with a median latency of 13–98 ms; noVNC
averages under 8 FPS.

A 16 vCPU AMD EPYC 9334 VM (no GPU), 2560x1600 Xvfb desktop, same workloads, each
stream decoded by a native client that reads a pixel marker drawn into the content.
Cells are FPS (worst second), then latency p50/p99 from the content being drawn to the
frame being decoded. voxl's column is its best of three runs of each test, and its
numbers (the column and the CPU row) come from a later session than the other
servers', on the same kind of VM, with x264 built with [`patches/x264`](patches/x264).
To reproduce, see [`bench/`](bench/README.md).

| Test                           | voxl                       | [selkies](https://github.com/selkies-project/selkies) | [KasmVNC](https://github.com/kasmtech/KasmVNC) | [Neko](https://github.com/m1k1o/neko) | [Neko, tuned](https://github.com/m1k1o/neko) | [Sunshine](https://github.com/LizardByte/Sunshine) | [Sunshine, tuned](https://github.com/LizardByte/Sunshine) | [noVNC](https://github.com/novnc/noVNC) | [Daytona](https://www.daytona.io) |
| ------------------------------ | -------------------------- | ----------------------------------------------------- | ---------------------------------------------- | ------------------------------------- | -------------------------------------------- | -------------------------------------------------- | --------------------------------------------------------- | --------------------------------------- | --------------------------------- |
| Chromium scroll, LAN           | **60.0 (58.1), 37/50 ms**  | 56.8 (54.0), 85/106 ms                                | 51.7 (39.5), 99/135 ms                         | 25.0 (23.7), 156/217 ms               | 53.9 (49.9), 128/155 ms                      | 28.3 (23.5), 88/115 ms                             | 48.5 (44.0), 94/117 ms                                    | 6.7 (6.3), 198/301 ms                   | 5.2 (2.5), 306/713 ms             |
| Scroll, 10 Mbps / 40 ms RTT    | **60.1 (59.6), 80/90 ms**  | 55.6 (47.7), 152/261 ms                               | 8.3 (7.4), 229/249 ms                          | 24.6 (14.9), 221/737 ms               | 46.3 (40.3), 606/831 ms                      | 27.9 (25.3), 160/179 ms                            | 51.3 (47.5), 147/162 ms                                   | 2.6 (2.4), 426/678 ms                   | 1.9 (1.6), 617/798 ms             |
| Scroll, 5 Mbps / 60 ms RTT     | **60.0 (59.2), 98/115 ms** | 27.9 (19.6), 2.7/3.7 s                                | 4.9 (3.6), 306/415 ms                          | 21.7 (3.8), 1.2/3.6 s                 | stalls                                       | 29.6 (21.9), 178/207 ms                            | 44.5 (35.2), 164/191 ms                                   | 1.6 (1.4), 637/937 ms                   | 1.1 (0.9), 1.1/1.2 s              |
| 1080p animation, LAN           | **60.0 (59.8), 13/18 ms**  | 58.7 (55.9), 31/48 ms                                 | 56.7 (51.6), 51/82 ms                          | 24.8 (23.6), 122/202 ms               | 55.6 (50.0), 54/82 ms                        | 27.1 (22.7), 69/91 ms                              | 45.6 (40.3), 42/57 ms                                     | 7.7 (7.2), 149/210 ms                   | 10.5 (8.8), 138/209 ms            |
| Animation, 10 Mbps / 40 ms RTT | **60.0 (58.1), 45/72 ms**  | 39.3 (31.8), 2.3/3.1 s                                | 52.9 (49.2), 76/115 ms                         | 25.1 (9.1), 295/962 ms                | 33.3 (25.4), 4.0/7.1 s                       | 29.7 (26.0), 108/125 ms                            | 51.1 (44.6), 86/107 ms                                    | 5.8 (5.2), 160/226 ms                   | 7.4 (7.0), 154/213 ms             |
| Animation, 5 Mbps / 60 ms RTT  | **60.0 (59.4), 60/84 ms**  | 18.4 (15.3), 2.2/4.3 s                                | 34.1 (26.4), 104/156 ms                        | 15.2 (8.6), 5.0/9.4 s                 | stalls                                       | 34.7 (25.4), 123/143 ms                            | 45.5 (40.9), 114/131 ms                                   | 5.1 (4.7), 174/240 ms                   | 5.8 (4.4), 189/252 ms             |
| Full-screen animation, LAN     | **60.0 (59.4), 16/23 ms**  | 54.8 (49.8), 54/79 ms                                 | 34.2 (32.5), 83/102 ms                         | 22.7 (18.0), 2.9/3.3 s                | 54.6 (49.7), 54/79 ms                        | 24.9 (21.7), 73/98 ms                              | 47.4 (43.4), 46/65 ms                                     | 5.9 (5.2), 184/279 ms                   | 9.1 (7.2), 154/247 ms             |

| Server CPU, X server + streamer (cores)                   | idle | 1080p animation  | scroll           | full screen      |
| --------------------------------------------------------- | ---- | ---------------- | ---------------- | ---------------- |
| voxl                                                      | 0.00 | 1.54             | 1.44             | 2.00             |
| [selkies](https://github.com/selkies-project/selkies)     | 1.29 | not measured     | 1.54             | 1.80             |
| [KasmVNC](https://github.com/kasmtech/KasmVNC)            | 0.00 | 1.97             | 2.07             | 1.82 (at 34 FPS) |
| [Neko](https://github.com/m1k1o/neko)                     | 1.63 | 2.50 (at 25 FPS) | 2.20 (at 25 FPS) | 2.46 (at 23 FPS) |
| [Neko](https://github.com/m1k1o/neko), tuned              | 1.90 | 2.28             | 2.30             | 2.52             |
| [Sunshine](https://github.com/LizardByte/Sunshine)        | 2.10 | 2.34 (at 27 FPS) | 2.24 (at 28 FPS) | 2.35 (at 25 FPS) |
| [Sunshine](https://github.com/LizardByte/Sunshine), tuned | 2.84 | 3.07 (at 46 FPS) | 3.14 (at 49 FPS) | 3.22 (at 47 FPS) |
| [noVNC](https://github.com/novnc/noVNC)                   | 0.01 | 0.55 (at 8 FPS)  | 0.58 (at 7 FPS)  | 0.64 (at 6 FPS)  |
| [Daytona](https://www.daytona.io) (1 CPU limit)           | 0.02 | 0.82 (at 10 FPS) | 0.53 (at 5 FPS)  | 0.81 (at 9 FPS)  |

- **selkies:** [selkies](https://github.com/selkies-project/selkies) with picom running.
- **KasmVNC:** 1.4.0 with a 60 FPS cap, JPEG/WebP quality 8–9 and video mode, no
  compositor.
- **Neko:** [m1k1o/neko](https://github.com/m1k1o/neko) 3.2 with its defaults (VP8, 25
  FPS). **Neko, tuned** captures at 60 FPS and encodes with x264 `ultrafast`/
  `zerolatency` at up to 30 Mbps, like voxl. Neither adapts its bitrate (Neko's
  estimator is off by default), so on slow links frames queue up; "stalls" means no
  frame arrived in 20 s.
- **Sunshine:** [Sunshine](https://github.com/LizardByte/Sunshine) 2025.628 streaming to
  Moonlight ([moonlight-embedded](https://github.com/moonlight-stream/moonlight-embedded)
  2.7, patched to hand frames to the benchmark client). Sunshine is built around GPU
  capture and encoding; without a GPU it falls back to copying the X11 screen and x264,
  so these numbers show it on a GPU-less VM like the other tests, not on the gaming PC
  it's made for. **Sunshine** runs its defaults (`superfast` on 2 threads) at Moonlight's
  default 40 Mbps; **Sunshine, tuned** uses `ultrafast` on 4 threads at 30 Mbps, like
  voxl (8 or 16 threads did no better). Neither reaches 60 FPS on this VM, and it keeps
  working while the screen is still (its idle CPU). Moonlight doesn't adapt its bitrate,
  so on slow links it's set to 80% of the link. Its CPU was measured in a later session,
  where voxl used 1.74, 1.65 and 1.99 cores on the same workloads.
- **noVNC:** x11vnc and noVNC as [E2B Desktop](https://github.com/e2b-dev/desktop)
  and Daytona ship them (`-forever -wait 50 -shared`, Tight encoding). x11vnc polls the
  screen, which caps it at 6–8 FPS.
- **Daytona:** a default sandbox (1 CPU, x11vnc and noVNC at 2560x1600) streamed
  through Daytona's signed preview proxy, about 12 ms away, which its latency includes.
  The workloads run inside the sandbox, sharing its CPU, and slow links are added on top
  of that internet path.
- **Links:** a bottleneck with a deep queue: a TCP proxy for the WebSocket servers, and
  `tc netem` for Neko's WebRTC media and Sunshine's video (UDP). None of them drop
  packets, where UDP with error correction would have the edge. voxl's numbers are for
  its WebSocket; its [QUIC connection](#lossy-connections-quic) came later and isn't in
  this table.

## Usage

Build (needs Rust, pkg-config, clang, x264, libyuv, libopus, libpulse and esbuild;
`nix-shell` provides them all):

```sh
nix-shell
cargo build --release
```

On Linux, `--no-default-features` leaves out PulseAudio, and with it desktop audio: a
voxl that can be linked statically (musl) and runs without PulseAudio's libraries.

On Linux, `--features camera` adds `--camera-enabled`: a viewer can turn on their webcam
in the page, and apps on the desktop (browsers, OBS) see it as a camera named "Voxl
Camera", through PipeWire. It builds with libpipewire and libopenh264 (`nix-shell --arg
withCamera true`) and needs a PipeWire session to run; without one, voxl says so once and
runs without the camera.

Browsers, Zoom and Discord open cameras through V4L2 unless told to use PipeWire. For
them, `--camera-device /dev/video10` (or `auto`) writes the camera to a
[v4l2loopback](https://github.com/v4l2loopback/v4l2loopback) device instead, which they
list as an ordinary webcam. To make it a normal webcam for every app, create the device
at boot:

```
# /etc/modprobe.d/v4l2loopback.conf
options v4l2loopback devices=1 video_nr=10 card_label="Voxl Camera" exclusive_caps=1
# /etc/modules-load.d/v4l2loopback.conf
v4l2loopback
```

Chromium skips devices that also offer output, hence `exclusive_caps=1`; voxl keeps the
device open while it runs so apps keep listing it. Apps that only read cameras through
PipeWire (the camera portal) don't see it then.

`nix-shell` and `default.nix` build x264 with the patches in
[`patches/x264`](patches/x264) ([`x264.nix`](x264.nix)), which skip the work x264 does
on macroblocks voxl's damage map marks unchanged: a frame where a small window changed
encodes in about 40% less time. They also share the work out better between threads. voxl
builds against a stock x264 too, without the savings.

Or install it from [crates.io](https://crates.io/crates/voxl-server) with the same
libraries on your system (the crate is `voxl-server`, the binary is `voxl`):

```sh
cargo install voxl-server
```

Or with Nix (flakes, x86_64 Linux), which builds `default.nix`, patched x264 included:

```sh
nix run github:tembo/voxl -- --port=6901   # build and run
nix profile install github:tembo/voxl      # or install it
nix build github:tembo/voxl#xvfb           # the patched Xvfb (see below)
```

On NixOS, the flake's `overlays.default` adds `voxl` and `voxl-xvfb` to your nixpkgs, and
`nix develop` in a checkout gives the same build shell as `nix-shell`, with Rust.

Run it against an X display, then open the link it prints (`?stats` adds an FPS
overlay):

```sh
DISPLAY=:1 ./target/release/voxl --port=6901
# prints: open http://localhost:6901/?token=4f1c… to sign in
```

Start Xvfb with `-shmem` for zero-copy capture, and use the patched Xvfb
(`nix build .#xvfb`, or `nix-build -E 'with import <nixpkgs> {}; callPackage ./xvfb.nix {}'`)
for smooth scrolling. voxl accepts selkies' command-line flags; other selkies flags are ignored.
`voxl --help` lists every flag with its default, and `voxl --version` prints the version.

| Flag                                                           | Default                            |                                                                                                                                |
| -------------------------------------------------------------- | ---------------------------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| `--addr`, `--port`                                             | `0.0.0.0`, `6901`                  | listen address                                                                                                                 |
| `--title`                                                      | `Voxl Computer Stream`             | the page's title: the browser tab, and the app's name if a viewer installs it                                                  |
| `--favicon`                                                    | voxl's icon                        | the tab's icon: an `.ico`, `.png`, `.gif`, `.webp` or `.svg` file                                                              |
| `--enable-basic-auth`                                          | `true`                             | ask for a password (see [Login](#login)); `false` serves without one                                                           |
| `--basic-auth-password`                                        | `VOXL_PASSWORD`, else made up      | the password                                                                                                                   |
| `--basic-auth-user`                                            | any                                | the user name a browser's sign-in has to give                                                                                  |
| `--framerate`                                                  | `60`                               | max frames per second (`60-60` style ranges accepted); viewers ask for fewer when their screen shows fewer                     |
| `--preset`                                                     | `ultrafast`                        | x264 preset                                                                                                                    |
| `--encoder`                                                    | `auto`                             | Linux: an NVIDIA GPU if there is one ([NVENC](#nvidia-gpus)), else x264; `x264` never uses the GPU                             |
| `--encoder-threads`                                            | `min(4, ncpu/4)`                   | x264 sliced threads                                                                                                            |
| `--crf`                                                        | `24`                               | base quality                                                                                                                   |
| `--max-kbps` / `--video-bitrate`                               | `30000`                            | adaptive bitrate ceiling                                                                                                       |
| `--min-kbps`                                                   | `2000`                             | adaptive bitrate floor                                                                                                         |
| `--paintover-crf`, `--paintover-burst`, `--paintover-delay-ms` | `16`, `3`, `150`                   | sharpening when the screen goes still                                                                                          |
| `--exact-text`                                                 | `on`                               | send settled text losslessly, over the video, to viewers that can show it                                                      |
| `--enable-clipboard`                                           | `true`                             | `true`, `in`, `out` or `false`                                                                                                 |
| `--rich-clipboard`                                             | `true`                             | macOS: copied text reaches viewers with its formatting and pictures                                                            |
| `--audio-enabled`, `--audio-device-name`, `--audio-bitrate`    | `true`, `output.monitor`, `128000` | desktop audio                                                                                                                  |
| `--enable-resize`, `--resize-scale`                            | `false`, `1.5`                     | desktop follows the viewer's window; desktop pixels per CSS pixel                                                              |
| `--microphone-enabled`, `--microphone-fifo`                    | `false`, `/tmp/voxl-mic.fifo`      | browser microphone into the FIFO a PulseAudio pipe source reads                                                                |
| `--install-camera-extension`                                   | off                                | unpack the bundled Google Meet extension and open setup, then exit                                                             |
| `--microphone-extension`                                       | `false`                            | relay the viewer's microphone to Google Meet via the same extension                                                            |
| `--camera-extension`                                           | `false`                            | make the viewer's webcam available to the Meet extension on macOS, Windows or Linux                                            |
| `--camera-enabled`, `--camera-device`                          | `false`, none                      | browser camera as a "Voxl Camera" for desktop apps (Linux, `camera` builds): PipeWire or a v4l2loopback device                 |
| `--round-corners`                                              | `0` (off)                          | corner radius in pixels for top-level windows                                                                                  |
| `--round-windows`                                              | none                               | `title:radius,...` rounds windows with that title, docks included                                                              |
| `--adaptive-threads`                                           | `false`                            | encode on one thread, fanning out only under sustained heavy motion                                                            |
| `--stripes`                                                    | `1`                                | encode the screen as N independent horizontal streams (experimental)                                                           |
| `--scroll-px-per-notch`                                        | `180`                              | desktop pixels one wheel notch scrolls (calibrates smooth scrolling)                                                           |
| `--file-transfers`                                             | `upload,download`                  | `upload`, `download`, both, or `none`                                                                                          |
| `--read-only`                                                  | `false`                            | viewers only watch: input, clipboard writes, the microphone, uploads and resizing (`--enable-resize`) are refused              |
| `--allowed-hosts`                                              | none                               | host names to answer for besides IP addresses and `localhost` (`.example.com` covers subdomains, `*` any)                      |
| `--allowed-origins`                                            | none                               | other sites whose pages may connect, such as a page that embeds voxl's client (`*` any site)                                   |
| `--tls`                                                        | `false`                            | serve HTTPS with a self-signed certificate, made on first start and reused (see [HTTPS](#https))                               |
| `--tls-cert`, `--tls-key`                                      | none                               | serve HTTPS with this PEM certificate chain and key                                                                            |
| `--advertise`                                                  | `false`                            | announce voxl on the local network over mDNS/Bonjour as `_voxl._tcp` (see [Local network discovery](#local-network-discovery)) |
| `--quic`                                                       | `true`                             | send video and sound over UDP too, for viewers that can use it (see [Lossy connections](#lossy-connections-quic))              |
| `--files-root`                                                 | `$HOME`                            | folder the Files panel can see; nothing outside it is reachable                                                                |
| `--upload-dir`                                                 | `Downloads`                        | folder (under the root) the panel opens and uploads into; created on first upload                                              |
| `--max-upload-mb`                                              | `0` (no limit)                     | largest accepted upload                                                                                                        |
| `--max-record-seconds`                                         | `300`                              | longest recording (`/record`)                                                                                                  |
| `--convert-threads`, `--coalesce-us`                           | `4`, `0`                           | tuning                                                                                                                         |

### Session settings

Move the pointer to the top right and click the sliders in the toolbar. On touch
screens the toolbar is at the bottom.

- **Connection** shows round-trip time over the last 30 seconds, frame rate,
  video bitrate, desktop size, encoder, decode and server pipeline time, and
  dropped stripe updates. A still desktop may use very few frames. **Show stats on desktop**
  pins the numbers in the top left. Hosts with dynamic resizing also offer a
  **Desktop scale** control, unless the URL already specifies a scale.
- **Delay** splits the time a frame takes into host, network, decode and display, with
  the median and the 95th percentile of each. The network part is an estimate: half the
  round trip plus the waiting seen in when frames arrive. Display ends when the browser
  gets the picture, so your monitor's own delay comes on top.
- **Copy for AI** copies a report to paste into a chat or a bug report (see
  [Reporting a problem](#reporting-a-problem)).
- **Machines** wakes your other computers (see [Waking a sleeping
  machine](#waking-a-sleeping-machine)).
- **Camera** and **Microphone** let you choose inputs and switch while sharing.
  **Test locally** opens a mirrored preview or input meter without sending media
  to the desktop. Use it if the browser needs permission before listing devices.
  Closing the panel stops local tests. **Share** keeps sharing until stopped or
  disconnected. The toolbar buttons still toggle sharing directly.
- Device choices, camera quality, desktop scale and the stats preference stay
  in this browser for this site. A missing saved device requires a new selection.
  Voxl never saves permission to start sharing.
- **Release keys and buttons** clears stuck input. Focus loss and reconnects
  also reset input. If the stream stalls, Voxl retries automatically. While
  reconnecting, **Retry now** skips the wait. After reconnecting, **Resume**
  reopens the devices you were sharing, or choose **Keep off**. If a newer
  viewer is available, **Refresh** reloads the tab and ends sharing.

Large clipboard images travel in 64 KiB parts when both ends support it. Slow
transfers count as connection activity. Older peers still use whole images.

Text copied on a Mac arrives as plain text first. If it has formatting or pictures, a
version with both replaces it a moment later, so the app you paste into can choose.
Large pictures in it are made smaller to fit 15 MB in all.

To run the Linux browser tests, build the debug binary with `cargo build --locked`,
run `npm ci` and `npx playwright-core install --with-deps chromium`, then run
`xvfb-run -a npm run test:browser` with esbuild on the path and the local relay
port 16902 free. Set `VOXL_BIN` or `BROWSER_BIN` to test a different binary
or browser. The tests use synthetic devices and intercept Meet locally.

### Using a viewer's webcam and microphone in Google Meet

The default build includes an experimental Chrome, Brave and Edge extension
for the computer **running Meet**. For example, if you control a Mac from a
Linux laptop, install the extension on the Mac. Meet gets video and audio inputs without a camera driver, BlackHole or an
Apple developer account. The extension is limited to `https://meet.google.com`.
Other sites, native apps and ordinary device requests are unaffected.

1. Run `voxl --install-camera-extension` on the remote desktop. It prints a
   permanent folder and tries to open the file manager and browser. To pick
   a browser use `=chrome`, `=brave` or `=edge`. Use `=files` to skip opening
   windows.
2. Open `chrome://extensions/`, `brave://extensions/` or `edge://extensions/`
   if it didn't open automatically. Turn on **Developer mode**, choose
   **Load unpacked**, and select the printed folder. Keep it in place.
   Refresh any open Meet tabs. Repeat for each browser profile you use.
3. Start Voxl as the same desktop user with `--camera-extension --microphone-extension` added to
   your usual flags. Keep your existing authentication and network settings.
   The relay is disabled in read-only mode. On Linux it takes precedence over
   the optional native `--camera-enabled` output. The extension microphone
   takes precedence over `--microphone-enabled`. Enable either extension input
   independently by specifying just its flag.
4. On the laptop, open the Voxl viewer over HTTPS or localhost in a browser
   with H.264 WebCodecs support. Enable the camera and microphone in the toolbar and allow access. In Meet on the remote desktop, select **Settings → Video →
   Camera → Voxl Camera** and **Settings → Audio → Microphone → Voxl Microphone**. The viewer defaults to 720p at 30 fps while the
   camera is in use. The Meet relay also offers 480p and 1080p. For output at
   those sizes, update the extension to version 1.2 or newer using the steps
   below. The actual detail depends on the camera, browser encoder and Meet.
   Native Linux camera outputs stay at their fixed resolution.

The respective track goes black or silent when the viewer stops sharing or disconnects. Any
Meet tab using this extension can access the shared media. Only share with a
trusted desktop. A second viewer turning on their camera takes over. Turn off
the toolbar camera and microphone to release the devices when done.

The relay binds only to `127.0.0.1:16902`, so only one Voxl instance per
machine can serve the extension at once. It pairs with the extension using
a private key in the printed folder. Keep the folder private. To update,
rerun the installer, click **Reload** on the extensions page, and refresh Meet.
To remove it, remove the extension from the browser and omit
`--camera-extension` and `--microphone-extension` when starting Voxl.

### Reporting a problem

**Session settings → Copy for AI** puts a report in Markdown on your clipboard: the
browser, its system and GPU, the connection, delay, decoder and recent errors, then the
host's version, system, encoder, settings and last 200 log lines. voxl sends it nowhere;
it's yours to paste. If the browser refuses the clipboard, the text appears in a box to
copy by hand.

Passwords, tokens, network and MAC addresses, host names, user names and home folders are
taken out. That works by recognizing them, so it can miss something unusual: read the
report before you post it in public. Flags that could hold something private are listed by
name, without their value. An older host sends no report of its own, so you get the
viewer's half only.

Scripts get the host's half as JSON from `/diagnostics`, with the same login as `/stats`.
Read-only viewers can fetch it too.

### Lossy connections (QUIC)

Everything can go over the WebSocket, and always does at first. When it can, the viewer
also opens a second connection to the host, WebTransport (HTTP/3 over QUIC, which is UDP),
and video and desktop sound move there. A packet lost on the way then no longer holds up
what follows: spare data repairs most losses, and the viewer asks once more for what is
still missing. Input, clipboard, files, the microphone and the camera stay on the
WebSocket. On a wired network that loses nothing, expect no difference.

It needs:

- **A direct way to the host over UDP**, on the same port number as the page (6901). Open
  it in the host's firewall. A reverse proxy or SSH tunnel carries only the WebSocket, but
  a page loaded through one still gets QUIC if the browser can also reach the host's own
  address on the LAN or a VPN such as Tailscale.
- **An `--addr` the viewer can reach.** On `127.0.0.1`, the default on a Mac, on Windows
  and with `--backend portal`, QUIC works only from the same machine. voxl offers private
  and VPN addresses, never public ones; a page opened at a public address can still use
  that address.
- **A browser with WebTransport and certificate hashes**, on HTTPS or localhost. voxl has
  been tested with Chromium. Others that support both should work; the rest stay on the
  WebSocket.
- **Your permission, sometimes.** When the page comes through a proxy, recent Chromium
  browsers ask before it may reach devices on your local network. voxl doesn't bring that
  question up by itself: choose **Allow** under **Session settings → Direct connection**.
  If you say no, everything stays on the WebSocket.

No certificate has to be installed: voxl makes one for QUIC in memory and tells the page,
over the WebSocket, exactly which one to accept.

If the second connection can't be made or stops working, the stream carries on over the
WebSocket and the viewer tries again after 30 seconds, then every 5 minutes. **Session
settings** shows which one is in use, the loss and how many packets were repaired. Turn off
**Direct connection** there to stay on the WebSocket in that browser; `--quic=false` turns
it off for everyone and leaves the UDP port closed.

### The tray icon

On a Mac, and on a Wayland desktop through the portal, voxl shows an icon in the menu bar or the
system tray. Its menu says who is connected and where to connect, and has the settings you would
otherwise give as flags: frame rate, quality, data limit, encoder, sound, clipboard, file
transfers and so on. (GNOME needs its AppIndicator extension to show such icons. Windows has none
yet.)

- voxl restarts four seconds after your last choice, in the same process. Viewers reconnect by
  themselves.
- What you pick is kept in `~/.config/voxl/settings-<port>.json` and applies instead of the flag
  of the same name. **Undo all changes made here** goes back to the flags.
- If voxl doesn't stay up for 20 seconds with a change, it undoes that change at its next start.
- The address, the port and the login aren't in the menu. **Viewers can only watch** can't be
  turned on while a viewer is in control, as they couldn't turn it off again.
- `--tray=false` removes the icon and ignores what was picked. `--tray` shows it on an X11
  display too.

### Waking a sleeping machine

A sleeping computer can't answer, so another one on the same network has to send the wake
packet: any machine there that runs voxl and is awake.

1. On the machine you want to wake, open **Session settings → Machines** and copy its MAC
   address. Follow the advice if a warning is shown.
2. On the machine that stays awake, open the same section and add the first one: a name,
   its MAC address and, if you like, the address of its voxl page. Use its own address on
   the network: a reverse proxy can answer while the machine behind it sleeps.
3. When it's asleep, choose **Wake** there. voxl watches for up to 90 seconds and offers
   **Open** once it answers. Without a page address it can't tell whether the machine
   woke.

From a terminal, without a running voxl:

```sh
voxl wake --list              # the machines in the list
voxl wake office-mac          # by name
voxl wake 02:00:5e:10:00:01   # or by MAC address
```

The list is in `~/.config/voxl/peers.json` (`%APPDATA%\voxl\peers.json` on Windows), and
you can edit it by hand. Anyone who can sign in to a voxl that isn't `--read-only` can see
and change it and wake the machines in it. The page only wakes machines in the list.

Limits:

- It wakes a sleeping machine, not always one that is shut down: that depends on its
  firmware. Many laptops don't wake on battery or with the lid closed, and Wi-Fi often
  doesn't work at all. Use a cable where you can.
- The packets don't cross routers or VPNs, so the sender has to be on the same network.
- Waking has to be allowed on the machine itself: on a Mac, **Wake for network access** in
  System Settings; on Linux, wake-on-LAN for the network card; on a PC, often a firmware
  setting too. [SETUP.md](desktop/SETUP.md) has the steps. voxl checks what it can and tells
  you what to change. It never changes these settings, and it can't always tell.
- "Sent" means the packets left. Nothing confirms that they arrived.
- Waking doesn't unlock or log in to the machine, and voxl has to be set to run there.

### Dropping files into the desktop

On Linux/X11 with uploads enabled, drop local files onto the streamed desktop
with the Files panel closed. Voxl saves them in `--upload-dir` and offers them
to the X11 app under the drop point. If the window changes during the upload
or doesn't accept the drop, the saved files are still available in Files.
Voxl reports any files that failed to upload. Ghostty gets
quoted path arguments as text; Voxl never presses Enter.

Drops into the open Files panel, folder uploads, and drops on other platforms
keep the existing upload-only behavior.

### Login

voxl asks for a password before it shows the desktop or takes input, files or API
calls. Give it one with `--basic-auth-password` or `VOXL_PASSWORD`; otherwise it makes
one up when it starts and prints a link that signs you in. There are three ways in:

- **The link**: `http://host:6901/?token=<password>`. The page passes the password on to
  its own connections, so the link also works as an iframe's `src`.
- **The browser's sign-in prompt**, which voxl's page brings up: any user name (unless
  `--basic-auth-user` names one) and the password. Password managers offer to save it.
- **For programs**: `Authorization: Bearer <password>`, or `curl -u :<password>`.

The page's scripts and `/healthz` load without it. If voxl sits behind a proxy that signs
people in itself, `--enable-basic-auth=false` turns voxl's login off.

### Hosts and origins

voxl only answers requests for an IP address or `localhost`, and only from its own page.
That keeps out other web pages, which browsers let connect to any address, including
pages whose domain is pointed at voxl's address (DNS rebinding). To reach voxl under a
host name, such as through a proxy or as `my-pc.local`, name it with `--allowed-hosts`.
To let a page on another site connect, name that site with `--allowed-origins`.
Programs that aren't browsers (curl, scripts, agents) send no `Origin` and connect as
usual. A refused request gets a 403 that names the flag to add.

### For agents and scripts

Screenshots and recordings (start voxl with `VOXL_PASSWORD` set, and send it along):

```sh
# the screen as a PNG
curl -u ":$VOXL_PASSWORD" -o shot.png localhost:6901/screenshot
# an MP4 of the next 10 s
curl -u ":$VOXL_PASSWORD" -o clip.mp4 "localhost:6901/record?seconds=10"
# or start...
id=$(curl -u ":$VOXL_PASSWORD" -s -X POST localhost:6901/record/start | jq .id)
# ...and stop when done
curl -u ":$VOXL_PASSWORD" -o clip.mp4 -X POST "localhost:6901/record/stop?id=$id"
```

A recording is the H.264 voxl already sends to viewers, saved as MP4 without encoding
it again, so it costs no extra CPU. It doesn't include the cursor (viewers draw it), and
a resize ends it.

`/wait` returns when the screen settles or changes, so an agent doesn't have to sleep
after every action and hope it was long enough:

```sh
# once nothing changed for 300 ms
curl -u ":$VOXL_PASSWORD" localhost:6901/wait
# still for 1 s, giving up after 30 s
curl -u ":$VOXL_PASSWORD" "localhost:6901/wait?idle=1000&timeout=30000"
# the first change in that rectangle
curl -u ":$VOXL_PASSWORD" "localhost:6901/wait?change&region=0,0,800,600"
# {"changed":true,"timed_out":false,"seq":812,"waited_ms":340}
```

`idle` (ms, default 300) is how long the screen has to stay still, counted from the
request at the earliest so an action just taken has time to show; `change` returns at
the first change instead. `region=x,y,w,h` only watches that rectangle (to the 16-pixel
block) and `timeout` (ms, default 10000) gives up. `changed` says whether anything
changed while waiting. A change can land before the request does, so to wait for what an
action caused, pass `since` the `seq` of an earlier `/wait` or the `X-Voxl-Seq` header of
a screenshot: `/wait?change&since=812` returns at once if anything changed after it. A
blinking text caret redraws about twice a second, so keep `idle` under 500 ms or leave
the caret out of `region`. voxl already knows which parts of the screen change (XDamage,
ScreenCaptureKit and DXGI report them), so waiting needs no screenshots or polling.

### NVIDIA GPUs

On Linux, voxl encodes on an NVIDIA GPU (NVENC) wherever that works; `--encoder=x264` turns it
off. It needs driver 470 or newer with its CUDA and encoder libraries, which voxl loads at run
time, and an even desktop size up to 4096 pixels a side. `voxl --check-encoder` tests it
without capturing anything.

It mainly saves CPU time and keeps full-screen motion at high frame rates; small updates such
as typing take about a millisecond longer than with x264. Starting the encoder takes about
0.1 s, which the first viewer after a while sees; a resize takes 0.05 s. Voxl closes it once
nobody has watched for 10 seconds, as it holds about 250 MB of GPU memory.

If the encoder can't start, voxl uses x264. If it keeps failing, voxl reopens it once, and
goes on with x264 if it fails again within ten minutes or stops answering. A voxl that crashes
five times within five minutes uses x264 too. `--preset`, `--encoder-threads` and
`--adaptive-threads` only affect x264, and the screen is always one stripe.

### macOS

voxl also streams a Mac's own screen, with every feature of the Linux version
(ScreenCaptureKit capture, CGEvent input, NSPasteboard clipboard, system audio).

With multiple displays, the toolbar's Display picker changes the captured monitor.
All viewers follow the selection and reconnect automatically; read-only viewers
cannot change it. `--display` still selects the initial monitor. The list refreshes
when capture rebuilds; restart voxl to discover newly attached displays.

```sh
brew install x264 opus pkgconf esbuild
cargo build --release
./target/release/voxl --port=6901
```

Open the link it prints. On a Mac voxl listens on `127.0.0.1` unless `--addr` says
otherwise, since the stream is your whole screen. macOS asks voxl (or the terminal that
starts it) for Screen Recording and Accessibility permissions. For Google Meet, use `--microphone-extension` with the bundled extension. For a system-wide microphone,
install a loopback device (`brew install blackhole-2ch`) and pick it as the input in the
apps that should hear you.

A sleeping display can't be captured, so voxl wakes it when it starts, when a viewer
connects and on viewer input, as a local user would (it stays locked if it locked). When
the display falls asleep under a running voxl, voxl exits; run it under launchd with
`KeepAlive` and the next start wakes the display and streams again.

**Match this window** in the Display picker (experimental) adds a virtual display to the Mac
with the shape and sharpness of your browser window, and streams that. It follows the
window when you resize it. Choose another display to leave; it's also removed 30 seconds
after the last viewer who wanted it disconnects, and when voxl exits. If the Mac has no
other display by then, it stays, as there would be nothing to stream. Before using it, know
that:

- It's a real display to macOS, beside the others. New windows can open there and your
  mouse can move onto it. When it goes away, macOS moves its windows to the displays that
  are left. voxl doesn't make it the main display or turn the others off.
- All viewers see the display that is streamed, so choosing it changes the picture for
  everyone, and they all reconnect for a moment. Read-only viewers can't choose it.
- It uses a part of macOS that Apple doesn't document, so any update can break it. voxl
  then doesn't offer it, and everything else works as before.
  `voxl --check-virtual-display` tests it on your Mac; it adds a display for a moment and
  removes it.
- Sizes go from 640x480 to 3840x2400 points. `--max-capture-pixels` still limits what is
  streamed, so a large window can be less sharp than the display itself.

`--virtual-display=auto` only creates one when a viewer asks, or at start on a Mac without
any active display (1920x1200 then). `on` creates one as soon as a viewer connects, and
`off` never does.

| macOS flag             | Default                             |                                                                                        |
| ---------------------- | ----------------------------------- | -------------------------------------------------------------------------------------- |
| `--display`            | main display                        | display to stream: an index (0 is the main display) or a display ID; logged at startup |
| `--capture-scale`      | native, within the budget           | streamed pixels per point                                                              |
| `--max-capture-pixels` | `4096000` (2560x1600)               | pixel budget for the automatic scale: x264's cost grows with area                      |
| `--encoder`            | `x264`                              | `videotoolbox` encodes on the Mac's media engine (experimental); falls back to x264    |
| `--microphone-device`  | first loopback device found         | output device (name or prefix) to play the browser microphone into                     |
| `--virtual-display`    | `auto`                              | `auto`, `on` or `off`: a display shaped like the viewer's window (see above)           |
| `--resize-scale`       | the capture scale                   | so a viewer's window maps to the same number of points on the Mac                      |
| `--show-cursor`        | `false` (`true` with `--read-only`) | include the host cursor in the video stream (for viewers/observers)                    |

The other flags work as on Linux; `--audio-device-name`, `--microphone-fifo` and the
rounded-corner flags don't apply. `--preset`, `--encoder-threads` and
`--adaptive-threads` only affect x264.

### Windows

voxl also streams a Windows desktop (Windows 10 or later), with every feature of the
Linux version (DXGI Desktop Duplication capture, SendInput, clipboard text and images,
WASAPI system audio). Build it with Rust, [vcpkg](https://vcpkg.io), LLVM (for bindgen)
and esbuild:

```powershell
vcpkg install x264 libyuv opus --triplet x64-windows-static-md
$env:VCPKGRS_TRIPLET = 'x64-windows-static-md'
npm install -g esbuild
cargo build --release
.\target\release\voxl.exe --port=6901
```

Open the link it prints. As on a Mac, voxl listens on `127.0.0.1` unless `--addr` says
otherwise. It streams the desktop of the session it runs in, so start it in the user's
session (not as a service); Windows hides the lock screen and UAC prompts from it unless
it runs as SYSTEM. For the microphone, install a virtual audio cable
([VB-CABLE](https://vb-audio.com/Cable/)): voxl plays into "CABLE Input" and apps record
from "CABLE Output".

| Windows flag          | Default                   |                                                                    |
| --------------------- | ------------------------- | ------------------------------------------------------------------ |
| `--display`           | primary display           | display to stream, by index (0 is the primary); logged at startup  |
| `--audio-device-name` | default output device     | output device (name or prefix) whose sound to stream               |
| `--microphone-device` | first virtual cable found | output device (name or prefix) to play the browser microphone into |
| `--resize-scale`      | the display's scaling     | so a viewer's window maps to the same size on the desktop          |

The other flags work as on Linux; `--microphone-fifo` and the rounded-corner flags don't
apply. Dynamic resolution picks the largest display mode that fits the viewer's window,
and Windows restores the original mode when voxl exits.

### Wayland (experimental)

An opt-in backend streams a Linux desktop running a Wayland session through the XDG
desktop portal: video over PipeWire, keyboard and pointer through libei, the clipboard
through the compositor's data-control protocol. It has only been tested on KDE Plasma
6.8. Default builds leave it out; building it needs libpipewire, libxkbcommon and Rust
1.89 or later:

```sh
cargo build --release --features portal
VOXL_PASSWORD=pick-one ./target/release/voxl --backend portal   # in the desktop session
```

As on a Mac, voxl listens on `127.0.0.1` unless `--addr` says otherwise. The first start
shows the desktop's dialog asking to allow remote control; voxl keeps the grant in
`$XDG_STATE_HOME/voxl/` (`~/.local/state/voxl/`), so later starts, `--enable-resize`
included, don't ask again; delete the token there to be asked again. In a `portal`
build, `auto` (the default `--backend`) picks the portal on a Wayland session unless
`--display` or a `$DISPLAY` that isn't XWayland's points voxl at an X server, so an Xvfb
sandbox still gets X11.

Before sharing a desktop this way, know that:

- Viewers see what the dialog shares: on KDE, the whole workspace. With `--backend
  portal`, `--display DP-1` (a connector name) or `--display 0` (the leftmost) streams
  one monitor. While the session is locked, viewers see the lock screen and their input
  reaches it.
- Keystrokes go to whichever app has focus, not only to the streamed screen. The
  clipboard and desktop audio are the whole session's; `--read-only` (a grant of its own,
  to share the screen only) still sends them to viewers, as on the other platforms.
  Without `--audio-device-name`, audio is the default output's, and
  `--microphone-enabled` adds a "Voxl Microphone" input while voxl runs.
- `--enable-resize` doesn't resize your monitors: it adds a virtual screen to the right
  of them that follows the viewer's window. Your own mouse can move onto it and new
  windows may open there; it goes away when voxl exits.

Frames stay on the GPU until voxl has converted them there, which takes load off the
compositor and saves a few milliseconds per frame. It needs EGL and OpenGL 4.5 on the GPU
the compositor uses; where that is missing or fails, also while streaming, voxl logs it and
goes on through shared memory. `--portal-capture=shm` always uses shared memory.

Dropping files into apps and the rounded-corner flags need X11 (uploads work). When the
portal ends the session, voxl exits.

### HTTPS

`--tls-cert` and `--tls-key` serve HTTPS with a PEM certificate chain and key you
provide. `--tls` on its own makes a self-signed certificate on first start and reuses it
after that, so each browser asks to trust it only once. It's kept in `VOXL_TLS_DIR` if
set, otherwise `%LOCALAPPDATA%\voxl` on Windows or `~/.config/voxl` elsewhere, and names
`localhost`, the machine's host name, the `--addr` address and the `--allowed-hosts`
names; delete it to make a new one. Over HTTPS, open `https://`: a browser that asks for
`http://` on the same port gets an invalid response.

```sh
voxl --addr=0.0.0.0 --tls
```

### Local network discovery

`--advertise` publishes voxl on the local network over mDNS/Bonjour as `_voxl._tcp`, so
clients on the same LAN can list running servers without asking for an IP address. On
macOS and Windows, pair it with `--addr=0.0.0.0` (or a specific LAN address), since
voxl refuses to advertise a loopback-only listener:

```sh
voxl --addr=0.0.0.0 --tls --advertise
```

Each instance is advertised under the machine's host name on voxl's listening port, with
only the addresses voxl is reachable on and minimal TXT records: `os`, `v` (version),
`tls` (`0` or `1`), and when TLS is on, `fp` (the first 16 hex digits of the leaf
certificate's SHA-256). Passwords, tokens, sign-in links and user names are never
published.

After discovering a service, clients should connect to its resolved IP address rather
than its `.local` host name: voxl only accepts a `Host` header that is an IP address or
`localhost` (see [Hosts and origins](#hosts-and-origins)), so requests for a `.local`
name are refused with 403 unless that name is listed in `--allowed-hosts`. With `--tls`,
the self-signed certificate is not issued by a trusted CA (and with `--addr=0.0.0.0` or
`::` it does not list LAN IPs in its SANs), so the client has to inspect, accept and pin
the certificate presented during the TLS handshake; the `fp` TXT record is only an
unauthenticated hint, never proof of identity.

Advertising is off by default because on Linux voxl listens on `0.0.0.0` out of the box
and often runs in cloud VMs or sandboxes that shouldn't announce themselves. Some
networks — guest Wi-Fi with client isolation, segmented VLANs, and most VPNs — block
mDNS multicast; connect by IP or host name there.

## FAQ

**Why a WebSocket and not WebRTC?** One WebSocket goes wherever a web page does: through
reverse proxies, tunnels and sandbox preview URLs, with no TURN servers or UDP ports that
have to be open. The browser decodes each frame the moment it arrives with WebCodecs,
without WebRTC's jitter buffer, and voxl runs its own rate control, which keeps latency
low on a clean link. The trade-off is TCP: on a link that drops packets (bad Wi-Fi, a weak
mobile signal) a lost packet holds up the frames behind it. So where the browser can reach
the host over UDP, voxl moves video and sound to a [QUIC
connection](#lossy-connections-quic) with error correction. Unlike WebRTC it has no TURN
relay or NAT traversal: through a proxy alone, the stream stays on the WebSocket and the
trade-off remains.

**How is it different from Moonlight and Sunshine?** They're for playing games on your
own GPU machine through the Moonlight app, and for that they're the better fit. voxl was
built for things like software factories that use headless VMs and sandboxes (CI,
computer-use agents), usually on Xvfb with no GPU. It streams them to a plain browser tab,
needs no more than one WebSocket to do it, and has APIs for agents.

**How is it different from RustDesk?** RustDesk is an open-source alternative to
TeamViewer and AnyDesk, for reaching your own computers or helping someone with theirs:
you install its app on both ends, desktop or phone, and the two find each other through
an ID server, then connect directly or through a relay. For that it's the better fit,
and it also shares Wayland desktops (experimentally) and Android phones, which voxl
doesn't. voxl is for desktops on servers, VMs and sandboxes: it's one process that
serves its own page, so there's nothing to install on the viewing side and no ID or
relay server to run. The stream goes wherever a URL does, can be embedded in another
page and comes with the APIs agents use. RustDesk has a web client too, but it still
goes through the ID and relay servers, and the self-hosted one comes with RustDesk
Server Pro.

**Why doesn't the stream load at `http://<ip>:6901`?** Browsers only allow WebCodecs on
HTTPS pages and on localhost. To watch from another machine, start voxl with `--tls`
(see [HTTPS](#https)), put it behind a TLS proxy (Caddy, Cloudflare Tunnel,
`tailscale serve`) and name its host with `--allowed-hosts`, or forward the port over
SSH and open `localhost`.

**Is it safe to expose?** voxl asks for a password by default but serves plain HTTP
unless `--tls` or `--tls-cert` is given, so serve it over HTTPS away from localhost. voxl
also listens on UDP on the same port unless `--quic=false` is given. See
[SECURITY.md](SECURITY.md).

**Which browsers and devices work?** Any browser with WebCodecs, on an HTTPS page or
localhost:

| Browser                                                                | Works |
| ---------------------------------------------------------------------- | ----- |
| Chrome, Edge and other Chromium browsers 94+, desktop and Android      | Yes   |
| Firefox 130+, desktop                                                  | Yes   |
| Safari 16.4+ and any browser on iPhone or iPad (sound needs Safari 26) | Yes   |
| Firefox for Android                                                    | No    |

Phones and tablets get touch input: tap to click, swipe to scroll, long press to right
click, long press then move to drag or select, and pinch to zoom (Reset fits the desktop
again).

The toolbar's keyboard button opens the on-screen keyboard and keeps the spot you last
tapped in view. The row above it has Esc, Tab, arrows, Copy and a Ctrl key for the next key;
its last button hides both. In an iframe, Android's Back hides the keyboard and a second
Back hides the row. After a drag or a double-tap, the toolbar offers Copy, which depends on
the browser's clipboard permissions.

The toolbar's trackpad button switches to trackpad mode, which works like a laptop's
trackpad: one finger moves a cursor from where it is (farther the faster it moves), a
tap clicks and a two-finger tap right clicks where the cursor is, and press and hold,
then move, drags. The whole screen is the trackpad, and the browser remembers the mode.

**Wayland?** X11 is what voxl is built for: the virtual desktops it streams run on
Xvfb (E2B's and Daytona's do too), and X11 lets voxl capture them without a permission
prompt, with damage events that keep a still screen at no CPU and power `/wait`. There is
an experimental, opt-in backend for Wayland desktops; see [Wayland](#wayland-experimental).

**Does it use the GPU?** On Linux with an NVIDIA GPU, yes (see [NVIDIA GPUs](#nvidia-gpus)).
Elsewhere voxl encodes H.264 on the CPU with x264: 1.3–1.7 cores for a busy 2560x1600
desktop, X server included (see the CPU table above). On a Mac, `--encoder=videotoolbox`
encodes on the media engine instead (experimental; see [macOS](#macos)).

**What's the license?** voxl's code is MIT. It links x264, which is GPL-2.0, so a voxl
binary, and anything that bundles one, is distributed under the GPL.

### Desktop fork updates and meeting transport

The [desktop upgrade guide](desktop/UPDATE.md) covers optional per-user updates from the fork's stable GitHub releases, rollback, and Mac signing. The updater is independent of the running service. It never runs a GitHub workflow. Run `python3 tests/desktop_update.py` for the isolated updater tests.

For microphone and camera sharing, forward WebSocket upgrades for `/voice` and `/camera` using the same authentication as `/ws`. One-use tickets bind each device connection to its active desktop session. If a media route becomes unavailable, the viewer uses the desktop connection and retries while sharing. Session settings show the connection for each device, voice round-trip time, skipped frames and camera bitrate scaling. The Meet extension's separate loopback port stays private.
