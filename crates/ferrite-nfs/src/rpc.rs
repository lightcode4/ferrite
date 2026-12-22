//! RPC over TCP: record marking, call parsing, reply writing (RFC 5531).
//!
//! NFS on TCP is a stream of *records*, each prefixed by a 4-byte mark (high bit set on the last
//! fragment, low 31 bits a byte length). Everything here treats the socket as untrusted: a mark
//! that claims more than `MAX_RECORD` bytes is refused instead of buffered, and a call that does not
//! decode cleanly is answered with `MSG_DENIED`/`GARBAGE_ARGS`, never a panic (INV-4).

use std::io::{self, Read, Write};

use crate::xdr::{Reader, Writer};

/// No NFSv3 request legitimately approaches this; it is a bound, not a target.
pub const MAX_RECORD: usize = 1 << 20;

pub const MSG_CALL: u32 = 0;
pub const MSG_REPLY: u32 = 1;

pub const MSG_ACCEPTED: u32 = 0;
pub const MSG_DENIED: u32 = 1;

pub const SUCCESS: u32 = 0;
pub const PROG_UNAVAIL: u32 = 1;
pub const PROG_MISMATCH: u32 = 2;
pub const PROC_UNAVAIL: u32 = 3;
pub const GARBAGE_ARGS: u32 = 4;

pub const AUTH_NULL: u32 = 0;
pub const AUTH_UNIX: u32 = 1;

pub const RPC_VERSION: u32 = 2;

/// Who is asking. NFSv3 carries it in `AUTH_UNIX`; the machine name is ignored and the uid/gid are
/// what the mount maps to `MountOptions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credentials {
    pub uid: u32,
    pub gid: u32,
    /// Supplementary groups, kept because a future access check may want them.
    pub gids: Vec<u32>,
}

/// The decoded head of a call, with the arguments left unread for the procedure to interpret.
#[derive(Debug)]
pub struct Call<'a> {
    pub xid: u32,
    pub program: u32,
    pub version: u32,
    pub procedure: u32,
    pub credentials: Option<Credentials>,
    /// The argument body, already bounds-checked against the record.
    pub args: &'a [u8],
}

/// Read one record: reassembles fragments until the last-marked one.
pub fn read_record<R: Read>(stream: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut record = Vec::new();
    loop {
        let mut head = [0u8; 4];
        match stream.read_exact(&mut head) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let mark = u32::from_be_bytes(head);
        let last = mark & 0x8000_0000 != 0;
        let len = (mark & 0x7fff_ffff) as usize;
        if len > MAX_RECORD || record.len() + len > MAX_RECORD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "rpc record too large",
            ));
        }
        let start = record.len();
        record.resize(start + len, 0);
        stream.read_exact(&mut record[start..])?;
        if last {
            return Ok(Some(record));
        }
    }
}

/// Write one record as a single fragment.
pub fn write_record<W: Write>(stream: &mut W, body: &[u8]) -> io::Result<()> {
    if body.len() > MAX_RECORD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "rpc reply too large",
        ));
    }
    let mut framed = Vec::with_capacity(body.len() + 4);
    framed.extend_from_slice(&(0x8000_0000u32 | body.len() as u32).to_be_bytes());
    framed.extend_from_slice(body);
    stream.write_all(&framed)?;
    stream.flush()
}

/// Parse a call. Returns `Err(check)` when the reply must be a denial rather than a result.
///
/// The distinction matters: `PROG_MISMATCH` needs the RPC version echoed, so the caller is given
/// the accept status to send back instead of a half-parsed call.
pub fn parse_call(record: &[u8]) -> Result<Call<'_>, Denial> {
    let mut r = Reader::new(record);
    let xid = r.u32().ok_or(Denial::new(0, GARBAGE_ARGS))?;
    let msg_type = r.u32().ok_or(Denial::new(xid, GARBAGE_ARGS))?;
    if msg_type != MSG_CALL {
        return Err(Denial::new(xid, GARBAGE_ARGS));
    }
    let rpcvers = r.u32().ok_or(Denial::new(xid, GARBAGE_ARGS))?;
    let program = r.u32().ok_or(Denial::new(xid, GARBAGE_ARGS))?;
    let version = r.u32().ok_or(Denial::new(xid, GARBAGE_ARGS))?;
    let procedure = r.u32().ok_or(Denial::new(xid, GARBAGE_ARGS))?;

    let cred_flavor = r.u32().ok_or(Denial::new(xid, GARBAGE_ARGS))?;
    let cred_body = r.opaque().ok_or(Denial::new(xid, GARBAGE_ARGS))?;
    let verf_flavor = r.u32().ok_or(Denial::new(xid, GARBAGE_ARGS))?;
    let _verf_body = r.opaque().ok_or(Denial::new(xid, GARBAGE_ARGS))?;

    if rpcvers != RPC_VERSION {
        // MSG_DENIED with RPC_MISMATCH and the only version we speak.
        return Err(Denial {
            xid,
            accept: None,
            rpc_mismatch: Some(RPC_VERSION),
        });
    }

    let credentials = match cred_flavor {
        AUTH_UNIX => parse_auth_unix(cred_body).ok_or(Denial::new(xid, GARBAGE_ARGS))?,
        // AUTH_NULL would let any local process act as any user; a filesystem that ignores who is
        // asking cannot honour a read-only promise (ADR-0005).
        AUTH_NULL => return Err(Denial::new(xid, GARBAGE_ARGS)),
        _ => return Err(Denial::new(xid, GARBAGE_ARGS)),
    };
    if verf_flavor != AUTH_NULL {
        return Err(Denial::new(xid, GARBAGE_ARGS));
    }

    let args = record.get(record.len() - r.left()..).unwrap_or(&[]);
    Ok(Call {
        xid,
        program,
        version,
        procedure,
        credentials: Some(credentials),
        args,
    })
}

fn parse_auth_unix(body: &[u8]) -> Option<Credentials> {
    let mut r = Reader::new(body);
    let _stamp = r.u32()?;
    let _machine = r.string()?;
    let uid = r.u32()?;
    let gid = r.u32()?;
    let count = r.u32()?;
    if count > 16 {
        return None;
    }
    let mut gids = Vec::with_capacity(count as usize);
    for _ in 0..count {
        gids.push(r.u32()?);
    }
    Some(Credentials { uid, gid, gids })
}

/// A reply the caller must send instead of a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denial {
    pub xid: u32,
    /// `Some(accept_status)` for `MSG_ACCEPTED` denials, `None` for RPC version mismatch.
    pub accept: Option<u32>,
    pub rpc_mismatch: Option<u32>,
}

impl Denial {
    pub fn new(xid: u32, accept: u32) -> Self {
        Self {
            xid,
            accept: Some(accept),
            rpc_mismatch: None,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(32);
        w.u32(self.xid).u32(MSG_REPLY).u32(MSG_DENIED);
        match self.rpc_mismatch {
            Some(version) => {
                w.u32(0).u32(version).u32(version); // RPC_MISMATCH, low, high
            }
            None => {
                w.u32(1)
                    .u32(self.accept.unwrap_or(GARBAGE_ARGS))
                    .u32(0)
                    .u32(0);
            }
        }
        w.bytes
    }
}

/// Begin an accepted reply: the verifier is always AUTH_NULL, then the accept status.
pub fn reply_head(xid: u32, accept: u32) -> Writer {
    let mut w = Writer::with_capacity(64);
    w.u32(xid)
        .u32(MSG_REPLY)
        .u32(MSG_ACCEPTED)
        .u32(AUTH_NULL)
        .u32(0)
        .u32(accept);
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call_bytes(xid: u32, prog: u32, vers: u32, proc: u32, uid: u32, args: &[u8]) -> Vec<u8> {
        let mut cred = Writer::new();
        cred.u32(0).string("host").u32(uid).u32(20).u32(0);
        let mut w = Writer::new();
        w.u32(xid)
            .u32(MSG_CALL)
            .u32(RPC_VERSION)
            .u32(prog)
            .u32(vers)
            .u32(proc);
        w.u32(AUTH_UNIX).opaque(&cred.bytes);
        w.u32(AUTH_NULL).opaque(&[]);
        w.bytes.extend_from_slice(args);
        w.bytes
    }

    #[test]
    fn a_call_decodes_with_its_credentials_and_arguments() {
        let bytes = call_bytes(7, 100003, 3, 6, 501, &[0, 0, 0, 1]);
        let call = parse_call(&bytes).expect("a well-formed call");
        assert_eq!(call.xid, 7);
        assert_eq!(call.program, 100003);
        assert_eq!(call.version, 3);
        assert_eq!(call.procedure, 6);
        assert_eq!(
            call.credentials,
            Some(Credentials {
                uid: 501,
                gid: 20,
                gids: vec![]
            })
        );
        assert_eq!(call.args, &[0, 0, 0, 1]);
    }

    #[test]
    fn anonymous_credentials_are_refused() {
        let mut w = Writer::new();
        w.u32(9)
            .u32(MSG_CALL)
            .u32(RPC_VERSION)
            .u32(100003)
            .u32(3)
            .u32(0);
        w.u32(AUTH_NULL).opaque(&[]);
        w.u32(AUTH_NULL).opaque(&[]);
        let denial = parse_call(&w.bytes).expect_err("AUTH_NULL must be refused");
        assert_eq!(denial.accept, Some(GARBAGE_ARGS));
    }

    #[test]
    fn a_wrong_rpc_version_gets_a_mismatch_reply() {
        let mut w = Writer::new();
        w.u32(11).u32(MSG_CALL).u32(1).u32(100003).u32(3).u32(0);
        w.u32(AUTH_UNIX).opaque(&[0; 4]);
        w.u32(AUTH_NULL).opaque(&[]);
        let denial = parse_call(&w.bytes).expect_err("rpcvers 1 is not ours");
        assert_eq!(denial.rpc_mismatch, Some(RPC_VERSION));
    }

    #[test]
    fn a_truncated_call_is_garbage_not_a_panic() {
        let bytes = call_bytes(5, 100003, 3, 0, 0, &[]);
        for cut in 0..bytes.len() {
            let _ = parse_call(&bytes[..cut]);
        }
    }

    #[test]
    fn records_reassemble_across_fragments() {
        let mut framed = Vec::new();
        framed.extend_from_slice(&3u32.to_be_bytes()); // not last
        framed.extend_from_slice(b"abc");
        framed.extend_from_slice(&(0x8000_0000u32 | 2).to_be_bytes()); // last
        framed.extend_from_slice(b"de");
        let mut cursor = std::io::Cursor::new(framed);
        assert_eq!(
            read_record(&mut cursor).unwrap().as_deref(),
            Some(&b"abcde"[..])
        );
        assert_eq!(read_record(&mut cursor).unwrap(), None, "clean eof");
    }

    #[test]
    fn an_oversized_record_is_refused_before_buffering() {
        let mut framed = (0x8000_0000u32 | 0x00ff_ffff).to_be_bytes().to_vec();
        framed.extend_from_slice(&[0; 8]);
        let mut cursor = std::io::Cursor::new(framed);
        assert!(read_record(&mut cursor).is_err());
    }
}
