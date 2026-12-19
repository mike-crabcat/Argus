# Zigbee

Argus runs its own Zigbee network. It has nothing to do with any other
Zigbee network or Home Assistant in the house. Devices join it fresh.

```text
SLZB-06MG26U ──Ethernet, tcp :6638──▶ Zigbee2MQTT ──MQTT 127.0.0.1:1884──▶ Argus
 (coordinator)                         (sidecar)                    (its own broker)
```

- **Coordinator:** an SMLIGHT SLZB-06MG26U (EFR32MG26, EmberZNet firmware),
  on PoE. It runs the Zigbee radio and exposes it as a TCP socket.
- **Zigbee2MQTT:** drives the coordinator, and knows how to talk to
  thousands of device models. It runs as a container next to Argus.
- **Argus's MQTT broker:** Zigbee2MQTT only speaks MQTT, so Argus runs a
  small broker of its own on `127.0.0.1:1884` (loopback only, no login; not
  1883, so it never clashes with another broker). It keeps retained
  messages in `<storage root>/zigbee/retained.json`, so it knows the device
  list again after a restart. There is no separate broker to run.
- **Argus:** writes Zigbee2MQTT's `configuration.yaml` from `[zigbee]`. It
  keeps every device's state and availability, and sends pairing, rename,
  remove and set requests.

## Setting up the coordinator (once)

1. Plug it into a PoE switch port. Put it central, and a metre or two from
   Wi-Fi access points, the workstation and any other Zigbee radio.
2. Give its MAC a DHCP reservation in the router (for example
   `192.168.100.60`).
3. Open its web page (the IP, or `http://slzb-06.local`):
   - **Settings and Tools → Firmware update:** update the core (ESP32)
     firmware first, then the Zigbee radio firmware, to the latest
     **EmberZNet coordinator** build (not Thread or router).
   - **Mode:** **Zigbee Coordinator**, connected over **LAN/Ethernet**.
     The socket port is **6638**.
   - **Network:** use Ethernet and turn its Wi-Fi off.
   - **Security:** set a password for the web page. The 6638 socket has no
     login, so keep the coordinator on the LAN only.

Only one program may use the coordinator. Nothing but Argus's Zigbee2MQTT
should connect to it. Ignore any "new Zigbee device discovered" offers from
other software.

## Turning it on

1. Add to `argus.toml`:

   ```toml
   [zigbee]
   coordinator = "tcp://192.168.100.60:6638"
   channel = 25
   ```

   Pick a channel that no other Zigbee network nearby uses (check the other
   network's settings; don't change them). Channels 15, 20 and 25 sit
   between the usual Wi-Fi channels. The channel is fixed when the network
   is created. Changing it later means pairing every device again.

2. In `~/argus-deploy/.env`, add `COMPOSE_PROFILES=zigbee`. Then:

   ```sh
   deploy/install.sh   # compose.yaml, Zigbee2MQTT's data directory
   docker restart argus   # it reads argus.toml only when it starts
   docker compose --project-directory ~/argus-deploy --env-file ~/argus-deploy/.env up -d
   ```

   (`compose up` doesn't restart a running Argus for a changed
   `argus.toml`, hence the restart.) Argus writes
   `<storage root>/zigbee2mqtt/configuration.yaml`. Zigbee2MQTT waits
   for that file (its log says so until it's there), then starts, creates the network and adds its keys to that file. **Back the
   file up** after this first start: without the keys, every device has to
   be paired again.

3. Check it:

   ```sh
   docker exec argus argus -c /etc/argus/argus.toml zigbee status
   ```

## Pairing a device

In the app (main token): **Zigbee devices** in Settings, then **Start pairing**.
The network stays open for about four minutes, with a countdown; new
devices appear under "New devices" as they join and are interviewed, with
a **Name it** button once they're paired. Each paired device has **Rename**
and **Remove** (and **Force remove** if it doesn't answer).

From the command line:

```sh
docker exec argus argus -c /etc/argus/argus.toml zigbee pair --seconds 120
```

Put the device in pairing mode now (usually: hold its button, or power-cycle
a bulb a few times). Then run `zigbee status` again until it shows up with
no "still pairing". Pair mains-powered devices (plugs, bulbs) first, nearest
the coordinator first: they repeat signals for the battery devices further
away. To stop early, run `argus zigbee stop-pairing`.

Zigbee2MQTT's own web page is at `http://127.0.0.1:8099` on the
workstation, for details Argus doesn't show yet (network map, firmware
updates). Reach it from another machine with
`ssh -L 8099:127.0.0.1:8099 workstation`.

## API

- `GET /api/zigbee`: the bridge (online, pairing, version, channel),
  every device with its latest state and availability, recent joins
  (`joined`, `interviewing`, `paired`, `failed`, `left`), the last request
  Zigbee2MQTT refused, a `version` and the server's `now_ms`.
  `?after=VERSION` waits up to 25 s for a newer version (the app's panel
  long-polls this way).
- `POST /api/zigbee/permit_join` `{"seconds": 120}` (0 stops pairing).
- `PUT /api/zigbee/devices/{ieee}` `{"name": "Laundry door"}`.
- `DELETE /api/zigbee/devices/{ieee}` (`?force=1` for a device that's gone).
- `POST /api/zigbee/devices/{ieee}/set`, for example `{"state": "ON"}`.

Sensor readings (see [Sensors](#sensors)):

- `GET /api/sensors`: every device with what it can report (`kinds`),
  its latest reading in fixed units (°C, %, hPa, W; contacts, motion,
  leaks and switches as true or false), when it was heard (`updated_ms`)
  and its `status` (`fresh`, `stale`, `offline` or `unknown`), plus the
  thresholds and the comfort band. `?after=VERSION` long-polls like
  `/api/zigbee`.
- `GET /api/sensors/{ieee}/history?kind=temperature&hours=24` (or `from`
  and `to` in Unix ms): `points` as `[ms, value]`, oldest first.

Any token can read. Changes need the main token.

## Sensors

Argus keeps every device's latest reading and a history of each value in
`sensors.db` under the storage root. A value is written when it changes,
and every 15 minutes while it doesn't. History older than `keep_days` is
deleted daily. The floor-plan map uses this to show room temperatures.

```toml
# Optional; these are the defaults.
[sensors]
stale_minutes = 75   # older readings show grey with their age
offline_hours = 6    # older readings show as offline
keep_days = 90
cold_below = 19.0    # rooms outside 19-25 °C are tinted on the map
warm_above = 25.0
hot_above = 30.0     # hot rather than warm
```

## What Argus changes in Zigbee2MQTT's file

Argus writes the file only if it isn't there. After that, it changes only
`serial.port`, when `[zigbee] coordinator` changes, and adds
`advanced.last_seen: epoch` if the file has no `last_seen`, so each
reading carries the time the device was heard. Restart the
`argus-zigbee2mqtt` container after either. Everything else in the file
belongs to Zigbee2MQTT. Its Home Assistant discovery is off.
