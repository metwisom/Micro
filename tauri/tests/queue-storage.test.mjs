import { test } from "node:test";
import assert from "node:assert/strict";
import { TrackQueue } from "../src/queue.js";
import { QueueStorage } from "../src/queue-storage.js";

const track = (id, missing = false) => ({ id, name: "same.mp3", missing });
const initial = () => ({
  selectedId: 7,
  queues: [
    { id: 1, name: "", tracks: [track(20)] },
    { id: 7, name: "Эфир 🎵", tracks: [track(10), track(11), track(12)] },
  ],
});

function setup(load, write = async () => {}) {
  const calls = [], writes = [], notifications = [];
  const invoke = async (command, args) => {
    calls.push([command, args]);
    if (command === "load_queues") return structuredClone(await load());
    if (command === "save_queues") {
      writes.push(args.snapshot);
      return write(args.snapshot);
    }
  };
  const storage = new QueueStorage(invoke, () => notifications.push(storage.issue));
  const queue = new TrackQueue(invoke, () => {}, storage);
  const released = () => calls.filter(([cmd]) => cmd === "remove_track").map(([, args]) => args.id);
  return { storage, queue, calls, writes, notifications, released };
}

test("restore preserves queue order, selected ID and duplicate filenames without playing or rewriting", async () => {
  const saved = initial();
  const { queue, storage, calls, writes } = setup(() => saved);
  await storage.load(queue);
  assert.deepEqual(queue.queues, saved.queues);
  assert.equal(queue.selectedId, 7);
  assert.equal(queue.playingId, null);
  assert.equal(queue.current, null);
  assert.equal(queue.generation, 0);
  assert.equal(queue.add([track(20)]), false);
  await storage.flush();
  assert.deepEqual(calls, [["load_queues", undefined]]);
  assert.equal(queue.create("Next"), 8);
  await storage.flush();
  assert.deepEqual(writes, [{
    selectedId: 8,
    queues: [
      { id: 1, name: "", tracks: [20] },
      { id: 7, name: "Эфир 🎵", tracks: [10, 11, 12] },
      { id: 8, name: "Next", tracks: [] },
    ],
  }]);
});

test("a fresh profile remains empty until the first edit and never saves file metadata", async () => {
  const { queue, storage, writes } = setup(() => null);
  await storage.load(queue);
  assert.deepEqual(writes, []);
  queue.add([{ id: 31, name: "Intro.wav", durationMs: 180000, missing: false }]);
  await storage.flush();
  assert.deepEqual(writes, [{ selectedId: 1, queues: [{ id: 1, name: "", tracks: [31] }] }]);
});

test("an unreadable or malformed profile stays untouched even when the user edits the fallback queue", async t => {
  t.mock.method(console, "error", () => {});
  const invalid = mutate => () => {
    const saved = initial();
    mutate(saved);
    return saved;
  };
  for (const load of [
    () => { throw Error("Read denied"); },
    invalid(s => { s.selectedId = 99; }),
    invalid(s => { s.queues[0].id = 7; }),
    invalid(s => { s.queues[1].name = "MAIN"; }),
    invalid(s => { s.queues[1].tracks[2].id = 20; }),
    invalid(s => { s.queues[1].tracks[2].id = "file.mp3"; }),
  ]) {
    const { queue, storage, calls } = setup(load);
    await storage.load(queue);
    assert.equal(storage.issue, "restoreError");
    assert.equal(await storage.flushOnQuit(queue), true);
    assert.deepEqual(queue.queues, [{ id: 1, name: "", tracks: [] }]);
    assert.equal(queue.add([track(20)]), true);
    queue.rename(1, "Local edits");
    assert.equal(await storage.flushOnQuit(queue), false);
    assert.deepEqual(calls, [["load_queues", undefined]]);
  }
});

test("rapid edits coalesce behind a write, and flush keeps referenced handles live until the last commit", async () => {
  const first = Promise.withResolvers(), last = Promise.withResolvers(), startedLast = Promise.withResolvers();
  let writing = 0, peak = 0, count = 0;
  const { queue, storage, writes, released } = setup(initial, async () => {
    peak = Math.max(peak, ++writing);
    if (++count === 1) await first.promise;
    else {
      startedLast.resolve();
      await last.promise;
    }
    --writing;
  });
  await storage.load(queue);
  queue.move(12, 0);
  await Promise.resolve();
  assert.equal(writes.length, 1);
  const firstSnapshot = structuredClone(writes[0]);
  let flushed = false;
  const flush = storage.flush().then(() => { flushed = true; });
  queue.remove(10);
  queue.move(11, 0);
  queue.transfer(12, 1);
  queue.rename(7, "Live");
  queue.select(1);
  queue.add([track(99)]);
  queue.move(99, 0);
  await Promise.resolve();
  assert.deepEqual(writes, [firstSnapshot]);
  assert.deepEqual(firstSnapshot.queues[1].tracks, [12, 10, 11]);
  assert.deepEqual(released(), []);
  first.resolve();
  await startedLast.promise;
  assert.equal(flushed, false);
  assert.deepEqual(released(), []);
  assert.deepEqual(writes[1], {
    selectedId: 1,
    queues: [{ id: 1, name: "", tracks: [99, 20, 12] }, { id: 7, name: "Live", tracks: [11] }],
  });
  last.resolve();
  await flush;
  assert.equal(peak, 1);
  assert.equal(count, 2);
  assert.deepEqual(released(), [10]);
  assert.equal(flushed, true);
});

test("a failed write reports an error, then the next successful snapshot contains every edit", async t => {
  t.mock.method(console, "error", () => {});
  let failing = true;
  const { queue, storage, notifications, writes } = setup(initial, async () => {
    if (failing) throw Error("Disk full");
  });
  await storage.load(queue);
  queue.rename(7, "New name");
  await storage.flush();
  assert.equal(storage.issue, "saveError");
  assert.equal(queue.queues[1].name, "New name");
  failing = false;
  queue.move(11, 0);
  await storage.flush();
  assert.equal(storage.issue, "");
  assert.deepEqual(notifications, ["saveError", ""]);
  assert.deepEqual(writes.at(-1).queues[1], { id: 7, name: "New name", tracks: [11, 10, 12] });
});

test("quit waits for a pending import write and retries once on failure without further edits", async t => {
  t.mock.method(console, "error", () => {});
  const first = Promise.withResolvers();
  let attempts = 0;
  const { queue, storage, notifications, writes } = setup(initial, async () => {
    if (++attempts === 1) await first.promise;
  });
  await storage.load(queue);
  queue.add([track(13)]);
  const quitting = storage.flushOnQuit(queue);
  await Promise.resolve();
  assert.equal(attempts, 1);
  first.reject(Error("Temporary write failure"));
  assert.equal(await quitting, true);
  assert.equal(attempts, 2);
  assert.deepEqual(writes[1].queues[1].tracks, [10, 11, 12, 13]);
  assert.deepEqual(notifications, ["saveError", ""]);
  await storage.flushOnQuit(queue);
  assert.equal(attempts, 2);
});

test("quit retries only the latest state once if storage remains unavailable", async t => {
  t.mock.method(console, "error", () => {});
  const { queue, storage, writes } = setup(initial, async () => { throw Error("Disk full"); });
  await storage.load(queue);
  queue.rename(7, "New name");
  await storage.flush();
  queue.remove(10);
  await storage.flush();
  assert.equal(writes.length, 2);
  assert.equal(await storage.flushOnQuit(queue), false);
  assert.equal(writes.length, 3);
  assert.deepEqual(writes[2].queues[1], { id: 7, name: "New name", tracks: [11, 12] });
  assert.equal(storage.issue, "saveError");
});

test("after a cancelled exit a successful retry commits the latest state", async t => {
  t.mock.method(console, "error", () => {});
  let failing = true;
  const { queue, storage, writes } = setup(initial, () => {
    if (failing) throw Error("No free space");
  });
  await storage.load(queue);
  queue.rename(7, "Live");
  assert.equal(await storage.flushOnQuit(queue), false);
  queue.add([track(13)]);
  await storage.flush();
  failing = false;
  assert.equal(await storage.flushOnQuit(queue), true);
  assert.equal(storage.issue, "");
  assert.deepEqual(writes.at(-1).queues[1], { id: 7, name: "Live", tracks: [10, 11, 12, 13] });
});

test("automatic transitions keep the same run while a manual play replaces it", async () => {
  const { queue, storage } = setup(initial);
  await storage.load(queue);
  await queue.play(10);
  const run = queue.runId;
  await queue.ended({ id: 10, generation: queue.generation });
  assert.equal(queue.current.id, 11);
  assert.equal(queue.runId, run);
  await queue.play(12);
  assert.notEqual(queue.runId, run);
  await queue.ended({ id: 12, generation: queue.generation }, false);
  assert.equal(queue.current, null);
  assert.deepEqual(queue.tracks.map(item => item.id), [11]);
});

test("missing files survive manual selection and auto-advance, including a queue of only unavailable tracks", async () => {
  const saved = initial();
  saved.queues[1].tracks = [track(10, true), track(11), track(12, true), track(13)];
  const { queue, storage, calls, writes, released } = setup(() => saved);
  await storage.load(queue);
  await queue.play(10);
  assert.equal(queue.current, null);
  await queue.play();
  assert.equal(queue.current.id, 11);
  await queue.ended({ id: 11, generation: queue.generation });
  assert.equal(queue.current.id, 13);
  await storage.flush();
  assert.deepEqual(writes.at(-1).queues[1].tracks, [13, 10, 12]);
  await queue.ended({ id: 13, generation: queue.generation });
  await queue.play();
  await storage.flush();
  assert.equal(queue.current, null);
  assert.deepEqual(queue.tracks, [track(10, true), track(12, true)]);
  assert.deepEqual(writes.at(-1).queues[1].tracks, [10, 12]);
  assert.deepEqual(released(), [11, 13]);
  assert.deepEqual(calls.filter(([cmd]) => cmd === "play_clip").map(([, args]) => args.id), [11, 13]);
});

test("pause, seek and progress never persist player state or rewrite the queue", async () => {
  const { queue, storage, writes } = setup(initial);
  await storage.load(queue);
  await queue.play();
  const clip = { id: 10, generation: queue.generation };
  queue.started(clip);
  assert.equal(queue.progress({ ...clip, positionMs: 100, durationMs: 5000 }), true);
  await queue.setPaused(true);
  await queue.seek(2400);
  assert.equal(queue.positionMs, 2400);
  assert.equal(queue.paused, true);
  await queue.setPaused(false);
  await queue.stop();
  await storage.flush();
  assert.deepEqual(writes, []);
});
