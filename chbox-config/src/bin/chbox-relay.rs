//! Host side of chbox's vsock connections: port forwards and the Nix daemon.
//!
//! `chbox-relay VSOCK_SOCKET [to-vm FORWARD | to-host FORWARD | nix-daemon]...`
//!
//! to-vm: listens on the forward's host address and port. For every connection
//! it opens a vsock connection to the VM through cloud-hypervisor's socket (its
//! handshake: send "CONNECT <port>\n", get "OK <port>\n"), to port VSOCK_BASE +
//! the VM port, where the guest relays to 127.0.0.1.
//!
//! to-host: the guest listens on its 127.0.0.1 and connects to the host (vsock
//! CID 2) on port VSOCK_BASE + the host port, which cloud-hypervisor turns into
//! a connection to VSOCK_SOCKET_<port>. The relay listens there and connects to
//! the host's 127.0.0.1 and port, nothing else.
//!
//! nix-daemon: the guest's Nix daemon socket leads to port NIX_DAEMON_PORT. For
//! every connection the relay starts the host's `nix daemon --stdio`, as an
//! untrusted client of the host's store: it processes each request itself and
//! passes it on to the real daemon only as far as an untrusted user may.
//!
//! Prints "ready" once everything listens, so run.sh can fail early; after
//! that it's silent, since it shares the terminal with the VM.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;

use chbox_config::config::{Dir, Forward};

/// The vsock ports for forwards are this plus the port they lead to: above
/// 1023, so the guest side needs no privileges, and clear of anything else
/// using vsock.
const VSOCK_BASE: u32 = 1 << 16;

/// The guest's Nix daemon socket connects here (guest.nix has the same number).
const NIX_DAEMON_PORT: u32 = 50000;

trait Stream: Read + Write + Send + Sized + 'static {
    fn try_clone(&self) -> io::Result<Self>;
    fn shutdown_write(&self);
}

impl Stream for TcpStream {
    fn try_clone(&self) -> io::Result<Self> {
        TcpStream::try_clone(self)
    }
    fn shutdown_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
}

impl Stream for UnixStream {
    fn try_clone(&self) -> io::Result<Self> {
        UnixStream::try_clone(self)
    }
    fn shutdown_write(&self) {
        let _ = self.shutdown(Shutdown::Write);
    }
}

/// Copies both ways until both sides are done, passing on half-closes.
fn splice(a: impl Stream, b: impl Stream) -> io::Result<()> {
    let (mut a2, mut b2) = (a.try_clone()?, b.try_clone()?);
    let other = thread::spawn(move || {
        let _ = io::copy(&mut a2, &mut b2);
        b2.shutdown_write();
    });
    let (mut a, mut b) = (a, b);
    let _ = io::copy(&mut b, &mut a);
    a.shutdown_write();
    let _ = other.join();
    Ok(())
}

fn connect_vm(socket: &Path, port: u32) -> io::Result<UnixStream> {
    let mut vsock = UnixStream::connect(socket)?;
    vsock.write_all(format!("CONNECT {port}\n").as_bytes())?;
    // Byte by byte: what follows the line belongs to the connection.
    let mut reply = Vec::new();
    let mut reader = BufReader::with_capacity(1, &vsock);
    reader.read_until(b'\n', &mut reply)?;
    if !reply.starts_with(b"OK ") {
        return Err(io::Error::other("vsock connection refused"));
    }
    Ok(vsock)
}

fn serve_to_vm(listener: TcpListener, socket: PathBuf, port: u32) {
    for conn in listener.incoming() {
        let Ok(tcp) = conn else { continue };
        let socket = socket.clone();
        thread::spawn(move || {
            let _ = tcp.set_nodelay(true);
            // If the VM has nothing listening, dropping tcp resets the client.
            if let Ok(vsock) = connect_vm(&socket, port) {
                let _ = splice(tcp, vsock);
            }
        });
    }
}

fn serve_to_host(listener: UnixListener, port: u16) {
    for conn in listener.incoming() {
        let Ok(vsock) = conn else { continue };
        thread::spawn(move || {
            // If nothing listens on the host, dropping vsock closes the VM side.
            if let Ok(tcp) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)) {
                let _ = tcp.set_nodelay(true);
                let _ = splice(tcp, vsock);
            }
        });
    }
}

/// Like io::copy, without its splice() shortcut for pipes: from a pipe into a
/// socket, splice() waits for as much data as it asked for, so a short message
/// (like the daemon's handshake) would never arrive.
fn pump(from: &mut impl Read, to: &mut impl Write) -> io::Result<()> {
    let mut buf = vec![0; 1 << 16];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => to.write_all(&buf[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn serve_nix_daemon(listener: UnixListener) {
    for conn in listener.incoming() {
        let Ok(vsock) = conn else { continue };
        thread::spawn(move || {
            // The host's own nix, matching its daemon. Its stderr would end up
            // on the VM's console, so it goes nowhere; the client in the VM
            // gets errors through the protocol.
            let child = Command::new("nix")
                .args([
                    "--extra-experimental-features",
                    "nix-command daemon-trust-override mounted-ssh-store",
                    "daemon",
                    "--stdio",
                    "--process-ops",
                    "--force-untrusted",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            let Ok(mut child) = child else { return };
            let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take())
            else {
                return;
            };
            let Ok(mut from_vm) = vsock.try_clone() else {
                return;
            };
            let to_daemon = thread::spawn(move || {
                let _ = pump(&mut from_vm, &mut stdin);
                // Dropping stdin: the daemon sees the client is gone.
            });
            let mut to_vm = vsock;
            let _ = pump(&mut stdout, &mut to_vm);
            let _ = to_vm.shutdown(Shutdown::Write);
            let _ = to_daemon.join();
            let _ = child.wait();
        });
    }
}

const USAGE: &str =
    "usage: chbox-relay VSOCK_SOCKET [to-vm FORWARD | to-host FORWARD | nix-daemon]...";

/// A listener on cloud-hypervisor's socket for the guest's connections to `port`.
fn listen_for_guest(socket: &Path, port: u32) -> Result<UnixListener, String> {
    let mut path = socket.as_os_str().to_owned();
    path.push(format!("_{port}"));
    UnixListener::bind(&path)
        .map_err(|e| format!("cannot listen on {}: {e}", Path::new(&path).display()))
}

fn run(args: &[String]) -> Result<(), String> {
    let [socket, rest @ ..] = args else {
        return Err(USAGE.into());
    };
    let socket = PathBuf::from(socket);
    let mut workers: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
    let mut args = rest.iter();
    // Bind everything first: then the threads only serve.
    while let Some(arg) = args.next() {
        let mut forward = |dir| match args.next() {
            Some(f) => Forward::parse(f, dir),
            None => Err(USAGE.to_string()),
        };
        match arg.as_str() {
            "to-vm" => {
                let f = forward(Dir::ToVm)?;
                let listener = TcpListener::bind((f.addr, f.host))
                    .map_err(|e| format!("cannot listen on {}:{}: {e}", f.addr, f.host))?;
                let (socket, port) = (socket.clone(), VSOCK_BASE + u32::from(f.guest));
                workers.push(Box::new(move || serve_to_vm(listener, socket, port)));
            }
            "to-host" => {
                let f = forward(Dir::ToHost)?;
                let listener = listen_for_guest(&socket, VSOCK_BASE + u32::from(f.host))?;
                workers.push(Box::new(move || serve_to_host(listener, f.host)));
            }
            "nix-daemon" => {
                let listener = listen_for_guest(&socket, NIX_DAEMON_PORT)?;
                workers.push(Box::new(move || serve_nix_daemon(listener)));
            }
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    println!("ready");
    let threads: Vec<_> = workers.into_iter().map(thread::spawn).collect();
    for t in threads {
        let _ = t.join();
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("chbox: error: {e}");
            ExitCode::FAILURE
        }
    }
}
