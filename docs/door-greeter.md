# The door greeter

When someone rings the doorbell and nobody from the house gets there
first, Argus answers through the doorbell's own speaker. It asks who they
are and why they're here, asks them to look at the camera if it can't see
their face, and tells the house on the fridge (out loud) and on phones.
The house answers with a tap: Coming, Leave it at the door, Can't come
now, or Hang up.

Turn it on in **Set up > House > Door greeter**. It needs an OpenAI key
(Set up > Voice) and a Reolink doorbell chosen as the doorbell.

## How the sound gets there

- **Listening:** the doorbell's microphone already reaches Argus as AAC
  in its live stream. Argus decodes it, takes its own voice back out
  (below) and streams it to OpenAI's Realtime API over a WebSocket. The
  key stays on the server.
- **Talking:** Reolink doorbells have no RTSP or ONVIF back-channel, so
  Argus speaks Reolink's own protocol on port 9000 (as the Reolink app
  does): log in, open a talk session, send IMA ADPCM at 16 kHz.

## Talking and listening at once

Visitors can talk over Argus, and it stops. The doorbell's speaker is
next to its mic, so:

1. Argus records exactly what it played, measures how long the echo takes
   to come back, and runs WebRTC's AEC3 echo canceller over the mic.
2. While Argus talks, it only counts the visitor as interrupting after
   sustained speech clearly louder than the echo that's left. Then it
   stops the speaker and tells OpenAI how much of its reply was heard.
3. A turn heard while Argus was talking that is mostly Argus's own recent
   words is dropped instead of answered.

Every step is a setting under "Talking and listening". Turning "Visitors
can talk over Argus" off makes Argus deaf while it talks instead.

## Privacy

- Visitors are never enrolled: their face is compared with the
  household's and kept only with the ring event, as before.
- What was said is saved with the ring (`events/{id}/greeter.json`) and
  goes when the event goes; it can be turned off.
- The model gets only door tools (look at the visitor, tell the house,
  hang up) and is told never to say who lives here or whether anyone is
  home. It says it's an automated assistant.

## Testing the doorbell

```
argus doorbell ability            # logs in, prints what the speaker takes; silent
argus doorbell listen --seconds 5 # records the mic; silent
argus doorbell talk-test          # plays beeps at the door and records the mic
argus doorbell talk-test --say "Hello, this is a test." --volume 70
```

`talk-test` makes a sound at the front door. It writes `sent.wav`,
`mic.wav`, `clean.wav` and `report.txt` to
`~/argus-captures/DATE/talk-test-TIME/` (never the repository) and says
whether the mic stays on while the speaker plays, how loud and late the
echo is, and how much the canceller removes.
