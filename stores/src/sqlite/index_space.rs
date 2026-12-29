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

/// Coin rows, and how many of them are spent, estimated without reading the table.
#[derive(Clone, Copy)]
struct Rows {
    coins: u64,
    spent: u64,
}

/// Bytes the finished index occupies.
///
/// An index entry is its key columns plus the 32-byte coin name the table is keyed by, and a
/// sorted build fills its pages. The per-entry sizes include record and cell overhead; the
/// result carries a 25% margin. The measured cost is 71 bytes per coin for a puzzle-hash
/// index and 75 for a paging index.
fn index_bytes(name: &str, rows: Rows, page_size: u64) -> u64 {
    let (entries, entry_bytes) = match name {
        "coin_record_confirmed_index" => (rows.coins, 48),
        "coin_record_spent_index" => (rows.spent, 48),
        "coin_record_unspent_by_ph" => (rows.coins.saturating_sub(rows.spent), 76),
        "coin_record_history_page" | "coin_record_parent_page" => (rows.coins, 82),
        // Hints are not sampled: their keys are chosen by spenders and are not uniform. A coin
        // rarely carries more than one, so the coin count bounds them.
        _ => (rows.coins, 76),
    };
    (entries * entry_bytes * 5 / 4).max(16 * page_size)
}

fn estimate(index: u64, page_size: u64, pages: u64, free: u64, file_len: u64) -> Estimate {
    let index_pages = index.div_ceil(page_size);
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

/// Estimate the coin table's row counts from a slice of its key space.
///
/// Coin names are hashes, so the rows whose name starts with two zero bytes are a uniform
/// 1-in-65,536 sample, read as one short range of the primary key. A table too small for that
/// sample to mean anything is sampled at 1 in 256, and below that counted outright.
async fn sample_rows(connection: &mut SqliteConnection) -> Result<Rows, StoreError> {
    const ENOUGH: i64 = 256;
    for (bound, scale) in [(&[0u8, 1][..], 65_536u64), (&[1u8][..], 256)] {
        let (coins, spent): (i64, i64) = sqlx::query_as(
            "SELECT count(*), coalesce(sum(spent_index > 0), 0) FROM coin_record \
             WHERE coin_name < ?",
        )
        .bind(bound)
        .fetch_one(&mut *connection)
        .await?;
        if coins >= ENOUGH {
            return Ok(Rows {
                coins: coins as u64 * scale,
                spent: spent as u64 * scale,
            });
        }
    }
    let (coins, spent): (i64, i64) =
        sqlx::query_as("SELECT count(*), coalesce(sum(spent_index > 0), 0) FROM coin_record")
            .fetch_one(&mut *connection)
            .await?;
    Ok(Rows {
        coins: coins as u64,
        spent: spent as u64,
    })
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
    // The database header gives the file's page counts. The coin table is sized from a
    // sample of its rows: the file also holds the block tables, which no coin index covers.
    let (file, size, pages, free): (String, i64, i64, i64) = sqlx::query_as(
        "SELECT file, page_size, page_count, freelist_count
         FROM pragma_database_list, pragma_page_size, pragma_page_count, pragma_freelist_count
         WHERE name='main'",
    )
    .fetch_one(&mut *connection)
    .await?;
    let rows = sample_rows(connection).await?;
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
        index_bytes(index, rows, size as u64),
        size as u64,
        pages as u64,
        free as u64,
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

    const MILLION: Rows = Rows {
        coins: 1_000_000,
        spent: 600_000,
    };

    #[test]
    fn an_index_is_sized_from_coin_rows_not_from_the_database_file() {
        // Growth measured building each index over a million coins.
        for (name, growth) in [
            ("coin_record_summary_cursor", 70_696_960),
            ("coin_record_history_page", 74_559_488),
        ] {
            let bytes = index_bytes(name, MILLION, 4096);
            assert!(bytes >= growth, "{name}");
            assert!(bytes < growth * 3 / 2, "{name}");
        }
        // The estimate has no input for the file's size, so block data cannot inflate it.
    }

    #[tokio::test]
    async fn row_counts_come_from_a_sample_once_the_table_is_large_enough() {
        use sqlx::Connection;
        let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(include_str!("../../migrations/sqlite/0001_coin_record.sql"))
            .execute(&mut conn)
            .await
            .unwrap();
        let fill = |rows: u32| {
            format!(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {rows}) \
                 INSERT INTO coin_record SELECT randomblob(32), i, (i % 5 < 2) * i, 0, \
                 randomblob(32), randomblob(32), zeroblob(8), 0 FROM n"
            )
        };
        // Too few rows for either sample: counted exactly.
        sqlx::raw_sql(sqlx::AssertSqlSafe(fill(1_000)))
            .execute(&mut conn)
            .await
            .unwrap();
        let small = sample_rows(&mut conn).await.unwrap();
        assert_eq!((small.coins, small.spent), (1_000, 400));
        // Enough rows for the 1-in-256 sample: the estimate lands near the truth.
        sqlx::raw_sql(sqlx::AssertSqlSafe(fill(199_000)))
            .execute(&mut conn)
            .await
            .unwrap();
        let large = sample_rows(&mut conn).await.unwrap();
        assert_eq!(large.coins % 256, 0, "scaled from the sample");
        assert!((150_000..250_000).contains(&large.coins), "{}", large.coins);
        assert!((50_000..115_000).contains(&large.spent), "{}", large.spent);
    }

    #[test]
    fn partial_indexes_count_only_the_rows_they_hold() {
        let all = index_bytes("coin_record_confirmed_index", MILLION, 4096);
        let spent = index_bytes("coin_record_spent_index", MILLION, 4096);
        assert_eq!(spent * 10, all * 6);
        let unspent = index_bytes("coin_record_unspent_by_ph", MILLION, 4096);
        assert_eq!(
            unspent * 10,
            index_bytes("coin_record_summary_cursor", MILLION, 4096) * 4
        );
        let empty = Rows { coins: 0, spent: 0 };
        assert_eq!(
            index_bytes("coin_record_spent_index", empty, 4096),
            16 * 4096
        );
    }

    #[test]
    fn freelist_offsets_database_growth_but_not_wal_or_sort() {
        let index = 400 * 4096;
        let base = estimate(index, 4096, 1000, 0, 1000 * 4096);
        let reused = estimate(index, 4096, 1500, 500, 1500 * 4096);
        assert_eq!(base.growth, 400 * 4096);
        assert_eq!(reused.growth, 0);
        assert_eq!(reused.wal, 32 + 400 * (4096 + 24));
        assert_eq!(reused.sort, 2 * base.index);
        let pending = estimate(index, 4096, 1500, 500, 1400 * 4096);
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
