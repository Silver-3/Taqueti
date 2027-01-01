# Smoke tests — real-server verification

Running log of `cargo tauri dev` smoke runs against real homeservers. The core
is unit-tested against a mock homeserver; these notes cover what only a real
server can verify — protocol negotiation, live sync, and the shell/UI parts that
have no headless test.

**Rule for this doc: never record identifiers.** No user IDs, homeserver
domains, room/event IDs, device keys, or session IDs. Describe findings
generically ("a server supporting MSC4186") and quote SDK log *message
templates* only with the identifier values stripped.

## How to run

```sh
RUST_LOG=info cargo tauri dev
# log: ~/.local/share/dev.taqueti/profiles/<profile>/logs/taqueti.log
```

Walk the phase's checklist, then record below: what was verified, what failed,
and any *expected-but-alarming* output so later runs don't chase it as a
regression.

Items that assume two clients — typing, DMs, invites, poll tallies, SAS
verification, key restore — need a second signed-in instance. Two
`cargo tauri dev` runs from one checkout fight over dx serve's fixed
port 1420, so build once (`cargo tauri build`) and run the `taqueti`
binary a second time under a different `XDG_CONFIG_HOME`; the config's
`profile` key selects the data dir, and two instances must not share one.

A fully blank window on Linux can be WebKitGTK's DMABUF renderer
failing, not the app — run with `WEBKIT_DISABLE_DMABUF_RENDERER=1` (see
the blank-window note in the Phase 4 section).

## Phase 4 — sync & room list

Verified against a real homeserver that supports MSC4186 (sliding sync):

- **Sign-in** (password flow) and keyring token storage work.
- **Sliding-sync negotiation works**: the SDK selects an MSC4186 version and the
  sync loop starts in sliding-sync mode (`sync loop starting mode=SlidingSync`).
  This was Phase 4's riskiest unverified area — confirmed against a real server,
  not just the mock.
- Room list and space tree render; the app is usable up to (but not including)
  messaging.

### Expected-but-alarming output (do not chase)

- **Encrypted rooms fail to decrypt.** Every encrypted room logs
  `Failed to decrypt a room event: Can't find the room key to decrypt the event`.
  Cause: the sliding-sync session enables only the `account_data` extension (for
  `m.tag`/`m.direct`), not `e2ee`/`to_device` — so Megolm room keys and key
  requests, which ride on to-device messages, never arrive, while the encrypted
  events themselves still do (the rooms list keeps fetching `timeline_limit(1)`).
  This is the **Phase 7** work item: enable the crypto extensions (the SDK's
  `SlidingSyncBuilder::with_all_extensions()` turns on `e2ee` + `to_device`) and
  build the crypto UX. Key backup/recovery is also still incomplete on a fresh
  account, which compounds it. Until Phase 7, encrypted rooms show as
  undecryptable — the equivalent of element-web's locked state before keys arrive.
- **`Room is unknown` ERROR** from `matrix_sdk::latest_events` for many rooms
  during the initial sync. SDK-internal: the latest-events processor runs before
  those rooms are committed to the store. The rooms are stored fine and the room
  list works — background noise, not a Taqueti regression.
- **`Could not compute power levels for push conditions: Local cache doesn't
  contain all necessary data`** ERROR during decryption retries. SDK-internal
  noise while membership state is still loading; harmless.

### Not exercised by this run

Reconnect/backoff, fatal-auth handling, and sign-out/resume were covered only by
unit tests here; re-verify them against a real server whenever the sync loop
changes.

### Fatal-auth re-verification — before the Phase 5 run

The Phase 5 run could not start: the profile's stored session had expired
server-side — the first sync requests answered 401 UnknownToken and the
refresh attempt 403 ("refresh token isn't valid anymore"). The sync loop
classified it correctly (fatal; the loop gave up after one attempt, no
reconnect storm), but the app had nowhere to go: the shell kept the dead
client and the UI stayed on the signed-in view with no path back to
sign-in. (The window also rendered blank throughout — that turned out
to be environmental, not this: see below.)

Fixed: a fatal sync event now wipes the dead session's local traces (SDK
store + keyring; no token invalidation — the server already rejects it,
element-web's soft-logout semantics) and emits `session-ended`; the UI
lands on the login screen with the reason in an error banner. The
follow-up run confirmed the wipe — the UI's post-fatal space-tree fetch
logged "not signed in" — but the live transition stayed unseen: the
window was blank for an unrelated reason (next section). A fresh boot
lands directly on the login screen (no stored session to resume); the
`session-ended` live path still awaits a run that witnesses it.

### Blank window — WebKitGTK's DMABUF renderer (environmental, resolved)

Both runs above rendered a fully blank window: JS ran (the IPC logging
reached the terminal) but nothing painted, and right-click → Inspect
Element opened nothing. The cause was in the terminal, not the app:
repeated "Failed to create GBM buffer of size 1000x700: Invalid
argument" — WebKitGTK's DMABUF renderer failing to allocate GPU buffers
on this machine's hybrid Intel/NVIDIA graphics under X11. An audit of
the UI's boot path found no regression to chase. `cargo tauri dev`
under `WEBKIT_DISABLE_DMABUF_RENDERER=1` renders normally (confirmed);
`WEBKIT_DISABLE_COMPOSITING_MODE=1` is the fallback if DMABUF ever
regresses elsewhere.

## Phase 5 — timeline & messaging (pending run)

Not yet smoke-tested against a real homeserver. The core is unit-tested
against a mock; the next `cargo tauri dev` run should walk:

- Open a room: latest page loads, fully-read marker goes out, unread divider
  sits at the right place, grouping and day separators look right.
- Send plain and markdown text: echo appears immediately, server copy
  replaces it, no duplicate. `m.emote` renders as an action.
- The composer's 👁 toggle renders the draft through the send path — the
  markup matches the sent message — and updates as you type; ✏️ switches
  back to editing with the draft intact.
- Typing `:word:` in the composer opens emoji suggestions; ↓/↑ move the
  selection, Enter/Tab (or a click) replaces the trigger with the emoji,
  Escape dismisses.
- Send while offline/blocked (e.g. network off): echo fails with the error
  text, Retry re-posts under the same transaction — one message, not two.
- Reply, edit (own messages only), react: relations render and aggregate;
  reaction senders list shows display names.
- Typing: two clients in one room see each other's notices; they expire
  when typing stops.
- Scroll: back-pagination keeps position, jump-to-latest pill counts new
  messages. Scrolling to the bottom resets only that local counter — the
  `m.fully_read` marker rides the Jump-to-latest click, so a second
  client sees the unread clear there, not on a plain scroll.
- Drafts survive a room switch and an app restart (localStorage).

Expected-but-alarming: the Phase 4 encrypted-room decryption noise applies
unchanged — encrypted rooms stay undecryptable until Phase 7. New
`timeline`/`sync` log lines mentioning rooms without loaded state are
likely the same `Room is unknown` class of SDK noise; confirm before
chasing.

## Phase 6 — rich events & media (pending run)

Not yet smoke-tested against a real homeserver. The next `cargo tauri dev`
run should walk:

- Open a room with image messages: tiles show a blurhash placeholder while
  downloading, then the cached file; progress label and percentage while in
  flight; the download lands in the profile's `media-cache/` with a
  recognisable extension.
- The asset protocol serves cached files (`asset://localhost/…` URLs): if
  images stay blank, check the shell log for asset-scope denials and the
  `assetProtocol` scope in `src-tauri/tauri.conf.json`.
- A room whose images are encrypted: media still renders — the UI asks by
  event ID and the shell resolves the source; no URI or key material in
  the UI.
- Kill the network mid-download: the tile fails with the error text and
  Retry restarts the download.
- Click an image: the lightbox opens on it, downloads the full file (not
  just the thumbnail), and ←/→ walk the room's images oldest first. Wheel
  zooms at the cursor, a clean click toggles zoom, dragging pans, Escape
  and a backdrop click close. The save button (or Ctrl/⌘+S) offers the
  native save dialog pre-named with the event's filename; the copied file
  matches the cache entry.
- Stickers render borderless at sticker size.
- The composer's sticker button opens the bundled picker: the search box
  filters by name, recently-sent stickers sort first and survive a
  restart, and clicking one sends it — each sticker uploads once per
  session, later sends reuse the upload.
- The composer's poll button: create a poll with a question and two
  options — the tile reads "No votes cast" until the first vote, then
  "N votes cast. Vote to see the results" until you vote; voting
  switches it to the bars and counts under "Based on N votes", and
  clicking your current choice sends nothing. From a second account,
  vote on the poll: the tally updates without a restart. A poll
  another client ended shows "Final result based on N votes" with the
  winners flagged and no further votes accepted.
- A room with location messages: the tile shows a pin and coordinates;
  clicking it opens OpenStreetMap centered on the spot. A message whose
  `geo:` URI does not parse falls back to a plain-text bubble.
- A text message carrying an `m.url_previews` bundle (most clients do
  not send one — POST it via `/_matrix/client/v3/rooms/{roomId}/send`
  with the bundle in content, or use a client that embeds previews):
  the card shows below the text with its banner image once the download
  finishes, the title opens the link in a new tab, and the body line
  reads the description or the site name. An encrypted bundle image
  (`matrix:image:encrypted`) renders after the SDK decrypts it.
- A message with an event type the client does not know (send
  `org.example.widget` through `/_matrix/client/v3/rooms/{roomId}/send`):
  the timeline shows the unsupported-event line, and the "Event source"
  toggle expands to the event's JSON at a four-space indent. Reactions
  and redactions never surface as fallback rows.
- A room with video messages: the poster (or blurhash placeholder) shows
  while the full file downloads with a progress label, then native
  controls appear and the video plays; nothing autoplays.
- A voice message: the player shows the waveform, play/pause toggles,
  dragging the seek bar moves the playhead, and the clock reads elapsed
  over total; starting a second audio message pauses the first.
- A file message: clicking the row downloads — progress shows on the row
  while slow — and ends at the native save dialog pre-named with the
  filename, even when the file is not cached yet (one click).
- An animated image: the GIF badge shows; hovering hides the badge,
  shows the filename banner, and swaps in the animated file. File-size
  labels read JEDEC-style (`20.35 KB`, `1.5 MB`).
- The composer's attach button: pick an image — the upload row shows the
  filename and byte progress, and when the send completes the echo
  appears in the timeline and the tile renders after its download.
  Pick a file with an unknown extension — it sends as `m.file` with the
  filename as body. Cancelling the dialog leaves no trace. Break the
  send (offline): the echo fails with Retry, and retrying re-sends
  without re-uploading.
- `/me waves` in the composer sends an emote: the echo and the sent
  message read "* alice waves" with no `/me` in the body. A bare `/me`
  or `/me ` sends as ordinary text. Editing your own emote loads
  `/me waves` into the composer; saving keeps it an emote, and removing
  the prefix turns the edit into plain text.
- Cache cap: set `storage.media_cache_max_size_mib` low in the config
  file (`~/.config/dev.taqueti/config.toml`, not the profile dir — an
  unknown key fails startup, so mind the spelling), restart, and
  confirm the oldest files are evicted (startup trim).

## Phase 7 — end-to-end encryption (pending run)

Not yet smoke-tested against a real homeserver. Sliding sync now enables the
`e2ee` and `to_device` extensions (`taqueti-core/src/sync.rs`) — the transport
fix for the Phase 4 undecryptable-room noise. They flush the SDK's outgoing olm
requests (key queries, to-device sends) and deliver Megolm room keys and
device-list updates. The next `cargo tauri dev` run should walk:

- Sliding-sync negotiation and the room list still work; the extensions are
  additive, so unencrypted rooms must be unaffected.
- The crypto store is created and used (`matrix-sdk-crypto.sqlite3`); device
  keys and one-time keys upload without `/keys/*` 404s in the log.
- An encrypted room whose room key has been shared (by a sender's device or by
  key backup) decrypts and renders; the `Can't find the room key` noise should
  shrink for those rooms.
- Undecryptable rows: on a device that never received a room key (a fresh
  profile in an existing encrypted room, before any backup restore), messages
  already in the room render as an "Unable to decrypt message" row that keeps
  the sender's name, with a padlock glyph in the sender line whose tooltip
  reads "This message could not be decrypted". Once the key arrives (the
  sender shares it, or a backup restore downloads it), the row decrypts into
  the normal message.
- Identity shields: while a second profile's device has *not* set up
  cross-signing, its messages on the first profile carry a red shield beside
  the sender's name — tooltip "Encrypted by a device not verified by its
  owner." After that device bootstraps cross-signing and the key query
  propagates (reopen the room after a moment), the shield is gone: an
  unverified-but-signed identity draws no badge under element's lax rules.
  Verifying the device via SAS likewise leaves no shield.
- Unverified-session warnings (bottom-right, element's toasts):
  - On a fresh account without cross-signing, no warnings appear at all —
    element gates them on the account having cross-signing keys.
  - After cross-signing setup, when other devices exist that were already
    there at launch and are unverified, the bulk toast appears: "You have
    unverified devices" / "Review to ensure your account is safe".
    "Review" opens the sessions dialog and waves them through; "Later"
    waves them through and snoozes the reminder for a week — restarting
    the app within the week must not bring it back.
  - While this device is itself untrusted, the bulk toast stays quiet
    (element's gate) even with unverified old devices around.
  - A device that signs in during the session (second profile logging in,
    or a new session from the web) raises "New login. Was this you?" with
    the device's name: "Yes, it was me" waves it through; "No" waves it
    through and opens the sessions dialog for review.
- Enabling encryption in an existing room: select a room that was created
  without encryption. The room header loses its lock badge and the bubble
  "End-to-end encryption isn't enabled" appears with element's copy and an
  "Enable encryption" link. The link opens the confirmation ("Enable
  encryption?" — cannot be disabled, the server cannot see messages, bots
  and bridges may break); OK sends the `m.room.encryption` state event,
  the bubble clears on the next sync, and the header gains the lock badge.
  Cancelling leaves the room untouched. A room whose power levels forbid
  the state event answers with the permission error inside the dialog.
  Invited rooms show the bubble without the link.
- Account menu → Sessions & devices → "Set up cross-signing": the password
  prompt appears, the setup runs, and the section flips to "Cross-signing is
  set up — your devices can verify each other." Reopening the dialog shows the
  button again — bootstrap is idempotent, the SDK skips the upload when the
  account already has its keys.
- Every session row carries a Verified/Unverified word from the crypto store
  (element's `isDeviceVerified`). Before cross-signing setup every row reads
  Unverified; after setup, reopening the dialog should show this device as
  Verified — the device signature only arrives with the key query bootstrap
  triggers, so reopen after a moment rather than expecting it instantly.
- A wrong password on the prompt surfaces the error ("incorrect password"), and
  the prompt stays open.
- SAS round-trip between two sessions of one account (two profiles signed in
  at once, so both devices are in the crypto store):
  - On device A, Account menu → Sessions & devices → "Verify" on another
    device's row — only non-current, unverified rows carry the button. The
    sessions dialog closes and the comparison dialog opens in the waiting
    state.
  - On device B, the banner at the bottom reads "<device> wants to verify
    this session" → "Start Verification" → both dialogs show the same emoji
    list and the three decimals → "They match" on both → both reach their
    verified state ("Device verified" on the verifying side, "Verified!" on
    the other). The sessions rows read Verified once the key query
    propagates — reopen after a moment rather than expecting it instantly.
  - "Ignore" on the banner dismisses it; "Cancel" mid-comparison shows the
    cancellation copy on both sides.
  - If starting the request fails, the target device is likely not in the
    crypto store yet (it populates via sync's e2ee extension and key
    queries) — wait for a sync and retry. Element's request-timeout
    countdown is not implemented; SDK-side expiry can still drop a request
    left sitting.
- Key backup round-trip:
  - Sessions dialog → "Set up backup" (the status line reads "No key backup
    yet." on a fresh account) → optional passphrase → "Create recovery
    key": the key appears once under the save-it copy; "Done" flips the
    status line to "Key backup is on — your encrypted chats are backed
    up."
  - Enable with a passphrase, then on a second profile's device: the dialog
    reads "A key backup exists on the server, but this device is not
    connected to it." → "Restore" → paste the recovery key (or the
    passphrase) → the status flips to active, and once the keys download,
    encrypted messages that were undecryptable decrypt.
  - An incorrect key on the restore prompt fails with an error — a
    malformed key says "incorrect recovery key or passphrase"; a
    well-formed but wrong one fails when the secrets refuse to decrypt —
    and the prompt stays open.

Expected-but-alarming: on a fresh account with key backup not yet enabled,
messages sent *before* this account received the room key stay undecryptable
until the sender's device shares the key or a backup is restored — enabling
key backup (above) is what makes that recoverable, and the undecryptable rows
are how they look until then. This run covers the transport fix,
cross-signing bootstrap, the sessions verification display, the SAS dialog
with its incoming-request banner, key backup, the timeline's undecryptable
rows and identity shields, the unverified-session warnings, and enabling
encryption in an existing room — with that, Phase 7 is complete.

## Phase 8 — rooms, spaces & people (pending run)

Walk through each item on a real homeserver; expected log noise lives in
the Phase 4 section above.

- Room creation: the sidebar's "+" opens "Create a private room". Type a
  name (Create stays disabled until it's non-empty), optionally a topic,
  and toggle "Make this room public" — the title flips to "Create a public
  room" and an alias field appears. "Enable end-to-end encryption" is
  checked by default with element's warning underneath; unchecking it
  drops the warning. "Create room" creates the room, selects it, and the
  timeline opens (empty until messages land). On the next sync the room
  list gains it — with the lock badge when encryption was on, and a
  directory-visible name when public. A server-side failure (rate limit,
  bad alias) surfaces its message inside the dialog.
- Verify the created private room really is private and encrypted: on the
  homeserver, its join rule is invite and it carries an
  `m.room.encryption` state event; a public room's join rule is public
  and its alias resolves.
- Room finder: the sidebar's search button opens "Find a room". Type a
  term matching a public room — results list name, topic, and member
  count; "Load more" paginates when the directory has more. A term that
  matches nothing shows "No results found". Clearing the input clears the
  list. Then paste the created room's alias (`#...`) — an address row
  appears with a Join button; joining selects the room and the list gains
  it on the next sync. A bad address (no `#`/`!` sigil, or one the server
  can't resolve) surfaces its error inside the dialog.
- Invites: from a second account, invite the test account to a room. The
  invite shows in the list's Invites section; selecting it opens the
  preview — "Do you want to join {room}?", "Invited by {name}" with the
  inviter's ID beneath, and (when the inviter sent one) their reason
  behind a "View message" toggle. Accept joins the room, the preview
  gives way to its (empty) timeline, and the list row loses its invite
  badge. Decline sends the selection home and the room drops out of the
  list. Declining and re-joining works while the room stays joinable.
- Room settings: the room header's gear opens "Room settings". "Room
  Name" and "Room Topic" prefill from the room; "Save Changes" stays
  disabled until a field changes or the name empties, and a save sends
  only the field(s) that changed — confirm by reopening the dialog or
  from a second client. The avatar shows initials; "Change…" opens the
  native image picker and choosing a file uploads it and refreshes the
  dialog (the avatar stays initials until mxc image rendering lands).
  "Remove" appears only when the room carries an avatar and clears it.
  The history radios follow element's rules — "Anyone (history is
  public)" appears only for public unencrypted rooms or when already
  selected, and the legacy joined value displays as "Members since
  invited". Picking a radio or toggling "Enable guest access" applies
  immediately, under the note that history changes affect only new
  messages. "Room Addresses" shows the room's addresses: "Main address"
  is a dropdown — "not specified" plus each local address — showing the
  room's canonical alias; picking an option commits it and "not
  specified" clears the address. "Local Addresses" lists the directory
  addresses with a "Remove" link per row. Typing a bare address and
  pressing "Add" appends the account's domain; when the room has no
  main address, the first added address becomes it. A room whose power
  level forbids the change surfaces the permission error inside the
  dialog. Switching rooms closes the dialog.
- Spaces: the Spaces section's "+" opens "Create a private space". Type
  a name (Create stays disabled until it's non-empty), optionally a
  description, and toggle "Make this space public" — the title flips and
  an address field ("e.g. my-space") appears. "Create space" creates it,
  the tree shows it right away, and it becomes the selected space.
  Verify server-side: the space's create event carries `"type":
  "m.space"`, its power levels default to 100, and a public space's
  history is world_readable while a private one is invited. Hover a
  space row and click "⋯" — "Rooms in {name}" lists the space's
  children with a Remove per row. Tick rooms under "Add existing
  rooms" and press "Add" — each becomes a child, and with that space
  selected the room list narrows to its children (rooms in nested
  spaces too). Remove a room and it drops out of the list and the tree
  (sub-spaces leave the tree as well). A space the account can't write
  `m.space.child` to surfaces the permission error inside the dialog.
- People panel: the room header's member-count button opens the People
  panel beside the timeline — hidden for DMs — joined members first,
  then invited, each sorted by power level then name, under
  Owner/Admin/Moderator badges (invited rows read "Invited"), an "N
  Members" count, and a "Search room members" filter. Your own row
  carries no actions; the others carry a Message button plus the gates
  the room's power levels give you: Remove (Disinvite for an invited
  member) and Ban appear only when allowed, and the Invite button
  disables with "You do not have permission to invite users" when
  invites are forbidden. The confirmations read "Remove from {room}"
  and "Ban from {room}" with an optional reason, "Disinvite from
  {room}" asks for none; "Invite to {room}" opens with a "User
  address" field whose Invite button stays disabled until an address
  is typed. A completed action lands in the list on the next sync
  tick; a permission failure surfaces its error inside the dialog.
  Server-side checks: the kick/ban/invite POSTs carry the reason when
  given.
- DMs: in a room shared with another account, the member's "Message"
  button opens a direct message — the first press creates the room
  (server-side: the `m.direct` account data maps the user to the room,
  and the room is encrypted with invited history), the conversation
  opens, and the room list gains the DM row named after the other
  account. Pressing "Message" again reuses the same room instead of
  creating a second one. An invalid address or a server failure
  surfaces its message at the top of the panel.
- Room lifecycle: a joined room's ⋯ button opens its menu. "Mark as
  unread" writes the `m.marked_unread` flag — the row's dot appears on
  the next sync tick, since the flag rides the server's account data —
  and the menu then offers "Mark as read", which clears the flag and
  sends the `m.read` receipt plus the `m.fully_read` marker — both
  anchored on the room's latest event, so with no cached latest event
  (Phase 4's `Room is unknown` noise) only the flag clears. "Leave
  room" asks "Leave 'X'?" first — with the only-person warning when
  the room holds just you — and confirming drops the room from the
  list; leaving the room on screen lands on the empty view.
  Server-side checks: the leave POST, the flag's account-data PUT, and
  — on a second account — that a declined invite vanishes from both
  lists.

## Phase 9 — threads (pending run)

- Threads: send a message from a second account, then reply to it with
  a thread relation (a thread-capable client, or a hand-sent
  `m.relates_to` with `rel_type: m.thread`); once the homeserver bundles
  the aggregation, the root's chip appears below the bubble — "1 reply",
  then "2 replies" as replies arrive — with the latest message's
  preview. The count ticks up live for replies that arrive while the
  room is open (the window re-derives it locally; the server does not
  re-emit the root). Server-side checks: the root event's
  `unsigned["m.relations"]["m.thread"]` carrying the count, and the
  reply's `m.relates_to` naming the root.
- Thread panel: click the root's chip — the thread panel opens beside
  the timeline with the root rendered first and its replies below; the
  GET lands on `/rooms/{roomId}/relations/{rootEventId}` (v1). Scrolling
  to the top of a thread with older replies loads the previous page and
  keeps the reader's place. A reply sent from the second account while
  the panel is open joins it live. The ✕ closes the panel, and so does
  switching rooms; the observer stops with it (no further
  `thread-update` emissions).
- Thread list: the room header's 🧵 opens the room's thread list beside
  the timeline — roots with their reply chips, most recent activity
  first — under the "Show: All threads / My threads" filter; the GET
  lands on `/rooms/{roomId}/threads` (v1) with the include filter in
  the query. Clicking a row opens the thread with the way back to the
  list; scrolling the list's bottom pages in older threads. The ✕
  closes the list, and so does switching rooms.
- Composer thread mode: with the thread panel open, the composer shows
  "Replying in thread" and sending lands the message in the thread —
  the PUT goes to `/rooms/{roomId}/send/{txnId}/m.room.message` with an
  `m.relates_to` of `m.thread`: the root's ID, the thread's latest
  event as `m.in_reply_to`, `is_falling_back: true`. The echo appears in
  the panel at once ("Sending…") and in the room timeline, and the
  server's copy replaces it in both. A failed send shows Retry in both;
  the retry re-sends into the thread under the same transaction ID. A
  reply target (💬 on a row) takes precedence: that send composes
  against the room timeline, not the thread.
- Jump to event: click a reply quote — the quoted message centres in
  view and carries a highlight; when it is not loaded, the GET lands on
  `/rooms/{roomId}/context/{eventId}` (v3, `limit` in the query) and the
  context page replaces the timeline, back-pagination continuing from
  the page. The highlight stays until "Jump to latest", which then
  refetches the latest page (`/messages`) and returns to the live edge.
  In the thread panel, a quote whose target is a loaded reply centres
  it in the panel; anything else jumps in the main timeline. A plain
  thread message (`is_falling_back: true`) shows no quote — only
  genuine in-thread replies quote.

