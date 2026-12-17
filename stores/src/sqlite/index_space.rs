//! Per-statement capacity check for disk-backed SQLite index builds.

use crate::error::StoreError;
use libsqlite3_sys as ffi;
use sqlx::SqliteConnection;
use std::ffi::{CStr, c_char};
use std::io;
use std::path::{Path, PathBuf};
use std::ptr;

struct Estimate {
    index: u64,
    growth: u64,
    wal: u64,
    sort: u64,
}

fn estimate(
    name: &str,
    page_size: u64,
    pages: u64,
    free: u64,
    existing: u64,
    file_len: u64,
) -> Estimate {
    // WITHOUT ROWID indexes carry the coin ID plus the indexed key. The wider
    // hash indexes occupied 36% of the base in #80 and up to 49% on a synthetic
    // million-coin store. Height keys are smaller. Discount each existing index
    // by 25% of the base to limit compounding as the build progresses.
    let percent = match name {
        "coin_record_confirmed_index" | "coin_record_spent_index" => 40,
        _ => 50,
    };
    let live = pages.saturating_sub(free);
    let index_pages = (live * percent).div_ceil(100 + 25 * existing).max(16);
    let index = index_pages * page_size;
    // Uncheckpointed pages are visible in page_count before the main file has grown.
    // Reusable pages reduce only that file's growth. They still need WAL frames.
    let pending = (pages * page_size).saturating_sub(file_len);
    Estimate {
        index,
        growth: pending + index_pages.saturating_sub(free) * page_size,
        wal: 32 + index_pages * (page_size + 24),
        // The external merge sort may have both input and output runs on disk.
        sort: 2 * index,
    }
}

fn check(
    index: &str,
    estimate: Estimate,
    (db, db_free): (&Path, u64),
    (temp, temp_free): (&Path, u64),
    shared: bool,
) -> io::Result<()> {
    let db_need = estimate.growth + estimate.wal + if shared { estimate.sort } else { 0 };
    let temp_need = if shared { db_need } else { estimate.sort };
    let details = format!(
        "index={index} estimated_index_bytes={} growth_bytes={} wal_bytes={} sort_bytes={} \
         db={} db_required_bytes={db_need} db_available_bytes={db_free} db_shortfall_bytes={} \
         temp_dir={} temp_required_bytes={temp_need} temp_available_bytes={temp_free} temp_shortfall_bytes={} shared_volume={shared}",
        estimate.index,
        estimate.growth,
        estimate.wal,
        estimate.sort,
        db.display(),
        db_need.saturating_sub(db_free),
        temp.display(),
        temp_need.saturating_sub(temp_free)
    );
    if db_free < db_need || temp_free < temp_need {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            format!(
                "insufficient space for SQLite index build {details}. Free disk space or move temporary sorting to a larger volume. On Unix set SQLITE_TMPDIR to a writable, searchable directory or SQLite may fall back to another location."
            ),
        ));
    }
    log::info!("SQLite index space estimate {details}");
    Ok(())
}

// Ask the active SQLite VFS for a prospective sort filename. It applies SQLite's
// own writable-directory fallback order without creating a file or changing globals.
async fn temp_directory(connection: &mut SqliteConnection) -> Result<PathBuf, StoreError> {
    let mut handle = connection.lock_handle().await?;
    let mut name: *mut c_char = ptr::null_mut();
    // SAFETY: SQLx excludes the worker while the handle is locked. TEMPFILENAME
    // takes a char** and transfers a sqlite3_malloc-allocated string to the caller.
    let status = unsafe {
        ffi::sqlite3_file_control(
            handle.as_raw_handle().as_ptr(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_TEMPFILENAME,
            ptr::from_mut(&mut name).cast(),
        )
    };
    if status != ffi::SQLITE_OK || name.is_null() {
        return Err(io::Error::other(format!(
            "cannot locate SQLite sort directory (VFS status {status})"
        ))
        .into());
    }
    // SAFETY: copy SQLite's NUL-terminated name before releasing its allocation once.
    let bytes = unsafe {
        let owned = CStr::from_ptr(name).to_owned();
        ffi::sqlite3_free(name.cast());
        owned
    };
    #[cfg(unix)]
    let path =
        Path::new(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes.as_bytes()));
    #[cfg(not(unix))]
    let path = Path::new(bytes.to_str().map_err(io::Error::other)?);
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| io::Error::other("no SQLite sort directory available. On Unix set SQLITE_TMPDIR to a writable, searchable directory"))?;
    #[cfg(unix)]
    if let Some(configured) = std::env::var_os("SQLITE_TMPDIR")
        && Path::new(&configured) != dir
    {
        log::warn!(
            "SQLite selected temp_dir={} instead of SQLITE_TMPDIR={configured:?}. Verify the configured directory exists and is writable and searchable.",
            dir.display()
        );
    }
    Ok(dir.to_owned())
}

#[cfg(unix)]
fn space(dir: &Path) -> io::Result<(u64, Option<u64>)> {
    use std::os::unix::fs::MetadataExt;
    let stat = rustix::fs::statvfs(dir)?;
    let unit = if stat.f_frsize == 0 {
        stat.f_bsize
    } else {
        stat.f_frsize
    };
    Ok((
        stat.f_bavail.saturating_mul(unit),
        Some(dir.metadata()?.dev()),
    ))
}

#[cfg(windows)]
fn space(dir: &Path) -> io::Result<(u64, Option<[u16; 50]>)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    };
    let path: Vec<_> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut volume = vec![0; path.len().max(260) + 1];
    let mut guid = [0; 50];
    let mut available = 0;
    // SAFETY: the path is NUL-terminated and the output buffers have the indicated sizes.
    unsafe {
        if GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            ptr::null_mut(),
            ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        // Aliases and mount points can refer to the same volume. For network
        // shares without GUIDs, conservatively combine the two budgets.
        if GetVolumePathNameW(path.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) == 0
            || GetVolumeNameForVolumeMountPointW(
                volume.as_ptr(),
                guid.as_mut_ptr(),
                guid.len() as u32,
            ) == 0
        {
            return Ok((available, None));
        }
    }
    Ok((available, Some(guid)))
}

#[cfg(not(any(unix, windows)))]
fn space(_: &Path) -> io::Result<(u64, Option<u64>)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "SQLite index space check unavailable on this platform",
    ))
}

pub(super) async fn preflight(
    connection: &mut SqliteConnection,
    index: &str,
) -> Result<(), StoreError> {
    // Only the database header and schema are consulted. Counting coin rows or
    // walking individual b-trees would itself be a large maintenance operation.
    let (file, size, pages, free, existing): (String, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT file, page_size, page_count, freelist_count,
          (SELECT count(*) FROM sqlite_schema WHERE type='index' AND name IN (
            'coin_record_confirmed_index', 'coin_record_spent_index', 'coin_record_puzzle_hash',
            'coin_record_coin_parent', 'coin_record_unspent_by_ph', 'coin_record_history_page',
            'coin_record_summary_cursor', 'coin_record_parent_page', 'coin_hint_coin_name'))
         FROM pragma_database_list, pragma_page_size, pragma_page_count, pragma_freelist_count
         WHERE name='main'",
    )
    .fetch_one(&mut *connection)
    .await?;
    let db = Path::new(&file);
    let dir = db.parent().ok_or_else(|| {
        io::Error::other("SQLite index maintenance requires a file-backed database")
    })?;
    let temp = temp_directory(connection).await?;
    let probe = |path: &Path| {
        space(path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "cannot check SQLite index space index={index} directory={} error={error}",
                    path.display()
                ),
            )
        })
    };
    let (db_free, db_id) = probe(dir)?;
    let (temp_free, temp_id) = probe(&temp)?;
    let plan = estimate(
        index,
        size as u64,
        pages as u64,
        free as u64,
        existing as u64,
        db.metadata()?.len(),
    );
    check(
        index,
        plan,
        (db, db_free),
        (&temp, temp_free),
        db_id.is_none() || temp_id.is_none() || db_id == temp_id,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prior_indexes_do_not_compound_the_next_estimate() {
        const GIB: u64 = 1 << 30;
        let plan = |gib: u64, indexes: u64| {
            estimate(
                "coin_record_puzzle_hash",
                4096,
                gib * GIB / 4096,
                0,
                indexes,
                gib * GIB,
            )
        };
        let first = plan(190, 0);
        assert_eq!(first.index, 95 * GIB);
        // Eight existing indexes at a quarter of the base each.
        assert_eq!(plan(570, 8).index, first.index);
        // A nearly indexed database at the projected average.
        let last = plan(635, 8);
        assert!((105 * GIB..106 * GIB).contains(&last.index));
    }

    #[test]
    fn wide_indexes_cover_measured_growth_on_a_coin_heavy_store() {
        // Live database bytes before each statement and actual growth for a
        // million coins and 100,000 hints, including restart after index four.
        for (name, live, existing, growth) in [
            ("coin_record_puzzle_hash", 235_466_752, 2, 70_696_960),
            ("coin_record_history_page", 391_008_256, 5, 74_559_488),
        ] {
            assert!(estimate(name, 4096, live / 4096, 0, existing, live).index >= growth);
        }
    }

    #[test]
    fn freelist_offsets_database_growth_but_not_wal_or_sort() {
        let name = "coin_record_confirmed_index";
        let base = estimate(name, 4096, 1000, 0, 0, 1000 * 4096);
        let reused = estimate(name, 4096, 1500, 500, 0, 1500 * 4096);
        assert_eq!(base.growth, 400 * 4096);
        assert_eq!(reused.growth, 0);
        assert_eq!(reused.wal, 32 + 400 * (4096 + 24));
        assert_eq!(reused.sort, 2 * base.index);
        let pending = estimate(name, 4096, 1500, 500, 0, 1400 * 4096);
        assert_eq!(pending.growth, 100 * 4096);
    }

    #[test]
    fn shared_and_separate_volumes_have_distinct_space_budgets() {
        let probe = |db, temp, shared| {
            check(
                "coin_record_history_page",
                Estimate {
                    index: 100,
                    growth: 80,
                    wal: 110,
                    sort: 200,
                },
                (Path::new("chain.sqlite"), db),
                (Path::new("sort"), temp),
                shared,
            )
        };
        probe(190, 200, false).unwrap();
        probe(390, 390, true).unwrap();
        for short in [
            probe(189, 200, false),
            probe(190, 199, false),
            probe(389, 389, true),
        ] {
            let error = short.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::StorageFull);
            let message = error.to_string();
            assert!(message.contains("coin_record_history_page"));
            assert!(message.contains("shortfall_bytes=1 "));
            assert!(message.contains("SQLITE_TMPDIR"));
        }
    }
}
