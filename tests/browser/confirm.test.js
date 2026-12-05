// The in-page confirm dialog follows the theme, in light and in dark, against its own backend (port 47942, scratch
// directory, DEVICEDOCK_TEST=1): share the browser mock, ask for autonomous mode, check the dialog's colours, cancel.
//   deno test --allow-all tests/browser/
import assert from "../assert.js";
import { click, launchChrome, openPage, startBackend, waitFor, waitForNone } from "./browser.js";

// Runs in the page: the dialog's colours, the page's panel colour and the WCAG contrast of title and text.
function dialogColours() {
  const rgb = (c) => c.match(/[\d.]+/g).slice(0, 3).map(Number);
  const lum = (c) => {
    const [r, g, b] = rgb(c).map((v) => (v /= 255) <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4);
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  };
  const contrast = (a, b) => {
    const [hi, lo] = [lum(a), lum(b)].sort((x, y) => y - x);
    return (hi + 0.05) / (lo + 0.05);
  };
  const box = document.querySelector(".confirm-box");
  const bg = getComputedStyle(box).backgroundColor;
  return {
    theme: document.documentElement.dataset.theme,
    bg,
    panel: getComputedStyle(document.querySelector(".panel")).backgroundColor,
    title: contrast(getComputedStyle(box.querySelector("h3")).color, bg),
    text: contrast(getComputedStyle(box.querySelector("p")).color, bg),
  };
}

Deno.test({
  name: "confirm dialog: themed and readable in light and dark",
  sanitizeResources: false,
  sanitizeOps: false,
  async fn() {
    const backend = await startBackend({ port: 47942 });
    const browser = await launchChrome();
    try {
      for (const dark of [false, true]) {
        const { page, errors } = await openPage(browser, await backend.loginUrl(), { width: 1440, height: 1100, dark });
        await waitFor(page, `document.querySelector(".status-text")?.textContent.trim() === "Browser bridge online"`);
        await click(page, "button", "Add mock");
        await click(page, "button", "Open & share");
        await click(page, "button", "Autonomous 15 min");
        await waitFor(page, `!!document.querySelector(".confirm-box h3")`);
        const c = await page.evaluate(`(${dialogColours})()`);
        const want = dark ? "dark" : "light";
        assert.equal(c.theme, want, "theme");
        assert.equal(c.bg, c.panel, `${want}: dialog background is not the panel surface`);
        assert.ok(c.title >= 4.5, `${want}: title contrast ${c.title.toFixed(2)}`);
        assert.ok(c.text >= 4.5, `${want}: text contrast ${c.text.toFixed(2)}`);
        await click(page, "button", "Cancel", { scope: ".confirm-box" });
        await waitForNone(page, "button", "Turn on", { scope: ".confirm-box" });
        await click(page, "button", "Revoke access");
        assert.deepEqual(errors, [], "page errors");
        await page.close();
      }
    } finally {
      await browser.close();
      await backend.stop();
    }
  },
});
