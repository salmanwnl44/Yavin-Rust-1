import { useMemo } from "react";
import { Marked } from "marked";
import DOMPurify from "dompurify";
import { openExternalUrl } from "../../services/git/remoteUrl";

/**
 * Markup an extension's documentation may never contain.
 *
 * This is somebody else's text, shown inside the app's own window, so it is allowed to be a
 * document and nothing more: headings, paragraphs, lists, tables, code, links. Not a form, not
 * a control, not anything that loads from the network -- and, below, not a thing that chooses
 * how it is painted.
 */
const DOCUMENT_ONLY_TAGS = [
  "style",
  "form",
  "input",
  "button",
  "select",
  "option",
  "optgroup",
  "textarea",
  "label",
  "fieldset",
  "legend",
  "output",
  "progress",
  "meter",
  "dialog",
  "template",
  "slot",
  "iframe",
  "frame",
  "frameset",
  "object",
  "embed",
  "applet",
  "canvas",
  "link",
  "meta",
  "base",
  "img",
  "picture",
  "source",
  "video",
  "audio",
  "track",
  "map",
  "area",
  "svg",
  "math",
];

/**
 * Attributes an extension's documentation may never set.
 *
 * `style` was already out; `class` and `id` were not, and the app's own stylesheet is in the
 * same window -- so a document could name the classes the app's own surfaces are painted with
 * and look like one of them. The rest are the hooks that tie markup to a form, to a target or
 * to a script's idea of the page.
 */
const DOCUMENT_ONLY_ATTRS = [
  "style",
  "class",
  "id",
  "name",
  "for",
  "form",
  "formaction",
  "action",
  "target",
  "slot",
  "part",
  "is",
  "popover",
  "popovertarget",
  "popovertargetaction",
  "tabindex",
  "accesskey",
  "contenteditable",
  "draggable",
  "autofocus",
  "srcset",
  "sizes",
  "ping",
  "role",
];

/**
 * An extension's readme or changelog: the publisher's Markdown, as data. A document and
 * nothing else -- no controls, no form, nothing loaded from the network, and nothing that
 * says how it is painted (see the two lists above, and the containment the wrapper applies).
 * A link opens in the browser, and only an https one.
 */
export function ExtensionMarkdown({ text, label }: { text: string; label: string }) {
  const html = useMemo(() => {
    const marked = new Marked({ gfm: true, breaks: false });
    return DOMPurify.sanitize(marked.parse(text, { async: false }) as string, {
      FORBID_TAGS: DOCUMENT_ONLY_TAGS,
      FORBID_ATTR: DOCUMENT_ONLY_ATTRS,
      // Every `data-*` and `aria-*` attribute too: both are how the app's own components are
      // found and described, and this text is not one of them.
      ALLOW_DATA_ATTR: false,
      ALLOW_ARIA_ATTR: false,
    });
  }, [text]);
  return (
    <div
      role="document"
      aria-label={label}
      // Painted inside its own box, whatever the text turns out to contain: a new containing
      // block for anything positioned, its own stacking context, and nothing drawn outside.
      style={{
        contain: "layout paint style",
        isolation: "isolate",
        overflow: "hidden",
        position: "relative",
      }}
      className="extension-markdown text-[13px] leading-relaxed text-zinc-300"
      onClick={(event) => {
        const link = (event.target as HTMLElement).closest("a");
        if (!link) return;
        event.preventDefault();
        const href = link.getAttribute("href") ?? "";
        if (/^https:\/\//i.test(href)) void openExternalUrl(href).catch(() => undefined);
      }}
      dangerouslySetInnerHTML={{ __html: html }}
    />
  );
}
