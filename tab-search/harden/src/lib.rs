//! Process hardening shared by tab-searchd and tab-search-host, applied at
//! startup no matter how they are started (systemd adds its own sandbox on
//! top of the daemon; Chrome starts the host).
//!
//! 1. Network: neither process may reach any network. If it is
//!    not already in an isolated network namespace (systemd PrivateNetwork),
//!    it creates one for itself (unprivileged user + network namespace), then
//!    verifies: only loopback may exist, and a TCP connect must fail. If the
//!    check fails, the process refuses to run.
//! 2. No capabilities, no_new_privs, not dumpable (no core files, and other
//!    processes of the same user can't ptrace it or read its memory —
//!    ptrace_scope is 0 on this system, so this matters).
//! 3. Landlock: the filesystem is reduced to its own three directories
//!    (read-write) and the system directories (read-only); TCP bind/connect
//!    denied by the kernel.

use std::io;
use std::path::Path;

pub struct Report {
    pub network: &'static str,
    pub network_isolated: bool,
    pub landlock: String,
    pub dumpable: bool,
}

fn interfaces() -> io::Result<Vec<String>> {
    let s = std::fs::read_to_string("/proc/self/net/dev")?;
    Ok(s.lines()
        .skip(2)
        .filter_map(|l| l.split(':').next())
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect())
}

fn only_loopback() -> bool {
    match interfaces() {
        Ok(ifs) => ifs.iter().all(|i| i == "lo"),
        // RestrictAddressFamilies/ProtectProc may hide it; the connect test decides.
        Err(_) => true,
    }
}

/// Tries TCP to documentation-only addresses (RFC 5737 / RFC 3849): they are
/// never routed to anyone, so even on a normal network this contacts nobody.
/// "Blocked" means the kernel refused at once (no route, no permission, no
/// such address family); a timeout means packets could leave, so it counts
/// as NOT blocked.
fn tcp_blocked() -> bool {
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;
    let targets: [SocketAddr; 2] = ["192.0.2.1:9".parse().unwrap(), "[2001:db8::1]:9".parse().unwrap()];
    targets.iter().all(|a| match TcpStream::connect_timeout(a, Duration::from_millis(300)) {
        Ok(_) => false,
        Err(e) => matches!(
            e.raw_os_error(),
            Some(libc::ENETUNREACH | libc::EACCES | libc::EPERM | libc::EAFNOSUPPORT | libc::EADDRNOTAVAIL)
        ),
    })
}

fn write_file(path: &str, s: &str) -> io::Result<()> {
    std::fs::write(path, s)
}

/// Must run before any thread is started (unshare(CLONE_NEWUSER) requires a
/// single-threaded process).
pub fn isolate_network() -> io::Result<&'static str> {
    // Only probe when no real interface is visible, so a normal network never
    // even sees the (unroutable) probe.
    if only_loopback() && tcp_blocked() {
        return Ok("isolated by the service manager");
    }
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET) } != 0 {
        return Err(io::Error::last_os_error());
    }
    write_file("/proc/self/setgroups", "deny")?;
    write_file("/proc/self/uid_map", &format!("{uid} {uid} 1"))?;
    write_file("/proc/self/gid_map", &format!("{gid} {gid} 1"))?;
    if only_loopback() && tcp_blocked() {
        Ok("own network namespace (no interfaces)")
    } else {
        Err(io::Error::other("network still reachable after unshare"))
    }
}

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

pub fn drop_privileges() -> io::Result<()> {
    unsafe {
        // Capabilities gained inside our own user namespace: drop them all.
        for cap in 0..64 {
            libc::prctl(libc::PR_CAPBSET_DROP, cap, 0, 0, 0);
        }
        let h = CapHeader { version: 0x2008_0522, pid: 0 };
        let d = [CapData { effective: 0, permitted: 0, inheritable: 0 }; 2];
        if libc::syscall(libc::SYS_capset, &h as *const CapHeader, d.as_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        let zero = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        libc::setrlimit(libc::RLIMIT_CORE, &zero);
    }
    Ok(())
}

pub fn dumpable() -> bool {
    unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) != 0 }
}

pub fn landlock(rw: &[&Path], ro: &[&Path]) -> String {
    use landlock::{
        ABI, Access, AccessFs, AccessNet, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus,
        path_beneath_rules,
    };
    let abi = ABI::V5;
    let result = (|| -> Result<RulesetStatus, landlock::RulesetError> {
        let status = Ruleset::default()
            .handle_access(AccessFs::from_all(abi))?
            .handle_access(AccessNet::from_all(abi))?
            .create()?
            .add_rules(path_beneath_rules(rw, AccessFs::from_all(abi)))?
            .add_rules(path_beneath_rules(ro, AccessFs::from_read(abi)))?
            .restrict_self()?;
        Ok(status.ruleset)
    })();
    match result {
        Ok(RulesetStatus::FullyEnforced) => "fully enforced".into(),
        Ok(RulesetStatus::PartiallyEnforced) => "partially enforced (older kernel)".into(),
        Ok(RulesetStatus::NotEnforced) => "not supported by this kernel".into(),
        Err(e) => format!("error: {e}"),
    }
}

pub fn report(network: &'static str, landlock: String) -> Report {
    Report { network, network_isolated: only_loopback() && tcp_blocked(), landlock, dumpable: dumpable() }
}
