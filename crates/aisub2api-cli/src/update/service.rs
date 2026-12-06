//! Only the built-in Linux daemon is restarted automatically. A PID or an HTTP 200
//! on its own is not evidence that we own a service. Unknown managers stay untouched.
use super::Daemon;
use anyhow::{Context, Result, bail, ensure};
use reqwest::blocking::Client;
use std::{
    fs,
    io::{self, Read},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const START_TIMEOUT: Duration = Duration::from_secs(12);
const TICK: Duration = Duration::from_millis(100);
const MARKER: &str = "AISUB2API_UPDATE_INSTANCE";

struct Process {
    pid: i32,
    fd: OwnedFd,
}

impl Process {
    fn open(pid: i32) -> io::Result<Self> {
        // pidfd pins this exact process, so later PID reuse can never redirect SIGTERM.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            pid,
            fd: unsafe { OwnedFd::from_raw_fd(fd as i32) },
        })
    }
    fn exited(&self, timeout: i32) -> io::Result<bool> {
        let mut pfd = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let n = unsafe { libc::poll(&mut pfd, 1, timeout) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n > 0)
    }
    fn stop(&self) -> Result<()> {
        if self.exited(0)? {
            return Ok(());
        }
        let r = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd(),
                libc::SIGTERM,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if r < 0 {
            return Err(io::Error::last_os_error().into());
        }
        ensure!(
            self.exited(crate::SERVER_STOP_TIMEOUT.as_millis() as i32)?,
            "daemon did not exit after SIGTERM; not force-killing it"
        );
        Ok(())
    }
    fn proc(&self) -> PathBuf {
        PathBuf::from(format!("/proc/{}", self.pid))
    }

    fn verify(&self, exe: &Path, pid_file: &Path, marker: Option<&str>) -> Result<()> {
        let proc = self.proc();
        ensure!(
            same_file(
                &fs::metadata(proc.join("ns/net"))?,
                &fs::metadata("/proc/self/ns/net")?
            ),
            "daemon is in another network namespace"
        );
        ensure!(
            fs::metadata(&proc)?.uid() == unsafe { libc::geteuid() },
            "different daemon owner"
        );
        ensure!(
            same_file(&fs::metadata(proc.join("exe"))?, &fs::metadata(exe)?),
            "different executable"
        );
        let args = fs::read(proc.join("cmdline"))?;
        ensure!(
            args.strip_suffix(&[0])
                .unwrap_or(&args)
                .split(|b| *b == 0)
                .skip(1)
                .eq([b"server".as_slice(), b"start", b"--daemon"]),
            "not the built-in daemon command"
        );
        let pid_meta = fs::metadata(pid_file)?;
        ensure!(
            fs::read_dir(proc.join("fd"))?
                .flatten()
                .any(|f| fs::metadata(f.path()).is_ok_and(|m| same_file(&m, &pid_meta))),
            "PID file not held by this process"
        );
        let environ = fs::read(proc.join("environ"))?;
        check_manager(&environ, &fs::read_to_string(proc.join("cgroup"))?)?;
        if let Some(marker) = marker {
            let entry = format!("{MARKER}={marker}");
            ensure!(
                environ.split(|b| *b == 0).any(|s| s == entry.as_bytes()),
                "not the daemon started by this update"
            );
        }
        ensure!(!self.exited(0)?, "daemon exited during discovery");
        Ok(())
    }

    fn owns_listener(&self, addr: SocketAddr) -> Result<bool> {
        let proc = self.proc();
        let (table, address, wildcard) = match addr.ip() {
            IpAddr::V4(ip) => (
                "net/tcp",
                format!("{:08X}", u32::from_ne_bytes(ip.octets())),
                "00000000",
            ),
            IpAddr::V6(ip) => (
                "net/tcp6",
                ip.octets()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|word| format!("{:08X}", u32::from_ne_bytes(*word)))
                    .collect(),
                "00000000000000000000000000000000",
            ),
        };
        let endpoint = format!("{address}:{:04X}", addr.port());
        let any_endpoint = format!("{wildcard}:{:04X}", addr.port());
        let sockets: std::collections::HashSet<_> = fs::read_dir(proc.join("fd"))?
            .flatten()
            .filter_map(|f| fs::read_link(f.path()).ok())
            .collect();
        let table = fs::read_to_string(proc.join(table))?;
        for row in table.lines().skip(1) {
            let fields: Vec<_> = row.split_ascii_whitespace().collect();
            if fields.len() >= 10
                && fields[3] == "0A"
                && (fields[1] == endpoint || (addr.ip().is_loopback() && fields[1] == any_endpoint))
                && sockets.contains(Path::new(&format!("socket:[{}]", fields[9])))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

fn check_manager(environ: &[u8], cgroup: &str) -> Result<()> {
    let managed = environ.split(|b| *b == 0).any(|s| {
        [
            b"INVOCATION_ID=".as_slice(),
            b"NOTIFY_SOCKET=",
            b"SUPERVISOR_ENABLED=",
            b"JOURNAL_STREAM=",
        ]
        .iter()
        .any(|key| s.starts_with(key))
    });
    ensure!(
        !managed
            && !cgroup
                .split(['/', '\n'])
                .any(|s| s.ends_with(".service") && !s.starts_with("user@")),
        "external service manager detected"
    );
    Ok(())
}

fn live_pid(path: &Path) -> Result<Option<Process>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let pid: i32 = text.trim().parse().context("invalid daemon PID file")?;
    ensure!(pid > 1, "invalid daemon PID");
    match Process::open(pid) {
        Ok(p) if !p.exited(0)? => Ok(Some(p)),
        Ok(_) => Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(super) struct Managed {
    original: Process,
    exe: PathBuf,
    pid_file: PathBuf,
    addr: SocketAddr,
    client: Client,
    marker: String,
}

fn configured_address() -> Result<SocketAddr> {
    let path = aisub2api_config::Settings::config_file_path().context("unknown config location")?;
    // A TOML parse error can quote a line containing credentials.
    let settings = aisub2api_config::Settings::load(&path)
        .map_err(|_| anyhow::anyhow!("cannot read or parse server configuration"))?;
    settings
        .validate()
        .context("existing configuration cannot restart the daemon")?;
    let ip: IpAddr = match settings.server.host.trim_matches(['[', ']']) {
        "localhost" | "0.0.0.0" => Ipv4Addr::LOCALHOST.into(),
        "::" => Ipv6Addr::LOCALHOST.into(),
        s => s
            .parse()
            .context("cannot safely check configured listener address")?,
    };
    Ok(SocketAddr::new(ip, settings.server.port))
}

// Never import environment values from another process. If relaunching from this
// shell would change state locations, trust roots or proxies, leave restart to the user.
fn compatible_environment(old: &[u8], current: &[u8]) -> bool {
    fn relevant(env: &[u8]) -> std::collections::BTreeSet<&[u8]> {
        env.split(|b| *b == 0)
            .filter(|entry| {
                let key = entry.split(|b| *b == b'=').next().unwrap_or_default();
                key != MARKER.as_bytes()
                    && (key.starts_with(b"XDG_")
                        || key.starts_with(b"AISUB2API_")
                        || matches!(
                            key,
                            b"HOME"
                                | b"CLAUDE_CONFIG_DIR"
                                | b"SSL_CERT_DIR"
                                | b"SSL_CERT_FILE"
                                | b"RUST_LOG"
                                | b"LD_LIBRARY_PATH"
                                | b"LD_PRELOAD"
                        )
                        || [
                            b"http_proxy".as_slice(),
                            b"https_proxy",
                            b"all_proxy",
                            b"no_proxy",
                        ]
                        .iter()
                        .any(|p| key.eq_ignore_ascii_case(p)))
            })
            .collect()
    }
    relevant(old) == relevant(current)
}

impl Managed {
    pub(super) fn detect(exe: &Path) -> Result<Option<Self>> {
        let pid_file = crate::pid_file_path().context("unknown PID file location")?;
        let Some(original) = live_pid(&pid_file)? else {
            return Ok(None);
        };
        check_manager(
            &fs::read("/proc/self/environ")?,
            &fs::read_to_string("/proc/self/cgroup")?,
        )?;
        original.verify(exe, &pid_file, None)?;
        ensure!(
            compatible_environment(
                &fs::read(original.proc().join("environ"))?,
                &fs::read("/proc/self/environ")?
            ),
            "service environment differs from this shell"
        );
        let addr = configured_address()?;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_millis(600))
            .build()?;
        let managed = Self {
            original,
            exe: exe.into(),
            pid_file,
            addr,
            client,
            marker: String::new(),
        };
        ensure!(
            managed.healthy(&managed.original),
            "could not confirm existing daemon owns a healthy listener"
        );
        Ok(Some(managed))
    }
    fn healthy(&self, p: &Process) -> bool {
        if !p.owns_listener(self.addr).unwrap_or(false) {
            return false;
        }
        let Ok(response) = self
            .client
            .get(format!("http://{}/health", self.addr))
            .send()
        else {
            return false;
        };
        let mut body = Vec::new();
        response.status().is_success()
            && response.take(3).read_to_end(&mut body).is_ok()
            && body == b"ok"
            && p.exited(0).is_ok_and(|done| !done)
    }
}
impl Daemon for Managed {
    fn stop_original(&mut self) -> Result<()> {
        ensure!(
            configured_address()? == self.addr,
            "server configuration changed during update"
        );
        self.original.verify(&self.exe, &self.pid_file, None)?;
        self.original.stop()
    }
    fn start_and_check(&mut self, exe: &Path) -> Result<()> {
        ensure!(
            live_pid(&self.pid_file)?.is_none(),
            "PID file now identifies a running process; not starting a competing service"
        );
        self.marker = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        let status = Command::new(exe)
            .args(["server", "start", "--daemon"])
            .env(MARKER, &self.marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()?;
        ensure!(status.success(), "daemon launcher returned {status}");
        let deadline = Instant::now() + START_TIMEOUT;
        while Instant::now() < deadline {
            if let Ok(Some(p)) = live_pid(&self.pid_file)
                && p.verify(exe, &self.pid_file, Some(&self.marker)).is_ok()
                && self.healthy(&p)
            {
                return Ok(());
            }
            thread::sleep(TICK);
        }
        bail!(
            "new process did not establish a healthy owned listener at {}",
            self.addr
        )
    }
    fn stop_failed_candidate(&mut self, exe: &Path) -> Result<()> {
        if let Some(p) = live_pid(&self.pid_file)? {
            p.verify(exe, &self.pid_file, Some(&self.marker))?;
            p.stop()?;
        }
        Ok(())
    }
}
