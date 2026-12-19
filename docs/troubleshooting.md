# Troubleshooting

Start with `yuxta doctor`: every failed check prints the command that fixes it.

## The device cannot open the page

- Both must be on the same network. `yuxta doctor` shows the PC's local address.
- A firewall may block the port. With ufw: `sudo ufw allow from 192.168.1.0/24 to any port 7420 proto tcp` (use your own network, as `yuxta doctor` prints it).
- Some routers isolate Wi-Fi clients from each other ("AP isolation" or "client isolation"); turn it off.

## No hardware encoding

Install the VA-API driver for your GPU and check with `vainfo` (`sudo pacman -S libva-utils`). Yuxta falls back to software encoding, which uses more CPU.
