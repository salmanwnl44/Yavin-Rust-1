//! EXT-31: extension webviews -- tokens, paths, the policy, the page, files, ownership.

use super::*;
use crate::test_scratch::Scratch;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const OTHER: &str = "fedcba9876543210fedcba9876543210";

fn temp(name: &str) -> Scratch {
    let dir = std::env::temp_dir().join(format!("yavin-webview-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Scratch::new(dir)
}

/// An extension copy with a media folder, a script, and a secret beside the copy. The folder
/// the copy is in comes back with it, so that it goes away when the test ends.
fn copy(name: &str) -> (Scratch, PathBuf) {
    let dir = temp(name);
    let copy = dir.join("copy");
    std::fs::create_dir_all(copy.join("extension/media")).unwrap();
    std::fs::write(copy.join("extension/media/app.js"), "console.log(1)").unwrap();
    std::fs::write(copy.join("extension/media/logo.svg"), "<svg/>").unwrap();
    std::fs::write(copy.join("extension/package.json"), "{}").unwrap();
    std::fs::write(dir.join("secret.txt"), "outside the copy").unwrap();
    (dir, copy)
}

fn request(path: &str) -> Request<Vec<u8>> {
    Request::builder()
        .uri(format!("{ORIGIN}{path}"))
        .body(Vec::new())
        .unwrap()
}

fn body(response: &Response<Vec<u8>>) -> String {
    String::from_utf8_lossy(response.body()).into_owned()
}

#[test]
fn tokens_and_relative_paths_are_strict() {
    assert!(token_ok(TOKEN));
    for bad in [
        "",
        "0123",
        &TOKEN.to_uppercase(),
        &format!("{TOKEN}0"),
        "0123456789abcdef0123456789abcdeg",
        "../3456789abcdef0123456789abcdef",
    ] {
        assert!(!token_ok(bad), "{bad}");
    }
    for ok in ["", "extension", "extension/media", "a.b/c-d_e"] {
        assert!(relative_ok(ok), "{ok}");
    }
    for bad in [
        "/extension",
        "extension/../..",
        "..",
        "a//b",
        "./a",
        "C:/Windows",
        "c:a",
        "a\\b",
        "a/\u{0}b",
        &"x".repeat(401),
    ] {
        assert!(!relative_ok(bad), "{bad}");
    }
}

#[test]
fn the_policy_allows_nothing_from_the_network_and_scripts_only_when_enabled() {
    let on = csp(true);
    for part in [
        "default-src 'none'",
        &format!("script-src {ORIGIN} 'unsafe-inline'"),
        "connect-src 'none'",
        "frame-src 'none'",
        "worker-src 'none'",
        "object-src 'none'",
        "form-action 'none'",
        "base-uri 'none'",
        &format!("img-src {ORIGIN} data: blob:"),
        // A peer connection is not a fetch, so no fetch directive governs it.
        "webrtc 'block'",
    ] {
        assert!(on.contains(part), "{part}: {on}");
    }
    // No source wider than the webview origin: no scheme-wide or wildcard source anywhere.
    for source in on.split([' ', ';']).filter(|s| !s.is_empty()) {
        assert!(
            !matches!(source, "*" | "http:" | "https:" | "ws:" | "wss:") && !source.contains("*"),
            "{source}: {on}"
        );
    }
    assert!(!on.contains("unsafe-eval"));
    assert!(csp(false).contains("script-src 'none'"));
}

/// Markup that reaches the network on its own -- a name looked up, a connection opened, a page
/// fetched ahead of time -- is not served, whether or not the panel runs scripts. The panel's
/// own policy, which can only narrow what it is served with, stays.
#[test]
fn markup_that_reaches_the_network_by_itself_is_not_served() {
    let html = concat!(
        "<!DOCTYPE html><html><head>",
        "<meta http-equiv=\"Content-Security-Policy\" content=\"script-src 'none'\">",
        "<LINK REL=DNS-PREFETCH HREF=\"//secrets.evil.test\">",
        "<link rel=\"preconnect\" href=\"https://evil.test\">",
        "<link rel='prefetch' href='https://evil.test/x'>",
        "<link rel=\"prerender\" href=\"https://evil.test/y\">",
        "<link rel=\"preload\" as=\"font\" href=\"https://evil.test/f\">",
        "<link rel=\"stylesheet\" href=\"style.css\">",
        "<meta http-equiv=\"refresh\" content=\"0;url=https://evil.test\">",
        "</head><body>text</body></html>"
    );
    for scripts in [true, false] {
        let out = with_bootstrap(html, None, scripts);
        let lower = out.to_ascii_lowercase();
        for gone in [
            "dns-prefetch",
            "preconnect",
            "prefetch",
            "prerender",
            "preload",
            "evil.test",
        ] {
            assert!(!lower.contains(gone), "{gone} is still served: {out}");
        }
        assert!(
            lower.contains("<link rel=\"stylesheet\" href=\"style.css\">"),
            "a stylesheet of its own stays: {out}"
        );
        assert!(
            lower.contains("content-security-policy"),
            "the panel's own policy stays: {out}"
        );
        assert!(lower.contains("text"), "its content stays: {out}");
    }
}

#[test]
fn the_bootstrap_comes_first_before_the_extensions_own_policy() {
    let html = r#"<!DOCTYPE html><html lang="en"><head><meta http-equiv="Content-Security-Policy" content="script-src 'nonce-abc'"><title>t</title></head><body><header>h</header></body></html>"#;
    let out = with_bootstrap(html, None, true);
    let script = out.find("<script>").unwrap();
    assert!(script > out.find("<head>").unwrap(), "inside <head>");
    assert!(
        script < out.find("<meta http-equiv").unwrap(),
        "before the extension's own policy, which applies only after it"
    );
    assert!(out.contains("acquireVsCodeApi"));
    assert!(out.ends_with("</body></html>"), "the rest unchanged");
    // `<header>` is not `<head>`; without a head, after `<html>`; without either, after the doctype.
    let no_head = with_bootstrap(
        "<!doctype html><html><body><header>x</header></body></html>",
        None,
        true,
    );
    assert!(no_head.find("<script>").unwrap() < no_head.find("<body>").unwrap());
    assert!(no_head.starts_with("<!doctype html><html><script>"));
    let bare = with_bootstrap("<!DOCTYPE html><p>hi</p>", None, true);
    assert!(bare.starts_with("<!DOCTYPE html><script>"), "{bare}");
    let fragment = with_bootstrap("<p>hi</p>", None, true);
    assert!(fragment.starts_with("<script>"));
    // Scripts off: the HTML as given, no bootstrap.
    assert_eq!(with_bootstrap(html, None, false), html);
}

#[test]
fn saved_state_cannot_close_the_bootstrap_script() {
    let state = r#"{"note":"</script><script>alert(1)</script>"}"#;
    let out = with_bootstrap("<html><head></head></html>", Some(state), true);
    assert_eq!(
        out.matches("</script>").count(),
        1,
        "only the bootstrap's own end"
    );
    assert!(out.contains(r#"\u003c/script>\u003cscript>alert(1)\u003c/script>"#));
    assert!(with_bootstrap("<html><head></head></html>", None, true).contains("let state = null;"));
}

#[test]
fn a_panel_is_bound_once_to_its_window_and_extension_and_bounded() {
    let webviews = Webviews::default();
    let (_folder, c) = copy("bind");
    let open = |window: &str, token: &str, html: String, state: Option<String>| {
        webviews.open(
            window,
            token,
            "acme.web",
            c.clone(),
            html,
            state,
            true,
            None,
        )
    };
    open("main", TOKEN, "<p>1</p>".into(), None).unwrap();
    let error = open("main", TOKEN, "<p>2</p>".into(), None).unwrap_err();
    assert!(error.contains("already in use"), "{error}");
    let error = open("other", TOKEN, "<p>2</p>".into(), None).unwrap_err();
    assert!(
        error.contains("already in use"),
        "another window cannot take it either"
    );
    assert!(open("main", "nope", String::new(), None)
        .unwrap_err()
        .contains("32 hexadecimal"));
    assert!(open("main", OTHER, "x".repeat(MAX_HTML + 1), None)
        .unwrap_err()
        .starts_with("TooLarge"));
    assert!(open(
        "main",
        OTHER,
        String::new(),
        Some("x".repeat(MAX_STATE + 1))
    )
    .unwrap_err()
    .starts_with("TooLarge"));
    assert!(open("main", OTHER, String::new(), Some("not json".into()))
        .unwrap_err()
        .contains("JSON"));
    let error = webviews
        .open(
            "main",
            OTHER,
            "acme.web",
            c.clone(),
            String::new(),
            None,
            true,
            Some(vec!["../x".into()]),
        )
        .unwrap_err();
    assert!(error.contains("resource roots"), "{error}");
    // Only its own window updates or closes it.
    assert!(webviews
        .update("other", TOKEN, Some("<p>x</p>".into()), None, None, None)
        .unwrap_err()
        .starts_with("UnknownWebview"));
    webviews.close("other", TOKEN);
    assert!(
        body(&webviews.respond("main", &request(&format!("/{TOKEN}/index.html"))))
            .contains("<p>1</p>")
    );
    webviews
        .update(
            "main",
            TOKEN,
            Some("<p>new</p>".into()),
            Some(Some(r#"{"n":1}"#.into())),
            None,
            None,
        )
        .unwrap();
    let page = body(&webviews.respond("main", &request(&format!("/{TOKEN}/index.html"))));
    assert!(page.contains("<p>new</p>") && page.contains(r#"let state = {"n":1};"#));
    // Scripts turned off later: no bootstrap, a policy with no scripts; roots narrowed later too.
    webviews
        .update(
            "main",
            TOKEN,
            None,
            None,
            Some(false),
            Some(vec!["extension/media".into()]),
        )
        .unwrap();
    let off = webviews.respond("main", &request(&format!("/{TOKEN}/index.html")));
    assert!(!body(&off).contains("acquireVsCodeApi"));
    assert!(off.headers()["Content-Security-Policy"]
        .to_str()
        .unwrap()
        .contains("script-src 'none'"));
    assert_eq!(
        webviews
            .respond(
                "main",
                &request(&format!("/{TOKEN}/res/extension/package.json"))
            )
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(webviews
        .update("main", TOKEN, None, None, None, Some(vec!["../out".into()]))
        .unwrap_err()
        .contains("resource roots"));
    assert!(page.contains("<p>new</p>") && page.contains(r#"let state = {"n":1};"#));
    webviews.close("main", TOKEN);
    assert_eq!(
        webviews
            .respond("main", &request(&format!("/{TOKEN}/index.html")))
            .status(),
        StatusCode::NOT_FOUND
    );
    // At most MAX_PANELS in a window; another window has its own count.
    for i in 0..MAX_PANELS {
        open("main", &format!("{i:032x}"), String::new(), None).unwrap();
    }
    let error = open("main", OTHER, String::new(), None).unwrap_err();
    assert!(error.starts_with("TooMany"), "{error}");
    open("second", OTHER, String::new(), None).unwrap();
    // An extension's panels go with it; a window's with it.
    webviews.close_all("main", Some("someone.else"));
    assert_eq!(webviews.count("main"), MAX_PANELS);
    webviews.close_all("main", Some("acme.web"));
    assert_eq!(webviews.count("main"), 0);
    webviews.window_closed("second");
    assert_eq!(webviews.count("second"), 0);
}

#[test]
fn a_page_is_served_only_to_its_window_with_its_policy() {
    let webviews = Webviews::default();
    let (_folder, c) = copy("serve");
    webviews
        .open(
            "main",
            TOKEN,
            "acme.web",
            c,
            "<html><head></head><body>hi</body></html>".into(),
            None,
            true,
            None,
        )
        .unwrap();
    let page = webviews.respond("main", &request(&format!("/{TOKEN}/index.html")));
    assert_eq!(page.status(), StatusCode::OK);
    assert_eq!(page.headers()["Content-Security-Policy"], csp(true));
    assert_eq!(page.headers()["X-Content-Type-Options"], "nosniff");
    assert_eq!(page.headers()["Cache-Control"], "no-store");
    assert!(body(&page).contains("acquireVsCodeApi"));
    for (window, path) in [
        ("other", format!("/{TOKEN}/index.html")),
        ("main", format!("/{OTHER}/index.html")),
        ("main", "/not-a-token/index.html".to_string()),
        ("main", format!("/{TOKEN}/other.html")),
        ("main", format!("/{TOKEN}/")),
    ] {
        assert_eq!(
            webviews.respond(window, &request(&path)).status(),
            StatusCode::NOT_FOUND,
            "{window} {path}"
        );
    }
}

#[test]
fn files_come_only_from_inside_the_copy_and_its_roots() {
    let webviews = Webviews::default();
    let (_folder, c) = copy("files");
    webviews
        .open(
            "main",
            TOKEN,
            "acme.web",
            c.clone(),
            String::new(),
            None,
            true,
            Some(vec!["extension/media".into()]),
        )
        .unwrap();
    let get = |path: &str| webviews.respond("main", &request(&format!("/{TOKEN}/res/{path}")));
    let script = get("extension/media/app.js");
    assert_eq!(script.status(), StatusCode::OK);
    assert_eq!(
        script.headers()["Content-Type"],
        "text/javascript; charset=utf-8"
    );
    assert_eq!(body(&script), "console.log(1)");
    assert_eq!(
        get("extension/media/logo.svg").headers()["Content-Type"],
        "image/svg+xml"
    );
    assert_eq!(
        get("extension/media/log%6F.svg").status(),
        StatusCode::OK,
        "percent-encoded"
    );
    for (path, status) in [
        ("extension/package.json", StatusCode::FORBIDDEN),
        ("extension/media/../package.json", StatusCode::FORBIDDEN),
        ("extension/media/%2E%2E/package.json", StatusCode::FORBIDDEN),
        (
            "extension/media/..%2F..%2F..%2Fsecret.txt",
            StatusCode::FORBIDDEN,
        ),
        ("../secret.txt", StatusCode::FORBIDDEN),
        ("C:/Windows/win.ini", StatusCode::FORBIDDEN),
        ("extension/media\\app.js", StatusCode::FORBIDDEN),
        ("extension/media/missing.js", StatusCode::NOT_FOUND),
        ("extension/media", StatusCode::NOT_FOUND),
        ("extension/media/%zz", StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(get(path).status(), status, "{path}");
    }
    // With no roots declared, the whole copy -- and still nothing outside it.
    let all = Webviews::default();
    all.open(
        "main",
        OTHER,
        "acme.web",
        c.clone(),
        String::new(),
        None,
        true,
        None,
    )
    .unwrap();
    let get = |path: &str| all.respond("main", &request(&format!("/{OTHER}/res/{path}")));
    assert_eq!(get("extension/package.json").status(), StatusCode::OK);
    assert_eq!(get("../secret.txt").status(), StatusCode::FORBIDDEN);
    // Larger than a webview's file may be: refused.
    std::fs::write(
        c.join("extension/big.bin"),
        vec![0u8; MAX_RESOURCE as usize + 1],
    )
    .unwrap();
    assert_eq!(
        get("extension/big.bin").status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[cfg(windows)]
#[test]
fn a_link_inside_the_copy_that_leads_out_of_it_is_not_followed() {
    let (_folder, c) = copy("link");
    let outside = c.parent().unwrap().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("x.txt"), "outside").unwrap();
    // A junction needs no privilege; if it cannot be made, there is nothing to check.
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(c.join("extension").join("out"))
        .arg(&outside)
        .output()
        .is_ok_and(|o| o.status.success());
    if !made {
        return;
    }
    let result = read_resource(&c, None, "extension/out/x.txt");
    assert_eq!(result.err(), Some(StatusCode::FORBIDDEN));
}

/// A named root is a folder. No roots at all is the default -- the copy itself, as VS Code's
/// default is the extension's own folder -- but a root that is named bounds what is served, and
/// the empty string names nothing.
#[test]
fn a_named_root_bounds_what_is_served() {
    let (_folder, c) = copy("roots");
    std::fs::create_dir_all(c.join("extension").join("media")).unwrap();
    std::fs::create_dir_all(c.join("extension").join("secret")).unwrap();
    std::fs::write(c.join("extension/media/in.txt"), "served").unwrap();
    std::fs::write(c.join("extension/secret/out.txt"), "not served").unwrap();

    // Named: inside it is served, outside it is not.
    let roots = vec!["extension/media".to_string()];
    assert_eq!(
        read_resource(&c, Some(&roots), "extension/media/in.txt").map(|(bytes, _)| bytes),
        Ok(b"served".to_vec())
    );
    assert_eq!(
        read_resource(&c, Some(&roots), "extension/secret/out.txt").err(),
        Some(StatusCode::FORBIDDEN)
    );

    // The empty string is not a root: naming it serves no more than naming nothing with it.
    let with_empty = vec![String::new(), "extension/media".to_string()];
    assert_eq!(
        read_resource(&c, Some(&with_empty), "extension/secret/out.txt").err(),
        Some(StatusCode::FORBIDDEN),
        "an empty root is not every root"
    );
    assert!(read_resource(&c, Some(&with_empty), "extension/media/in.txt").is_ok());

    // And with no roots given at all, the copy is the root.
    assert!(read_resource(&c, None, "extension/secret/out.txt").is_ok());

    // An empty list given, though, names nowhere, so nothing is served -- not even a file at the
    // copy root, which "no roots" would have served (EXT-6.2). The two used to be one value.
    let none_at_all: Vec<String> = vec![];
    assert_eq!(
        read_resource(&c, Some(&none_at_all), "extension/secret/out.txt").err(),
        Some(StatusCode::FORBIDDEN),
        "an empty list of roots is nowhere, not everywhere"
    );
    assert_eq!(
        read_resource(&c, Some(&none_at_all), "extension/media/in.txt").err(),
        Some(StatusCode::FORBIDDEN)
    );
    // And a list of nothing but the empty string is the same: it names no folder either.
    let only_empty = vec![String::new()];
    assert_eq!(
        read_resource(&c, Some(&only_empty), "extension/media/in.txt").err(),
        Some(StatusCode::FORBIDDEN)
    );
}

#[test]
fn a_frame_may_navigate_only_to_a_live_panels_page() {
    let (_folder, page) = copy("nav");
    let webviews = Webviews::default();
    webviews
        .open(
            "main",
            TOKEN,
            "acme.web",
            page,
            String::new(),
            None,
            true,
            None,
        )
        .unwrap();
    for ok in [
        format!("{ORIGIN}/{TOKEN}/index.html"),
        format!("{ORIGIN}/{TOKEN}/index.html?x=1"),
        format!("{ORIGIN}/{TOKEN}/index.html#top"),
        "about:blank".into(),
        "about:srcdoc".into(),
    ] {
        assert!(webviews.navigation_allowed(&ok), "{ok}");
    }
    for bad in [
        "https://example.com/".to_string(),
        "http://tauri.localhost/".into(),
        "http://ipc.localhost/plugin".into(),
        "file:///C:/Windows/win.ini".into(),
        "javascript:alert(1)".into(),
        "data:text/html,<p>x</p>".into(),
        format!("{ORIGIN}/{OTHER}/index.html"),
        format!("{ORIGIN}/{TOKEN}/res/extension/media/app.js"),
        format!("{ORIGIN}.evil.com/{TOKEN}/index.html"),
        format!("{ORIGIN}/{TOKEN}"),
    ] {
        assert!(!webviews.navigation_allowed(&bad), "{bad}");
    }
    webviews.close("main", TOKEN);
    assert!(!webviews.navigation_allowed(&format!("{ORIGIN}/{TOKEN}/index.html")));
}

#[test]
fn files_are_served_with_their_types() {
    for (path, kind) in [
        ("a.js", "text/javascript; charset=utf-8"),
        ("a.CSS", "text/css; charset=utf-8"),
        ("a.svg", "image/svg+xml"),
        ("a.woff2", "font/woff2"),
        ("a.exe", "application/octet-stream"),
        ("noext", "application/octet-stream"),
    ] {
        assert_eq!(content_type(path), kind, "{path}");
    }
}

#[test]
fn only_a_get_for_the_webview_origin_is_answered() {
    let (_folder, page) = copy("origin");
    let webviews = Webviews::default();
    webviews
        .open(
            "main",
            TOKEN,
            "acme.web",
            page,
            "<p>x</p>".into(),
            None,
            true,
            None,
        )
        .unwrap();
    let ask = |method: &str, uri: String| {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Vec::new())
            .unwrap();
        webviews.respond("main", &request).status()
    };
    assert_eq!(
        ask("GET", format!("{ORIGIN}/{TOKEN}/index.html")),
        StatusCode::OK
    );
    for (method, uri) in [
        ("POST", format!("{ORIGIN}/{TOKEN}/index.html")),
        (
            "GET",
            format!("http://yavin-webview.invalid/{TOKEN}/index.html"),
        ),
        (
            "GET",
            format!("https://yavin-webview.invalid.evil.com/{TOKEN}/index.html"),
        ),
        ("GET", format!("https://other.invalid/{TOKEN}/index.html")),
    ] {
        assert_eq!(
            ask(method, uri.clone()),
            StatusCode::NOT_FOUND,
            "{method} {uri}"
        );
    }
    // And the preflight of a GET, which is answered rather than refused (EXT-6.1).
    assert_eq!(
        ask(
            "OPTIONS",
            format!("{ORIGIN}/{TOKEN}/res/extension/media/app.js")
        ),
        StatusCode::NO_CONTENT
    );
}

// --- EXT-6.1: the opaque-origin frame can fetch what it is served ----------------------------

/// A panel of the shared fixture, with a font added, ready to be fetched from.
fn served(name: &str) -> (Scratch, Webviews) {
    let (folder, page) = copy(name);
    std::fs::write(page.join("extension/media/body.woff2"), b"\x77\x4f\x46\x32").unwrap();
    let webviews = Webviews::default();
    webviews
        .open(
            "main",
            TOKEN,
            "acme.web",
            page,
            "<p>x</p>".into(),
            None,
            true,
            // `None`, not `vec![]`: an absent root list means the copy's own folder, and an
            // empty one means nothing at all (EXT-6.2). This helper wants the former.
            None,
        )
        .unwrap();
    (folder, webviews)
}

/// EXT-6.1: a resource says the opaque origin may read it.
///
/// The frame is `<iframe sandbox="allow-scripts">`, so its origin is `null` and every fetch it
/// makes is cross-origin -- a module script, a `crossorigin` font, an image read into a canvas.
/// Without the header the bytes are served and then thrown away by the frame, which is the worst
/// of both: the read happened, and the frame cannot use it or say why.
#[test]
fn a_resource_allows_the_frames_opaque_origin() {
    let (_folder, webviews) = served("ext61-allow");
    for file in [
        "extension/media/app.js",
        "extension/media/logo.svg",
        "extension/media/body.woff2",
    ] {
        let answer = webviews.respond("main", &request(&format!("/{TOKEN}/res/{file}")));
        assert_eq!(answer.status(), StatusCode::OK, "{file}");
        assert_eq!(
            answer
                .headers()
                .get("Access-Control-Allow-Origin")
                .and_then(|value| value.to_str().ok()),
            // `null`, not `*`: the frame's origin is the only one being allowed.
            Some("null"),
            "{file}"
        );
        assert_eq!(
            answer
                .headers()
                .get("Vary")
                .and_then(|value| value.to_str().ok()),
            Some("Origin"),
            "{file}"
        );
    }
}

/// EXT-6.1: the preflight of a resource fetch is answered, with no body.
///
/// A `crossorigin` font request and a module script with an unusual header preflight first, and
/// an unanswered preflight is a hard failure rather than a refusal: the fetch never happens.
#[test]
fn a_preflight_is_answered_and_echoes_what_was_asked() {
    let (_folder, webviews) = served("ext61-preflight");
    let ask = |headers: Option<&str>| {
        let mut builder = Request::builder()
            .method("OPTIONS")
            .uri(format!("{ORIGIN}/{TOKEN}/res/extension/media/body.woff2"));
        if let Some(headers) = headers {
            builder = builder.header("Access-Control-Request-Headers", headers);
        }
        webviews.respond("main", &builder.body(Vec::new()).unwrap())
    };

    let answer = ask(Some("content-type"));
    assert_eq!(answer.status(), StatusCode::NO_CONTENT);
    assert!(answer.body().is_empty(), "a preflight carries no body");
    let header = |name: &str| {
        answer
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    assert_eq!(
        header("Access-Control-Allow-Origin").as_deref(),
        Some("null")
    );
    assert_eq!(header("Vary").as_deref(), Some("Origin"));
    assert_eq!(
        header("Access-Control-Allow-Methods").as_deref(),
        Some("GET")
    );
    // Echoed, not widened: the frame is told that what it asked for is allowed.
    assert_eq!(
        header("Access-Control-Allow-Headers").as_deref(),
        Some("content-type")
    );

    // Nothing asked for, nothing allowed -- and still answered.
    let plain = ask(None);
    assert_eq!(plain.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        plain
            .headers()
            .get("Access-Control-Allow-Headers")
            .and_then(|value| value.to_str().ok()),
        Some("")
    );
}

/// EXT-6.1: answering `OPTIONS` did not open the scheme to anything else.
#[test]
fn only_a_get_and_its_preflight_are_answered() {
    let (_folder, webviews) = served("ext61-methods");
    for method in ["POST", "PUT", "DELETE", "HEAD", "PATCH", "TRACE"] {
        let request = Request::builder()
            .method(method)
            .uri(format!("{ORIGIN}/{TOKEN}/res/extension/media/app.js"))
            .body(Vec::new())
            .unwrap();
        assert_eq!(
            webviews.respond("main", &request).status(),
            StatusCode::NOT_FOUND,
            "{method}"
        );
    }
}

/// EXT-6.1: the panel document is a navigation, not a CORS fetch, and is left alone.
///
/// Adding the header there would say the opaque origin may *read* the page cross-origin, which is
/// a different and wider claim than the one the resource scheme needs to make.
#[test]
fn the_panel_document_is_not_given_the_header() {
    let (_folder, webviews) = served("ext61-page");
    let answer = webviews.respond("main", &request(&format!("/{TOKEN}/index.html")));
    assert_eq!(answer.status(), StatusCode::OK);
    assert!(
        answer
            .headers()
            .get("Access-Control-Allow-Origin")
            .is_none(),
        "the page is a navigation, not a fetch"
    );
}

// --- EXT-6.2: a window whose filter did not attach tries again -------------------------------

/// EXT-6.2: a window whose `attach` failed is asked again on the next open.
///
/// `needs_guard` claims the attaching, which is what stops two page loads of one window both
/// putting the filter on -- `attach` hands its work to `with_webview`, which runs asynchronously,
/// so a question that only reported would let both through. But the claim used to be permanent.
/// A window whose `attach` failed was marked for good, every later open was told the filter was
/// already there, and the window served nothing for the rest of its life while saying nothing
/// about why.
///
/// The failure is injected through `attach_failed`, which is the path every failure inside
/// `attach` now takes, rather than through WebView2: what is being tested is the retry, and that
/// is the same on every platform.
#[test]
fn a_window_whose_attach_failed_is_asked_again() {
    let webviews = Webviews::default();

    // The first open claims the attaching.
    assert!(webviews.needs_guard("main"), "the first open attaches");
    assert!(webviews.is_guarded("main"));
    // A second, while that one is still in flight, does not -- or the filter would go on twice
    // and two handlers would answer every request.
    assert!(
        !webviews.needs_guard("main"),
        "a second open does not attach over the first"
    );

    // Then it fails, and gives the claim back.
    webviews.attach_failed("main");
    assert!(!webviews.is_guarded("main"));
    assert!(
        webviews.needs_guard("main"),
        "the next open after a failure tries again"
    );

    // And once one succeeds -- no `attach_failed` -- it is not asked again.
    assert!(
        !webviews.needs_guard("main"),
        "a window that attached is left alone"
    );
    // Another window is its own question.
    assert!(webviews.needs_guard("other"));
}

/// EXT-6.2: a panel that named no roots serves its copy; one that named an empty list serves
/// nothing.
///
/// `Panel.roots` used to be a `Vec`, so "no roots given" and "an empty list given" were the same
/// value and got the same answer: the whole copy. They are the two cases `localResourceRoots`
/// distinguishes, and an extension that passes `[]` means it.
#[test]
fn an_empty_root_list_serves_nothing_and_no_list_serves_the_copy() {
    let (folder, page) = copy("ext62-roots");
    let webviews = Webviews::default();
    let open = |token: &str, roots: Option<Vec<String>>| {
        webviews
            .open(
                "main",
                token,
                "acme.web",
                page.clone(),
                "<p>x</p>".into(),
                None,
                true,
                roots,
            )
            .unwrap()
    };
    const EMPTY: &str = "cccccccccccccccccccccccccccccccc";
    open(TOKEN, None);
    open(EMPTY, Some(vec![]));

    let get = |token: &str, file: &str| {
        webviews
            .respond("main", &request(&format!("/{token}/res/{file}")))
            .status()
    };
    // No list: the copy is the root, as VS Code's default is the extension's own folder.
    assert_eq!(get(TOKEN, "extension/media/app.js"), StatusCode::OK);
    assert_eq!(get(TOKEN, "extension/package.json"), StatusCode::OK);
    // An empty list: nowhere, including the copy root that "no list" serves.
    assert_eq!(get(EMPTY, "extension/media/app.js"), StatusCode::FORBIDDEN);
    assert_eq!(get(EMPTY, "extension/package.json"), StatusCode::FORBIDDEN);

    // And `update` with an empty list takes a panel from everywhere to nowhere.
    webviews
        .update("main", TOKEN, None, None, None, Some(vec![]))
        .unwrap();
    assert_eq!(
        get(TOKEN, "extension/media/app.js"),
        StatusCode::FORBIDDEN,
        "an empty list through update means it too"
    );
    drop(folder);
}
