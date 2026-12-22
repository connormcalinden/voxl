# Voxl desktop build 9

For Meet on your Mac controlled from CachyOS, update **only the Mac host**. Keep the previous executable until you have tested remote control and a call. This build was compiled on Linux for macOS 14+ (Apple Silicon and Intel) and CachyOS x86-64. The Mac executable uses ad-hoc signing. Its x264 and Opus are built in, so it no longer needs Homebrew, and removing or upgrading those formulas cannot stop it from starting.

## Upgrading from builds 3–7

The Mac host serves the updated viewer. Keep the existing pairing key, password and LaunchAgent settings. No new driver or browser permission is required by the extension.

1. **Update while disconnected.** If automatic updates are enabled, the next scheduled check can install build 9. To check and apply from a local Mac session, run `python3 ~/.local/share/voxl-updates/voxl-update apply`. Confirm the installed build in the output or updater log.
2. **For a manual upgrade**, extract the Mac ZIP and run `./check-mac` before stopping the host. Back up the executable, replace it in place and restart the same service with both `--microphone-extension` and `--camera-extension`. Run `./setup-camera files` in the new folder. macOS may ask for Screen Recording and Accessibility again. Restore the backup and restart the original service if the new host fails.
3. **Coming from build 5 or older, reload the Meet extension** (builds 6 and 7 already have the same version) in `brave://extensions` or `chrome://extensions` on the host. Confirm **1.5.0** and refresh Meet. Automatic updates replace the unpacked files but an open browser can still have the previous code loaded.
4. **Refresh the Voxl viewer** on CachyOS with **Ctrl+Shift+R**. Share both devices and select **Voxl Camera** and **Voxl Microphone** in Meet. Confirm video, speech and keyboard input.

### Check the media connections

Open **Session settings** while Meet is using both devices. Look for a voice round-trip time and a dedicated camera connection. If you use a reverse proxy, forward WebSocket upgrades for `/voice` and `/camera` with the same authentication and URL prefix as `/ws`. These routes use the desktop server port. Leave the extension listener on 127.0.0.1:16902 private.

On a slow upload, Voxl reduces camera bitrate first. If speech is still falling behind, Session settings can show “paused for microphone”. Video retries automatically after a short pause of up to eight seconds. On very slow connections, turn the camera off to give speech the full link.

A device can temporarily show “shared connection” if its dedicated connection fails. Voxl continues sending over the desktop socket and retries while sharing is active. A full desktop disconnect still stops both devices and requires a click to resume.

### Check the microphone

`./voxl --check-mic-clock` tests the timer for four seconds without accessing a microphone. The target is about 200 wakeups. The check requires at least 95% of the target rate and both scheduling requests to succeed. A terminal test can differ from a background service.

Share your microphone in Voxl, select **Voxl Microphone** in Meet on the Mac and speak for at least five seconds. Look in the running host's logs for `mic clock: interactive=true, precise timer=true`, followed by the wakeup count and longest gap. Check the first four seconds for about 200 wakeups and a longest gap close to 20 ms. Stop sharing in the Voxl toolbar and look for `mic clock: returned to normal scheduling`. Confirm speech quality with another participant. If a process-wide Interactive workaround was already enabled, the measurements include that setting.

## Frame rate

The viewer measures its screen's refresh rate and asks the host for that many frames per second. Moving the window to another screen updates it within about ten seconds. With several viewers, the fastest one decides. **Session settings → Frame rate limit** picks a fixed rate instead and is remembered in that browser.

The host never sends more than its `--framerate`. To let faster screens use their full rate, raise that option to the refresh rate of the host's own display and restart the host. A higher rate costs more CPU. A host cannot show more frames than its display does.

## Try hardware encoding on the Mac

Build 9 can encode video on the Mac's media engine instead of the CPU. It is experimental and off by default. Without the option below, the host keeps using x264.

One upstream tester measured Voxl's own CPU use dropping from [90% to 11% of one core](https://github.com/tembo/voxl/pull/114#issuecomment-7445926223) on a live desktop capped at 30 fps. The load varied, and a second viewer joined the VideoToolbox run. In their [synthetic test](https://github.com/tembo/voxl/pull/37#issuecomment-7439408627) the median frame took about 4 ms longer to encode, and the slowest 1% took about 21 ms instead of 9–10. Those were earlier versions of this code on another Mac. Build 9 has not been measured on yours.

**Turn it on** while you are off calls and have another way into the Mac, such as SSH. The restart disconnects the viewer for a few seconds.

1. If build 9 was installed automatically, download and extract the Mac ZIP first. In the extracted folder on the Mac, run `./voxl --check-encoder`. It tests x264 and the media engine without capturing the screen or needing any permission. Stop if it fails.
2. Run `./compare-encoders use videotoolbox --service your.launchagent.label`. It changes the option and restarts the host. `./compare-encoders measure` and `./compare-encoders compare` with the same `--service` report the cost on your Mac.

To do step 2 by hand, add the option to the LaunchAgent and load it again. If the agent starts a script, add the option to the `voxl` command in that script instead. Paste each block whole, because the first command of the second one stops the host.

```sh
label=your.launchagent.label
plist=~/Library/LaunchAgents/$label.plist
cp "$plist" ~/voxl-launchagent.backup
/usr/libexec/PlistBuddy -c "Add :ProgramArguments: string --encoder=videotoolbox" "$plist"
plutil -p "$plist"
```

```sh
launchctl bootout gui/$UID/$label
for i in {1..30}; do sleep 1; launchctl bootstrap gui/$UID "$plist" && break; done
```

`launchctl kickstart -k` is not enough here. It restarts the host with the options launchd already loaded and ignores the edited file.

**Check it.** After you refresh the viewer, Session settings show `VideoToolbox (hardware)`. The host's log (the LaunchAgent's `StandardErrorPath`) says `encoding 1 stripe(s) with VideoToolbox`.

**Go back** with `./compare-encoders use x264 --service your.launchagent.label`. That needs a host that answers. If it doesn't, paste the command that `use videotoolbox` printed, which puts `~/.local/share/voxl-updates/encoder/before-use.plist` back. If you edited the LaunchAgent by hand, run `cp ~/voxl-launchagent.backup "$plist"` and then the second block again. In a new terminal, set `label` and `plist` first.

**What happens if it fails.** Voxl uses x264 if the media engine is unavailable. If it keeps failing, Voxl reopens it once, then uses x264 if it fails again within ten minutes. If it stops answering, the picture freezes for a few seconds and Voxl continues with x264 until its next restart. A host that starts five times within five minutes uses x264 as well. The log names each case, and Session settings show the encoder in use. Voxl cannot notice a picture that looks wrong, so go back by hand if you see one.

Automatic updates and rollbacks replace only the executable and extension files. They never change the LaunchAgent, so the option stays on. Builds before 8 ignore it and use x264.

## First upgrade from build 1 or 2

1. Extract the archive in a new folder. On Mac, run `./check-mac` as your desktop user. On Linux run `./voxl --version`. Stop if this fails. The CLI version is still 0.4.1.
2. When you are off calls, have a local agent back up the old executable, replace it at its existing path, then restart the existing service. Keep the password, port, autostart and both `--camera-extension` and `--microphone-extension`. This briefly disconnects you. Leave the previous executable intact for rollback.
3. On the host, run `./setup-camera files` from the new folder. Reload Voxl in `brave://extensions` or `chrome://extensions`, confirm **1.5.0** and refresh Meet. Keep the existing pairing key.
4. Hard-refresh the Voxl tab on CachyOS with **Ctrl+Shift+R**. Test keyboard and video, then share your devices and select **Voxl Microphone** and **Voxl Camera** in Meet. Check **Session settings** for voice round-trip time, skipped frames and camera bitrate. Voice RTT measures the trip to Voxl and back, excluding Meet's processing and the other participants' networks. If it says “shared connection”, check that your reverse proxy forwards WebSocket upgrades for `/voice` and `/camera` as well as `/ws`.
5. If the update fails, restore the old executable and restart the original service. Run the restored executable with `--install-camera-extension=files` and reload the extension.

## Automatic updates

Enable once on the host after verifying build 9. Use Python 3.10 or newer and a user-owned standalone executable. On Mac, replace both placeholders with the actual executable path and the existing LaunchAgent's Label. The service must already be running.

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
