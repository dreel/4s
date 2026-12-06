// End-to-end, preview mode (RFC 0015): the app runs against a bridge in a
// jam. Its preview toggle shows the banner; a knob dragged then is held
// (marked, not sent); the authority's edit of it marks it conflicted;
// send delivers it and cancel drops it, and the banner goes away.

import { expect, test } from "@playwright/test";
import type { ChildProcess } from "node:child_process";
import { makeRpc, startDaemon, startHarness, type Harness } from "./harness";

let h: Harness;
let authority: { url: string; proc: ChildProcess };

test.beforeAll(async () => {
  authority = await startDaemon();
  h = await startHarness({ daemonArgs: ["--join", authority.url, "--sim-network", "20,0,0"] });
});

test.afterAll(async () => {
  await h?.close();
  authority?.proc.kill();
});

test("preview: the banner, a held knob, a conflict, send and cancel", async () => {
  test.setTimeout(60_000);
  const { page } = h;
  const a = makeRpc(authority.url);
  const path = "drums.kick.level";
  const value = async (rpc: typeof a) => (await rpc("param.get", { path })).value;
  await expect.poll(async () => (await h.rpc("replica.status", {})).hash === (await a("replica.status", {})).hash, { timeout: 20_000 }).toBe(true);
  const start = await value(a);

  // Preview on: the banner, with send and cancel.
  await page.getByTestId("preview-toggle").click();
  const banner = page.getByTestId("preview-banner");
  await expect(banner).toBeVisible();
  await expect(page.getByTestId("preview-toggle")).toHaveCount(0);

  // Drag the knob: shown here, marked held, not sent.
  const knob = page.getByTestId(`knob-${path}`);
  await knob.scrollIntoViewIfNeeded();
  const b = (await knob.boundingBox())!;
  const x = b.x + b.width / 2;
  const y = b.y + b.height / 2;
  await page.mouse.move(x, y);
  await page.mouse.down();
  for (let i = 1; i <= 8; i++) {
    await page.mouse.move(x, y - 4 * i);
    await page.waitForTimeout(20);
  }
  await page.mouse.up();
  const held = Number(await knob.getAttribute("data-value"));
  expect(held).toBeGreaterThan(start);
  const wrap = page.locator(`[data-held="true"]`, { has: knob });
  await expect(wrap).toHaveCount(1);
  await expect(banner).toHaveAttribute("data-held", "1");
  await page.waitForTimeout(300);
  expect(await value(a)).toBe(start);

  // The authority changes it meanwhile: the knob keeps the held value and
  // is marked conflicted; the banner counts it.
  await a("param.set", { path, value: 0.1, gesture: null });
  await expect(banner).toHaveAttribute("data-conflicts", "1", { timeout: 10_000 });
  await expect(page.locator(`[data-conflicted="true"]`, { has: knob })).toHaveCount(1);
  expect(Number(await knob.getAttribute("data-value"))).toBe(held);
  await page.screenshot({ path: "test-results/preview.png" });

  // Send: the authority gets the held value; the banner goes.
  await page.getByTestId("preview-send").click();
  await expect(banner).toHaveCount(0);
  await expect.poll(() => value(a), { timeout: 10_000 }).toBe(held);
  await expect(page.locator(`[data-held="true"]`, { has: knob })).toHaveCount(0);

  // Cancel: a held move is dropped, and the knob shows the jam's value.
  await page.getByTestId("preview-toggle").click();
  await expect(banner).toBeVisible();
  await page.mouse.move(x, y);
  await page.mouse.down();
  await page.mouse.move(x, y + 30);
  await page.mouse.up();
  await expect(banner).toHaveAttribute("data-held", "1");
  expect(Number(await knob.getAttribute("data-value"))).not.toBe(held);
  await page.getByTestId("preview-cancel").click();
  await expect(banner).toHaveCount(0);
  await expect.poll(async () => Number(await knob.getAttribute("data-value"))).toBe(held);
  expect(await value(a)).toBe(held);
});
