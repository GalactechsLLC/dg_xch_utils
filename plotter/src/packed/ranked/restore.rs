//! Transpose member-major ranked data into standard region order. Each pass
//! keeps its maps resident. Only members outside the final pass need scratch.
use super::{Directory, directory, ranked_reader_bytes};
use crate::{
    PlotInfo, PlotMetadata, PreparedGroup, group, invalid,
    packed::codec as golomb,
    reader::{GroupDirectory, PlotReader},
};
use dg_xch_pos2::compute::{allocate, check_cancelled};
use std::fs::File;
use std::io::{BufReader, BufWriter, Error, Read, Result, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::AtomicBool;

// Enough for 32 k28 member maps, their directories and reader workspace.
const READER_BYTES: u64 = 1072 << 20;

struct Source<'a> {
    file: File,
    dir: Directory,
    info: &'a PlotInfo,
    cancelled: &'a AtomicBool,
    cap: usize,
    base: usize,
    end: usize,
    batch: Vec<Vec<Vec<u64>>>,
}

impl Source<'_> {
    /// Visit the selected members of one standard chunk in ascending order.
    /// Consecutive pairs of chunks share the same ranked region.
    fn visit(
        &mut self,
        members: Range<u16>,
        chunk: u64,
        mut emit: impl FnMut(u16, &[u64]) -> Result<()>,
    ) -> Result<()> {
        check_cancelled(self.cancelled)?;
        let region = chunk as usize / 2;
        if region == self.end {
            self.batch.clear();
            self.base = region;
            // Target 32 MiB of decoded values, with at least one whole region.
            let max_values =
                (self.cap * 2).min(members.len().saturating_mul(super::codec::MAX_COUNT));
            let run = directory::run_size(self.info.is_layered());
            let run_left = run - region % run;
            let mut amount = run_left.min(((4 << 20) / max_values).max(1));
            // When space permits, end on a bundle boundary to avoid
            // decoding the same weighted suffixes again in the next batch.
            if self.info.is_layered() && amount >= super::codec::BUNDLE {
                amount -= amount % super::codec::BUNDLE;
            }
            self.end = region + amount;
            let mut room = [self.cap * 2; directory::MAX_RUN];
            for member in members.clone() {
                let part = self.dir.batch(
                    &mut self.file,
                    self.info,
                    member,
                    region,
                    amount,
                    self.cancelled,
                )?;
                for (left, values) in room.iter_mut().zip(&part) {
                    *left = left
                        .checked_sub(values.len())
                        .ok_or_else(|| invalid("ranked batch exceeds standard fragment limit"))?;
                }
                self.batch.push(part);
            }
        }
        let shift = self.info.k + 6;
        for (member, regions) in members.zip(&self.batch) {
            let values = &regions[region - self.base];
            let mid = values.partition_point(|&x| (x >> shift) & 1 == 0);
            let list = if chunk.is_multiple_of(2) {
                &values[..mid]
            } else {
                &values[mid..]
            };
            if !(1..=golomb::MAX_FRAGMENTS).contains(&list.len()) {
                return Err(invalid("invalid ranked challenge set size"));
            }
            emit(member, list)?;
        }
        Ok(())
    }
}

// All passes share one anonymous file. A buffered stream seeks only on a
// refill and can never consume bytes belonging to the next pass.
struct Window<'a> {
    file: &'a File,
    pos: u64,
    end: u64,
    crc: crc32fast::Hasher,
}

impl Read for Window<'_> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let len = (self.end - self.pos).min(buf.len() as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        self.file.seek(SeekFrom::Start(self.pos))?;
        let n = self.file.read(&mut buf[..len])?;
        self.pos += n as u64;
        self.crc.update(&buf[..n]);
        Ok(n)
    }
}

struct Stream<'a> {
    members: Range<u16>,
    input: BufReader<Window<'a>>,
    crc: u32,
}

impl Stream<'_> {
    fn append(
        &mut self,
        k: u8,
        bytes: &mut Vec<u8>,
        values: &mut Vec<u64>,
        limit: usize,
    ) -> Result<()> {
        let shift = k + 6;
        for member in self.members.clone() {
            let mut len = [0; 2];
            self.input.read_exact(&mut len)?;
            let len = usize::from(u16::from_le_bytes(len));
            if len == 0 || !golomb::valid_size(k, len) {
                return Err(invalid("invalid ranked scratch list length"));
            }
            bytes.resize(len, 0);
            self.input.read_exact(bytes)?;
            let start = values.len();
            golomb::decode(bytes, k, u64::from(member) << shift, values)?;
            // The Golomb codec accepts a wider span than a standard chunk.
            if values.len() == start
                || values.len() > limit
                || values[values.len() - 1] >> shift != u64::from(member)
            {
                return Err(invalid("invalid ranked scratch list"));
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<()> {
        if !self.input.buffer().is_empty() {
            return Err(invalid("trailing ranked scratch bytes"));
        }
        let window = self.input.into_inner();
        if window.pos != window.end || window.crc.finalize() != self.crc {
            return Err(invalid("incomplete or corrupt ranked scratch stream"));
        }
        Ok(())
    }
}

fn spill<'a>(
    source: &mut Source<'_>,
    file: &'a File,
    count: u16,
    width: u16,
    budget: u64,
) -> Result<Vec<Stream<'a>>> {
    let passes = usize::from(count.div_ceil(width));
    let buffer = ((32 << 20) / passes).min(1 << 20);
    let mut streams = allocate(passes)?;
    let mut output = BufWriter::with_capacity(1 << 20, file);
    let mut bytes = Vec::new();
    let k = source.info.k;
    let mut pos = 0;
    for first in (0..count).step_by(usize::from(width)) {
        let members = first..first.saturating_add(width).min(count);
        let mut crc = crc32fast::Hasher::new();
        for chunk in 0..source.info.ranked_regions() * 2 {
            source.visit(members.clone(), chunk, |_, list| {
                bytes.clear();
                bytes.extend_from_slice(&[0; 2]);
                golomb::encode(list, k, chunk << (k + 6), &mut bytes)?;
                let len = u16::try_from(bytes.len() - 2).map_err(Error::other)?;
                bytes[..2].copy_from_slice(&len.to_le_bytes());
                output.write_all(&bytes)?;
                crc.update(&bytes);
                Ok(())
            })?;
        }
        output.flush()?;
        let end = output.stream_position()?;
        let window = Window {
            file,
            pos,
            end,
            crc: crc32fast::Hasher::new(),
        };
        streams.push(Stream {
            members,
            input: BufReader::with_capacity(buffer, window),
            crc: crc.finalize(),
        });
        pos = end;

        // The normal cache pins the first members. Start a fresh cache on
        // the same open file so the next pass never cycles through one slot.
        source.batch.clear();
        source.end = 0;
        source.dir = Directory::load(
            &mut BufReader::new(&mut source.file),
            source.info,
            budget,
            false,
        )?;
        #[cfg(unix)]
        source.dir.use_file(&source.file);
    }
    Ok(streams)
}

pub(in crate::packed) fn restore(
    source: &Path,
    target: &Path,
    metadata: PlotMetadata,
    cancelled: &AtomicBool,
) -> Result<PlotInfo> {
    restore_with_budget(source, target, metadata, cancelled, READER_BYTES)
}

/// Restore a DGXT ranked, DGXT rectangles or DGXP v1 group with a chosen
/// reader cache budget in bytes.
/// Allow at least [super::ranked_reader_bytes], [super::rectangle_reader_bytes]
/// or [super::layered_reader_bytes] respectively for one member.
/// Multiplying by the group size avoids spill files. Output
/// encoding, buffers and the decoded batch use additional working memory.
pub fn restore_ranked(
    source: &Path,
    target: &Path,
    reader_bytes: u64,
    cancelled: &AtomicBool,
) -> Result<PlotInfo> {
    check_cancelled(cancelled)?;
    let metadata = crate::read_metadata(source)?;
    if !metadata.info.is_ranked() {
        return Err(invalid(
            "reader cache budget requires a DGXT ranked, DGXT rectangles or DGXP v1 source",
        ));
    }
    restore_with_budget(source, target, metadata, cancelled, reader_bytes)
}

fn restore_with_budget(
    source: &Path,
    target: &Path,
    metadata: PlotMetadata,
    cancelled: &AtomicBool,
    budget: u64,
) -> Result<PlotInfo> {
    check_cancelled(cancelled)?;
    if !target
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gplot"))
    {
        return Err(invalid("restore ranked storage to a .gplot target"));
    }
    let info = metadata.info;
    // Charging the fixed directory overhead per member is conservative.
    let per_member = if info.is_layered() {
        super::layered_reader_bytes(info.k, info.group_size)
    } else if info.is_rectangular() {
        super::rectangle_reader_bytes(info.k, info.group_size)
    } else {
        ranked_reader_bytes(info.k, info.group_size)
    };
    let width = (budget / per_member).min(u64::from(info.group_size)) as u16;
    if width == 0 {
        return Err(invalid("ranked restore needs at least one member map"));
    }
    let reader = PlotReader::open(source, false, budget)?;
    if reader.info != info {
        return Err(invalid("source changed before ranked restoration"));
    }
    let job = PreparedGroup {
        params: reader.params().clone(),
        memo: metadata.memo,
    };
    let (input, GroupDirectory::Ranked(dir)) = reader.into_group()? else {
        return Err(invalid("expected ranked group"));
    };
    job.publish(target, cancelled, |params, file, memo| {
        let cap = group::max_chunk_fragments(info.k, info.group_size);
        let mut source = Source {
            file: input,
            dir,
            info: &info,
            cancelled,
            cap,
            base: 0,
            end: 0,
            batch: allocate(usize::from(width))?,
        };
        let spilled = info.group_size - width;
        let scratch;
        let mut streams = if spilled == 0 {
            Vec::new()
        } else {
            let parent = target
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            scratch = tempfile::tempfile_in(parent)?;
            spill(&mut source, &scratch, spilled, width, budget)?
        };
        let mut bytes = Vec::new();
        let shift = info.k + 6;
        let mask = (1u64 << shift) - 1;
        group::write(
            file,
            &params,
            info.meta_group,
            info.group_size,
            memo,
            cancelled,
            |chunk, values| {
                let limit = values.len() + cap;
                for stream in &mut streams {
                    check_cancelled(cancelled)?;
                    stream.append(info.k, &mut bytes, values, limit)?;
                }
                source.visit(spilled..info.group_size, chunk, |member, list| {
                    if values.len() + list.len() > limit {
                        return Err(invalid("ranked region exceeds standard fragment limit"));
                    }
                    values.try_reserve(list.len()).map_err(Error::other)?;
                    let high = u64::from(member) << shift;
                    values.extend(list.iter().map(|v| high | (v & mask)));
                    Ok(())
                })
            },
        )?;
        for stream in streams {
            stream.finish()?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PlotRequest, PoolBinding, create_group_with_engine, packed};
    use blst::min_pk::SecretKey;
    use dg_xch_pos2::{compact::CompactPlot, plotting::PlotLimits};
    use std::fs;

    #[test]
    fn spilled_restore_matches_direct_and_cleans_up_after_late_failure() {
        let dir = tempfile::tempdir().unwrap();
        let standard = dir.path().join("source.gplot");
        let ranked = dir.path().join("ranked.dgplot");
        let direct = dir.path().join("direct.gplot");
        let spilled = dir.path().join("spilled.gplot");
        let failed = dir.path().join("failed.gplot");
        let cancelled = AtomicBool::new(false);
        let request = PlotRequest {
            farmer_public_key: SecretKey::key_gen_v3(&[17; 32], &[])
                .unwrap()
                .sk_to_pk()
                .to_bytes(),
            pool: PoolBinding::Contract([5; 32]),
            k: 18,
            strength: 2,
            index: 0,
            meta_group: 7,
            testnet: false,
        };
        let mut member = 0u64;
        create_group_with_engine(
            &request,
            &standard,
            3,
            PlotLimits::default(),
            &cancelled,
            |params, _, cancelled| {
                // Distinct lists expose a swap between either spill or the final pass.
                let values = (0..1u64 << 15).map(|i| (i << 21) | member).collect();
                member += 1;
                CompactPlot::from_sorted_fragments(
                    params,
                    values,
                    [1 << 18, 0, 0, 1 << 15],
                    cancelled,
                )
            },
        )
        .unwrap();
        packed::transcode_ranked(&standard, &ranked, &cancelled).unwrap();
        packed::transcode(&ranked, &direct, &cancelled).unwrap();
        let budget = ranked_reader_bytes(18, 3);
        assert!(packed::restore_ranked(&standard, &failed, budget, &cancelled).is_err());
        assert!(packed::restore_ranked(&ranked, &failed, budget - 1, &cancelled).is_err());
        assert!(!failed.exists());
        let one_at_a_time =
            |target: &Path| packed::restore_ranked(&ranked, target, budget, &cancelled);
        one_at_a_time(&spilled).unwrap();
        let expected = fs::read(&standard).unwrap();
        assert!(fs::read(&direct).unwrap() == expected);
        assert!(fs::read(&spilled).unwrap() == expected);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 4);

        // Damage only the final member's map. Both previous passes will have
        // completed before the final merge encounters this checksum error.
        let mut bytes = fs::read(&ranked).unwrap();
        let offset = bytes.len() - 16;
        let third = u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
        bytes[third as usize] ^= 1;
        fs::write(&ranked, bytes).unwrap();
        let error = one_at_a_time(&failed).unwrap_err();
        assert!(error.to_string().contains("checksum"));
        assert!(!failed.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 4);
    }

    #[test]
    fn scratch_list_lengths_cannot_escape_their_stream() {
        for size in [0u16, u16::MAX, 8] {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&size.to_le_bytes()).unwrap();
            file.write_all(&[0; 8]).unwrap();
            let window = Window {
                file: &file,
                pos: 0,
                end: 2,
                crc: crc32fast::Hasher::new(),
            };
            let mut stream = Stream {
                members: 0..1,
                input: BufReader::new(window),
                crc: 0,
            };
            let mut values = Vec::new();
            assert!(
                stream
                    .append(28, &mut Vec::new(), &mut values, 4096)
                    .is_err()
            );
            assert!(values.is_empty());
        }
    }
}
