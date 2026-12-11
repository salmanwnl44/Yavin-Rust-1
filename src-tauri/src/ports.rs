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

use ide_workspace::process::capture_within;
use serde::Serialize;
use std::collections::HashMap;
use std::process::Command;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ListeningPort {
    pub port: u16,
    /// The address it listens on, e.g. `127.0.0.1` (this machine only) or `0.0.0.0` (any).
    pub address: String,
    pub pid: u32,
    /// Empty when the owning process could not be named, which is normal for ports owned by
    /// another user or by the system.
    pub process: String,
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
/// The exit status is checked, not just the stdout: `taskkill` reports "could not be
/// terminated" on stderr with a nonzero code, and returning only stdout meant a refused kill
/// looked like a success. A failed `netstat` was worse -- an empty list, which the view
/// renders as the cheerful "nothing is listening" rather than an error.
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
                        process: String::new(),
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
                        process: String::new(),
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

#[cfg(not(windows))]
fn with_names(mut ports: Vec<ListeningPort>) -> Vec<ListeningPort> {
    // Names are a separate call on Windows; a failure there leaves the ports listed without
    // names rather than failing the whole view, which is still useful.
    if let Ok(list) = run("tasklist", &["/FO", "CSV", "/NH"]) {
        let names = parse_tasklist(&list);
        for port in &mut ports {
            if let Some(name) = names.get(&port.pid) {
                port.process = name.clone();
            }
        }
    }
    ports
}

#[cfg(windows)]
fn detect() -> Result<Vec<ListeningPort>, String> {
    Ok(tidy(with_names(listeners()?)))
}

#[cfg(not(windows))]
fn detect() -> Result<Vec<ListeningPort>, String> {
    // `lsof` is absent from minimal Linux images, where `ss` is the modern equivalent, so
    // whichever is present is used and only a failure of both is reported.
    match run("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN"]) {
        Ok(text) => Ok(tidy(parse_lsof(&text))),
        Err(lsof_error) => match run("ss", &["-ltnp"]) {
            Ok(text) => Ok(tidy(parse_ss(&text))),
            Err(ss_error) => Err(format!(
                "Neither lsof nor ss could list local ports. {lsof_error} {ss_error}"
            )),
        },
    }
}

#[tauri::command]
pub async fn list_listening_ports() -> Result<Vec<ListeningPort>, String> {
    tauri::async_runtime::spawn_blocking(detect)
        .await
        .map_err(|e| e.to_string())?
}

/// Ends the process holding a port.
///
/// Takes the pid as well as the port, and requires both to still match a listening entry.
/// Port alone was wrong: two processes can listen on the same port number on different
/// interfaces -- the view shows a row for each -- and picking "the first with this port"
/// meant Stop on the second row killed the first one's process.
///
/// Re-enumerating is a real check rather than a formality, but it is not atomic: a pid can be
/// recycled between the listing and the kill. That window is why it refuses to touch this
/// process's own tree and the system idle/kernel pids, which are the outcomes that would be
/// unrecoverable rather than merely annoying.
#[tauri::command]
pub async fn stop_listening_process(port: u16, pid: u32) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        if pid == 0 || pid == 4 {
            return Err("That port belongs to the operating system and cannot be stopped.".into());
        }
        if pid == std::process::id() {
            return Err("That port belongs to Yavin itself.".into());
        }
        // The process is ended with everything it started. If Yavin is among those -- the
        // port's holder is what launched Yavin: a development server's shell, a script that
        // opened the IDE -- stopping it would end Yavin too, unsaved work and all (WS-9).
        if is_ancestor(&process_parents(), pid, std::process::id()) {
            return Err(
                "That port belongs to the process Yavin was started from. Stopping it would close Yavin as well."
                    .into(),
            );
        }

        let holder = detect()?
            .into_iter()
            .find(|listening| listening.port == port && listening.pid == pid)
            .ok_or_else(|| {
                format!("Nothing with process {pid} is listening on port {port} any more.")
            })?;

        let target = holder.pid.to_string();
        if cfg!(windows) {
            run("taskkill", &["/PID", &target, "/T", "/F"])
        } else {
            run("kill", &[&target])
        }
        .map(|_| ())
    })
    .await
    .map_err(|e| e.to_string())?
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
            },
            ListeningPort {
                port: 2,
                address: "127.0.0.1".into(),
                pid: std::process::id(),
                process: String::new(),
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
            },
            ListeningPort {
                port: 5173,
                address: "0.0.0.0".into(),
                pid: 23188,
                process: "node.exe".into(),
            },
            ListeningPort {
                port: 80,
                address: "0.0.0.0".into(),
                pid: 4,
                process: "System".into(),
            },
        ]);
        assert_eq!(ports.len(), 2, "one row per port and process");
        assert_eq!(ports[0].port, 80, "lowest port first");
        assert_eq!(
            ports[1].process, "node.exe",
            "the row that names its process is the one kept"
        );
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
            },
            ListeningPort {
                port: 8080,
                address: "127.0.0.2".into(),
                pid: 2,
                process: "b".into(),
            },
        ]);
        assert_eq!(ports.len(), 2);
    }
}
