import { queueLabels } from "./queue-labels.js";

// The unnamed initial queue follows the UI language. Reserve its labels while
// it exists so switching languages cannot create two identical tabs.
const defaultNames = new Set(Object.values(queueLabels).map(labels => labels.mainQueue.toLowerCase()));

function normalizedName(name) {
  return typeof name === "string" ? name.trim().normalize("NFC") : "";
}

export function validQueueName(queues, name, exceptId = null) {
  const value = normalizedName(name);
  if (value.length > 48 || !/[^\s\p{Cf}]/u.test(value) || /\p{Cc}/u.test(value)) return false;
  const key = value.toLowerCase();
  return !queues.some(queue => queue.id !== exceptId && (
    queue.name ? queue.name.toLowerCase() === key : defaultNames.has(key)
  ));
}

// The visible tab and the single native player have independent lifetimes.
// Queue ids are never recycled, including while a file picker is still open.
export class TrackQueue {
  queues = [{ id: 1, name: "", tracks: [] }];
  selectedId = 1;
  playingId = null;
  #nextId = 2;
  #trackIds = new Set();
  status = "";
  failedTrack = null;
  generation = 0;
  // Manual playback starts a new run. Stop and pause follow automatic
  // transitions within it, whereas seeks and native events target one track.
  runId = 0;
  commands = Promise.resolve();

  paused = false;
  adjusting = false;
  positionMs = 0;
  durationMs = 0;

  constructor(invoke, onChange, storage = null) {
    this.invoke = invoke;
    this.onChange = onChange;
    this.storage = storage;
  }

  restore({ queues, selectedId }) {
    if (this.#trackIds.size || !queues?.length || !queues.some(q => q.id === selectedId)) {
      throw Error("Invalid initial queue");
    }
    const ids = new Set(), handles = new Set(), names = new Set();
    let next = 1;
    for (const queue of queues) {
      if (!Number.isSafeInteger(queue.id) || queue.id < 1 || ids.has(queue.id)
        || typeof queue.name !== "string" || !Array.isArray(queue.tracks)) throw Error("Invalid queue");
      const name = normalizedName(queue.name);
      const keys = name ? [name.toLowerCase()] : defaultNames;
      if (name !== queue.name || (name && !validQueueName([], name))) throw Error("Invalid queue name");
      for (const key of keys) {
        if (names.has(key)) throw Error("Duplicate queue");
        names.add(key);
      }
      ids.add(queue.id);
      next = Math.max(next, queue.id + 1);
      for (const track of queue.tracks) {
        if (!Number.isSafeInteger(track.id) || track.id < 1 || handles.has(track.id)
          || typeof track.name !== "string") throw Error("Invalid track");
        handles.add(track.id);
      }
    }
    this.queues = queues;
    this.selectedId = selectedId;
    this.#nextId = next;
    this.#trackIds = handles;
  }

  #edited() {
    this.storage?.save(this);
    this.onChange();
  }

  #queue(id) {
    return this.queues.find(queue => queue.id === id);
  }

  get tracks() {
    return this.#queue(this.selectedId).tracks;
  }

  get current() {
    return this.#queue(this.playingId)?.tracks[0] ?? null;
  }

  create(name) {
    if (!validQueueName(this.queues, name)) return null;
    const id = this.#nextId++;
    this.queues.push({ id, name: normalizedName(name), tracks: [] });
    this.selectedId = id;
    this.#edited();
    return id;
  }

  select(queueId) {
    if (!this.#queue(queueId)) return false;
    if (queueId === this.selectedId) return true;
    this.selectedId = queueId;
    this.#edited();
    return true;
  }

  rename(queueId, name) {
    const queue = this.#queue(queueId);
    if (!queue || !validQueueName(this.queues, name, queueId)) return false;
    const value = normalizedName(name);
    if (queue.name === value) return true;
    queue.name = value;
    this.#edited();
    return true;
  }

  deleteQueue(queueId) {
    const index = this.queues.findIndex(queue => queue.id === queueId);
    if (index < 0 || this.queues.length === 1 || this.queues[index].tracks.length) return false;
    this.queues.splice(index, 1);
    if (this.selectedId === queueId) {
      this.selectedId = this.queues[Math.min(index, this.queues.length - 1)].id;
    }
    this.#edited();
    return true;
  }

  add(tracks, queueId = this.selectedId) {
    const queue = this.#queue(queueId);
    let added = false;
    for (const track of tracks) {
      if (this.#trackIds.has(track.id)) continue;
      if (!queue) {
        // The user deleted the target while the native file picker was open.
        this.#release(track.id);
        continue;
      }
      this.#trackIds.add(track.id);
      queue.tracks.push(track);
      added = true;
    }
    if (added) this.#edited();
    return added;
  }

  #release(id) {
    this.#trackIds.delete(id);
    const release = () => this.invoke("remove_track", { id });
    (this.storage ? this.storage.flush().then(release) : release()).catch(console.error);
  }

  #editableIndex(queue, id) {
    if (!queue) return -1;
    const index = queue.tracks.findIndex(track => track.id === id);
    return index === 0 && queue.id === this.playingId ? -1 : index;
  }

  remove(id, queueId = this.selectedId) {
    const queue = this.#queue(queueId);
    const index = this.#editableIndex(queue, id);
    if (index < 0) return false;
    queue.tracks.splice(index, 1);
    this.#release(id);
    this.#edited();
    return true;
  }

  move(id, destIndex, queueId = this.selectedId) {
    const queue = this.#queue(queueId);
    const index = this.#editableIndex(queue, id);
    const first = queueId === this.playingId ? 1 : 0;
    if (index < 0 || !Number.isInteger(destIndex) || destIndex < first || destIndex >= queue.tracks.length) return false;
    if (index === destIndex) return true;
    const [track] = queue.tracks.splice(index, 1);
    queue.tracks.splice(destIndex, 0, track);
    this.#edited();
    return true;
  }

  transfer(id, destinationQueueId, queueId = this.selectedId) {
    const queue = this.#queue(queueId);
    const destination = this.#queue(destinationQueueId);
    const index = this.#editableIndex(queue, id);
    if (index < 0 || !destination || destination === queue) return false;
    const [track] = queue.tracks.splice(index, 1);
    destination.tracks.push(track);
    this.#edited();
    return true;
  }

  play(id, queueId = this.selectedId) {
    const queue = this.#queue(queueId);
    if (!queue?.tracks.length) return;
    const index = queue.tracks.findIndex(track => !track.missing && (id === undefined || track.id === id));
    if (index < 0) return;
    if (index > 0) {
      const [selected] = queue.tracks.splice(index, 1);
      queue.tracks.unshift(selected);
      this.storage?.save(this);
    }
    this.failedTrack = null;
    this.playingId = queueId;
    ++this.runId;
    return this.#startCurrent();
  }

  #startCurrent() {
    const track = this.current;
    const generation = ++this.generation;
    this.status = "clipLoading";
    this.paused = this.adjusting = false;
    this.positionMs = 0;
    this.durationMs = track.durationMs || 0;

    // Keep commands ordered even when the user switches faster than an IPC round trip.
    this.commands = this.commands.then(async () => {
      if (generation !== this.generation) return;
      try {
        await this.invoke("play_clip", { id: track.id, generation });
      } catch (error) {
        if (generation !== this.generation) return;
        // A rejected command can mean the output is unavailable. Leave the queue intact.
        console.error(error);
        this.failedTrack = track;
        this.stop();
      }
    });
    this.onChange();
    return this.commands;
  }

  progress(event) {
    if (!this.isCurrent(event) || !Number.isSafeInteger(event.positionMs) || event.positionMs < 0) return false;
    if (Number.isSafeInteger(event.durationMs) && event.durationMs > 0) {
      this.durationMs = this.current.durationMs = event.durationMs;
    }
    this.positionMs = this.durationMs ? Math.min(event.positionMs, this.durationMs) : event.positionMs;
    return true;
  }

  setPaused(paused) {
    if (!this.current || this.adjusting || typeof paused !== "boolean" || paused === this.paused) return;
    const generation = this.generation;
    const id = this.current.id;
    this.adjusting = true;
    // A finish event can race a pause request. Never start the next file after
    // the user has asked for silence, even before the native acknowledgement.
    if (paused) this.paused = true;
    this.commands = this.commands.then(async () => {
      if (generation !== this.generation) return;
      let issue;
      try {
        await this.invoke("pause_clip", { id, generation, paused });
        if (generation === this.generation) this.paused = paused;
      } catch (error) {
        console.error(error);
        if (generation === this.generation) this.paused = !paused;
        issue = "controlError";
      }
      if (generation === this.generation) {
        this.adjusting = false;
        this.onChange(issue);
      }
    });
    this.onChange();
    return this.commands;
  }

  seek(positionMs) {
    if (!this.current || this.adjusting || !this.durationMs || !Number.isSafeInteger(positionMs)
      || positionMs < 0 || (this.status === "clipLoading" && !this.paused)) return;
    const track = this.current;
    const generation = this.generation;
    const nextGeneration = ++this.generation;
    positionMs = Math.min(positionMs, this.durationMs - 1);
    this.positionMs = positionMs;
    this.adjusting = true;
    this.commands = this.commands.then(async () => {
      if (this.generation !== nextGeneration) return;
      try {
        await this.invoke("seek_clip", { id: track.id, generation, nextGeneration, positionMs, paused: this.paused });
        if (this.generation === nextGeneration) {
          this.adjusting = false;
          this.onChange();
        }
      } catch (error) {
        if (this.generation !== nextGeneration) return;
        console.error(error);
        // A late completion of the old generation may already have been discarded.
        // Leave the selected file in the queue, ready for an explicit restart.
        this.failedTrack = track;
        this.stop();
      }
    });
    this.onChange();
    return this.commands;
  }

  #clearPlayback() {
    ++this.generation;
    this.playingId = null;
    this.status = "";
    this.paused = this.adjusting = false;
    this.positionMs = this.durationMs = 0;
  }

  stop() {
    if (!this.status) return this.commands;
    this.#clearPlayback();
    this.commands = this.commands.then(() => this.invoke("stop_clip")).catch(console.error);
    this.onChange();
    return this.commands;
  }

  isCurrent(event) {
    // A replay of the same file has a new generation. A late event must not skip it.
    return this.playingId !== null && event?.generation === this.generation && event.id === this.current.id;
  }

  started(event) {
    if (!this.isCurrent(event) || this.status === "clipPlaying") return;
    this.status = "clipPlaying";
    this.onChange();
  }

  ended(event, allowNext = true) {
    if (!this.isCurrent(event)) return;
    if (event.missing) this.current.missing = true;
    if (this.paused) {
      if (event.failed) this.failedTrack = this.current;
      return this.stop();
    }
    const { tracks } = this.#queue(this.playingId);
    const finished = tracks[0];
    // Keep references to files on a disconnected drive for the next launch.
    if (!finished.missing) {
      tracks.shift();
      this.#release(finished.id);
    }
    if (event.failed) this.failedTrack = finished;
    const next = tracks.findIndex(track => !track.missing);
    if (next > 0) tracks.unshift(tracks.splice(next, 1)[0]);
    if (next >= 0 && allowNext) {
      this.storage?.save(this);
      return this.#startCurrent();
    }
    this.#clearPlayback();
    this.#edited();
  }
}
