/**
 * How Yavin reaches an extension host process (IDE-08): through the native side
 * (`src-tauri/src/extension_host.rs`), which starts it -- trust-gated -- and passes protocol
 * messages, filling in a `load`'s code itself. Messages arrive as `ext-host-message` events and
 * the end as `ext-host-exit`, routed by session number (never reused). Extension code never sees
 * this: it is Yavin's side of the boundary. The native side also checks every request an
 * extension makes (EXT-07): one it refuses never arrives as a message, only as
 * `ext-host-denied`, saying which extension, method and capability.
 */
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { native, type NativeHostResources } from "../native.ts";

export interface HostChannel {
  send(text: string): Promise<void>;
  onMessage(listener: (text: string) => void): () => void;
  /** The process ended; `crashed` when Yavin did not stop it. */
  onExit(listener: (end: { reason: string; crashed: boolean }) => void): () => void;
  /** A line the process wrote to its stderr (bounded natively; EXT-05). */
  onLog?(listener: (line: string) => void): () => void;
  /** A request of an extension the native side refused (EXT-07); the extension was answered. */
  onDenied?(listener: (denied: HostDenial) => void): () => void;
  stop(): Promise<void>;
}

/** A refused request (EXT-07): never what it carried. */
export interface HostDenial {
  extensionId: string;
  method: string;
  capability: string | null;
  code: string;
  message: string;
}

export interface HostTransport {
  start(): Promise<HostChannel>;
}

type Payload = { session: number };
const routes = {
  messages: new Map<number, (payload: { session: number; message: string }) => void>(),
  exits: new Map<
    number,
    (payload: { session: number; code: number | null; error: string | null }) => void
  >(),
  logs: new Map<number, (line: string) => void>(),
  denials: new Map<number, (denied: HostDenial) => void>(),
};
type Item =
  | { kind: "message"; message: string }
  | { kind: "exit"; code: number | null; error: string | null }
  | { kind: "log"; line: string }
  | { kind: "denied"; denied: HostDenial };
/**
 * Events that arrived for a session this page has not started yet.
 *
 * It happens: the native side sends a host's events to the window that owns it, and a host an
 * earlier page left running can speak before `start()` has been told which session it is. Kept
 * with the time they arrived so that events for a session nothing ever starts do not stay for
 * the life of the page (FEXT-1.2).
 */
const early = new Map<number, { at: number; items: Item[] }>();
/** The highest session this page has started: anything at or below it has been and gone. */
let started = 0;
/** How long an event waits for a session that has not been started. */
const EARLY_GRACE_MS = 30_000;
let listening: Promise<void> | null = null;

/** Test seam: the clock `early`'s grace window is measured against. */
export const transportClock = { now: () => Date.now() };

function deliver(session: number, item: Item) {
  if (item.kind === "denied") {
    const route = routes.denials.get(session);
    if (route) return route(item.denied);
  } else if (item.kind === "log") {
    const route = routes.logs.get(session);
    if (route) return route(item.line);
  } else if (item.kind === "message") {
    const route = routes.messages.get(session);
    if (route) return route({ session, message: item.message });
  } else {
    const route = routes.exits.get(session);
    if (route) return route({ session, code: item.code, error: item.error });
  }
  // No route, so the session is either not started yet or already over. A session at or below
  // the highest one started has been started: its routes were taken down when it ended, and
  // keeping its events would be keeping them for a start that is never coming (FEXT-1.2).
  if (session <= started) return;
  const now = transportClock.now();
  for (const [other, waiting] of early) if (now - waiting.at > EARLY_GRACE_MS) early.delete(other);
  const waiting = early.get(session) ?? { at: now, items: [] };
  if (waiting.items.length < 1000) waiting.items.push(item);
  early.set(session, waiting);
}

/**
 * The host events of this window's own hosts (EXT-11): the native side sends each host's events
 * to the window that owns it alone, so this listens as this window, not to every window's.
 */
const ensureListening = () => {
  if (listening) return listening;
  const window = getCurrentWebviewWindow();
  const listen: typeof window.listen = (event, handler) => window.listen(event, handler);
  return (listening = Promise.all([
    listen<Payload & { message: string }>("ext-host-message", (event) =>
      deliver(event.payload.session, { kind: "message", message: event.payload.message }),
    ),
    listen<Payload & { line: string }>("ext-host-log", (event) =>
      deliver(event.payload.session, { kind: "log", line: event.payload.line }),
    ),
    listen<Payload & HostDenial>("ext-host-denied", (event) => {
      const { session, ...denied } = event.payload;
      deliver(session, { kind: "denied", denied });
    }),
    listen<Payload & { code: number | null; error: string | null }>("ext-host-exit", (event) =>
      deliver(event.payload.session, {
        kind: "exit",
        code: event.payload.code,
        error: event.payload.error,
      }),
    ),
  ]).then(() => undefined));
};

/** Hosts an earlier page left running are ended, once, before this page starts its first. */
let leftoversStopped: Promise<void> | null = null;
const stopLeftovers = () =>
  (leftoversStopped ??= native("ext_host_stop_all", {}).then(
    () => undefined,
    () => undefined,
  ));

/**
 * The channel for a session that has been started: its routes, and the listeners they fan out to.
 *
 * Separate from `start()` because the two have nothing to do with each other -- one talks to the
 * native side, this one routes events -- and because the holding below is the part worth testing
 * on its own, without a Tauri window to start a real host in.
 *
 * **Events are held until someone is listening for them (FEXT-1.2).** A route used to fan out to
 * its listener set the moment it was installed, and `start()` installs the routes before it
 * returns the channel -- so every event that arrived before the caller had attached its handlers
 * went to an empty set and was gone. The exit route was worse: it deleted all four routes as it
 * fired, so a host that died during `start()` reached no `onExit` listener and none could ever be
 * reached afterwards. Yavin was left holding a channel to a process that had already gone, and
 * nothing told the manager to make another.
 */
export function openChannel(
  session: number,
  io: { send(message: string): Promise<void>; stop(): Promise<void> },
): HostChannel {
  started = Math.max(started, session);
  let stopping = false;
  let ended = false;
  const messageListeners = new Set<(text: string) => void>();
  const exitListeners = new Set<(end: { reason: string; crashed: boolean }) => void>();
  const logListeners = new Set<(line: string) => void>();
  const deniedListeners = new Set<(denied: HostDenial) => void>();
  /** Events that arrived before anything was listening for their kind. */
  const held: Item[] = [];

  /** The routes come down once the exit has been handed to somebody, and not before. */
  const forget = () => {
    routes.messages.delete(session);
    routes.exits.delete(session);
    routes.logs.delete(session);
    routes.denials.delete(session);
    early.delete(session);
  };

  const handle = (item: Item) => {
    if (item.kind === "exit") ended = true;
    const listeners =
      item.kind === "log"
        ? logListeners
        : item.kind === "denied"
          ? deniedListeners
          : item.kind === "message"
            ? messageListeners
            : exitListeners;
    if (listeners.size === 0) {
      held.push(item);
      return;
    }
    if (item.kind === "log") for (const listener of logListeners) listener(item.line);
    else if (item.kind === "denied") for (const listener of deniedListeners) listener(item.denied);
    else if (item.kind === "message")
      for (const listener of messageListeners) listener(item.message);
    else {
      const reason =
        item.error ??
        (item.code === 0
          ? "The extension host ended."
          : `The extension host exited with code ${item.code}.`);
      forget();
      for (const listener of exitListeners) listener({ reason, crashed: !stopping });
    }
  };

  /** What was held of one kind, in the order it arrived, now that someone is listening. */
  const flush = (kind: Item["kind"]) => {
    const mine: Item[] = [];
    for (let at = held.length - 1; at >= 0; at--)
      if (held[at]!.kind === kind) mine.unshift(...held.splice(at, 1));
    for (const item of mine) handle(item);
  };

  routes.logs.set(session, (line) => handle({ kind: "log", line }));
  routes.denials.set(session, (denied) => handle({ kind: "denied", denied }));
  routes.messages.set(session, (payload) => handle({ kind: "message", message: payload.message }));
  routes.exits.set(session, (payload) =>
    handle({ kind: "exit", code: payload.code, error: payload.error }),
  );
  // Anything that arrived for this session before it was known to be ours.
  for (const item of early.get(session)?.items.splice(0) ?? []) handle(item);
  early.delete(session);

  return {
    send: (message) => io.send(message),
    onMessage(listener) {
      messageListeners.add(listener);
      flush("message");
      return () => messageListeners.delete(listener);
    },
    onExit(listener) {
      exitListeners.add(listener);
      flush("exit");
      return () => exitListeners.delete(listener);
    },
    onLog(listener) {
      logListeners.add(listener);
      flush("log");
      return () => logListeners.delete(listener);
    },
    onDenied(listener) {
      deniedListeners.add(listener);
      flush("denied");
      return () => deniedListeners.delete(listener);
    },
    async stop() {
      stopping = true;
      if (!ended) await io.stop();
    },
  };
}

/** Test seam: an event as the native side would send it, routed as `ensureListening` routes it. */
export const deliverForTests = deliver;

/** `resources`: what each host is started with (the user's settings, EXT-10). */
export function createNativeHostTransport(resources?: () => NativeHostResources): HostTransport {
  return {
    async start() {
      await Promise.all([ensureListening(), stopLeftovers()]);
      const session = await native("ext_host_start", { resources: resources?.() });
      return openChannel(session, {
        send: (message) => native("ext_host_send", { session, message }),
        stop: () =>
          native("ext_host_stop", { session }).then(
            () => undefined,
            () => undefined,
          ),
      });
    },
  };
}
