# Assistants

Another agent of yours (one you message on WhatsApp, say) can use Argus
much as you would. Argus is an [MCP](https://modelcontextprotocol.io)
server, so any agent that can connect to one gets Argus's tools.

## Connect one

1. On the computer (main token), open **Settings > Assistants**, type the
   agent's name and click **Add assistant**.
2. Copy the **Address** (`https://<your Argus>/api/mcp`) and the
   **Authorization header** (`Bearer <key>`) into the agent's MCP settings,
   as an HTTP ("streamable HTTP") server. The key is shown once: Argus keeps
   only a hash of it. If it's lost, remove the assistant and add it again.
3. Switch off anything it shouldn't do. Switches work at once, though an
   agent may go on listing a tool it's then refused until it next asks what
   there is.

If other people can talk to the agent, tell it to offer Argus only in chats
you trust: Argus can't tell who is asking through it.

**Remove** stops the key at once.

## What it can do

| Switch | Tools |
| --- | --- |
| (always) | `about_home`: the time, the family, names of calendars, lists and cameras |
| See the calendar | `get_agenda` |
| Change the calendar | `add_event`, `change_event`, `remove_event` |
| See lists and reminders | `get_lists`, `get_reminders` |
| Change lists and reminders | `add_to_list`, `tick_off`, `remove_from_list`, `add_reminder`, `change_reminder`, `remove_reminder` |
| See activity and the daily brief | `get_activity`, `get_activity_picture`, `get_brief` |
| Look at any camera | `look_at_camera` |
| See sensors and the garage door | `get_house` (with the weather) |

There are no tools for moving the garage door, settings, saved faces and
voices, or what visitors said at the door, and an assistant's key opens
nothing else in Argus's API.

What it changes, and each picture it looks at, is listed under it in
**Settings > Assistants**. Things it adds to a list show its name, and events
it adds say "Added by ... through Argus" in Google Calendar.

## For the agent's developer

* `POST /api/mcp`, one JSON-RPC message per request, answered with plain
  JSON. No sessions and no `GET` stream; protocol versions 2025-03-26 to
  2025-11-25 (`initialize`).
* Answers are JSON in a text block. Pictures follow as a JPEG image block, at
  most 1280 pixels on the longer edge. What goes wrong comes back as a tool
  result with `isError`.
* All times are the house's local time.

See `crates/argus-server/src/mcp.rs` and `assistants.rs`.
