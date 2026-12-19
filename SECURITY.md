# Security Policy

Yuxta streams your screen and accepts pointer input over your local network, so security bugs matter.

## Reporting a vulnerability

Please do not open a public issue. Use GitHub's private vulnerability reporting: the **Security** tab of this repository, then **Report a vulnerability**. You will get an answer within seven days.

## Design

- A new random token for every session; the server refuses connections without it.
- The server listens only on the local network address.
- One client at a time by default.
- Always over TLS, with a self-signed certificate made for your local address on first use and kept, with its private key readable only by you, in `~/.local/share/yuxta/`. Browsers need a secure page for the video decoder and the app install, so there is no plain-HTTP mode. The first time, the browser warns about the certificate; accept it once.
- Every request head must arrive within 3 s and fit in 8 KiB; at most 16 connections, 4 per address, may be that far at once.
- Nothing is exposed to the internet, and Yuxta never opens ports on your router.

## Supported versions

Only the latest release receives security fixes.
