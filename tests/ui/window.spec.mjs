// The window, driven like a person would: clicks, typing and the keyboard.
import { test, expect } from "@playwright/test";
import AxeBuilder from "@axe-core/playwright";

/** The arguments of every `cmd` the page has sent so far. */
const sent = (page, cmd) => page.evaluate((c) => window.__calls.filter(([n]) => n === c).map(([, a]) => a), cmd);

/** Open the window (`?browsers=2` for Firefox and Nightly side by side) past the welcome card. */
async function open(page, query = "") {
  await page.goto(`/${query}`);
  await expect(page.locator("#headline")).toContainText("using");
  await page.getByRole("button", { name: "Got it" }).click();
  await expect(page.locator("#welcome")).toBeHidden();
}

const tab = (page, name) => page.getByRole("tab", { name });
const rows = (page) => page.locator("#rows tr");

test("the welcome sits over the window and Escape dismisses it for good", async ({ page }) => {
  await page.goto("/");
  const welcome = page.getByRole("dialog", { name: "Welcome to Tab Guard" });
  await expect(welcome).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(welcome).toBeHidden();
  expect((await sent(page, "save_config")).at(-1).config.welcomed).toBe(true);
});

test("tabs switch by clicking and with the arrow keys", async ({ page }) => {
  await open(page);
  await tab(page, "Limits & settings").click();
  await expect(page.locator("#settings")).toBeVisible();
  await expect(page.locator("#processes")).toBeHidden();
  await expect(tab(page, "Limits & settings")).toHaveAttribute("aria-selected", "true");

  await page.keyboard.press("ArrowRight");
  await expect(tab(page, /Activity/)).toBeFocused();
  await expect(page.locator("#activity")).toBeVisible();
  await page.keyboard.press("End");
  await expect(page.locator("#about")).toBeVisible();
  await page.keyboard.press("Home");
  await expect(page.locator("#processes")).toBeVisible();
  await expect(tab(page, "Processes")).toHaveAttribute("tabindex", "0");
  await expect(tab(page, "About")).toHaveAttribute("tabindex", "-1");
});

test("the mode is chosen from a radio group", async ({ page }) => {
  await open(page);
  await page.getByRole("radio", { name: "Close at limit" }).click();
  expect((await sent(page, "save_config")).at(-1).config.mode).toBe("close");
  await expect(page.getByRole("radio", { name: "Close at limit" })).toHaveAttribute("aria-checked", "true");
});

test("the switch pauses Tab Guard until it's turned back on", async ({ page }) => {
  await open(page);
  await page.locator("label.switch").click();
  expect((await sent(page, "save_config")).at(-1).config).toMatchObject({ enabled: false, paused_until: null });
  await expect(page.locator("#enabled-label")).toHaveText("Paused");
  await expect(page.locator("#banner")).toContainText("until you turn it back on");
});

test("a timed pause from the menu bar says when it ends", async ({ page }) => {
  // At noon: a pause started after 11 at night ends "tomorrow".
  await page.clock.setFixedTime(new Date(2026, 11, 28, 12));
  await open(page, "?paused=hour");
  await expect(page.locator("#banner")).toContainText(/^Tab Guard is paused until \d{1,2}:\d\d(\s?[AP]M)?, then turns itself back on/);
  await page.locator("label.switch").click();
  expect((await sent(page, "save_config")).at(-1).config.enabled).toBe(true);
});

test("with one Firefox, nothing about copies shows", async ({ page }) => {
  await open(page);
  await expect(page.locator("#proc-filter")).toBeHidden();
  await expect(page.locator(".kind.browser")).toHaveCount(0);
  await expect(page.locator("#subline")).toHaveText("1 tab process over a limit · 1 tab process past the warning level");
  await expect(page.getByRole("button", { name: "Which site is which? Open about:processes" })).toBeVisible();
  await tab(page, "Limits & settings").click();
  await expect(page.locator("#limit-picker")).toBeHidden();
  await expect(page.locator("#settings legend").first()).toHaveText("Per-tab limits");
});

test("the process list can be filtered to one Firefox", async ({ page }) => {
  await open(page, "?browsers=2");
  await expect(page.locator("#subline")).toContainText("Firefox 7.7 GB · Nightly 1.1 GB");
  await expect(rows(page)).toHaveCount(25);
  await page.getByRole("radio", { name: "Nightly" }).click();
  await expect(rows(page)).toHaveCount(2);
  for (const row of await rows(page).all()) await expect(row).toContainText("Nightly");
  // The arrow keys move along the filter too.
  await page.keyboard.press("ArrowLeft");
  await expect(page.getByRole("radio", { name: "Firefox", exact: true })).toBeFocused();
  await expect(rows(page)).toHaveCount(23);
  await page.getByRole("radio", { name: "All" }).click();
  await expect(rows(page)).toHaveCount(25);
  // The choice still shows after the next refresh redraws the window.
  await page.getByRole("radio", { name: "Nightly" }).click();
  await page.evaluate(() => document.querySelector("#rows tr").setAttribute("data-old", ""));
  await expect(page.locator("#rows tr[data-old]")).toHaveCount(0, { timeout: 5000 });
  await expect(page.getByRole("radio", { name: "Nightly" })).toHaveAttribute("aria-checked", "true");
});

test("only a browser started with an automation flag: not 'No browser is running'", async ({ page }) => {
  await page.goto("/?browsers=driven");
  await expect(page.locator("#headline")).toHaveText("No browser to guard");
  await expect(page.locator("#subline")).toContainText("The one browser running was started with an automation flag");
  await expect(page.locator("#subline")).toContainText("leaves it alone");
  await page.getByRole("button", { name: "Got it" }).click();
  await expect(rows(page)).toHaveCount(1);
  await expect(rows(page)).toContainText("No browser processes.");
});

test("Chrome alone: named in the headline, with its process page", async ({ page }) => {
  await open(page, "?browsers=chrome");
  await expect(page.locator("#headline")).toHaveText("Google Chrome is using 8.7 GB · 24 tab processes");
  await expect(page.locator("#proc-filter")).toBeHidden();
  await page.getByRole("button", { name: "Which site is which? Open chrome://process-internals" }).click();
  expect(await sent(page, "open_about_processes")).toEqual([{ browser: 48857 }]);
  await expect(rows(page).filter({ hasText: "48857" })).toContainText("Google Chrome");
});

test("Firefox and Chrome together each get their own way to see sites", async ({ page }) => {
  await open(page, "?browsers=mixed");
  await expect(page.locator("#headline")).toHaveText("Your browsers are using 8.7 GB · 24 tab processes");
  await expect(page.locator("#subline")).toContainText("Firefox 7.7 GB · Google Chrome 1.1 GB");
  await page.getByRole("button", { name: "Open chrome://process-internals in Google Chrome" }).click();
  await expect(page.getByRole("button", { name: "Open about:processes in Firefox" })).toBeVisible();
  expect(await sent(page, "open_about_processes")).toEqual([{ browser: 90001 }]);
});

test("about:processes opens in the Firefox you pick", async ({ page }) => {
  await open(page, "?browsers=2");
  await page.getByRole("button", { name: "Open about:processes in Firefox Nightly" }).click();
  await expect(page.locator("#toast")).toBeVisible();
  expect(await sent(page, "open_about_processes")).toEqual([{ browser: 90001 }]);
});

test("each Firefox keeps its own limits", async ({ page }) => {
  await open(page, "?browsers=2");
  await tab(page, "Limits & settings").click();
  await expect(page.locator("#limit-picker")).toBeVisible();
  await page.getByRole("radio", { name: "Nightly" }).click();
  await expect(page.locator("#settings legend").first()).toHaveText("Per-tab limits · Nightly");
  await expect(page.locator("#total-label")).toHaveText("When all of Firefox Nightly passes");
  await page.locator("[name=total_gb]").fill("4");
  // Switch straight away: what was typed is saved for Nightly first.
  await page.getByRole("radio", { name: "Firefox", exact: true }).click();
  await expect(page.locator("[name=total_gb]")).toHaveValue("8");
  await page.getByRole("radio", { name: "Nightly" }).click();
  await expect(page.locator("[name=total_gb]")).toHaveValue("4");

  const saved = (await sent(page, "save_config")).at(-1).config;
  expect(saved.browser_limits["/Applications/Firefox Nightly.app"].total_mb).toBe(4096);
  expect(saved.total_mb).toBe(8192);
  expect(saved.browser_limits["/Applications/Firefox.app"]).toBeUndefined();
});

test("settings are saved as you type", async ({ page }) => {
  await open(page);
  await tab(page, "Limits & settings").click();
  await page.locator("[name=kill_gb]").fill("3");
  await expect.poll(async () => (await sent(page, "save_config")).at(-1).config.kill_mb).toBe(3072);
  await expect(page.locator("#saved")).toContainText("Saved");
});

test("Close asks once more before closing", async ({ page }) => {
  await open(page);
  const close = page.getByRole("button", { name: "Close tab process 48991 (2.2 GB)" });
  await close.click();
  const confirm = page.getByRole("button", { name: "Confirm closing tab process 48991 (2.2 GB)" });
  await expect(confirm).toHaveText("Confirm");
  expect(await sent(page, "close_tab")).toEqual([]);
  await confirm.click();
  expect(await sent(page, "close_tab")).toEqual([{ pid: 48991 }]);
});

test("keyboard focus stays put when the table refreshes", async ({ page }) => {
  await open(page);
  const spare = page.getByRole("button", { name: "Spare tab process 50214 (796 MB)" });
  await spare.focus();
  // Mark the row, then wait for a refresh to replace it.
  await page.evaluate(() => document.querySelector("#rows tr").setAttribute("data-old", ""));
  await expect(page.locator("#rows tr[data-old]")).toHaveCount(0, { timeout: 5000 });
  await expect(spare).toBeFocused();
});

test("a process shows its site when Firefox names it", async ({ page }) => {
  await open(page);
  await expect(rows(page).filter({ hasText: "48983" }).locator(".site")).toHaveText("linkedin.com");
  await expect(rows(page).filter({ hasText: "48991" }).locator(".site")).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Close tab process 48983 (linkedin.com, 1.0 GB)" })).toBeVisible();
});

test("a site that keeps getting closed is pointed out on its process", async ({ page }) => {
  await open(page);
  await expect(rows(page).filter({ hasText: "48983" }).locator(".repeat")).toHaveText("closed 4× this week");
  await expect(page.locator("#rows .repeat")).toHaveCount(1);
  await expect(page.locator("#site-tip")).toBeHidden();
});

test("a Firefox that doesn't name its sites gets a tip and the steps", async ({ page }) => {
  await open(page, "?sites=off");
  await expect(page.locator("#rows .site")).toHaveCount(0);
  const tip = page.locator("#site-tip");
  await expect(tip).toContainText("Firefox can tell Tab Guard which site is in each process");
  await page.getByRole("button", { name: "Show me how" }).click();
  const help = page.getByRole("dialog", { name: "See which site is in each process" });
  await expect(help).toBeVisible();
  await expect(help).toContainText("fission.processSiteNames");
  await help.getByRole("button", { name: "Open about:config in Firefox" }).click();
  await expect(page.locator("#sites-help-status")).toContainText("Asked Firefox to open about:config");
  expect(await sent(page, "open_about_config")).toEqual([{ browser: 48857 }]);
  await help.getByRole("button", { name: "Copy the name" }).click();
  await expect(page.locator("#sites-help-status")).toContainText("Copied fission.processSiteNames");
  await help.getByRole("button", { name: "Done" }).click();
  await expect(help).toBeHidden();
  // Putting the tip away is remembered.
  await expect(tip).toBeVisible();
  await page.getByRole("button", { name: "Don't show this" }).click();
  expect((await sent(page, "save_config")).at(-1).config.site_tip_dismissed).toBe(true);
  await expect(tip).toBeHidden();
  // The steps stay within reach from Closed tabs.
  await tab(page, /Activity/).click();
  await page.getByRole("radio", { name: "Closed tabs" }).click();
  await page.getByRole("button", { name: "How to turn that on" }).click();
  await expect(help).toBeVisible();
});

test("Chrome alone gets no tip about site names", async ({ page }) => {
  await open(page, "?browsers=chrome");
  await expect(page.locator("#site-tip")).toBeHidden();
});

test("closed tabs add up by site", async ({ page }) => {
  await open(page);
  await tab(page, /Activity/).click();
  expect(await sent(page, "get_closes")).toEqual([]);
  await page.getByRole("radio", { name: "Closed tabs" }).click();
  await expect(page.locator("#events")).toBeHidden();
  const closes = page.locator("#close-rows tr");
  await expect(closes).toHaveCount(3);
  await expect(closes.nth(0)).toContainText("linkedin.com");
  const cells = (await closes.nth(0).locator("td").allTextContents()).map((t) => t.trim());
  expect(cells).toEqual(["linkedin.com", "4", "4", "per-tab limit 3, by you 1", "10m ago", "2.1 GB", "+341 MB/min", "6m", "2.1 GB"]);
  await expect(page.locator("#top-site")).toHaveText(
    "linkedin.com was closed 4 times this week, typically at 2.1 GB, 6m after its process started, growing 341 MB a minute.",
  );
  await expect(closes.nth(1)).toContainText("Site not known");
  await expect(closes.nth(1)).toContainText("Firefox");
  await expect(page.locator("#closes-summary")).toHaveText(/^7 closes since /);
  await expect(page.getByRole("radio", { name: "Closed tabs" })).toHaveAttribute("aria-checked", "true");
  // Choosing a view isn't choosing a mode: nothing was saved but the welcome.
  expect((await sent(page, "save_config")).map((a) => a.config.mode)).toEqual(["watch"]);
  await expect(page.locator("#closes-path")).toContainText("closes.jsonl");
  // Polls with nothing new don't fetch it again; the arrow keys go back to the log.
  await page.waitForTimeout(2500);
  expect(await sent(page, "get_closes")).toHaveLength(1);
  await page.keyboard.press("ArrowLeft");
  await expect(page.getByRole("radio", { name: "Log" })).toBeFocused();
  await expect(page.locator("#events")).toBeVisible();
  await expect(page.locator("#closes-summary")).toBeHidden();
});

test("no closes yet says so, and Chrome's are grouped by browser", async ({ page }) => {
  await open(page, "?closes=none");
  await tab(page, /Activity/).click();
  await page.getByRole("radio", { name: "Closed tabs" }).click();
  await expect(page.locator("#close-rows")).toHaveText("Nothing has been closed yet.");
  await open(page, "?browsers=chrome");
  await tab(page, /Activity/).click();
  await page.getByRole("radio", { name: "Closed tabs" }).click();
  await expect(page.locator("#close-rows tr")).toHaveCount(1);
  await expect(page.locator("#close-rows tr")).toContainText("Site not known");
  await expect(page.locator("#close-rows tr")).toContainText("Google Chrome");
});

test("an installed update waiting for the window says so on every tab", async ({ page }) => {
  await open(page, "?update=ready");
  const notice = page.getByText("Tab Guard 1.0.1 is installed. It starts when you close this window, or by itself once you're not using it.");
  await expect(notice).toBeVisible();
  await tab(page, "About").click();
  await expect(notice).toBeVisible();
  await open(page);
  await expect(notice).toHaveCount(0);
});

test("a window out of sight stops asking for the view, so an update doesn't wait for it", async ({ page }) => {
  await page.clock.install();
  await open(page);
  const asked = async () => (await sent(page, "get_view")).length;
  const show = (state) =>
    page.evaluate((s) => Object.defineProperty(document, "visibilityState", { value: s, configurable: true }), state);
  await show("hidden");
  const before = await asked();
  await page.clock.runFor(60_000);
  expect(await asked()).toBe(before);
  await show("visible");
  await page.clock.runFor(60_000);
  expect(await asked()).toBeGreaterThanOrEqual(before + 29);
});

test("an update check answers under its button", async ({ page }) => {
  await open(page);
  await tab(page, "About").click();
  await page.getByRole("button", { name: "Check for updates" }).click();
  await expect(page.locator("#update-status")).toHaveText("Tab Guard 1.0.0 is the latest version (checked 09:16)");
  await expect(page.locator("#toast")).toBeHidden();
});

test("the About tab's links go through the app", async ({ page }) => {
  await open(page);
  await tab(page, "About").click();
  await page.getByRole("button", { name: "Take a walk." }).click();
  expect(await sent(page, "open_link")).toEqual([{ name: "walk" }]);
});

test("long lists scroll inside their box, not the window", async ({ page }) => {
  await page.setViewportSize({ width: 980, height: 560 });
  await open(page);
  const box = page.locator("#processes .scroll-box");
  const fits = (el) => el.evaluate((e) => [e.scrollHeight <= e.clientHeight + 1, e.scrollWidth <= e.clientWidth + 1]);
  expect(await fits(page.locator("body"))).toEqual([true, true]);
  expect((await fits(box))[0]).toBe(false);
  // The column names stay in view while the list scrolls.
  await box.evaluate((e) => (e.scrollTop = e.scrollHeight));
  await expect(page.getByRole("columnheader", { name: "Memory" })).toBeInViewport();
});

for (const width of [720, 980]) {
  test(`nothing runs off the side at ${width} px with the site tip showing`, async ({ page }) => {
    await page.setViewportSize({ width, height: 760 });
    await open(page, "?sites=off");
    const fits = () => page.evaluate(() => document.body.scrollWidth <= document.body.clientWidth + 1);
    expect(await fits()).toBe(true);
    await page.getByRole("button", { name: "Show me how" }).click();
    expect(await fits()).toBe(true);
    const { violations } = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21aa"]).analyze();
    expect(violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.target).join(", ")}`)).toEqual([]);
  });

  test(`nothing runs off the side at ${width} px with two Firefoxes`, async ({ page }) => {
    await page.setViewportSize({ width, height: 760 });
    await open(page, "?browsers=2");
    for (const name of ["Processes", "Limits & settings", /Activity/, "Closed tabs", "About"]) {
      if (name === "Closed tabs") {
        await tab(page, /Activity/).click();
        await page.getByRole("radio", { name }).click();
        await expect(page.locator("#close-rows tr")).toHaveCount(4);
      } else await tab(page, name).click();
      const wide = await page.evaluate(() =>
        [...document.querySelectorAll("body, .scroll-box, .panel:not([hidden]) *:not(.visually-hidden)")]
          .filter((e) => e.offsetParent && e.scrollWidth > e.clientWidth + 1 && getComputedStyle(e).overflowX !== "visible")
          .map((e) => e.id || e.className),
      );
      expect(wide, `${name}`).toEqual([]);
    }
  });
}

for (const scheme of ["dark", "light"]) {
  test(`no accessibility problems on any tab (${scheme})`, async ({ page }) => {
    await page.emulateMedia({ colorScheme: scheme });
    await open(page, "?browsers=2");
    for (const name of ["Processes", "Limits & settings", /Activity/, "Closed tabs", "About"]) {
      if (name === "Closed tabs") await page.getByRole("radio", { name }).click();
      else await tab(page, name).click();
      const { violations } = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21aa"]).analyze();
      expect(violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.target).join(", ")}`), `${name}`).toEqual([]);
    }
  });
}
