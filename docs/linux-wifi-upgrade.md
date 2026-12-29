# Wi-Fi without a shared network (Linux)

A phone with no network in common reaches the computer over Bluetooth. The
transfer then moves to Wi-Fi (the WIFI_HOTSPOT upgrade medium), or stays on
Bluetooth if that isn't possible.

## Receiving

The computer opens a network of its own, `rqs-ap0`, beside the connection in
use, and the phone joins it. It is opened only when at least 1 MiB is left to
receive, has a random SSID and password, hands out addresses but no route or
DNS, and closes when the transfer ends.

It is opened by `rquickshare-hotspot@<user>.service`, which runs
`linux/hotspot/rquickshare-hotspot` as root with its own `wpa_supplicant` and
`dnsmasq`. No network manager is involved. A polkit rule lets the active local
user start and stop their own instance.

Requirements:

- systemd, polkit, `iw`, `iproute2`, `wpa_supplicant` (with AP support),
  `dnsmasq`
- a card that allows `managed` and `AP` together (`iw list`)
- the computer on a 2.4 GHz network or none: the AP shares the connection's
  channel

Install:

```sh
sudo install -Dm755 linux/hotspot/rquickshare-hotspot /usr/lib/rquickshare/rquickshare-hotspot
sudo install -Dm644 linux/hotspot/rquickshare-hotspot@.service /etc/systemd/system/rquickshare-hotspot@.service
sudo install -Dm644 linux/hotspot/50-rquickshare-hotspot.rules /etc/polkit-1/rules.d/50-rquickshare-hotspot.rules
# NetworkManager only:
sudo install -Dm644 linux/hotspot/90-rquickshare-hotspot.conf /etc/NetworkManager/conf.d/90-rquickshare-hotspot.conf
sudo systemctl daemon-reload
```

If a firewall drops incoming traffic, allow UDP 67 and TCP 8899 on `rqs-ap0`.
With ufw:

```sh
sudo ufw allow in on rqs-ap0 to any port 67 proto udp
sudo ufw allow in on rqs-ap0 to any port 8899 proto tcp
```

## Sending

The phone opens a network and the computer joins it through iwd, then forgets
it afterwards so iwd reconnects to the previous network. Nothing needs to be
installed, but:

- iwd must manage Wi-Fi on its own; not used when NetworkManager runs
- the user must be allowed to talk to iwd over D-Bus (group `wheel` or
  `network` with the default policy)
- with one station per card, the computer leaves its own network for the
  transfer

`RQS_NO_SEND_WIFI_UPGRADE=1` keeps sends on Bluetooth.

## Troubleshooting

The app log says why a transfer stayed on Bluetooth (`Bandwidth upgrade: …`,
`WifiJoin: …`). For the receiving side:

```sh
journalctl -u 'rquickshare-hotspot@*'
```
