//! Host side of chbox's port forwards over vsock.
//!
//! `chbox-relay to-vm VSOCK_SOCKET FORWARD...` listens on each forward's host
//! address and port. For every connection it opens a vsock connection to the
//! VM through cloud-hypervisor's socket (its handshake: send "CONNECT <port>\n",
//! get "OK <port>\n"), to port VSOCK_BASE + the VM port, where the guest
//! relays to 127.0.0.1. Prints "ready" once all ports are bound, so run.sh can
//! fail early; after that it's silent, since it shares the terminal with the VM.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;

use chbox_config::config::Forward;

/// Guest vsock ports for forwards are this plus the VM port: above 1023, so the
/// guest side needs no privileges, and clear of anything else using vsock.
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

fn run(args: &[String]) -> Result<(), String> {
    let [mode, socket, forwards @ ..] = args else {
        return Err("usage: chbox-relay to-vm VSOCK_SOCKET FORWARD...".into());
    };
    if mode != "to-vm" {
        return Err(format!("unknown mode {mode}"));
    }
    let mut listeners = Vec::new();
    for arg in forwards {
        let f = Forward::parse(arg)?;
        let listener = TcpListener::bind((f.addr, f.host))
            .map_err(|e| format!("cannot listen on {}:{}: {e}", f.addr, f.host))?;
        listeners.push((listener, VSOCK_BASE + u32::from(f.guest)));
    }
    println!("ready");
    let mut workers = Vec::new();
    for (listener, port) in listeners {
        let socket = PathBuf::from(socket);
        workers.push(thread::spawn(move || serve_to_vm(listener, socket, port)));
    }
    for w in workers {
        let _ = w.join();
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
