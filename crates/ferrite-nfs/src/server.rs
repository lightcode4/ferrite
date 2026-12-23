//! TCP transport: one thread per connection, one mutex around the engine.
//!
//! The lock is deliberate. NFSv3 clients pipeline requests, but a single volume behind one WAL has
//! one ordering, and pretending otherwise would let a WRITE and a RENAME interleave in the engine
//! where the protocol expects them ordered. The cost is throughput; the alternative is a correctness
//! argument that has to be re-derived for every future mutation (ADR-0005).

use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::nfs::State;
use crate::rpc::{self, Denial, MSG_ACCEPTED, PROC_UNAVAIL, PROG_MISMATCH, PROG_UNAVAIL, SUCCESS};

pub const NFS_PROGRAM: u32 = 100_003;
pub const NFS_VERSION: u32 = 3;
pub const MOUNT_PROGRAM: u32 = 100_005;
pub const MOUNT_VERSION: u32 = 3;

pub struct Server {
    listener: TcpListener,
    stop: Arc<AtomicBool>,
}

impl Server {
    /// Bind on loopback. Port 0 asks the OS for a free one, which is what the tests use.
    pub fn bind(addr: &str) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// A flag the caller can set to make `run` return.
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    /// Serve until the stop flag is set. Each connection gets its own thread; a client that dies
    /// mid-record only takes its own thread with it.
    pub fn run(&self, state: Arc<Mutex<State>>) -> io::Result<()> {
        while !self.stop.load(Ordering::Relaxed) {
            match self.listener.accept() {
                Ok((stream, _peer)) => {
                    // macOS inherits the listener's O_NONBLOCK into accepted sockets, so a
                    // connection would fail its first read with EAGAIN. Put it back to blocking;
                    // the only non-blocking socket in this program is the listener.
                    if stream.set_nonblocking(false).is_err() {
                        continue;
                    }
                    let state = Arc::clone(&state);
                    thread::spawn(move || {
                        // A connection error is the client's problem, not the mount's: the volume
                        // stays consistent because every mutation is a WAL transaction.
                        let _ = serve_connection(stream, state);
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // A listening socket with nothing to accept is the common case, so this is the
                    // loop's idle cost. It was 20 ms, which is also the latency a client pays for
                    // opening a connection when one arrives just after a poll: 1 ms is still 1000
                    // wakeups a second on a socket that is idle almost always.
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e),
            }
        }
        // Stopping is the one clean end a client cannot ask for: macOS never sends `UMNT`. Flush
        // and clear the dirty flag here, so the volume is closed rather than crashed.
        {
            let mut guard = match state.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Err(e) = guard.end_session() {
                eprintln!("ferrite serve: the volume could not be closed cleanly: {e}");
            }
        }
        Ok(())
    }
}

/// Serve one connection until the peer closes it.
pub fn serve_connection(stream: TcpStream, state: Arc<Mutex<State>>) -> io::Result<()> {
    stream.set_nodelay(true)?;
    // `FERRITE_NFS_TRACE=1` prints one line per call. A protocol that fails only against a real
    // client is undebuggable from the client side, and this is cheaper than a packet capture.
    let trace = std::env::var_os("FERRITE_NFS_TRACE").is_some();
    let mut reader = stream.try_clone()?;
    let mut writer = stream;
    // When this connection's first call arrived. `t=` in a trace line is the gap from then, so the
    // space *between* two calls can be read off the log: if the server was idle in between, the
    // client paid for it.
    let t0 = std::time::Instant::now();
    loop {
        let record = match rpc::read_record(&mut reader)? {
            Some(r) => r,
            None => return Ok(()),
        };
        let reply = match rpc::parse_call(&record) {
            Ok(call) => {
                let accept = match (call.program, call.version) {
                    (NFS_PROGRAM, NFS_VERSION) | (MOUNT_PROGRAM, MOUNT_VERSION) => Some(SUCCESS),
                    (NFS_PROGRAM | MOUNT_PROGRAM, _) => Some(PROG_MISMATCH),
                    _ => Some(PROG_UNAVAIL),
                };
                match accept {
                    Some(SUCCESS) => {
                        let mut guard = match state.lock() {
                            Ok(g) => g,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        let started = std::time::Instant::now();
                        let body = if call.program == NFS_PROGRAM {
                            guard.nfs(call.procedure, call.args)
                        } else {
                            guard.mount(call.procedure, call.args)
                        };
                        if trace {
                            let status = crate::xdr::Reader::new(&body).u32().unwrap_or(u32::MAX);
                            // Microseconds, because "which call is slow" is the only question this
                            // trace gets asked and a count of calls cannot answer it. `t=` is the
                            // time since the connection's first call, so the difference between two
                            // consecutive `t + us` values is time neither the server nor the wire
                            // accounted for — the client's own think time.
                            eprint!(
                                "{}",
                                trace_line(
                                    &call,
                                    status,
                                    body.len(),
                                    t0.elapsed().as_micros(),
                                    started.elapsed().as_micros()
                                )
                            );
                        }
                        drop(guard);
                        let mut w = rpc::reply_head(call.xid, SUCCESS);
                        w.bytes.extend_from_slice(&body);
                        w.bytes
                    }
                    Some(status) => rpc::reply_head(call.xid, status).bytes,
                    None => rpc::reply_head(call.xid, PROC_UNAVAIL).bytes,
                }
            }
            Err(Denial {
                xid,
                accept,
                rpc_mismatch,
            }) => Denial {
                xid,
                accept,
                rpc_mismatch,
            }
            .encode(),
        };
        if rpc::write_record(&mut writer, &reply).is_err() {
            return Ok(()); // the client vanished mid-reply; nothing to report
        }
    }
}

/// Send one call and read its reply — the client half, used by the tests and by `ferrite serve
/// --selftest`.
pub fn round_trip(stream: &mut TcpStream, body: &[u8]) -> io::Result<Vec<u8>> {
    rpc::write_record(stream, body)?;
    rpc::read_record(stream).map(|r| r.unwrap_or_default())
}

/// Tell a client why its call was refused, in a form a test can assert on.
pub fn accepted_status(reply: &[u8]) -> Option<u32> {
    let mut r = crate::xdr::Reader::new(reply);
    let _xid = r.u32()?;
    if r.u32()? != rpc::MSG_REPLY {
        return None;
    }
    if r.u32()? != MSG_ACCEPTED {
        return None;
    }
    let _flavor = r.u32()?;
    let _verf = r.opaque()?;
    r.u32()
}

/// Flush and close: the mount point's last words.
pub fn shutdown(writer: &mut TcpStream) -> io::Result<()> {
    writer.flush()
}

/// One line of `FERRITE_NFS_TRACE` output. Split out from the loop that prints it so the format is
/// pinned by a test: anything reading these lines (a profile, a bug report) needs `us=` to stay where
/// it is, and needs the numbers to stay in this order.
pub fn trace_line(
    call: &crate::rpc::Call<'_>,
    status: u32,
    reply: usize,
    t_us: u128,
    us: u128,
) -> String {
    let (prog, vers, proc_) = (call.program, call.version, call.procedure);
    let args = call.args.len();
    format!(
        "nfs trace: prog={prog} vers={vers} proc={proc_} args={args} status={status} reply={reply} t={t_us} us={us}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::trace_line;

    #[test]
    fn t_617_a_trace_line_says_which_call_and_how_long() {
        let call = crate::rpc::Call {
            xid: 7,
            program: 100003,
            version: 3,
            procedure: 8,
            credentials: None,
            args: &[0u8; 60],
        };
        let line = trace_line(&call, 0, 24, 2000, 1823);
        assert_eq!(
            line,
            "nfs trace: prog=100003 vers=3 proc=8 args=60 status=0 reply=24 t=2000 us=1823\n"
        );
        // Parsing is what a reader does: every field must be recoverable by name.
        for (key, value) in [
            ("prog=", "100003"),
            ("vers=", "3"),
            ("proc=", "8"),
            ("args=", "60"),
            ("status=", "0"),
            ("reply=", "24"),
            ("t=", "2000"),
            ("us=", "1823"),
        ] {
            assert!(
                line.contains(&format!("{key}{value}")),
                "{key} lost: {line}"
            );
        }
        assert!(line.ends_with('\n'));
    }
}
