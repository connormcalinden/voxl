# Voxl desktop • microphone and camera forwarding

These are desktop builds from the Voxl fork. The host is the computer running Google Meet. The viewer is the computer with the microphone and webcam. If you sit at a Linux laptop and join a meeting on a remote Mac, run the Mac package on the Mac. The laptop needs only a browser and a secure connection.

**Already running Voxl?** Use UPDATE.md to preserve your existing service settings. The instructions below start a new host.

## 1. Prepare the host

Download the matching archive and extract it. Run the commands in a terminal inside the extracted folder, as the logged-in desktop user. The launcher leaves existing installations, configuration and autostart services in place. It listens on 127.0.0.1 port 6902 and leaves the normal Voxl port 6901 free.

### Mac • Apple Silicon or Intel

Nothing else needs installing: the video and audio codecs are built in. The bundled extension provides the microphone and camera inside Meet. No virtual audio driver or camera driver is needed. Leave your speakers or headphones selected for Mac sound output. Choose **Voxl Microphone** and **Voxl Camera** in Meet on the Mac. The microphone and camera travel through the same extension. Each input has its own on/off button in the viewer.

This personal build has no Apple Developer ID or notarization. Check the archive against the release checksums before running it. macOS may ask you to approve the download in System Settings → Privacy & Security. Use Apple's per-app approval only if you trust the build. Leave system-wide security settings enabled.

### CachyOS • x86-64 Wayland

Use a logged-in Wayland session with PipeWire, pipewire-pulse and your desktop's XDG portal. The launcher selects the portal backend explicitly. Accept the screen sharing and remote control prompt. The extension supplies **Voxl Microphone** directly to Meet. The separate native Wayland microphone remains available to other apps via `./start --microphone-extension=false --microphone-enabled` (requires pipewire-pulse).

This build links to the system libraries. Check missing libraries with `ldd ./voxl | grep 'not found'`. x264 is built in. Packages used for the build include libyuv, opus, libpulse, libpipewire, libxkbcommon and openh264. If the system libraries change ABI the binary may need rebuilding. This package does not replace an existing systemd service.

## 2. Set up Google Meet on the host

Run once in the extracted folder, choosing the browser where you use Meet.

```sh
./setup-camera
```

You can also run `./setup-camera brave`, `./setup-camera chrome` or `./setup-camera edge`. It prints the extension folder and tries to open the browser and file manager.

1. Open `chrome://extensions/`, `brave://extensions/` or `edge://extensions/` if needed.
2. Enable **Developer mode**, choose **Load unpacked** and select the folder printed by the installer. Keep this folder private and in place. It holds a local camera pairing key.
3. Refresh Meet tabs. For an update, rerun setup, click **Reload** on the extension and refresh Meet.

The browser extension adds a microphone and camera to Google Meet only. These devices only appear in Meet, so you will not see them in the system device lists. Each Meet tab using the extension can access the shared media while you share. The media relay listens only on the host's loopback port 16902. Only one relay can run per machine.

## 3. Start the host

```sh
./start
```

Keep the terminal open. On macOS grant Screen Recording and Accessibility to Voxl or the terminal that starts it, then restart the launcher if prompted. On Wayland approve the portal prompt. The launcher enables both forwarding features. The viewer still controls when either device is shared.

Voxl prints a private sign-in link with a generated password if no password is set. If you already set `VOXL_PASSWORD` in this terminal, use that password. Keep the password and token link private. Press Ctrl+C to stop this instance.

Equivalent commands for a fresh launch

```sh
# macOS
./voxl --addr=127.0.0.1 --port=6902 --microphone-extension --camera-extension

# CachyOS Wayland
./voxl --backend=portal --addr=127.0.0.1 --port=6902 --microphone-extension --camera-extension
```

On Linux with an NVIDIA GPU, Voxl encodes on the GPU. `./voxl --check-encoder` tests it, and `--encoder=x264` turns it off.

## 4. Connect from the viewer

Use a trusted HTTPS reverse proxy pointing to the host's port 6902, or use the following SSH tunnel. Use HTTPS or a loopback URL because the browser needs a [secure context to capture devices](https://developer.mozilla.org/en-US/docs/Web/API/MediaDevices/getUserMedia). Do not expose unencrypted Voxl directly to the internet.

If using a proxy, forward WebSocket upgrades for `/ws`, `/voice` and `/camera` with the same URL prefix and authentication. Keep the local extension port 16902 private.

For SSH, the host needs an SSH server you can sign into. On a Mac, [Remote Login](https://support.apple.com/guide/mac-help/allow-a-remote-computer-to-access-your-mac-mchlp1066/mac) is under System Settings → General → Sharing. Limit access to the intended user. On CachyOS use an existing SSH login or an existing HTTPS proxy. On the **viewer**, replace USER and HOST with your remote username and host name or IP address.

```sh
ssh -N -o ExitOnForwardFailure=yes -L 127.0.0.1:16901:127.0.0.1:6902 USER@HOST
```

Leave that terminal open. Visit **http://127.0.0.1:16901/** in Chrome, Brave or Edge on the viewer. Enter any username and the Voxl password when prompted. The SSH password and Voxl password can be different.

1. Open **Session settings** (the sliders in the toolbar) to choose and test inputs locally. Click the **microphone** and **camera** buttons on the Voxl viewer toolbar. Allow access to both devices. Headphones help prevent feedback.
2. In Google Meet on the host, open **Settings → Audio** and choose **Voxl Microphone**. Leave speakers set to your normal output.
3. Under **Settings → Video**, choose **Voxl Camera**. Check the preview and microphone meter before joining. Keep the viewer connected. Turn off sharing in the toolbar when done.

If the camera is black, check the viewer camera permission, the selected Meet camera, and the host terminal for a relay error. The picture clears when sharing stops or the viewer disconnects. If the mic is missing, reload the extension (version 1.5.0) and refresh Meet. Check that the toolbar microphone is on and the browser supports audio track generation. The mic goes silent on mute or disconnect. For supported Linux desktop applications you can use the optional native PipeWire camera by passing `./start --camera-extension=false --camera-enabled` instead of using the Meet extension.

## 5. Wake a sleeping host from another one

A sleeping computer can't answer its own Voxl page. If another computer on the same network runs Voxl and is awake, that one can wake it. Open its page, then **Session settings → Machines**. Add the sleeping computer once, with its name and MAC address, and click **Wake**. Its MAC address is shown in the same place on its own page. From a terminal, use

```sh
./voxl wake --list             # saved machines, and this computer's MAC addresses
./voxl wake "Office Mac"       # or a MAC address: ./voxl wake 58:11:22:ab:cd:ef
```

The **Machines** section also says what Voxl found that would stop this computer being woken. Voxl only reads those settings. It never changes them.

**What works, and what can't**

| The host is                          | Mac, Apple silicon                                                                                        | Linux PC                                                                            |
| ------------------------------------ | --------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------- |
| Asleep, on a network cable           | Should work with **Wake for network access** on. Test yours, as some people report that it isn't reliable | Works if the network card, its driver and the BIOS support it and wake-on-LAN is on |
| Asleep, on Wi-Fi                     | Often fails. It depends on the router, and Apple doesn't promise it                                       | Usually can't. Few Wi-Fi cards support it, and it needs its own setup               |
| Hibernated or shut down              | Can't be woken. Someone has to press the power button                                                     | Only on a cable, and only if the BIOS allows it. Many PCs need a setting for it     |
| A laptop on battery                  | Only if its setting is **Always**                                                                         | Usually can't                                                                       |
| Unplugged, or its power strip is off | Can't be woken                                                                                            | Can't be woken                                                                      |

- The packet doesn't cross to another network. The Voxl that sends it must be on the same local network as the sleeping computer, not only on the same VPN.
- Waking a computer doesn't unlock or sign in to it. After a full start, Voxl runs only once its user has signed in.
- A Voxl address behind a reverse proxy answers even while the computer behind it sleeps. For the awake check, save the computer's own address, such as `http://192.168.1.20:6901`. If it only listens on 127.0.0.1, leave the address out.

### Mac

1. On a desktop Mac, turn on **System Settings → Energy → Wake for network access**. On a laptop it is under **Battery → Options**: choose **Only on Power Adapter** or **Always**. To see the setting in a terminal, run `pmset -g custom | grep womp`. 1 means on.
2. Use a network cable. The built-in port is the safest choice, because a USB or Thunderbolt adapter can lose power during sleep. Use the MAC address of the port the cable is in.
3. Keep a laptop on its power adapter with the lid open or a display connected. Apple doesn't document waking a closed laptop.
4. Put the Mac to sleep, wait a few minutes, and try it before you rely on it. `pmset -g log | grep -i wake` shows later what woke it.

A woken Mac may keep its screen dark and go back to sleep within a minute. Open its Voxl page soon: connecting turns the screen on. If the Mac doesn't wake reliably, turn on **Prevent automatic sleeping when the display is off** in the same settings. It then stays reachable with its screen off.

When a Mac sends the packets, macOS may ask whether Voxl may find devices on your local network. Allow it, or nothing is sent. The setting is under **Privacy & Security → Local Network**.

### Linux

1. Find the network card's name with `ip link`, then check it. `sudo` is needed because Linux hides this setting from other users.

   ```sh
   sudo ethtool eno1 | grep Wake-on
   ```

   `Supports Wake-on` must contain `g`. `Wake-on: g` means it is on, and `d` means off.

2. To turn it on for good with NetworkManager (CachyOS, Fedora, Ubuntu desktop), run this with your card's name, then restart the computer.

   ```sh
   nmcli connection modify "$(nmcli -e no -g GENERAL.CONNECTION device show eno1)" 802-3-ethernet.wake-on-lan magic
   ```

   With systemd-networkd, set `WakeOnLan=magic` in the card's `.link` file. `sudo ethtool -s eno1 wol g` turns it on until the next restart.

3. If you use TLP, set `WOL_DISABLE=N` in its configuration. It turns wake-on-LAN off otherwise.
4. To wake the PC after it is shut down, turn on wake-on-LAN in the BIOS as well. It can be called **Wake on LAN**, **Power On By PCI-E** or **Resume by LAN**. Turn off **ErP** or **Deep Sleep**, which cut the card's power. If the light at the network port goes out when the PC is off, it can't be woken.

### Windows

In Device Manager, open the network card's properties. Under **Power Management**, tick **Allow this device to wake the computer** and **Only allow a magic packet to wake the computer**. This works from sleep and hibernation. Windows doesn't support it after a normal shutdown, because **fast startup** turns it off.

## Licenses

Voxl is MIT licensed. The executables include [x264](https://www.videolan.org/developers/x264.html) (GPL-2.0-or-later), so the executables as a whole are under the GPL. Their complete source is [this fork](https://github.com/connormcalinden/voxl) at the release's tag, with x264's patches in `patches/x264` and the x264 version and build steps in `desktop/build`. The Mac executable also includes [Opus](https://opus-codec.org/) (BSD).
