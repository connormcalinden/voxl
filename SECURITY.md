# Security

## Reporting a vulnerability

Report vulnerabilities privately on GitHub: open the repository's **Security** tab and
choose **Report a vulnerability**
([direct link](https://github.com/tembo/voxl/security/advisories/new)). Please don't
open a public issue. Say which version (`voxl --version`) and platform you found it on,
and how to reproduce it. We'll confirm we got it and keep you posted while we fix it.

## Supported versions

Fixes go into the latest release, so upgrade to get them.

## What voxl protects, and what it leaves to you

Whoever signs in to voxl gets the desktop it streams: they see the screen and, unless
voxl runs with `--read-only`, type, click, use the clipboard and move files. So:

- **Login:** on by default. Every request needs the password except the page's scripts
  and assets and `/healthz`. Without `--basic-auth-password` or `VOXL_PASSWORD`, voxl
  makes up a random 128-bit one when it starts. A `?token=` link carries the password,
  so treat the link like the password. `--enable-basic-auth=false` turns the login off;
  only do that behind a proxy that signs people in itself.
- **TLS:** voxl serves plain HTTP. Away from localhost, put it behind a TLS proxy or an
  SSH tunnel, or the password and the stream cross the network unencrypted.
- **Listen address:** on Linux voxl listens on `0.0.0.0`, since a VM's display usually
  sits behind its platform's proxy. On macOS and Windows, where it streams your own
  screen, it listens on `127.0.0.1`, as does the experimental `--backend portal` for a
  Linux desktop. `--addr` changes either.
- **The UDP port:** unless `--quic=false` is given, voxl also listens on UDP on the same
  address and port, for video and sound over QUIC. That connection is always encrypted.
  It carries nothing until the viewer presents a random key, which voxl hands to a
  signed-in viewer over the WebSocket and which works once and for 30 seconds. A key can't
  sign in, and input, files and the clipboard don't go this way. The viewer learns the
  certificate and the key over the WebSocket, so on an unencrypted page away from
  localhost QUIC adds no protection. Behind a reverse proxy, video and sound can go
  straight to the viewer and not through the proxy; use `--quic=false` if everything has to
  pass it. To make the connection, voxl tells signed-in viewers, read-only ones included,
  this machine's private and VPN addresses.
- **Other sites:** voxl only answers requests for an IP address, `localhost` or a host
  `--allowed-hosts` names, and turns away browsers' requests from other sites' pages
  unless `--allowed-origins` names them. That keeps out DNS rebinding and pages that
  open a WebSocket to voxl.
- **Files:** the Files panel only reaches `--files-root` (`$HOME` by default); nothing
  outside it is reachable. `--file-transfers=none` turns transfers off.
- **Watch-only viewers:** `--read-only` refuses input, clipboard writes, the
  microphone, uploads and resizing. It also refuses the virtual display and the list of
  machines to wake.
- **Diagnostics:** `/diagnostics` and **Copy for AI** need the login, and read-only
  viewers can use them. They hold voxl's settings and its last 200 log lines, with
  passwords, tokens, addresses and names taken out. That is done by pattern and can miss
  something, so read a report before you publish it. voxl never sends one anywhere.
- **The tray icon:** a viewer in control of the desktop can use its menu, like anything else on
  that desktop. It can't change the address, the port or the login.
- **Waking machines:** a signed-in viewer can change the list in `peers.json`, wake the
  machines in it and see whether they answer. For that, voxl connects to the addresses in
  the list, so such a viewer can find out which addresses and ports on this machine's
  network are open. A wake packet only turns a machine on; it carries no password and
  gives no access.
- **The virtual display (macOS):** any viewer that can control the Mac can add one. It
  stays for up to 30 seconds after they disconnect.
