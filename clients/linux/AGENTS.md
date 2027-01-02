# Working on voxl for Linux

A native GTK 4 / libadwaita client with everything the Mac app (`../macos`) does, plus sound and
what this fork's browser client adds: camera, direct connection, exact text, displays and sizes,
statistics, Copy for AI and waking machines (`ui/session_settings`, `display.rs`, `camera.rs`).
First target: CachyOS, KDE Plasma on Wayland, Nvidia. It must also run on Ubuntu 24.04's
GTK 4.14 and libadwaita 1.5, so don't raise those feature versions.

- **The Mac app is the specification.** Read `../macos/README.md` ("Behaviour worth knowing")
  and the Swift files your module names, tests included, and match behaviour, edge cases and
  wording (say "this computer" for "this Mac"). Shortcuts: see below. The server is
  `../../src`, the browser client `../../web/src`.
- `core` has no UI and no system libraries: builds and tests on any Linux machine or Mac.
  `app` has GTK on the main thread, and never blocks it. `core` never names GTK.
- **One owner per file.** Change only the files your task gives you, plus new files beside
  them. The signatures already there are the contract other people build on: keep them. If one
  has to change, make the smallest compatible change and say so in your report. Small additions
  (a new method) to someone else's file are fine if you can't do without; list them.
- `app/src/session.rs` and `model.rs` glue it together: read them first.
- Other parts are stubs until their owners finish. `git merge linux-client` (locally) or
  `git pull fork linux-client` picks up what has landed.
- Short, plain code and comments like the Swift ones. No `unwrap` on anything from the network,
  the disk or another program. Unit tests for logic, no tests that only repeat the code.
- Never log or print passwords, clipboard contents or file contents.
- `cargo fmt`, `cargo clippy --all-targets` without new warnings in your files, `cargo test`.

## Home

The app starts on the overview with no machine open, and closing the last tab goes back there
(`AppModel::is_home`). Unlike the Mac app, it only reopens the last tabs if the user turns that
on in the menu (`reopen_tabs`).

## Shortcuts

Linux has no Command key to keep for the app, and everything typed belongs to the machine. So
while a machine has the keyboard the app takes only these, and sends everything else, also
Ctrl+W, Alt+Tab and Super (`zwp_keyboard_shortcuts_inhibit_manager_v1`):

| Keys | |
| --- | --- |
| Ctrl+Alt+1–9 | tab |
| Ctrl+Alt+Left/Right | previous, next tab |
| Ctrl+Alt+T | add a machine |
| Ctrl+Alt+K | switcher |
| Ctrl+Alt+O | show all machines |
| Ctrl+Alt+L | files |
| Ctrl+Alt+M | microphone |
| Ctrl+Alt+C | camera |
| Ctrl+Alt+S | session settings |
| Ctrl+Alt+U | sharpen |
| Ctrl+Alt+F | full screen |
| Ctrl+Alt+Return | move to a window of its own, or back |
| Ctrl+Alt+W | close the tab |
| Ctrl+Alt+Escape | let go of the keyboard, or take it again |
| Ctrl+Alt+Q | quit |

They're GTK actions `win.*`/`app.*` in `ui/window.rs`, with `input.rs` deciding what it
passes on. For a Mac, this computer's Ctrl sends Control, Super sends Command and Alt Option.
Ctrl+V (and Ctrl+Shift+V) pastes this computer's clipboard; for a Mac it also becomes ⌘V, as the
browser client does.

## Testing

`./test-desktop.sh target/debug/voxl-client` runs it on a private virtual KDE desktop, and
`SHOT=/tmp/x.png` takes a picture of that. **Never** run the client, or any test, on the user's
real display, clipboard, sound, browser or passwords, and leave the user's voxl on ports 6901
and 16902 alone: start your own server from `../../target` on another port, on a private Xvfb
(its own number; never touch other `/tmp/.X*` files). Remove your temporary files and stop
what you started. Ask for nothing: decide, and say what you decided.
