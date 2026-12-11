import { useCallback, useEffect, useRef, useState } from "react";
import { native } from "../../../services/native";
import type { DialogRequest } from "../../ui/AppDialog";
import type { ListeningPort, OwningFeature } from "../../../services/native";
import { commandRegistry } from "../../../services/commandRegistry";
import { EmptyView } from "./EmptyView";

/** A localhost URL for a port, which is what "open" means for a service on this machine. */
function addressFor(port: ListeningPort): string {
  return `http://localhost:${port.port}`;
}

/**
 * Yavin's own processes, as the view names them, and the command that ends one (WS-9.2).
 *
 * The feature's own command is offered instead of a kill, because it ends the process *and*
 * everything Yavin keeps about it -- the session, its output, its job object. Terminating the
 * process behind the feature's back would leave Yavin still listing a session that is gone.
 */
const FEATURES: Record<OwningFeature, { what: string; command: string; action: string }> = {
  debugSession: { what: "debug session", command: "debug.stop", action: "Stop Debugging" },
  terminal: { what: "terminal", command: "terminal.kill", action: "Kill Terminal" },
  languageServer: {
    what: "language server",
    command: "lsp.restart",
    action: "Restart Language Servers",
  },
  extensionHost: {
    what: "extension host",
    command: "extensions.reload",
    action: "Reload Extensions",
  },
};

/**
 * Whether the view offers to end this process at all. Yavin itself and what started Yavin are
 * refused by the native guard as well; offering a button that can only fail would be worse
 * than offering none. A process Yavin is running is ended through its own feature instead.
 */
function stoppable(port: ListeningPort): boolean {
  return (
    port.owner !== "system" &&
    port.owner !== "yavin" &&
    port.owner !== "startedYavin" &&
    port.owner !== "yavinFeature"
  );
}

/** The Origin column: the classification the native side sent, in words. */
function originOf(port: ListeningPort): string {
  const feature = port.feature ? FEATURES[port.feature] : null;
  switch (port.owner) {
    case "system":
      return "The operating system";
    case "yavin":
      return "Yavin itself";
    case "startedYavin":
      return "Started Yavin";
    case "yavinFeature":
      return feature ? `Yavin\u2019s ${feature.what}` : "Yavin\u2019s own";
    case "startedByYavin":
      return feature ? `Started in Yavin\u2019s ${feature.what}` : "Started by Yavin";
    default:
      // Everything here was found by looking, not forwarded by the user.
      return "Detected";
  }
}

/**
 * Local network services this machine is listening on.
 *
 * VS Code's Ports view publishes a local service through a dev tunnel, which needs a tunnel
 * host and a GitHub sign-in; Yavin does neither and does not pretend to. What is genuinely
 * useful locally is the detection half VS Code itself uses to decide what to forward: list the
 * ports something is listening on, name the process holding each, and offer to open, copy or
 * stop it.
 */
/** Which scope the Ports view is showing. "global" is the ready machine-wide list; "local" (ports
 * this workspace itself opened) is planned and not implemented yet. */
type PortScope = "local" | "global";

export function PortsView({ onDialog }: { onDialog: (request: DialogRequest) => void }) {
  // Default to Local so the machine-wide ("global") list is not shown directly on open.
  const [scope, setScope] = useState<PortScope>("local");
  const [ports, setPorts] = useState<ListeningPort[] | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [copied, setCopied] = useState(0);

  /** Guards the poll: a listing reads the whole process table and can outlast the interval. */
  const inFlight = useRef(false);
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  const refresh = useCallback(async () => {
    // A listing can take longer than the poll interval; without this the calls overlap and an
    // older result can land after a newer one, flipping the table back to stale data.
    if (inFlight.current) return;
    inFlight.current = true;
    setBusy(true);
    try {
      const found = await native("list_listening_ports");
      if (!mounted.current) return;
      setPorts(found);
      setError("");
    } catch (reason) {
      if (mounted.current) setError(String(reason));
    } finally {
      inFlight.current = false;
      if (mounted.current) setBusy(false);
    }
  }, []);

  useEffect(() => {
    // Only the global (machine-wide) scope enumerates ports. The local scope is a planned
    // placeholder, so there is nothing to poll while it is shown.
    if (scope !== "global") return;
    void refresh();
    // Ports come and go as servers start and stop, so the list refreshes itself. Five seconds
    // matches the Source Control poll and is far cheaper than it. The view is unmounted when
    // another view shows or the panel closes, which is what stops this.
    const timer = setInterval(() => void refresh(), 5000);
    return () => clearInterval(timer);
  }, [refresh, scope]);

  /**
   * Ends the process on a port. `tree` is the second, explicit action: it ends everything the
   * process started as well, which a dev server with worker children needs and nothing else
   * should get by accident (WS-9.2).
   *
   * Two requests rather than one with the flag written into its text (ED-4.3). These are the
   * most destructive questions in the product -- by WS-9.2 the tree action ends processes the
   * user never named -- and they differ in exactly the way that matters: what is still running
   * afterwards. A question whose wording changes underneath it is also one no test can be
   * written against. Both are `danger`, so focus starts on Cancel and a reflexive Enter stops
   * nothing, which is what `window.confirm` could not offer: its default button is OK.
   */
  const stop = (port: ListeningPort, tree = false) => {
    const named = port.process || "the process";
    const request: DialogRequest = tree
      ? {
          title: "Stop the process and its children",
          message:
            `Stop ${named} listening on port ${port.port}, and every process it started? ` +
            "Any unsaved work in them is lost.",
          confirmLabel: "Stop Everything It Started",
          danger: true,
          submit: () => end(port, true),
        }
      : {
          title: "Stop the process",
          message:
            `Stop ${named} listening on port ${port.port}? Any unsaved work in it is lost. ` +
            "Anything it started keeps running.",
          confirmLabel: "Stop",
          danger: true,
          submit: () => end(port, false),
        };
    onDialog(request);
  };

  /** The kill itself, once the question has been answered. */
  const end = async (port: ListeningPort, tree: boolean) => {
    try {
      await native(tree ? "stop_listening_process_tree" : "stop_listening_process", {
        port: port.port,
        pid: port.pid,
      });
      await refresh();
    } catch (reason) {
      setError(String(reason));
    }
  };

  /** Runs the owning feature's own stop command, for a process Yavin is running. */
  const stopFeature = (feature: OwningFeature) => {
    const { command, action } = FEATURES[feature];
    if (!commandRegistry.execute(command))
      setError(`${action} is not available right now, so nothing was stopped.`);
  };

  // The two scopes the panel offers. "Global" is the ready machine-wide list; "Local" is a
  // planned placeholder. Rendering is split so the tab bar always shows and only the body swaps.
  const scopeTabs = (
    <div
      role="tablist"
      aria-label="Ports scope"
      className="flex shrink-0 items-center gap-1 border-b border-[#141414] px-2 py-1"
    >
      {(["local", "global"] as const).map((s) => (
        <button
          key={s}
          role="tab"
          aria-selected={scope === s}
          onClick={() => setScope(s)}
          className={`rounded px-2 py-0.5 text-[11px] font-medium capitalize ${
            scope === s ? "bg-[#161616] text-zinc-200" : "text-zinc-500 hover:text-zinc-200"
          }`}
        >
          {s}
        </button>
      ))}
    </div>
  );

  const localScope = (
    <EmptyView
      label="Local"
      message="Local ports — the ports this workspace's own processes open — are planned and not implemented yet. Switch to Global to see every service listening on this machine."
    />
  );

  function globalScope() {
    if (ports === null && !error)
      return <EmptyView label="Global" message="Looking for local services…" />;

    if (error && !ports?.length)
      return (
        <EmptyView
          label="Global"
          message={`Local services could not be listed. ${error}`}
          action={
            <button
              onClick={() => void refresh()}
              className="rounded bg-indigo-600 px-3 py-1 text-[11px] font-medium text-white hover:bg-indigo-500"
            >
              Try Again
            </button>
          }
        />
      );

    if (!ports?.length)
      return (
        <EmptyView
          label="Global"
          message="Nothing on this machine is listening on a TCP port. Start a dev server and it will appear here."
          action={
            <button
              onClick={() => void refresh()}
              className="rounded bg-indigo-600 px-3 py-1 text-[11px] font-medium text-white hover:bg-indigo-500"
            >
              Refresh
            </button>
          }
        />
      );

    return (
      <>
        <div className="flex shrink-0 items-center gap-2 border-b border-[#141414] px-3 py-1">
          <span className="text-[11px] text-zinc-500">
            {ports.length} global service{ports.length === 1 ? "" : "s"}
          </span>
          {error && <span className="truncate text-[11px] text-red-400">{error}</span>}
          <button
            onClick={() => void refresh()}
            disabled={busy}
            className="ml-auto rounded px-2 py-0.5 text-[11px] text-zinc-500 hover:text-zinc-200 disabled:opacity-40"
          >
            Refresh
          </button>
        </div>

        <div className="min-h-0 flex-1 overflow-auto">
          <table className="w-full text-left text-[11px]">
            <thead className="sticky top-0 bg-[#030303] text-zinc-500">
              <tr>
                <th scope="col" className="px-3 py-1 font-medium">
                  Port
                </th>
                <th scope="col" className="px-3 py-1 font-medium">
                  Address
                </th>
                <th scope="col" className="px-3 py-1 font-medium">
                  Running Process
                </th>
                <th scope="col" className="px-3 py-1 font-medium">
                  Origin
                </th>
                <th scope="col" className="px-3 py-1" />
              </tr>
            </thead>
            <tbody>
              {ports.map((port) => (
                <tr key={`${port.port}:${port.pid}`} className="group/row hover:bg-[#0c0c0c]">
                  <td className="px-3 py-1 font-mono text-zinc-200">{port.port}</td>
                  <td className="px-3 py-1 font-mono text-zinc-400">{addressFor(port)}</td>
                  <td className="px-3 py-1 text-zinc-300">
                    {port.process || <span className="text-zinc-600">Unknown</span>}
                    <span className="ml-1.5 text-zinc-600">pid {port.pid}</span>
                  </td>
                  <td className="px-3 py-1 text-zinc-500">{originOf(port)}</td>
                  <td className="px-3 py-1">
                    <div className="flex items-center justify-end gap-1 opacity-0 transition-opacity group-hover/row:opacity-100 focus-within:opacity-100">
                      <button
                        title={`Open ${addressFor(port)} in your browser`}
                        aria-label={`Open port ${port.port} in your browser`}
                        onClick={() =>
                          void native("open_external_url", { url: addressFor(port) }).catch(
                            (reason) => setError(String(reason)),
                          )
                        }
                        className="rounded px-1.5 py-0.5 text-zinc-500 hover:bg-[#161616] hover:text-zinc-200"
                      >
                        Open
                      </button>
                      <button
                        title="Copy the address"
                        aria-label={`Copy the address for port ${port.port}`}
                        onClick={() =>
                          void navigator.clipboard.writeText(addressFor(port)).then(
                            () => {
                              setCopied(port.port);
                              setTimeout(() => setCopied(0), 1500);
                            },
                            () => setError("The clipboard is not available."),
                          )
                        }
                        className="rounded px-1.5 py-0.5 text-zinc-500 hover:bg-[#161616] hover:text-zinc-200"
                      >
                        {copied === port.port ? "Copied" : "Copy"}
                      </button>
                      {/* WS-9.2: what is offered follows the classification. A process Yavin
                          is running gets that feature's own stop; Yavin itself and whatever
                          started Yavin get neither action, because ending them ends Yavin. */}
                      {port.owner === "yavinFeature" && port.feature && (
                        <button
                          title={`${FEATURES[port.feature].action} — port ${port.port} belongs to Yavin\u2019s ${FEATURES[port.feature].what}`}
                          aria-label={`${FEATURES[port.feature].action} for the process on port ${port.port}`}
                          onClick={() => stopFeature(port.feature as OwningFeature)}
                          className="rounded px-1.5 py-0.5 text-zinc-500 hover:bg-[#161616] hover:text-zinc-200"
                        >
                          {FEATURES[port.feature].action}
                        </button>
                      )}
                      {stoppable(port) && (
                        <>
                          <button
                            title={`Stop the process listening on port ${port.port}. Anything it started keeps running.`}
                            aria-label={`Stop the process on port ${port.port}`}
                            onClick={() => void stop(port)}
                            className="rounded px-1.5 py-0.5 text-zinc-500 hover:bg-[#161616] hover:text-red-400"
                          >
                            Stop
                          </button>
                          <button
                            title={`Stop the process on port ${port.port} and every process it started`}
                            aria-label={`Stop port ${port.port} and everything it started`}
                            onClick={() => void stop(port, true)}
                            className="rounded px-1.5 py-0.5 text-zinc-500 hover:bg-[#161616] hover:text-red-400"
                          >
                            Stop Tree
                          </button>
                        </>
                      )}
                    </div>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </>
    );
  }

  return (
    <section aria-label="Ports" className="flex h-full min-h-0 flex-col">
      {scopeTabs}
      <div className="flex min-h-0 flex-1 flex-col">
        {scope === "local" ? localScope : globalScope()}
      </div>
    </section>
  );
}
