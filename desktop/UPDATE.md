# Voxl desktop build 3

For Meet on your Mac controlled from CachyOS, update **only the Mac host**. Keep the previous executable until you have tested remote control and a call. This build was compiled on Linux for macOS 14+ (Apple Silicon and Intel) and CachyOS x86-64. The Mac executable uses ad-hoc signing and Homebrew x264 and Opus.

## First upgrade from build 1 or 2

1. Extract the archive in a new folder. On Mac, run `./check-mac` as your desktop user. On Linux run `./voxl --version`. Stop if this fails. The CLI version is still 0.4.1.
2. When you are off calls, have a local agent back up the old executable, replace it at its existing path, then restart the existing service. Keep the password, port, autostart and both `--camera-extension` and `--microphone-extension`. This briefly disconnects you. Leave the previous executable intact for rollback.
3. On the host, run `./setup-camera files` from the new folder. Reload Voxl in `brave://extensions` or `chrome://extensions`, confirm **1.3.0** and refresh Meet. Keep the existing pairing key.
4. Hard-refresh the Voxl tab on CachyOS with **Ctrl+Shift+R**. Test keyboard and video, then share your devices and select **Voxl Microphone** and **Voxl Camera** in Meet. Check **Session settings** for voice round-trip time, skipped frames and camera bitrate. Voice RTT measures the trip to Voxl and back, excluding Meet's processing and the other participants' networks. If it says “shared connection”, check that your reverse proxy forwards WebSocket upgrades for `/voice` as well as `/ws`.
5. If the update fails, restore the old executable and restart the original service. Run the restored executable with `--install-camera-extension=files` and reload the extension.

## Automatic updates

Enable once on the host after verifying build 3. Use Python 3.10 or newer and a user-owned standalone executable. On Mac, replace both placeholders with the actual executable path and the existing LaunchAgent's Label. The service must already be running.

```sh
python3 ./voxl-update enable --binary "/path/to/voxl" --service "your.launchagent.label"
```

On CachyOS with the existing `~/.local/bin/voxl` and `voxl-desktop.service`, run `python3 ./voxl-update enable`. Supply `--port` if the local port differs from 6901. For direct HTTPS add `--ca /path/to/cert.pem` with a certificate valid for 127.0.0.1. For a host without the Meet extension add `--no-extension`.

On Mac, to reuse an existing code-signing identity, sign the initial executable with the same identity and identifier before installing it, then append `--identity FINGERPRINT` to the enable command. Use the 40-digit fingerprint of a code-signing identity available to this account.

```sh
security find-identity -v -p codesigning
codesign --force --sign FINGERPRINT --identifier com.connormcalinden.voxl ./voxl
./check-mac
```

This is optional. macOS controls privacy grants and may prompt again, especially with ad-hoc builds. Future automatic upgrades roll back if the restarted Mac host lacks Screen Recording or Accessibility. Do not disable macOS security protections.

The per-user launchd job or systemd timer checks [the fork's latest stable release](https://github.com/connormcalinden/voxl/releases/latest) every six hours. It only accepts newer `desktop-X.Y.Z-N` tags with the platform archive and `SHA256SUMS`. It verifies GitHub's asset digests and the checksum list. Both come from the same trusted fork. It never runs downloaded shell scripts or triggers builds.

The updater waits for an idle host, checks the executable and extension in isolation, retains the previous executable and verifies the new host twice. A failed restart or extension install triggers rollback and blocks retries of that release. The check cannot verify your display, input or a real Meet call. Reload the unpacked browser extension and refresh Meet when the extension changes.

Run these commands from the extracted folder or use `python3 ~/.local/share/voxl-updates/voxl-update` with the same actions.

```sh
python3 ./voxl-update check
python3 ./voxl-update apply
python3 ./voxl-update rollback
python3 ./voxl-update disable
```

Check logs in `~/.local/share/voxl-updates/updates.log` on Mac or with `journalctl --user -u voxl-fork-update.service` on Linux.
