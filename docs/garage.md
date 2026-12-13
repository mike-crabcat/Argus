# Garage door

Argus can open and close the garage door from any signed-in device, using
two Zigbee devices on its own network (see [zigbee.md](zigbee.md)) and the
garage camera:

- **A switch that pulses the opener.** The opener only toggles: one pulse
  starts the door, another stops it, the next reverses it.
- **A contact sensor on the door.** It only knows "shut" or "not shut".
- **The garage camera, with Argus's detection running on it.** It watches
  the doorway before and during a close.

## What it does

The app never shows "toggle". The Garage pill in the top bar shows the
door's state (`closed`, `open 14m`, `opening`), and its panel has one
button named by what it will do:

| Door | Button | |
| --- | --- | --- |
| Closed | **Hold to open** | Hold for a second; a tap does nothing. |
| Opening / Closing | **Stop** | One more pulse. |
| Open | **Hold to close** | The close is *armed* (below). |
| Close waiting | **Cancel close** | |

Argus pulses only when the sensor says the door isn't already where you
asked for it, so "close" on a shut door does nothing. Between "shut" and
"not shut" it keeps time against `travel_seconds`, so it can show opening
and closing, and say when something didn't happen:

- **Didn't open:** pulsed, but the sensor didn't change within
  `start_seconds`.
- **Didn't close:** pulsed, but not shut within the travel time plus 10 s.

Moves that Argus didn't ask for (the wall button, a car remote) are
noticed from the sensor and logged as "Wall button or remote".

## Closing safely

The opener has no safety beam, so the camera check is the only thing
watching the doorway. A close is never blind:

1. **It waits for an empty doorway.** A close is armed, then fires once
   detection has shown no person or animal (`block`) in the doorway zone
   (`doorway`) for `clear_seconds`. If that doesn't happen within
   `arm_seconds` (2 min), the close is dropped and the panel says why.
2. **No camera, no close.** Without fresh detections from the garage
   camera (camera offline, detection off or behind by more than
   `detect_max_age_seconds`), Argus doesn't close the door, by hand or by
   auto-close. Opening still works. Use the wall button.
3. **Someone walks in while it closes:** Argus pulses once more, which
   stops most openers, logs "Stopped" and sends a notification.
   *Check once that a pulse mid-close stops your opener rather than
   reversing it.*

There's no override in the app. If detection is wrong about someone being
there, use the wall button.

Detection must run on the garage camera: list it in `[detect] cameras` (or
leave that empty for all), with a model.

## Notifications

All garage notifications share one tag, so a newer one replaces the older
one. Tapping one opens the garage panel (`/?garage=1`). They never move
the door themselves.

- **Still open** after `left_open_minutes`, then every `repeat_minutes`.
- **Opened at night** (in `night` hours) by the wall button or a remote.
- **Didn't open, didn't close, stopped closing.**
- **Closes in 2 min** before an auto-close, and "auto-close gave up".
- **Device offline:** the sensor or switch, after 10 minutes.

"Keep open 1 h" and "Keep open until morning" (06:00) pause the left-open
alerts and auto-close.

## Auto-close (off unless set)

- `auto_close_at = "22:00"`: close if still open at that local time (for an
  hour after it, so a restart doesn't skip it).
- `auto_close_empty_minutes = 30`: close once it's been open that long with
  no person seen by the garage camera for as long.

Both warn `auto_close_warn_minutes` (2) before, and both wait for an empty
doorway like any close. After an auto-close fails, it doesn't try again
until the door has been shut.

## The log

Every move is logged with who or what did it: a phone's name, "Computer"
(the main token), "Auto-close", or "Wall button or remote". A still from
the garage camera is taken 2 s into each move and kept on local disk in
`<storage root>/garage/stills/`, with the last 300 log entries in
`<storage root>/garage/state.json`. Stills are served only to signed-in
devices.

## Setting it up

1. Pair the switch and the sensor (Zigbee panel), and name them.
2. Check what they report in the Zigbee panel: the switch's setting is
   usually `state` (`ON`/`OFF`), and a contact sensor's `contact` is `true`
   when shut. If your switch turns itself off (an "inching" setting), set
   `send_off = false`.
3. Add to `argus.toml` and restart Argus:

   ```toml
   [garage]
   switch = "Garage relay"
   sensor = "Garage door contact"
   camera = "garage"
   travel_seconds = 15
   doorway = [0.2, 0.1, 0.8, 1.0]   # left, top, right, bottom, as fractions
   ```

4. Time the door with a stopwatch and set `travel_seconds`.
5. Draw the doorway zone generously: anything in it blocks a close. A car
   parked in the zone doesn't, unless you add `"vehicle"` to `block`.

Every option, with its default, is in `argus.example.toml`.

## API

Any token (the main one or a phone's):

- `GET /api/garage`: the state, doorway check, settings and last 30 log
  entries. `?after=V` waits up to 25 s for a change.
- `POST /api/garage/open`, `/close`, `/stop`, `/cancel`: 200 with the new
  state, or 409 with the reason it can't (e.g. "The door isn't closed.").
- `POST /api/garage/snooze` with `{"minutes": 60}` or
  `{"until": "morning"}`; `DELETE /api/garage/snooze`.
- `GET /api/garage/stills/{id}`: a log entry's still.
