//! EXT-14: the catalog, redaction, bounds, rotation, ownership and the report.

use super::*;
use crate::test_scratch::Scratch;

fn temp(name: &str) -> Scratch {
    let dir = std::env::temp_dir().join(format!("yavin-ext14-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    Scratch::new(dir)
}

#[test]
fn every_code_yavin_produces_has_a_stable_meaning() {
    // The codes the native extension system returns (EXT-02..13): each classified, none
    // falling through to the unknown failure.
    let unknown = classify("NoSuchCode");
    for code in [
        "IntegrityFailed",
        "UnsafePackage",
        "InvalidPackage",
        "ManifestMismatch",
        "InstallFailed",
        "InstallRolledBack",
        "MarketplaceUnavailable",
        "SignatureMissing",
        "SignatureInvalid",
        "UntrustedKey",
        "KeyRevoked",
        "VerificationUnavailable",
        "PermissionDenied",
        "NotOwned",
        "NotOwner",
        "TrustRequired",
        "ExtensionDisabled",
        "DependencyMissing",
        "DependencyConflict",
        "DependencyCycle",
        "WouldBreakDependents",
        "IncompatibleApi",
        "SandboxUnavailable",
        "HostCrashedRepeatedly",
        "HostCrashed",
        "HostWatchdog",
        "TooManyRequests",
        "HostFailed",
        "SecretStorageUnavailable",
        "SecretOwnerChanged",
        "ProfileNotFound",
        "InventoryRecovered",
        "SafeMode",
    ] {
        assert_ne!(classify(code), unknown, "{code} is not in the catalog");
    }
    // Refusals and failures are told apart.
    assert!(
        classify("SignatureInvalid").refusal
            && classify("SignatureInvalid").category == Category::Trust
    );
    assert!(classify("PermissionDenied").refusal);
    assert!(
        classify("SandboxUnavailable").refusal
            && classify("SandboxUnavailable").category == Category::Sandbox
    );
    assert!(
        !classify("HostCrashed").refusal && classify("HostCrashed").category == Category::Crash
    );
    assert!(!classify("InstallRolledBack").refusal);
    assert_eq!(classify("DependencyMissing").category, Category::Dependency);
    assert_eq!(classify("IncompatibleApi").category, Category::Api);
    assert_eq!(classify("HostWatchdog").category, Category::Timeout);
    assert_eq!(
        classify("SecretStorageUnavailable").category,
        Category::Storage
    );
    assert_eq!(
        code_of("SignatureInvalid: acme.x 1.0.0 …"),
        "SignatureInvalid"
    );
    assert_eq!(code_of("a message with no code"), "Unknown");
    assert_eq!(code_of("Has Space: x"), "Unknown");
}

#[test]
fn redaction_removes_paths_credentials_and_environment() {
    let cases = [
        (
            r"cannot read C:\Users\alice\project\.env now",
            "cannot read <path> now",
        ),
        (
            "cannot read C:/Users/alice/secret.txt.",
            "cannot read <path>.",
        ),
        (r"share \\server\private\file", "share <path>"),
        ("file:///home/alice/x is gone", "<path> is gone"),
        ("/home/alice/.ssh/id_rsa leaked?", "<path> leaked?"),
        (
            "token=ghp_abcdef1234567890ABCDEF1234567890",
            "token=<redacted>",
        ),
        (
            "Authorization: Bearer abc.def.ghi",
            "Authorization: Bearer <redacted>",
        ),
        ("password:hunter2", "password=<redacted>"),
        (
            "GITHUB_TOKEN=xyz OTHER=1",
            "GITHUB_TOKEN=<redacted> OTHER=<redacted>",
        ),
        (
            "key 0123456789abcdef0123456789abcdef in use",
            "key <redacted> in use",
        ),
        ("sk-ant-api03-AbCdEf123456GhIjKl789012MnOpQr", "<redacted>"),
        (
            "see https://user:pw@example.com/path?token=abc",
            "see https://example.com/…",
        ),
        (
            "acme.hello 1.2.0 needs acme.base ^1.0.0",
            "acme.hello 1.2.0 needs acme.base ^1.0.0",
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(redact(input), expected, "{input}");
    }
    let long = "x ".repeat(2_000);
    assert!(redact(&long).chars().count() <= MAX_DETAIL + 1);
    assert!(!redact("bad\u{0}\u{7}control").contains('\u{0}'));
}

/// EXT-8: a path with a space in it loses all of itself, not its first word.
///
/// Redaction worked one whitespace-separated word at a time, so `C:\Users\John Smith\x` became
/// `<path> Smith\x` -- the rest of the folder name and the path under it stayed, in the stored
/// record and in the report a person is invited to copy. Profile folders with a space in the user
/// name are ordinary on Windows, so this was not a corner.
#[test]
fn a_path_with_a_space_is_redacted_whole() {
    for (input, expected) in [
        // The case the issue is about: a file under a profile folder with a space in its name.
        (
            r"cannot read C:\Users\John Smith\project\.env now",
            "cannot read <path> now",
        ),
        // Two spaces, and the forward-slash spelling of the same thing.
        (
            "cannot read C:/Users/John Smith/My Projects/x.ts",
            "cannot read <path>",
        ),
        // A UNC share whose folders have spaces.
        (
            r"share \\server\Team Share\the file.txt failed",
            "share <path> failed",
        ),
        // A verbatim-prefixed path (`\\?\C:\...`), which starts `\\` like a UNC one.
        (
            r"open \\?\C:\Program Files\Yavin\app.exe denied",
            "open <path> denied",
        ),
        // Quoted, with the quotes kept and the path inside gone.
        (
            "cannot read \"C:\\Users\\John Smith\\a.txt\" today",
            "cannot read \"<path>\" today",
        ),
        // A POSIX path with spaces.
        ("/home/john smith/My Files/x.rs is gone", "<path> is gone"),
        // Two paths in one message are two paths: the prose between them stops the first.
        (
            r"copy C:\a b\x.txt and C:\c d\y.txt",
            "copy <path> and <path>",
        ),
        // Prose that merely contains a colon is not a path, and is left alone.
        (
            "acme.hello 1.2.0 needs acme.base ^1.0.0",
            "acme.hello 1.2.0 needs acme.base ^1.0.0",
        ),
        // A relative path inside the extension is not absolute, so it is kept (EXT-8 asks for
        // this explicitly: it names the extension's own file, not the person's folders).
        ("out/main.js threw", "out/main.js threw"),
        ("media\\logo.svg is missing", "media\\logo.svg is missing"),
    ] {
        assert_eq!(redact(input), expected, "{input}");
    }
}

/// EXT-8: a known root tells a run where to stop, so a bare profile folder goes whole.
///
/// The shape rules cannot save every case on their own. `C:\Users\John Smith` with no file under
/// it ends on a plain word -- `Smith` holds no separator, is no file name, and nothing follows it
/// -- so nothing about its shape tells it from prose. Knowing the folder's name does.
///
/// What it becomes is still `<path>`, not a placeholder of its own: see `known_roots` for why
/// keeping the path below a root would have been a step backwards.
#[test]
fn a_known_root_tells_a_run_where_to_stop() {
    let roots = vec![
        (
            r"C:\Users\John Smith\AppData\Local".to_string(),
            "<localappdata>",
        ),
        (r"C:\Users\John Smith".to_string(), "<home>"),
    ];
    for (input, expected) in [
        // The bare folder, which the shape rules alone leave as `<path> Smith`.
        (
            r"C:\Users\John Smith could not be read",
            "<path> could not be read",
        ),
        // Reaching further in, across the space, and out the other side.
        (
            r"cache in C:\Users\John Smith\AppData\Local\Yavin is gone",
            "cache in <path> is gone",
        ),
        // Either separator, and either case: Windows reports all of these for one folder.
        (r"c:\users\john smith is full", "<path> is full"),
        ("C:/Users/John Smith is full", "<path> is full"),
        // Twice in one line is twice.
        (
            r"from C:\Users\John Smith to C:\Users\John Smith",
            "from <path> to <path>",
        ),
        // A message with no path at all is untouched.
        ("the host did not answer", "the host did not answer"),
    ] {
        assert_eq!(redact_with(input, &roots), expected, "{input}");
    }
    // A path that ends in a file needs no root to be taken whole.
    assert_eq!(
        redact_with(r"C:\Users\John Smith\a.txt", &[]),
        "<path>",
        "with no known roots, the shape rules still take a path that ends in a file"
    );
    // And the bare folder without one is the case that stays imperfect, stated honestly: nothing
    // says where it ends, so its last word survives.
    assert_eq!(
        redact_with(r"C:\Users\John Smith is full", &[]),
        "<path> Smith is full",
        "without a root to recognise it, a bare folder ending in a plain word is not whole"
    );
}

#[test]
fn records_are_bounded_deduplicated_and_rotated() {
    let dir = temp("bounds");
    let log = Diagnostics::in_folder(Some(dir.to_path_buf()));
    // A flood of the same thing: one record, counted.
    for _ in 0..1000 {
        log.record(
            Event::new("TooManyRequests", "request")
                .extension("acme.noisy")
                .window("main", 1),
        );
    }
    let seen = log.visible("main", None);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].count, 1000);
    // Many different ones: at most MAX_RECORDS kept, the newest.
    for n in 0..(MAX_RECORDS + 50) {
        log.record(Event::new("HostCrashed", "host").extension(format!("acme.e{n}")));
    }
    let seen = log.visible("main", None);
    assert_eq!(seen.len(), MAX_RECORDS);
    assert_eq!(
        seen[0].extension.as_deref(),
        Some(format!("acme.e{}", MAX_RECORDS + 49).as_str())
    );
    // The files: at most two, the current one bounded (one record past the size, at most).
    for n in 0..6000 {
        log.record(
            Event::new("HostCrashed", "host")
                .extension(format!("acme.f{n}"))
                .detail("x".repeat(300)),
        );
    }
    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(names.len() <= 2, "{names:?}");
    for name in &names {
        assert!(
            std::fs::metadata(dir.join(name)).unwrap().len() <= MAX_FILE + 4096,
            "{name}"
        );
    }
    // Read back after a restart: bounded too.
    let again = Diagnostics::in_folder(Some(dir.to_path_buf()));
    assert!(again.visible("main", None).len() <= MAX_RECORDS);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_window_sees_its_own_and_the_applications_records_only() {
    let log = Diagnostics::default();
    log.record(
        Event::new("PermissionDenied", "request")
            .extension("acme.a")
            .window("window-a", 1),
    );
    log.record(
        Event::new("PermissionDenied", "request")
            .extension("acme.b")
            .window("window-b", 2),
    );
    log.record(Event::new("SignatureInvalid", "install").extension("acme.c"));
    let a: Vec<_> = log
        .visible("window-a", None)
        .into_iter()
        .map(|r| r.extension.unwrap())
        .collect();
    assert_eq!(a, ["acme.c", "acme.a"]);
    let b: Vec<_> = log
        .visible("window-b", None)
        .into_iter()
        .map(|r| r.extension.unwrap())
        .collect();
    assert_eq!(b, ["acme.c", "acme.b"]);
    // Clearing in A clears what A sees, not B's.
    assert_eq!(log.clear("window-a", None), 2);
    assert!(log.visible("window-a", None).is_empty());
    assert_eq!(log.visible("window-b", None).len(), 1);
    // A window reports only what it can observe, classified here, marked as the window's.
    assert!(log
        .record_from_window("window-a", Event::new("PermissionDenied", "request"))
        .is_err());
    assert!(log
        .record_from_window(
            "window-a",
            Event::new("Timeout", "activation").extension("Not An Id")
        )
        .is_err());
    let noted = log
        .record_from_window(
            "window-a",
            Event::new("ActivationTimeout", "activation")
                .extension("acme.a")
                .detail(r"at C:\Users\alice\x"),
        )
        .unwrap();
    assert_eq!(noted.source, "window");
    assert_eq!(noted.window.as_deref(), Some("window-a"));
    assert_eq!(noted.detail.as_deref(), Some("at <path>"));
}

/// EXT-8: a very long detail is cut before it is walked, not after.
///
/// `detail` arrives from the window with no cap of its own, and only the *result* was ever cut to
/// `MAX_DETAIL` -- so every character of it was processed to produce five hundred. Taking paths as
/// whole runs made that quadratic: the run grows by a word each turn and the root test copied it,
/// measured at 25 ms for 4 KB, 112 ms for 8 KB and 357 ms for 16 KB, which is tens of minutes of
/// one thread for a megabyte. The window could ask for that, so it is a way to wedge Yavin and
/// not merely a slow function.
///
/// Two things fix it, and this covers both: the input is cut to `MAX_CONSIDERED` before anything
/// walks it, and the root test sits behind `&&` after the cheap ones instead of being computed
/// eagerly every turn.
///
/// The bound below is wall-clock, which is not ideal, but the margin is the point rather than the
/// number: the fixed version does this in under a millisecond, the old one would need about a
/// thousand times the allowance. A bound that loose cannot be met by accident by quadratic code.
#[test]
fn a_very_long_detail_does_not_cost_more_than_a_short_one() {
    // A megabyte of exactly the shape that was worst: an opening path, then words that each carry
    // a separator, so the run never stops growing.
    let mut text = String::from(r"C:\a ");
    while text.len() < 1_000_000 {
        text.push_str(r"b\c ");
    }
    let started = std::time::Instant::now();
    let out = redact(&text);
    let took = started.elapsed();
    assert!(
        out.chars().count() <= MAX_DETAIL + 1,
        "still cut to the cap: {} characters",
        out.chars().count()
    );
    assert!(
        took < std::time::Duration::from_secs(5),
        "a megabyte of detail took {took:?}, which is the quadratic walk again"
    );
}

/// EXT-8: the cut that bounds the work never halves a token.
///
/// Cutting the input mid-token is a way *past* redaction, not merely a shortening of it. A prefix
/// that redacts away to almost nothing leaves whatever follows it well inside `MAX_DETAIL`, and a
/// halved token can fall under the rule that would have caught it whole: a long credential cut
/// short stops looking like one.
///
/// Measured, with the cut taken at the character: eight kilobytes of path followed by a GitHub
/// token gave `<path> ghp_abcdef12345678` -- sixteen characters of a credential in clear, where
/// the whole token is `<redacted>`. So the cut now only ever lands on whitespace, and whatever is
/// considered is considered entire.
#[test]
fn the_cut_that_bounds_the_work_never_halves_a_token() {
    // A single long path token, so the prefix redacts to six characters and leaves room.
    let mut prefix = String::from(r"C:\a");
    while prefix.len() < MAX_DETAIL * 16 - 20 {
        prefix.push_str(r"\xx");
    }
    let secret = "ghp_abcdef1234567890ABCDEF1234567890xyz";
    let out = redact(&format!("{prefix} {secret}"));
    assert!(
        !out.contains("ghp_"),
        "no part of a credential straddling the cut survives it: {out}"
    );
    // Not even a fragment of it: the whole token is either considered or dropped.
    for take in [8usize, 12, 16, 20] {
        assert!(
            !out.contains(&secret[..take]),
            "a {take}-character fragment of the credential survived: {out}"
        );
    }
    // And a secret safely inside the cap is still redacted, so the cut has not simply hidden it.
    let near = redact(&format!("a {secret}"));
    assert_eq!(near, "a <redacted>");
}

#[test]
fn the_report_is_redacted_and_holds_only_what_the_window_may_see() {
    let log = Diagnostics::default();
    log.record(Event::new("SecretStorageUnavailable", "secret").extension("acme.a").window("main", 1).detail("the credential store could not write (Windows error 1312) token=supersecretvalue123"));
    log.record(
        Event::new("HostCrashed", "host")
            .extension("acme.other")
            .window("other", 2)
            .detail("other window's"),
    );
    let report = log.report("main", None, "2.0.0");
    assert!(report.contains("SecretStorageUnavailable"));
    assert!(report.contains("Next:") || report.contains("credential store"));
    assert!(!report.contains("supersecretvalue123"));
    assert!(!report.contains("other window's"));
    assert!(report.contains("token=<redacted>"));
}

#[test]
fn a_diagnostics_file_that_cannot_be_written_changes_nothing_else() {
    // A file where its folder should be: every write fails -- recording still works in memory.
    let dir = temp("blocked");
    std::fs::write(&dir, "not a folder").unwrap();
    let log = Diagnostics::in_folder(Some(dir.to_path_buf()));
    let record = log.record(Event::new("HostCrashed", "host").extension("acme.a"));
    assert_eq!(record.code, "HostCrashed");
    assert_eq!(log.visible("main", None).len(), 1);
    assert_eq!(log.clear("main", None), 1);
    // By reference: the guard has to outlive the lines below, which make the folder for real.
    let _ = std::fs::remove_file(&dir);
    // A code that is not a word is not kept as one.
    let odd = log.record(Event::new("Not a code: with C:\\path", "host"));
    assert_eq!(odd.code, "Unknown");
}
