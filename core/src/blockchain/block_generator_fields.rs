use crate::clvm::program::SerializedProgram;
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use std::io::{Cursor, Error, ErrorKind};

pub(crate) fn append(
    program: Option<&SerializedProgram>,
    refs: &[u32],
    raw: Option<&SerializedProgram>,
    version: u8,
    out: &mut Vec<u8>,
    protocol: ChiaProtocolVersion,
) -> Result<(), Error> {
    match version {
        0 if raw.is_none() => {
            out.push(u8::from(program.is_some()));
            if let Some(program) = program {
                program.append_bytes(out, protocol)?;
            }
            u32::try_from(refs.len())
                .map_err(Error::other)?
                .append_bytes(out, protocol)?;
            for height in refs {
                height.append_bytes(out, protocol)?;
            }
        }
        1 if program.is_none() && refs.is_empty() => {
            out.push(2 + u8::from(raw.is_some()));
            if let Some(raw) = raw {
                u32::try_from(raw.as_ref().len())
                    .map_err(Error::other)?
                    .append_bytes(out, protocol)?;
                out.extend_from_slice(raw.as_ref());
            }
        }
        _ => {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "inconsistent transaction generator fields",
            ));
        }
    }
    Ok(())
}

type Fields = (
    Option<SerializedProgram>,
    Vec<u32>,
    Option<SerializedProgram>,
    u8,
);

pub(crate) fn read(
    input: &mut Cursor<&[u8]>,
    protocol: ChiaProtocolVersion,
) -> Result<Fields, Error> {
    let tag = u8::from_bytes(input, protocol)?;
    match tag {
        0 | 1 => {
            let program = (tag == 1)
                .then(|| <SerializedProgram as ChiaSerialize>::from_bytes(input, protocol))
                .transpose()?;
            Ok((program, Vec::from_bytes(input, protocol)?, None, 0))
        }
        2 => Ok((None, Vec::new(), None, 1)),
        3 => {
            let length = u64::from(u32::from_bytes(input, protocol)?);
            let start = input.position();
            let end = start
                .checked_add(length)
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "generator length overflow"))?;
            let payload = input
                .get_ref()
                .get(
                    usize::try_from(start).map_err(Error::other)?
                        ..usize::try_from(end).map_err(Error::other)?,
                )
                .ok_or_else(|| {
                    Error::new(ErrorKind::UnexpectedEof, "truncated generator buffer")
                })?;
            let raw = SerializedProgram::from_bytes(payload);
            input.set_position(end);
            Ok((None, Vec::new(), Some(raw), 1))
        }
        _ => Err(Error::new(
            ErrorKind::InvalidData,
            "unknown block generator version",
        )),
    }
}
