# Privacy

Tab Guard sends nothing about you or your browsing. There are no analytics, no telemetry, no
account and no identifier. It reads the memory and CPU use of your browsers' processes from
macOS, and keeps its settings, its activity log and a record of the tab processes it closed in
your home folder. It doesn't see which website runs in which process unless you tell Firefox to
say so (see Sites, below).

The one thing it fetches is its own update.

## Updates

With **Install updates automatically** on (the default), Tab Guard checks GitHub for a new
release a minute after it starts and every 6 hours. That request is an ordinary download from
github.com and carries no information about you or your browsers. Each update is
signature-checked before it's installed. Turn it off under **Limits & settings → General**, and
nothing leaves your Mac at all.

After installing an update, Tab Guard asks macOS how long ago the keyboard, mouse or trackpad was
last used, never what was typed or clicked, so that it doesn't restart while you're using its
window.

## Sites

Browsers don't tell other apps which website a process holds, and Tab Guard doesn't look for it.
If you turn on `fission.processSiteNames` in a Firefox-family browser's about:config, that browser
names each tab process after its site ("linkedin.com"; never for private windows), and any app on
your Mac can read the name. Tab Guard then shows the site in its window and writes it to the
activity log and the record of closes when it flags or closes that process. All three stay on your
Mac: `~/Library/Logs/Tab Guard.log` and
`~/Library/Application Support/local.tabguard/closes.jsonl`. Nothing about them is sent anywhere;
delete the files to forget them, and turn the Firefox setting back off to stop the names.

## Controlling your browser

macOS asks once whether Tab Guard may control Firefox (or another Firefox-based browser). That
permission is only used by the **Which site is which?** button, to ask the browser to open its
`about:processes` page. Chrome-family browsers are handed the address of their
`chrome://process-internals` page the ordinary way, which needs no permission.

## Links

The links under **About** open in your browser like any other link. **Take a walk.** goes to the
author's website with `?ref=tab-guard-app` on the address, so that site can count how many walks
start from Tab Guard. The tag names the app, nothing about you; the link on the project page says
`?ref=tab-guard-page` instead.
