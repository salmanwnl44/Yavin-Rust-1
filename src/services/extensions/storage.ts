/**
 * Extension storage (IDE-07): one record per extension and scope.
 *
 *   global     yavin.extensions.global:<extensionId>                       {version: 1, values}
 *   workspace  yavin.extensions.workspace:<WorkspaceId>:<extensionId>      same shape
 *
 * **Where the record is.** In Yavin it is native (FEXT-7.1): `extension_state.rs` keeps one
 * locked, shared document per extension and scope, and a change is a merge against what is on
 * disk at the moment of the write. Every Yavin window is its own process sharing one WebView2
 * profile, so `localStorage` was shared between them with no lock: a window read the record,
 * changed one key and wrote the whole thing back, and two windows with the same extension
 * active overwrote each other -- whichever wrote last won, silently. `localStorage` remains the
 * backend in a browser (the dev server and the tests), where there is only one window.
 *
 * The rules are IDE-03's, for its settings records: an unreadable record is copied to
 * `<key>.corrupt` before anything is written over it and starts empty; a record from a newer
 * Yavin is read but never written over (updates are refused); values must be JSON and the
 * record is bounded. It is not a settings system -- settings stay in the SettingsRegistry --
 * only an extension's own state, which the extension alone can reach through its context.
 */
import type { WorkspaceId } from "../terminalProtocol.ts";
import type { Memento as ExtensionMemento } from "./api.ts";
import { ExtensionError } from "./errors.ts";

export const STORAGE_VERSION = 1;
/** The most one extension may keep in one scope, as JSON. */
export const STORAGE_LIMIT = 64 * 1024;

/** Which record: the installation's, or one workspace's. */
export type StorageScope = { kind: "global" } | { kind: "workspace"; workspace: WorkspaceId };

/**
 * Where the records are kept, when it is not this window's `localStorage`.
 *
 * `update` is given only the keys that changed -- `undefined` removes one -- and answers the
 * record as it stands afterwards, so the window caches what was written rather than what it
 * meant to write. `readOnly` is a record a newer Yavin wrote.
 */
export interface ExtensionStateBackend {
  read(scope: StorageScope, extensionId: string): Promise<Record<string, unknown>>;
  update(
    scope: StorageScope,
    extensionId: string,
    changes: Record<string, unknown>,
  ): Promise<Record<string, unknown>>;
  removeAll(extensionId: string): Promise<number>;
}

export const globalStorageKey = (extensionId: string) => `yavin.extensions.global:${extensionId}`;
export const workspaceStorageKey = (workspace: WorkspaceId, extensionId: string) =>
  `yavin.extensions.workspace:${workspace}:${extensionId}`;

function defaultStorage(): Storage | null {
  try {
    return globalThis.localStorage ?? null;
  } catch {
    return null;
  }
}

/** A JSON value, or `undefined` when `value` is not one (a function, a cycle, a symbol...). */
function asJson(value: unknown): unknown {
  try {
    const text = JSON.stringify(value);
    return text === undefined ? undefined : JSON.parse(text);
  } catch {
    return undefined;
  }
}

/** A memento plus the one thing the window needs of it: reading the record again. */
export interface StoredMemento extends ExtensionMemento {
  /**
   * Reads the record from where it is kept. Awaited before the state is handed to the host, so
   * what an extension is activated with is what is stored now -- including what another window
   * stored while this one was open.
   */
  refresh(): Promise<void>;
}

export function createExtensionStorage(
  storage: Storage | null = defaultStorage(),
  report: (extensionId: string, message: string) => void = () => {},
  backend: ExtensionStateBackend | null = null,
) {
  const open = (extensionId: string, key: string, scope: StorageScope): StoredMemento => {
    let values = new Map<string, unknown>();
    let frozen = false;
    /** The record's text as this window last read or wrote it, to notice another window's write. */
    let known: string | null = null;
    /**
     * Takes the record as it stands. Every window of the same user shares these records, so the
     * values are read again whenever the text changed: neither window shows state the other has
     * replaced, and a write starts from the other's keys instead of dropping them.
     */
    const sync = () => {
      const raw = (() => {
        try {
          return storage?.getItem(key) ?? null;
        } catch {
          return null;
        }
      })();
      if (raw === known) return;
      known = raw;
      values = new Map();
      frozen = false;
      if (raw === null) return;
      let parsed: { version?: unknown; values?: unknown } | null = null;
      try {
        parsed = JSON.parse(raw);
      } catch {
        parsed = null;
      }
      if (
        !parsed ||
        typeof parsed !== "object" ||
        typeof parsed.version !== "number" ||
        !parsed.values ||
        typeof parsed.values !== "object" ||
        Array.isArray(parsed.values)
      ) {
        try {
          storage?.setItem(`${key}.corrupt`, raw);
        } catch {
          /* Kept where it is, then: it is not written over below until something is stored. */
        }
        report(
          extensionId,
          `Its stored state could not be read; it starts empty (kept as ${key}.corrupt).`,
        );
      } else {
        values = new Map(Object.entries(parsed.values as Record<string, unknown>));
        if (parsed.version > STORAGE_VERSION) {
          frozen = true;
          report(extensionId, "Its stored state is from a newer Yavin: it is read, not changed.");
        }
      }
    };
    sync();
    /** Null when the record was stored; else why it was not, for the extension to be told. */
    const write = (): "limit" | "refused" | null => {
      const text = JSON.stringify({ version: STORAGE_VERSION, values: Object.fromEntries(values) });
      if (text.length > STORAGE_LIMIT) return "limit";
      try {
        storage?.setItem(key, text);
      } catch {
        // Storage full or blocked: nothing was stored, and saying otherwise would lose the
        // value at the next restart.
        return "refused";
      }
      known = text;
      return null;
    };
    /** Takes a record the backend answered with as this window's copy. */
    const take = (record: Record<string, unknown>) => {
      values = new Map(Object.entries(record));
      frozen = false;
    };
    return {
      async refresh() {
        if (!backend) {
          sync();
          return;
        }
        try {
          take(await backend.read(scope, extensionId));
        } catch (error) {
          // Its state could not be read now. The window keeps what it last read rather than
          // telling the extension its state is empty, which it would then write over.
          report(extensionId, `Its stored state could not be read: ${(error as Error).message}`);
        }
      },
      get: <T>(name: string) => {
        if (!backend) sync();
        return values.get(name) as T | undefined;
      },
      keys: () => {
        if (!backend) sync();
        return [...values.keys()];
      },
      async update(name, value) {
        if (!backend) sync();
        if (frozen)
          throw new ExtensionError(
            "StorageReadOnly",
            extensionId,
            "This state was written by a newer Yavin and is not changed.",
          );
        if (typeof name !== "string" || !name || name.length > 200)
          throw new ExtensionError(
            "StorageLimit",
            extensionId,
            "A key is a string of 1-200 characters.",
          );
        const json = value === undefined ? undefined : asJson(value);
        if (value !== undefined && json === undefined)
          throw new ExtensionError("StorageLimit", extensionId, `"${name}" is not a JSON value.`);
        if (backend) {
          // One key, merged under the lock against what is on disk: a key another window
          // stored meanwhile is still there afterwards, and this window's copy becomes the
          // record as written rather than the record as it hoped.
          try {
            take(await backend.update(scope, extensionId, { [name]: json }));
          } catch (error) {
            throw new ExtensionError(
              "StorageLimit",
              extensionId,
              (error as Error).message || `"${name}" could not be stored.`,
            );
          }
          return;
        }
        const previous = values.has(name) ? { value: values.get(name) } : null;
        if (value === undefined) values.delete(name);
        else values.set(name, json);
        const refused = write();
        if (refused) {
          if (previous) values.set(name, previous.value);
          else values.delete(name);
          throw new ExtensionError(
            "StorageLimit",
            extensionId,
            refused === "limit"
              ? `Storing "${name}" would exceed ${STORAGE_LIMIT / 1024} KiB for this extension.`
              : `"${name}" could not be stored: this window's storage is full or blocked.`,
          );
        }
      },
    };
  };

  const opened = new Map<string, StoredMemento>();
  const memento = (extensionId: string, key: string, scope: StorageScope) => {
    let found = opened.get(key);
    if (!found) opened.set(key, (found = open(extensionId, key, scope)));
    return found;
  };
  return {
    global: (extensionId: string) =>
      memento(extensionId, globalStorageKey(extensionId), { kind: "global" }),
    workspace: (workspace: WorkspaceId, extensionId: string) =>
      memento(extensionId, workspaceStorageKey(workspace, extensionId), {
        kind: "workspace",
        workspace,
      }),
    /**
     * Removes everything an extension stored -- its global state and its state in every
     * workspace (and any `.corrupt` copies). Only on uninstall, and only when the user asks
     * (IDE-09). Returns how many records went.
     */
    async removeAll(extensionId: string): Promise<number> {
      if (backend) return backend.removeAll(extensionId);
      if (!storage) return 0;
      const global = globalStorageKey(extensionId);
      const workspacePrefix = "yavin.extensions.workspace:";
      const doomed: string[] = [];
      try {
        for (let i = 0; i < storage.length; i++) {
          const key = storage.key(i);
          if (!key) continue;
          const base = key.endsWith(".corrupt") ? key.slice(0, -".corrupt".length) : key;
          if (
            base === global ||
            (base.startsWith(workspacePrefix) && base.endsWith(`:${extensionId}`))
          )
            doomed.push(key);
        }
        for (const key of doomed) storage.removeItem(key);
      } catch {
        return 0;
      }
      for (const key of [...opened.keys()])
        if (key === global || (key.startsWith(workspacePrefix) && key.endsWith(`:${extensionId}`)))
          opened.delete(key);
      return doomed.length;
    },
  };
}

export type ExtensionStorage = ReturnType<typeof createExtensionStorage>;

/**
 * The native store (FEXT-7.1): one locked document per extension and scope, shared by every
 * Yavin window on the machine. `changes` carries `null` for a key to remove, because `undefined`
 * does not survive JSON and a key missing from the object means "leave it alone".
 */
export function nativeStateBackend(
  call: typeof import("../native.ts").native,
): ExtensionStateBackend {
  const where = (scope: StorageScope) => ({
    scope: scope.kind,
    workspace: scope.kind === "workspace" ? scope.workspace : null,
  });
  // What comes back is checked, not trusted: a command that answered with something else -- an
  // older native side, a bridge that does not know this command -- must not be read as "the
  // record is empty", which the window would then hold and write over what is really there.
  const valuesOf = (record: unknown): Record<string, unknown> => {
    const values = (record as { values?: unknown } | null)?.values;
    if (!values || typeof values !== "object" || Array.isArray(values))
      throw new Error("Its stored state came back in a shape this Yavin does not understand.");
    return values as Record<string, unknown>;
  };
  return {
    async read(scope, extensionId) {
      return valuesOf(await call("extension_state_read", { ...where(scope), id: extensionId }));
    },
    async update(scope, extensionId, changes) {
      return valuesOf(
        await call("extension_state_update", {
          ...where(scope),
          id: extensionId,
          changes: Object.fromEntries(
            Object.entries(changes).map(([key, value]) => [
              key,
              value === undefined ? null : value,
            ]),
          ),
        }),
      );
    },
    removeAll: (extensionId) => call("extension_state_remove_all", { id: extensionId }),
  };
}
