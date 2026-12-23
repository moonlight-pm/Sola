# Signal client — plan

**Started:** 2026-11-16, on Joshua's word ("All this is good -- go ahead").
**Branch:** `signal`, merged to master 2026-11-16 (Joshua: "apply it and merge
to master"). **On novus:** `pkg:sola-signal` edf147c4ff5d from next@2a11c318, `pkg:sola`
b5951e0d23dd from next@088ce181 (the launcher's "Signal"). Not released.
**While Joshua tries it (2026-11-16, his standing word):** a fix that moves
only `pkg:sola-signal` is applied from `next` and merged to master without
asking; anything that moves the desk core is still asked.
**Research and why this shape:** [`../ideas/2026-10-31-signal-client.md`](../ideas/2026-10-31-signal-client.md).

One binary, `sola-signal` (`crates/sola-signal`, AGPL-3.0-only): a linked
device of the phone, its service layer ours, on Signal's libsignal at one
pinned tag (v0.108.0). No Java, no second process, no presage.

## Decided (Joshua, 2026-11-16)

- AGPL-3.0 for this crate and binary.
- A linked device; the phone stays the primary.
- References, in order: Signal-Desktop (it is the linked desktop device),
  Signal-Android (the protos come from it), mautrix-signal's `signalmeow`.
- The build tools: Oath's `pkg:libclang` (Oath R91) for bindgen; `protoc` is
  ours (`crates/sola-protoc`, on protox). `cargo make build` sets both up
  (`crates/sola-make/src/signal_tools.rs`).

Open: where the keys rest (the sqlite file as it is, or sealed by Vault).
Today the file holds them in the clear, mode 0600.

## Direction (Joshua, 2026-11-16, after the first link and a Note to Self)

"lets skip these intermediate tests -- just build out the full client and
we'll test it 'in production' so to speak". So the client is built whole
and tried in real use; what is below says of each piece whether it has run
against Signal or only against libsignal in a unit test.

## Built

One process: the window on the main thread, the engine on its own
(`engine/`), the store between them. The window reads the store and is told
what changed; what is to be sent goes to the store's outbox first and
leaves when there is a connection, across restarts.

- [x] **Build:** `cargo make build sola-signal`, with nothing outside the
      tree but Oath's libclang.
- [x] **Link:** the code to scan in the window (or `sola-signal link` in a
      terminal), the phone's keys, the device registered. Linking again
      (after the phone removed the device) keeps the conversations if it is
      the same account. *Against Signal: linked to Joshua's phone
      2026-11-16 (device 5); the window's code shown from Signal on a
      private desk.*
- [x] **Receive:** every envelope kind (sealed sender, pre-key, double
      ratchet, sender key, plaintext notice), kept before it is
      acknowledged; a replay is dropped; a sync message only from our own
      account; what does not decrypt is asked for again (a
      `DecryptionErrorMessage`). *Against Signal: signs in, uploads
      pre-keys, received and kept a group message. Unit tests against real
      libsignal sessions.*
- [x] **Send:** text, replies, attachments, to a person or a group (one
      send per member; sender keys later), sealed when we hold the
      recipient's profile key and signed in when not; the server's device
      corrections; the transcript to our other devices; a resend when a
      device says it could not read us. *Against Signal: a Note to Self
      reached the phone. Nothing has been sent to another account yet.*
- [x] **Conversations:** messages, edits, deletes for everyone, deletes on
      this device, reactions, quotes, mentions as names, disappearing
      timers (kept, counted from reading, removed when up), delivery and
      read states of what we sent, delivery receipts out, read receipts out
      when the account sends them, reads told to our other devices and
      taken from them, typing shown, calls as a line ("answered on your
      phone"), view-once as a line. *Unit tests of the store logic; none of
      it seen against another account yet.*
- [x] **People and groups:** the account's record on the storage service
      (contacts with profile keys, groups, blocked, read receipts), the
      phone's contacts sync, profiles (names, decrypted), group states
      from the group server (zkgroup credential; name, members, timer).
      *Against Signal: 43 people (33 named), the groups read; a group the
      account has left answers 403 and stays unnamed.*
- [x] **Attachments:** fetched and decrypted (pictures and sound by
      themselves, the rest when asked), encrypted and uploaded (both of
      Signal's upload protocols). *Cipher unit-tested; `sola-signal
      selftest` put a file on Signal's file server (the tus protocol) and
      took the same bytes back. No file has gone in a message yet.*
- [x] **The window:** conversations with unread counts and drafts, search
      that also finds people to write to, the thread (bubbles, day lines,
      names in groups, pictures, files, reactions, replies), the composer
      (Enter sends, Shift+Enter a new line, files), a picked message's
      actions (react, reply, copy, edit, delete), menus (Edit, the
      disappearing timer), a desk notification per conversation, the
      unread count in the window's title. *Looked at on a private desk
      over an invented store (`sola-signal demo`, `SOLA_SIGNAL_OFFLINE=1`).*

## Found in use

- 2026-11-16: a conversation that had waited on the server showed all of
  Joshua's messages first. Ours were placed by their sent time and theirs
  by when they reached this device. Every message is now placed by the
  server's time for it (`Received.server_timestamp`); schema step 4 places
  the ones already kept by their sent time. Applied (6f13d09066a3).
- 2026-11-16 (Joshua: "rounded corners and a little more marging"): a
  picture in a message has the bubble's corner radius and 12 px above and
  below, as at its sides. Looked at on a private desk. Applied
  (7046cd955ad6).
- 2026-11-16 (Joshua: "I need to be able to SUPER+V my clipboard, including
  images"): Paste (the Edit menu's, so Super+V; Ctrl+V in the composer)
  reads the clipboard from the compositor's side (`sola_kit::clipboard`):
  text goes into the field with the cursor, a picture among the files to
  send, kept under `files/pasted/` until sent (cleared at start) and shown
  as itself above the composer. Tried on a private desk with `wl-copy` and
  the menu's action on the bus; not with the shell's key, and no picture
  has gone to a person yet. Applied (588b2ed09e5e).
- 2026-11-17 (Joshua: "I'd like to be able to set an alias on contacts"):
  a person can be given a name of our own (`recipients.alias`, schema step
  5), set from the pencil in the conversation's bar or Conversation → Set
  Alias…; an empty one takes it away. It is shown before the phone's
  contact name and the profile name everywhere a name is (the list, the
  bar, with their own name beside it, group messages, replies,
  notifications), and search finds them by either. It is this device's
  alone: the storage service is read, never written, so the phone does not
  see it (a nickname set on the phone still arrives as the contact name).
  Tried on a private desk. Applied (8ba6e890edff).
- 2026-11-19 (Joshua: "some of my sent messages just say 'Sending...'
  even after a while"; they were not on his phone): they had not gone. The
  log said `sending: transport error: unexpected gRPC status: Unknown`
  over and over (three spells in two days, each ended by the receiving
  socket happening to close). libsignal sends over gRPC on the HTTP/2
  connection the websocket shares, and counts a status it cannot read as a
  disconnection; we took that for "no connection" and waited for one,
  while the receiving socket stayed up, so nothing was ever opened again
  and the whole outbox stood behind the first row. Now a send the
  connection did not carry (`Failure::Dropped`: a disconnection, or no
  answer in 30 s; libsignal sets no limit) closes both connections and
  opens new ones (after 2, 5, 15 s); what is only put off is tried again
  on a timer; and a row that has failed four times on connections that
  were up is given up: a message says "Not sent" with Try Again, and what
  waits behind it goes. The log names the way (sealed, signed in), says
  when the connection that is not signed in closes, and keeps libsignal's
  own request lines (`libsignal_net_chat=debug`, set in `main` unless
  `RUST_LOG` is). `status` says how much waits to be sent. Why the server
  (or the gRPC layer) answers so is not known; the next spell's log should
  say. The reconnect is not tried against Signal: unit test for the
  classing only. Applied (edf147c4ff5d): at the
  restart the six rows that waited (two messages) went, sealed, on the new
  connection.
- 2026-12-21 (Joshua: "sending to one of my contacts is failing ... 'Not
  sent' with a 'Try again' button that does nothing", Meko Kifer): Meko's
  identity key rotated on 2026-12-20 (`40c0f708-6b79-4c5e-9c60-1441b2160251`).
  `save_identity` saved the new key in `identities` when messages arrived
  from Meko's new devices (`.1`, `.2`), but did not archive Meko's older
  sibling device sessions (`.3`, `.6`), which stayed active with the old
  remote identity key. Every subsequent 1:1/group send and **Try Again**
  click called `message_encrypt` on `.3`, failed locally with
  `UntrustedIdentity` in <1 ms before reaching the server, and flipped
  status back from `Sending` to `Failed` before the UI's 120 ms settle
  tick. `ProtocolStore::save_identity` now archives all active sessions
  for that address whose remote identity key no longer matches (keeping
  archived states so delayed messages still decrypt), `open_sessions`
  self-heals preexisting mismatched sessions in place, `Store::retry`
  returns whether the message transitioned from `Failed` to prevent
  duplicate enqueues, and sealed→unsealed fallback no longer spends a
  device-correction attempt. Merged to master (`0a6b1822`) and applied on
  novus and canto (`pkg:sola-signal` `eae7102a49c7` from `next@0a6b1822`);
  both restarted cleanly onto the new binary (45 unit tests pass);
  published 2026-12-22 from `master@4c82105c` as signed head
  `pkg:sola-signal` `624c5bc8009e`, running on novus.
- 2026-12-23 (Joshua: "If i read my messages on signal (sola-signal or
  otherwise) on one computer, the notification for sola-signal on others
  should clear. Also, currently the sola menubar icon does not show a count
  of unread messages, it should."; merged to master `87b69799` from
  `signal-unread-menubar` (`4f46cb80`), published from `master@ae9df6f9` as
  signed heads `pkg:sola` `23e9fda47fd7` and `pkg:sola-signal` `54bad7ba6946`,
  running on novus and updated on canto gen 522): added `Topic::AppUnread` (sticky, keyed by
  `app_id`) and `Topic::NotificationDismiss` (ephemeral, `app_id` +
  optional `tag`) to `sola-bus`; generalized `sola-shell`'s top-row unread
  badge and workspace unread mark so Signal (and Mail) show their icon +
  unread count, and clear live desk cards and the menubar light when
  dismissed or when unread drops to 0. `sola-signal` publishes/retracts
  `AppUnread`, diffs unread per conversation on refresh to emit
  `NotificationDismiss` on local or remote reads, uses `Store::read_through`
  so `SyncMessage.read`/`viewed` also clear earlier unread messages and
  local call notes, handles `CallEvent`/`CallLogEvent` and retracted
  messages, sets `sender_aci_binary` on outgoing read syncs, and buffers
  catch-up `Arrived` notifications until `ServerEvent::QueueEmpty`.
  Verified: `cargo make build` for `sola-bus`, `sola-shell`, `sola-signal`;
  unit tests pass (`sola-bus` 135, `sola-shell` 400, `sola-signal` 48).

## Not built

- The app stops receiving when its window closes (it is an
  `iced::application`, as Mail is). A daemon that stays is next.
- History from before the link (`backup5` and `libsignal-message-backup`).
- Pictures of people and groups (discs with an initial stand in), stickers
  as packs, link previews, voice notes recorded here, polls and pins as
  more than a line of text.
- Sender keys for groups (a group message is one send per member today),
  group changes as lines in the thread, editing or leaving an existing
  group (creating new v2 groups landed on `signal-new-chat`, 2026-12-09).
- Typing told to others; signed pre-keys rotated (Desktop does every two
  days; ours stay as registered).
- Live Signal smoke of phone-number (CDSI) and username lookups and v2
  group creation (implemented and unit-tested on `signal-new-chat`,
  2026-12-09).
- Stories, payments, calls (RingRTC), key transparency.
- A release: it is an overlay on novus only (see Packaging).
- Where the keys rest: still the sqlite file in the clear, mode 0600.

One `sola-signal` signs in at a time (`signal.lock` beside the store): the
server closes a device's connection when it opens another, and two
processes would write the same sessions.

## Packaging

- `pkg:sola-signal` in `sola-make`'s `PACKAGES`, its build packs `cmake`
  (BoringSSL), `git` (boring-sys patches its copy with `git apply`) and
  `libclang` (bindgen) beside the usual ones. `plan:sola-build` builds
  `sola-protoc` first and sets `PROTOC`, `LIBCLANG_PATH=/lib` and bindgen's
  clang arguments, as `signal_tools` does for a build on the desk;
  `cargo make oath stage` takes the same environment.
- **2026-11-16: `cargo make oath publish --local` passed from the branch
  (8a77a48e)**: every plan built in the sandbox, `pkg:sola-signal`
  6cc2ce03a164 among them (51 MB; it runs, and loads only the C and C++
  runtimes). The vendored crates needed no change to the pruning.
- The launcher's entry ("Signal", `lucide/message-circle`) is in
  `sola-shell`'s `builtins.rs`: it reaches a desk with `pkg:sola`.
- **Applied on novus 2026-11-16** from `next` (`cargo make oath apply
  sola-signal sola`): `pkg:sola-signal` cd68fe1b6422, `pkg:sola`
  b5951e0d23dd, both from next@088ce181. The plan build had left
  `pkg:sola-signal` in the catalog, absent, so the pin alone did not link
  it; `oath set pkg:sola-signal present=true` and an apply did, and
  `sola-make` now does that itself for a package with no live hash (not
  yet run against Oath). Other machines get the package only once it is
  published and the Oath session has put it in the desk profile, with the
  AGPL-3.0 note.

## Following Signal

- libsignal: one tag in `crates/sola-signal/Cargo.toml`, bumped about
  monthly, with `RELEASE_NOTES.md` read.
- Protos: `crates/sola-signal/proto/README.md` names the Signal-Android
  commit they were copied from.
- Signal's server parameters (`engine/server_public_params.b64`) and trust
  roots (`receive.rs`) are Signal-Desktop's `config/production.json`; its
  TLS roots are libsignal's.
- What a linked device must declare (`link.rs` `capabilities`) and the
  link URL follow Signal-Desktop's `getCapabilities` and `Provisioner`.

## Known costs of the merge (when it comes)

- `Cargo.lock`: rustls 0.23.43 → 0.23.46, rustls-webpki, 
  rustls-platform-verifier 0.7.0 → 0.7.1, tokio 1.53.1 → 1.54.1, aes-gcm
  0.11.0 → 0.11.1 for the whole workspace; `[patch.crates-io]` gains
  Signal's `boring` fork.
- A whole-workspace `cargo make build` then builds BoringSSL (cmake) and
  needs libclang: on NixOS, a from-source build needs both.
- Every release build compiles BoringSSL too, and the lock's bumps move
  every package's hash: the first publish after the merge moves them all
  (each app starts again, and the desk).
- `cargo test -p sola-signal` needs the same environment by hand (there is
  no `cargo make test`).
