# Garage door

Argus can open and close the garage door from any signed-in device, using
two Zigbee devices on its own network (see [zigbee.md](zigbee.md)) and the
garage camera:

- **A switch that pulses the opener.** The opener only toggles: one pulse
  starts the door, another stops it, the next reverses it. It can be one
  channel of a multi-channel switch; Argus only ever switches that
  channel, and the Zigbee panel can't switch it (the others work as
  before).
- **A contact sensor on the door.** It only knows "shut" or "not shut".
- **The garage camera, with Argus's detection running on it.** It watches
  the doorway before and during a close.

## What it does

The app never shows "toggle". **Garage door** in Settings (the rail on a
computer, the initial on a phone, the dock on the fridge) shows the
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
"not shut" it keeps time against the travel time the door test measured,
so it can show opening and closing, and say when something didn't happen:

- **Didn't open:** pulsed, but the sensor didn't change in time (a few
  seconds more than the door test saw).
- **Didn't close:** pulsed, but not shut within the travel time plus 10 s.

Moves that Argus didn't ask for (the wall button, a car remote) are
noticed from the sensor and logged as "Wall button or remote".

## Closing safely

The opener has no safety beam, so the camera check is the only thing
watching the doorway. A close is never blind:

1. **No door test, no close.** Until the door test (below) has passed,
   Argus only opens the door. Changing the switch, the sensor or the
   camera needs a new test.
2. **It waits for an empty doorway.** A close is armed, then fires once
   detection has shown nothing that blocks a close (people and animals,
   unless you change it) in the doorway zone for 3 s. If that doesn't
   happen within 2 min, the close is dropped and the panel says why.
3. **No camera, no close.** Without fresh detections from the garage
   camera (camera offline, detection off or more than 5 s behind), Argus
   doesn't close the door, by hand or by auto-close. Opening still works.
   Use the wall button.
4. **Someone walks in while it closes:** Argus pulses once more, which
   stops most openers, logs "Stopped" and sends a notification. The door
   test checks what your opener does with that pulse; if it keeps
   closing, Argus doesn't rely on it.

There's no override in the app. If detection is wrong about someone being
there, use the wall button.

Detection must be set up (`[detect]` with a model in argus.toml). Picking
the garage camera in the setup turns detection on for it, even if
`[detect] cameras` doesn't list it (it then feeds only the doorway check,
not events).

## Notifications

All garage notifications share one tag, so a newer one replaces the older
one. Tapping one opens the garage panel (`/?garage=1`). They never move
the door themselves.

- **Still open** after the minutes you set, then every 30 min.
- **Opened at night** (in the hours you set) by the wall button or a
  remote.
- **Didn't open, didn't close, stopped closing.**
- **Closes in 2 min** before an auto-close, and "auto-close gave up".
- **Device offline:** the sensor or switch, after 10 minutes.

"Keep open 1 h" and "Keep open until morning" (06:00) pause the left-open
alerts and auto-close.

## Auto-close (off unless set)

- **At a set time** (e.g. 22:00): close if still open at that local time
  (for an hour after it, so a restart doesn't skip it).
- **When the garage is empty** (e.g. 30 min): close once it's been open
  that long with no person seen by the garage camera for as long.

Both warn 2 min before, and both wait for an empty doorway like any
close. Neither runs before the door test has passed. After an auto-close
fails, it doesn't try again until the door has been shut.

## The log

Every move is logged with who or what did it: a phone's name, "Computer"
(the main token), "Auto-close", or "Wall button or remote". A still from
the garage camera is taken 2 s into each move and kept on local disk in
`<storage root>/garage/stills/`, with the last 300 log entries in
`<storage root>/garage/state.json`. Stills are served only to signed-in
devices.

## Setting it up

Everything is set up in the app, from the computer (the main token).
Phones see the settings but can't change them. There's no `[garage]` in
argus.toml any more; an old one stops Argus with a message saying so.

1. **Pair the switch and the door sensor** in the Zigbee panel and name
   them. Once a switch and a contact sensor are paired, Settings shows
   **Garage door · set up**.
2. **Devices.** Pick the switch and, for a multi-channel switch, the
   channel wired to the opener. Each channel shows its value now. Pick
   the door sensor; open the door at the wall to see its row change.
3. **Doorway.** Pick the camera (detection turns on for it at once) and
   drag the doorway zone on the live picture. Be generous: anything in it
   blocks a close. What detection sees is drawn live, with the check a
   close would make. Choose what blocks a close (people and animals by
   default; a parked car doesn't unless you add vehicles). **Save and
   test** saves the settings.
4. **Test, with you watching.** Argus opens the door (you tap "It's fully
   open", which sets the travel time), starts a close and pulses again
   halfway, asks what the door did (stopped, went back up, kept closing),
   opens it fully again if it stopped part-way, and closes it. Until this
   passes, Argus doesn't close the door.
5. **Alerts and auto-close.** The name, left-open and night alerts, and
   auto-close (off unless you turn it on).

Later, **Settings** in the garage panel shows each part with **Change**
(or **Run again** for the test), the history of changes, **Undo last
change** and **Remove garage door** (which keeps the log and stills).
Every change applies at once, without restarting Argus, but not while the
door moves, a close waits or the test runs.

The settings, the test's result and the history are in
`<storage root>/garage/settings.json`.

## API

Any token (the main one or a phone's):

- `GET /api/garage`: the state, doorway check, settings and last 30 log
  entries. `?after=V` waits up to 25 s for a change.
- `POST /api/garage/open`, `/close`, `/stop`, `/cancel`: 200 with the new
  state, or 409 with the reason it can't (e.g. "The door isn't closed.").
- `POST /api/garage/snooze` with `{"minutes": 60}` or
  `{"until": "morning"}`; `DELETE /api/garage/snooze`.
- `GET /api/garage/stills/{id}`: a log entry's still.

Setting it up: `GET /api/garage/settings` (any token: the settings, the
test's result, the history, and the switches, channels, sensors and
cameras to pick from); with the main token only, `PUT` (save and apply)
and `DELETE` it, `POST /api/garage/settings/undo`, `POST /api/garage/test`
with `{"step": "start" | "opened" | "stop_check" | "answer" | "reopen" |
"reopened" | "close"}` (`"stop"` with `answer`), `DELETE /api/garage/test`.
`GET /api/garage/detections/{camera}` shows what detection sees (`POST`
turns it on for that camera).
