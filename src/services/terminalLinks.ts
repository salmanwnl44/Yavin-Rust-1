/**
 * What a link printed in a terminal may open (TERM-8.1).
 *
 * The mirror of `classify_terminal_link` in `src-tauri/src/external.rs`. Duplicated on purpose:
 * native decides what may be handed to the OS launcher, and the frontend decides two different
 * things -- what to underline at all, and what to ask about before calling. Neither question can
 * be answered by the other side at the moment it is asked (underlining happens per cell as output
 * arrives; the prompt must appear before the IPC call), so each side needs the rule locally.
 *
 * The cost of duplication is drift, and the paired test table is what pays it: the same URLs and
 * the same expected kinds appear in `terminalLinks.test.ts` and in `external.rs`'s `TABLE`.
 * Changing the rule means changing both tables, which is the point.
 */

/** The longest URL accepted, matching the native scanner's and the launcher's own cap. */
const MAX_URL = 2048;

export type LinkKind =
  /** This machine. Opened without asking: there is nobody else it could reach. */
  | { kind: "loopback"; url: string }
  /** A private network or a `.local` name: the user's own, almost certainly -- so they are asked. */
  | { kind: "private"; url: string }
  /** Any other plain-`http` host: asked about, and told the connection is not encrypted. */
  | { kind: "unencrypted"; url: string }
  /** `https` to any host. */
  | { kind: "secure"; url: string }
  /** Never openable and never underlined, whatever the user agrees to. */
  | { kind: "refused" };

/** Whether this kind needs the user to have seen the URL and agreed before it is opened. */
export const needsConfirmation = (link: LinkKind): boolean =>
  link.kind === "private" || link.kind === "unencrypted";

/** Whether a URL is worth underlining: a refused one is not, because clicking it cannot work. */
export const isOpenable = (url: string): boolean => classifyTerminalLink(url).kind !== "refused";

/**
 * What `WebLinksAddon` underlines, in place of its own looser pattern.
 *
 * The addon takes a pattern, not a validator (`ILinkProviderOptions` has `urlRegex`, `hover` and
 * `leave` and nothing else), so the rule has to be expressed as one. It can be: every refusal
 * except the length cap is about the scheme, the characters, or a host starting with `-`, and
 * all three are things a pattern can say.
 *
 * - `https?://` -- the scheme allow-list.
 * - `(?!-)` -- a host may not start with `-`, which a launcher could read as an option.
 * - the character class -- whitespace, quotes, backslashes, commas, pipes and control characters
 *   are excluded, so a URL containing one is underlined only up to it. That is the right place
 *   to stop: a comma is not part of a URL, and it is a comma that would let `explorer` open a
 *   second target.
 * - `{1,2040}` -- at least one character of host, and short enough that a match can never be
 *   longer than `MAX_URL` for either scheme. Deliberately one or two characters under rather
 *   than over: under-matching only underlines less, while over-matching would underline
 *   something the click then refuses, which is the whole complaint behind TERM-8.1.
 */
export const OPENABLE_LINK = /https?:\/\/(?!-)[^\s"'|\\,\u0000-\u001f\u007f]{1,2040}/;

/**
 * What the user is asked before a link is opened, or `null` when nothing is asked.
 *
 * The whole URL is in the text, because the text a link is drawn over says nothing about where
 * it leads -- an OSC 8 hyperlink can label itself anything at all.
 */
export function confirmationPrompt(link: LinkKind): string | null {
  switch (link.kind) {
    case "private":
      return `Open ${link.url}?\n\nThis address is on a local network, not on this machine.`;
    case "unencrypted":
      return `Open ${link.url}?\n\nThis link is not encrypted (http, not https), so what you send to it can be read and changed on the way.`;
    default:
      return null;
  }
}

/** Classifies a URL printed in a terminal; see the module comment for why this exists twice. */
export function classifyTerminalLink(url: string): LinkKind {
  const scheme = url.startsWith("https://") ? "https" : url.startsWith("http://") ? "http" : null;
  if (!scheme) return { kind: "refused" };
  const rest = url.slice(scheme.length + 3);
  if (!isSafelySpelled(url, rest)) return { kind: "refused" };
  if (scheme === "https") return { kind: "secure", url };

  const host = hostOf(rest);
  // A bind address, not a destination: `localhost` is how it is reached from here.
  if (host === "0.0.0.0") return { kind: "loopback", url: url.replace("0.0.0.0", "localhost") };
  if (isLoopbackHost(host)) return { kind: "loopback", url };
  if (isPrivateHost(host)) return { kind: "private", url };
  return { kind: "unencrypted", url };
}

/**
 * The spelling rules, matching `is_safely_spelled` in `external.rs`.
 *
 * Whitespace, quotes, backslashes, commas and pipes are refused rather than escaped: `explorer`
 * does not follow the usual argument quoting and has historically split its argument on commas,
 * which would let one crafted URL open a *second* target such as a UNC path.
 */
function isSafelySpelled(url: string, rest: string): boolean {
  if (url.length > MAX_URL || rest === "") return false;
  if (/[\u0000-\u001f\u007f\s\\,"'|]/.test(url)) return false;
  const host = hostOf(rest);
  return host !== "" && !host.startsWith("-");
}

/**
 * The host out of everything after the scheme: no userinfo, no port, no brackets, no path.
 *
 * The bracketed form is handled before any colon split, because an IPv6 address is made of
 * colons: `[fd00::1]:8080` must give `fd00::1`.
 */
function hostOf(rest: string): string {
  const authority = rest.split(/[/?#]/)[0] ?? "";
  const host = authority.includes("@") ? (authority.split("@").pop() ?? "") : authority;
  if (host.startsWith("[")) return host.slice(1).split("]")[0] ?? "";
  return host.split(":")[0] ?? "";
}

/** Whether a bare host names this machine. The whole host, so `localhost.evil.test` is not it. */
function isLoopbackHost(host: string): boolean {
  if (host.toLowerCase() === "localhost" || host === "::1") return true;
  // The whole of 127.0.0.0/8, not just 127.0.0.1.
  return ipv4Octets(host)?.[0] === 127;
}

/** Whether a bare host is on a private network: somebody's own, but not this machine. */
function isPrivateHost(host: string): boolean {
  // `.local` is mDNS: a name only resolvable on the local link.
  if (host.toLowerCase().endsWith(".local")) return true;
  const octets = ipv4Octets(host);
  if (octets) {
    const [a, b] = octets;
    return (
      a === 10 ||
      (a === 172 && b >= 16 && b <= 31) ||
      (a === 192 && b === 168) ||
      // 169.254.0.0/16: what a host gives itself with no DHCP.
      (a === 169 && b === 254)
    );
  }
  // `fc00::/7` unique-local, `fe80::/10` link-local, compared on the first hextet.
  const first = ipv6FirstHextet(host);
  if (first === null) return false;
  return (first >= 0xfc00 && first <= 0xfdff) || (first >= 0xfe80 && first <= 0xfebf);
}

/** A host read as a dotted-quad IPv4 address, or `null` if it is not one. */
function ipv4Octets(host: string): [number, number, number, number] | null {
  const parts = host.split(".");
  if (parts.length !== 4) return null;
  const octets: number[] = [];
  for (const part of parts) {
    // No leading zeros: `127.0.0.01` is not a spelling to recognise, and a reader that accepted
    // it would differ from whatever the browser does with it.
    if (!/^(0|[1-9][0-9]*)$/.test(part)) return null;
    const value = Number(part);
    if (value > 255) return null;
    octets.push(value);
  }
  return [octets[0]!, octets[1]!, octets[2]!, octets[3]!];
}

/** The first hextet of a host read as an IPv6 address, or `null` if it is not one. */
function ipv6FirstHextet(host: string): number | null {
  if (!host.includes(":")) return null;
  const first = host.split(":")[0] ?? "";
  // `::1` and friends: the leading hextets are zero.
  if (first === "") return 0;
  if (!/^[0-9a-fA-F]{1,4}$/.test(first)) return null;
  return parseInt(first, 16);
}
