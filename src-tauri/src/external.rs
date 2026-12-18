//! Handing a URL to the OS's default browser.
//!
//! Started life inside `git.rs` for the commit view's "Open on GitHub" link. The terminal
//! needs the same thing for links it detects in shell output, and two copies of a security
//! check is one copy too many -- so it lives here, with one command both callers use.

use std::process::Command;

/// Whether a URL may be handed to the OS launcher.
///
/// The URLs reaching this are not typed by the user: one comes from `git remote get-url`,
/// i.e. from repository content, and the other from whatever a program printed into the
/// terminal. So "it starts with https://" is not on its own enough. The launchers below are
/// not shells, but `explorer.exe` in particular does not follow the usual argument quoting
/// and has historically split its argument on commas -- which would let one crafted URL open
/// a *second* target such as a UNC path (`\\host\share\x.exe`, an NTLM leak or a program
/// launch). Whitespace, quotes, backslashes and commas have no business in a web URL, so all
/// of them are refused rather than escaped.
pub fn is_openable_web_url(url: &str) -> bool {
    // `https` anywhere, and `http` only to the loopback address. A local dev server is
    // almost never served over TLS, and the Ports view exists to open exactly those -- but
    // plain http to an arbitrary host is the case worth refusing, so the exception is
    // confined to the one host that cannot be somebody else's machine.
    let rest = match url.strip_prefix("https://") {
        Some(rest) => rest,
        None => match url.strip_prefix("http://") {
            Some(rest) if is_loopback(rest) => rest,
            _ => return false,
        },
    };
    // The spelling rules are shared with `classify_terminal_link` (TERM-8.1), so the two entry
    // points cannot drift on which URLs are dangerous to *hand to the launcher* -- only on which
    // hosts each is willing to reach.
    is_safely_spelled(url, rest)
}

/// What opening a URL from the terminal would mean (TERM-8.1).
///
/// The old answer was allow-or-refuse, and it refused too much to be useful: plain `http` was
/// accepted only for `localhost`, `127.0.0.1` and `::1`, so `http://0.0.0.0:8000` -- which is
/// what a dev server prints -- or the LAN address beside it was underlined by the web-links
/// addon and then refused on click with "Only a plain https:// URL may be opened". The user had
/// a URL they could see, could not open, and was given no reason they could act on.
///
/// Classifying instead separates "this cannot be opened" from "this can, once you have seen
/// where it goes". What the three allowed kinds have in common is that the *user* resolves the
/// risk, and what they differ in is whether there is a risk worth stopping for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkKind {
    /// This machine. Opened without asking: there is nobody else it could reach.
    ///
    /// `url` because `0.0.0.0` is rewritten to `localhost` -- it is a bind address meaning
    /// "every interface", not a destination, and browsers differ on what they do with it.
    Loopback { url: String },
    /// A private network (RFC 1918, link-local, unique-local IPv6) or a `.local` name.
    ///
    /// Opened once the user has agreed, having been shown the whole URL: the host is almost
    /// certainly theirs, but "almost certainly" is not a thing to decide on their behalf when
    /// the URL came out of program output.
    PrivateNetwork { url: String },
    /// Any other plain-`http` host: allowed with agreement, and the prompt says why to hesitate.
    Unencrypted { url: String },
    /// `https` to any host: as safe as a link gets, and already allowed before this.
    Secure { url: String },
    /// Every other scheme, and every malformed or dangerous spelling. Never openable, never
    /// underlined, and no amount of agreement changes it.
    Refused,
}

impl LinkKind {
    /// Whether opening this needs the user to have seen the URL and agreed first.
    pub fn needs_confirmation(&self) -> bool {
        matches!(
            self,
            LinkKind::PrivateNetwork { .. } | LinkKind::Unencrypted { .. }
        )
    }

    /// The URL to hand the launcher, which is not always the one that came in.
    pub fn target(&self) -> Option<&str> {
        match self {
            LinkKind::Loopback { url }
            | LinkKind::PrivateNetwork { url }
            | LinkKind::Unencrypted { url }
            | LinkKind::Secure { url } => Some(url),
            LinkKind::Refused => None,
        }
    }
}

/// Classifies a URL printed in a terminal.
///
/// Every spelling refused by `is_openable_web_url` is refused here too, by sharing its checks:
/// the scheme allow-list stays `http` and `https`, and whitespace, quotes, backslashes, commas
/// and over-long URLs are still refused outright, because `explorer.exe` has historically split
/// its argument on commas and would open a *second* target.
pub fn classify_terminal_link(url: &str) -> LinkKind {
    // The shared spelling checks, with the scheme exception widened to "any http host". What
    // this must not do is accept a spelling the strict rule refuses.
    let Some((scheme, rest)) = split_scheme(url) else {
        return LinkKind::Refused;
    };
    if !is_safely_spelled(url, rest) {
        return LinkKind::Refused;
    }
    if scheme == "https" {
        return LinkKind::Secure { url: url.into() };
    }
    let host = host_of(rest);
    // A bind address, not a destination: it is where the server listens, so `localhost` is the
    // way to reach it from here.
    if host == "0.0.0.0" {
        return LinkKind::Loopback {
            url: url.replacen("0.0.0.0", "localhost", 1),
        };
    }
    if is_loopback_host(host) {
        return LinkKind::Loopback { url: url.into() };
    }
    if is_private_host(host) {
        return LinkKind::PrivateNetwork { url: url.into() };
    }
    LinkKind::Unencrypted { url: url.into() }
}

/// `("http" | "https", the rest)`, or `None` for every other scheme.
fn split_scheme(url: &str) -> Option<(&'static str, &str)> {
    if let Some(rest) = url.strip_prefix("https://") {
        return Some(("https", rest));
    }
    url.strip_prefix("http://").map(|rest| ("http", rest))
}

/// The spelling rules both entry points share; see `is_openable_web_url` for why each is here.
fn is_safely_spelled(url: &str, rest: &str) -> bool {
    const MAX_URL: usize = 2048;
    if url.len() > MAX_URL || rest.is_empty() {
        return false;
    }
    if url
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\\' | ',' | '"' | '\'' | '|'))
    {
        return false;
    }
    let host = host_of(rest);
    !host.is_empty() && !host.starts_with('-')
}

/// The host out of everything after the scheme: no userinfo, no port, no brackets, no path.
///
/// The bracketed form is handled separately rather than by a later split, because an IPv6
/// address is *made of* colons: `[fd00::1]:8080` must give `fd00::1`, and splitting on the first
/// colon would give `fd00`, which then reads as neither an address nor a name. The brackets are
/// what say where the address ends, so once they are found the port is already gone.
fn host_of(rest: &str) -> &str {
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    match host.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or(""),
        // Unbracketed, so any colon is the port's.
        None => host.split(':').next().unwrap_or(""),
    }
}

/// Whether a bare host names this machine. The whole host, so `localhost.evil.test` is not it.
fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") || host == "::1" {
        return true;
    }
    // The whole of 127.0.0.0/8 is loopback, not just 127.0.0.1.
    matches!(ipv4_octets(host), Some([127, _, _, _]))
}

/// Whether a bare host is on a private network, which is somebody's own but not this machine.
fn is_private_host(host: &str) -> bool {
    // `.local` is mDNS: a name only resolvable on the local link.
    let lower = host.to_ascii_lowercase();
    if lower.ends_with(".local") {
        return true;
    }
    if let Some([a, b, _, _]) = ipv4_octets(host) {
        return a == 10
            || (a == 172 && (16..=31).contains(&b))
            || (a == 192 && b == 168)
            // 169.254.0.0/16, what a host gives itself with no DHCP.
            || (a == 169 && b == 254);
    }
    // IPv6: `fc00::/7` is unique-local, `fe80::/10` link-local. Compared on the first hextet,
    // which is what those prefixes constrain.
    if let Some(first) = ipv6_first_hextet(host) {
        return (0xfc00..=0xfdff).contains(&first) || (0xfe80..=0xfebf).contains(&first);
    }
    false
}

/// A host read as a dotted-quad IPv4 address, or `None` if it is not one.
fn ipv4_octets(host: &str) -> Option<[u8; 4]> {
    let mut parts = host.split('.');
    let mut octets = [0u8; 4];
    for octet in &mut octets {
        // No leading zeros: `127.0.0.01` is not a spelling this should recognise, and a parser
        // that accepted it would differ from whatever the browser does with it.
        let part = parts.next()?;
        if part.len() > 1 && part.starts_with('0') {
            return None;
        }
        *octet = part.parse().ok()?;
    }
    parts.next().is_none().then_some(octets)
}

/// The first hextet of a host read as an IPv6 address, or `None` if it is not one.
fn ipv6_first_hextet(host: &str) -> Option<u16> {
    if !host.contains(':') {
        return None;
    }
    let first = host.split(':').next()?;
    if first.is_empty() {
        // `::1` and friends: the leading hextets are zero.
        return Some(0);
    }
    u16::from_str_radix(first, 16).ok()
}

/// Whether the authority names this machine's loopback interface, and nothing else. Compared
/// against the whole host so `localhost.evil.test` is not mistaken for `localhost`.
fn is_loopback(rest: &str) -> bool {
    // The authority is read by `host_of`, shared with the terminal classifier so there is one
    // place that knows where a host ends. The *match* stays narrower than `is_loopback_host`:
    // widening the Git view's rule is not this entry point's business.
    matches!(host_of(rest), "localhost" | "127.0.0.1" | "::1")
}

pub fn open_in_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        // `explorer` treats an http(s) argument as "open this URL in the default browser" --
        // the same mechanism `reveal_in_os_explorer` already relies on for opening a path.
        // One process created at a time, Yavin-wide: see `process::creating_a_process`. A
        // process started here inherits nothing of its own, but it would inherit another
        // thread's pipes if it were created in the moment those are marked inheritable.
        let _creating = ide_workspace::process::creating_a_process();
        Command::new("explorer")
            .arg(url)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[tauri::command]
pub async fn open_external_url(url: String) -> Result<(), String> {
    if !is_openable_web_url(&url) {
        return Err("Only a plain https:// URL may be opened".into());
    }
    tauri::async_runtime::spawn_blocking(move || open_in_browser(&url))
        .await
        .map_err(|e| e.to_string())?
}

/// Opens a link a program printed into a terminal (TERM-8.1).
///
/// Beside `open_external_url` rather than replacing it. The Git view's URL comes from repository
/// content with no user gesture behind it, so it keeps the strict rule; a terminal link is
/// clicked, which is a gesture, and the user can be shown where it goes and asked.
///
/// `confirmed` records that Yavin showed the whole URL and the user agreed. It is trusted
/// because it can only come from a click in Yavin's own UI -- but it is not trusted to make an
/// unopenable URL openable: a refused scheme or spelling is refused whatever it says, and a
/// kind that needs no confirmation ignores it.
/// What `open_terminal_link` would hand the launcher, or why it would not.
///
/// Separate from the command so the decision can be tested without starting a browser: the
/// command's remaining job is the `spawn_blocking` around `open_in_browser`.
fn terminal_link_target(url: &str, confirmed: bool) -> Result<String, String> {
    let kind = classify_terminal_link(url);
    let Some(target) = kind.target() else {
        return Err("That link cannot be opened from Yavin.".into());
    };
    if kind.needs_confirmation() && !confirmed {
        // The renderer asks before calling, so reaching this means the two classifications
        // disagreed -- the paired test table exists to keep that from happening. Refusing is the
        // safe side of a disagreement, and the renderer is not the thing that gets to decide
        // whether the user was asked.
        return Err("That link needs to be confirmed before it can be opened.".into());
    }
    Ok(target.to_string())
}

#[tauri::command]
pub async fn open_terminal_link(url: String, confirmed: bool) -> Result<(), String> {
    let target = terminal_link_target(&url, confirmed)?;
    tauri::async_runtime::spawn_blocking(move || open_in_browser(&target))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kinds, as a short tag, so the table below reads as a table.
    fn kind_of(url: &str) -> &'static str {
        match classify_terminal_link(url) {
            LinkKind::Loopback { .. } => "loopback",
            LinkKind::PrivateNetwork { .. } => "private",
            LinkKind::Unencrypted { .. } => "unencrypted",
            LinkKind::Secure { .. } => "secure",
            LinkKind::Refused => "refused",
        }
    }

    /// The table this shares with `src/services/terminalLinks.test.ts`. The two classifiers are
    /// deliberately separate -- native decides, the frontend decides what to underline and what
    /// to ask -- and this table is the only thing keeping them in step. Change one, change both.
    const TABLE: &[(&str, &str)] = &[
        // Loopback: this machine, opened without asking.
        ("http://localhost:5173/", "loopback"),
        ("http://127.0.0.1:8080", "loopback"),
        ("http://127.1.2.3:8080", "loopback"),
        ("http://[::1]:3000/path", "loopback"),
        ("http://0.0.0.0:8000", "loopback"),
        // Not loopback: the host is a different host that merely starts the same way.
        ("http://localhost.evil.test", "unencrypted"),
        ("http://127.0.0.1.evil.test", "unencrypted"),
        // A private network: somebody's own, but not this machine.
        ("http://192.168.1.20:5173", "private"),
        ("http://10.0.0.5/app", "private"),
        ("http://172.16.0.1", "private"),
        ("http://172.31.255.254", "private"),
        ("http://169.254.1.1", "private"),
        ("http://printer.local", "private"),
        ("http://Printer.LOCAL/status", "private"),
        ("http://[fd00::1]:8080", "private"),
        ("http://[fe80::1]/", "private"),
        // 172.15 and 172.32 are outside RFC 1918's 172.16/12.
        ("http://172.15.0.1", "unencrypted"),
        ("http://172.32.0.1", "unencrypted"),
        // Any other plain-http host.
        ("http://example.com", "unencrypted"),
        ("http://example.com:8080/a?b=1#c", "unencrypted"),
        // https, to anywhere.
        ("https://github.com/owner/repo", "secure"),
        ("https://192.168.1.20/", "secure"),
        ("https://localhost:5173/", "secure"),
        // Refused, whatever the user agrees to.
        ("file:///C:/Windows/System32/cmd.exe", "refused"),
        ("javascript:alert(1)", "refused"),
        ("vscode://x", "refused"),
        ("mailto:someone@example.com", "refused"),
        ("//host/share", "refused"),
        ("\\\\host\\share\\x.exe", "refused"),
        ("http://", "refused"),
        ("", "refused"),
        // A comma would let `explorer.exe` open a second target.
        ("http://example.com/a,b", "refused"),
        ("https://example.com/a,\\\\host\\share", "refused"),
        // Whitespace, quotes, backslashes and pipes: no business in a web URL.
        ("http://example.com/a b", "refused"),
        ("http://example.com/a\"b", "refused"),
        ("http://example.com/a|b", "refused"),
        ("http://-dash.example.com", "refused"),
    ];

    #[test]
    fn a_terminal_link_is_classified_by_where_it_leads() {
        for (url, expected) in TABLE {
            assert_eq!(&kind_of(url), expected, "classifying {url}");
        }
    }

    #[test]
    fn an_over_long_url_is_refused_at_the_same_cap_as_the_native_scanner() {
        let long = format!("http://example.com/{}", "a".repeat(2048));
        assert_eq!(kind_of(&long), "refused");
        // At the cap exactly: still a link.
        let at_cap = format!("http://example.com/{}", "a".repeat(2048 - 19));
        assert_eq!(at_cap.len(), 2048);
        assert_eq!(kind_of(&at_cap), "unencrypted");
    }

    #[test]
    fn a_bind_address_is_opened_as_localhost_because_it_is_not_a_destination() {
        // `0.0.0.0` means "listening on every interface". Browsers differ on what they do with
        // it, and the one place it certainly reaches from here is `localhost`.
        let kind = classify_terminal_link("http://0.0.0.0:8000/app?x=1");
        assert_eq!(kind.target(), Some("http://localhost:8000/app?x=1"));
        assert!(!kind.needs_confirmation());
        // Only the host is rewritten, not a later occurrence in the path.
        assert_eq!(
            classify_terminal_link("http://0.0.0.0:8000/0.0.0.0").target(),
            Some("http://localhost:8000/0.0.0.0")
        );
    }

    #[test]
    fn what_needs_confirming_is_what_could_be_somebody_else_s_machine() {
        for asked in [
            "http://192.168.1.20:5173",
            "http://printer.local",
            "http://example.com",
        ] {
            assert!(
                classify_terminal_link(asked).needs_confirmation(),
                "should ask: {asked}"
            );
        }
        for silent in [
            "http://localhost:5173/",
            "http://0.0.0.0:8000",
            "https://github.com/x",
        ] {
            assert!(
                !classify_terminal_link(silent).needs_confirmation(),
                "should not ask: {silent}"
            );
        }
        assert!(!LinkKind::Refused.needs_confirmation());
        assert_eq!(LinkKind::Refused.target(), None);
    }

    #[test]
    fn the_launcher_decides_whether_the_user_was_asked_not_the_renderer() {
        // A kind that needs confirming is refused without it, however the call was made. The
        // renderer asks first, so this is the disagreement case -- and refusing is the safe side.
        for asked in [
            "http://192.168.1.20:5173",
            "http://printer.local",
            "http://example.com",
        ] {
            let refused = terminal_link_target(asked, false).unwrap_err();
            assert!(refused.contains("confirmed"), "{asked}: {refused}");
            assert_eq!(terminal_link_target(asked, true).as_deref(), Ok(asked));
        }
        // A kind that needs no confirming ignores the flag entirely.
        for silent in ["http://localhost:5173/", "https://github.com/x"] {
            assert_eq!(terminal_link_target(silent, false).as_deref(), Ok(silent));
            assert_eq!(terminal_link_target(silent, true).as_deref(), Ok(silent));
        }
        // And agreement does not make a refused URL openable: the flag only ever says that the
        // user saw the URL, never that the rule should be relaxed.
        for never in [
            "file:///C:/Windows/System32/cmd.exe",
            "javascript:alert(1)",
            "http://example.com/a,b",
        ] {
            let refused = terminal_link_target(never, true).unwrap_err();
            assert!(refused.contains("cannot be opened"), "{never}: {refused}");
        }
        // The rewritten bind address is what the launcher gets, not what was clicked.
        assert_eq!(
            terminal_link_target("http://0.0.0.0:8000/", false).as_deref(),
            Ok("http://localhost:8000/")
        );
    }

    #[test]
    fn the_userinfo_trick_does_not_smuggle_a_host_past_the_classification() {
        // `http://localhost@evil.test/` goes to `evil.test`: the host is what follows the last
        // `@`, which is why `host_of` takes the last segment rather than the first.
        assert_eq!(kind_of("http://localhost@evil.test/"), "unencrypted");
        assert_eq!(kind_of("http://evil.test@127.0.0.1/"), "loopback");
        // A leading-zero octet is not an address this recognises, because a browser may read it
        // as octal and reach a different host than the one it appears to name.
        assert_eq!(kind_of("http://127.0.0.01/"), "unencrypted");
        assert_eq!(kind_of("http://192.168.01.1/"), "unencrypted");
    }

    #[test]
    fn the_strict_rule_refuses_everything_the_terminal_rule_refuses() {
        // Two entry points, one spelling rule: the Git view's URL comes from repository content
        // with no gesture behind it, so it may reach *fewer* hosts -- but it must never accept a
        // spelling the terminal rule rejects as dangerous to hand to the launcher.
        for (url, expected) in TABLE {
            if *expected == "refused" {
                assert!(
                    !is_openable_web_url(url),
                    "the strict rule must refuse it too: {url}"
                );
            }
        }
        // And the strict rule still refuses the plain-http hosts the terminal rule allows with
        // confirmation -- that difference is the point of having two.
        for asked in ["http://192.168.1.20:5173", "http://example.com"] {
            assert!(!is_openable_web_url(asked), "still strict about: {asked}");
        }
    }

    #[test]
    fn only_a_plain_https_url_can_be_handed_to_the_os_browser_launcher() {
        for good in [
            "https://github.com/owner/repo/commit/abc123",
            "https://git.example.com:8443/o/r/commit/abc",
            "https://host.test/path?query=1#frag",
            "https://localhost:5173/",
        ] {
            assert!(is_openable_web_url(good), "should be openable: {good}");
        }
        // Plain http is allowed to the loopback address only, so the Ports view can open a
        // local dev server -- which is essentially never served over TLS.
        for good in [
            "http://localhost:5173/",
            "http://127.0.0.1:8080",
            "http://[::1]:3000/path",
        ] {
            assert!(is_openable_web_url(good), "loopback http: {good}");
        }
        for bad in [
            "",
            "http://github.com/x",
            // Not loopback, however much the name looks like it.
            "http://localhost.evil.test/x",
            "http://127.0.0.1.evil.test/x",
            "http://evil.test/?x=localhost",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://",
            // explorer.exe has historically split on commas, which would open a second,
            // attacker-chosen target -- here a UNC path (NTLM leak / program launch).
            "https://ok.test/x,\\\\10.0.0.1\\share\\evil.exe",
            "https://ok.test/x\\..\\..\\evil",
            "https://ok.test/a b",
            "https://ok.test/x\nhttps://evil.test",
            "https://ok.test/\"quoted\"",
            "https://-badhost/x",
        ] {
            assert!(!is_openable_web_url(bad), "should be refused: {bad}");
        }
        // Length is bounded so a pathological URL cannot be handed to the launcher.
        assert!(!is_openable_web_url(&format!(
            "https://ok.test/{}",
            "a".repeat(4096)
        )));
    }
}
