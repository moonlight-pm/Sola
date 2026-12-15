# Sola

Sola is a Wayland desktop shell — a full compositor and desktop environment
built in Rust. UI is pure Rust via **Iced** (`sola-kit`); River is the
Wayland compositor, bridged by `sola-river`.

## Session start

1. This file.
2. [`CURRENT.md`](CURRENT.md) — living priority and dogfood/runtime state.
3. [`docs/capabilities.md`](docs/capabilities.md) — as-built maturity for the
   slice you will touch. GPU / iced idle: also [`PERFORMANCE.md`](PERFORMANCE.md).
4. [`docs/open-questions.md`](docs/open-questions.md) — any **Decision points**
   for the slice? If yes, **ask the human**; do not invent product policy.
5. Only the freeze or plan needed for the active domain.

If the user signals go-ahead without a new task ("go", "ok go", "continue",
etc.), execute **CURRENT.md → Now** — do not re-plan from scratch.

Update `CURRENT.md` and `docs/capabilities.md` when direction, capability
status, or known runtime state changes. **No** one-off handoff files.
[`.grok/rules/active-work.md`](.grok/rules/active-work.md) is only a
pointer to `CURRENT.md` (auto-load reminder).

**Skills (Grok):** `.grok/skills/` —

- `sola-session-start` — boot order above  
- `sola-progress-docs` — **mandatory** end-of-slice doc updates  
- `sola-projects-cli` — `solactl projects` control plane (sessions:
  start one in a project, tell a pane, read / wait, end one)  
- `sync-project` — checkpoint each sibling worktree (if needed), merge
  into master, then merge master back into each worktree (`/sync-project`)  

## Progress documentation is first-class (mandatory)

Describing the system and its progress is **paramount**. Incomplete meta work
means incomplete product work. Full model:
[`docs/progress-model.md`](docs/progress-model.md). Portable practice:
[`docs/progress-documentation-practice.md`](docs/progress-documentation-practice.md).

| Kind | Home | Role |
|------|------|------|
| Focus | Root `CURRENT.md` | Priority, next moves, dogfood facts, locks |
| GPU / idle | Root `PERFORMANCE.md` | Present/scanout track (not a second CURRENT) |
| As-built progress | `docs/capabilities.md` | Capability status + gaps |
| As-built map | `docs/architecture.md` | Processes, crates, paths, IPC |
| Target design | `docs/specs/*` | Freezes (desired shape) |
| Horizon | `docs/roadmap.md` | Phase-level program status |
| Product docs | `docs/manual/` | **Shipped** operator truth only |

**End of every real product slice (same change as code):**

1. Update capability row(s) (status and/or gaps).  
2. Update `CURRENT.md` if priority or dogfood changed. GPU/idle slices
   also update root [`PERFORMANCE.md`](PERFORMANCE.md).  
3. Update `docs/manual/` if operator-visible **shipped** behavior changed.  
4. Update `architecture.md` if the system map changed.  
5. Flip `roadmap.md` phase status only when phase-level status changes.  
6. Follow [`.grok/skills/sola-progress-docs/SKILL.md`](.grok/skills/sola-progress-docs/SKILL.md).

Do not invent `STATUS.md` / `HANDOFF.md` / session diaries. Deferred
*improvements* to this meta system are listed only in
[`docs/progress-model.md`](docs/progress-model.md#deferred-meta-work).

**Code wins** over stale docs — then fix the docs immediately.

## Architecture (summary)

Living map: [`docs/architecture.md`](docs/architecture.md).

- **Process manager (`sola`):** Launches and supervises all components. No desktop or bus logic — pure process management.
- **Bus (`sola-bus`):** General-purpose IPC bus. Separate process. Fan-out facts over a Unix socket.
- **Call (`sola-call`):** Request/reply host. Live method registry. Not the bus.
- **Compositor:** River (external), bridged by `sola-river` (bus client).
- **Shell / apps:** Iced programs via `sola-kit` — Wayland clients + bus clients. Each is a separate process.
- **Browser:** Custom iced chrome + CEF engine in a single `sola-browser` crate.
- **IPC:** Sola Bus (events over Unix socket) + **sola-call** (request/reply) + Wayland protocols for surfaces/input
- **D-Bus is deprecated as a requirement.** Add no new D-Bus dependencies; existing uses are legacy, and the future target is Sola's own replacement on Sola Bus ([inventory](docs/architecture.md#d-bus-deprecated), [T3](docs/open-questions.md#t3--d-bus-replacement-on-sola-bus-p2)).
- **Build system:** `cargo make` (xtask pattern via `sola-make` crate)

Every managed component except River restarts on its own; River exiting ends the session. Sola apps are resilient to bus and compositor-bridge (`sola-river`) restarts.

## Workspace Structure

```
crates/
  sola/                # Process manager (binary entry point)
  sola-bus/            # IPC bus host + client library
  sola-call/           # Call host + client (request/reply; not the bus)
  sola-open/           # Opening links and files (handlers, xdg-open)
  sola-core/           # Shared primitives (env, process, watcher, config, log, ...)
  sola-google-client/  # Sola's Google OAuth client, compiled in by `cargo make`; not in git
  sola-kit/            # Iced app kit (a library)
  sola-assets/         # Vendored icon/asset bundles
  sola-browser/        # Iced browser chrome + CEF engine (single crate)
  sola-make/           # Build/install orchestration (xtask)
  sola-monitor/        # System monitor / bus audit
  sola-river/          # River compositor bridge (bus ↔ wayland)
  sola-session/        # User-app session manager
  sola-settings/       # Settings panel (incl. mail config)
  sola-oath/           # Oath: the package ecosystem app (`oath --json`); own pkg:sola-oath
  sola-shell/          # Desktop shell — launcher, tab bar, menubar, zoning
  sola-terminal/       # Untitled-shell terminal (alacritty grid + iced); also a lib
  sola-dropdown/       # Drop-down terminal the shell starts over a fullscreen app
  sola-projects/       # Projects: a window per session (any computer's) + agent-aware PTYs
  sola-mail/           # Kit-native mail client
  sola-calendar/       # Kit-native calendar (local, Google, iCloud)
  sola-kvm/            # KVM / input bridge
  sola-kvm-view/       # Remote Desktop (`sola-kvm view`): a host's screen in a window
  sola-lock/           # Lock screen (ext-session-lock-v1; Oath's login service)
  sola-editor/         # Text editor (Emacs keys; `edit <file>…` opens files in it)
  sola-signal/         # Signal client on Signal's libsignal (AGPL-3.0): a linked device, engine + window
  sola-protoc/         # `protoc` for libsignal's build scripts (a build tool, not installed)
  sola-preview/        # Simple image viewer (argv)
  sola-paint/          # Default image viewer/editor (MIME; screenshots stay on preview)
  sola-design/         # HTML artboards on a canvas, edited by agents (CEF board tabs)
  sola-scope/          # Pixel loupe (magnified grid under the pointer)
  sola-install/        # Kit installer wizard (image media)
  solactl/             # CLI helpers
nix/                   # NixOS module (Shape 1) + image/ISO profiles
site/                  # sola.moonlight.pm project page (static files, a Worker on Cloudflare)
apocrypha/             # Reference-only: legacy WebView stack (not built)
CURRENT.md             # Living session focus (only handoff)
INSTALL.md             # Shape 1 colleague install (NixOS module + tarball)
CONTRIBUTING.md        # From-source NixOS setup (`installRelease = false`)
docs/
  README.md            # Docs map + session boot
  progress-model.md    # How progress docs work
  capabilities.md      # As-built capability matrix
  architecture.md      # As-built system map
  roadmap.md           # Program horizon
  open-questions.md    # Design forks + ask-human decisions
  manual/              # Operator product docs (shipped only)
  specs/               # Target freezes (dated)
  plans/               # Implementation checklists
  ideas/               # Parked thoughts
  vault/               # Historical Obsidian notes (not authoritative)
```

## Development Rules

### Worktrees
- **A session works on its project; it picks its own worktrees.** Every
  Projects session starts in the project's folder (the root checkout).
  Projects makes no worktrees and ties none to a window or a session
  (Joshua, 2026-10-30: "Each session can decide for itself which
  worktrees to use... from the users point of view, the session is just
  working on whatever project").
- **Prefer a worktree for discrete work.** For a feature or a set of
  features, make one yourself from the project root —
  `git worktree add .worktrees/<slug> -b <branch>` — and work there
  (absolute paths or `cd` into it). Small edits (docs, a one-line fix, a
  checkpoint) may stay in the root. "Work on master" / "no worktree" from
  the user overrides. Worktrees live in `.worktrees/`.
- The root checkout is shared by every session of the project — commit
  only your own changes there; never stash, reset, or discard edits you
  did not make. Starting a worktree for work already begun in the root:
  carry your own changes over (patch + your untracked files), then put
  the root's copies of only those files back.
- Only merge worktree branches to master with explicit user permission.
- **Approval = land it in the same turn, not cleanup.** When the user
  signals the work is good — e.g. "nailed it", "looks good", "merge that",
  "ship it", "LGTM", "perfect" — commit; in a worktree, commit any
  uncommitted work if needed and merge the branch to master. Do **not**
  wait for a second explicit "please merge" (unless they say hold off).
  Leave the worktree unless they asked to remove it.
- **Do not remove a worktree unless they asked.** There is no default
  cleanup after merge. When asked: from the root checkout (never from
  inside it), `git worktree remove .worktrees/<slug>`, then
  `git branch -d <branch>` if it is merged (never `-D` unasked).
- Ending a session (Project → End Session…, `solactl projects session.end`)
  never touches worktrees; closing its window does not end it.

### Installing
- **Ask each time.** An apply, an install or a publish needs the user's
  word for that one; permission for one is not for the next. Subagents too:
  a delegated prompt says "do not install". Verify with `cargo make build`
  (or `cargo make oath stage`) and stop there; "install and smoke" in a
  plan is the user's step unless they say otherwise.
- **The procedure is the `oath-packages` skill** (user-level): two lanes
  (dev overlay, release), provenance, the guard, `next`, releases from
  master. Load it before any apply or publish. Spec:
  [`docs/specs/2026-10-31-oath-package-development-design.md`](docs/specs/2026-10-31-oath-package-development-design.md).
- **On Oath** (`/oath/INDEX.md` exists):
  - `cargo make oath stage` — build + assemble the package trees under
    `target/oath/`; no catalog change, no asking.
  - `cargo make oath apply` — the overlay: stores the trees, pins the
    packages whose tree or needs changed, `oath apply`s them, and records
    where each came from as its `source` (`oath get pkg:X`). It refuses
    when a live package was applied from this repo at a commit this tree
    lacks (another session's work): merge it, or apply from `next`;
    `--force` only when the user says to drop it. With other sessions
    working, apply from `.worktrees/next`, not your branch. A package that
    moves restarts the services that run from it — `pkg:sola` holds
    `sola-river`, so the whole desk: say so when asking.
  - `cargo make oath publish` — the release: from master only (clean,
    pushed, `HEAD == origin/master`; it refuses otherwise), plan builds in
    `oath build`'s sandbox, carrying Sola's Google client from
    `~/.config/oath/sola-google-client.env`; plans and sources uploaded to
    `store.oath.moonlight.pm` with `~/.config/oath/origin.env`; the
    products applied here, with the guard (so the machine runs what goes
    out: say what restarts when asking); then each `oath publish`ed as
    its signed head (Oath R72, key `~/.config/oath/sign_ed25519`), which
    every machine trusting that key (`names="*"`: any package) takes at its next
    `oath update`; then, when Oath asks (0995609 on), `sudo oath update
    --record --confirm` once, so this machine records those heads as the
    ones it took (it moves nothing). Outward-facing. `--local` builds the plans here and
    uploads, applies and publishes nothing (no asking). A package no
    machine has yet, or a new or changed service, still needs Oath's desk
    profile: ask the Oath session.
  - Write what you applied with its source (`pkg:sola f2406bf… from
    next@ce6408de`), in `CURRENT.md`.
- **On NixOS** (the Shape 1 colleague path): `cargo make install
  [<app>…] [--watch]` builds and copies to `/opt/sola/bin/`, replacing
  binaries in restart order (`sola-bus` → `sola-call` → `sola-botsd` →
  `sola-river` → `sola-shell` → `sola-session` → `sola-kvm` → `sola`, then
  other apps) with a 1 s settle gap. Same ask-each-time rule.
- The user starts the desk (Oath's desk profile, or `sola` from a TTY on
  NixOS). Do not configure auto-start.

### Building
- Always use `cargo make build` — never raw `cargo build` or `cp`.
- This ensures our build system stays tested and current.
- Building is fine to do without permission. Installing is not — see the Installing rule above.

### Debugging
- Before adding debug logging or guessing at fixes, look up how reference implementations handle the same problem. Check niri, anvil, cosmic-comp, or Smithay docs first.
- Read the actual Smithay source for the API you're calling — don't assume signatures or behavior.
- One targeted fix based on understanding beats five speculative attempts.

### Code Quality
- This is a deliberate, careful rebuild. The user reviews and approves all code.
- Keep modules small and focused. Prefer many small files over few large ones.
- No speculative abstractions — build what's needed now.

## Build System

Uses the xtask pattern with a `sola-make` crate:

```
cargo make build                                  # Release build everything
cargo make build <target>                         # Release-build a specific target
cargo make build --debug                          # Unoptimized debug build
cargo make install                                # Release build + install all to /opt/sola/bin
cargo make install <app>…                         # Release-build + install one or more apps
cargo make install <app> --debug                  # Debug install
cargo make install <app> --watch                  # Watch + reinstall (release)
cargo make oath stage [--debug]                   # Oath: build + assemble package trees
cargo make oath apply [<pkg>…] [--debug]          # Oath: stage + oath store/set/apply (permission); named packages alone
cargo make oath publish                           # Oath: plan builds, applied here, signed heads (permission)
cargo make oath publish --local                   # Oath: the plan builds only, nothing uploaded or applied
```

Alias configured in `.cargo/config.toml`:
```toml
[alias]
make = "run -q -p sola-make --"
```

## Documentation

- Map and authority order: [`docs/README.md`](docs/README.md).
- **Focus:** root `CURRENT.md` (only living handoff).
- **As-built:** `docs/capabilities.md`, `docs/architecture.md`.
- **Target freezes:** `docs/specs/` (dated). **New plans:** `docs/plans/`.
- **Product / operator docs:** `docs/manual/` — **shipped behavior only**.
- **Horizon / forks / ideas:** `docs/roadmap.md`, `docs/open-questions.md`,
  `docs/ideas/`.
- Historical vault/notes are not authoritative.

## Debugging and Logging

### Principles
- All errors must be diagnosable after the fact. Never lose output to a TTY.
- Persistent log files at `/opt/sola/log/`. Always write logs there.
- Use `tracing` with structured fields — always include relevant context (device node, connector, crtc, etc.).
- Errors should explain *what went wrong* and *what was being attempted*. Don't swallow errors silently.

### Debugging Workflow
```bash
# Run sola from a TTY with debug logging (every process writes /opt/sola/log itself)
RUST_LOG=debug /opt/sola/bin/sola

# Check recent logs
tail -100 /opt/sola/log/sola.log
```

### Log Levels
- `error` — something broke, action needed
- `warn` — unexpected but handled (e.g., GPU quirk worked around)
- `info` — lifecycle events (startup, device found, output connected, shutdown)
- `debug` — detailed flow (event loop ticks, input events, frame timing)
- `trace` — extremely verbose (every VBlank, every Wayland message)

## Runtime Environment

- Binaries install to `/opt/sola/bin/`
- Logs go to `/opt/sola/log/`
- User launches sola manually from a physical TTY — no display manager, no auto-login

## UI Stack — Iced

Sola's app UI is built with **[Iced](https://iced.rs) 0.14** — pure Rust, no
web engine. Apps are `iced` programs (wgpu renderer, wayland feature, svg) that
run as wayland clients of `sola-river` and talk to the rest of the system over
the bus. There is no HTML/JS/CSS, no bundler, no WebView in the active stack.

The old GTK4 + WebKit6 host (`sola-app`) and its apps live under
`apocrypha/` for reference only — not workspace members, not installed.
Do **not** write new apps against that stack. Every app from that era is
ported or retired (mail is `crates/sola-mail`); nothing there is left to
port. CEF binding notes at the end of this file apply to `sola-browser`
(CEF engine module), not to the Iced kit.

## sola-kit (the Iced app kit)

`sola-kit` is the shared Iced app kit, a library (its storybook app was
retired 2026-10-30). Library surface in `src/lib.rs`: `BusSetup`, `CallSetup`, `call_subscription`,
`apply_theme_update`, `default_theme`, the `components` / `fonts` / `theme` /
`menu` / `float` / `clipboard` / `opener` / `scope` (our `iced_winit`: which windows a message changes) modules, plus re-exported `iced`, `sola_bus`, and
`sola_call` (so consumers don't take their own direct deps just to spell trait
bounds or reference bus types). Operator-level detail:
[`docs/manual/theme.md`](docs/manual/theme.md).

### App scaffolding (`src/app.rs`)

- **App id** — one `&str` per app, passed to `startup` and `BusSetup::new`, and
  used as the Wayland `xdg_toplevel.app_id` (there is no `App` trait).
- **`startup(app_id)`** — the standard boot flow every kit app runs *before*
  handing the thread to iced: log init → `activate_wayland_session` →
  `wait_for_wayland_socket` (cold-boot race guard) → `activate_gpu_env` (points
  NixOS GPU dispatch env at `/run/opengl-driver/` so wgpu/EGL/Vulkan init from a
  bare TTY) → `watch_own_binary` (re-exec in place when `/opt/sola/bin/<name>`
  changes, so `cargo make install` picks up new code live; skipped when
  `SOLA_NO_SELF_WATCH=1`).
- **`BusSetup`** — builder for the connect + subscribe + publish-app-menu dance.
  `BusSetup::new(id).subscribe(TopicKind::ALL).app_menu("Foo", [(...)]).calls("projects", methods).install()`
  Advertises call-plane methods; fold `call_subscription()` into iced. Or use
  `CallSetup::new(owner, app_id).methods(…).install()` alone.
  hands the connected client to the kit's global slot.
- **`bus_subscription()`** → `Subscription<Arc<Message>>` — apps `.map(...)` it
  into their own message enum. Internally a 8ms polling thread forwards the bus
  client's sync `recv` into an unbounded channel feeding `stream::channel`. Use
  this **or** a manual `bus().lock().try_recv()` loop, never both (one receiver
  per process).
- **No generic runner** — each app builds its own
  `iced::application`/`iced::daemon` because update/view/subscription types
  differ. Promote shared logic here only
  once a second app justifies it.

### Theme protocol (`src/theme.rs`)

The kit bridges three representations of the palette:

1. **Compile-time defaults** — the `hex::*` constants.
2. **`Atoms`** — 11 editable `iced::Color`s: `bg`, `bg_raised`, `bg_hover`,
   `border`, `fg`, `fg_muted`, `accent`, `success`, `warning`, `danger`,
   `selection` (no iced palette slot; installed process-wide).
3. **Bus theme** — `sola_core::theme::Theme`, broadcast as the persistent
   `Topic::Theme` and shared with every other sola process.

Conversions: `Atoms` → `iced::Theme` via `iced_theme_from_atoms`; `Atoms` →
bus via `bus_theme_from_atoms`. **`theme_from_bus(&BusTheme) -> iced::Theme`**
maps the named palette tokens onto an iced `Extended` palette, falling back to
compile-time defaults for any missing/malformed token. The consumer path is
**`apply_theme_update(&msg, &mut theme)`**: on `Topic::Theme` it rebuilds the
theme, installs the font role table, and installs the selection colour. Call
it in `update` for bus messages, then return `self.theme.clone()` from the
app's theme function. `to_bus_theme()` is canned-default-only — the iced→bus
direction is lossy by design (iced derives many colours from a few atoms), so
whatever writes a theme (the shell's adapt) emits the bus value directly, not
reversed out of an iced `Theme`. The colors change only through Settings →
Appearance; there is no theme editor and no named themes.

Spec: `docs/specs/2026-05-07-sidebar-and-theme-protocol-design.md`.

**Shell chrome** rides the same palette as `shell-*` tokens (8 alpha-capable
colors + 4 spacing values, group `"shell"`). `ShellStyle` is the typed view:
`shell_style_from_bus_theme` extracts (per-token fallback to compile-time
defaults). The shell refreshes it on every `Topic::Theme`; nothing edits the
tokens (they stay at their defaults). Colors round-trip as `#rrggbbaa` when
translucent. Spec:
`docs/specs/2026-06-06-shell-customization-design.md`.

### Fonts (`src/fonts.rs`)

- **System fonts only** — kit does **not** bundle or register font files from
  `/opt/sola/share/fonts/`. `fonts::ensure_system_fonts()` loads the host
  fontconfig set into iced’s global font db once per process (iced 0.14 does
  not do this by itself). Preferred faces: **SF Pro Text** (UI) and
  **Iosevka Term Slab** (mono) when installed; fall back to Inter /
  JetBrains Mono. Licensed SF/Iosevka stash lives gitignored at
  `.local/fonts/` and must be installed system-wide (`fc-cache`) — see
  `docs/manual/distribution.md`.
- **Semantic roles, not families.** Components never name a family directly —
  they call role accessors: `fonts::ui()`, `ui_medium()`, `display()`,
  `chrome()`, `mono()`. The `Fonts` table (those 5 roles) lives in a process-wide
  `RwLock`; `fonts::install(Fonts)` hot-swaps it, and the bus theme path calls
  `install` on every `Topic::Theme` so a font edit propagates on the next render.
- **`INSTALLED_FAMILIES`** holds the canonical family spellings the theme's
  `FontFamily` tokens are matched against. `fonts_from_families` builds a
  `Fonts` table from per-role family names; `FontSelection` (in `theme.rs`)
  is the default per-role selection. There is no font picker.

### Components (`src/components/`)

`badge`, `button`, `card`, `divider`, `field` (incl. `form_row`, error
caption, checkbox/toggle styles), `file_picker` (the one Open / Save /
Choose Folder panel for every app, as macOS has one — fold
`FilePicker::keys()` into the subscription while it is up), `icon`,
`navigator` (the look of a window to pick a project in: Projects',
Design's), `popover`, `prose` (letter
reading: paragraphs, quotes, inline links; `prose_letter` adds rules and
pictures), `readable`, `scroll` (the kit scrollbar — use
`scroll::scrollable`, not iced's bare `scrollable`), `sidebar`, `split`,
`swatch`, `text`, `text_input` (fork — style/padding only; see module
docs), `toolbar`. Prefer `button::labeled` / `labeled_sm` and named
`PAD_CONTROL*` pads. An app's bar under its titlebar (tabs, a toolbar, a
heading with its controls) is `style::BAR_H` tall. Look at a component
change in the apps that use it. Grow this surface only as real apps need
shared pieces — no speculative widgets.

## sola-shell (the Iced desktop shell)

A single **`iced::daemon`** multi-window application. The daemon opens no
default window; a boot task opens the menubar and the tab bar, then parks
menu / launcher / selection / notify / shortcuts at 2×2 (`WindowKind`). Show
is Frame to live output, not a new map. The
`Shell` struct holds the per-window `iced::window::Id`s, focused app/window,
MRU apps + per-app MRU windows, known windows, the tab bar's model
(`stacks::Stacks`: workspaces, zones, each zone's tabs), the application
list, parsed app menus, output size, menu open-state, launcher sub-state,
and zoning state. `Msg` covers bus events, window lifecycle, menu
open/hover/close/action, launcher (query/nav/launch), tab and group
stepping (Super+\` / Super+Tab), a focus-hover timer, zoning, clock tick,
and toasts. It path-depends on `sola-kit`.

Spec: `docs/specs/2026-05-22-sola-shell-iced-port-design.md`.

## CEF binding choice

**Chosen crate:** `cef` `158.1.1+158.0.7` (tauri-apps/cef-rs, Apache-2.0 OR MIT)
- crates.io: <https://crates.io/crates/cef>
- docs.rs: <https://docs.rs/cef/158.1.1+158.0.7/cef/>
- GitHub: <https://github.com/tauri-apps/cef-rs>

This is the **only** active Rust CEF binding that tracks current CEF releases. `cef-rs` as a separate crate does not exist on crates.io. The crate is maintained by the Tauri team, ships pre-generated bindgen bindings (no headers needed — the tarball is enough), and has a working Linux `osr` example that exercises `on_accelerated_paint` with dma-buf import via Vulkan. Version `158.1.1+158.0.7` was made for CEF `158.0.7`; it runs on any CEF 158 (`cef-version` names `158.0.6+g23f1736+chromium-158.0.8127.89`, the public build; on Oath, `pkg:cef` is that CEF on Chromium 158.0.8127.107). It asks libcef for the versioned API (`CEF_API_VERSION_LAST`, 15800), not the experimental one 147 asked for, which only the exact build it came from accepts. CEF 158's libcef serves API versions 13300 to 15800, so a build for an older CEF keeps loading after Oath moves `pkg:cef`; Sola then rebuilds against the new one. Its build script needs `download-cef` 3.x, which our stub (`crates/download-cef-stub`) stands in for.

**Do NOT enable the `accelerated_osr` feature.** That feature only gates the crate's wgpu/Vulkan-based dma-buf importer helper module — it pulls in `ash`, `wgpu`, `metal`, `objc`, etc. We don't need any of that. We import dma-bufs through `zwp_linux_dmabuf_v1::create_params` (sctk-managed `wl_buffer`) and let sola-river composite. The `AcceleratedPaintInfo` and `AcceleratedPaintNativePixmapPlaneInfo` structs live in the base bindgen output (`cef::sys::*`) and are available without features.

```toml
cef = "158.1.1"
```

### Binding name deltas vs. the design spec

The design spec uses generic CEF C-API names. The actual `cef` crate names differ:

| Spec / pseudocode | Actual `cef` crate |
|---|---|
| `CefSettings` | `Settings` |
| `CefMainArgs` | `MainArgs` (built via `cef::args::Args::new()`) |
| `CefBrowserSettings` | `BrowserSettings` |
| `CefWindowInfo` | `WindowInfo` |
| `CefBrowserHost::create_browser_sync(...)` | free fn `cef::browser_host_create_browser_sync(window_info, client, url, settings, extra_info, request_context)` |
| `frame.execute_javascript(...)` | `frame.execute_java_script(...)` (yes, with underscore) |
| `RenderHandler::get_view_rect(...) -> Rect` | `ImplRenderHandler::view_rect(&self, browser, rect: Option<&mut Rect>)` (out-param, no return) |
| `ResourceHandler::get_response_headers(...)` | `response_headers(...)` (no `get_` prefix) |
| `cef::post_task(ThreadId::UI, closure)` | `cef::post_task(thread_id, task: Option<&mut Task>)` — boxed `Task`, not closure (helper macro: `wrap_task!`) |
| `cef::CefClientBuilder::new().with_*()` | no builder — use `wrap_client!` macro with handler fields |
| `EventFlags::EVENTFLAG_*` | constants on `cef::sys::cef_event_flags_t` |
| `KeyEventType::{KeyDown, KeyUp, Char}` | `KeyEventType::{KEYDOWN, KEYUP, CHAR, RAWKEYDOWN}` (uppercase) |
| `MouseButtonType::{Left, Right, Middle}` | `MouseButtonType::{LEFT, RIGHT, MIDDLE}` |
| C `int` booleans on event structs | `c_int` in Rust — cast `true as _` or `1 / 0` |
| `CefString` is `Option<String>` in pseudocode | actual is `cef::CefString` — built from `&str` via its `From` impl |
| `execute_process` returning `< 0` for main | actually returns `-1` for main, `>= 0` for subprocess (matches plan's branching) |

`on_accelerated_paint` confirmed present in `ImplRenderHandler` with full dma-buf info (per-plane fd, stride, offset, size; struct-level DRM modifier; `cef::sys::cef_color_type_t` format = RGBA_8888 or BGRA_8888). No bindgen build step — the crate ships pre-generated bindings per target under `src/bindings/`.
