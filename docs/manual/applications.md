# Applications

Sola's own applications are Iced programs on sola-kit. Each is its own
process, follows the theme, and is started by the
[session manager](session.md): from the launcher (Super+Space), from the
shell, or with `solactl desk launch <app_id>`. On Oath their programs
are in `/bin`.

Each application window has a titlebar with its application's menus: the
first under the application's name, then its others, then the Window
menu, and the window's title at the right. Menus show shortcuts with ⌘ for the
Super key; the shell takes those chords and hands them to the focused
application. Several applications open a window per document, each a row
in the shell's bar: Browser a window per page, Terminal a window per tab,
Paint a window per image, and Projects and Design a window per project.

The shell is stable in daily use; the applications are early, and each is
incomplete. Applications that offer methods on the
[call plane](call.md) are driven with [solactl](solactl.md).

| Application | Program | Package | What it is | Notes |
|-------------|---------|---------|------------|-------|
| Terminal | `sola-terminal` | `pkg:sola-terminal` | A terminal on Alacritty's grid: a window per tab, split panes, each running in tmux | — |
| Projects | `sola-projects` | `pkg:sola-projects` | The folders of `~/Projects`, here or on another computer over ssh: a window per session (a terminal in tmux, on the computer it runs on), with a bar for its agent, model, turns, compactions and context. The launcher's Projects opens a window to pick a project in. Shows whether the coding agent in a session (Claude Code, Codex, Grok) is working, waiting, or done; its row in the bar marks one working or waiting on a decision, and one that asks or finishes gets an island in the top row. Call owner `projects`. | [solactl](solactl.md#projects-solactl-projects) |
| Browser | `sola-browser` | `pkg:sola-browser` | Chromium's engine (CEF 156) under Sola's own chrome: a window per page, a profile per desktop workspace, a panel that fills pages and signs in with passkeys from Vault, downloads, developer tools. Every Sola application opens web links in it. Call owner `browser`. | [notes](sola-browser.md) |
| Web apps | `sola-browser --app <id>` | `pkg:sola-browser` | A website that Browser runs as an application of its own, made from a Browser page: a launcher entry, its own windows, name, and menus | [notes](web-apps.md) |
| Mail | `sola-mail` | `pkg:sola-mail` | IMAP and SMTP for several accounts in one combined set of mailboxes, with rules, drafts, attachments, and safe HTML letters | [notes](sola-mail.md) |
| Calendar | `sola-calendar` | `pkg:sola-calendar` | Month, week, and day views of local, Google, iCloud, CalDAV, and feed calendars, with reminders, `.ics` invites, and today's events in the top row's clock | [notes](sola-calendar.md) |
| Vault | `sola-vault`, `sola-vaultd` | `pkg:sola-vault` | Sola's own Bitwarden client, for one account on bitwarden.com, bitwarden.eu, or your own server: every kind of item, folders, collections, the trash, the generator, export. Its service, `sola-vaultd` (`svc:sola-vault`), alone holds the unlocked vault; Browser's panel and **Vault ▸** in the right-click menu ask it. Call owner `vault`. | [notes](sola-vault.md) |
| Editor | `sola-editor`, `edit` | `pkg:sola-editor` | A text editor with Emacs keys and syntax colors, a window per file; `edit <file>…` opens files in it from anywhere | [notes](sola-editor.md) |
| Paint | `sola-paint` | `pkg:sola-paint` | The default image viewer and editor, a window per image; sets the desktop's background picture | [notes](sola-paint.md) |
| Preview | `sola-preview` | `pkg:sola-preview` | A quick viewer for screenshots and images | [notes](sola-preview.md) |
| Design | `sola-design` | `pkg:sola-design` | HTML artboards on a canvas, written and edited by AI agents: a window per project, its canvases along the top. Call owner `design`. | [notes](sola-design.md) |
| Settings | `sola-settings` | `pkg:sola-settings` | Applications: the sidebar's Sleep button, and every app (Sola's own, the launcher's, web apps) with a switch that keeps it in the sidebar; the apps in the launcher and web apps (a name, where each starts, removing one); Appearance (light or dark for the desk and web pages, the theme's colors, from the background picture or your own, the background picture and every picture set before it, each with the look it was worn with, the desk's opacity, the idle fade, lock and sleep); Login (the password and auto-login, [Security](security.md)); Mail accounts and rules; Calendar accounts; Zones; Keybindings; Default Apps (which app opens each kind of link and file, [Opening links and files](session.md#opening-links-and-files)). Also **Settings…** in the flower menu. | — |
| Bots | `sola-bots`, `sola-botsd` | `pkg:sola-bots` | Named assistant sessions, each a directory in `~/Bots` on the AI it was made with (Grok, Claude, or Gab AI); the daemon `sola-botsd` serves them on a Unix socket. On Oath nothing starts the daemon, so the Bots window has nothing to talk to there. Call owner `bots`. | [solactl](solactl.md#bots-solactl-bots) |
| Oath | `sola-oath` | `pkg:sola-oath` | The packages on this machine and on the origin: where each stands, by Oath's own word (`oath get`'s overlay), against its signed head and the release it runs (current: its head, the release's build, or one this machine added; an update; a local build, which is neither; not pushed; off; on the origin only; with the audit's advisories over any of them), what it needs and what uses it, and what the daily security audit says of it. The sheet's **Where it stands** has a Head row: the head this machine took, whose key signed it and when. **Map** shows them all at once: Strata by category and how far each stands from the ground, Weight by size on disk or in use. **Tree** follows one up and down. **Check for a newer release** asks `oath update` what the newest release and each package's newest head would move, and changes nothing; the answer is kept until the next check. Oath records a head as taken only at an update, so a check made since the last apply that moves nothing for a package counts as it running its head. **Add**, on a package on the origin only (not a recipe), runs `sudo oath add <name>` at once: its newest signed head with what it needs that this machine lacks, applied; nothing here moves, and the sheet says what came with it and in which generation, or Oath's refusal. With Oath 0995609 or later the sheet first says what it would bring and its size. Nothing else in the app changes the machine. Listed only on Oath. | — |
| Monitor | `sola-monitor` | `pkg:sola-monitor` | A live view of bus traffic and of the call plane's methods and calls | [notes](sola-monitor.md) |
| Scope | `sola-scope` | `pkg:sola-scope` | A pixel loupe: the screen under the pointer, magnified | [notes](sola-scope.md) |
| KVM | `sola-kvm` | `pkg:sola` | One keyboard and mouse across two machines, with a shared clipboard; once paired, each machine drops input it did not seal ([Security](security.md#pairing-the-kvm)). A service, not in the launcher. | [notes](sola-kvm-operator.md) |

There is no separate Wrapper application: a wrapped website is a
[web app](web-apps.md) that Browser hosts.

In Terminal and Projects, a program that asks for the mouse gets the left
button, as it already got the wheel. An agent such as Claude Code selects and
copies by itself, and it knows where it wrapped its own lines, so a long URL
dragged over in its pane copies as one line; Copy has nothing to do there. A
plain click on a web link still opens it, on any row of a link that wraps; a
link a program hung on other text opens only if it goes to `http` or `https`.
Hold Shift to select with the terminal's own selection instead. A program can
also copy to the clipboard with OSC 52, which is how it copies from another
computer over ssh; no program can read the clipboard that way.

In Terminal and Projects, the wheel scrolls back through what scrolled off
the top. When it leaves the bottom, that scrollback comes again from the
session's tmux (over ssh for a session on another computer). tmux keeps
every line; the window does not get every line as it scrolls by: when a
program writes more than a screen at once, as Antigravity does when it
reprints its conversation, tmux repaints the screen and the lines between
reach only its own history.

The notes are kept in the repository beside this manual and are not part
of the page: they describe each application's keys, menus, and files in
detail, and change as often as the applications do.
