// Copyright 2026, Horizen Labs, Inc.

// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

//! Messages exchanged with the worker over its stdin/stdout: SCALE encoded and prefixed by
//! their length as a little-endian `u32`.

use codec::{Decode, Encode};
use std::{
    io::{self, Read, Write},
    sync::Arc,
};
use verifier_precheck_runtime_api::PrecheckWork;

/// The maximum size of a message: the runtime code is the biggest one.
const MAX_FRAME_SIZE: usize = 128 * 1024 * 1024;

#[derive(Debug, Encode, Decode)]
pub(super) enum Request {
    /// Compile the runtime: the following `Verify` requests run against it.
    Load {
        code_hash: Vec<u8>,
        code: Arc<Vec<u8>>,
        heap_pages: Option<u64>,
        default_heap_pages: Option<u64>,
        cache_path: Option<String>,
    },
    /// Run all the jobs, also those after a failing one, stopping at the first trap.
    Verify(Arc<PrecheckWork>),
}

#[derive(Debug, Encode, Decode)]
pub(super) enum Response {
    Loaded(Result<(), String>),
    Verified(Verdict),
}

#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub(super) enum Verdict {
    /// Every job succeeded.
    Valid,
    /// Every job ran, and some failed: the first failure.
    Invalid(String),
    /// A job trapped: the extrinsic cannot be applied.
    Trapped(String),
}

pub(super) fn write_frame(w: &mut impl Write, msg: &impl Encode) -> io::Result<()> {
    let bytes = msg.encode();
    let len = u32::try_from(bytes.len())
        .ok()
        .filter(|l| *l as usize <= MAX_FRAME_SIZE)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "message too big"))?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&bytes)?;
    w.flush()
}

/// Read the next message: `None` if the stream is closed before it starts.
pub(super) fn read_frame<T: Decode>(r: &mut impl Read) -> io::Result<Option<T>> {
    let mut len = [0_u8; 4];
    match r.read_exact(&mut len) {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        res => res?,
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too big",
        ));
    }
    let mut bytes = vec![0_u8; len];
    r.read_exact(&mut bytes)?;
    T::decode(&mut bytes.as_slice())
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_roundtrip() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &Response::Verified(Verdict::Invalid("no".into()))).unwrap();
        write_frame(&mut buf, &Response::Loaded(Ok(()))).unwrap();
        let mut r = buf.as_slice();
        assert!(matches!(
            read_frame::<Response>(&mut r).unwrap(),
            Some(Response::Verified(Verdict::Invalid(m))) if m == "no"
        ));
        assert!(matches!(
            read_frame::<Response>(&mut r).unwrap(),
            Some(Response::Loaded(Ok(())))
        ));
        assert!(read_frame::<Response>(&mut r).unwrap().is_none());
    }

    #[test]
    fn reject_oversized_frame() {
        let mut buf = (u32::MAX).to_le_bytes().to_vec();
        buf.extend([0; 8]);
        assert!(read_frame::<Response>(&mut buf.as_slice()).is_err());
    }
}
