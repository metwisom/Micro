import { test } from "node:test";
import assert from "node:assert/strict";
import { TrackQueue, validQueueName } from "../src/queue.js";

function setup(invoke = async () => {}) {
  const calls = [];
  const queue = new TrackQueue(async (name, args) => {
    calls.push([name, args]);
    await invoke(name, args);
  }, () => {});
  const ids = () => queue.tracks.map(track => track.id);
  queue.add([{ id: 1, name: "same.mp3" }, { id: 2, name: "same.mp3" }]);
  return { queue, calls, ids };
}

test("additions and removals preserve the active track, even with duplicate names", async () => {
  const { queue, calls, ids } = setup();
  await queue.play();
  assert.equal(queue.status, "clipLoading");
  queue.started({ id: 1, generation: 1 });
  queue.add([{ id: 3, name: "third.wav" }]);
  queue.remove(1);
  queue.remove(2);
  assert.deepEqual(ids(), [1, 3]);
  assert.equal(queue.status, "clipPlaying");
  assert.deepEqual(calls, [
    ["play_clip", { id: 1, generation: 1 }],
    ["remove_track", { id: 2 }],
  ]);
});

test("only native completion advances the queue and releases each finished entry once", async () => {
  const { queue, calls, ids } = setup();
  await queue.play();
  const first = { id: 1, generation: 1, failed: false };
  queue.started(first);
  await queue.ended(first);
  queue.ended(first);
  queue.started(first);
  assert.equal(queue.status, "clipLoading");
  assert.deepEqual(ids(), [2]);
  queue.ended({ id: 2, generation: 2, failed: false });
  assert.equal(queue.status, "");
  assert.deepEqual(ids(), []);
  assert.deepEqual(calls, [
    ["play_clip", { id: 1, generation: 1 }],
    ["remove_track", { id: 1 }],
    ["play_clip", { id: 2, generation: 2 }],
    ["remove_track", { id: 2 }],
  ]);
});

test("selecting a waiting track interrupts playback, and restart ignores its previous completion", async () => {
  const { queue, ids } = setup();
  queue.add([{ id: 3, name: "third.wav" }]);
  await queue.play();
  queue.started({ id: 1, generation: 1 });
  await queue.play(3);
  await queue.play(3);
  queue.ended({ id: 3, generation: 2, failed: false });
  queue.ended({ id: 1, generation: 3, failed: true });
  assert.deepEqual(ids(), [3, 1, 2]);
  assert.equal(queue.failedTrack, null);
  queue.started({ id: 3, generation: 3 });
  assert.equal(queue.status, "clipPlaying");
  await queue.ended({ id: 3, generation: 3, failed: false });
  assert.deepEqual(ids(), [1, 2]);
});

test("stop during an in-flight command preserves the queue and precedes the next play", async () => {
  const pending = Promise.withResolvers();
  const { queue, calls, ids } = setup((name, args) => {
    if (name === "play_clip" && args.generation === 1) return pending.promise;
  });
  const first = queue.play();
  await Promise.resolve();
  assert.equal(calls.length, 1);
  queue.play(2);
  queue.stop();
  queue.ended({ id: 1, generation: 1, failed: true });
  assert.equal(queue.status, "");
  assert.deepEqual(ids(), [2, 1]);
  const last = queue.play();
  pending.resolve();
  await Promise.all([first, last]);
  assert.deepEqual(calls.map(([name]) => name), ["play_clip", "stop_clip", "play_clip"]);
  assert.equal(calls.at(-1)[1].id, 2);
});

test("a failed decode skips one track, a rejected command preserves it for retry", async (t) => {
  t.mock.method(console, "error", () => {});
  const { queue, ids } = setup(async (name, args) => {
    if (name === "play_clip" && args.id === 2) throw new Error("Output unavailable");
  });
  await queue.play();
  await queue.ended({ id: 1, generation: 1, failed: true });
  assert.equal(queue.status, "");
  assert.deepEqual(ids(), [2]);
  assert.equal(queue.failedTrack.id, 2);
});

test("queue names are normalized, unique and cannot shadow the translated default", () => {
  const queue = new TrackQueue(async () => {}, () => {});
  assert.deepEqual(queue.queues, [{ id: 1, name: "", tracks: [] }]);
  assert.equal(queue.selectedId, 1);
  assert.equal(queue.playingId, null);
  assert.equal(queue.current, null);
  for (const name of [undefined, "", "  ", "\u200b", "\0", "mAin", " ОСНОВНАЯ ", "x".repeat(49)]) {
    assert.equal(validQueueName(queue.queues, name), false);
    assert.equal(queue.create(name), null);
  }
  const id = queue.create("  Cafe\u0301  ");
  assert.equal(queue.selectedId, id);
  assert.equal(queue.queues[1].name, "Café");
  assert.equal(queue.create("CAFÉ"), null);
  assert.equal(validQueueName(queue.queues, "café", id), true);
  assert.equal(queue.rename(id, " Основная "), false);
  assert.equal(queue.rename(1, " Café "), false);
  assert.equal(queue.rename(1, "x".repeat(48)), true);
  assert.equal(queue.rename(id, " Main "), true);
  assert.equal(queue.queues[1].name, "Main");
  assert.equal(queue.rename(id, " "), false);
  assert.equal(queue.queues.length, 2);
});

test("deletion requires an empty queue and selects a surviving neighbor when needed", () => {
  const { queue } = setup();
  const second = queue.create("B");
  const third = queue.create("C");
  assert.equal(queue.deleteQueue(1), false);
  assert.equal(queue.select(second), true);
  assert.equal(queue.deleteQueue(second), true);
  assert.equal(queue.selectedId, third);
  assert.equal(queue.deleteQueue(third), true);
  assert.equal(queue.selectedId, 1);
  queue.remove(1);
  queue.remove(2);
  assert.equal(queue.deleteQueue(1), false);
  const fourth = queue.create("B");
  assert.ok(fourth > third);
  assert.equal(queue.deleteQueue(1), true);
  assert.equal(queue.selectedId, fourth);
  assert.equal(queue.deleteQueue(fourth), false);
});

test("a background queue advances and ends without changing the selected tab or playing it", async () => {
  const { queue, calls, ids } = setup();
  await queue.play();
  const other = queue.create("Other");
  queue.add([{ id: 3 }, { id: 4 }]);
  queue.started({ id: 1, generation: 1 });
  assert.equal(queue.status, "clipPlaying");
  assert.equal(queue.playingId, 1);
  assert.equal(queue.current.id, 1);
  await queue.ended({ id: 1, generation: 1, failed: true });
  assert.equal(queue.failedTrack.id, 1);
  assert.equal(queue.current.id, 2);
  assert.equal(queue.playingId, 1);
  assert.equal(queue.selectedId, other);
  queue.ended({ id: 2, generation: 2 });
  assert.equal(queue.current, null);
  assert.equal(queue.playingId, null);
  assert.equal(queue.status, "");
  assert.equal(queue.selectedId, other);
  assert.deepEqual(ids(), [3, 4]);
  assert.deepEqual(calls, [
    ["play_clip", { id: 1, generation: 1 }],
    ["remove_track", { id: 1 }],
    ["play_clip", { id: 2, generation: 2 }],
    ["remove_track", { id: 2 }],
  ]);
});

test("only the playing row is pinned and move uses the final index in both directions", async () => {
  const { queue, ids, calls } = setup();
  queue.add([{ id: 3 }, { id: 4 }]);
  const other = queue.create("Other");
  queue.add([{ id: 5 }, { id: 6 }]);
  await queue.play(2, 1);
  assert.equal(queue.move(2, 1, 1), false);
  assert.equal(queue.move(4, 0, 1), false);
  assert.equal(queue.remove(2, 1), false);
  assert.equal(queue.transfer(2, other, 1), false);
  assert.equal(queue.move(5, 1), true);
  assert.equal(queue.transfer(6, 1), true);
  assert.deepEqual(ids(), [5]);
  queue.select(1);
  assert.deepEqual(ids(), [2, 1, 3, 4, 6]);
  for (const index of [-1, 1.5, 5, "1"]) assert.equal(queue.move(4, index), false);
  assert.equal(queue.move(1, 4), true);
  assert.deepEqual(ids(), [2, 3, 4, 6, 1]);
  assert.equal(queue.move(6, 1), true);
  assert.deepEqual(ids(), [2, 6, 3, 4, 1]);
  await queue.ended({ id: 2, generation: 1 });
  assert.equal(queue.current.id, 6);
  await queue.stop();
  assert.equal(queue.transfer(6, other), true);
  assert.deepEqual(ids(), [3, 4, 1]);
  queue.select(other);
  assert.deepEqual(ids(), [5, 6]);
  assert.deepEqual(calls.filter(([cmd]) => cmd === "remove_track"), [["remove_track", { id: 2 }]]);
});

test("a new play takes over across queues and ignores stale starts, failures and finishes", async () => {
  const pending = Promise.withResolvers();
  const { queue, ids, calls } = setup((name, args) => {
    if (name === "play_clip" && args.generation === 1) return pending.promise;
  });
  const first = queue.play();
  await Promise.resolve();
  const other = queue.create("Other");
  queue.add([{ id: 3 }, { id: 4 }]);
  queue.select(1);
  const last = queue.play(4, other);
  pending.reject(new Error("Earlier request failed"));
  await Promise.all([first, last]);
  queue.started({ id: 1, generation: 1 });
  queue.ended({ id: 1, generation: 1, failed: true });
  assert.equal(queue.status, "clipLoading");
  assert.equal(queue.current.id, 4);
  assert.equal(queue.playingId, other);
  assert.equal(queue.selectedId, 1);
  assert.equal(queue.failedTrack, null);
  assert.deepEqual(ids(), [1, 2]);
  assert.equal(queue.transfer(1, other), true);
  queue.select(other);
  assert.deepEqual(ids(), [4, 3, 1]);
  assert.deepEqual(calls, [
    ["play_clip", { id: 1, generation: 1 }],
    ["play_clip", { id: 4, generation: 2 }],
  ]);
});

test("late picker results target the original queue, releasing orphaned native handles", async () => {
  const { queue, ids, calls } = setup();
  const old = queue.create("Other");
  assert.equal(queue.add([{ id: 3 }], 1), true);
  assert.deepEqual(ids(), []);
  queue.deleteQueue(old);
  const replacement = queue.create("Other");
  assert.equal(queue.add([{ id: 4 }, { id: 5 }], old), false);
  assert.equal(queue.select(old), false);
  assert.equal(queue.rename(old, "Changed"), false);
  assert.equal(queue.deleteQueue(old), false);
  assert.equal(queue.transfer(3, old, 1), false);
  assert.equal(queue.transfer(3, replacement, old), false);
  assert.equal(queue.move(3, 0, old), false);
  assert.equal(queue.remove(3, old), false);
  await queue.play(3, old);
  assert.equal(queue.selectedId, replacement);
  assert.equal(queue.playingId, null);
  assert.deepEqual(ids(), []);
  queue.select(1);
  assert.deepEqual(ids(), [1, 2, 3]);
  assert.deepEqual(calls, [["remove_track", { id: 4 }], ["remove_track", { id: 5 }]]);
});

test("each live handle is owned by just one queue, even after transfer and stale callbacks", async () => {
  const { queue, ids, calls } = setup();
  const other = queue.create("Other");
  assert.equal(queue.add([{ id: 1 }]), false);
  assert.equal(queue.transfer(1, other, 1), true);
  assert.equal(queue.transfer(1, other), false);
  assert.equal(queue.remove(1, 1), false);
  await queue.play(1, 1);
  assert.equal(queue.generation, 0);
  assert.deepEqual(ids(), [1]);
  assert.equal(queue.remove(1), true);
  assert.equal(queue.remove(1), false);
  assert.deepEqual(calls, [["remove_track", { id: 1 }]]);
});

test("failed seek while paused keeps the queue silent and ignores delayed events", async () => {
  const { queue, calls, ids } = setup();
  await queue.play();
  await queue.setPaused(true);
  const old = { id: 1, generation: 1, positionMs: 200, durationMs: 5000 };
  assert.equal(queue.progress(old), true);
  await queue.seek(3000);
  assert.equal(queue.progress(old), false);
  await queue.ended(old);
  assert.equal(queue.positionMs, 3000);
  await queue.ended({ id: 1, generation: 2, failed: true });
  assert.equal(queue.failedTrack.id, 1);
  assert.equal(queue.current, null);
  assert.deepEqual(ids(), [1, 2]);
  assert.deepEqual(calls.map(([name]) => name), ["play_clip", "pause_clip", "seek_clip", "stop_clip"]);
});

test("a drive disconnect retains unavailable entries, skips them and never loops", async () => {
  const { queue, calls, ids } = setup();
  await queue.play();
  await queue.ended({ id: 1, generation: 1, failed: true, missing: true });
  assert.deepEqual(ids(), [2, 1]);
  assert.equal(queue.current.id, 2);
  await queue.ended({ id: 2, generation: 2, failed: true, missing: true });
  await queue.play();
  assert.equal(queue.current, null);
  assert.equal(queue.tracks.every(track => track.missing), true);
  assert.deepEqual(ids(), [2, 1]);
  assert.deepEqual(calls.map(([name]) => name), ["play_clip", "play_clip"]);
});

test("a late end event cannot advance the queue during a pause request", async () => {
  const { queue, calls, ids } = setup();
  await queue.play();
  const pausing = queue.setPaused(true);
  await queue.ended({ id: 1, generation: 1, failed: false });
  await pausing;
  assert.equal(queue.current, null);
  assert.deepEqual(ids(), [1, 2]);
  assert.deepEqual(calls.map(([name]) => name), ["play_clip", "stop_clip"]);
});
