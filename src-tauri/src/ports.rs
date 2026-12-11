//! Which local ports something is listening on, and which process holds each one.
//!
//! VS Code's Ports view publishes a local service through a dev tunnel, which needs a tunnel
//! host and a sign-in. Yavin does neither. What is reusable is the detection half that VS Code
//! itself uses to decide what to forward (`remote.autoForwardPortsSource: "process"`): list
//! the ports in LISTEN state with the owning process, so a dev server can be opened, copied or
//! stopped without hunting for it in a task manager.
//!
//! On Windows the listener table comes from `GetExtendedTcpTable` and each owner's name from
//! `QueryFullProcessImageNameW`: the rows arrive as numbers, so there is no text to parse, no
//! locale to be wrong about, and no process to spawn on a view that refreshes often. Elsewhere
//! the enumeration still shells out to `lsof` or `ss`, which are present on stock installs, and
//! the risk there is entirely in parsing their output -- which is what the tests below cover.
//!
//! Stopping one of those processes goes through a guard (WS-9.2) that first says what the pid
//! *is* relative to Yavin -- Yavin itself, what started Yavin, one of Yavin's own features, a
//! process started under one, or something free-standing -- and only then acts. The default
//! action ends that one process; ending its whole tree is a separate action, because a tree
//! kill rooted anywhere above Yavin ends Yavin too, and one rooted on a feature's process ends
//! work the feature is in the middle of.

use serde::Serialize;
use std::collections::HashMap;

// Only the `lsof`/`ss` enumeration spawns anything now, so only it needs these.
#[cfg(not(windows))]
use ide_workspace::process::capture_within;
#[cfg(not(windows))]
use std::process::Command;
#[cfg(not(windows))]
use std::sync::{atomic::AtomicBool, Arc};
#[cfg(not(windows))]
use std::time::Duration;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ListeningPort {
    pub port: u16,
    /// The address it listens on, e.g. `127.0.0.1` (this machine only) or `0.0.0.0` (any).
    pub address: String,
    pub pid: u32,
    /// Empty when the owning process could not be named, which is normal for ports owned by
    /// another user or by the system.
    pub process: String,
    /// What this process is relative to Yavin. The view chooses which actions to offer from
    /// it, so it is part of the listing rather than something a refused kill reports.
    pub owner: PortOwner,
    /// Which part of Yavin holds it, for the two owners that are Yavin's own.
    pub feature: Option<OwningFeature>,
}

/// What a listening process is, relative to Yavin (WS-9.2).
///
/// The Ports view acts on this rather than on an error message: a process Yavin started is
/// stopped a different way from one it has nothing to do with, and the view can only say so if
/// it is told which it is before anybody presses anything.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PortOwner {
    /// Not yet classified. Every row `detect` returns is classified, so this reaches nobody;
    /// the guard refuses it rather than treating an unclassified row as safe to end.
    #[default]
    Unknown,
    /// The system idle process or the kernel.
    System,
    /// Yavin's own process.
    Yavin,
    /// A process that started Yavin, directly or through others: a shell, a script, a parent
    /// IDE. Ending its tree would end Yavin with it.
    StartedYavin,
    /// A process one of Yavin's live registries holds: a debug adapter, a terminal's shell, a
    /// language server, the extension host.
    YavinFeature,
    /// Something started under one of those, or under Yavin itself: a dev server the user ran
    /// in a terminal, a tool a task spawned.
    StartedByYavin,
    /// Nothing to do with Yavin.
    FreeStanding,
}

/// Which part of Yavin owns a process, as the live registries answer it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum OwningFeature {
    DebugSession,
    Terminal,
    LanguageServer,
    ExtensionHost,
}

impl OwningFeature {
    /// What it is, in a sentence meant for the user.
    fn label(self) -> &'static str {
        match self {
            OwningFeature::DebugSession => "a debug adapter this debug session is using",
            OwningFeature::Terminal => "a terminal Yavin has open",
            OwningFeature::LanguageServer => "a language server Yavin started",
            OwningFeature::ExtensionHost => "Yavin's extension host",
        }
    }

    /// The command that ends it. Going through the feature matters: it releases the job object,
    /// the output stream and the session's own bookkeeping, where terminating the process
    /// behind the feature's back leaves Yavin still listing a session that no longer exists.
    fn action(self) -> &'static str {
        match self {
            OwningFeature::DebugSession => "Stop Debugging",
            OwningFeature::Terminal => "Kill Terminal",
            OwningFeature::LanguageServer => "Restart Language Servers",
            OwningFeature::ExtensionHost => "Reload Extensions",
        }
    }
}

#[cfg(not(windows))]
/// Splits an `lsof`/`ss` local-address column into address and port. IPv6 keeps its brackets
/// in the output (`[::1]:5173`), and an address can itself contain colons, so the port is taken
/// from the last one.
pub fn split_address(field: &str) -> Option<(String, u16)> {
    let (address, port) = field.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    let address = address.trim_start_matches('[').trim_end_matches(']');
    Some((address.to_string(), port))
}

#[cfg(not(windows))]
/// Parses `lsof -nP -iTCP -sTCP:LISTEN` (macOS and Linux).
pub fn parse_lsof(text: &str) -> Vec<ListeningPort> {
    let mut found = Vec::new();
    for line in text.lines() {
        // COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 9 || fields[0] == "COMMAND" {
            continue;
        }
        let Ok(pid) = fields[1].parse::<u32>() else {
            continue;
        };
        // NAME is the ninth column and looks like `127.0.0.1:5173`, but lsof appends
        // `(LISTEN)` after it -- so the address is found by looking for the first field from
        // there that actually parses, not by taking the last one.
        let Some((address, port)) = fields[8..].iter().find_map(|field| split_address(field))
        else {
            continue;
        };
        found.push(ListeningPort {
            port,
            address: if address == "*" {
                "0.0.0.0".into()
            } else {
                address
            },
            pid,
            process: fields[0].to_string(),
            ..Default::default()
        });
    }
    found
}

#[cfg(not(windows))]
/// Parses `ss -ltnp` (Linux), the stand-in where `lsof` is not installed:
/// `LISTEN 0 511 127.0.0.1:5173 0.0.0.0:* users:(("node",pid=23188,fd=23))`
pub fn parse_ss(text: &str) -> Vec<ListeningPort> {
    let mut found = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 4 || !fields[0].eq_ignore_ascii_case("LISTEN") {
            continue;
        }
        let Some((address, port)) = split_address(fields[3]) else {
            continue;
        };
        // `users:(("name",pid=123,fd=4))` -- absent when ss runs without privileges.
        let users = fields.iter().find(|field| field.starts_with("users:("));
        let pid = users
            .and_then(|field| field.split("pid=").nth(1))
            .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|digits| digits.parse::<u32>().ok())
            .unwrap_or(0);
        let process = users
            .and_then(|field| field.split('"').nth(1))
            .unwrap_or("")
            .to_string();
        found.push(ListeningPort {
            port,
            address: if address == "*" {
                "0.0.0.0".into()
            } else {
                address
            },
            pid,
            process,
            ..Default::default()
        });
    }
    found
}

/// One entry per port, preferring a row that already names its process, then lowest port
/// first. `netstat` reports the same port once per address family, which would otherwise show
/// a dev server twice.
pub fn tidy(mut ports: Vec<ListeningPort>) -> Vec<ListeningPort> {
    ports.sort_by(|a, b| {
        a.port
            .cmp(&b.port)
            // A named row sorts first, and `dedup_by` keeps the first of each run -- so the
            // row that identifies its process is the one that survives.
            .then_with(|| a.process.is_empty().cmp(&b.process.is_empty()))
            .then_with(|| a.address.cmp(&b.address))
    });
    ports.dedup_by(|a, b| a.port == b.port && a.pid == b.pid);
    ports
}

/// Runs a tool and insists it actually worked.
///
/// The exit status is checked, not just the stdout: a failed enumeration would otherwise hand
/// back an empty list, which the view renders as the cheerful "nothing is listening" rather
/// than as an error. Only the `lsof`/`ss` path spawns anything; Windows reads the table from
/// the API and ends processes through `TerminateProcess`.
#[cfg(not(windows))]
fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new(program);
    command.args(args);
    let output = capture_within(
        command,
        None,
        Arc::new(AtomicBool::new(false)),
        Duration::from_secs(10),
    )
    .map_err(|e| format!("Could not run {program}: {e}"))?;
    if output.code != 0 {
        let reason = output.stderr.trim();
        let reason = if reason.is_empty() {
            output.stdout.trim()
        } else {
            reason
        };
        return Err(format!("{program} failed: {reason}"));
    }
    Ok(output.stdout)
}

/// The listening TCP ports and their owners, read from the API rather than from a tool's text.
///
/// `GetExtendedTcpTable` with `TCP_TABLE_OWNER_PID_LISTENER` hands back the rows as numbers:
/// a local address, a port and the owning pid, with no text to parse and no locale to be wrong
/// about. It is called once per address family because it does not accept `AF_UNSPEC`, and a
/// failure of one family does not hide the other -- a machine with IPv6 disabled should still
/// show its IPv4 dev server.
///
/// The buffer is sized by the API itself: the first call is expected to answer
/// `ERROR_INSUFFICIENT_BUFFER` with the size it wants, and because the table can grow between
/// the two calls that is retried a few times rather than once.
#[cfg(windows)]
fn listeners() -> Result<Vec<ListeningPort>, String> {
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6TABLE_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
        TCP_TABLE_OWNER_PID_LISTENER,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

    /// Asks for one family's table, growing the buffer until it fits.
    fn table(family: u32) -> Result<Vec<u8>, String> {
        let mut size: u32 = 0;
        for _ in 0..8 {
            // SAFETY: the first call passes a null table pointer, which is how this API is
            // asked for the size it needs; afterwards the pointer is a buffer of exactly
            // `size` bytes that outlives the call, and `size` is updated by the API itself.
            let want = unsafe {
                GetExtendedTcpTable(
                    std::ptr::null_mut(),
                    &mut size,
                    0,
                    family,
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                )
            };
            if want != ERROR_INSUFFICIENT_BUFFER && want != NO_ERROR {
                return Err(format!("the listener table could not be read ({want})"));
            }
            if size == 0 {
                return Ok(Vec::new());
            }
            let mut buffer = vec![0u8; size as usize];
            // SAFETY: as above; the buffer is `size` bytes and is not aliased.
            let got = unsafe {
                GetExtendedTcpTable(
                    buffer.as_mut_ptr().cast(),
                    &mut size,
                    0,
                    family,
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                )
            };
            match got {
                NO_ERROR => return Ok(buffer),
                // The table grew between the two calls: `size` now holds the new requirement.
                ERROR_INSUFFICIENT_BUFFER => continue,
                other => return Err(format!("the listener table could not be read ({other})")),
            }
        }
        Err("the listener table kept growing while it was being read".to_string())
    }

    let mut found = Vec::new();
    let mut failures = Vec::new();

    match table(AF_INET as u32) {
        Ok(buffer) if buffer.len() >= std::mem::size_of::<MIB_TCPTABLE_OWNER_PID>() => {
            // SAFETY: the buffer is what this API filled for this table type, so it begins with
            // the row count followed by that many rows; `rows` is read as a slice of exactly
            // the count the API wrote, bounded below by the buffer's own length.
            unsafe {
                let header = buffer.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>();
                let count = (*header).dwNumEntries as usize;
                let rows = std::ptr::addr_of!((*header).table)
                    .cast::<windows_sys::Win32::NetworkManagement::IpHelper::MIB_TCPROW_OWNER_PID>(
                );
                for at in 0..count {
                    let row = &*rows.add(at);
                    let address = u32::from_be(row.dwLocalAddr.to_be()).to_le_bytes();
                    found.push(ListeningPort {
                        // The port arrives in network order in the low half of a u32.
                        port: u16::from_be((row.dwLocalPort & 0xffff) as u16),
                        address: format!(
                            "{}.{}.{}.{}",
                            address[0], address[1], address[2], address[3]
                        ),
                        pid: row.dwOwningPid,
                        ..Default::default()
                    });
                }
            }
        }
        Ok(_) => {}
        Err(why) => failures.push(why),
    }

    match table(AF_INET6 as u32) {
        Ok(buffer) if buffer.len() >= std::mem::size_of::<MIB_TCP6TABLE_OWNER_PID>() => {
            // SAFETY: as above, for the IPv6 table type.
            unsafe {
                let header = buffer.as_ptr().cast::<MIB_TCP6TABLE_OWNER_PID>();
                let count = (*header).dwNumEntries as usize;
                let rows = std::ptr::addr_of!((*header).table)
                    .cast::<windows_sys::Win32::NetworkManagement::IpHelper::MIB_TCP6ROW_OWNER_PID>(
                );
                for at in 0..count {
                    let row = &*rows.add(at);
                    found.push(ListeningPort {
                        port: u16::from_be((row.dwLocalPort & 0xffff) as u16),
                        address: ipv6_text(&row.ucLocalAddr),
                        pid: row.dwOwningPid,
                        ..Default::default()
                    });
                }
            }
        }
        Ok(_) => {}
        Err(why) => failures.push(why),
    }

    // Both families failing is an error; one failing is not, so a machine without IPv6 still
    // shows its ports instead of an error message.
    if failures.len() == 2 {
        return Err(failures.join(" "));
    }
    Ok(found)
}

/// The conventional text for a raw IPv6 address, with the longest run of zero groups collapsed.
#[cfg(windows)]
fn ipv6_text(bytes: &[u8; 16]) -> String {
    std::net::Ipv6Addr::from(*bytes).to_string()
}

/// The file name of a running process, or `None` when it cannot be asked.
///
/// A process owned by another user, or by the system, cannot be opened even for a name -- and
/// that is not a reason to fail the listing or to leave the port out. The caller treats a
/// `None` as "unnamed", which is what the view already renders.
#[cfg(windows)]
fn process_name(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: the handle is checked before use and closed on every path out; the buffer is
    // `len` wide characters and `len` is updated by the API to what it actually wrote.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buffer = [0u16; 32768];
        let mut len = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buffer[..len as usize]);
        Some(
            std::path::Path::new(&path)
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or(path),
        )
    }
}

#[cfg(windows)]
fn with_names(mut ports: Vec<ListeningPort>) -> Vec<ListeningPort> {
    // One call per distinct owner, not per row: a process listening on both families would
    // otherwise be opened twice.
    let mut names: HashMap<u32, String> = HashMap::new();
    for port in &mut ports {
        let name = names
            .entry(port.pid)
            .or_insert_with(|| process_name(port.pid).unwrap_or_default());
        port.process = name.clone();
    }
    ports
}

#[cfg(windows)]
fn detect(holders: &HashMap<u32, OwningFeature>) -> Result<Vec<ListeningPort>, String> {
    Ok(classified(tidy(with_names(listeners()?)), holders))
}

#[cfg(not(windows))]
fn detect(holders: &HashMap<u32, OwningFeature>) -> Result<Vec<ListeningPort>, String> {
    // `lsof` is absent from minimal Linux images, where `ss` is the modern equivalent, so
    // whichever is present is used and only a failure of both is reported.
    match run("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN"]) {
        Ok(text) => Ok(classified(tidy(parse_lsof(&text)), holders)),
        Err(lsof_error) => match run("ss", &["-ltnp"]) {
            Ok(text) => Ok(classified(tidy(parse_ss(&text)), holders)),
            Err(ss_error) => Err(format!(
                "Neither lsof nor ss could list local ports. {lsof_error} {ss_error}"
            )),
        },
    }
}

/// Says what each row's owner is relative to Yavin, from one process-table snapshot for the
/// whole listing rather than one per row.
fn classified(
    mut ports: Vec<ListeningPort>,
    holders: &HashMap<u32, OwningFeature>,
) -> Vec<ListeningPort> {
    let parents = process_parents();
    let yavin = std::process::id();
    for port in &mut ports {
        let (owner, feature) = classify(&parents, holders, port.pid, yavin);
        port.owner = owner;
        port.feature = feature;
    }
    ports
}

/// Which pid each of Yavin's features is holding, asked of the live registries.
///
/// It has to be asked rather than guessed: a debug adapter, a terminal's shell, a language
/// server and the extension host are all ordinary programs from outside, and a `node.exe` on
/// loopback is as likely to be the user's own dev server as Yavin's.
fn feature_pids(app: &tauri::AppHandle) -> HashMap<u32, OwningFeature> {
    use tauri::Manager;
    let mut holders: HashMap<u32, OwningFeature> = HashMap::new();
    let mut record = |pids: Vec<u32>, feature: OwningFeature| {
        for pid in pids {
            // Pid 0 is what a registry reports for a process whose id it never learned.
            if pid != 0 {
                holders.insert(pid, feature);
            }
        }
    };
    record(
        app.state::<crate::dap::DapSessions>().pids(),
        OwningFeature::DebugSession,
    );
    record(
        app.state::<crate::terminal::Terminals>().pids(),
        OwningFeature::Terminal,
    );
    record(
        app.state::<crate::lsp::LspSessions>().pids(),
        OwningFeature::LanguageServer,
    );
    record(
        app.state::<crate::extension_host::ExtHostSessions>().pids(),
        OwningFeature::ExtensionHost,
    );
    holders
}

#[tauri::command]
pub async fn list_listening_ports(app: tauri::AppHandle) -> Result<Vec<ListeningPort>, String> {
    let holders = feature_pids(&app);
    tauri::async_runtime::spawn_blocking(move || detect(&holders))
        .await
        .map_err(|e| e.to_string())?
}

/// Ends the one process holding a port.
///
/// Takes the pid as well as the port, and requires both to still match a listening entry.
/// Port alone was wrong: two processes can listen on the same port number on different
/// interfaces -- the view shows a row for each -- and picking "the first with this port"
/// meant Stop on the second row killed the first one's process.
///
/// This ends that process and nothing else (WS-9.2). It used to run `taskkill /T`, which ends
/// the target's whole tree -- so a dev server's workers, or a debug adapter's children, went
/// with it whether or not anybody meant them to. Ending a tree is `stop_listening_process_tree`
/// now: a separate action the view labels as such.
#[tauri::command]
pub async fn stop_listening_process(
    app: tauri::AppHandle,
    port: u16,
    pid: u32,
) -> Result<(), String> {
    stop(app, port, pid, false).await
}

/// Ends the process holding a port *and everything it started*.
///
/// The second, explicit action: a dev server with worker children genuinely needs it, and a
/// tree is never ended by accident because nothing else asks for one. Refused when the tree
/// would contain Yavin -- which is exactly `PortOwner::Yavin` and `PortOwner::StartedYavin` --
/// and when the root is one of Yavin's own feature processes, whose tree is the feature's to
/// end.
#[tauri::command]
pub async fn stop_listening_process_tree(
    app: tauri::AppHandle,
    port: u16,
    pid: u32,
) -> Result<(), String> {
    stop(app, port, pid, true).await
}

async fn stop(app: tauri::AppHandle, port: u16, pid: u32, whole_tree: bool) -> Result<(), String> {
    // Read on the command's own thread: the registries are behind ordinary mutexes and the
    // answer is a few pids, where the enumeration below is worth a blocking thread.
    let holders = feature_pids(&app);
    tauri::async_runtime::spawn_blocking(move || {
        let parents = process_parents();
        let plan = stop_plan(&parents, &holders, pid, std::process::id(), whole_tree)?;
        terminate_all(&plan, || owns_the_port(&listening_now()?, port, pid))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Which pids a stop acts on, or why it is refused.
///
/// Deciding is kept apart from acting on purpose: this is a function of a process table, the
/// registries' pids and the target, so the guard is proved against an injected table rather
/// than by starting real children and hoping the machine is not busy.
fn stop_plan(
    parents: &HashMap<u32, u32>,
    holders: &HashMap<u32, OwningFeature>,
    pid: u32,
    yavin: u32,
    whole_tree: bool,
) -> Result<Vec<u32>, String> {
    let (owner, feature) = classify(parents, holders, pid, yavin);
    plan_for(owner, feature, parents, pid, whole_tree)
}

/// The half of `stop_plan` that decides, given a classification. Split out so the one
/// classification `classify` cannot produce -- an unclassified row -- can still be shown to be
/// refused rather than taken on trust.
fn plan_for(
    owner: PortOwner,
    feature: Option<OwningFeature>,
    parents: &HashMap<u32, u32>,
    pid: u32,
    whole_tree: bool,
) -> Result<Vec<u32>, String> {
    match owner {
        PortOwner::System => {
            Err("That port belongs to the operating system and cannot be stopped.".into())
        }
        PortOwner::Yavin => Err("That port belongs to Yavin itself.".into()),
        // Yavin is inside its tree, so a tree kill here ends Yavin with it, unsaved work and
        // all (WS-9). Ending it on its own would not, but it is the shell or script the user
        // launched Yavin from, which is not what a row in a port list means to offer -- so it
        // is refused either way, as #170 already refused it.
        PortOwner::StartedYavin => Err(
            "That port belongs to the process Yavin was started from. Stopping it would close Yavin as well."
                .into(),
        ),
        PortOwner::YavinFeature => Err(match feature {
            Some(feature) => format!(
                "That port belongs to {}. Use {} instead, so Yavin stops tracking it as well.",
                feature.label(),
                feature.action()
            ),
            // Unreachable: this classification is only reached through a registry's answer.
            None => "That port belongs to a process Yavin is running.".into(),
        }),
        PortOwner::Unknown => Err(
            "That process could not be placed against Yavin's own, so it was left alone.".into(),
        ),
        PortOwner::StartedByYavin | PortOwner::FreeStanding => Ok(if whole_tree {
            tree_pids(parents, pid)
        } else {
            vec![pid]
        }),
    }
}

/// What `pid` is, relative to Yavin (WS-9.2).
///
/// The order matters. A registry's answer about its own process comes before the process
/// table, because `process_parents` is allowed to come back empty when the snapshot cannot be
/// taken -- and a debug adapter must not become "free-standing" because of that.
fn classify(
    parents: &HashMap<u32, u32>,
    holders: &HashMap<u32, OwningFeature>,
    pid: u32,
    yavin: u32,
) -> (PortOwner, Option<OwningFeature>) {
    // The system idle process and the kernel, which hold ports (SMB, RPC) and cannot be ended.
    if pid == 0 || pid == 4 {
        return (PortOwner::System, None);
    }
    if pid == yavin {
        return (PortOwner::Yavin, None);
    }
    if let Some(&feature) = holders.get(&pid) {
        return (PortOwner::YavinFeature, Some(feature));
    }
    if is_ancestor(parents, pid, yavin) {
        return (PortOwner::StartedYavin, None);
    }
    if is_descendant(parents, pid, yavin) {
        return (
            PortOwner::StartedByYavin,
            feature_holding(parents, holders, pid, yavin),
        );
    }
    (PortOwner::FreeStanding, None)
}

/// Which feature a process started *under* belongs to: the nearest process on the way up to
/// Yavin that a registry holds.
///
/// One lookup is not enough. A dev server the user starts in a terminal is a child of that
/// terminal's shell, and the shell is what `Terminals` knows about -- so the server itself is
/// in no registry, and only the walk finds the terminal that owns it.
fn feature_holding(
    parents: &HashMap<u32, u32>,
    holders: &HashMap<u32, OwningFeature>,
    pid: u32,
    yavin: u32,
) -> Option<OwningFeature> {
    let mut current = pid;
    for _ in 0..64 {
        if let Some(&feature) = holders.get(&current) {
            return Some(feature);
        }
        if current == yavin {
            return None;
        }
        match parents.get(&current) {
            Some(&parent) if parent != 0 && parent != current => current = parent,
            _ => return None,
        }
    }
    None
}

/// `root` and every process started under it, root first: what a tree kill ends.
///
/// Bounded twice over: the walk never revisits a pid, so a loop of recycled ids ends it, and
/// the list stops growing at a size no real tree reaches.
fn tree_pids(parents: &HashMap<u32, u32>, root: u32) -> Vec<u32> {
    let mut found = vec![root];
    let mut seen: std::collections::HashSet<u32> = [root].into_iter().collect();
    let mut at = 0;
    while at < found.len() && found.len() < 4096 {
        let parent = found[at];
        at += 1;
        for (&pid, &of) in parents {
            if of == parent && seen.insert(pid) {
                found.push(pid);
            }
        }
    }
    found
}

/// The listener table as it is this instant, for the check made immediately before the kill.
/// On Windows that is the API table itself: no names, no tidying, nothing spawned.
#[cfg(windows)]
fn listening_now() -> Result<Vec<ListeningPort>, String> {
    listeners()
}

#[cfg(not(windows))]
fn listening_now() -> Result<Vec<ListeningPort>, String> {
    detect(&HashMap::new())
}

/// `pid` still holds `port`, as the listener table has it now.
fn owns_the_port(table: &[ListeningPort], port: u16, pid: u32) -> Result<(), String> {
    if table
        .iter()
        .any(|listening| listening.port == port && listening.pid == pid)
    {
        return Ok(());
    }
    Err(format!(
        "Nothing with process {pid} is listening on port {port} any more."
    ))
}

/// Ends every pid in `pids`, and nothing else, once `confirm` agrees they are still the right
/// ones. `pids[0]` is the target; the rest, when there are any, are its tree.
///
/// What the check closes and what it does not. The handles are opened *before* `confirm` runs
/// and held until every `TerminateProcess` has returned: Windows does not recycle a process id
/// while a handle to it is open, so between the re-read of the listener table and the kill the
/// pid cannot become a different process's. What it does not close is a process that had
/// already exited before its handle was opened -- there is then no handle, nothing is killed,
/// and the caller is told -- nor a process that was already the wrong one when the table was
/// read a moment earlier. For a tree it covers less again: the children come from a snapshot
/// taken before any handle was opened, so a child that exited in between and had its id taken
/// by something else is pinned as that something else. None of this is closable without
/// holding a handle to every process for the whole operation, which is why the
/// classifications whose outcome would be unrecoverable (Yavin, what started it, a feature's
/// own process) are refused outright in `stop_plan` rather than merely re-checked here.
#[cfg(windows)]
fn terminate_all(pids: &[u32], confirm: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};

    let Some(&target) = pids.first() else {
        return Ok(());
    };
    let mut open: Vec<(u32, Handle)> = Vec::new();
    let mut refused: Option<u32> = None;
    for &pid in pids {
        // SAFETY: the call takes only integers and returns either a process handle or null. A
        // handle it does return is moved straight into `Handle`, which closes it exactly once
        // when `open` is dropped -- on every path out of this function, including a panic in
        // `confirm`.
        let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
        if handle.is_null() {
            if pid == target {
                // SAFETY: reads the calling thread's own last-error value, which the call
                // above has just set, and copies it out. No pointers and no state of ours.
                refused = Some(unsafe { GetLastError() });
            }
            continue;
        }
        open.push((pid, Handle(handle)));
    }
    if let Some(code) = refused {
        return Err(format!(
            "Process {target} could not be stopped (error {code}). It may have ended already, or belong to another user."
        ));
    }

    // The ids are pinned by the handles above, so what this re-reads cannot shift underneath.
    confirm()?;

    // The target first, which is the order `pids` arrives in: once it is gone it cannot start
    // anything more, so the children below are a fixed set rather than one that grows back.
    for (pid, handle) in &open {
        // SAFETY: `handle.0` is a handle `OpenProcess` returned with PROCESS_TERMINATE above
        // and is still open -- `open` outlives this loop -- so it is valid for this call. The
        // exit code is the caller's choice and is not read back.
        let ended = unsafe { TerminateProcess(handle.0, 1) };
        if ended == 0 && *pid == target {
            // SAFETY: as above -- the last-error value of this thread, set by the call above.
            let code = unsafe { GetLastError() };
            return Err(format!(
                "Process {target} could not be stopped (error {code})."
            ));
        }
        // A child that refuses to end is not worth failing the whole action over: the process
        // the user asked about is gone, and the child is now reparented and reported as its
        // own row the next time the view refreshes.
    }
    Ok(())
}

/// A process handle that closes itself, so that no path out of `terminate_all` -- an early
/// return, a refused check, a panic -- leaves one open.
#[cfg(windows)]
struct Handle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from a successful `OpenProcess` and this type neither copies
        // nor hands it out, so it is open here and closed exactly once, when this is dropped.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

#[cfg(not(windows))]
fn terminate_all(pids: &[u32], confirm: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    // There is no handle to pin an id with here, so the check is simply made as late as it can
    // be. `kill` ends one process, never a tree, which is what the default action wants.
    confirm()?;
    let mut outcome = Ok(());
    for pid in pids {
        let ended = run("kill", &[&pid.to_string()]).map(|_| ());
        if pids.first() == Some(pid) {
            outcome = ended;
        }
    }
    outcome
}

/// Whether `ancestor` started `of`, directly or through other processes. `parents` maps a
/// process to the one that started it. A chain that loops (a recycled pid) ends the walk.
fn is_ancestor(parents: &std::collections::HashMap<u32, u32>, ancestor: u32, of: u32) -> bool {
    let mut current = of;
    for _ in 0..64 {
        match parents.get(&current) {
            Some(&parent) if parent == ancestor => return true,
            Some(&parent) if parent != 0 && parent != current => current = parent,
            _ => return false,
        }
    }
    false
}

/// Whether `of` started `pid`, directly or through other processes: the half #170 left out.
///
/// It is the same walk as `is_ancestor`, read from the other end, and deliberately not a
/// second one -- two walks over one map would be two places for the cycle guard to be wrong.
/// It exists as its own name because `is_ancestor(parents, of, pid)` at a call site asking
/// about descendants reads as a bug.
fn is_descendant(parents: &std::collections::HashMap<u32, u32>, pid: u32, of: u32) -> bool {
    is_ancestor(parents, of, pid)
}

/// Every running process and the one that started it. Empty when it cannot be read, which
/// leaves the caller's other checks in charge.
#[cfg(windows)]
fn process_parents() -> std::collections::HashMap<u32, u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let mut parents = std::collections::HashMap::new();
    // SAFETY: the snapshot handle is checked before use and closed once; `entry` is a plain
    // structure whose size field is set as the API requires.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return parents;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                parents.insert(entry.th32ProcessID, entry.th32ParentProcessID);
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
    }
    parents
}

#[cfg(not(windows))]
fn process_parents() -> std::collections::HashMap<u32, u32> {
    // `kill <pid>` ends one process, not its tree, so there is nothing to guard here.
    std::collections::HashMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_process_yavin_was_started_from_is_recognised() {
        let parents: std::collections::HashMap<u32, u32> = [
            (100, 50),
            (50, 10),
            (10, 4),
            (200, 100),
            (7, 7),
            (8, 9),
            (9, 8),
        ]
        .into_iter()
        .collect();
        // 100 is Yavin: 50 and 10 started it, directly and indirectly.
        assert!(is_ancestor(&parents, 50, 100));
        assert!(is_ancestor(&parents, 10, 100));
        // What Yavin started, an unrelated process and Yavin itself are not its ancestors.
        assert!(!is_ancestor(&parents, 200, 100));
        assert!(!is_ancestor(&parents, 999, 100));
        assert!(!is_ancestor(&parents, 100, 100));
        // A process listed as its own parent, or a loop of recycled ids, ends the walk.
        assert!(!is_ancestor(&parents, 1, 7));
        assert!(!is_ancestor(&parents, 1, 8));
        assert!(!is_ancestor(&std::collections::HashMap::new(), 50, 100));
    }

    #[test]
    #[cfg(windows)]
    fn this_process_has_a_parent_in_the_process_list() {
        let parents = process_parents();
        let parent = parents.get(&std::process::id()).copied();
        assert!(parent.is_some(), "the test process is listed");
        assert!(is_ancestor(&parents, parent.unwrap(), std::process::id()));
    }

    #[cfg(not(windows))]
    #[test]
    fn lsof_rows_become_ports_with_their_command_name() {
        let text = "COMMAND   PID USER   FD   TYPE DEVICE SIZE/OFF NODE NAME
node    23188 salma   23u  IPv4 0x1234      0t0  TCP 127.0.0.1:5173 (LISTEN)
nginx    9012 root     6u  IPv6 0x5678      0t0  TCP *:8080 (LISTEN)
";
        // lsof appends "(LISTEN)" after the address, so taking the last field finds nothing.
        let ports = parse_lsof(text);
        assert_eq!(
            ports
                .iter()
                .map(|p| (p.process.as_str(), p.address.as_str(), p.port, p.pid))
                .collect::<Vec<_>>(),
            vec![
                ("node", "127.0.0.1", 5173, 23188),
                // `*` means every interface, shown the way netstat spells it.
                ("nginx", "0.0.0.0", 8080, 9012),
            ],
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn an_address_and_port_are_split_on_the_last_colon() {
        assert_eq!(
            split_address("127.0.0.1:5173"),
            Some(("127.0.0.1".into(), 5173))
        );
        assert_eq!(split_address("[::1]:8080"), Some(("::1".into(), 8080)));
        assert_eq!(split_address("*:80"), Some(("*".into(), 80)));
        assert_eq!(split_address("127.0.0.1"), None);
        assert_eq!(split_address("127.0.0.1:notaport"), None);
    }

    /// WS-9: the table is the real one, read for a port this test is holding open.
    #[cfg(windows)]
    #[test]
    fn a_port_this_test_is_listening_on_is_in_the_table_with_this_pid() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port is free");
        let port = held
            .local_addr()
            .expect("a bound listener has an address")
            .port();
        let table = listeners().expect("the listener table can be read");
        let mine = table
            .iter()
            .find(|row| row.port == port && row.pid == std::process::id())
            .unwrap_or_else(|| panic!("port {port} held by pid {} is missing", std::process::id()));
        assert_eq!(mine.address, "127.0.0.1", "the address it was bound to");
        drop(held);
    }

    /// WS-9: and the same for a dual-stack bind, which is the IPv6 half of the table.
    #[cfg(windows)]
    #[test]
    fn a_dual_stack_listener_is_reported_from_the_ipv6_table() {
        let held = match std::net::TcpListener::bind("[::]:0") {
            Ok(held) => held,
            // A machine with IPv6 switched off is not a failure of this code.
            Err(_) => return,
        };
        let port = held
            .local_addr()
            .expect("a bound listener has an address")
            .port();
        let table = listeners().expect("the listener table can be read");
        let mine = table
            .iter()
            .find(|row| row.port == port && row.pid == std::process::id())
            .expect("the dual-stack port is in the table");
        assert!(
            mine.address == "::" || mine.address == "0.0.0.0",
            "a wildcard address, not {}",
            mine.address
        );
        drop(held);
    }

    /// WS-9: a name is a courtesy, never a reason to drop a port or fail the listing.
    #[cfg(windows)]
    #[test]
    fn a_process_that_cannot_be_opened_is_unnamed_rather_than_an_error() {
        // Pid 4 is the System process: it exists and refuses to be opened, even for a name.
        assert_eq!(process_name(4), None, "System cannot be opened for a name");
        // And a pid that does not exist at all behaves the same way.
        assert_eq!(process_name(0xffff_fffc), None);
        let named = with_names(vec![
            ListeningPort {
                port: 1,
                address: "127.0.0.1".into(),
                pid: 4,
                process: String::new(),
                ..Default::default()
            },
            ListeningPort {
                port: 2,
                address: "127.0.0.1".into(),
                pid: std::process::id(),
                process: String::new(),
                ..Default::default()
            },
        ]);
        assert_eq!(named.len(), 2, "both ports are still listed");
        assert_eq!(named[0].process, "", "the one that could not be opened");
        assert!(
            named[1].process.ends_with(".exe"),
            "this test's own process is named: {}",
            named[1].process
        );
    }

    /// WS-9: this process's own name, which is what the view shows beside a port.
    #[cfg(windows)]
    #[test]
    fn a_process_that_can_be_opened_gives_its_file_name_only() {
        let name = process_name(std::process::id()).expect("this process can be opened");
        assert!(
            !name.contains('\\') && !name.contains('/'),
            "the file name, not the path: {name}"
        );
        assert!(name.ends_with(".exe"), "an executable's name: {name}");
    }

    #[test]
    fn the_same_port_reported_for_two_address_families_is_shown_once() {
        // netstat lists a dev server on both 0.0.0.0 and [::], which is one server.
        let ports = tidy(vec![
            ListeningPort {
                port: 5173,
                address: "::".into(),
                pid: 23188,
                process: String::new(),
                ..Default::default()
            },
            ListeningPort {
                port: 5173,
                address: "0.0.0.0".into(),
                pid: 23188,
                process: "node.exe".into(),
                ..Default::default()
            },
            ListeningPort {
                port: 80,
                address: "0.0.0.0".into(),
                pid: 4,
                process: "System".into(),
                ..Default::default()
            },
        ]);
        assert_eq!(ports.len(), 2, "one row per port and process");
        assert_eq!(ports[0].port, 80, "lowest port first");
        assert_eq!(
            ports[1].process, "node.exe",
            "the row that names its process is the one kept"
        );
    }

    /// The injected process table the guard's tests are decided against: 1000 is Yavin, 900
    /// and 800 started it, and everything in the 1100s is something Yavin started.
    ///
    /// A real table would need real children, which is what makes a test of this flaky under
    /// load; this one is a plain map, so the classification is proved rather than observed.
    fn fake_table() -> std::collections::HashMap<u32, u32> {
        [
            (1000, 900), // Yavin, started by a shell
            (900, 800),  // the shell, started by its own console host
            (800, 4),
            (1100, 1000), // a terminal's shell: Yavin's own child
            (1101, 1100), // a dev server the user started in that terminal
            (1102, 1101), // and one of the dev server's workers
            (1200, 1000), // a debug adapter
            (1300, 1000), // a language server
            (1400, 1000), // the extension host
            (2000, 1900), // a service with nothing to do with Yavin
            (1900, 1),
            (2001, 2000),
        ]
        .into_iter()
        .collect()
    }

    /// What the live registries hold in the table above.
    fn fake_holders() -> std::collections::HashMap<u32, OwningFeature> {
        [
            (1100, OwningFeature::Terminal),
            (1200, OwningFeature::DebugSession),
            (1300, OwningFeature::LanguageServer),
            (1400, OwningFeature::ExtensionHost),
        ]
        .into_iter()
        .collect()
    }

    /// WS-9.2: the half #170 left out -- what Yavin started, read from the same map as what
    /// started Yavin.
    #[test]
    fn what_yavin_started_is_recognised_as_its_descendant() {
        let parents = fake_table();
        assert!(is_descendant(&parents, 1100, 1000), "a direct child");
        assert!(is_descendant(&parents, 1102, 1000), "a grandchild's child");
        // What started Yavin, Yavin itself and an unrelated tree are not under it.
        assert!(!is_descendant(&parents, 900, 1000));
        assert!(!is_descendant(&parents, 1000, 1000));
        assert!(!is_descendant(&parents, 2001, 1000));
        // A loop of recycled ids ends the walk rather than spinning.
        let looping: std::collections::HashMap<u32, u32> = [(8, 9), (9, 8)].into_iter().collect();
        assert!(!is_descendant(&looping, 8, 1000));
        assert!(!is_descendant(
            &std::collections::HashMap::new(),
            1100,
            1000
        ));
    }

    /// WS-9.2: every pid the view can show, named for what it is relative to Yavin.
    #[test]
    fn the_guard_says_what_each_pid_is_rather_than_only_refusing_it() {
        let parents = fake_table();
        let holders = fake_holders();
        let of = |pid| classify(&parents, &holders, pid, 1000);

        assert_eq!(of(0), (PortOwner::System, None), "the idle process");
        assert_eq!(of(4), (PortOwner::System, None), "the kernel");
        assert_eq!(of(1000), (PortOwner::Yavin, None));
        assert_eq!(of(900), (PortOwner::StartedYavin, None), "the shell");
        assert_eq!(
            of(800),
            (PortOwner::StartedYavin, None),
            "and its own parent"
        );
        assert_eq!(
            of(1200),
            (PortOwner::YavinFeature, Some(OwningFeature::DebugSession)),
            "a debug adapter is the debug session's own process"
        );
        assert_eq!(
            of(1100),
            (PortOwner::YavinFeature, Some(OwningFeature::Terminal))
        );
        assert_eq!(
            of(1300),
            (PortOwner::YavinFeature, Some(OwningFeature::LanguageServer))
        );
        assert_eq!(
            of(1400),
            (PortOwner::YavinFeature, Some(OwningFeature::ExtensionHost))
        );
        assert_eq!(of(2000), (PortOwner::FreeStanding, None), "someone else's");
    }

    /// WS-9.2: a dev server started in a terminal is not in any registry -- the shell above it
    /// is -- so the feature that owns it is found by walking up to Yavin, not by one lookup.
    #[test]
    fn a_dev_server_started_in_a_terminal_names_that_terminal_as_its_owner() {
        let parents = fake_table();
        let holders = fake_holders();
        assert_eq!(
            classify(&parents, &holders, 1101, 1000),
            (PortOwner::StartedByYavin, Some(OwningFeature::Terminal)),
            "the shell's child"
        );
        assert_eq!(
            classify(&parents, &holders, 1102, 1000),
            (PortOwner::StartedByYavin, Some(OwningFeature::Terminal)),
            "and its own worker"
        );
        // A child of Yavin that no registry claims -- a tool Yavin ran -- is still Yavin's.
        let mut parents = parents;
        parents.insert(1500, 1000);
        assert_eq!(
            classify(&parents, &holders, 1500, 1000),
            (PortOwner::StartedByYavin, None)
        );
    }

    /// WS-9.2: a registry's word about its own process beats the process table, which can come
    /// back empty when the snapshot cannot be taken.
    #[test]
    fn a_feature_s_process_is_still_recognised_when_the_process_table_is_unreadable() {
        let empty = std::collections::HashMap::new();
        assert_eq!(
            classify(&empty, &fake_holders(), 1200, 1000),
            (PortOwner::YavinFeature, Some(OwningFeature::DebugSession)),
        );
    }

    /// WS-9.2: the finding itself. Stopping a port's process ends that one process, never the
    /// tree it is the root of -- `taskkill /T` was implicit and took the children with it.
    #[test]
    fn stopping_a_process_ends_one_process_and_not_its_children() {
        let parents = fake_table();
        let holders = fake_holders();
        // 2000 has a child (2001). The default stop names exactly one pid.
        assert_eq!(
            stop_plan(&parents, &holders, 2000, 1000, false),
            Ok(vec![2000]),
        );
        // And so does a dev server Yavin's terminal started, which has a worker under it.
        assert_eq!(
            stop_plan(&parents, &holders, 1101, 1000, false),
            Ok(vec![1101]),
        );
    }

    /// WS-9.2: the tree kill is the second, labelled action -- and it is the only one that
    /// names more than one pid.
    #[test]
    fn the_tree_action_names_the_whole_tree_and_the_default_one_never_does() {
        let parents = fake_table();
        let holders = fake_holders();
        let mut tree = stop_plan(&parents, &holders, 1101, 1000, true).expect("allowed");
        assert_eq!(tree.first(), Some(&1101), "the root is ended first");
        tree.sort_unstable();
        assert_eq!(tree, vec![1101, 1102]);

        let mut tree = stop_plan(&parents, &holders, 2000, 1000, true).expect("allowed");
        tree.sort_unstable();
        assert_eq!(tree, vec![2000, 2001]);
    }

    /// WS-9.2: what the guard refuses, and that it says which action to use instead.
    #[test]
    fn the_guard_refuses_yavin_what_started_it_and_a_feature_s_own_process() {
        let parents = fake_table();
        let holders = fake_holders();
        for whole_tree in [false, true] {
            let refused = |pid| {
                stop_plan(&parents, &holders, pid, 1000, whole_tree)
                    .expect_err("refused")
                    .to_lowercase()
            };
            assert!(refused(0).contains("operating system"));
            assert!(refused(4).contains("operating system"));
            assert!(refused(1000).contains("yavin itself"));
            // A tree kill rooted at what started Yavin would have taken Yavin with it.
            assert!(refused(900).contains("started from"));
            assert!(refused(800).contains("started from"));
            // A feature's own process is stopped through the feature, so Yavin's record of it
            // stays right -- the message names that action.
            assert!(
                refused(1200).contains("stop debugging"),
                "{}",
                refused(1200)
            );
            assert!(refused(1100).contains("kill terminal"), "{}", refused(1100));
            assert!(refused(1300).contains("restart language servers"));
            assert!(refused(1400).contains("reload"));
        }
    }

    /// WS-9.2: a row the guard never classified is refused rather than stopped on the strength
    /// of whatever the default happens to be.
    #[test]
    fn a_pid_that_was_never_classified_is_refused() {
        assert_eq!(PortOwner::default(), PortOwner::Unknown);
        let refused =
            plan_for(PortOwner::Unknown, None, &fake_table(), 2000, false).expect_err("refused");
        assert!(refused.contains("left alone"), "{refused}");
        assert!(plan_for(PortOwner::Unknown, None, &fake_table(), 2000, true).is_err());
        // And the classifications it does produce never include it.
        let parents = fake_table();
        let holders = fake_holders();
        for pid in [0, 4, 800, 900, 1000, 1100, 1101, 1102, 1200, 2000, 9999] {
            assert_ne!(
                classify(&parents, &holders, pid, 1000).0,
                PortOwner::Unknown
            );
        }
    }

    /// WS-9.2: ownership is re-read from the listener table immediately before the kill, so a
    /// row the view has been showing for five seconds cannot send the kill to its successor.
    #[test]
    fn a_pid_that_no_longer_owns_the_port_is_refused() {
        let table = vec![ListeningPort {
            port: 5173,
            address: "127.0.0.1".into(),
            pid: 23188,
            ..Default::default()
        }];
        assert_eq!(owns_the_port(&table, 5173, 23188), Ok(()));
        // The server has gone and something else holds the port.
        let moved = owns_the_port(&table, 5173, 23189).expect_err("refused");
        assert!(moved.contains("5173") && moved.contains("23189"), "{moved}");
        // Or it has gone and nothing holds it.
        assert!(owns_the_port(&[], 5173, 23188).is_err());
    }

    /// WS-9.2: the tree walk stops at a loop and does not list the same pid twice.
    #[test]
    fn a_tree_of_recycled_ids_is_walked_once() {
        let parents: std::collections::HashMap<u32, u32> =
            [(10, 11), (11, 10), (12, 10)].into_iter().collect();
        let mut tree = tree_pids(&parents, 10);
        tree.sort_unstable();
        assert_eq!(tree, vec![10, 11, 12]);
        assert_eq!(
            tree_pids(&parents, 999),
            vec![999],
            "a pid with no children"
        );
    }

    /// WS-9.2: every classification the renderer can be handed has a stable name in the
    /// payload, because the Ports view chooses its actions from it.
    #[test]
    fn the_classification_reaches_the_renderer_by_name() {
        let as_json = |owner: PortOwner| serde_json::to_string(&owner).expect("serialises");
        assert_eq!(as_json(PortOwner::System), "\"system\"");
        assert_eq!(as_json(PortOwner::Yavin), "\"yavin\"");
        assert_eq!(as_json(PortOwner::StartedYavin), "\"startedYavin\"");
        assert_eq!(as_json(PortOwner::YavinFeature), "\"yavinFeature\"");
        assert_eq!(as_json(PortOwner::StartedByYavin), "\"startedByYavin\"");
        assert_eq!(as_json(PortOwner::FreeStanding), "\"freeStanding\"");
        assert_eq!(as_json(PortOwner::Unknown), "\"unknown\"");
        let feature = |feature: OwningFeature| serde_json::to_string(&feature).expect("serialises");
        assert_eq!(feature(OwningFeature::DebugSession), "\"debugSession\"");
        assert_eq!(feature(OwningFeature::Terminal), "\"terminal\"");
        assert_eq!(feature(OwningFeature::LanguageServer), "\"languageServer\"");
        assert_eq!(feature(OwningFeature::ExtensionHost), "\"extensionHost\"");
    }

    /// WS-9.2: the listing classifies every row it returns, so the view never has to try a
    /// kill to find out what a row is.
    #[cfg(windows)]
    #[test]
    fn the_listing_classifies_this_process_s_own_port_as_yavin() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port is free");
        let port = held
            .local_addr()
            .expect("a bound listener has an address")
            .port();
        let listed = detect(&std::collections::HashMap::new()).expect("the ports are listed");
        let mine = listed
            .iter()
            .find(|row| row.port == port && row.pid == std::process::id())
            .expect("the port this test holds is listed");
        assert_eq!(
            mine.owner,
            PortOwner::Yavin,
            "the test process is Yavin here"
        );
        assert!(
            listed.iter().all(|row| row.owner != PortOwner::Unknown),
            "every row is classified"
        );
        drop(held);
    }

    #[test]
    fn a_different_process_on_the_same_port_is_kept_separate() {
        // Distinct pids are genuinely distinct listeners; only duplicates of one are merged.
        let ports = tidy(vec![
            ListeningPort {
                port: 8080,
                address: "127.0.0.1".into(),
                pid: 1,
                process: "a".into(),
                ..Default::default()
            },
            ListeningPort {
                port: 8080,
                address: "127.0.0.2".into(),
                pid: 2,
                process: "b".into(),
                ..Default::default()
            },
        ]);
        assert_eq!(ports.len(), 2);
    }
}
