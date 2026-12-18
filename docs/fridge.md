# The fridge screen

Argus has a Today screen meant for an always-on tablet in the kitchen: a big
clock, the weather, the family, and the house (garage door, room
temperatures, the front door). At night it goes dark to a dim clock; a
touch wakes it for a minute. When the doorbell camera sees someone, their
camera pops up full screen for 90 seconds.

## Set it up

1. On the computer (main token), click **TODAY** in the top bar, then
   **Set up**.
2. Add the family under **People**. Each person gets a colour and a role
   (adult, child or guest).
3. Under **Where the house is**, type your suburb and pick it. The forecast
   comes from [Open-Meteo](https://open-meteo.com); only the rounded
   position (about 1 km) is sent.
4. Pick the **Doorbell** camera and check the **Night** hours.
5. Add the tablet with **Phones** like any phone, then under **Devices**
   switch it from **Phone** to **Fridge**. It opens on Today with no top
   bar, and goes back to Today three minutes after anyone leaves it on the
   cameras.

Phones can be given to a person under **Devices**; that's what lets Argus
tell who is asking once voice arrives.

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
