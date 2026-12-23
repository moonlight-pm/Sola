# The bus

Sola Bus (`sola-bus`) carries facts between Sola's processes. A process
publishes a typed *topic*, such as "the window list is now this" or "this
app's menu is this", and the bus copies it to every connected process that
subscribed to that kind of topic. Nothing on the bus is a request: there
are no replies, request ids, or timeouts. Work that needs an answer goes
through the call plane, `sola-call` ([Call plane](call.md)).

Some topics are *sticky*: the bus keeps the latest value and hands it to
every process that subscribes later. Some sticky topics are also
*persistent*: the bus writes them to disk and restores them when it starts.
This is how a restarted shell finds the open windows and their tabs, and
how the theme and the background picture survive a reboot. Where the bus
sits among Sola's processes is in [Architecture](architecture.md).

| Item | Value |
|---|---|
| Process | `sola-bus`. On Oath, PID 1 runs it as the service `svc:sola-bus` |
| Socket | `$SOLA_BUS_PATH`, else `sola-bus` in the runtime directory: `$XDG_RUNTIME_DIR`, else `/run/user/<uid>` when that directory exists, else `/tmp` |
| Framing | 4-byte little-endian length, then one postcard-encoded message |
| Topics | 67 kinds, fixed when Sola is built: 35 ephemeral, 20 sticky, 12 persistent ([`topics.rs`](../../crates/sola-bus/src/topics.rs)) |
| Disk | `~/.config/sola/state.yaml` and per-topic YAML files |
| Rust client | `sola_bus::BusClient`; kit apps use `sola_kit::app` |
| Log | `sola.log` in Sola's log directory, lines tagged `[bus]`. On Oath that is `~/.local/state/sola/` (`$XDG_STATE_HOME/sola`; `SOLA_LOG_DIR` overrides it) |

At startup the bus deletes any file left at the socket path and binds a new
socket; if the bind fails, it logs the error and exits. The bus does no
authentication: any process that can open the socket can subscribe to
everything, publish any topic under any app id, and overwrite or retract a
record another app published. The socket is protected only by the
permissions of the runtime directory.

## Wire format

A frame is a 4-byte unsigned length, little-endian, followed by that many
bytes holding one `Message` encoded with postcard 1.x. Both directions use
the same framing. There is no maximum frame size, version field, or
checksum. When a frame does not decode, the bus logs a read error and
closes the connection.

Postcard writes the `Message` fields in this order, with no names or tags.
Varints are postcard's unsigned varints (7 bits per byte, low bits first).

| Field | Type | Encoding | Meaning |
|---|---|---|---|
| `id` | UUIDv7 | varint length (16), then 16 bytes | Unique per message; embeds a millisecond timestamp. The bus does not order by it. |
| `topic` | string | varint length, then UTF-8 | A `Topic` variant name such as `Windows` or `Theme` (case-sensitive), or a control name |
| `payload` | optional bytes | `0`, or `1` + varint length + bytes | The topic's payload, itself postcard-encoded; absent for topics without one (`Shutdown`, `MouseLeft`) |
| `sticky` | bool | one byte | `1` stores the message as a record; `0` on a sticky topic is a retraction |
| `source` | string | varint length, then UTF-8 | The publisher's app id, filled in by `BusClient`; provenance only |
| `keys` | list of strings | varint count, then each string | The values of the topic's key fields as text (`window_id` 42 is `"42"`); empty for unkeyed topics |

Payloads are positional postcard with no field names, so a payload decodes
only as the exact type it was encoded from. A process built from another
`sola-bus` source reads only the topics whose payloads kept their layout;
only `Application` and `MailConfig` also accept older layouts. Keep every
process on the bus on one build.

Three topic names that start with `$` are instructions to the bus. It
never forwards or answers them.

| Topic | Payload | Effect |
|---|---|---|
| `$identify` | postcard string: the app id | Names this connection |
| `$subscribe-names` | postcard list of strings: topic names | Replaces this connection's subscription set |
| `$subscribe` | postcard list of integers: topic numbers | The same, for a bus from before `$subscribe-names`; ignored from a connection that has sent `$subscribe-names` |

`$subscribe-names` names each kind as its messages do (`Theme`), so a
bus and a client from different builds agree on what was asked for. The
bus skips names it does not know, a newer client's topics, and applies the
rest.

`$subscribe` carries each kind as its index in a list frozen at the last
build that sent only numbers (`subscribe::NUMBERED`, 64 names). That
build's numbers were the kinds' order in the enum `sola-bus` generates,
which groups them by retention, so adding a topic renumbered others; the
frozen list keeps those numbers, including those of topics since
removed (`CustomTheme`, `Zones`, `TerminalConfig`, `MonitorConfig`,
`BrowserConfig`, `BrowserHistory`, `BrowserTab`). The bus skips numbers it cannot place and applies the rest; when
nothing usable remains, the connection keeps its previous set. A kind
added after the freeze has no number, and a bus from before names never
receives a subscription to it.

## Connecting and identifying

A client connects and may send frames at once. There is no greeting, and
the bus sends nothing until the client subscribes. `BusClient` sends
`$identify` with its app id first on every connection.

When a connection identifies, the bus adds the app id to its roster and
publishes `ClientConnected`; when an identified connection closes, it
publishes `ClientDisconnected`. Identifying again with the same id does
nothing; with a different id, the bus replaces the roster entry and
publishes `ClientConnected` again. App ids are not checked for uniqueness.
A connection that never identifies still works but is not in the roster.

The bus also reads the connecting process's pid from the socket
(`SO_PEERCRED`) and watches that process (a pidfd), for the records it
writes (below). Two more frames tell the bus about a process:

| Frame | Meaning |
|---|---|
| `$supervised` | A supervisor restarts this process when it ends (a desk service: `sola-river`, `sola-shell`). `BusClient::set_supervised` sends it on every connection |
| `$settled` | This process has sent its state after starting. `BusClient::settled` |

## Subscribing

Until a connection sends `$subscribe`, the bus delivers nothing to it. Each
`$subscribe` replaces the previous set of kinds. For every kind that is new
in the set, the bus immediately sends every stored record of that kind (the
sticky replay), in no defined order, and, for `ClientConnected`, one
message per identified connection, including the subscriber's own if it has
identified, then `Replayed`. The whole replay is one entry in the
connection's queue, so a subscriber gets all of it or, if it has fallen too
far behind to take it, a closed connection (see Ordering and delivery).
Kinds already in the set are not replayed; sending the same set again
replays nothing but still answers `Replayed`.

Name only the kinds the program reads: every record of each is replayed to
it. A kit app subscribes with `BusSetup::app_kinds`, which adds what the
kit reads for its window (`sola_kit::app::WINDOW_KINDS`) to the app's own.
Only Monitor and the shell subscribe to every kind.

Subscription is by kind only, with no filter on keys, payload, or source. A
client subscribed to `MenuAction` receives every app's menu actions and
keeps those whose `app_id` is its own.

`BusClient::subscribe` sends two frames: `$subscribe-names`, then
`$subscribe` with the kinds the frozen list has. A current bus applies the
first and ignores the second; a bus from before names logs `broadcast
dropping unknown topic` for the first and applies the second.

## Publishing

Any frame whose topic is not a control name is a publication. The bus:

1. Stores it as a record if its `sticky` flag is set, or deletes the record
   if it is a [retraction](#retraction).
2. Queues it for every connection subscribed to its kind. For sticky and
   persistent topics the publisher receives its own message too, so it sees
   its write through the same path as everyone else; for ephemeral topics
   the publisher is skipped.
3. Writes it to disk if the topic is persistent.

A message whose topic name is unknown, or whose payload does not decode,
reaches no one, and the bus logs a warning. If it has `sticky` set, it is
still stored, replacing any record with the same topic and keys, and
replays to no one.

`BusClient::emit(topic)` fills in the envelope: a fresh `id`, the encoded
payload, `sticky` from the topic's retention, `source` from the client's
app id, and `keys` from the payload's key fields. `BusClient::retract(topic)`
sends the same message with `sticky` false; for an ephemeral topic it logs
a warning and sends nothing.

## Sticky and persistent topics

| Retention | Kept by the bus | On disk | Replayed to new subscribers |
|---|---|---|---|
| Ephemeral | No | No | No |
| Sticky | Latest value of each record, in memory | No | Yes |
| Persistent | Latest value of each record, in memory | Yes | Yes |

The bus stores sticky messages by *record*: the topic name plus the key
values. An unkeyed topic has one record. A keyed topic has one per key:
`SetAppMenu` is keyed by `app_id`, so each app's menu is its own record. A
new message for a record replaces it, whoever sent it. The bus trusts the
`sticky` flag; `BusClient` sets it from the topic's retention.

A sticky record belongs to the process that wrote it last. When that
process ends, the bus retracts its records for it, and subscribers receive
the retractions as from the writer. A process that said `$supervised` is
restarted by its supervisor, so its records wait: when a process of the
same app id says `$settled`, the bus retracts the ones the ended process
still owns (the new one has re-sent the rest). A process that only loses
its connection (a bus restart, a connection the bus closed, an app
re-executing itself in place) keeps its pid and its records. Persistent
records are configuration and belong to no process: they stay until
retracted.

Replay sends the stored message as it arrived, with its original `id` and
`source`; records restored from disk carry the source `sola-bus`.

### Retraction

A message with `sticky` false on a sticky or persistent topic is a
retraction. The bus deletes the record named by its topic and keys, deletes
it from disk if the topic is persistent, and delivers the message to
subscribers, the publisher included, so they can drop their copies. A
subscriber tells an update from a retraction by the `sticky` flag.

### Persistence

Persistent records live in `$XDG_CONFIG_HOME/sola` when `XDG_CONFIG_HOME` is
an absolute path, otherwise `~/.config/sola`.

| Topic | File | Layout |
|---|---|---|
| `Theme` | `theme/current.yaml` | The whole file |
| `CalendarAgenda` | `calendar/agenda.yaml` | The whole file |

The bus rewrites a file each time one of its records changes (a temporary
file renamed into place), and a retraction removes the entry or deletes the
file. It does not write a record whose key would make an unsafe file name
(empty, or containing `/`, NUL, or `..`); it logs a warning instead.

The bus reads these files only at startup, skipping with a warning anything
that is not a persistent topic or does not match its schema. An edit made
while the bus runs is not seen, and the next write of that topic replaces
it. Unknown keys in `state.yaml` survive rewrites, but a `state.yaml` that
does not parse is treated as empty and replaced whole on the next write.

`Encrypted` fields (mail and calendar passwords and tokens) cross the socket
in clear and are written to disk encrypted with age, using the key in
`~/.config/sola/key`. If that key is lost, records holding encrypted fields
no longer load; the bus skips them with a warning.

## Topic reference

*Acted on by* lists the processes that use a topic. Each subscribes to
the kinds it reads; Monitor and the shell subscribe to every kind. "Apps with a window per tab" are Terminal, Browser
(its pages and web apps), Paint, Projects and Design, which do it through
the kit's `TabWindows`.

### Windows, input, and the compositor

| Topic | Payload | Published by | Acted on by | Kept |
|---|---|---|---|---|
| `Windows` | Every window: `window_id`, `app_id`, `title`, `pid` (when known) | `sola-river` | Shell, `sola-session`, Settings; kit apps, to learn their own window ids | Sticky |
| `OutputGeometry` | The output's logical `width` and `height` | `sola-river`, when the compositor reports the output size and after a bus reconnect | Shell, Browser | Sticky |
| `WindowFacts` | What `sola-river` knows of one window: `window_id`, `rect` (`x`, `y`, `width`, `height`, once sized; quiet during a drag), `tab` (the token a kit app's tab window gives in its Wayland app id, `<app_id>#<token>`), `parent` (for a dialog or picker, the window it belongs to) | `sola-river`, the whole record again when any of it changes; retracted when the window closes | Shell (floats' rectangles, pairing windows with tabs, dialogs composed above their parent with no row) | Sticky by `window_id` |
| `WindowPlace` | Where the shell put one window: `window_id`; `tiled` (in a zone, not floating), `floating`, `cinema` (covering the output), `rim` (its app published no menu, so it draws no frame of its own), `workspace` (once the window is where it belongs; none for a pinned window), `tab` (the tab key it is paired with), `shown` (a tab window on screen: in the last `Composition`, not under a full idle fade) | Shell, for every window but its own, the whole record again when any of it changes; retracted when the window closes | `sola-river` (move, resize, shadow, tiled state, the rim, rounded corners); kit apps (a float's frame, no frame in Cinema, their tab windows); Browser (a page's profile by workspace; pages at rest when not shown) | Sticky by `window_id` |
| `Composition` | Window ids to show, bottom to top | Shell | `sola-river` | Ephemeral |
| `Frame` | One window's `window_id`, `x`, `y`, `width`, `height`, and `fullscreen` flag | Shell | `sola-river` | Ephemeral |
| `Focus` | The `window_id` to give the keyboard, or 0 for no window | Shell | `sola-river` | Ephemeral |
| `CloseWindow` | A `window_id` | Shell (a bar row's stoplight, for a window that is not a tab) | `sola-river`: asks that window to close, as its own close button would | Ephemeral |
| `MouseEntered` | The `window_id` the pointer entered; `still` when the pointer did not move (the window under it changed) | `sola-river` | Shell | Ephemeral |
| `MouseLeft` | None | `sola-river` | Shell | Ephemeral |
| `MouseClicked` | The `window_id` clicked or touched | `sola-river` | Shell | Ephemeral |
| `RegisteredChords` | Chords (`keysym`, `modifiers`) to route to the bus, not the focused window | Shell | `sola-river` | Sticky |
| `Chord` | A registered chord was pressed: `keysym`, `modifiers` | `sola-river` | Shell, Browser, Design | Ephemeral |
| `ChordReleased` | A registered chord was released: `keysym`, `modifiers` | `sola-river` | Browser, Design (Super held, for Super+click) | Ephemeral |

What `sola-river` does with these is in [Compositor](compositor.md).

### The bar, tabs, and workspaces

| Topic | Payload | Published by | Acted on by | Kept |
|---|---|---|---|---|
| `Tab` | A window an app opens as a tab, announced just before it opens: `key` (`<app_id>/<the app's tab id>`, stable across restarts), `app_id`, `pid`, `seq` (how many windows that process has opened, this one included), `window_id` (once the shell has said, so a restarted shell pairs it directly), `background` (opened behind the tab its zone shows, without focus), `icon` (a picture file of the tab's own, a page's favicon; announced again when it changes) | Apps with a window per tab; retracted when the tab closes | Shell (pairs a process's tabs with its new windows, in order) | Sticky by `key` |
| `Replayed` | The bus has sent a subscriber every sticky it holds for what it asked for | The bus, to that client only, after each subscribe | Browser (its restored pages wait for `Appearance` or this; a web app page's window waits for its catalog entry or this) | Ephemeral |
| `WorkspacePrefs` | How the workspaces show and step: `islands` (an island each in the top row, no switcher in the bar), `skipped` (the ids Super+Tab passes over while `islands`) (and `stops_at_common`, retired with Common, kept for the layout on the wire). Persistent | Settings (`islands`), the shell (`skipped`) | The shell, Settings |
| `KeptApps` | The apps kept in the sidebar: `apps` (launcher app ids), `sleep_button` (the round moon at the foot of the bar) | Settings → Applications; the Shell (an app's menu → Keep in Sidebar / Remove from Sidebar) | The Shell (each kept app with no window keeps its row); every kit app (its menu's Keep or Remove); Settings | Persistent |
| `BuiltinApps` | The apps that ship with Sola, as the launcher has them: `apps` (each `app_id`, `label`, `icon`) | The Shell | Settings → Applications (lists them, to keep) | Sticky |
| `PackagesMoved` | A list of package ids (`pkg:sola-mail`, …) an apply moved | `cargo make oath apply` (when `pkg:sola` did not move) | Session manager (starts again each of Sola's apps on an old program) | Ephemeral |
| `TabOpener` | A new tab's `key` and the `opener` tab's key, sent just before its `Tab` | Projects (a session started by a session), through the kit's `TabWindows::open_from` | Shell: the window lands on the opener's workspace, whichever one is showing | Ephemeral |
| `TabActivity` | A tab's `key` and its `activity`: `Idle`, `Working`, or `Waiting` (needs a decision) | Projects (a project window with an agent working or waiting), Design (a project window an agent is working in); sent first when the window opens, retracted when the tab closes | Shell (the mark in the row's icon slot) | Sticky by `key` |
| `ShowTab` | A tab's `key` | Browser, Paint, Projects, Design (a notification click, a dialog in a page behind, `tab.focus`) | Shell: shows the tab's window in its zone, on its workspace, and focuses it | Ephemeral |
| `ShowWindow` | A `window_id` | Calendar (an app bringing its own window forward) | Shell: as for `ShowTab` | Ephemeral |
| `CloseTab` | A tab's `key` | Shell (a bar row's stoplight) | The app that opened the tab: closes its window as its own close button would | Ephemeral |
| `Workspaces` | The `workspaces` in order (`id`, `name`) and the one `showing` | Shell | Browser (a new page window opens under the showing workspace's profile) | Sticky |
| `FocusPinned` | `pinned`: the focused window is on every workspace | Shell | The kit, in every app (the check on the Pin item in a titlebar's Window menu) | Sticky |

The bar is described in [Shell § The bar](sola-shell.md#the-bar), its zones in [Shell § Zones](sola-shell.md#zones).

### Apps, session, and menus

| Topic | Payload | Published by | Acted on by | Kept |
|---|---|---|---|---|
| `LaunchApp` | `app_id`, `command` | Shell (launcher), Browser (`--app` when no browser is running; **Open in Vault** when `vault.open` does not answer), `sola-vaultd` (`vault.open`) | `sola-session` | Ephemeral |
| `LaunchResult` | `app_id`, `command`, `ok`, `error` | `sola-session` | Shell | Ephemeral |
| `UserAppExited` | `app_id`, `command`, exit `code` or `signal` | `sola-session` | Shell | Ephemeral |
| `CloseApp` | An `app_id` | Shell (Super+Q); kit apps closing themselves (a single-window app's close button, the Browser's last page) | `sola-session` (stops it), `sola-river` (asks its windows to close), the named app (quits), Browser (closes a web app's windows) | Ephemeral |
| `Application` | A launcher entry: `app_id`, `label`, `command`, `icon`, `kind`, `url`, `profile` | Settings; Browser (web apps) | Shell, Settings, Browser | Persistent by `app_id` |
| `SetAppMenu` | `app_id` and its menus: labels and items (action id, label, shortcut, disabled, checked) or dividers | Each app with a menu, at start | Shell (registers the focused app's Super shortcuts; an app with no menu gets the compositor's rim) | Sticky by `app_id` |
| `MenuAction` | `app_id`, `action_id` of a chosen item or shortcut | Shell (a Super shortcut of the focused app's menu); a kit app's titlebar Window menu; a second launch of Terminal or Projects, to the running one | The app named by `app_id`; the Shell for Window-menu actions, which it applies to the focused window | Ephemeral |
| `Shutdown` | None | Shell (Exit Sola, then the shell exits) | `sola-session` (stops the apps it started, then exits), `sola-river` (exits) | Ephemeral |
| `DeskMenuOpen` | A right-click: `app_id`, `pid`, `token` (the app's key for this menu), `x`, `y` (in the clicked window's logical pixels), `context` (`editable`, `secret`, `selection`, and `site`, a page's address without its query or fragment; never the text), `items` (the app's rows: actions with `id`, `label`, `shortcut`, `enabled`; separators; submenus), `edit` (which Edit rows apply) | Kit text fields; Browser (a page); Terminal and Projects (a pane) | Shell (draws [the right-click menu](sola-shell.md#the-right-click-menu)) | Ephemeral |
| `DeskMenuPick` | `app_id`, `pid`, `token`, and the `pick`: `Action` (a row's id), `Edit` (`Cut`, `Copy`, `Paste`, `SelectAll`), `VaultInsert` (a ticket to collect a value from the vault's socket; never the value), `VaultFill` (an item's id, for a page), or `Dismissed` | Shell | The process `pid` names: the field or pane that opened the menu | Ephemeral |

Launching and closing are described in [Session manager](session.md) and
[Applications](applications.md). App menus appear in each window's
titlebar; the kit draws them from the app's own copy, not from the bus.

### The desk's look

| Topic | Payload | Published by | Acted on by | Kept |
|---|---|---|---|---|
| `Theme` | The active theme ([Theme and toolkit](theme.md)) | Shell (at start when no saved theme exists, and the colors rewritten from the picture while *Adapt colors to the background* is on) | Every kit app; `sola-river` (the rim's colors) | Persistent |
| `Background` | `path` (Sola's copy under `~/.config/sola/background/`), `set_at` (unix ms, so setting a file of the same name again is a change) | Paint (File → Set as Background), Browser (Use as Desktop Background), Settings → Appearance (a kept picture), `solactl background set`; retracted by Settings → Appearance (Clear) and `solactl background clear`, for the black ground | `sola-river` (draws it behind the windows), Shell (the theme's colors), Settings | Persistent |
| `Badge` | `id`, `kind` (`Reload` or `Restart`), `set_at` (unix ms), `corner` (`TopLeft` by default, `TopRight`, `BottomLeft`, `BottomRight`), `offset` (logical pixels in from that corner, `[4, 4]` by default) | `solactl badge set`; retracted by `solactl badge clear`, and by `sola-river` for one set before this boot | `sola-river` (draws it at its place while a window fills the screen) | Persistent, keyed by `id` |
| `DropDown` | `app_id`, `command` (run with `sh -c`), `height` (percent of the screen), `key` (a key chord) | `solactl dropdown set`; retracted by `solactl dropdown clear` | Shell (grabs `key` while the app is in Cinema, and starts `sola-dropdown` over it) | Persistent, keyed by `app_id` |
| `Appearance` | `adapt_theme` (the theme's colors follow the picture), `strength` (0–100, default 60), `variation` (which of the picture's schemes), `colors` (your `window`, `panels`, `highlight`, `accent` as `#rrggbb`), `customs` (your looks: a `variation` and `colors` each), `custom` (the look in use, or none), `opacity` (the desk at rest, 50–100 %, default 90), `fade_idle` (default on), `fade_after_min` (default 5), `fade_over_min` (default 30), `dim_idle` (default on), `dim_after_min` (default 60), `dim_over_min` (default 30), `light` (the light theme for the desk and its windows, and web pages are told light; off, dark; default off), `lock_idle` (lock once the idle fade is complete; default off), `pictures` (each kept picture's path → the look it was last worn with: `adapt_theme`, `strength`, `variation`, `colors`, `customs`, `custom`), `sleep_idle` (sleep once the idle is done; default off) | Settings → Appearance; Shell (`pictures`, and a kept picture's look put back when it is set again) | Shell (the theme's colors; `lock_idle`; `sleep_idle`); `sola-river` (the desk's opacity, the idle fade and dim); Browser (`light`: every page's `prefers-color-scheme`); `sola-vaultd` (`fade_idle` and `fade_after_min`, for the vault's idle lock) | Persistent |
| `ThemeVariations` | `path` (the picture), `choices` (per scheme: `name`, and `base`, `raised`, `accent`, and `source`, the picture's color it comes from, or for a complement the turned color itself) | Shell | Settings (the scheme cards) | Sticky |
| `IdleKeep` | `x`, `y`, `w`, `h`: output-local logical pixels, the top row's flower and agent islands | Shell | `sola-river` (that part stays at the desk's rest during the fade) | Sticky |
| `IdleFade` | `fading` (no input for the fade's delay), `out` (the fade is full: the windows are out of sight), `done` (the idle has run its course: the dim is full, or the fade with the dim off) | `sola-river` | Projects (a focused session's island shows); Shell (on `out`, reports every tab window off screen in its `WindowPlace`; on `done`, sleeps with `sleep_idle`); `sola-vaultd` (the vault's idle lock counts from it) | Sticky |
| `Blackout` | `true`: black over the whole screen, before the machine sleeps; `false`: take it off | Shell | `sola-river` (the black rises, then it says `BlackedOut`) | Ephemeral |
| `BlackedOut` | — | `sola-river`, once the black is full | Shell (asks for the sleep) | Ephemeral |
| `WindowVideos` | `window_id`, `videos` (each `x`, `y`, `w`, `h`, window-local logical pixels, the part in view, and `watched`: playing with sound) | Browser (per page window; retracted when it shows none) | `sola-river` (no overlay over them; a watched one in sight holds the fade; retracts a closed window's) | Sticky, one per `window_id` |

The fade and the dim are described in [Compositor § The idle fade](compositor.md#the-idle-fade).

### App state

| Topic | Payload | Published by | Acted on by | Kept |
|---|---|---|---|---|
| `MailConfig` | Mail accounts, identities, filter rules | Settings | Mail, Settings | Persistent |
| `MailStatus` | `inbox_unread` | Mail; retracted when Mail quits | Shell (the unread count in the top row) | Sticky |
| `AppUnread` | `app_id`, `unread` | Signal (and any app showing an unread count); retracted when it quits | Shell (the unread count in the top row, and the workspace unread mark) | Sticky, one per `app_id` |
| `CalendarConfig` | Calendar accounts and the calendar list | Settings, Calendar | Calendar, Settings | Persistent |
| `CalendarAgenda` | `days`, today through the next week: each a `date` (`YYYY-MM-DD`) and its `events` (`id`, `title`, `color`, `all_day`, `start`, `end` in unix seconds, `location`) | Calendar | Shell (the clock's panel, also while Calendar is closed) | Persistent |
| `VaultState` | `signed_in`, `unlocked`, `email`, `server` (its web vault's address), `synced_at` (unix seconds of the last sync that worked, or of the one kept on disk after an unlock without network), `syncing`, `sync_error`, `items` (the trash not counted; 0 while locked); no item names and no values | `sola-vaultd`, on every change ([Vault](sola-vault.md)) | Shell (the flower menu has **Lock Vault** while `unlocked`) | Sticky |
| `ScreenLock` | `locked` | `sola-lock`: `true` once the compositor confirms the lock, `false` once you unlock it. A lock screen that dies says nothing, so `true` stands while the compositor keeps the screen locked ([Security](security.md#locking)) | `sola-vaultd` (locks the vault, unless **Lock when the screen locks** is off) | Sticky |

No current app publishes or reads the last six; the bus still restores
their files if they exist.

### Handoff, notifications, and presence

| Topic | Payload | Published by | Acted on by | Kept |
|---|---|---|---|---|
| `OpenUrl` | `url`, `activate` | Nothing in Sola; `solactl emit` can | Browser (a new page window, in front if `activate` is set; ignores a message from itself); Shell (starts Browser with the URL when it is not running) | Ephemeral |
| `OpenImage` | `path`, `activate`, optional `app_id` (absent means Paint) | A second Paint launch, handing its paths to the running one | Paint, Preview (each only when addressed) | Ephemeral |
| `AppToast` | `text` | Browser (after Use as Desktop Background); `solactl emit` can | Shell (the top row, 5 seconds) | Ephemeral |
| `AppNotification` | `id`, `app_id`, `source`, `title`, `body`, optional `tag`, `tab_id`, `url` | Browser (pages and web apps), Calendar (reminders), Projects, Signal | Shell (a card on the desk) | Ephemeral |
| `NotificationActivate` | The clicked notification's `id`, `app_id`, `tab_id`, `url` | Shell | The app named by `app_id`: Browser (and its web apps), Calendar, Projects | Ephemeral |
| `NotificationDismiss` | `app_id`, optional `tag` | Signal (when messages are read locally or on another device) | Shell (removes matching live cards and puts out the top-row light) | Ephemeral |
| `AgentIsland` | A session's `key` (its pane), `name`, `project`, `state` (`Waiting` or `Done`), `title`, `since` | Projects; retracted when the session works again, closes, is looked at, or is dismissed | Shell (its island in the top row) | Sticky by `key` |
| `AgentIslandAction` | An island's `key` and what was done: `Show`, `Dismiss` | Shell | Projects (brings up its session's window, or lets it go) | Ephemeral |
| `ClientConnected` | An app id | `sola-bus` on `$identify`; replayed as the roster | No app; Monitor shows it | Ephemeral |
| `ClientDisconnected` | An app id | `sola-bus` when an identified connection closes | No app; Monitor shows it | Ephemeral |

## Ordering and delivery

- Each connection is read on its own thread, so one connection's messages
  are handled in the order sent. Storing, queueing, and persisting happen
  under one lock, and every subscriber receives messages in the order the
  bus handled them. Disk writes hold up all traffic until they finish.
- Each connection has an outgoing queue of 256 entries, written by its own
  thread; a subscribe's whole replay is one entry. The bus never waits for
  a subscriber. When a subscriber's queue is full, the bus does not drop
  the message: it logs `client fell behind; closing its connection` and
  closes that connection. The client connects again, subscribes again and
  gets a fresh replay, as after a bus restart. Nothing is dropped without
  the subscriber knowing; there is no acknowledgement or redelivery of
  ephemeral messages it missed while away.
- An ephemeral message reaches only the connections subscribed when the bus
  handles it.
- `BusClient` reads into an unbounded in-memory channel on its own thread;
  `emit` writes on the caller's thread.

## When the bus restarts

A new `sola-bus` process starts with only what is on disk: persistent
records come back; sticky records, the roster, and every subscription are
gone. `BusClient` does not reconnect by itself; the program that owns it
does:

| Program | Reconnects |
|---|---|
| Kit apps | Every 250 ms from the kit's bus poller, then re-sends the subscription given to `BusSetup` |
| `sola-river` | Every 20 ms, then re-subscribes and re-publishes `OutputGeometry`, `Windows` and each window's `WindowFacts` |
| `sola-session` | Blocks, retrying every second, then re-subscribes |

On every connection, `BusClient::connect` sends `$identify` and then the
messages queued while it had no connection. On every connection after the
first, it then re-publishes its *sticky outbox*: the last value of every
sticky or persistent record this client published and has not retracted.
Each process rebuilds its own records as it reconnects, so a client that
subscribes early receives some records by replay and the rest as live
messages. When two processes wrote the same record, the last to reconnect
wins. A message published after the bus died but before the client noticed
fails with a write error and is not queued; ephemeral ones are lost.

## Using the bus from Rust

In a kit app:

- `BusSetup::new(app_id)` takes the subscription (`.subscribe(kinds)`), the
  app menu (`.app_menu(...)`, `.window_menu()`), and call-plane methods
  (`.calls(owner, methods)`, see [Call plane](call.md)). `.install()`
  connects (retrying every 250 ms until the bus answers), identifies,
  subscribes, publishes `SetAppMenu` (and keeps it for the window's
  titlebar), and stores the client process-wide.
- `sola_kit::app::bus_subscription()` is an iced `Subscription` of
  `Arc<Message>`. A thread polls the client every 8 ms and reconnects after
  a bus restart; while no iced subscription is attached it buffers up to 512
  messages, dropping the oldest. The client has one receiver: use this or
  `try_recv`, not both.
- `sola_kit::app::bus()` returns the client behind a mutex, for `emit` and
  `retract`; it panics before `install` (`try_bus()` returns an `Option`).
  `set_bus_kinds(kinds)` changes the set re-sent after a reconnect.
- `sola_kit::apply_theme_update` applies a `Theme` message
  ([Theme and toolkit](theme.md)); `sola_kit::is_self_quit` recognises a
  `MenuAction` with action `quit` for the app, or a `CloseApp` naming it.

```text
// main(), before building the iced application:
sola_kit::app::startup(APP_ID);
BusSetup::new(APP_ID)
    .subscribe(&[TopicKind::Theme, TopicKind::MenuAction, TopicKind::CloseApp])
    .app_menu("Example", [("quit", "Quit Example", KeyCode::Q.meta())])
    .install();

// subscription():  sola_kit::app::bus_subscription().map(Msg::Bus)
// update(), Msg::Bus(m):
if sola_kit::apply_theme_update(&m, &mut self.theme) { return Task::none(); }
if sola_kit::is_self_quit(&m, APP_ID) { return iced::exit(); }
if let Some(topic) = Topic::parse(&m) { /* … */ }

// Publishing:
if let Ok(mut b) = sola_kit::app::bus().lock() {
    let _ = b.emit(Topic::AppToast(AppToast { text: "Saved".into() }));
}
```

Without the kit, use `sola_bus::BusClient` directly:

| Method | Does |
|---|---|
| `BusClient::new()` | An unconnected client; `send` and `emit` queue until it connects |
| `set_app_id(id)` | Sets `source` for later publications and sends `$identify` |
| `connect()`, `connect_to(path)`, `connect_blocking(interval)` | Opens the socket and does the reconnect work above; the last retries until it succeeds |
| `is_connected()` | False once the reader thread has seen the socket close |
| `subscribe(kinds)`, `emit(topic)`, `retract(topic)`, `send(message)` | Sends `$subscribe`, a typed publication or retraction, or a raw `Message` |
| `recv()`, `recv_timeout(d)`, `try_recv()` | The next message, waiting without limit, up to `d`, or not at all; `None` when nothing arrives or the connection is gone |
| `notify_fd()`, `drain_notify()` | A descriptor that becomes readable when messages arrive, for event loops such as calloop |

Decode a message with `Topic::parse(&message)`, which returns `None` for an
unknown topic or a bad payload.

## Watching and poking the bus

[Monitor](sola-monitor.md) shows live traffic and every stored record.
`solactl emit` publishes one topic ([solactl](solactl.md)):

```bash
solactl emit AppToast '{"text":"hello"}'
solactl emit OpenUrl '{"url":"https://example.com","activate":true}'
solactl emit CloseApp '"sola-preview"'
```

The payload is the topic's JSON form, the shape Monitor shows; a topic
without a payload takes any JSON value, such as `null`. In JSON,
`Encrypted` fields are `age1enc:` ciphertext. `solactl` connects as
`solactl`, publishes with `BusClient::emit`, waits 50 ms, prints
`emitted <Topic>`, and exits. A sticky or persistent topic is stored (and
written to disk) like any other publication and stays after `solactl`
exits. `solactl` has no general retract; `solactl background clear`
retracts `Background`. An unknown topic (the error lists the valid names),
invalid JSON, a payload that does not match, or an unreachable bus exits
with status 3.

To log every message the bus handles, give `sola-bus` a `RUST_LOG` that
includes `sola_bus::traffic=trace` (for example
`RUST_LOG=info,sola_bus::traffic=trace`). Each message adds a line with its
connection, topic, `sticky` flag, source, and keys to `sola.log`. Nothing
rotates `sola.log` on Oath, so turn the trace off again.

## Limits

- Topics are compiled in. An app cannot define one at run time, and
  processes built from different `sola-bus` sources can misread each
  other's subscriptions and payloads.
- No authentication or per-app permissions: any process can overwrite or
  retract any record.
- A subscriber that falls 256 entries behind is disconnected and must
  subscribe again; ephemeral messages it missed are gone.
- Sticky records do not survive a bus restart unless their owners
  re-publish them.
- A `state.yaml` that does not parse is replaced on the next persistent
  write, losing its other entries.
- No request/reply; use [the call plane](call.md).
