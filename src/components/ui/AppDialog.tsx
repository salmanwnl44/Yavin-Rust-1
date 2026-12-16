import { useEffect, useMemo, useRef, useState } from "react";

export interface DialogOption {
  value: string;
  label: string;
  description?: string;
}

export interface DialogRequest {
  title: string;
  message?: string;
  /** A free-text prompt (New File, Go to Line, …). Mutually exclusive with `options`. */
  input?: string;
  /**
   * A long text to read rather than a message to take in at a glance: the third-party notices
   * (REL-9.3) are hundreds of kilobytes. Rendered in its own bounded, scrollable, monospace region
   * so it does not grow the dialog past the window, and selectable so it can be copied out.
   *
   * Separate from `message` because `message` is a paragraph: a 650 KB paragraph reflowed to the
   * dialog's width is not something anybody can read. Both may be set -- the message introduces
   * the document.
   */
  document?: string;
  /**
   * A filterable, keyboard-navigable list of choices (pick a remote, a branch, a stash, …)
   * instead of free text. Choosing one calls `submit` with that option's `value` immediately --
   * there is no separate confirm step, matching a quick-pick rather than a form field.
   */
  options?: DialogOption[];
  submit?: (value: string) => void | Promise<void>;
  /**
   * What the dialog shows, and offers, while `submit` is still running (GIT-03).
   *
   * Some things the dialog starts take minutes -- cloning a repository is the one that
   * prompted this -- and a dialog that only says "Working…" for that long is
   * indistinguishable from one that has hung. `watch` is called once the work starts, with a
   * function to report a line of progress; it returns a function that stops the watching.
   * When `stop` is given, Cancel stays available while the work runs and calls it.
   */
  progress?: {
    watch: (report: (line: string) => void) => () => void;
    stop?: () => void;
  };
  confirmLabel?: string;
  /**
   * The confirmation cannot be taken back (a permanent delete, discarding work with no Save
   * on offer). Focus starts on Cancel rather than the confirm button, so a reflexive Enter
   * does not do it, and the confirm button is styled as destructive.
   */
  danger?: boolean;
  afterClose?: () => void;
  /**
   * It closed without a choice: Escape, Cancel, or the backdrop.
   *
   * No longer "another dialog replaced it" (FEXT-6.3): the window's slot is a queue, so a
   * request made while this one is showing waits behind it. Whoever reads a dismissal as an
   * answer is therefore reading the user's answer, not an unrelated prompt's arrival.
   */
  onCancel?: () => void;
}

export function AppDialog({ request, onClose }: { request: DialogRequest; onClose: () => void }) {
  const ref = useRef<HTMLDialogElement>(null);
  const confirm = useRef<HTMLButtonElement>(null);
  const cancel = useRef<HTMLButtonElement>(null);
  const filterRef = useRef<HTMLInputElement>(null);
  const [value, setValue] = useState(request.input ?? "");
  const [filter, setFilter] = useState("");
  const [activeIndex, setActiveIndex] = useState(0);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  /** The latest line of progress from work the dialog started, while it runs (GIT-03). */
  const [progress, setProgress] = useState("");
  /** What had the keyboard before the dialog opened (read on the first render only). */
  const opener = useRef(document.activeElement);
  /** A choice was made, or it was dismissed: what `onCancel` must not be told twice. */
  const settled = useRef(false);
  const dismiss = () => {
    settled.current = true;
    onClose();
    request.onCancel?.();
  };
  // Replaced by another dialog (unmounted with no choice): a cancel too. Development mounts
  // effects twice; only an unmount not followed by another run of this effect is real.
  const runs = useRef(0);
  useEffect(() => {
    const run = ++runs.current;
    const cancel = request.onCancel;
    return () => {
      queueMicrotask(() => {
        if (runs.current !== run || settled.current) return;
        settled.current = true;
        cancel?.();
      });
    };
    // Once per dialog (it is keyed): its own `onCancel`.
  }, []);

  // Escape, Cancel and the backdrop remove the dialog without `close()`, and the browser then
  // returns focus to nothing. Give it back to what had it -- the editor, after Go to Line --
  // unless something else took it meanwhile.
  useEffect(
    () => () => {
      const previous = opener.current;
      const lost = document.activeElement === null || document.activeElement === document.body;
      if (lost && previous instanceof HTMLElement && previous.isConnected) previous.focus();
    },
    [],
  );

  const filtered = useMemo(() => {
    if (!request.options) return [];
    const needle = filter.trim().toLowerCase();
    if (!needle) return request.options;
    return request.options.filter(
      (option) =>
        option.label.toLowerCase().includes(needle) ||
        option.description?.toLowerCase().includes(needle),
    );
  }, [request.options, filter]);
  // Keeps a valid selection as filtering narrows or widens the list, rather than pointing past
  // the end or silently freezing on an item that scrolled out of the filtered set.
  useEffect(() => {
    setActiveIndex((prev) => Math.min(prev, Math.max(0, filtered.length - 1)));
  }, [filtered.length]);

  useEffect(() => {
    ref.current?.showModal();
    // Without a text input or a picker, Enter confirms and Escape cancels a plain message --
    // unless the confirmation cannot be taken back, which opens on Cancel instead.
    if (request.input === undefined && !request.options)
      (request.danger ? cancel.current : confirm.current)?.focus();
    else if (request.options) filterRef.current?.focus();
  }, [request.input, request.options, request.danger]);

  const choose = (choice: string) => {
    if (busy) return;
    setBusy(true);
    setError("");
    setProgress("");
    const stopWatching = request.progress?.watch((line) => setProgress(line));
    Promise.resolve()
      .then(() => request.submit?.(choice))
      .then(() => {
        settled.current = true;
        ref.current?.close();
        onClose();
        request.afterClose?.();
      })
      .catch((reason) => setError(String(reason)))
      .finally(() => {
        stopWatching?.();
        setProgress("");
        setBusy(false);
      });
  };

  const activeOption = filtered[activeIndex];
  const activeId = activeOption ? `app-dialog-option-${activeIndex}` : undefined;

  return (
    <dialog
      ref={ref}
      aria-labelledby="app-dialog-title"
      onCancel={(event) => {
        event.preventDefault();
        if (!busy) dismiss();
      }}
      // Clicking the backdrop dismisses, like every other modal in the app. The click lands
      // on the <dialog> itself only when it is outside the content box.
      onClick={(event) => {
        if (event.target === event.currentTarget && !busy) dismiss();
      }}
      className="m-auto max-h-[80vh] w-[min(480px,90vw)] overflow-y-auto rounded-xl border border-zinc-700 bg-zinc-950 p-6 text-zinc-100 backdrop:bg-black/70"
    >
      <form
        onSubmit={(event) => {
          event.preventDefault();
          if (!request.options) choose(value);
        }}
      >
        <h2 id="app-dialog-title" className="mb-3 text-lg">
          {request.title}
        </h2>
        {request.message && (
          <p className="mb-4 whitespace-pre-wrap text-sm text-zinc-400">{request.message}</p>
        )}
        {request.document && (
          // `tabIndex` so the keyboard can reach it and scroll it: a scrollable region that only
          // a mouse wheel can move is unreadable without one.
          <pre
            tabIndex={0}
            aria-label={`${request.title}, text`}
            className="mb-4 max-h-[60vh] overflow-auto rounded border border-zinc-700 bg-zinc-950 p-3 text-xs leading-relaxed whitespace-pre-wrap text-zinc-300"
          >
            {request.document}
          </pre>
        )}
        {request.input !== undefined && !request.options && (
          <input
            aria-label={request.title}
            autoFocus
            value={value}
            onChange={(event) => setValue(event.target.value)}
            disabled={busy}
            className="mb-4 w-full rounded border border-zinc-600 bg-black p-2"
          />
        )}
        {request.options && (
          <div className="mb-4">
            <input
              ref={filterRef}
              role="combobox"
              aria-expanded
              aria-controls="app-dialog-options"
              aria-activedescendant={activeId}
              aria-label={request.title}
              placeholder="Type to filter…"
              value={filter}
              disabled={busy}
              onChange={(event) => setFilter(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "ArrowDown") {
                  event.preventDefault();
                  setActiveIndex((i) => Math.min(i + 1, filtered.length - 1));
                } else if (event.key === "ArrowUp") {
                  event.preventDefault();
                  setActiveIndex((i) => Math.max(i - 1, 0));
                } else if (event.key === "Enter") {
                  event.preventDefault();
                  if (activeOption) choose(activeOption.value);
                }
              }}
              className="mb-2 w-full rounded border border-zinc-600 bg-black p-2"
            />
            <ul
              id="app-dialog-options"
              role="listbox"
              aria-label={request.title}
              className="max-h-[40vh] overflow-y-auto rounded border border-zinc-800"
            >
              {filtered.length === 0 && (
                <li className="px-3 py-2 text-sm text-zinc-500">No matches.</li>
              )}
              {filtered.map((option, index) => (
                <li key={option.value} role="presentation">
                  <button
                    id={`app-dialog-option-${index}`}
                    type="button"
                    role="option"
                    aria-selected={index === activeIndex}
                    disabled={busy}
                    // The filter input owns the keyboard here (arrows plus
                    // `aria-activedescendant`), so the options themselves are out of the tab
                    // order: leaving them in made a repository with 100 branches 100 tab
                    // stops between the filter and Cancel. They stay clickable.
                    tabIndex={-1}
                    onMouseEnter={() => setActiveIndex(index)}
                    onClick={() => choose(option.value)}
                    className={`flex w-full flex-col items-start gap-0.5 px-3 py-1.5 text-left text-sm ${
                      index === activeIndex ? "bg-indigo-600 text-white" : "text-zinc-100"
                    }`}
                  >
                    <span>{option.label}</span>
                    {option.description && (
                      <span
                        className={`text-xs ${index === activeIndex ? "text-indigo-200" : "text-zinc-500"}`}
                      >
                        {option.description}
                      </span>
                    )}
                  </button>
                </li>
              ))}
            </ul>
          </div>
        )}
        {error && (
          <p role="alert" className="mb-3 text-sm text-red-400">
            {error}
          </p>
        )}
        {busy && progress && (
          <p role="status" aria-live="polite" className="mb-3 text-sm text-ink-2">
            {progress}
          </p>
        )}
        <div className="flex justify-end gap-3">
          {request.submit && (
            <button
              ref={cancel}
              type="button"
              // While the work runs, Cancel stops the work rather than the dialog: the dialog
              // has to stay to say what came of it. Without something to stop, it is the way
              // out of the dialog itself, and that is no longer offered once work has begun.
              disabled={busy && !request.progress?.stop}
              onClick={() => {
                if (!busy) {
                  dismiss();
                  return;
                }
                request.progress?.stop?.();
              }}
            >
              Cancel
            </button>
          )}
          {!request.options && (
            <button
              ref={confirm}
              type="submit"
              disabled={busy}
              className={`rounded px-4 py-2 ${request.danger ? "bg-red-700" : "bg-indigo-600"}`}
            >
              {busy ? "Working…" : request.submit ? (request.confirmLabel ?? "Continue") : "Close"}
            </button>
          )}
        </div>
      </form>
    </dialog>
  );
}
