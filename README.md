# Tab Guard

A free macOS menu-bar app that stops runaway browser tabs from taking over your Mac.

**[Download Install-Tab-Guard.dmg](https://github.com/AllenBW/tab-guard/releases/latest/download/Install-Tab-Guard.dmg)**:
open it and drag Tab Guard to Applications. macOS 13 or later, Apple silicon and Intel; signed,
notarized, and it updates itself. The [release notes](https://github.com/AllenBW/tab-guard/releases/latest)
list what changed; the other files there are for the updater.

## Why

A badly built or badly behaved website shouldn't be able to run amok with your computer's
resources. One tab with a leak can grow to several gigabytes, push the Mac into swap, and slow
everything else down, and you usually find out only when the fans spin up. The fix is tedious:
open Activity Monitor, guess which process is the culprit, find the tab, close it, and repeat
next time.

Tab Guard does that for you. macOS can't cap how much memory one app uses, so Tab Guard watches
instead: every 15 seconds it checks each browser process, flags the tabs that pass your limits,
and, if you let it, closes them one at a time. The browser shows a closed tab as crashed, with a
button that reloads it.

## Supported browsers

- **Firefox** and browsers built on it: Firefox Beta, Developer Edition and Nightly, Zen,
  LibreWolf, Waterfox, Floorp, Mullvad Browser and Tor Browser.
- **Chrome** and browsers built on Chromium: Google Chrome (including Beta, Dev and Canary),
  Microsoft Edge, Brave, Arc, Vivaldi, Opera and Chromium.

Several can run at once; each gets its own limits. Only processes that hold web pages count as
tabs: Firefox's extensions process, its own about: pages and its service workers are never closed,
and neither are Chrome's extensions. Chrome-family browsers start a spare process
ahead of your next tab, so their tab-process count can be one or two higher than the tabs you
have open; those spares are small and never reach a limit. Safari isn't supported: its page processes are
shared with Mail and other apps, so Tab Guard can't tell which are Safari's tabs. Apps built on
the same engines that aren't browsers (Thunderbird, or Electron apps like Slack and VS Code) are
left alone.

**Browsers a test tool is driving are left alone**, and don't appear in the window at all: Tab
Guard never closes their pages and doesn't count their memory. That covers Google Chrome for
Testing and chrome-headless-shell (what Playwright and Puppeteer download), and any supported
browser started with `--remote-debugging-pipe`, `--remote-debugging-port`, `--enable-automation`,
`--headless` or `-marionette`, which is how Playwright, Puppeteer, Selenium and the like start one.
A page that dies in the middle of a test run would only look like a flaky test. That goes for your
everyday browser too if you start it with one of those flags, for a debugger say. When such a
browser is the only one running, the window and the menu say **No browser to guard** and why.

## Limitations: read before turning on closing

- **Closing a tab is abrupt.** There's no warning in the browser: the tab just shows as crashed.
  Anything not saved in it is gone: a half-filled form, a draft in a web app, a video call, your
  place in a video. **Don't let Tab Guard close tabs while you're doing critical work.** Pause it
  from the menu bar (**Pause › For 1 hour** turns itself back on afterwards), or keep it in
  **Watch only**, during calls, presentations, exams or long forms.
- **A closed tab goes quiet.** Web apps that notify you from a tab, like WhatsApp Web or Gmail,
  grow like any other tab and get closed like any other. A crashed tab sends no notifications until
  you go back to it and reload. **Spare** that tab's process in the window (it holds until the
  process exits or Tab Guard restarts), keep Tab Guard in **Watch only**, or turn on **Show a
  notification when a tab is closed** in Limits & settings so you know to go back.
- **One process can hold several tabs.** Browsers sometimes put tabs from the same site in one
  process, so closing it crashes all of them. In Chrome-family browsers a page's embedded frames
  can run in their own process; closing one breaks that part of the page.
- **It judges by memory only.** A tab that burns CPU or battery without growing isn't closed.
- **It can't tell which website a process is, unless Firefox is set to say.** Browsers don't tell
  other apps that by default. It acts on how much a process uses, never on which site it is;
  Firefox's about:processes page and Chrome's chrome://process-internals page show the site behind
  each process ID. Firefox can label its processes with their sites: see
  [Which sites keep getting closed](#which-sites-keep-getting-closed).
- **Not all of a browser's memory is in its tabs.** Closing tabs can't lower that part,
  which is why the whole-browser limit backs off when closes don't help.
- **It starts in Watch only.** Nothing is closed until you choose a closing mode, so you can see
  what it would do first.

## Using it

The shield in the menu bar shows your browsers' total memory (⚠︎ when a tab is over a limit), and
its color says what Tab Guard is doing:

| Shield | Means |
|---|---|
| Plain | Watch only, and nothing needs a look. |
| Green | Guarding: a closing mode is on and everything's within your limits. |
| Orange | Worth a look: tabs past the warning level, a tab Watch only would close, or the whole-browser limit paused. |
| Red | Closing a tab that's over a limit. |
| Struck through | Paused. "Paused 42m" counts down a timed pause. |

Its menu says what's happening (with a matching colored dot), then:

- **Pause ›** for 1 hour, until 6 in the morning, or until you turn it back on. A timed
  pause turns itself back on, so you can't forget. While paused, this becomes **Resume Tab Guard**.
- **Open Tab Guard…** for everything else: modes, limits, the process list, the activity log and About.
- **Quit Tab Guard.**

| Mode | What happens |
|---|---|
| **Watch only** (default) | Tab Guard closes nothing by itself. Tab processes over a limit are marked "Would close", with the reason. |
| **Warn, then close** | Tab processes past the warning level are marked in the window and turn the shield orange (no notification). Ones over a limit are closed. |
| **Close at limit** | Tab processes over a limit are closed. Nothing is marked early. |

Limits (all editable in **Limits & settings**, separately for each browser):

- **Per tab:** warn at 1 GB, close past 2 GB.
- **Whole browser:** past 8 GB in total, close the biggest tab, preferring an idle one
  (under 2% CPU), and never one under 400 MB. The total counts all of the browser's processes. If a
  close doesn't lower the total, this limit pauses for 15 minutes, and it closes at most 3 tabs an
  hour per browser. Per-tab limits keep working meanwhile.
- **Pacing:** at most one close per check, at least 60 s apart.

In the window, **Spare** protects a tab process until it exits (or Tab Guard restarts) and
**Close** closes one now. With
more than one browser running, the process list can be filtered to one of them. **Which site is
which?** opens Firefox's about:processes page (macOS asks once whether Tab Guard may control
Firefox) or chrome://process-internals in a Chrome-family browser, where each tab's frames are
listed with their site and process ID.

### Which sites keep getting closed

Every close is recorded on your Mac with what the process was doing: its size and the most it
ever used, how fast it was growing, how long it had been running, its last five minutes of memory,
the limit it crossed, and its browser's total just before and a few seconds after. **Activity ›
Closed tabs** adds the records up, so a site that climbs back to the limit minutes after every
reload stands out from one that took all day.

By default the records can't say which site a process held. Firefox and the browsers built on it
can be told to label each tab process with its site: open `about:config`, set
`fission.processSiteNames` to `true`, and restart the browser. Tab Guard points this out in its
window while a Firefox runs without it, and **Show me how** there lists the steps and opens
about:config for you. The process list and the activity log then name the site, Closed tabs groups
by it, and a site closed twice or more in a week is marked on its process. Three things to know
first:

- The label is the process's name on your Mac, so other apps there can read it too (Activity
  Monitor shows it). Private windows are never labelled.
- Firefox labels a site's service-worker process the same way as its tabs, so Tab Guard can no
  longer tell the two apart and treats both as tabs of that site. Closing a service worker's
  process crashes no tab; the browser starts it again when it's needed.
- Chrome-family browsers have no such setting. Their closes are recorded without a site.

Settings: `~/Library/Application Support/local.tabguard/config.json`
Activity log: `~/Library/Logs/Tab Guard.log`
Record of closes: `~/Library/Application Support/local.tabguard/closes.jsonl` (one line of JSON per
close, the newest 2,000)

On first launch it opens its window with a short welcome, and turns on **Start Tab Guard when I
log in**. To remove it: quit it from the menu bar, then delete Tab Guard from Applications,
`~/Library/LaunchAgents/Tab Guard.plist`, its settings folder and its log (both above).

## Privacy and updates

Tab Guard sends nothing about you or your browsing: no analytics, no accounts, no telemetry.
The only thing it fetches is its own update from GitHub, every 6 hours, and you can turn that off
in **Limits & settings → General**. It restarts into a new version by itself, waiting while you're
using its window: until you close it, it has been out of sight for five minutes, or the Mac has had no
keyboard, mouse or trackpad input for ten. [PRIVACY.md](PRIVACY.md) has the details.

## Build from source

Needs Rust, Node and pnpm.

```bash
pnpm install
pnpm build
cp -R "src-tauri/target/release/bundle/macos/Tab Guard.app" ~/Applications/
open ~/Applications/"Tab Guard.app"
```

Builds from source can't update themselves (that needs the release signing key).

## Development

- `pnpm test` runs the UI helper tests (node) and the Rust tests. `pnpm test:ui` drives the window
  in WebKit against the fake backend below (run `pnpm exec playwright install webkit` once first).
- `cd src-tauri && cargo test live_sample -- --ignored --nocapture` samples the browsers running
  now; `cargo test --release bench_sample -- --ignored --nocapture` times a check.
- `node scripts/preview-server.mjs` serves the window's UI at http://localhost:5174 with a
  fake backend, for layout work without rebuilding.
- `pnpm icons` redraws the icons from `scripts/make-icons.mjs`.
- [RELEASING.md](RELEASING.md) covers signed releases; `website/` is the project page, deployed to GitHub Pages by `.github/workflows/pages.yml`.

## License

MIT. See [LICENSE](LICENSE).
