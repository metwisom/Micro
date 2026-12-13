// The native store owns file paths. Keep at most one disk write in flight and
// one newer snapshot. A released handle must survive until its last write finishes.
export class QueueStorage {
  #pending = null;
  #writing = null;
  #loaded = false;
  #unsaved = false;
  issue = "";

  constructor(invoke, notify) {
    this.invoke = invoke;
    this.notify = notify;
  }

  async load(queue) {
    try {
      const snapshot = await this.invoke("load_queues");
      if (snapshot) queue.restore(snapshot);
      this.#loaded = true;
    } catch (error) {
      console.error("Music restore failed", error);
      // Do not replace an unreadable file with an empty queue.
      this.issue = "restoreError";
      this.notify();
    }
  }

  save(queue) {
    this.#unsaved = true;
    if (!this.#loaded) return;
    this.#pending = {
      selectedId: queue.selectedId,
      queues: queue.queues.map(({ id, name, tracks }) => ({ id, name, tracks: tracks.map(track => track.id) })),
    };
    if (!this.#writing) this.#writing = this.#drain();
  }

  async #drain() {
    // Defer the first command by a microtask so #writing is already assigned.
    await Promise.resolve();
    try {
      while (this.#pending) {
        const snapshot = this.#pending;
        this.#pending = null;
        const previous = this.issue;
        try {
          await this.invoke("save_queues", { snapshot });
          this.#unsaved = !!this.#pending;
          this.issue = "";
        } catch (error) {
          console.error("Music save failed", error);
          this.issue = "saveError";
        }
        if (previous !== this.issue) this.notify();
      }
    } finally {
      this.#writing = null;
    }
  }

  async flush() {
    while (this.#writing) await this.#writing;
  }

  async flushOnQuit(queue) {
    await this.flush();
    if (!this.#unsaved) return true;
    if (!this.#loaded) return false; // A failed restore must never be overwritten.
    // Retry once with live handles. A failed snapshot can reference removed tracks.
    this.save(queue);
    await this.flush();
    return !this.#unsaved;
  }
}
