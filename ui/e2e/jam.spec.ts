// End-to-end, in a jam (RFC 0014): the app runs against a bridge. A knob
// dragged in it is a gesture: the others take each value D behind (as
// performance), and the authority sends one op when the drag ends.

import { expect, test } from "@playwright/test";
import type { ChildProcess } from "node:child_process";
import { makeRpc, startDaemon, startHarness, type Harness } from "./harness";

let h: Harness;
let authority: { url: string; proc: ChildProcess };
let other: { url: string; proc: ChildProcess };

test.beforeAll(async () => {
  authority = await startDaemon();
  other = await startDaemon(["--join", authority.url]);
  h = await startHarness({ daemonArgs: ["--join", authority.url, "--sim-network", "20,0,0"] });
});

test.afterAll(async () => {
  await h?.close();
  other?.proc.kill();
  authority?.proc.kill();
});

test("a knob dragged on a bridge travels as a gesture: D behind elsewhere, one op", async () => {
  test.setTimeout(60_000);
  const { page } = h;
  const a = makeRpc(authority.url);
  const c = makeRpc(other.url);
  const path = "drums.kick.level";
  // Both bridges have the jam's state, on its clock.
  const hash = async () => (await a("replica.status", {})).hash;
  await expect.poll(async () => (await h.rpc("replica.status", {})).hash === (await hash()), { timeout: 20_000 }).toBe(true);
  await expect.poll(async () => (await c("replica.status", {})).hash === (await hash()), { timeout: 20_000 }).toBe(true);
  await expect.poll(async () => (await c("clock.ping", { sent: null })).exchanges, { timeout: 20_000 }).toBeGreaterThanOrEqual(6);
  // A playout delay well over the 20 ms link, so no move is late on a
  // loaded machine (that they come D behind is the point).
  await a("jam.delay", { ms: 100 });
  await expect.poll(async () => (await c("replica.status", {})).delay_ms, { timeout: 10_000 }).toBe(100);
  const delay = (await a("replica.status", {})).delay_ms / 1000;
  const before = (await c("journal.get", { since: null, limit: 1000, user: null })).entries.length;

  // Drag the knob up in steps.
  const knob = page.getByTestId(`knob-${path}`);
  await knob.scrollIntoViewIfNeeded();
  const b = (await knob.boundingBox())!;
  const x = b.x + b.width / 2;
  const y = b.y + b.height / 2;
  await page.mouse.move(x, y);
  await page.mouse.down();
  for (let i = 1; i <= 10; i++) {
    await page.mouse.move(x, y - 3 * i);
    await page.waitForTimeout(30);
  }
  await page.mouse.up();
  const shown = Number(await knob.getAttribute("data-value"));
  expect(shown).toBeGreaterThan(0.8);

  // Everyone ends where the drag did.
  const value = async (rpc: typeof a) => (await rpc("param.get", { path })).value;
  await expect.poll(() => value(h.rpc)).toBeCloseTo(shown, 6);
  await expect.poll(() => value(a)).toBeCloseTo(shown, 6);
  await expect.poll(() => value(c)).toBeCloseTo(shown, 6);

  // The other bridge took the moves as performance, D after they were
  // made (its last on its own clock, against the authority's stamp).
  const clock = await c("clock.ping", { sent: null });
  const last = clock.last_param!;
  expect(last).toBeTruthy();
  const shownAt = last.at + (clock.offset_ms ?? 0) / 1000;
  expect(shownAt - last.t).toBeGreaterThanOrEqual(delay - 0.002);
  expect(last.late).toBe(false);

  // The authority journals every move; the other bridge got one op.
  const moves = (await a("journal.get", { since: null, limit: 1000, user: null })).entries.filter(
    (e) => e.method === "param.set" && e.changes.some((ch) => ch.key === `param:${path}`),
  );
  expect(moves.length).toBeGreaterThan(2);
  // (It had the value already, from the moves: the op changes nothing
  // there.) The op goes once the knob has been still a moment.
  const ops = async () =>
    (await c("journal.get", { since: null, limit: 1000, user: null })).entries
      .slice(before)
      .filter((e) => e.method === "param.set").length;
  await expect.poll(ops, { timeout: 10_000 }).toBe(1);
});
