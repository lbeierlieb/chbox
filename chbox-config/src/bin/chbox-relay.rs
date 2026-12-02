//! Host side of chbox's port forwards over vsock.
//!
//! `chbox-relay VSOCK_SOCKET (to-vm FORWARD | to-host FORWARD)...`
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
//! Prints "ready" once everything listens, so run.sh can fail early; after
//! that it's silent, since it shares the terminal with the VM.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;

use chbox_config::config::{Dir, Forward};

/// The vsock ports for forwards are this plus the port they lead to: above
/// 1023, so the guest side needs no privileges, and clear of anything else
/// using vsock.
const VSOCK_BASE: u32 = 1 << 16;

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

const USAGE: &str = "usage: chbox-relay VSOCK_SOCKET (to-vm FORWARD | to-host FORWARD)...";

fn run(args: &[String]) -> Result<(), String> {
    let [socket, rest @ ..] = args else {
        return Err(USAGE.into());
    };
    if rest.len() % 2 != 0 {
        return Err(USAGE.into());
    }
    let socket = PathBuf::from(socket);
    let mut workers = Vec::new();
    for pair in rest.chunks(2) {
        let dir = match pair[0].as_str() {
            "to-vm" => Dir::ToVm,
            "to-host" => Dir::ToHost,
            other => return Err(format!("unknown direction {other}")),
        };
        let f = Forward::parse(&pair[1], dir)?;
        // Bind everything first: then the threads only serve.
        workers.push(match dir {
            Dir::ToVm => {
                let listener = TcpListener::bind((f.addr, f.host))
                    .map_err(|e| format!("cannot listen on {}:{}: {e}", f.addr, f.host))?;
                let (socket, port) = (socket.clone(), VSOCK_BASE + u32::from(f.guest));
                Box::new(move || serve_to_vm(listener, socket, port)) as Box<dyn FnOnce() + Send>
            }
            Dir::ToHost => {
                let mut path = socket.clone().into_os_string();
                path.push(format!("_{}", VSOCK_BASE + u32::from(f.host)));
                let listener = UnixListener::bind(&path)
                    .map_err(|e| format!("cannot listen on {}: {e}", Path::new(&path).display()))?;
                Box::new(move || serve_to_host(listener, f.host))
            }
        });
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
