# Changelog

## Unreleased

- An update no longer waits forever for a forgotten window. Tab Guard installs an update by itself but
  doesn't restart into it while its window is open, so the window doesn't vanish while you're using it.
  A window left open on another desktop, minimized or covered held the update back for as long as it
  stayed open, with the old version still at work. Now the wait ends once the window has been out of
  sight for five minutes, or once the Mac has had no keyboard, mouse or trackpad input for ten, even
  with the window in view. The window isn't opened again after that restart. macOS tells Tab Guard only
  how long ago the last input was, and it needs no permission.
- While an update does wait, the window says so at the top of every tab, not only under **Check for
  updates**. Pressing that button then restarts right away instead of downloading the update again.
- To get past the wait in 1.1.3 or earlier, close Tab Guard's window, or quit Tab Guard and open it again.

## 1.1.3

- Browsers a test tool is driving are left alone. Tab Guard took Google Chrome for Testing (what
  Playwright and Puppeteer download) for Chrome and closed its pages past the per-tab limit, seconds
  into a test run, which looked like a flaky test. It, and any browser started with
  `--remote-debugging-pipe`, `--remote-debugging-port`, `--enable-automation`, `--headless` or
  `-marionette`, is no longer listed, counted or closed. A Chrome a test tool started no longer
  shows beside your own as "Google Chrome (2)".
- When the only browser running is one of those, the window and the menu say "No browser to
  guard" and that it was started with an automation flag.

## 1.1.2

- The libraries Tab Guard is built on are up to date, including Tauri, which draws the window and
  the menu-bar icon and installs updates. Nothing changes in how Tab Guard works, and your settings
  and records stay as they are.
- There is no 1.1.1: it was built but never published, because the new Tauri drew the menu-bar
  shield too big. It's back to its usual size here.

## 1.1.0

- Tab Guard can now say which sites keep getting closed. Firefox and the browsers built on it can
  label each tab process with its site; when one is running without that, the window says so and
  **Show me how** walks through the one setting (`fission.processSiteNames` in about:config), with
  a button that opens about:config for you. Chrome-family browsers have no such setting.
- With sites on, each process in the list shows its site, a site closed twice or more in a week is
  marked on its process ("closed 4× this week"), and **Activity › Closed tabs** leads with the
  site that keeps coming back: how often, at what size, how soon after it started and how fast it
  was growing.
- Every close is recorded on your Mac with what the process was doing: its size and peak, how fast
  it was growing, how long it had run, its last five minutes of memory, the limit it crossed and
  what the close freed. **Activity › Closed tabs** adds the records up. They're kept in
  `closes.jsonl` beside the settings, one line of JSON per close.
- The activity log and the notification name the site of a tab they flag or close. Before this
  version, turning Firefox's setting on made Tab Guard stop seeing those processes as tabs.
- The browser filter above the process list and the "Limits for" picker keep showing which choice
  is selected after the window refreshes.

## 1.0.1

- A browser that updated itself while it was open is recognised again. Chrome keeps a hard link
  to its executable in a clone of its bundle, so its signature survives an update; once the update
  lands, macOS names the running browser by that link, outside the app, and Tab Guard listed each
  of its helpers as a browser of its own ("Google Chrome" through "Google Chrome (12)"). Tab Guard
  now also knows a process by the path it was started by.
- When a browser's main process can't be seen at all, its helpers are listed as one browser named
  after the app, not one each, and its limits still apply to them together.
- The download is Install-Tab-Guard.dmg, and a release lists only it and the updater's manifest;
  the updater's own files are parked on the Updater files pre-release.
- The README and the site say that a tab which notifies you, like WhatsApp Web or Gmail, goes
  quiet once closed until you go back and reload it, and how to keep that from happening.

## 1.0.0

First public release.

- Watches browsers' tab processes from the menu bar and, if you choose, closes the ones that
  pass your per-tab or whole-browser memory limits. Supports Firefox and browsers built on it
  (Zen, LibreWolf, Waterfox, Floorp, Mullvad Browser, Tor Browser) and Chrome and browsers built
  on Chromium (Edge, Brave, Arc, Vivaldi, Opera).
- Three modes: Watch only (the default), Warn, then close, and Close at limit.
- The menu-bar shield shows the state by color (green guarding, orange worth a look, red
  closing) and is struck through while paused. Pause for an hour or until 6 in the
  morning and Tab Guard turns itself back on.
- The whole-browser limit pauses when closing a tab doesn't lower the browser's total, and closes
  at most 3 tabs an hour per browser.
- Only processes that hold web pages are closed: never Firefox's extensions process, its own
  about: pages or its service workers, nor Chrome's extensions.
- Works with several browsers at once (or one browser with a second profile): each row says which
  one it belongs to, the process list can be filtered to one browser, and each has its own
  per-tab and whole-browser limits.
- Spare or close any tab process from the window; an activity log shows what happened and why.
- Signed and notarized, with automatic updates.
- No analytics or telemetry. The only network request is the update check (see PRIVACY.md).
- An About tab with your version, a manual update check, and links.
- Works with the keyboard and VoiceOver: arrow keys move between tabs and modes, every
  button says which process it acts on, and focus stays put while the table refreshes.
- Opening Tab Guard again from Spotlight or Applications while it's running shows its window.
