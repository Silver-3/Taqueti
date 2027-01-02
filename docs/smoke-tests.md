# Smoke tests — real-server verification

Running log of `cargo tauri dev` smoke runs against real homeservers. The core
is unit-tested against a mock homeserver; these notes cover what only a real
server can verify — protocol negotiation, live sync, and the shell/UI parts
that have no headless test.

**Rule for this doc: never record identifiers.** No user IDs, homeserver
domains, room/event IDs, device keys, or session IDs. Describe findings
generically ("a server supporting MSC4186") and quote SDK log *message
templates* only with the identifier values stripped.

## How to run

```sh
RUST_LOG=info cargo tauri dev
# log: ~/.local/share/dev.taqueti/profiles/<profile>/logs/taqueti.log
```

- Two-client items (typing, DMs, invites, poll tallies, SAS, key restore) need
  a second signed-in instance: build once (`cargo tauri build`), then run the
  `taqueti` binary under a different `XDG_CONFIG_HOME`. Two `cargo tauri dev`
  runs fight over dx serve's fixed port 1420.
- A fully blank window is a WebKitGTK rendering failure, not an app bug — see
  the run-log entry below. The shell disables the broken renderer itself on
  NVIDIA machines now.
- Walk a phase's checklist, then record below: what was verified, what failed,
  and any *expected-but-alarming* output so later runs don't chase it.

## Phase 4 — sync & room list (verified)

- Sign-in (password) + keyring token storage work.
- MSC4186 sliding sync negotiated; the loop starts `mode=SlidingSync` —
  Phase 4's riskiest unverified area, confirmed on a real server.
- Room list + space tree render; usable up to (not incl.) messaging.

**Expected noise — don't chase:**

- Encrypted rooms undecryptable (`Can't find the room key ...`): the sync
  session enabled only `account_data`, so Megolm keys never arrive. The
  Phase 7 run verifies the `e2ee` + `to_device` extension fix.
- `Room is unknown` ERROR during initial sync: the SDK's latest-events
  processor runs before rooms commit. Harmless.
- Push-condition power-level cache ERROR during decryption retries: SDK noise
  while membership loads. Harmless.

**Not exercised:** reconnect/backoff, fatal-auth, sign-out/resume — unit tests
only; re-verify whenever the sync loop changes.

### Run log — pre-Phase 5: stale session

Stored session expired server-side (401 UnknownToken; refresh 403 "refresh
token isn't valid anymore"). Sync classified it fatal and stopped correctly,
but the app had nowhere to go: dead client kept, no path back to sign-in.
**Fixed in `1a8c5e8`:** fatal sync now wipes the session's local traces
(soft-logout semantics) and emits `session-ended` → login screen with the
reason. The wipe is confirmed (a post-fatal fetch logged "not signed in");
the live transition is still unwitnessed.

### Run log — pre-Phase 5: session killed mid-use (fixed)

~10 minutes into a fresh sign-in, a webview reload re-ran the UI's startup
effect, and the shell rebuilt the client from the keyring unconditionally —
dropping the working live client. The rebuilt client's stored tokens were
rejected (401, then refresh 403), and the fatal path wiped a session that
was perfectly healthy. **Fixed:** a resume over a live session returns the
running session; only a fresh restore starts the sync loop. A reload now
reconnects seamlessly.

The same run showed the second half: the keyring only ever held the
login-time tokens, while the SDK rotates tokens in memory on every
refresh — on a server that expires access tokens quickly, the stored copy
goes stale and the next restore dies on it. **Fixed:** the shell now
registers the SDK's session-save callback, so every successful refresh
re-persists the rotated tokens. Side note: this homeserver rejected a
never-used refresh token ~9 minutes after issuing it — its token expiry
config is unusually short and worth a server-side look.

### Run log — blank window: WebKitGTK DMABUF (resolved)

Fully blank window while JS/IPC ran fine; Inspect Element opened nothing (the
`NeedDebuggerBreak` trap line is just the inspector handshake — ignore it).
Cause: `Failed to create GBM buffer ... Invalid argument` — WebKitGTK's
DMA-BUF renderer can't allocate GBM buffers against the NVIDIA proprietary
driver (X11 signature; this machine is hybrid Intel/NVIDIA). Upstream and
Tauri both refuse to auto-disable (webkit#262607 WONTFIX, tauri#13493
not-planned), so the shell now sets the escape hatch itself, gated on NVIDIA
detection in `main()` — a user-exported value wins. Knobs, mildest first:
`WEBKIT_DMABUF_RENDERER_FORCE_SHM=1` (keeps GPU acceleration, WebKitGTK
≥ 2.44 — try it if scrolling or video janks) · `WEBKIT_DISABLE_DMABUF_RENDERER=1`
(the confirmed fix; on ≥ 2.44 it also drops accelerated compositing and
threaded scrolling) · `WEBKIT_DISABLE_COMPOSITING_MODE=1` (last resort).

## Phase 5 — timeline & messaging

- [ ] Open room: latest page, fully-read marker, unread divider, grouping, day separators
- [ ] Send text + markdown: instant echo → server copy, no dupe; `m.emote` renders as an action
- [ ] Preview toggle (👁/✏️): rendered draft matches the sent markup, updates live
- [ ] `:word:` autocomplete: ↓/↑ select, Enter/Tab/click inserts, Esc dismisses
- [ ] Offline send: fails with error text; Retry re-posts under the same txn — one message, not two
- [ ] Reply / edit (own only) / react: relations render + aggregate; reaction senders show display names
- [ ] Typing: two clients see each other's notices; they expire
- [ ] Read receipts: client B opens the room → client A's next message shows B's initials under it (overlap stack, ≤4 then "+N", names in the tooltip); your own reading never shows; a receipt on a reacted message folds under the message, not the reaction
- [ ] Scroll: back-pagination keeps place; pill counts new messages; **Jump-to-latest click** clears unread (plain scroll-to-bottom only resets the local counter)
- [ ] Drafts survive room switch + app restart

Expected noise: Phase 4's undecryptable-room rows persist until Phase 7; new
`timeline`/`sync` lines about rooms without loaded state are likely the same
`Room is unknown` class — confirm before chasing.

## Phase 6 — rich events & media

- [ ] Images: blurhash → progress label → cached file in `media-cache/` with a recognisable extension; blank image = check shell log for `asset://` denials + the `assetProtocol` scope in `tauri.conf.json`
- [ ] Encrypted-room media renders: the UI asks by event ID; no URI or key material in the UI
- [ ] Network kill mid-download: tile fails with error text; Retry restarts
- [ ] Lightbox: full file (not the thumbnail), ←/→ walk oldest-first, wheel zooms at cursor, drag pans, Esc + backdrop close; save (or Ctrl/⌘+S) dialog pre-named with the event's filename; the copied file matches the cache entry
- [ ] Stickers: borderless at sticker size; picker search filters by name, recents sort first + survive restart, each sticker uploads once per session
- [ ] Polls: "No votes cast" → first vote → "N votes cast. Vote to see the results" → voting shows bars + counts under "Based on N votes"; clicking your choice again sends nothing; a second account's vote updates live; ended poll: "Final result based on N votes", winners flagged, no further votes
- [ ] Location messages: pin + coordinates; click opens OpenStreetMap at the spot; unparseable `geo:` URI → plain-text bubble
- [ ] `m.url_previews` bundle (curl-send it via `/_matrix/client/v3/rooms/{roomId}/send` — most clients don't): card below the text with banner once downloaded, title opens the link, body reads description or site name; `matrix:image:encrypted` banner renders after decryption
- [ ] Unknown event type (curl-send `org.example.widget`): unsupported-event line + "Event source" toggle expands the JSON at four-space indent; reactions and redactions never surface as fallback
- [ ] Video: poster (or blurhash) + progress → native controls; plays; nothing autoplays
- [ ] Voice: waveform, play/pause, drag-to-seek, elapsed/total clock; starting a second audio pauses the first
- [ ] File row: click downloads — progress on the row while slow — ending at the save dialog pre-named with the filename, one click even when uncached
- [ ] GIF: badge shows; hover hides it, shows the filename banner, swaps in the animated file; size labels JEDEC-style (`20.35 KB`, `1.5 MB`)
- [ ] Attach: image upload row shows filename + byte progress → echo → tile renders after download; unknown extension sends as `m.file` with the filename as body; cancelling the dialog leaves no trace; offline echo fails, Retry re-sends without re-uploading
- [ ] Paste & drop: Ctrl/⌘+V an image file into the composer uploads it directly — upload row, echo, and tile as the Attach flow; pasting text still inserts the text. Dragging files over the room shows the "Drop file here to upload" overlay (only for file drags) and dropping uploads them
- [ ] `/me waves` sends an emote ("* alice waves", no `/me` in the body); bare `/me` sends as ordinary text; editing your own emote loads `/me waves` into the composer; removing the prefix turns the edit into plain text
- [ ] Cache cap: set `storage.media_cache_max_size_mib` low in `~/.config/dev.taqueti/config.toml` (not the profile dir; unknown keys fail startup), restart → oldest files evicted (startup trim)

### Run log — first Phase 6 pass: media rendering (fixed)

- Stickers sent from an encrypted room rendered as file tiles: taqueti
  media-encrypted the upload without a thumbnail, and element demotes
  exactly that shape (svg mimetype, no `thumbnail_info`). Element's own
  sticker path never media-encrypts; taqueti now matches — plaintext
  upload in every room, with the art's `w`/`h` on the event.
- Image tiles cropped anything not 4:3: events without `info.w`/`h` got
  the placeholder's 4:3 frame, and the tile's `overflow: hidden` clipped
  the naturally-proportioned image. The frame is now a loading stand-in
  only — a loaded image keeps its natural proportions, the way element
  forces no ratio when dimensions are unknown.

## Phase 7 — end-to-end encryption

Sliding sync now enables the `e2ee` + `to_device` extensions
(`taqueti-core/src/sync.rs`) — the transport fix for Phase 4's undecryptable
noise. **Two profiles needed** for the verification and restore items.

- [ ] Room list unaffected (extensions are additive); crypto store created (`matrix-sdk-crypto.sqlite3`); device + one-time keys upload without `/keys/*` 404s
- [ ] Encrypted rooms whose room key was shared decrypt and render; `Can't find the room key` noise shrinks for them
- [ ] Undecryptable rows: "Unable to decrypt message" keeps the sender's name + a padlock glyph (tooltip "This message could not be decrypted"); the row decrypts into the normal message once the key arrives
- [ ] Identity shields: a device without cross-signing draws a red shield beside its messages (tooltip "Encrypted by a device not verified by its owner."); after that device bootstraps and the key query propagates (reopen the room), the shield is gone; SAS verification leaves no shield either
- [ ] Unverified-session warnings (element's bottom-right toasts): none at all without cross-signing keys; after setup, the bulk toast for unverified old devices ("You have unverified devices"); "Review" opens the sessions dialog, "Later" waves through + snoozes a week (restart must not bring it back); silent while this device is itself untrusted; a device signing in mid-session raises "New login. Was this you?" — Yes waves through, No opens the sessions dialog
- [ ] Enable encryption in an existing room: header loses its lock badge, bubble "End-to-end encryption isn't enabled" with element's copy + "Enable encryption" link; the confirmation (cannot disable, server can't see messages, bots/bridges may break) → OK sends `m.room.encryption`, bubble clears next sync, lock badge appears; cancelling leaves the room; a power-level-forbidden room errors inside the dialog; invited rooms show the bubble without the link
- [ ] Cross-signing setup (Account menu → Sessions & devices): password prompt, setup runs, section flips to "Cross-signing is set up…"; reopening shows the button again — bootstrap is idempotent
- [ ] Session rows read Verified/Unverified from the crypto store; before setup every row is Unverified; after setup, reopen shows this device Verified — the signature arrives with the key-query bootstrap, so reopen after a moment
- [ ] Wrong password on the prompt → "incorrect password" error; the prompt stays open
- [ ] SAS round-trip (two profiles of one account): Verify on the other device's row (only non-current unverified rows carry it) → waiting dialog; the other side's banner "<device> wants to verify this session" → Start → same emoji list + three decimals → "They match" → both reach their verified states; rows read Verified once the key query propagates; Ignore dismisses the banner; Cancel mid-comparison shows cancellation copy on both sides; a failed request start = target device not in the crypto store yet — wait a sync and retry (element's request-timeout countdown is not implemented)
- [ ] Key backup: "Set up backup" (fresh account: "No key backup yet.") → optional passphrase → "Create recovery key" (shown once under the save-it copy) → Done flips the status to "Key backup is on…"; on a second profile: "A key backup exists on the server, but this device is not connected to it." → Restore with the key or passphrase → status active, downloaded keys decrypt previously undecryptable messages; a wrong key fails — malformed: "incorrect recovery key or passphrase", well-formed but wrong: the secrets refuse to decrypt — prompt stays open

Expected on a fresh account: messages sent *before* this account received the
room key stay undecryptable until the sender's device shares the key or a
backup is restored — the rows above are how they look until then.

### Run log — decryption on a live room

- Messages sent while taqueti is syncing decrypt and render; no live decrypt
  ever failed. Every `Can't find the room key` row traced to an event whose
  `origin_server_ts` falls in a window when taqueti was not syncing: before
  the device existed, between sessions, or after the sync loop died. The room
  key for such an event was shared to-device at send time — a device absent
  then never receives it, and element on a fresh device shows the same rows.
- Taqueti does not request missing keys back, and must not: element-web
  disabled room key requests outright (element-web#26524; matrix-js-sdk sets
  `olmMachine.roomKeyRequestsEnabled = false`). Key backup is the only
  recovery path — and it only covers keys devices actually uploaded: on an
  account without cross-signing, Element devices don't back up, so the
  backup holds this device's keys alone and restoring it decrypts nothing
  new. Recovery state reads Incomplete there (secret storage exists, the
  cross-signing half is missing) — expected, not a fault.
- Session lifetime on this homeserver caps how long a sync window can run:
  access tokens expire within ~5–10 minutes and the refresh token is already
  invalid when the first refresh fires (observed: 403 "refresh token isn't
  valid anymore" ~9 min after login; 401 UnknownToken ~5 min). Taqueti
  classifies both fatal, wipes the session, and returns to sign-in with the
  reason — correct. Every such gap is a window where incoming room-key
  shares go missed, so undecryptable history grows with each restart cycle.
  Homeserver token policy, not a client bug.

**Expected noise — don't chase (encrypted rooms):**

- `preshare_room_key` → `keys/claim` → `share_room_key` INFO burst per
  outgoing message: the SDK logging key distribution at info level.
- "Tried to create new Olm sessions, but the signed one-time key was
  missing" WARN: the *sender-side* device has no one-time keys on the
  server — those devices miss the key until they sync and upload more.
  Server/device-side, never taqueti's doing.

## Phase 8 — rooms, spaces & people

Expected log noise: the Phase 4 section above.

- [ ] Create room: sidebar "+" → "Create a private room"; name (Create disabled until non-empty), optional topic, public toggle flips the title + adds an alias field; "Enable end-to-end encryption" checked by default with element's warning; create selects the room and opens the timeline; the list gains it next sync (lock badge when encrypted, directory-visible name when public); server failures (rate limit, bad alias) error inside the dialog
- [ ] Verify created rooms server-side: private = invite join rule + `m.room.encryption` state event; public = public join rule + alias resolves
- [ ] Room finder: sidebar search → "Find a room"; results show name, topic, member count; "Load more" paginates; no match → "No results found"; clearing the input clears the list; paste an alias (`#...`) → address row with Join (joining selects the room, list gains it next sync); bad address (no `#`/`!` sigil, unresolvable) errors inside the dialog
- [ ] Invites: from a second account, invite the test account; the invite shows in the list's Invites section; selecting opens the preview — "Do you want to join {room}?", "Invited by {name}" with the inviter's ID beneath, optional reason behind "View message"; Accept joins (preview gives way to the timeline, badge drops); Decline sends the selection home and the room drops out; decline + re-join works while the room stays joinable
- [ ] Room settings: header gear; name/topic prefill, "Save Changes" disabled until a field changes, saves send only the changed fields (confirm via reopen or a second client); avatar shows initials, "Change…" uploads via the native picker, "Remove" only when an avatar exists; history radios follow element's rules ("Anyone (history is public)" only for public unencrypted rooms or when already selected; legacy joined reads "Members since invited"); radios + guest toggle apply immediately under the new-messages-only note; addresses: "Main address" dropdown (not specified + each local, canonical shown), picking commits, "not specified" clears; "Local Addresses" with per-row Remove; a bare address + "Add" appends the account's domain (first added becomes main when none); permission-forbidden changes error inside the dialog; switching rooms closes it
- [ ] People panel: the header's member-count button (hidden for DMs) opens it beside the timeline; joined first, then invited, sorted by power level then name, Owner/Admin/Moderator badges (invited rows read "Invited"), "N Members" count, "Search room members" filter; your own row carries no actions; others carry Message + power-gated Remove (Disinvite for invited) / Ban; Invite disables with "You do not have permission to invite users" when forbidden; confirmations: "Remove from {room}" / "Ban from {room}" with optional reason, "Disinvite from {room}" without; "Invite to {room}" with a "User address" field (Invite disabled until typed); actions land in the list next sync tick; permission failures error inside the dialog; server-side: kick/ban/invite POSTs carry the reason when given
- [ ] Presence: member rows carry element's presence dot — online green, unavailable amber, offline a ring, each tooltip-labelled; the pull is two-minute-cached, so reopening the panel fetches nothing new; a homeserver with presence disabled shows no dots and no errors
- [ ] Spaces: Spaces "+" → "Create a private space"; name (Create disabled until non-empty), optional description, public toggle flips the title + address field; creating shows it in the tree right away and selects it; server-side: create event carries `"type": "m.space"`, power levels default to 100, public = world_readable history / private = invited; row hover "⋯" → "Rooms in {name}" lists children with Remove; tick rooms under "Add existing rooms" + "Add" → each becomes a child; the selected space narrows the room list to its children (nested spaces too); removing a room drops it from list and tree (sub-spaces leave too); no `m.space.child` write permission errors inside the dialog
- [ ] DMs: in a room shared with another account, the member's "Message" button opens a DM — first press creates the room (server-side: `m.direct` maps the user to it, encrypted with invited history), the conversation opens, the list gains the DM row named after the other account; pressing again reuses the room; invalid address or server failure surfaces at the panel top
- [ ] Room lifecycle: joined room's ⋯ menu; "Mark as unread" writes `m.marked_unread` — the row's dot appears next sync tick; the menu then offers "Mark as read", which clears the flag and sends the `m.read` receipt + `m.fully_read` marker, both anchored on the room's latest event (with no cached latest event — Phase 4's `Room is unknown` noise — only the flag clears); "Leave room" asks "Leave 'X'?" first (only-person warning when the room holds just you), confirming drops it and lands on the empty view; server-side: the leave POST, the flag's account-data PUT, and a declined invite vanishing from both lists on a second account

## Phase 9 — threads

- [ ] Threads: send from a second account, reply with a thread relation (thread-capable client or hand-sent `m.relates_to` with `rel_type: m.thread`); once the homeserver bundles the aggregation, the root's chip appears — "1 reply" → "2 replies" as replies arrive — with the latest message's preview; the count ticks up live for replies arriving while the room is open (the window re-derives it; the server does not re-emit the root); server-side: the root's `unsigned["m.relations"]["m.thread"]` carries the count, the reply's `m.relates_to` names the root
- [ ] Thread panel: click the root's chip — panel opens beside the timeline, root first, replies below; the GET lands on `/rooms/{roomId}/relations/{rootEventId}` (v1); top-scroll with older replies loads the previous page keeping the reader's place; a reply from the second account joins live; ✕ or switching rooms closes it and stops the observer (no further `thread-update` emissions)
- [ ] Thread list: header 🧵 opens the room's thread list beside the timeline — roots with reply chips, most recent activity first — under the "Show: All threads / My threads" filter; the GET lands on `/rooms/{roomId}/threads` (v1) with the include filter; clicking a row opens the thread with the way back to the list; bottom-scroll pages in older threads; ✕ or switching rooms closes it
- [ ] Composer thread mode: with the panel open the composer shows "Replying in thread"; sending lands in the thread — PUT to `/rooms/{roomId}/send/{txnId}/m.room.message` with `m.relates_to`: root's ID, the thread's latest event as `m.in_reply_to`, `is_falling_back: true`; the echo appears in panel ("Sending…") and room timeline, the server's copy replaces both; a failed send shows Retry in both, retry re-sends into the thread under the same txn; a reply target (💬 on a row) takes precedence — that send composes against the room timeline, not the thread
- [ ] Jump to event: click a reply quote — the quoted message centres with a highlight; when not loaded, the GET lands on `/rooms/{roomId}/context/{eventId}` (v3, `limit` in the query) and the context page replaces the timeline, back-pagination continuing from it; the highlight stays until "Jump to latest", which refetches `/messages` and returns to the live edge; in the thread panel, a quote targeting a loaded reply centres in the panel, anything else jumps in the main timeline; plain thread messages (`is_falling_back: true`) show no quote — only genuine in-thread replies quote