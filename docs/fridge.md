# The fridge screen

Argus has a Today screen meant for an always-on tablet in the kitchen: a big
clock, the weather, the family and today's plans from Google Calendar, and
the house (garage door, room temperatures, the front door). At night it goes dark to a dim clock; a
touch wakes it for a minute. When someone presses the doorbell, or the
doorbell camera sees someone, their camera pops up full screen for 90
seconds (a press also chimes).

## Set it up

1. On the computer (main token), open **Settings > Family** in the
   rail.
2. Add the family under **People**. Each person gets a colour and a role
   (adult, child or guest).
3. In **Settings > House**, under **Where the house is**, type your suburb
   and pick it. The forecast comes from [Open-Meteo](https://open-meteo.com); only the rounded
   position (about 1 km) is sent.
4. In the same place, pick the **Doorbell** camera and check the **Night**
   hours.
5. Add the tablet with **Phones & tablets** like any phone, then in
   **Settings > Family** under **Devices** switch it from **Phone** to
   **Fridge**. It opens on Home with the dock instead of a rail, and goes back to Today three minutes after anyone leaves it on the
   cameras.

Phones can be given to a person under **Devices**; that's what lets Argus
tell who is asking once voice arrives.

## Google Calendar

The family keeps using Google Calendar on their phones; Argus reads the
calendars it's given every two minutes and writes new events straight back
to Google. Tap the plans on Today (or **Calendar**) for the week, to add
something, or to remove it.

Argus signs in as its own Google robot account, a *service account*. Unlike
a home-made Google app's sign-in, which runs out after 7 days until Google
reviews the app, a service account key keeps working.

1. At [console.cloud.google.com](https://console.cloud.google.com), make a
   project (any name, e.g. "Argus") and turn on the **Google Calendar API**
   (APIs & Services, Library).
2. In **IAM & Admin, Service accounts**, create a service account (no roles
   needed). Open it, then **Keys, Add key, Create new key, JSON**. A file
   downloads.

   On Google Workspace, newer organisations block keys by default. As an
   admin, open **IAM & Admin, Organization policies** with the Argus
   project selected, find **Disable service account key creation**
   (`iam.disableServiceAccountKeyCreation`, and the managed
   `iam.managed.disableServiceAccountKeyCreation` if listed), choose
   **Manage policy, Override parent's policy**, set it to **Off** and save.
   This allows keys in that one project only. You need the *Organization
   Policy Administrator* role, which a super admin can grant themselves
   on the organisation. The family calendars can stay in Gmail or
   Workspace; work Outlook can subscribe to a Google calendar's *secret
   address in iCal format* (read-only).
3. In Argus, **Settings > Calendar**: paste the whole file and
   **Connect**. Argus checks it with Google and keeps it in
   `<storage>/calendar/google.json` (readable only by Argus's user).
4. Share each calendar with the address Calendar shows
   (`…@….iam.gserviceaccount.com`): in Google Calendar on a computer, the
   calendar's **Settings and sharing, Share with specific people**, with
   **Make changes to events** (or **See all event details** for read only).
5. Back in Calendar, add each calendar by its owner's Gmail address (for
   someone's main calendar) or its **Calendar ID** (under *Integrate
   calendar* in its settings), and say whose it is. A calendar with no one
   is the family's; each person's events show in their colour.

## Lists and reminders

**Shopping · 6** (or **Lists**) on Today opens the lists. Type "milk, eggs"
to add two things; tap one to tick it off, **Clear** to drop what's ticked.
Something already on the list isn't added twice. **+ List** makes another
list (hardware, packing). A phone that belongs to someone shows their name
next to what they added. Changes show on every screen within a moment.

**Reminders** are for one person or everyone, once or repeating (every day,
weekdays, every week, every month, at the same local time). When one comes
due, Argus sends a notification to that person's phones (everyone's for a
family reminder, or if they have no phone with notifications on) and shows
it at the top of Today until someone ticks it off. A repeating one moves to
its next time when ticked, and rings again next time even if nobody did.

## Voice

Tap the round microphone on Today and talk: "add milk and eggs to the
shopping list", "what's on tomorrow?", "remind Jack about swimming at 4
every Monday", "is the garage shut?". Argus answers out loud and shows
captions of both sides; **Done** (or 30 seconds of quiet) hangs up.
While Argus talks the mic is off, so its own voice can't cut it off; tap
the card to interrupt.

To answer at once, the call is set up before the tap: the fridge keeps one
open all the time (renewed every ten minutes), and phones and computers
open one when the screen is touched (hung up after a minute unused). The
mic stays off until the tap, and an open call costs nothing until someone
talks. The browser only does this once the microphone has been allowed.

Voice uses OpenAI's realtime speech model (`gpt-realtime-2.1`, or the
cheaper `-mini`). To turn it on, make an API key at
[platform.openai.com](https://platform.openai.com/api-keys) and paste it in
**Settings > Voice**, where you can also pick the model and the voice. The key
stays on the Argus server (`<storage>/voice.json`, readable only by Argus);
the tablet sends its microphone straight to OpenAI over WebRTC, but the call
is started by Argus and every action the model asks for runs on Argus, as
the device that's talking. A phone that belongs to someone tells the model
who's speaking, so "remind me" means them.

What voice can do: read, add to and tick off lists; read, add and tick off
reminders; read the calendar and add events; the weather; and how the house
is (the garage door and room temperatures). It can't open or close the
garage door.

Cost is a rough guess until it's been measured: about US$0.50 to US$1.50
for ten minutes of talking on the full model, a third of that on mini.

### GPT-Live

**Settings > Voice > Model** also offers GPT-Live (`gpt-live-1.2`),
OpenAI's newer conversational model. It decides for itself when to talk,
and it hands lists, reminders and the calendar to a helper model
(`gpt-6-luna`, billed separately), which uses the same tools. A waiting
GPT-Live call is billed by the minute (about US 2 cents), so with it the
fridge and phones don't keep a call ready: they connect when someone
talks, a second or so later. Talking costs about US 5 cents a minute plus
the helper. GPT-Live doesn't say when it has finished a reply, so the
browser listens to the call's own sound and keeps its mic off while Argus
is audible.

### Talking over Argus on loudspeaker (trial)

Phones on loudspeaker (iPhones above all) let Argus's voice back into
their own mic, which is why the mic is off while Argus talks. With **Let
people talk over Argus on loudspeaker** on, a call goes through Argus
instead: Argus answers the phone's call, makes its own to OpenAI, and runs
the phone's mic through the doorbell's echo canceller, so the mic can stay
on. Events pass through unchanged, so everything else works as before. The
browser's own echo cancelling is off on these calls: it turns the mic
right down while sound plays, which also hides someone talking over Argus. The
phone must be able to reach Argus directly (at home, or over Tailscale).
Microphones need HTTPS (or `localhost`), the same as notifications.

## Wake word

On the fridge and on computers, say the wake word instead of tapping
Talk. Say it while Argus is talking to cut in. The screen shows
"Say “Hi Argus”" while it's listening, and chimes when it hears you.

The browser streams its microphone (16 kHz, about 32 KB/s) to Argus over
your network, and Argus listens for the wake word with a small model
(`crates/argus-detect/src/wakeword.rs`). Nothing goes to OpenAI until the
wake word starts a call. Phones keep the Talk button, since a phone
browser can't listen in the background.

Turn it on in **Settings > Voice**, under **Wake word**. Models are
[livekit-wakeword](https://github.com/livekit/livekit-wakeword) `.onnx`
files, kept in `<storage>/wakeword/`. **Get “Hey Jarvis”** fetches a
ready-made one to try. For "Hi Argus", train one once on a computer with an
NVIDIA graphics card (or an Apple-silicon Mac):

```sh
# A free LiveKit Cloud project makes the practice speech.
curl -sSL https://get.livekit.io/cli | bash
lk cloud auth && lk app env -w
set -a && source .env.local && set +a

uv tool install --python 3.13 "livekit-wakeword[train]"
mkdir hi-argus && cd hi-argus
livekit-wakeword setup --wakeword "hi argus" --eval   # downloads ~4 GB once
livekit-wakeword train --wakeword "hi argus" --type standard
livekit-wakeword eval --wakeword "hi argus"
```

This takes about 15 minutes on a recent GPU. Upload the `hi_argus.onnx` it
writes with **Upload a model…**. **Wakes: Only when sure** cuts false
wake-ups (the TV, conversation); **Easily** helps if it misses you.

Browsers keep audio paused until the page is touched once after loading,
so touch the fridge screen once after it starts (Fully Kiosk can also be
set to allow autoplay).

## Doorbell

Argus reads a Reolink doorbell's button straight from the camera: it asks
the camera's HTTP API (`GetEvents`, the `visitor` state) twice a second,
with the same login Argus already uses for it. No Home Assistant, cloud or
app is involved. A press:

- records a **ring** event on the doorbell camera (it shows on the
  timeline and in Events),
- saves stills of the moment,
- chimes on the fridge and pops the doorbell up full screen,
- sends every phone a "Someone's at the door" push that opens the replay.

Presses within 10 seconds count as one ring. **Settings > House >
Doorbell** says whether the camera reports presses; older firmware that
doesn't still gets the "someone's there" pop-up from detection.

## Faces

Argus can put a name on the person at the front door ("Sarah is at the
door") instead of "Someone's at the door". Only people in the household are
recognised; nobody else is ever saved.

1. **Set up > Family > Faces > Download models.** Argus fetches two models
   from GitHub (about 260 MB): RetinaFace mv2 (MIT) finds faces and AuraFace
   (Apache 2.0) turns each face into a fingerprint. They land in
   `<storage>/faces/`.
2. **Teach each face.** On the fridge, tap a person on the Family card; on a
   phone, open *Your face*; an admin can use *Edit > Teach face*. The screen
   asks for six angles (straight, both sides, up, down, straight) and saves
   when they're all in.
3. **Pick cameras.** By default only the doorbell camera looks for faces. Add
   the porch or driveway under Faces.

When a person event starts on one of those cameras, Argus checks a few
stills, writes `events/<id>/who.json` and a small face crop, and the doorbell
push waits up to 4 s for a name. Levels: *sure* (name), *probably*
("Probably Sarah", with a Yes button on the fridge) or *unknown*. Tapping
"Yes, it's …" or "Not …" teaches Argus. Activity rows show the name too.
*Forget face* deletes a person's fingerprints and crops.

## Voices

On the fridge, Argus can tell who is talking, so "remind me to call Nana"
goes on the right person's reminders and "add it to my list" knows whose.

1. **Set up > Family > Voices > Download model.** CAM++ (3D-Speaker,
   Apache 2.0, about 30 MB) from GitHub, into `<storage>/voices/`. It runs
   on the CPU, about 50 ms per sentence.
2. **Teach each voice.** On the fridge, tap a person on the Family card and
   choose *Voice*; on a phone, *Your voice*; an admin can use *Edit > Teach
   voice*. They read three short sentences; Argus checks each one (too
   quiet, too short, someone else) before keeping it.

It works on the wake-word stream (so the wake word has to be on): while a
call is on, or for 20 s after "Hi Argus", each stretch of speech is matched
against the taught voices. The fridge's call card shows the name, and the
voice tools treat "me" as that person for two minutes. Nothing said is
kept, only the three enrolment recordings (in `voices/clips/`, deleted with
*Forget voice*). A voice is never a password: the garage stays off for
voice.

## Tablet

A Samsung Galaxy Tab A11+ (or any Android tablet) running
[Fully Kiosk Browser](https://www.fully-kiosk.com) pointed at the Argus
address works well: set its screen to turn off with no motion, wake on
motion with the front camera, and keep the battery at 80% with Samsung's
battery protection.

## API

`GET /api/home`, `PUT /api/home/settings`, `POST /api/home/people`,
`PUT|DELETE /api/home/people/{id}`, `GET /api/home/places?q=`,
`GET /api/weather` and `PUT /api/devices/{id}`. See
`crates/argus-server/src/home.rs`.

Lists: `GET|POST /api/lists` (`?after=version` long-polls),
`PUT|DELETE /api/lists/{id}`, `POST /api/lists/{id}/items`,
`PUT|DELETE /api/lists/{id}/items/{item}`, `POST /api/lists/{id}/clear`.
Reminders: `GET|POST /api/reminders`, `PUT|DELETE /api/reminders/{id}`.
See `crates/argus-server/src/lists.rs` and `reminders.rs`. Other agents use
these and the calendar over MCP: see [assistants.md](assistants.md).

Voice: `GET /api/voice`, `PUT /api/voice/settings` (main token only),
`POST /api/voice/call` (an SDP offer in, the answer out) and
`POST /api/voice/tool`. See `crates/argus-server/src/voice.rs`.

Wake word: `GET /api/wake`, `PUT /api/wake/settings`,
`PUT|DELETE /api/wake/models/{name}`, `POST /api/wake/models/{name}/fetch`
(main token for changes) and `GET /api/wake/listen` (WebSocket: 16 kHz
s16le audio in, `{"wake": …}` out). See `crates/argus-server/src/wake.rs`.

Doorbell: `GET /api/doorbell` (camera, whether presses are supported, the
last ring, any error). See `crates/argus-server/src/doorbell.rs`.

The calendar: `GET /api/calendar`, `PUT|DELETE /api/calendar/key`,
`POST /api/calendar/calendars`, `PUT|DELETE /api/calendar/calendars/{id}`,
`GET|POST /api/calendar/events`, `PUT|DELETE
/api/calendar/events/{calendar}/{id}`. See
`crates/argus-server/src/calendar.rs`.
