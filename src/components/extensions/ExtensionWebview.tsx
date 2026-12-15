/**
 * An extension's webview panel (EXT-31): its page in a sandboxed frame -- `allow-scripts` only
 * when the panel enables scripts, never `allow-same-origin`, forms, popups or top navigation --
 * from the webview origin the native side serves (`extension_webviews.rs`). The frame is not
 * Yavin's markup and reaches nothing of Yavin's: what it posts is taken only from this frame's
 * own window, and the store decides what reaches the extension (`webviews.ts`).
 */
import { useEffect, useMemo, useRef } from "react";
import type { WebviewPanel, WebviewStore } from "../../services/extensions/webviews";

export function ExtensionWebview({
  panel,
  store,
  hidden,
  light,
}: {
  panel: WebviewPanel;
  store: WebviewStore;
  /** Kept alive while another tab is in front (`retainContextWhenHidden`). */
  hidden: boolean;
  /** The editor shows a light theme: the page's default colours follow it. */
  light: boolean;
}) {
  const frame = useRef<HTMLIFrameElement>(null);
  /**
   * The address the frame loads (FEXT-7.2).
   *
   * The theme is in it so the page's first paint is already the right colours, and read from a
   * ref so that changing the theme does not change the address: it used to, and changing the
   * address reloads the page -- which threw away whatever the webview held, every time the
   * user switched between light and dark. A theme change is sent to the page instead.
   *
   * A reload for any other reason (`panel.revision`) does rebuild it, with the theme as it is
   * then, so a page never loads with colours the window has already left behind.
   */
  const latestLight = useRef(light);
  latestLight.current = light;
  const src = useMemo(
    () => `${panel.url}?v=${panel.revision}&theme=${latestLight.current ? "light" : "dark"}`,
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [panel.url, panel.revision],
  );
  /** Tells the page the theme, as its own listener takes it (`webview_bootstrap.js`). */
  const tellTheme = () => frame.current?.contentWindow?.postMessage({ yavinTheme: light }, "*");
  // A theme change reaches the page that is loaded; one that arrives mid-load is told again by
  // `onLoad`, so a page cannot miss the change that happened while it was loading.
  useEffect(() => {
    tellTheme();
    // `tellTheme` reads `light` and the frame; nothing else decides when the page is told.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [light, panel.key]);
  useEffect(() => {
    // The frame's window object outlives its page loads: known from the first, so the page's
    // "ready" -- sent before the frame's load event -- is taken.
    const own = frame.current?.contentWindow ?? null;
    store.attachFrame(panel.key, own);
    const onMessage = (event: MessageEvent) => {
      if (!own || event.source !== own) return;
      store.frameMessage(panel.key, event.data);
    };
    window.addEventListener("message", onMessage);
    return () => {
      window.removeEventListener("message", onMessage);
      store.attachFrame(panel.key, null);
    };
    // A new address loads the page again: it is not ready until it says so.
  }, [panel.key, store, src]);
  return (
    <iframe
      ref={frame}
      title={`${panel.title} (${panel.extensionName})`}
      src={src}
      sandbox={panel.scripts ? "allow-scripts" : ""}
      referrerPolicy="no-referrer"
      allow=""
      hidden={hidden}
      // Loaded without our page saying it is ready: something else is in the frame.
      onLoad={() => {
        store.frameLoaded(panel.key);
        tellTheme();
      }}
      data-webview={panel.key}
      className="h-full w-full flex-1 border-0"
    />
  );
}
