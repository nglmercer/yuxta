# Security Policy

Yuxta streams your screen and accepts pointer input over your local network, so security bugs matter.

## Reporting a vulnerability

Please do not open a public issue. Use GitHub's private vulnerability reporting: the **Security** tab of this repository, then **Report a vulnerability**. You will get an answer within seven days.

## Design

- A new random token for every session; the server refuses connections without it.
- The server listens only on the local network address.
- One client at a time by default.
- Optional TLS with a self-signed certificate (`--tls`).
- Nothing is exposed to the internet, and Yuxta never opens ports on your router.

## Supported versions

Only the latest release receives security fixes.
