/**
 * A stand-in for the native terminal runtime, for tests: per generation, the service's
 * lifecycle channel and each view's output channel, a view attaching later replayed what the
 * generation produced, opens that can be held, closes and kills that end and release.
 */
import type { TerminalNative } from "./terminalService.ts";

type Receive = (message: unknown) => void;

/**
 * The native side as the contract describes it: per generation, a lifecycle channel (the
 * service) and output channels (views), each new view replayed what the generation produced.
 */
export class FakeNative implements TerminalNative {
  calls: { command: string; args: unknown }[] = [];
  failOpen: string | null = null;
  /**
   * When set, `resize` rejects with it -- a native resize that failed (TERM-7.2).
   *
   * The call is still recorded, so a test can see the attempt as well as the failure, which is
   * what distinguishes "not retried" from "retried and failed again".
   */
  failResize: string | null = null;
  /** When set, opens wait until `release()`. */
  hold = false;
  private held: (() => void)[] = [];
  /**
   * When set, what views (output channels) are sent waits until `flushViews()`, while the
   * lifecycle channel is sent at once -- as natively, where the lifecycle subscriber is never
   * held back by output and each channel is its own transport (`terminal_stream.rs`). Off by
   * default: views are sent in step with the lifecycle.
   */
  lagViews = false;
  private lagged: { receive: Receive; message: unknown }[] = [];
  sessions = new Map<
    string,
    {
      lifecycle: Receive;
      views: Map<string, Receive>;
      replay: unknown[];
      seq: number;
      ended: boolean;
      released: boolean;
    }
  >();

  channel(receive: Receive) {
    return { receive };
  }
  release() {
    for (const go of this.held.splice(0)) go();
  }
  /** Sends the views what `lagViews` held back, in order. */
  flushViews() {
    for (const { receive, message } of this.lagged.splice(0)) receive(message);
  }
  private toView(receive: Receive, message: unknown) {
    if (this.lagViews) this.lagged.push({ receive, message });
    else receive(message);
  }
  private key(sessionId: string, generation: number) {
    return `${sessionId}:${generation}`;
  }
  async open(args: { request: { sessionId: string; generation: number }; events: unknown }) {
    this.calls.push({ command: "open", args: args.request });
    if (this.hold) await new Promise<void>((resolve) => this.held.push(resolve));
    if (this.failOpen) throw this.failOpen;
    const { sessionId, generation } = args.request;
    const lifecycle = (args.events as { receive: Receive }).receive;
    this.sessions.set(this.key(sessionId, generation), {
      lifecycle,
      views: new Map(),
      replay: [],
      seq: 0,
      ended: false,
      released: false,
    });
    this.lifecycle(sessionId, generation, { kind: "state", state: "Running", pid: 42 });
    return { sessionId, generation, state: "Running", pid: 42 };
  }
  async subscribe(args: {
    request: { subscriptionId: string; sessionId: string; generation: number };
    events: unknown;
  }) {
    this.calls.push({ command: "subscribe", args: args.request });
    const session = this.sessions.get(this.key(args.request.sessionId, args.request.generation));
    if (!session || session.released) throw "InvalidSession: That terminal is no longer running.";
    const receive = (args.events as { receive: Receive }).receive;
    for (const message of session.replay) this.toView(receive, message);
    if (!session.ended) session.views.set(args.request.subscriptionId, receive);
  }
  async unsubscribe(request: unknown) {
    this.calls.push({ command: "unsubscribe", args: request });
    const { subscriptionId } = request as { subscriptionId: string };
    for (const session of this.sessions.values()) session.views.delete(subscriptionId);
  }
  async ack(request: unknown) {
    this.calls.push({ command: "ack", args: request });
  }
  /**
   * Accepts a piece only when its sequence is the next one for that generation (TERM-4.1).
   *
   * The native session keeps this count and refuses anything else, so a fake that took any
   * sequence -- or none -- would let a frontend that numbered its pieces wrongly pass every
   * test and then reorder a paste against the real thing.
   *
   * The call is recorded either way, so a test can see the attempt as well as its answer.
   */
  async write(request: unknown) {
    this.calls.push({ command: "write", args: request });
    // A native call that never answers: the IPC went out and nothing came back. Modelled
    // because it is the one case where a caller cannot be freed by anything the drain loop
    // does -- the loop is awaiting this very promise.
    if (this.hangWrites) await new Promise<void>((go) => this.hungWrites.push(go));
    const { sessionId, generation, sequence } = request as {
      sessionId: string;
      generation: number;
      sequence: number;
    };
    const key = `${sessionId}:${generation}`;
    const next = this.inputSequences.get(key) ?? 0;
    if (sequence !== next)
      throw `ProtocolError: That terminal expects input piece ${next} next, not ${sequence}.`;
    if (this.refuseWritesFrom !== null && sequence >= this.refuseWritesFrom)
      throw "WriteFailed: The shell has stopped taking input.";
    if (this.inputCapacity !== null && this.queued.length >= this.inputCapacity)
      throw "WriteQueueFull: The shell is not reading its input. Try again when it is.";
    this.inputSequences.set(key, next + 1);
    if (this.inputCapacity !== null) {
      const piece = (request as { data: string }).data;
      this.queued.push(piece);
      this.delivered.push(piece);
    }
  }

  /**
   * When set, pieces from this sequence on are refused -- a shell that stopped taking input.
   *
   * The count does not advance for a refused piece, because the native side does not advance
   * either: nothing was queued, so the same piece is still what comes next.
   */
  refuseWritesFrom: number | null = null;

  /** When set, every `write` is recorded and then waits until `releaseWrites()`. */
  hangWrites = false;
  private hungWrites: (() => void)[] = [];

  /** Lets every held `write` carry on, as a late IPC answer would. */
  releaseWrites() {
    this.hangWrites = false;
    for (const go of this.hungWrites.splice(0)) go();
  }

  /**
   * When set, the input queue holds this many pieces and a further one is refused with
   * `WriteQueueFull` (TERM-4.2) -- the native `INPUT_QUEUE`, small enough for a test.
   *
   * The sequence check still runs first, as it does natively: the count advances only for a
   * piece that was *queued*, so a refused piece leaves the same one next. A fake that advanced
   * on a refusal would make the caller's retry look out of order and hide the bug this models.
   */
  inputCapacity: number | null = null;
  /** What is in the queue now, waiting for the shell to read it. */
  private queued: string[] = [];
  /**
   * Every piece the queue ever took, in the order it took them -- never emptied by a drain.
   *
   * Separate from `queued` on purpose: a test that asserted against the buffer would be
   * asserting about what has *not* been read yet, so draining would make pieces it had already
   * accepted disappear and a dropped piece would be indistinguishable from a read one.
   */
  private delivered: string[] = [];

  /** The shell reads `count` pieces, as a real one does when it gets round to it. */
  drainInput(count = 1) {
    return this.queued.splice(0, count);
  }

  /** Everything the shell has been handed, in order, whether or not it has read it yet. */
  readInput() {
    return this.delivered.join("");
  }

  /** How many pieces a generation actually took. */
  accepted(sessionId: string, generation: number) {
    return this.inputSequences.get(`${sessionId}:${generation}`) ?? 0;
  }

  /** The next input sequence each `sessionId:generation` will accept. */
  private inputSequences = new Map<string, number>();
  async resize(request: unknown) {
    this.calls.push({ command: "resize", args: request });
    if (this.failResize) throw this.failResize;
  }
  async close(request: { sessionId: string; generation: number }) {
    this.calls.push({ command: "close", args: request });
    this.end(request.sessionId, request.generation, 0, true);
  }
  async kill(request: { sessionId: string; generation: number }) {
    this.calls.push({ command: "kill", args: request });
    this.end(request.sessionId, request.generation, 1, true);
  }
  async closeAll() {
    this.calls.push({ command: "closeAll", args: null });
  }

  /** What the shell does. */
  lifecycle(sessionId: string, generation: number, fields: Record<string, unknown>) {
    const session = this.sessions.get(this.key(sessionId, generation));
    const message = { sessionId, generation, ...fields };
    session?.replay.push(message);
    session?.lifecycle(message);
    for (const view of session?.views.values() ?? []) this.toView(view, message);
  }
  /** A shell-integration signal (TERMINAL-05A): delivered live, never replayed, as natively. */
  shell(sessionId: string, generation: number, fields: Record<string, unknown>) {
    const session = this.sessions.get(this.key(sessionId, generation));
    const message = { kind: "shell", sessionId, generation, ...fields };
    session?.lifecycle(message);
    for (const view of session?.views.values() ?? []) view(message);
  }
  /**
   * The stream detaching one view, as `terminal_stream.rs` does when a view stops taking
   * output or falls too far behind: that view alone is told, its subscription is gone, and
   * the session goes on running (TERM-1).
   */
  detach(sessionId: string, generation: number, subscriptionId: string) {
    const session = this.sessions.get(this.key(sessionId, generation));
    const view = session?.views.get(subscriptionId);
    if (!session || !view) return false;
    session.views.delete(subscriptionId);
    this.toView(view, {
      kind: "detached",
      sessionId,
      generation,
      error: {
        code: "SubscriberFailed",
        message: "This view stopped taking the terminal's output and was detached.",
      },
      lastSeq: session.seq ? session.seq - 1 : null,
    });
    return true;
  }
  output(sessionId: string, generation: number, text: string) {
    const session = this.sessions.get(this.key(sessionId, generation))!;
    const message = {
      kind: "output",
      sessionId,
      generation,
      seq: session.seq++,
      bytes: Buffer.from(text, "utf8").toString("base64"),
    };
    session.replay.push(message);
    for (const view of session.views.values()) this.toView(view, message);
    return message;
  }
  end(sessionId: string, generation: number, exitCode: number, release = false) {
    const session = this.sessions.get(this.key(sessionId, generation));
    if (!session) return;
    if (!session.ended) {
      this.lifecycle(sessionId, generation, { kind: "state", state: "Exiting" });
      this.lifecycle(sessionId, generation, {
        kind: "exit",
        exitCode,
        lastSeq: session.seq ? session.seq - 1 : null,
      });
      session.ended = true;
      session.views.clear();
    }
    if (release) session.released = true;
  }
  count(command: string) {
    return this.calls.filter((call) => call.command === command).length;
  }
}
