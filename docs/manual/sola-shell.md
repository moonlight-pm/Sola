# Shell

The Shell (`sola-shell`) draws the desk's own surfaces: the top row, the
bar, the launcher, the keyboard shortcuts overlay, the right-click menu,
notification cards and the screenshot marquee. It also decides where each window goes
(workspaces and zones) and owns the desktop's keyboard shortcuts.

## The desk

- **The top row** runs across the top of the output: a row of islands
  (pills 28 px tall) a 10 px gap in from the edges, with nothing behind
  them.
- **The bar** is the column on the left, 240 px wide, under the top row.
  It lists the windows of the workspace you are on.
- **Windows** fill the area right of the bar, in zones.

Every gap is 10 px: around the edges, between the bar and the windows,
and between windows. What shows through the gaps and the windows' rounded
corners is the ground: the background picture, or black without one
([Theme](theme.md#colors-from-the-background-picture)).

## Keyboard

These are the default keys. Every one of them can be changed in
**Settings → Keybindings**, which lists each action with its key; a key
that another action holds is offered to move, never shared. A system key
always includes Super. The zone keys are set in **Settings → Zones**
([Zones](#zones)). The same page lists the apps' menu keys: the ones
every app shares (Undo, Redo, Cut, Copy, Paste, Select All, Find), then
each running app's own; two apps may use the same key, but no app a
system key.

| Chord | Action |
|-------|--------|
| Super+Space | Open the launcher |
| Super+K | Keyboard shortcuts overlay (press again to close) |
| Super+Q | Quit the focused app: every window of it. One that isn't Sola's quits whole ([Session manager](session.md#applications-that-arent-solas)) |
| Super+H | Hide the focused window ([Hide](#hide)) |
| Super+L | Lock the screen (needs a password: [Security](security.md#locking)) |
| Super+CapsLock | Show the next window in the zone under the pointer (Super+Shift+CapsLock: the previous) |
| Super+Backtick | Show the focused app's next window on this workspace (Super+Shift+Backtick: the previous) |
| Super+1 … Super+9 | Show workspace 1 to 9 |
| Super+Shift+1 … Super+Shift+9 | Send the focused window to workspace 1 to 9 |
| Super+Tab | Next workspace (Super+Shift+Tab: the previous); [as islands](#workspaces-as-islands), past those switched off |
| Super+Keypad 0 | Move the focused window to Full |
| Super+Keypad 4 | Move the focused window to the left column (the default layout's) |
| Super+Keypad 6 | Move the focused window to the right column (the default layout's) |
| Super+Keypad Multiply | Float the focused window |
| Super+Keypad Enter | Move the focused window to Cinema |
| F13 | Screenshot of a selection, to the clipboard |
| F14 | Screenshot of the whole output, to the clipboard |
| F15 | Screenshot of the focused window, to the clipboard |
| Escape | Close the open launcher, overlay, menu or panel; cancel a selection |
| Play/Pause, Next, Previous | Media players (MPRIS) |
| Mute, Volume Up, Volume Down | The default output: mute toggles, volume steps 5% (up to 100%) |

The media keys work whatever has focus; the Shell runs
`solactl media <action>` for them. Escape belongs to the Shell only while
one of its surfaces is open; otherwise it goes to the focused window.

The keypad chords work with NumLock on or off. Sola turns NumLock on for
each keyboard at session start, so the pad types digits; press NumLock to
switch it to navigation keys. Caps Lock does nothing: it never locks and
its light never comes on (Super+CapsLock steps the windows under the
pointer).

**Super+CapsLock** steps through the windows of the zone under the pointer —
the zone of the window you see there — in their order in the bar,
starting from that one. Over a floating window, it steps through the
floating windows under the pointer. With the pointer over the bar, the
top row or a gap, it steps through the focused window's zone. **Super+Backtick** steps through the windows of
the focused app on this workspace, in their order in the bar; the
titlebar's Window → Cycle Windows does the same.

While the launcher or the shortcuts overlay is up, every other shortcut
except Super+K is ignored; while the screenshot marquee is up, every
shortcut but Escape is. Any other shortcut first closes an open menu or
panel, except the screenshot chords, which copy the screen as it is.

The focused app's menu shortcuts that use Super (Super+C, Super+T, …) are
taken by the Shell while that app has focus and handed to it as the menu
choice, so a shortcut and a click on the menu item do the same thing.

**Close Window** (Super+W) closes the focused window, as its bar row's ×
does, and an app ends when its last window closes. **Quit *App*** (Super+Q)
closes every window of the focused app at once, and it ends. Both are in
each app's own menu; an app that isn't Sola's has no menu of its own, so the
Shell gives it one with these items. Browser pages, Paint and Projects give Super+W their own close, which
does the same. Editor alone is different: Super is Emacs's Meta there, and
there only, so Super+W copies (its menu has the item, with no key).

### Focus

Focus follows the pointer: when the pointer rests on another window for
200 ms, that window takes the keyboard. It does not come forward. Only a
moving pointer leads focus: when a keyboard switch, a new window or a
close leaves the pointer resting on another window, focus stays where it
went until you move the pointer. A click on a window focuses it and brings
it forward. The Shell's own surfaces never take focus from the pointer.

### Shortcuts overlay

Super+K, or **Keyboard Shortcuts** in the flower menu, opens a card of
every shortcut: the Shell's (groups Shell, Workspaces, Capture and
Window), then the focused app's menu items (in groups named after its
menus). Type to filter by name, group or chord; ↑ and ↓ move, Enter or a
click runs the item. Escape or Super+K closes it, and so does a click on
the pad around the card. **Exit Sola**, **Sleep**, **Restart Computer** and
**Shut Down** are left out, so a filter and Enter cannot end the session.

## The top row

Left to right:

- **The flower**, in its own circle, opens the flower menu. It is Sola's
  amber unless the look recolours it
  ([Theme](theme.md#shell-tokens)).
- **Agent islands**, one per Projects session that asks you something or
  has finished ([below](#agent-islands)).
- A **message** in the middle of the row, for five seconds, when there is
  one: a launch that failed ("Failed to launch …"), an app that exited
  with an error ("… exited (code N)", "… killed (signal N)"),
  "Screenshot copied". On a narrow screen it sits just left of the
  right-hand islands rather than over them.
- On the right, an island per group: the apps with news and mail; the
  mouse battery and Bluetooth; the volume spectrum; CPU, GPU, VRAM and
  MEM; RX and TX; the clock.

Click an item for its panel; its island lifts while the panel is open.
Click it again, press Escape, or click a window to close the panel.

### Flower menu

| Item | What it does |
|------|--------------|
| Launch Application… | Opens the launcher |
| Settings… | Brings Settings forward, or starts it |
| Keyboard Shortcuts | Opens the shortcuts overlay (Super+K) |
| Lock Screen | Locks the screen (Super+L; [Security](security.md#locking)) |
| Lock Vault | Locks the vault at once ([Vault](sola-vault.md#locking)); there only while the vault is unlocked |
| Exit Sola | Ends the desktop session (`Shutdown` on the bus); on Oath the console then has the screen, and `oath desk` brings the desk back |
| Sleep | Puts the machine to sleep; a key or the mouse wakes it |
| Restart Computer | Restarts the machine |
| Shut Down | Powers the machine off |

Sleep (and the bar's [Sleep button](#kept-apps-and-sleep)), Restart
Computer and Shut Down have no confirmation and no shortcut. On Oath they
run `sudo /bin/oath set host:local power=sleep` (or `power=reboot`,
`power=halt`), then `sudo /bin/oath apply --confirm host:local`; a sleep's
apply returns when the machine wakes (Oath R84 or later; an older Oath
refuses `sleep`). A key, the mouse, the power button, or with wake-on-LAN
on (`net:net0 wake=true`) a magic packet wakes it (`oath wake <MAC>` from
another Oath machine sends one); the desk comes back as it was. Before a
sleep the screen goes black over about half a second (the compositor's
black over everything), and comes back when the machine wakes. Off Oath
they ask logind (`loginctl suspend`, `reboot`, `poweroff`). Sola has no
password prompt, so they work only when sudo (or logind) lets you run them
without one. A failure shows **Could not sleep**, **Could not restart
the computer** or **Could not shut down**, and on Oath puts the catalog's
`power` back to `run`.

### Clock and calendar

The clock reads `HH:MM Day YYYY-MM-DD` (for example
`14:05 Thu 2026-10-29`) and updates every ten seconds. Its panel is a
month: six weeks from the Sunday on or before the 1st, the days of the
months either side faint, today on an accent circle. ‹ and › step the
month; **Today** comes back to this one (dim while this month shows). The
panel always opens on this month.

Under the month, **Today** lists today's events from Calendar: a bar in
the event's calendar colour, the time (or "all day") and the title, with
the count at the right. An event that has ended dims; one under way is
brighter. Click one and Calendar shows it, starting Calendar first if it
is closed. Past five events, **N more in Calendar** opens Calendar. With
none, it says **Nothing today**. The list is what Calendar last
published, so it is there with Calendar closed; it appears once Calendar
has run.

### CPU, GPU, VRAM, MEM, RX and TX

Each is an LED graph of the last 12 seconds, a column a second, five dots
tall. A dot lights once its column reaches its middle. CPU, GPU, VRAM and
MEM are drawn in the theme's text colour, its warning colour from 75% and its
danger colour from 90%; RX is in the accent and TX in the success colour,
each scaled to its own recent peak. GPU is how busy the card's processor
is and VRAM how full its memory is; both show only for an NVIDIA GPU that
NVML can read.

Click one for its panel: the value in large type, then the last 60
seconds as columns tinted the same way, with the peak.

- **CPU**: the model and its cores and threads; per-thread load as a
  column per thread (a gap between threads, two between cores); the top
  processes with LED bars; load averages and uptime.
- **GPU**: the card and its memory; the top processes by how much of the
  processor they used in the last five seconds; temperature, power and
  fan.
- **VRAM**: the card and its memory; used and total, with a row of LEDs;
  the top processes by VRAM.
- **MEM**: total memory; a row of LEDs (used lit, cache dim, free dark)
  with the three figures; the top processes by memory; swap and
  pressure.
- **RX** and **TX**: the rate, the interface; its address and the bytes
  moved this session.

### Volume

The volume island is a 12-band LED spectrum of what the default output is
playing (green at the bottom to amber at the top), dimmed while the
output is muted or at zero. It shows while PipeWire runs, even when
WirePlumber stops answering. Click it for
the volume panel: **Output** and **Input**, each with its level, a slider,
a mute button and its devices. Click a device to make it the default
(`wpctl set-default`). While WirePlumber is stuck, the panel keeps the
last level and default it saw, and a change waits until WirePlumber
answers.

### Apps with news, and unread counts

- **An app with news**: an app that sends a notification while you are
  not in it shows its icon here, in the accent: a Sola app's glyph, a web
  app's favicon (the one it was made with). The newest comes in at the
  left; one already here keeps its place. Click it to go where its newest
  notification goes, as clicking its card does. Being in the app again
  (clicking it, a row in the bar, the pointer resting on its window) puts
  the icon out, and an app can also clear its own light when its news is
  read elsewhere (such as Signal read on another device). An icon shows
  only while its app has a window. Projects is not here: its sessions have
  [islands of their own](#agent-islands).
- **Unread counts (Mail, Signal)**: an app that reports an unread count
  shows its icon and count at the right of the island while it has a window
  and unread items remain (Mail's envelope and inbox count; Signal's bubble
  and unmuted unread count). It is in the accent while the app is lit (its
  count went up or a notification arrived since you were last in it), plain
  otherwise, and clears when unread reaches zero or its notifications are
  dismissed. Click it to bring the app forward.

### The mouse and Bluetooth

Their own island, right of the apps'.

- **The mouse**: a Lamzu mouse on its 4K receiver (`3554:f510`) shows its
  battery: a mouse glyph and a percent, in the warning colour at 20% and
  below, the danger colour at 10% and below, with a charging glyph while
  it charges. A sleeping mouse does not answer, so the Shell asks every
  ten seconds until it does (the chip appears soon after you first move
  the mouse); after that it asks once a minute. The number dims after ten
  minutes without an answer (asleep, off, or out of range), and the chip
  goes when the receiver is unplugged. The Shell needs read and write
  access to the receiver's hidraw node; without it there is no chip. On
  Oath, give it with `sudo oath set host:local seat_hid='["3554:f510"]'`
  and `sudo oath apply host:local` (Oath 220c74bb6867 and later). Other
  receivers and the wired cable are not read. The chip has no panel.
- **Bluetooth** shows while BlueZ has an adapter: dim and crossed out
  while it is off, its connected glyph while a device is connected. Its
  panel has a switch for Bluetooth, the connected devices
  (**Disconnect**), the paired ones not connected (**Connect**), and
  **Add device**, which searches and lists named devices nearby (**Pair**)
  until **Done**. A device that needs a PIN or a passkey asks in the
  panel. A device you pair or connect here is trusted, so a keyboard or
  mouse comes back by itself after a sleep, a restart or a
  **Disconnect**: press a key or move it. A Bluetooth device does not
  wake the machine from sleep (Oath's sleep wakes on USB keys and mice,
  the power button and Wake-on-LAN). The Shell reaches BlueZ on the system bus, at
  `DBUS_SYSTEM_BUS_ADDRESS` when it is set, else
  `/run/dbus/system_bus_socket`. On Oath that is `svc:dbus-system`, and
  BlueZ is `svc:bluetooth`; the `desk` profile has both, and a machine
  installed before them adds them with `oath new` (Oath's manual,
  Services).

## Agent islands

When a Projects session asks you something (a permission, a question) or
finishes its turn, an island for it appears in the top row after the
flower, the newest first: a diamond for a question, a check for a
finished turn, then the project's name and the tab's in parentheses
("Sola (root)"), and for a question what it wants ("wants to run …"). What
does not fit in 340 px is cut with an ellipsis. A project on another
computer goes by its folder alone, without "on <computer>". When the
islands reach the middle of the row, a **+N** island lists the rest.

Click an island and its session's window comes up, on whichever workspace
it is. Hover one and a **×** takes its mark's place: click that to let the
island go without looking; the session carries on, and the island stays
gone until the session next asks or finishes. A row of the +N list works
the same way, with its × always showing, and the list stays up for the
next one.

An island also goes when the session moves on, and when you look at it
yourself: its window has the keyboard. While the desk is fading idle you are away, so a session in
the focused tab gets an island too.

## The bar

The bar lists every window on the workspace in one order of its own, not
grouped by zone. Each row is the app's icon and the window's title (the
app's name while it has none); a tab with an icon of its own — a browser
page's favicon — shows that instead.

The apps that open a window per document — Browser (its pages),
Projects, Terminal, Paint, Design and every [web app](web-apps.md) — keep
their windows together in a **group** once a workspace has two of them: the
app's name in small capitals, with its windows a step in under it. One
window is a row of its own, as is every window of any other app (Mail,
Settings, Calendar, Steam, games), and these rows come first, above every
group.

Click a group's name to fold it to one line, and again to open it: folded,
the line says how many windows it holds, shows the loudest mark among them
(an amber diamond while one waits on a decision, else a spinning ring while
one works), and reads brighter while one of them has focus. Each workspace
folds its own groups, and they stay folded across restarts. A bar longer than
the screen scrolls with the wheel; it has no scrollbar.

A Projects window's row names up to three things,
drawn apart: the project, the session in a quieter ink (when it is not the
project's main one), and, when the session runs on another computer, that
computer as a chip in its prompt color.

- **The focused window's row** is the bright pill, in the theme's
  highlight colour.
- **A window its zone is showing** is lifted a step while that zone is on
  screen, and in full ink without the lift while it is not (Full while the
  halves are up, or the halves while Full is).
- **Windows behind** are muted.
- **A hidden window** (Super+H, or its yellow light) says *hidden* on
  its row.
- **Activity**: a window that is working shows a turning ring in place of
  its icon, and one waiting on a decision a diamond, so the title does not
  move. Projects marks each session's window by its session, and Design
  marks a project's window while an agent works
  in one of its canvases.

Click a row to show its window in its zone and focus it (its workspace
and zone come on screen with it, and a hidden window comes back). Hovering a
row shows a red close dot: it closes that window as the window's own
close dot would. Drag a row to move it in the list; the window stays in
its zone and nothing on screen changes. A row in a group moves only
within its group; drag a group by its name to move it among the groups.
A row of its own moves among the other rows of their own, above the
groups. Clicking a group's name does nothing.

While an app starts from the launcher, a faint row with its name and a
turning ring stands where its window will land; the window takes its
place when it opens (or the row goes after 20 seconds, or when the launch
fails).

A new window's row goes right after the row of the window that had focus
when that window is in the new one's group: a page opened with a link
from a page, a Terminal tab from a terminal. Windows opened behind it
from the same window stay in the order you opened them. Otherwise a
window of a group goes to the end of its group (a link opened from
Terminal puts its page at the end of Browser), and an app's second window
starts its group with the first, right after the group that had focus (at
the top of the groups, when a row of its own had focus). A window of its own
goes right after the row of its own that had focus, else at the end of
those rows. A new Projects session goes after its project's other
sessions.
A dialog has no row: it rides above the window it belongs to.

When a group is down to one window, that window becomes a row of its own.
The group keeps its place on that workspace, unseen, and comes back there
when the app has two windows again.

### Kept apps and Sleep

An app can be **kept** in the sidebar: when its last window closes, its
row stays where that window was, quiet (its icon and name faint, no close
dot), and a click on it starts the app. A turning ring takes the icon's
place while it starts, and the new window takes the row. While the app has
windows they are its rows, as for any app; an app that groups its windows
(Browser, Paint) keeps one row once they are all closed. A kept row is a
row of its own like any other: drag it among those rows, and it stays
where you put it. It is on the workspace its last window was on.

Keep an app with the switch on its row in Settings → Applications (every
app is there: Sola's own, the ones added to the launcher, Steam and games
among them, and web apps), or from its own menu (the first in its
titlebar, under its name): **Keep in Sidebar**, and **Remove from
Sidebar** to let it go. Which apps are kept travels as the persistent topic
`KeptApps`; where each quiet row sits is saved with the bar's layout.

With Settings → Applications → Sidebar → **Sleep button** on, a round
moon sits centred at the foot of the bar, in the theme's colours: a click
puts the machine to sleep, as the flower's **Sleep** does.

The bar's layout (the workspaces, each window's place and zone, the
places of empty groups and of kept apps' rows) is saved in `~/.local/state/sola/shell/tabs.json`. Windows that come back within
two minutes of the Shell starting take their saved places, and a window
whose app restarts within 30 seconds takes the place it left.

### The head and the workspace menu

The head of the bar names the workspace you are on. A diamond beside the
name means a window on another workspace waits on a decision; a dot, that
an app with unread messages (Mail, Signal) on another workspace has unread
items.

Click the head for the workspace menu: every workspace (the current one
checked, Super+1 to Super+9 beside the first nine; click one to show it),
then, for the current one:

- **New Workspace** adds "Workspace N" after the current one and shows
  it.
- **Rename…** turns the menu into a field: Return renames, Escape
  cancels. An empty name keeps the old one.
- **Move Left** and **Move Right** move it in the order (dimmed at the
  ends).
- **Delete** removes it. Its windows join the workspace before it (the
  next one, for the first), in the same zones, at the end of its bar (a
  group's windows in that app's group there). The last workspace cannot
  be deleted.

### Workspaces as islands

Settings → Appearance → Workspaces → **Islands in the top row** takes the
head off the bar and puts each workspace in an island of its own, right of
the flower. An island shows the workspace's number (its place: Super+1 to
Super+9), its name and a dot. On a workspace you are not on, a diamond means
a window there waits on a decision, and an app icon (such as Mail or Signal)
that a window there has unread messages. When other islands follow (Projects sessions asking or
finished), a thin line sets the workspaces apart from them.

- **Click** an island to show that workspace. Click the one showing for its
  menu: New Workspace, Rename…, Delete.
- **Drag** an island to reorder the workspaces; the numbers follow.
- **The dot** says whether Super+Tab stops there: lit, it does. Click it to
  change that. Unlit, Super+Tab and Super+Shift+Tab pass over the workspace;
  Super+1 to Super+9 and a click still show it. With every other workspace
  unlit, they stay where they are.

Turning the setting off brings the head back, and Super+Tab steps through
every workspace again. The dots are kept for the next time.

## Workspaces

Each workspace has its own windows and its own bar; only the workspace
you are on is on screen, along with any [pinned windows](#pinned-windows). A
fresh desk starts with **Main** (number 1).

- **Super+1 … Super+9** shows a workspace; its last focused window takes
  the keyboard.
- **Super+Shift+1 … Super+Shift+9** sends the focused window there, into
  the same zone, at the end of its app's group there (at the end of that
  workspace's bar, when it has none), shown in its zone. You stay where
  you are.
- **Super+Tab** and **Super+Shift+Tab** step through the workspaces,
  wrapping.

Showing a window that is on another workspace (from a notification, an
agent island, Mail's chip) shows that workspace.

### Pinned windows

A pinned window is on every workspace. **Window → Pin to All Workspaces**
pins the focused window, any window, and leaves you where you are; the item
shows a check while it is pinned, and choosing it again unpins it. It has no
key for now.

- **On each workspace** it has a row with a small pin, in that app's group
  there, and it counts toward the group (one Terminal of your own and one
  pinned Terminal make a group). The row's place and what is on top are that
  workspace's own: a pinned window landing on a workspace goes to the end of
  its bar, and does not cover what shows there unless its zone shows nothing.
  A new workspace starts with the pinned windows. Clicking a pinned row stays
  on the workspace you are on.
- **One zone:** the window is in the same zone everywhere. Moving it on one
  workspace moves it on all, and brings it up only where you are.
- **Unpinning** leaves it on the workspace you are on, and it leaves the rest.
- **Super+Shift+N** sends it to workspace N and unpins it.
- **Closing** works from any workspace, the usual ways, and closes it
  everywhere.

Each workspace's places for its pinned windows are saved with the rest of the
bar, so they come back pinned after a restart. A Browser page keeps the profile
it has while pinned, so it stays signed in; unpinned, it runs the profile of
the workspace it stays on, like a page sent there (see
[Profiles](sola-browser.md#profiles)); **Adopt Workspace** in its Browser
menu gives it the profile of the workspace showing. A web app's window keeps
its own, until its Adopt Workspace.

Each workspace has a browser profile of its own, which goes by the
workspace, not its name. Browser pages on a workspace share its
sign-ins, and a page sent to another workspace reopens there under that
workspace's profile. A web app's window keeps its own profile wherever it
is, until **Adopt Workspace** in its menu
([Browser](sola-browser.md#profiles)).

## Zones

The area right of the bar is a grid of equal cells, one row and two
columns by default. A zone is a rectangle of those cells; besides the
grid's zones there are always three more:

| Zone | Where it is |
|------|-------------|
| Full | The whole area right of the bar: every cell |
| A grid zone | Its cells of that area |
| Cinema | The whole screen, over the top row and the bar |
| Floating | Its own rectangle, above the tiles |

A tiled zone (Full, a grid zone, Cinema) shows one window at a time; the
others in it wait off screen until you show them. Zones that cover the
same cells take turns: showing a window in a zone takes away every zone
that overlaps it, and a zone taken away comes back once nothing covers
its cells. So showing a window in Full takes the columns away, and
showing one in a column brings the columns back. A zone keeps its size
when its neighbours are empty. Every floating window on the workspace
shows, the last one raised on top.

A new window comes up in the zone you were last looking at. The first
window of a workspace goes to Full, and so does one opened while Cinema
is up. Scope, Preview and gamescope float from the start, and so does an
app whose window you floated, until you tile it again.

A Projects session started by another session opens on that session's
workspace, in the zone last used there, with its row after that session's
and behind what the zone shows; you stay where you are. With `--select` it
takes you there. A session whose window is pinned, or that has no window
here, starts its new one on the workspace you are on.

- **A zone's key** (Super with the key you gave it; Keypad 0, 4 and 6 by
  default) moves the focused window there. It shows there and keeps the
  keyboard; its row stays where it is. Nothing toggles: to change a
  window's size, send it to another zone.
- **Super+Keypad Multiply** floats it, shrunk 50 px in on each side from
  its tile. Its app's windows then come back floating at that rectangle,
  and a float you move or resize is remembered for its app. Moving a
  window out of Floating forgets the rectangle.
- **Super+Keypad Enter** moves it to **Cinema**: the whole screen, drawn
  alone. Nothing of the desk shows over it or through it: no top row,
  bar or floating windows, and black instead of the background picture.
  The launcher and Super+K still come up over it, and it stays
  fullscreen under them; a badge set with `solactl badge` shows in its
  corner ([Compositor → Badges](compositor.md#badges)), and an app that
  has a drop-down terminal can bring it down
  ([Drop-down terminals](#drop-down-terminals)). An app that asks for
  fullscreen (a game, a video, F11) goes to Cinema, and back to its zone
  when it leaves fullscreen.

Closing the window a zone shows brings back the one it showed before, so
closing a page you just opened returns to the page it came from. When the
focused window closes, the keyboard goes to the window now showing in its
zone, else to the window in front.

### Drop-down terminals

An app can have a drop-down terminal over it while it is in Cinema, so you
can type to something (a session, a shell) without leaving a fullscreen
game. It is off for every app until it is given one with `solactl dropdown
set <app-id> --command …` ([solactl](solactl.md#dropdown)); Settings has
no page for it.

- While a window of that app is in Cinema, its key (Super+J unless set
  otherwise) brings the terminal down across the top of the screen, 40 %
  of its height unless set otherwise, over the app and letting it show
  through. It runs the app's command, started afresh each time.
- It has the keyboard while it is down, and keeps it when the pointer
  moves over the app; a click on the app gives the app the keyboard, and a
  click on the terminal takes it back. Super+V pastes and Super+C copies
  the selection.
- The same key sends it away, ending its command, and the keyboard goes
  back to the app. The command ending (`exit`, Ctrl+D) does the same, and
  so does the app leaving Cinema.
- The app stays fullscreen the whole time, but it does lose the keyboard:
  a game may turn its sound down or slow its frame rate while the terminal
  is down, as it would for any other window.
- Elsewhere the key is what it is in the app that has the keyboard (Super+J
  is Projects' own drop-down there).

### Settings → Zones

The page draws the screen at its shape, with the top row and the bar,
and the grid's cells and zones on it.

- **Rows** and **Columns**: − and + take away the bottom row or the right
  column, or add one. Adding keeps every zone on its cells (so they get
  smaller); taking away a row or column with zones on it marks them and
  asks before deleting them.
- **Add Zone**: drag across the cells it should cover (or click one),
  then press its key; Super is added. Esc leaves it without one.
- A zone's row opens **Change Key**, **Clear Key**, **Edit Cells** (choose
  its cells again; its key stays) and **Delete**. Full, Cinema and
  Floating cannot be deleted; their keys can be changed or cleared.

Each zone shows as its key and a little drawing of it; in lists without
a drawing it is named by its place ("Column 1", "Row 2").

## Titlebars

Every Sola window draws its own frame: a titlebar with three lights, the
app's menus (the first under the app's name in bold), the **Window** menu,
and the window's title at the right. The lights are coloured on the focused
window and grey on the others:

- **Red** closes the window.
- **Yellow** hides that window, as Super+H does ([Hide](#hide)). Its row
  stays in the tab bar, marked *hidden*; its zone shows its next window.
  Click the row (or step to it with Super+Backtick) and it comes back.
- **Green** opens a sheet under it with a little drawing of the screen for
  each zone of your layout ([Zones](#zones)), then Full, Cinema and Float.
  Pick one, by mouse or with the arrows and Return, and the window moves
  there. Esc or a click elsewhere closes it.

A menu that does not fit is left out. The top row has no app menus. A
focused window's frame has a lit rim.

Windows of other programs (XWayland, other Wayland apps) have no Sola
titlebar. The compositor gives them the same rim, and rounded corners
while they are tiled (a floating one keeps square corners); the
shortcuts work on them as on any window.

### Window menu

An app's last menu is the **Window** menu (an app can replace it). It
holds **Hide** (Super+H), **Cycle Windows** (Super+Backtick), **Pin to All
Workspaces** ([pinned windows](#pinned-windows)), **Float**, the grid's zones
(named by their place), **Full** and **Cinema**, then a **Send to** item for
each workspace (the showing one checked), each with its key now, so each of
those keys also has a mouse path. The zones and workspaces follow the desk as
it changes. The Shell acts on the focused window.

## The right-click menu

A right-click in a Sola application asks the Shell for the desk's
right-click menu. The Shell draws it over the window, in the look of its
other menus, and it can reach past the window's edges. The application
says what the click landed on (a field, a selection, a link, a picture, a
page), never the text itself, and which rows it adds; the Shell adds the
Edit rows and the vault's, and sends back what you chose.

It opens in:

- every single-line text field of a Sola application: Settings, Mail,
  Calendar, Vault, Browser's location bar and vault panel, and the rest;
- a page in Browser, and in a web app's window
  ([Browser](sola-browser.md#page-menu));
- a pane in Terminal and in Projects;
- a letter in Mail, a reply in Bots, an event's notes in Calendar.

It does not open in other programs' windows (XWayland and other Wayland
clients), in the Shell's own fields (the launcher, the shortcuts
overlay's filter, renaming a workspace), or in other multi-line text (a
draft in Mail, an item's notes in Vault). In a Terminal or Projects pane whose
program has asked for mouse reports (vim with the mouse on, htop), the
right-click goes to that program and no menu opens. With the Shell not
running, a right-click opens nothing.

### Rows

From the top, a hairline between groups:

1. **The application's rows**, when it has any: a page's (see
   [Browser](sola-browser.md#page-menu)), a pane's **Copy** (with a
   selection) and **Paste**, a letter's **Open Link** and **Copy Link**
   (on a link, or a picture that is one). Each shows the key the application's own
   menus give it. A row can open one level of submenu.
2. **Edit**, by what the click landed on: **Cut** with a selection in a
   field you can type in, **Copy** with a selection, **Paste** where you
   can type, and **Select All**. Never Cut or Copy out of a password
   field. Each shows its key from Settings → Keybindings. In a text
   field, the right-click first gives the field the keyboard and puts the
   caret where you clicked, unless you clicked in the selection.
3. **Vault ▸**, where you can type.

**Vault ▸** follows the vault ([Vault](sola-vault.md)):

| The vault | Vault ▸ shows |
|---|---|
| Not running | **Vault isn't running** |
| Signed out | **Sign in to Vault…**, which brings Vault forward |
| Locked | **Unlock Vault…**, which brings Vault forward; right-click again once it is unlocked |
| Unlocked | On a page, the page's logins first, each with its username at the right; then **Search vault…** |

An item opens its values: every value it has, each under its label, in
the order its record in Vault shows them. Every field you can type in
gets them all, a password field too.

- **Fill**, on a page and for the page's own logins only: the whole
  login into the page, as Browser's vault panel fills it
  ([Filling a page](sola-browser.md#filling-a-page)).
- A login: **Username**, **Password**, and **One-time code** (the code
  at that moment, when the login has one), then each **Website**.
- A card: **Cardholder**, **Brand**, **Number**, **Expiration**
  (`MM/YY`), and **Security code**. An identity: its name, username,
  company, numbers, email, phone, and address, a line each. A bank
  account, a driver's license, or a passport: each of its fields. An SSH
  key: **Fingerprint** and **Public key**, never its private key.
- Then the item's custom fields, hidden ones too, by their names, and
  **Notes**.
- The column says **Reading the item…** until the vault service has
  said which values the item has (the Shell asks it when the column
  opens), or why it could not.
- An item that asks for your master password shows its values dimmed,
  under them **Asks for your master password**, and **Open in Vault…**,
  which brings Vault forward on the item.

**Search vault…** turns the column into a search field over every item,
of every kind: type, and the matches show, the most recently used first,
as many as fit on the screen up to sixteen (never fewer than eight). ↓
or a click moves into them, and → or Return opens one's values: no
**Fill**, since a match can be any site's. ← in an empty field goes back
to the vault's rows. Items in the trash are not searched.

### Vault values

A value you pick goes straight in, never through the clipboard: into a
text field at the caret, replacing any selection; into a page at its
caret; into a Terminal or Projects pane typed as keys, with no Return
after, so a `sudo` or `ssh` password prompt takes it. A value of more
than one line (notes) goes into a pane as a paste, bracketed when the
program there asks for it, so its lines do not run as commands one by
one.

On its way, only the vault service and that one application see the
value. The Shell asks the service to deliver the item's field to the
application's process; the service keeps the value against a one-time
ticket that only that process can collect, for up to a minute; the Shell
sends the application the ticket on the bus; and the application collects
the value from the service's socket and puts it in. The Shell itself sees
item names, usernames, and the labels of an item's values, never a
value ([Who may use it](sola-vault.md#who-may-use-it)).

The service refuses a value from an item that asks for the master
password, or from one in the trash, and the top row says why ("Vault:
This item asks for your master password — open it in Vault."). Locking
the vault drops a ticket not yet collected.

### Keys and placement

| Key | Action |
|---|---|
| ↑ / ↓ | The previous or next row, wrapping, over the hairlines |
| → | Open the row's submenu |
| ← | Back to the column before (in **Search vault…**, once its field is empty) |
| Return | Choose the row |
| Escape | Close the menu, choosing nothing |

Hovering a row highlights it and opens its submenu; a click chooses it. A
click anywhere else closes the menu. Afterwards the keyboard goes back to
the window.

The menu opens at the pointer, over the window you clicked. When it would
pass the screen's right or bottom edge, it opens to the left of the
pointer or above it instead. Each submenu opens beside its row, on the
left when there is no room on the right. The whole menu stays inside the
screen's 10 px edge.

## Launcher

Super+Space opens the launcher; type to filter the apps and press Enter
(or click) to open one. An app that is already running comes forward
instead of starting again: its last used window is shown in its zone, on
its workspace, and takes the keyboard, hidden or not. **Terminal** always opens a new tab, in a window of
its own, right after the focused window, **Editor** a new empty file, and a
web app opens another window. **Projects** and **Browser** ask
first (below). Escape closes the launcher; so does a click outside the
card.

When no app matches what you typed, the [Browser](#browser) rows take their
place, so a search or an address needs only Super+Space, the text, and
Enter. Delete back to a match and the apps return.

Super+V pastes into the launcher's field (an address for Browser, say),
and Super+C / X / A copy, cut and select in it, whatever app was focused
when it opened. The same holds in the Super+K overlay.

### Projects

Picking Projects opens a Projects window to pick a project in, starting
Projects first if it is not running; the launcher closes. That window
lists the folders of `~/Projects` with their sessions, and another
computer's ([Projects](solactl.md#projects-solactl-projects)).

### Browser

Picking Browser turns the launcher into a field scoped to "Browser": type
an address or what to search for, as in the browser's location bar.

- With nothing typed, your six latest visits are listed.
- The first row is what Enter does: open the address, or go straight to
  the top result of the search (Kagi). A search also offers Kagi's
  results page.
- Under them, the pages you have visited that match: those whose site
  starts with what you typed first, then those whose site, title or
  address holds it.
- Picking a row opens it in a new page window right after the focused
  window; the browser starts if it is not running.
- Escape goes back to the apps; again closes the launcher.

## Hide

Super+H (or the window's yellow light, or **Hide** in the Window menu)
takes the focused window off the screen without closing it: the
compositor stops drawing it and the app keeps running. Its row stays in
the bar, marked *hidden*; its zone shows its next window, or gives its
room away, and the keyboard goes to what shows there. The app's other
windows stay on screen, and a window it opens later shows as any new
window does (a link from Mail opens in Browser even with a Browser window
hidden).

To bring it back: click its row in the bar (or reach it with
Super+Backtick). Anything that brings its app forward on its last used
window brings it back when that is the hidden one: picking the app in the
launcher, clicking one of its notifications or its icon in the top row,
or an event in the clock's panel.

Hiding the last window on screen leaves the top row, the bar and the
ground.

## Notifications

A notification arrives as a card at the top right, under the top row: the
app's icon, the source, the title and the text. Click it to bring its app
forward (the app is told which notification it was); × dismisses it. Up
to three cards show at once. A card leaves after six seconds; a newer
card pushes the oldest out. Either way its app stays lit in the top row
until you are in it ([Apps with news](#apps-with-news-and-unread-counts)); × on
the app's newest card puts it out too, and an app can withdraw its own cards
and light when the underlying item is read elsewhere (for example, Signal
messages read on another computer or phone).
Calendar's reminders are the exception: they stay until you click or
dismiss them (up to six). A notification that updates an earlier one
(the same tag) replaces it rather than stacking.

An app that asks to open a kind of link or file in place of the app
that does now gets a card above the others, **Default app**: "Open
mailto: links with *App* instead of *Mail*?", with **Keep Mail** and
**Use *App***. It stays until you answer; only **Use** changes it
([Opening links and files](session.md#opening-links-and-files)). An app
that already opens it, or does not claim it, gets no card; a newer
request replaces one still waiting.

There is no list of missed notifications: what is left of one is its
app's icon in the top row.

## Screenshots

F13, F14 and F15 copy a PNG to the clipboard and show
**Screenshot copied** in the top row. They write no file and open no
viewer. The clipboard is offered at once, so you can paste right away;
the paste waits until encoding finishes.

- **F13** first freezes the output as it is (open menus, panels
  and text selections stay in the still), then shows a marquee on that
  still at full brightness, with no dim. Drag a rectangle to copy it;
  Escape, or a drag too small to be a rectangle, cancels. The crop comes
  from the freeze, not from a second capture.
- **F14** copies the whole output.
- **F15** copies the focused window's own buffer. The window
  does not come forward. `solactl compositor screenshot --app` does the
  same but writes a PNG file
  ([solactl](solactl.md#compositor-solactl-compositor)).

The keyboard returns to the window that had it.

## The idle fade

The desk's surfaces (the windows, the bar and the top row) are drawn over
the background picture at the desk's opacity: 90% at first, 50–100% in
Settings → Appearance → Desk. The fade and the dim are set in Settings →
Appearance → Idle, and both are on at first:

- **Fade the windows when idle**: after **Start after** minutes with no
  input (5 at first, up to 60), everything fades into the picture over
  **Fade over** minutes (30 at first, up to 120).
- **Then dim the background**: once only the picture shows, it dims after
  **Dim after** minutes (60 at first, up to 240) over **Dim over**
  minutes (30 at first, up to 120), to a tenth of its light.
- **Then sleep** (off at first): once the dim is done (or, with the dim
  off, once the windows have faded), the machine goes to sleep, as the
  flower's **Sleep** does.

Any input brings it all back within a second. The compositor draws both
([Compositor](compositor.md)) and says on the bus when the last step is
done (`IdleFade.done`); the Shell puts the machine to sleep then.

The flower and the agent islands stay at the desk's opacity while
everything else fades, so a session waiting on you can still be seen and
answered. Only the dim that follows covers them. Once the fade is full,
the Shell tells apps their tab windows are off screen (the browser rests
its pages) until you are back. A window that fills the screen (Cinema, a
game's windowed fullscreen) is fully opaque and nothing fades while it is
up, nor while an app keeps the screen awake.

Videos in the Browser are always fully opaque, while the rest of the page
is at the desk's opacity. A video you are watching (playing with sound and
mostly in sight) holds the fade where it is until it stops.

## Limits

- A hidden window shows again when the shell restarts (a desk restart).
- There is one output layout: Full and two equal halves.
- The Window menu and the shortcuts overlay also list **Top**,
  **Bottom**, **Top Middle**, **Full Middle**, **Bottom Middle** and
  **Middle Right**, with keypad chords. On this layout they do nothing,
  and the Shell does not take those chords.
- Notification cards cannot be answered in place; a click goes to the
  app.
