# Linux client parity

## Behaviour checklist

Use the last column for verification results. Find the cited Swift files under
`clients/macos` at `c396602f1` by basename. A dash means the same behaviour on Linux.
**Limit** marks behaviour a Linux client cannot guarantee. Linux shortcuts follow
[AGENTS.md](AGENTS.md). **CA** means Ctrl+Alt. Say “this computer” for “this Mac”.
Wayland limits follow the [core protocol](https://wayland.app/protocols/wayland),
[xdg-shell](https://wayland.app/protocols/xdg-shell) and
[shortcut inhibition protocol](https://wayland.app/protocols/keyboard-shortcuts-inhibit-unstable-v1).

### Connecting and states

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| Open `/ws` over WS or WSS, send initial video demand, answer pings and detect a sleeping peer via keepalive. | MachineConnection.swift:212–254,268–274 | — | |
| Echo ping stamps exactly, ignore unknown or truncated messages and reconnect on server close. | ServerMessage.swift:21–65, MachineConnection.swift:306–331 | — | |
| Refresh size, capabilities and OS on each hello. Missing stripes mean one full band. Bad file metadata leaves video usable. | ServerMessage.swift:104–115, AppModel.swift:322–328 | — | |
| Delay the spinner 400 ms per state. Show Connecting initially and Reconnecting after loss or while a previously live desktop returns. | StateView.swift:18–41, AppModel.swift:216–234 | — | |
| Allow 10 s for hello, then 10 s for each visible stream’s first whole presentation. Hidden tabs only need hello. | MachineConnection.swift:89,254–265,337–355 | — | |
| Diagnose loss with authenticated `/stats` (5 s). HTTP 200 allows retry, 401 asks for a password, 403 displays the refusal reason. | MachineConnection.swift:370–393, ServerProbe.swift:60–68 | — | |
| Distinguish connection refused or other HTTP status (“voxl Isn’t Running”) from no answer (“Isn’t Responding”). Offer Try Again on both. | ServerProbe.swift:67–68, StateView.swift:32–41 | — | |
| Stop automatic retries for rejected or unreadable passwords, untrusted certificates and explicit refusal. Show the relevant remedy. | MachineConnection.swift:26–30,385–393, StateView.swift:42–73 | — | |
| Retry after 250 ms, doubling to 5 s visible or 30 s hidden. Keep the failure visible during retries. Reset after presentation or hidden hello. | MachineConnection.swift:182–185,347–348,395–411 | — | |
| Leave a hidden known Mac asleep after failed diagnosis. Showing an unreachable, stopped or reconnecting tab retries immediately. | MachineConnection.swift:135–144,395–398 | — | |
| Reconnect interrupts waits, leaves a healthy session alone and ignores stale callbacks after replacement or stop. | MachineConnection.swift:117–131,292,386, AppModel.swift:300–302 | — | |
| Pair dots with labels. Green Connected, yellow Connecting/Reconnecting, orange password/certificate/refusal, grey Not Connected/Not Responding/voxl Not Running. | MainWindow.swift:284–309 | — | |
| With no tabs offer Add and guidance for an empty or saved library. If all are detached, offer Show for each window. | MachineView.swift:51–68 | — | |

### Adding and editing

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| Open one Add (⌘T) or Edit sheet per window. Keep normal undo, redo, cut, copy, paste and select-all in fields. | VoxlApp.swift:153–173, MainWindow.swift:210–217 | CA+T adds. Use GTK dialogs and text actions. | |
| Focus Address, mask Password, suggest optional Name and prefill edits. Return submits. Block invalid addresses and repeat submissions while probing. | MachineEditor.swift:42–71,127–133 | — | |
| Trim input, reject spaces, empty hosts and non-HTTP(S) schemes. Accept hostnames, IPv4, bare or bracketed IPv6 and URLs. | ServerAddress.swift:15–31,49–52 | — | |
| Move a pasted nonempty decoded token into Password. Keep only the origin, stripping path, query, credentials and default port. | MachineEditor.swift:136–140, ServerAddress.swift:23–35 | — | |
| Try bare hosts on HTTPS 6901, 6443, 443 then HTTP 6901. Explicit port tries TLS first then plain. Explicit scheme fixes the origin. | ServerAddress.swift:12–13,33–46 | — | |
| Probe candidates concurrently without secrets. Pick highest priority 200 with trimmed “ok” from `/healthz` within 5 s. Ignore redirects. | ServerProbe.swift:27–40,123–126 | — | |
| Fail a new unreachable machine inline. Save an offline edit at the first candidate. Trim the name or use first DNS label or whole IP. | MachineForm.swift:68–87 | — | |
| Escape, Cancel, dismissal and field changes invalidate pending probes. Back discards confirmation. A late answer cannot save or close a newer form. | MachineForm.swift:100–134, MachineEditor.swift:34–37, MachineFormTests.swift:69–91 | — | |
| On save keep identity, reconnect an open machine and show the saved machine. Secret failure keeps the form open with a reason. | AppModel.swift:92–95,118–125, MainWindow.swift:213–216, MachineForm.swift:100–109 | — | |
| Confirm removal by name with an address/password warning and Cancel. Success forgets the machine, session, password and sharpening. Report failure. | MainWindow.swift:220–239, AppModel.swift:98–103 | — | |

### Tabs

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| Keep controls, switcher, equal-width tabs and Add (+) on one dark row. Hide the strip when empty and leave drag space. | TitleBar.swift:170–232, TabStrip.swift:50–63 | Use native GTK window buttons. | |
| Show truncated names, selection, state and active-window tooltips. Dim inactive tabs. Hover reveals Close and replaces the dot with Expand. | TabStrip.swift:180–199,236–268 | — | |
| Expose selected state, name, status and activation to assistive technology. Context menu offers expand, close and Close Other Tabs. | TabStrip.swift:236–257,308–316 | GTK accessible tabs and actions. | |
| Click selects and leaves the grid. Opening a saved machine appends once. Re-selecting keeps its session. | AppModel.swift:44–61, TabStrip.swift:127–129 | — | |
| ⌘1–9 selects named main tabs even from another window. Hide absent entries. Ctrl+Tab and Ctrl+Shift+Tab wrap in the main window. | VoxlApp.swift:186–189,231–239,280–287 | CA+1–9 and CA+Left/Right. | |
| Drag beyond 3 points to reorder at neighbour midpoints. Clamp to ends, preserve detached slots and selection. A lone tab drags the window. | TabStrip.swift:139–176, MachineStore.swift:64–70 | — | |
| Animate rearrangement unless motion is reduced. Close Other Tabs selects its target and closes only other main tabs. Disable when alone. | TabStrip.swift:93–111,133–137,316 | — | |
| Closing a nonfinal tab disconnects and keeps it saved. Replace a selected tab with its right neighbour, else left. Preserve other selections. | AppModel.swift:64–69, MachineStore.swift:56–76 | — | |
| Closing the last shown tab closes the main window with that tab still open. Close targets the front window when separate. | MainWindow.swift:106–108, VoxlApp.swift:228–230,290–292 | CA+W closes locally. | |
| Keep sessions connected. Send `v,0` for hidden, minimised, covered or off-workspace desktops and `v,1` on return, except previews. | MainWindow.swift:124–130, AppModel.swift:283–290 | **Limit** Wayland may omit occlusion/workspace changes. Use map and suspension signals where available. Focus loss alone is insufficient. | |

### Own windows and full screen

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| Expand once into a full-screen window without reconnecting. Select a neighbour only if needed. Keep the original tab slot. | VoxlApp.swift:58–79, MachineStore.swift:42–46 | CA+Return toggles. Request compositor full screen. | |
| Show a centred name and Put Back as Tab without tabs or switcher. Put Back selects it. Window close preserves any current main selection. | TitleBar.swift:275–316, MainWindow.swift:94–97,195–198 | — | |
| Returning the only machine selects it. Closing a former window after removal cannot resurrect its machine. | MachineStore.swift:49–61, LibraryTests.swift:48–65 | — | |
| Restore main geometry, offset new windows, refit after display changes and keep other windows stable across full-screen transitions. | MainWindow.swift:43–75,86–91, VoxlApp.swift:82–96 | **Limit** Wayland controls placement, stacking and workspaces. Restore size and request activation. | |
| Fit a live desktop with thin black margins and matching corners. Preserve chosen width across tall desktops and aspect while resizing or zooming. | MainWindow.swift:135–182, MachineView.swift:11–18 | **Limit** Compositor may dictate size. Fit inside the allocation with black bars. | |
| Drag the title area or double-click per desktop preference, except in full screen. | TitleBar.swift:235–271, TabStrip.swift:139–145 | Use GTK window handles and compositor gestures. | |
| Full screen (Ctrl+⌘F) in either window removes margins, rounding and title space. Overlay controls without resizing video. Restore geometry on exit. | VoxlApp.swift:179, TitleBar.swift:55–70, MainWindow.swift:193–204, MachineView.swift:89 | CA+F. **Limit** Desktop panels and hot corners belong to the compositor. | |
| Rest within 1 point of the top for 400 ms to reveal. Hide 250 ms after leaving the bar. Hold state during menus or button presses. | BarReveal.swift:5–38, TitleBar.swift:116–148 | — | |
| Passing, clicking or dragging at the hidden edge stays remote. After a click require leaving the edge before reveal. Switcher reveals immediately. | BarReveal.swift:24–44, TitleBar.swift:78–87 | **Limit** Only surface events are available. No global pointer tracking or control of a Mac menu bar or Dock. | |

### Switcher

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| Show current name and dot, “No Machine” or “Choose Machine” when detached. Open by click or ⌘K in the main window only. | MainWindow.swift:100–104,244–251, VoxlApp.swift:156,231–233 | CA+K. | |
| List every saved machine in library order with state dot and subtitle, check selected, end with Add Machine. Closed machines say Not Connected. | MainWindow.swift:252–274 | — | |
| Choosing brings forward the existing own window or selects/opens its tab and dismisses the grid, including when already selected. | VoxlApp.swift:100–115, AppModel.swift:45–54 | Request activation with the user event where available. | |

### Live grid

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| Show All Machines (Shift+⌘+Backslash) brings back the main window, starts on the invoking machine and ignores key repeats. A main-window sheet blocks it. Disable with no machines. | VoxlApp.swift:175,214–227,275–278, Overview.swift:29–50 | CA+O. | |
| Immediately release held input in every window. The grid keeps focus even across deferred focus changes. Disable single-machine commands in the grid. | Overview.swift:44–57, MachineView.swift:121–128 | — | |
| Order open machines including detached ones by tab order, then closed ones by library order. Update on edits, closes and removals. Fall back to first selection. | OverviewGrid.swift:66–84, MachineTile.swift:75–93 | — | |
| Show selection ring, name, dot and accessible status. Connected detached tiles say In Its Own Window. Dim stale pictures and use a blank card before video. | MachineTile.swift:41–66,81–90 | — | |
| Balance centred, equal-height rows preserving aspect. Use a 16∶10 fallback, cap height at 62% and scroll vertically at the 72-point minimum. | MachineGrid.swift:11–65 | — | |
| Hover selects. Left/right follow order across rows, up/down find nearest centre. Stop at ends and scroll keyboard selection into view. | OverviewGrid.swift:98–104,185–211, MachineGrid.swift:69–80 | — | |
| Choose on release inside, accessible press, Return, keypad Enter or Space. Swallow gaps, secondary clicks and clicks while closing. | MachineTile.swift:193–205, OverviewGrid.swift:175–206 | — | |
| Escape or toggle returns to origin. Ignore repeated activation and swallow closing-key repeats. Focusing another machine or closing the host ends the grid. | Overview.swift:73–99,134–159, OverviewGrid.swift:198–201 | — | |
| Zoom the current picture for 280 ms, fade for reduced motion or opening from another window. Freeze on exit, briefly cover a late picture and ignore stale transitions. | Overview.swift:58–69,91–116, OverviewGrid.swift:142–164 | — | |
| Reuse open sessions only. Never probe, read secrets or connect a closed machine before selection. Missing preview frames never trigger reconnect. | OverviewTests.swift:131–143, MachineConnection.swift:147–164 | — | |
| Keep still previews streaming. After ≥5 complete frames in a rolling second and ≥200 ms settling, pause 2 s. Never pause mid-frame. | PreviewPacer.swift:7–33, MachineConnection.swift:171–178 | — | |
| Stop previews and pending restarts on exit, cover or close. Never throttle a desktop visible in its own window. | MainWindow.swift:126–130, PreviewTests.swift:124–140,166–179 | Subject to compositor visibility signals. | |

### Picture and sharpening

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| Start a distinct stream on every hello and video resume, even at the same size. Discard stale layouts and callbacks across connections. | MachineConnection.swift:135–143,308–314,337–355, VideoStream.swift:3–18 | — | |
| Decode Annex B H.264 per stripe off the UI path. Await keyframes, rebuild on changed parameters or decoder loss and request recovery at most twice a second. | VideoDecoder.swift:40–97, AnnexB.swift:12–37 | Use a Linux H.264 decoder. | |
| Assemble in arrival order across frame ID wrap. Acknowledge once after all parts finish, including dropped frames, independently of rendering. | FrameAssembler.swift:14–44, VideoDecoder.swift:50–60 | — | |
| Preserve unchanged stripes and display only complete desktops. Keep the last whole picture in memory until its successor is complete. | VideoStream.swift:44–64, StreamRenderer.swift:76–94 | — | |
| Report first presentation once all stripes draw successfully. Retry a failed first draw every 100 ms, one pending retry, until success, stop or replacement. | VideoStream.swift:69–89, StreamRenderer.swift:148–155,195–207 | — | |
| Only the selected current picture accepts input. Handle presentation before stream notification. Pause keeps the old picture inert. Disconnect clears readiness. | VideoStream.swift:93–121, MachineView.swift:25–44 | — | |
| Centre aspect-fit video on whole physical pixels. Redraw on size or display scale change. Coalesce frames to newest, idle on still screens. | DesktopFit.swift:10–25, StreamView.swift:66–92, StreamRenderer.swift:102–130 | Use GTK surface scaling. | |
| Render limited-range BT.709 when signalled, otherwise BT.601. Average four samples below 0.99×. Check both recorded stripe layouts. | StreamRenderer.swift:167–184,221–224,287–300 | Match colours and filtering without Metal. | |
| Sharpen Upscaled Video (Ctrl+⌘U) is live-only, checked per machine, initially off and remembered. Redraw immediately and show a 2 s notice on change only. | VoxlApp.swift:178,222–224, AppModel.swift:201–215, MachineView.swift:150–165 | CA+U. | |
| Only above 1× physical scale, steepen interpolation and limit luma halos. Fade correction at band edges, keep chroma smooth. | StreamRenderer.swift:181–184,272–286 | — | |
| Mac ignores incoming desktop sound. | MachineConnection.swift:330–331 | Linux adds playback for visible sessions. Keep background tabs and preview-only sessions silent. | |

### Mouse

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| Map top-left coordinates through the same scaled picture as rendering. Floor to desktop pixels, clamp outside drags to edges and suppress duplicate moves. | DesktopFit.swift:26–31, StreamView.swift:151–157 | — | |
| Focus on left press. Move before buttons. Map left/middle/right/back/forward to 1/2/3/8/9. Ignore unsupported buttons and unmatched releases. | StreamView.swift:160–184, HeldInput.swift:22–25 | — | |
| Reject presses and scroll behind another active voxl window. Skip ordinary motion under revealed controls but continue drags. | StreamView.swift:24–26,160–175,186–193 | Use delivered GTK pointer events, including scroll when another app has focus if supplied. | |
| Move before scrolling. Scale both axes to desktop pixels, 40 units per wheel step, positive down. Ignore below 0.05 on both axes and round to tenths. | StreamView.swift:186–193, Command.swift:28–38 | Respect GTK scroll direction and units. | |
| Use a local RGBA cursor only over uncovered interactive video. Scale hotspot with image, clamp longest side to 24–128 logical units, hide on empty cursor. | ServerMessage.swift:145–165, StreamView.swift:97–140 | GDK cursor within the surface. | |

### Keyboard

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| While captured, keep tab navigation, Add, Switch, grid, files, mic, sharpen, full screen, ⌘Q/H/M and ⌘+Comma local. Send ⌘W and ⌘R remote. | StreamView.swift:242–257, VoxlApp.swift:144–189 | Reserve only CA shortcuts from AGENTS.md. Ctrl+W, Alt+Tab and Super go remote. | |
| In a machine’s own window Switch is disabled. Swift excludes ⌘K from direct forwarding even there, though the Mac README says it goes remote. | StreamView.swift:250–257, VoxlApp.swift:231–232 | CA+K is local. Omit the switcher in a separate window. | |
| Capture only for the focused stream and release on focus loss. | StreamView.swift:198–229,242–247 | CA+Escape releases or recaptures. **Limit** [Wayland shortcut inhibition](https://wayland.app/protocols/keyboard-shortcuts-inhibit-unstable-v1) is optional and the compositor can retain reserved combinations. | |
| Translate editing/navigation keys and F1–F19 to X keysyms. Respect Shift, Caps and layout for text, including Unicode. Use physical US letters for non-Latin shortcut keys. | Keysym.swift:5–40, StreamView.swift:332–341 | Use GDK/XKB. Keep Latin layouts such as AZERTY. | |
| Track modifier sides independently and resync keys held across focus changes. Mac client maps left/right Command to Control/Super on non-Macs. | Keysym.swift:45–68, StreamView.swift:357–396 | Send Ctrl, Alt and Super as themselves. On a Mac target they mean Control, Option and Command. | |
| Repeat the held keysym and release the symbol originally pressed even if modifiers changed. Ignore stray releases. | StreamView.swift:332–355, HeldInput.swift:10–19 | — | |
| On blur, hide, reparent, overview or stop clear movement and held input. Send `r` only when this viewer holds a key or button because it affects all viewers. | StreamView.swift:16–21,198–235, HeldInput.swift:27–31 | — | |
| Swallow early keys while waiting for video. Read-only sessions cannot control the machine, upload, paste or send microphone audio. | MachineView.swift:28–31,98–102, ServerMessage.swift:95–115 | Block input locally too. The Mac relies partly on server enforcement. | |

### Clipboard

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| Left ⌘V, ⇧⌘V and Edit → Paste use local contents. Control shortcuts use remote contents. Right ⌘V also pastes locally for a Mac target. | StreamView.swift:299–305,332–348, Keysym.swift:60–68 | Ctrl+V and Ctrl+Shift+V use this computer’s clipboard. | |
| Read local contents only on explicit focused writable paste. Prefer nonempty text, otherwise PNG or converted image, excluding file previews. Unsupported data gives feedback without pasting stale contents. | StreamView.swift:299–320,343–348 | Recheck focus and session after asynchronous GTK reads. | |
| Send text intact or PNG prefixed 0x11 before one paste keystroke. Preserve Shift and held modifiers, suppress repeats. | StreamView.swift:321–348, MachineConnection.swift:193–196, Command.swift:33 | Use Ctrl+V on Linux/Windows, Command+V on Mac. Avoid an extra held Control on Mac. | |
| Apply remote text and PNG in order only for the focused stream. Hidden tabs, other voxl windows, grid and views without a window cannot write. | StreamView.swift:260–296, ClipboardTests.swift:75–91,159–169 | Use the regular clipboard, separate from primary selection. | |
| Reject empty or over-16-MiB input, PNGs under 45 bytes or missing signature/IHDR before changing local contents. | ClipboardSync.swift:8–29, ClipboardTests.swift:147–157 | — | |
| On leaving the app allow one late copy within 1 s only if local contents stayed unchanged. Repeated blur never extends it. Internal switches cancel it. | ClipboardSync.swift:111–129,139–143,154–174 | **Limit** Core Wayland lacks a global change counter and reliable unfocused selection access. Skip grace if ownership or changes cannot be verified. | |
| Suppress unchanged paste echoes and duplicates to preserve rich formats. Accept identical data after a local change. Reset on disconnect or stop. | ClipboardSync.swift:132–149,176–180, ClipboardTests.swift:122–145 | Track GDK clipboard changes per session. | |

### Files in

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| Accept external copy drops only on an interactive upload-enabled view. Reject offline, hidden, read-only, move-only and Files panel drags. Recheck on drop. | DropHost.swift:14–37,70–84, ServerMessage.swift:111–115 | — | |
| Show an outline and app or folder hint. Black bars have no app target. Clear on exit, drop, view change or loss of access. | DropHost.swift:46–69, TransferNotice.swift:82–92 | — | |
| Prefer file URLs. For promised files wait for completion, accept only paths resolving inside the private staging folder and clean it afterwards. | DropHost.swift:75–84,99–126 | **Limit** AppKit promises are Mac-only. Accept GDK files or portal transfers when the source offers them. | |
| Walk folders recursively in name order, preserving structure. Skip links including top-level ones, special files and empty folders. Report omissions or nothing to send. | UploadFile.swift:52–97, Transfers.swift:144–158 | — | |
| Normalise upload names to NFC, replace separators and controls, trim and cap at 200 UTF-8 bytes. Handle Windows reserved characters and trailing dots. Encode paths, validate batch headers. | FileNames.swift:64–80, FileRequest.swift:93–126 | — | |
| Stream regular files including zero bytes. Never follow links. Check the open file’s size and modification time before sending its last piece. Report disappearance or change. | UploadFile.swift:20–48, FileTransferTests.swift:194–203,212–230 | — | |
| Reserve the remote app at drop time, even before queued uploads (3 s limit). Hand over only up to 256 loose files with all saved receipts in original order. | Transfers.swift:115–135, FileClient.swift:16–17,44–59 | Remote Linux/X11 drop capability decides this even on a Wayland client. | |
| Keep the uploaded copy even after app handoff. Distinguish dropped, saved only, declined and partial failure. Folders, large batches and unsupported servers save only. | Transfers.swift:129–160, FileClient.swift:55–77 | — | |
| Send up to four files under 1 MiB together, then larger files singly. Continue after individual failures. Stop scheduling on disabled access, credentials, disk full or connection loss. | Transfers.swift:193–242, TransferProblem.swift:37–42 | — | |
| Use independent streaming requests so input and video stay responsive. Queue by direction per machine, allowing upload alongside download. Detect a 30 s stall and early refusal. | HTTPExchange.swift:24–85, Transfers.swift:83–99 | — | |
| Show direction, name, queued count and percentage/total or spinner and bytes. Show downloads in Files while open, otherwise over the desktop. | TransferNotice.swift:11–32,46–68,97–98 | — | |
| Prioritise running over waiting jobs. Allow Cancel or Dismiss. Success lasts 6 s, failures persist until replaced or dismissed. Stop pending work on session stop or credentials requiring attention. | Transfers.swift:45,59–78,101–107, AppModel.swift:304–312 | — | |
| Explain disabled access, sign-in or certificate failure, vanished or changed file, size limit, local versus remote disk full and lost connection. Clean and bound server errors. | TransferProblem.swift:22–65 | — | |

### Files out

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| Toggle Show/Hide Files (Ctrl+⌘L) for a machine with file access. Escape closes. Follow the front machine across windows and full screen. Stay available for dragging to another app. | VoxlApp.swift:176,225–227, FilesPanel.swift:26–42,125–169 | CA+L. Use a transient GTK window. **Limit** Wayland controls positioning and stacking. | |
| Start in the advertised upload folder, remember navigation per machine and title the panel “Files on [name]”. Allow browsing with either permission. Read-only may retain download. | FilesPanel.swift:171–214, FileRequest.swift:14–27 | — | |
| Load on open and change, refresh every 3 s while visible, ignore stale folder/session results, preserve selection by name and stop polling on close. | FilesPanel.swift:135–157,218–246 | — | |
| Distinguish no machine, disconnected, disabled, empty and failed listings. Warn at 5,000 entries. Reject empty, slash, dot and dot-dot names. | FilesPanel.swift:196–203,227–241, FileRequest.swift:43–60 | — | |
| List folders by name first, then newest files with natural case-insensitive ties. Show icon, name, size or dash and today’s time or modification date. Allow multi-select. | FileRequest.swift:52–60, FilesPanel.swift:56–78,315–330 | — | |
| Double-click or Return opens one folder, otherwise downloads the selection. Clear selection on navigation. Disable Up at Home. | FilesPanel.swift:249–275,392–403, FileRequest.swift:66–70 | Use Alt+Up for enclosing folder and Enter to open in the panel. | |
| Require permission and selection to Download. Save to Downloads, folders as ZIPs. Ask Keep Both, Replace or Cancel per collision. Cancel skips only that item. | FilesPanel.swift:208–214,279–308,341–347 | Use the XDG Downloads directory. | |
| Allow copy out to external apps only. Bind the original session and folder, defer fetching to drop and never overwrite on drag. | FilesPanel.swift:75–77,335–378 | **Limit** Wayland offers MIME data without a destination path. Offer staged files via URI or portal and keep Download available. The receiver controls final naming. | |
| Use raw names only for remote requests. Clean display and disk names to one visible component, neutralise traversal, controls and bidi tricks, collapse long spaces, retain joiners and short extensions within 200 bytes. | FileNames.swift:5–60, LocalFile.swift:50–61 | — | |
| Require 200 and a complete declared length or terminated chunks. Reject ambiguous, encoded, truncated or close-delimited downloads. Check available space for known lengths. | FileClient.swift:84–109, HTTPReply.swift:46–81,105–118, LocalFile.swift:104–109 | — | |
| After mid-download loss re-list once to distinguish changed, vanished, interrupted ZIP and network failure. A truncated listing cannot prove disappearance. | FileClient.swift:105–122 | — | |
| Write privately on the destination filesystem from the start, quarantine, flush and publish whole and non-executable. Never auto-open. | LocalFile.swift:12–22,74–90,124–135 | **Limit** Linux lacks a universal enforced Gatekeeper quarantine. Keep non-executable permissions and add origin metadata where supported. | |
| Treat dangling links and new arrivals as occupied. Atomically keep both as “name 2.ext”, “name 3.ext”, etc. Replace only after explicit agreement. | LocalFile.swift:58–62,124–157, FileTransferTests.swift:126–143 | — | |
| Show the final saved name and directory with Show in Finder, or the failure reason. Cancel or error leaves no partial file. | Transfers.swift:170–189, TransferNotice.swift:19–27 | Reveal via file manager, without launching the download. | |

### Microphone

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| Use Microphone (Ctrl+⌘M) starts unchecked and requires a connected writable machine advertising mic. Ignore shortcut repeat. With no target or in the main grid allow only stopping an existing capture. | ServerMessage.swift:111–115, VoxlApp.swift:160,196–206,254–259 | CA+M. | |
| One owner including pending permission. Switching owner stops the previous one first. Changing tab or app and closing unrelated tabs leave capture running. | Microphone.swift:36–55,64–80, MicrophoneTests.swift:200–215 | — | |
| Start only by user request after permission and device success. Ignore late grants, failures and packets from superseded inputs or connections. | Microphone.swift:43–56,83–87, AppModel.swift:266–269 | — | |
| Mix first two channels to mono, resample to 48 kHz, send 20 ms Opus at 32 kbit/s (0x12). Avoid voice processing, ducking and added echo cancellation. | MicrophoneCapture.swift:24–29,87–105,174–219, MachineConnection.swift:198–201 | Use the desktop’s default input through PipeWire or PulseAudio. | |
| Follow device or format changes. Debounce 300 ms, retry failed reopen five times, then stop and report. Ignore old capture runs. | MicrophoneCapture.swift:127–159 | — | |
| Distinguish denial with settings guidance, no input and startup failure with reason. Never announce on if startup failed. | Microphone.swift:90–108, VoxlApp.swift:261–270 | **Limit** Permission prompts and settings links vary by desktop and sandbox. Give applicable recovery instructions. | |
| Stop and release on toggle, owner close, capability loss, disconnect, takeover, sleep or quit. Never restore on reconnect or wake. | Microphone.swift:64–80, AppModel.swift:304–334, VoxlApp.swift:119–123,259 | Watch the system sleep notification. | |
| Show on/off for 2 s over any tab, ahead of sharpening. Name the machine and reason for disconnect or takeover for 5 s. | MachineView.swift:34–40,73–87, Microphone.swift:73–80 | — | |

### Tray

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| Show the stacked-screen icon by default. Persist its checked toggle. Turning it off with no visible or minimised window opens the main window. | MenuBarIcon.swift:37–67,138–152 | Use StatusNotifierItem. **Limit** Without a tray host no icon is possible. Avoid stranding a windowless app. | |
| List all saved machines and statuses in library order, then Add Machine, Open voxl and Quit voxl. Choosing raises or opens the right window even from the keyboard. | MenuBarIcon.swift:72–85,117–134, VoxlApp.swift:109–115 | Use inline status text if the host lacks subtitles. Activation is a compositor request. | |
| Follow open session states live. Probe closed machines only when the menu opens, starting at Not Connected. Show Available separately from Connected. Session state wins over probe results. | MenuBarIcon.swift:88–123,162–172 | **Limit** Some tray hosts omit menu events. Skip probes without a reliable open signal. | |
| Only request `/healthz` with normal trust, no password, cookies, upgrade or redirects. Require trimmed “ok” and 200. Show certificate, refusal, unreachable or service errors. | ServerProbe.swift:44–55, ServerProbeTests.swift:41–65 | — | |
| On menu close cancel probes and discard answers. Rebuilding a closed menu never contacts machines or reads secrets. | MenuBarIcon.swift:102–107, MenuBarTests.swift:107–127 | — | |

### Passwords and certificates

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| Keep one secret per UUID outside JSON. Load off the UI thread. Missing means empty, denied or corrupt means Password Unavailable and no connection. Retry rereads. | Secrets.swift:38–74, AppModel.swift:146–159 | Use Secret Service via KWallet or GNOME Keyring. Only use memory-only storage with agreement. | |
| Ignore delayed reads after close or replacement. On editor read failure explain why. Unchanged fields, including unreadable blanks, preserve the stored password. | AppModel.swift:147–159, MachineForm.swift:59–73 | — | |
| Explicit clearing deletes a previously loaded password. Failed secret save/delete reports the operation and leaves the machine and existing credentials intact. | Secrets.swift:61–74, MachineStore.swift:79–100, SecretsTests.swift:88–100 | — | |
| On rejection focus a secure field. Require a nonempty replacement via Return or Connect, save and retry, showing storage errors inline. | StateView.swift:42–53,97–101, AppModel.swift:106–109 | — | |
| Warn before saving HTTP even offline except localhost, 127.0.0.1 and ::1. Explain screen and password exposure, TLS and Tailscale. Offer Back and explicit Connect Anyway. | ServerProbe.swift:13–15, MachineForm.swift:77–94, MachineEditor.swift:102–114 | — | |
| Accept system trust or exact SHA-256 leaf pin. Retain a known pin on same-host offline HTTPS edits across ports. Never carry it to a different host or HTTP. | Trust.swift:14–25, MachineForm.swift:82–94 | — | |
| Show host and port and selectable fingerprint on first trust. On change show Trusted and Now together. Default Trust only on first use. Require explicit Trust New Certificate. | MachineEditor.swift:75–99, StateView.swift:104–133 | — | |
| Block an unknown certificate on reconnect before sending credentials. On acceptance update the pin and reconnect without rewriting the secret. | StateView.swift:56–65, AppModel.swift:111–125, SecretsTests.swift:72–86 | — | |
| Send a nonempty password only in the Bearer header after required trust checks. Never print it or follow redirects. Reject control characters in file credentials. | MachineConnection.swift:231–245, MachineAccess.swift:18–63, ServerProbe.swift:79–88,123–126 | — | |
| Recheck trust for every separate file request, including list and drop. Avoid TLS resumption bypassing verification. A changed untrusted certificate gets no request or file bytes. | MachineAccess.swift:39–52, FileTransferTests.swift:67–101 | — | |

### Launch, quit and restore

| Check | Mac source | Linux difference | Status |
|---|---|---|---|
| Launch dark with one main window, default 1200×748, minimum 640×400. Restore size, activate and expose About, hide, minimise, zoom and quit controls. | VoxlApp.swift:34–50,144–152, MainWindow.swift:39–75 | GTK application actions. **Limit** Hide Others, Show All and Dock controls are Mac-specific. Use desktop window management. | |
| Atomically save `machines.json` with identity, address, pin, last OS, tab order and selection. Back up only a readable previous file. Load primary, backup, then empty. | MachineStore.swift:23–35,104–136 | Use `$XDG_CONFIG_HOME/voxl-client`, defaulting to `~/.config/voxl-client`. | |
| Prune missing machines, reopen only saved tabs in order, fall back to first selection and remember reported OS. Detached machines return as tabs. | AppModel.swift:20–41,127–134, LibraryTests.swift:68–76 | — | |
| With tray enabled the last window closes without quitting or disconnecting tabs. Stop hidden video. Reopening reuses sessions. Without tray, closing the last window quits. | VoxlApp.swift:53–55,118, MenuBarTests.swift:144–170 | Hold the GTK application while the tray is active. | |
| While windowless block invisible tab changes except actions that reopen a window (Add, Switch, Show All Machines and numbered selection). A minimised window still counts. | VoxlApp.swift:193–219,244–253,275–287 | — | |
| Quit stops microphone, cancels queued and active transfers and removes private partial files. Preserve open tabs for next launch. | VoxlApp.swift:119–123,151, LocalFile.swift:25–32, TransfersTests.swift:93–111 | CA+Q or Quit voxl. | |

## Ten behaviours most likely to go wrong in a port

1. **First picture.** Resize or resume a two-stripe desktop while an old draw completes. Only a whole new presentation unlocks input and cancels the timeout. A decode acknowledgement does neither.
2. **Sleeping machines.** Open the grid, then the tray, with a sleeping Mac and a closed machine. The grid reuses sockets, the tray may check health, and neither should wake a display.
3. **Closing windows.** Detach B from A/B/C, reorder C before A and close B’s window. Expect C/B/A with C selected. Closing the final main tab preserves it for reopen.
4. **Input ownership.** Hold a button in one window and open the grid from another. Release the owning session once. An idle viewer sending release-all interrupts other viewers too.
5. **Keyboard capture.** Test Ctrl+W, Alt+Tab, both Super keys and Ctrl+Alt+Escape with inhibition granted and denied. Check for stuck modifiers on return and stray repeats after choosing a tile.
6. **Clipboard races.** Paste rich text, switch tabs during the read, then copy locally. Neither a late paste nor its echo may reach the wrong destination or erase the new copy.
7. **Trust and secrets.** Edit an offline machine with a locked keyring, then change its certificate. Preserve the old password and withhold credentials from every unapproved endpoint, including file requests.
8. **App drops.** Queue a large upload, drop a second file and move the pointer. The second target was fixed at drop time. Losing the handoff still leaves a saved copy.
9. **Download publication.** Interrupt a ZIP before its final chunk and race a second download with a dangling link. No partial file, overwrite or link traversal should result.
10. **Microphone lifetime.** Switch tabs during capture, disconnect the owner, then let a delayed device or permission callback finish. Capture survives the tab switch and stays off after disconnect.
