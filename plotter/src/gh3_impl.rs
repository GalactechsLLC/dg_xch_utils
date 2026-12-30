// Included once per compression level so all hot paths are compile-time specialized.
use blst::min_pk::{PublicKey, SecretKey};
use dg_xch_pos1::constants::{K_C3R, K_CHECKPOINT1INTERVAL};
use dg_xch_pos1::encoding::ans_encode_deltas;
use dg_xch_pos1::finite_state_entropy::BitCStream;
use dg_xch_pos1::finite_state_entropy::compress::{CTable, build_ctable};
use dg_xch_pos1::gigahorse::encode_og_memo;
#[cfg(test)]
use dg_xch_pos1::gigahorse::Gh3Reader;
use rayon::prelude::*;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Error, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use zeroize::Zeroizing;

// Reap the producer at EOF before a plot can be published. Any early error
// also tears down the CUDA child, instead of leaving it blocked on a full pipe.
struct BitmapProducer {
    child: Child,
    output: ChildStdout,
    finished: bool,
}
impl Read for BitmapProducer {
    fn read(&mut self, bytes: &mut [u8]) -> Result<usize, Error> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let count = self.output.read(bytes)?;
        if count == 0 && !self.finished {
            let status = self.child.wait()?;
            self.finished = true;
            if !status.success() {
                return Err(Error::other(format!(
                    "CUDA bitmap producer failed: {status}"
                )));
            }
        }
        Ok(count)
    }
}
impl Drop for BitmapProducer {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

const POINTER_BITS: usize = 2 * (51 - LEVEL as usize);
const BUCKETS: usize = 1 << (51 - LEVEL);
const BITMAP_BYTES: usize = 1 << 16;
const T7_ENTRIES: usize = 16384;
const T7_PACKED: usize = T7_ENTRIES * POINTER_BITS / 8;
const T7_PARK: usize = T7_PACKED + [4096, 3072, 2048, 1536, 1024][(LEVEL - 29) as usize];
const C3_PARK: usize = 4096;
const HEADER_SIZE: usize = 249;
const BITMAP_FREQUENCY: u16 = 256 << (LEVEL - 29);
const FLAG_FREQUENCY: u16 = 4096 >> (LEVEL - 29);

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidData, message.into())
}

/// Create a fresh plot, or resume the scratch identity previously prepared for
/// these public keys. Private farmer/pool keys never enter the plotting process.
pub fn create(request: &Request) -> Result<[u8; 32], Error> {
    if request.output.exists() {
        return Err(Error::new(
            ErrorKind::AlreadyExists,
            "output already exists",
        ));
    }
    PublicKey::key_validate(&request.farmer_public_key)
        .map_err(|_| invalid("invalid farmer public key"))?;
    PublicKey::key_validate(&request.pool_public_key)
        .map_err(|_| invalid("invalid pool public key"))?;
    std::fs::create_dir_all(&request.scratch)?;
    let memo_path = request.scratch.join("identity.bin");
    let mut memo = Zeroizing::new([0_u8; 128]);
    match File::open(&memo_path) {
        Ok(mut file) => {
            file.read_exact(memo.as_mut())?;
            if file.metadata()?.len() != 128
                || memo[..48] != request.pool_public_key
                || memo[48..96] != request.farmer_public_key
            {
                return Err(invalid("scratch identity does not match plotting keys"));
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if std::fs::read_dir(&request.scratch)?.next().is_some() {
                return Err(invalid("new plot requires an empty scratch directory"));
            }
            let mut seed = Zeroizing::new([0_u8; 32]);
            rand::fill(seed.as_mut());
            let secret = SecretKey::key_gen(seed.as_ref(), &[])
                .map_err(|_| invalid("local key generation failed"))?;
            memo[..48].copy_from_slice(&request.pool_public_key);
            memo[48..96].copy_from_slice(&request.farmer_public_key);
            memo[96..].copy_from_slice(&secret.to_bytes());
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&memo_path)?;
            file.write_all(memo.as_ref())?;
            file.sync_all()?;
        }
        Err(error) => return Err(error),
    }
    let plot_id = identity(&memo)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(request.scratch.join("plotting.lock"))?;
    lock.try_lock()
        .map_err(|error| Error::other(format!("scratch directory is in use: {error}")))?;
    scratch_level(&request.scratch, true)?;
    eprintln!("C{LEVEL} k32 plot ID: {}", hex::encode(plot_id));
    #[cfg(feature = "cuda")]
    let embedded;
    let helper = if let Some(path) = &request.cuda_helper {
        path.as_path()
    } else {
        #[cfg(feature = "cuda")]
        {
            embedded = materialize_helper(&request.scratch)?;
            embedded.as_ref()
        }
        #[cfg(not(feature = "cuda"))]
        {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "build with --features cuda or supply --cuda-helper",
            ));
        }
    };
    let version = Command::new(helper).arg("--level").output()?;
    if !version.status.success()
        || String::from_utf8_lossy(&version.stdout).trim() != LEVEL.to_string()
    {
        return Err(invalid("CUDA helper compression level mismatch"));
    }
    eprintln!(
        "C{LEVEL} table cache: {} MiB (0 selects the resumable disk pipeline)",
        request.memory_mib
    );
    let operations: &[&str] = if request.memory_mib == 0 {
        &["tables", "bitmaps"]
    } else {
        &["ram"]
    };
    for &operation in operations {
        let mut command = Command::new(helper);
        command
            .arg(operation)
            .arg(&request.scratch)
            .arg(hex::encode(plot_id))
            .arg(request.device.to_string());
        if request.memory_mib != 0 {
            command.env("C30_MEMORY_MIB", request.memory_mib.to_string());
        }
        if let Some(path) = &request.fast_scratch {
            command.env("C30_FAST_SCRATCH", path);
        }
        if let Some(path) = &request.secondary_scratch {
            command.env("C30_FAST_SCRATCH_SECONDARY", path);
        }
        if operation == "ram" {
            command
                .env("C30_STREAM_BITMAPS", "1")
                .stdout(Stdio::piped());
            let mut child = command.spawn()?;
            let output = child.stdout.take().ok_or_else(|| Error::other("missing CUDA bitmap pipe"))?;
            let mut stream = BitmapProducer {
                child,
                output,
                finished: false,
            };
            let mut magic = [0; 8];
            stream.read_exact(&mut magic)?;
            if magic
                != [
                    b'C',
                    b'0' + LEVEL / 10,
                    b'0' + LEVEL % 10,
                    b'M',
                    b'A',
                    b'P',
                    b'0',
                    b'2',
                ]
            {
                return Err(invalid("invalid CUDA bitmap stream"));
            }
            let mut count = [0_u8; 8];
            stream.read_exact(&mut count)?;
            let stream_entries = u64::from_le_bytes(count);
            if stream_entries == 0 || stream_entries >= 1 << 33 {
                return Err(invalid("invalid k32 streamed entry count"));
            }
            // The compact pipeline reconstructs leaves only for order ties;
            // independent full proof recovery still gates final publication.
            if request.scratch.join("witnesses.bin").exists() {
                eprintln!(
                    "Verified {} CUDA forward-table witnesses",
                    check_witnesses(&request.scratch)?
                );
            }
            finish(
                &request.scratch,
                &request.output,
                &plot_id,
                &memo,
                request.device,
                Some((&mut stream, stream_entries)),
            )?;
            return Ok(plot_id);
        }
        let status = command.status()?;
        if !status.success() {
            return Err(Error::other(format!(
                "CUDA {operation} failed ({status}); scratch retained for diagnosis/resume"
            )));
        }
        if matches!(operation, "tables" | "ram") && request.scratch.join("witnesses.bin").exists() {
            eprintln!(
                "Verified {} CUDA forward-table witnesses",
                check_witnesses(&request.scratch)?
            );
        }
    }
    finish(
        &request.scratch,
        &request.output,
        &plot_id,
        &memo,
        request.device,
        None,
    )?;
    Ok(plot_id)
}

/// Validate CUDA forward-table witnesses independently of the file encoder and
/// decompressor. The witnesses preserve canonical quality order; convert them
/// to network proof order before verification.
pub fn check_witnesses(scratch: &Path) -> Result<usize, Error> {
    check_witnesses_export(scratch, None)
}

pub fn check_witnesses_export(scratch: &Path, export: Option<&Path>) -> Result<usize, Error> {
    let mut memo = Zeroizing::new([0_u8; 128]);
    File::open(scratch.join("identity.bin"))?.read_exact(memo.as_mut())?;
    let plot_id = identity(&memo)?;
    let mut reader = BufReader::new(File::open(scratch.join("witnesses.bin"))?);
    let count = reader.get_ref().metadata()?.len() / 288;
    if count == 0 {
        return Err(invalid("no forward-table witnesses"));
    }
    let mut bytes = [0_u8; 288];
    let mut output = export
        .map(|path| OpenOptions::new().write(true).create_new(true).open(path))
        .transpose()?;
    for _ in 0..count {
        reader.read_exact(&mut bytes)?;
        let xs: Vec<u64> = bytes[32..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u64::from(u32::from_be_bytes(*word)))
            .collect();
        let mut values = [0_u64; 64];
        let mut metadata = Vec::new();
        let (f7, packed) = dg_xch_pos1::verifier::get_f7_from_proof_and_reorder(
            32,
            &plot_id,
            &xs,
            &mut values,
            &mut metadata,
        )?;
        if f7
            != u64::from(u32::from_be_bytes(
                bytes[..4]
                    .try_into()
                    .map_err(|_| invalid("invalid witness challenge"))?,
            ))
        {
            return Err(invalid("CUDA forward-table witness has incorrect F7"));
        }
        for (dst, word) in bytes[32..].as_chunks_mut::<8>().0.iter_mut().zip(packed) {
            *dst = word.to_be_bytes();
        }
        let quality =
            dg_xch_pos1::verifier::validate_proof(&plot_id, 32, &bytes[32..], &bytes[..32])?;
        if AsRef::<[u8]>::as_ref(&quality)
            .iter()
            .all(|byte| *byte == 0)
        {
            return Err(invalid("CUDA forward-table witness has incorrect F7"));
        }
        if let Some(output) = &mut output {
            output.write_all(&bytes)?;
        }
    }
    Ok(count as usize)
}

// Old scratch without a level marker is C30-only. New runs record the level
// so a resume or finish cannot accidentally reinterpret another layout.
fn scratch_level(scratch: &Path, create: bool) -> Result<(), Error> {
    let path = scratch.join("compression-level");
    match std::fs::read_to_string(&path) {
        Ok(value) if value.trim() == LEVEL.to_string() => Ok(()),
        Ok(_) => Err(invalid("scratch compression level mismatch")),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if create {
                let legacy = std::fs::read_dir(scratch)?
                    .filter_map(Result::ok)
                    .any(|entry| {
                        let name = entry.file_name();
                        let name = name.to_string_lossy();
                        name.starts_with("f1-") || name.starts_with("phase-") || name == "f7.bin"
                    });
                if legacy && LEVEL != 30 {
                    return Err(invalid(
                        "unmarked legacy scratch can only be resumed as C30",
                    ));
                }
                let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
                writeln!(file, "{LEVEL}")?;
                file.sync_all()
            } else if LEVEL == 30 {
                Ok(())
            } else {
                Err(invalid("scratch has no compression level marker"))
            }
        }
        Err(error) => Err(error),
    }
}

/// Re-encode completed tables without repeating CUDA generation.
pub fn finish_from_scratch(scratch: &Path, output: &Path, device: usize) -> Result<(), Error> {
    if output.exists() {
        return Err(Error::new(
            ErrorKind::AlreadyExists,
            "output already exists",
        ));
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(scratch.join("plotting.lock"))?;
    lock.try_lock()
        .map_err(|error| Error::other(format!("scratch directory is in use: {error}")))?;
    scratch_level(scratch, false)?;
    let mut memo = Zeroizing::new([0_u8; 128]);
    File::open(scratch.join("identity.bin"))?.read_exact(memo.as_mut())?;
    let plot_id = identity(&memo)?;
    finish(scratch, output, &plot_id, &memo, device, None)
}

#[cfg(feature = "cuda")]
fn materialize_helper(directory: &Path) -> Result<tempfile::TempPath, Error> {
    // Windows starts a program only from a file named as one.
    let mut helper = tempfile::Builder::new()
        .prefix(".dgx-c30-cuda-")
        .suffix(std::env::consts::EXE_SUFFIX)
        .tempfile_in(directory)?;
    helper.write_all(EMBEDDED_HELPER)?;
    helper.flush()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        helper
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(helper.into_temp_path())
}

fn identity(memo: &[u8; 128]) -> Result<[u8; 32], Error> {
    crate::gh3::memo_identity(&memo[..48], &memo[48..96], &memo[96..])
}

#[derive(Clone, Copy)]
struct ZeroRun {
    next: u16,
    mask: u8,
    bits: u8,
}
struct BinaryTable {
    base: CTable,
    zero4: Vec<ZeroRun>,
}
fn binary_table(frequency: u16) -> Result<BinaryTable, Error> {
    let base = build_ctable(&[(16384 - frequency) as i16, frequency as i16], 1, 14)?;
    let transform = base.symbol_tt[0];
    let mut zero4 = Vec::with_capacity(16384);
    for initial in 16384_u32..32768 {
        let mut state = initial;
        let mut mask = 0;
        let mut bits = 0;
        for step in 0..4 {
            let n = state.wrapping_add(transform.delta_nb_bits) >> 16;
            if n > 1 {
                return Err(invalid("zero-run model needs a majority-zero alphabet"));
            }
            mask |= (n as u8) << step;
            bits |= ((state & n) as u8) << step;
            let index = ((state >> n) as i32 + transform.delta_find_state) as usize;
            state = u32::from(base.state_table[index]);
        }
        zero4.push(ZeroRun {
            next: state as u16,
            mask,
            bits,
        });
    }
    Ok(BinaryTable { base, zero4 })
}
#[inline]
fn binary_initial(table: &CTable, symbol: u8) -> u32 {
    let tt = table.symbol_tt[usize::from(symbol)];
    let n = tt.delta_nb_bits.wrapping_add(1 << 15) >> 16;
    let value = (n << 16).wrapping_sub(tt.delta_nb_bits);
    u32::from(table.state_table[((value >> n) as i32 + tt.delta_find_state) as usize])
}
#[inline]
fn binary_symbol(bits: &mut BitCStream, state: &mut u32, table: &CTable, symbol: u8) {
    let tt = table.symbol_tt[usize::from(symbol)];
    let n = state.wrapping_add(tt.delta_nb_bits) >> 16;
    bits.add_bits(*state as usize, n);
    *state = u32::from(table.state_table[(((*state >> n) as i32) + tt.delta_find_state) as usize]);
}
// Preserve the exact two-state FSE bitstream without expanding each bitmap
// bit to a byte. The common all-zero byte advances both states four times via
// a small transition table; most such advances emit no bits at all.
fn compress_binary_packed(bytes: &[u8], table: &BinaryTable) -> Vec<u8> {
    let Some((&last, remaining)) = bytes.split_last() else {
        return Vec::new();
    };
    let mut state2 = binary_initial(&table.base, last >> 7);
    let mut state1 = binary_initial(&table.base, (last >> 6) & 1);
    let mut output = BitCStream::new();
    for bit in (0..6).rev() {
        let state = if bit & 1 == 1 {
            &mut state2
        } else {
            &mut state1
        };
        binary_symbol(&mut output, state, &table.base, (last >> bit) & 1);
    }
    output.flush_bits();
    const SPREAD: [u8; 16] = [0, 1, 4, 5, 16, 17, 20, 21, 64, 65, 68, 69, 80, 81, 84, 85];
    for &byte in remaining.iter().rev() {
        if byte == 0 {
            let a = table.zero4[(state2 - 16384) as usize];
            let b = table.zero4[(state1 - 16384) as usize];
            state2 = u32::from(a.next);
            state1 = u32::from(b.next);
            let mut mask = SPREAD[usize::from(a.mask)] | (SPREAD[usize::from(b.mask)] << 1);
            if mask == 0 {
                continue;
            }
            let values = SPREAD[usize::from(a.bits)] | (SPREAD[usize::from(b.bits)] << 1);
            let mut emitted = 0_usize;
            let mut count = 0;
            while mask != 0 {
                emitted |= usize::from((values >> mask.trailing_zeros()) & 1) << count;
                count += 1;
                mask &= mask - 1;
            }
            output.add_bits(emitted, count);
        } else {
            for bit in (0..8).rev() {
                let state = if bit & 1 == 1 {
                    &mut state2
                } else {
                    &mut state1
                };
                binary_symbol(&mut output, state, &table.base, (byte >> bit) & 1);
                if usize::BITS == 32 && bit == 4 {
                    output.flush_bits();
                }
            }
        }
        output.flush_bits();
    }
    output.add_bits(state2 as usize, table.base.table_log);
    output.flush_bits();
    output.add_bits(state1 as usize, table.base.table_log);
    output.flush_bits();
    output.close()
}

fn encode_bitmap(bytes: &[u8], table: &BinaryTable) -> Result<Vec<u8>, Error> {
    if bytes.len() != BITMAP_BYTES {
        return Err(invalid("incorrect GH3 bitmap size"));
    }
    let count: u32 = bytes.iter().map(|byte| byte.count_ones()).sum();
    if LEVEL == 30 && count > 32768 {
        return Err(invalid(
            "C30 bitmap exceeds native farmer reconstruction limit",
        ));
    }
    let encoded = compress_binary_packed(bytes, table);
    if encoded.is_empty() || encoded.len() > u16::MAX as usize {
        return Err(invalid("GH3 bitmap exceeds file encoding capacity"));
    }
    Ok(encoded)
}

fn sampled_bitmap_frequency(bytes: &[u8]) -> u16 {
    if LEVEL == 30 {
        return BITMAP_FREQUENCY;
    }
    let ones: u64 = bytes.iter().map(|byte| u64::from(byte.count_ones())).sum();
    ((ones * 16384 + bytes.len() as u64 * 4) / (bytes.len() as u64 * 8)).clamp(1, 16383) as u16
}

fn choose_bitmap_model(bytes: &[u8]) -> Result<(u16, BinaryTable), Error> {
    let fixed = binary_table(BITMAP_FREQUENCY)?;
    let frequency = sampled_bitmap_frequency(bytes);
    if frequency == BITMAP_FREQUENCY {
        return Ok((BITMAP_FREQUENCY, fixed));
    }
    let sampled = binary_table(frequency)?;
    let sizes = bytes
        .par_chunks_exact(BITMAP_BYTES)
        .map(|bitmap| {
            Ok((
                encode_bitmap(bitmap, &fixed)?.len(),
                encode_bitmap(bitmap, &sampled)?.len(),
            ))
        })
        .collect::<Result<Vec<(usize, usize)>, Error>>()?;
    let (fixed_size, sampled_size) = sizes
        .into_iter()
        .fold((0, 0), |(a, b), (x, y)| (a + x, b + y));
    if sampled_size < fixed_size {
        Ok((frequency, sampled))
    } else {
        Ok((BITMAP_FREQUENCY, fixed))
    }
}

fn header(
    plot_id: &[u8; 32],
    memo: &[u8; 128],
    offsets: [u64; 5],
    max_bitmap: u32,
    bitmap_frequency: u16,
) -> Vec<u8> {
    let mut bytes = b"Proof of Space Plot".to_vec();
    bytes.extend_from_slice(plot_id);
    bytes.push(32);
    bytes.extend_from_slice(&8_u16.to_be_bytes());
    bytes.extend_from_slice(b"mmx-v3.0");
    bytes.extend_from_slice(&128_u16.to_be_bytes());
    bytes.extend_from_slice(&encode_og_memo(plot_id, memo));
    bytes.extend_from_slice(&[0, 38 - LEVEL, LEVEL - 19]);
    bytes.extend_from_slice(&max_bitmap.to_le_bytes());
    bytes.extend_from_slice(&(T7_PARK as u32).to_le_bytes());
    bytes.extend_from_slice(&(C3_PARK as u16).to_le_bytes());
    bytes.extend_from_slice(&bitmap_frequency.to_le_bytes());
    bytes.extend_from_slice(&FLAG_FREQUENCY.to_le_bytes());
    for offset in offsets {
        bytes.extend_from_slice(&offset.to_be_bytes());
    }
    bytes
}

#[derive(Clone, Copy)]
struct F7 {
    y: u32,
    flags: u32,
    point: u64,
}

fn read_f7(reader: &mut (impl Read + ?Sized), count: usize) -> Result<Vec<F7>, Error> {
    let mut bytes = vec![0_u8; count * 16];
    reader.read_exact(&mut bytes)?;
    Ok(bytes
        .as_chunks::<16>()
        .0
        .iter()
        .map(|row| F7 {
            y: u32::from_le_bytes([row[0], row[1], row[2], row[3]]),
            flags: u32::from_le_bytes([row[4], row[5], row[6], row[7]]),
            point: u64::from_le_bytes([
                row[8], row[9], row[10], row[11], row[12], row[13], row[14], row[15],
            ]),
        })
        .collect())
}

fn read_encodable_f7(reader: &mut (impl Read + ?Sized), count: usize) -> Result<Vec<F7>, Error> {
    let mut rows = Vec::with_capacity(count);
    while rows.len() < count {
        rows.extend(
            read_f7(reader, count - rows.len())?
                .into_iter()
                .filter(|row| row.point < 1 << POINTER_BITS),
        );
    }
    Ok(rows)
}

fn scan_f7(reader: &mut (impl Read + ?Sized), raw_entries: u64) -> Result<u64, Error> {
    let mut previous = 0;
    let mut entries = 0;
    for start in (0..raw_entries).step_by(65536) {
        for row in read_f7(reader, (raw_entries - start).min(65536) as usize)? {
            if row.y < previous {
                return Err(invalid("F7 table is not sorted"));
            }
            previous = row.y;
            if row.flags > 3
                || row.point < 2
                || row.point > BUCKETS as u64 * (BUCKETS as u64 + 1) + 1
            {
                return Err(invalid("invalid GH3 table-7 record"));
            }
            entries += u64::from(row.point < 1 << POINTER_BITS);
        }
    }
    if entries == 0 {
        return Err(invalid("F7 table has no encodable entries"));
    }
    Ok(entries)
}

fn t7_park(rows: &[F7], table: &BinaryTable) -> Result<Vec<u8>, Error> {
    let mut park = vec![0_u8; T7_PARK];
    let mut flags = vec![0_u8; T7_ENTRIES / 4];
    for (index, row) in rows.iter().enumerate() {
        if row.point >= 1 << POINTER_BITS || row.flags > 3 {
            return Err(invalid("invalid GH3 table-7 record"));
        }
        let position = index * POINTER_BITS;
        if LEVEL == 30 {
            // Preserve the measured C30 encoder's fixed six-byte write.
            let packed = (row.point << (22 - position % 8)).to_be_bytes();
            park[position / 8] |= packed[0];
            park[position / 8 + 1..position / 8 + 6].copy_from_slice(&packed[1..6]);
        } else {
            let packed = (row.point << (64 - POINTER_BITS - position % 8)).to_be_bytes();
            let bytes = (POINTER_BITS + position % 8).div_ceil(8);
            park[position / 8] |= packed[0];
            park[position / 8 + 1..position / 8 + bytes].copy_from_slice(&packed[1..bytes]);
        }
        flags[index / 4] |= (row.flags as u8) << (index % 4 * 2);
    }
    if flags.iter().any(|flag| *flag != 0) {
        let encoded = compress_binary_packed(&flags, table);
        if encoded.len() + 2 > T7_PARK - T7_PACKED {
            return Err(invalid("GH3 table-7 flags exceed park capacity"));
        }
        park[T7_PACKED..T7_PACKED + 2].copy_from_slice(&(encoded.len() as u16).to_be_bytes());
        park[T7_PACKED + 2..T7_PACKED + 2 + encoded.len()].copy_from_slice(&encoded);
    }
    Ok(park)
}

fn c3_park(deltas: &[u8]) -> Result<Vec<u8>, Error> {
    let encoded = ans_encode_deltas(deltas, K_C3R)?;
    if !deltas.is_empty() && encoded.is_empty() {
        return Err(invalid("F7 final park needs short-stream entropy encoding"));
    }
    if encoded.len() + 2 > C3_PARK {
        return Err(invalid("C3 park overflow"));
    }
    let mut park = vec![0; C3_PARK];
    park[..2].copy_from_slice(&(encoded.len() as u16).to_be_bytes());
    park[2..2 + encoded.len()].copy_from_slice(&encoded);
    Ok(park)
}

// Produce T7 and C3 together. Their 16384/10000-entry park boundaries differ,
// so keep only the current C3 deltas instead of rereading the 64 GiB F7 table.
fn encode_f7_once(
    reader: &mut dyn Read,
    entries: u64,
    filter_unrepresentable: bool,
    output: &mut impl Write,
    c3: &mut impl Write,
) -> Result<Vec<u32>, Error> {
    let flag_table = binary_table(FLAG_FREQUENCY)?;
    let mut c1 = Vec::new();
    let mut deltas = Vec::with_capacity(K_CHECKPOINT1INTERVAL as usize);
    let mut checkpoint_rows = 0;
    let mut previous = 0;
    for start in (0..entries).step_by(T7_ENTRIES) {
        let count = (entries - start).min(T7_ENTRIES as u64) as usize;
        let rows = if filter_unrepresentable {
            read_encodable_f7(reader, count)?
        } else {
            read_f7(reader, count)?
        };
        output.write_all(&t7_park(&rows, &flag_table)?)?;
        for row in &rows {
            if row.y < previous {
                return Err(invalid("F7 table is not sorted"));
            }
            if checkpoint_rows == 0 {
                c1.push(row.y);
            } else {
                deltas.push(
                    u8::try_from(row.y - previous)
                        .map_err(|_| invalid("F7 delta exceeds GH3 encoding"))?,
                );
            }
            previous = row.y;
            checkpoint_rows += 1;
            if checkpoint_rows == K_CHECKPOINT1INTERVAL {
                c3.write_all(&c3_park(&deltas)?)?;
                checkpoint_rows = 0;
                deltas.clear();
            }
        }
        if start % (T7_ENTRIES as u64 * 16384) == 0 {
            eprintln!("C{LEVEL} table-7 encoding: {start}/{entries}");
        }
    }
    if checkpoint_rows != 0 {
        c3.write_all(&c3_park(&deltas)?)?;
    }
    Ok(c1)
}

fn finish(
    scratch: &Path,
    destination: &Path,
    plot_id: &[u8; 32],
    memo: &[u8; 128],
    device: usize,
    streamed: Option<(&mut dyn Read, u64)>,
) -> Result<(), Error> {
    let (mut bitmap_stream, stream_entries) = match streamed {
        Some((stream, count)) => (Some(stream), Some(count)),
        None => (None, None),
    };
    let mut f7 = if stream_entries.is_none() {
        Some(BufReader::with_capacity(
            8 << 20,
            File::open(scratch.join("f7.bin"))?,
        ))
    } else {
        None
    };
    let mut entries = if let Some(reader) = f7.as_mut() {
        let length = reader.get_ref().metadata()?.len();
        if length == 0 || !length.is_multiple_of(16) {
            return Err(invalid("incomplete F7 table"));
        }
        let entries = scan_f7(reader, length / 16)?;
        if entries != length / 16 {
            eprintln!(
                "C{LEVEL} index boundary: omitting {} unrepresentable bucket pairs",
                length / 16 - entries
            );
        }
        reader.seek(SeekFrom::Start(0))?;
        entries
    } else {
        stream_entries.ok_or_else(|| invalid("missing streamed F7 entry count"))?
    };
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    let mut output = BufWriter::with_capacity(8 << 20, temporary.as_file_mut());
    output.write_all(&[0; HEADER_SIZE])?;
    let mut offsets = [0_u64; 5];
    offsets[0] = HEADER_SIZE as u64;
    // Relative offsets for each 1024-bitmap group, followed by variable payloads.
    output.write_all(&vec![0; 8 + (BUCKETS / 1024) * 8])?;
    let mut bitmap_frequency = BITMAP_FREQUENCY;
    let mut bitmap_table = binary_table(bitmap_frequency)?;
    let mut sizes = Vec::with_capacity(BUCKETS);
    let mut groups = Vec::with_capacity(BUCKETS / 1024);
    let mut max_bitmap = 0;
    let mut chunk = vec![0_u8; 128 * BITMAP_BYTES];
    for partition in 0..256 {
        let path = scratch.join(format!("bitmap-{partition}.bin"));
        let mut file_reader = if bitmap_stream.is_none() {
            let file = File::open(path)?;
            if file.metadata()?.len() != ((BUCKETS / 256) * BITMAP_BYTES) as u64 {
                return Err(invalid("incomplete GH3 bitmap partition"));
            }
            Some(BufReader::new(file))
        } else {
            None
        };
        let reader: &mut dyn Read = match bitmap_stream.as_deref_mut() {
            Some(stream) => stream,
            None => file_reader.as_mut().ok_or_else(|| invalid("missing bitmap partition"))?,
        };
        for _ in 0..BUCKETS / 256 / 128 {
            reader.read_exact(&mut chunk)?;
            if LEVEL != 30 && sizes.is_empty() {
                // Sample an existing buffer: no extra RAM, disk scan, or spill.
                // The global entropy model is written into the final header.
                (bitmap_frequency, bitmap_table) = choose_bitmap_model(&chunk)?;
                eprintln!("C{LEVEL} bitmap frequency: {bitmap_frequency}/16384");
            }
            let encoded: Vec<Vec<u8>> = chunk
                .par_chunks_exact(BITMAP_BYTES)
                .map(|bytes| encode_bitmap(bytes, &bitmap_table))
                .collect::<Result<_, _>>()?;
            for bitmap in encoded {
                if sizes.len().is_multiple_of(1024) {
                    groups.push(output.stream_position()? - offsets[0]);
                }
                max_bitmap = max_bitmap.max(bitmap.len() as u32);
                sizes.push((bitmap.len() as u16) ^ 0x1337);
                output.write_all(&bitmap)?;
            }
        }
        eprintln!("C{LEVEL} entropy encoding: {}/256", partition + 1);
    }
    let sizes_offset = output.stream_position()? - offsets[0];
    for size in sizes {
        output.write_all(&size.to_le_bytes())?;
    }
    offsets[1] = output.stream_position()?;
    output.seek(SeekFrom::Start(offsets[0]))?;
    output.write_all(&sizes_offset.to_be_bytes())?;
    for offset in groups {
        output.write_all(&offset.to_be_bytes())?;
    }
    output.seek(SeekFrom::Start(offsets[1]))?;

    // GH's two-state entropy stream cannot represent a one-delta final park;
    // retain its checkpoint and explicitly omit at most two final entries.
    // This loses < 5e-10 of a full k32 plot, with no phantom index records.
    let tail = entries % u64::from(K_CHECKPOINT1INTERVAL);
    if tail == 2 || tail == 3 {
        eprintln!(
            "C{LEVEL} checkpoint alignment: omitting {} final F7 entries",
            tail - 1
        );
        entries -= tail - 1;
    }
    // About 1.7 GiB for k32, after bitmap generation has released its cache.
    // Keeping checkpoints in RAM avoids another scratch-file round trip.
    let mut c3 = Vec::new();
    let reader: &mut dyn Read = match bitmap_stream.as_deref_mut() {
        Some(stream) => stream,
        None => f7.as_mut().ok_or_else(|| invalid("missing F7 file"))?,
    };
    let c1 = encode_f7_once(
        reader,
        entries,
        stream_entries.is_none(),
        &mut output,
        &mut c3,
    )?;
    if let Some(stream) = bitmap_stream {
        // Consume the explicitly omitted short tail before checking EOF. EOF
        // reaps the producer, checking its exit status before publication.
        let omitted = stream_entries.ok_or_else(|| invalid("missing streamed F7 entry count"))? - entries;
        for row in read_f7(stream, omitted as usize)? {
            if row.flags > 3 || row.point < 2 || row.point >= 1 << POINTER_BITS {
                return Err(invalid("invalid omitted streamed F7 row"));
            }
        }
        if stream.read(&mut [0_u8; 1])? != 0 {
            return Err(invalid("trailing CUDA plot stream data"));
        }
    }
    offsets[2] = output.stream_position()?;
    for checkpoint in &c1 {
        output.write_all(&checkpoint.to_be_bytes())?;
    }
    output.write_all(&0_u32.to_be_bytes())?;
    offsets[3] = output.stream_position()?;
    for checkpoint in c1.iter().step_by(10000) {
        output.write_all(&checkpoint.to_be_bytes())?;
    }
    output.write_all(&0_u32.to_be_bytes())?;
    offsets[4] = output.stream_position()?;
    output.write_all(&c3)?;
    drop(c3);
    drop(c1);
    output.seek(SeekFrom::Start(0))?;
    output.write_all(&header(
        plot_id,
        memo,
        offsets,
        max_bitmap,
        bitmap_frequency,
    ))?;
    output.flush()?;
    drop(output);
    temporary.as_file().sync_all()?;
    crate::gh3::publish(temporary, destination, plot_id, LEVEL, device)?;
    File::open(parent)?.sync_all()?;
    eprintln!("Created {} ({} F7 entries)", destination.display(), entries);
    Ok(())
}

