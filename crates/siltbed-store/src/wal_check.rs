//! Pre-open SQLite WAL header and frame integrity check (§3.11).
//!
//! SQLite silently ignores WAL content that fails checksum verification and removes the WAL on
//! close, which can resurrect rows that were only deleted inside the WAL. Before opening SQLite on
//! a non-empty `store.db` + `store.db-wal`, this module streams through the WAL and rejects
//! unambiguous header corruption or corruption preceding two or more same-salt commits.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::thread;
use std::time::Duration;

use crate::StoreError;

const WAL_HEADER_LEN: usize = 32;
const WAL_FRAME_HEADER_LEN: usize = 24;
const WAL_MAGIC_LE: u32 = 0x377f_0682;
const WAL_MAGIC_BE: u32 = 0x377f_0683;
const WAL_FORMAT_VERSION: u32 = 3_007_000;
const MIN_PAGE_SIZE: u32 = 512;
const MAX_PAGE_SIZE: u32 = 65_536;

/// Bounded re-reads to distinguish live concurrent writes from persistent corruption.
const MAX_WAL_CHECK_ATTEMPTS: usize = 5;
const WAL_RECHECK_DELAY: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, PartialEq, Eq)]
enum WalVerdict {
    Ok,
    Corrupt {
        reason: &'static str,
        header: [u8; WAL_HEADER_LEN],
        stopped_frame: u64,
    },
}

struct WalHeader {
    big_endian_cksum: bool,
    page_size: u32,
    salt1: u32,
    salt2: u32,
    cksum: (u32, u32),
}

/// Verify a SQLite WAL file without opening the main database file (closing any extra file
/// descriptor on the main database would drop SQLite's POSIX advisory locks in the same process).
pub(crate) fn verify_wal(wal_path: &Path, expected_page_size: u32) -> Result<(), StoreError> {
    let mut previous: Option<([u8; WAL_HEADER_LEN], u64, &'static str)> = None;

    for attempt in 0..MAX_WAL_CHECK_ATTEMPTS {
        match scan_wal_once(wal_path, expected_page_size)? {
            WalVerdict::Ok => return Ok(()),
            WalVerdict::Corrupt {
                reason,
                header,
                stopped_frame,
            } => {
                let signature = (header, stopped_frame, reason);
                if previous == Some(signature) {
                    return Err(StoreError::StoreCorrupt { reason });
                }
                previous = Some(signature);
                if attempt + 1 < MAX_WAL_CHECK_ATTEMPTS {
                    thread::sleep(WAL_RECHECK_DELAY);
                }
            }
        }
    }

    // Header or failure offset kept changing across all attempts: another writer is active.
    Ok(())
}

fn scan_wal_once(wal_path: &Path, expected_page_size: u32) -> Result<WalVerdict, StoreError> {
    let mut file = match File::open(wal_path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(WalVerdict::Ok),
        Err(err) => return Err(StoreError::Io(err)),
    };

    let mut header_bytes = [0u8; WAL_HEADER_LEN];
    if !read_exact_or_eof(&mut file, &mut header_bytes)? {
        return Ok(WalVerdict::Ok);
    }

    // Files up to 32 bytes contain no frames and are opened normally. Probe one byte past the
    // header before validating it so we do not race metadata length against the read stream.
    let mut first_frame_byte = [0u8; 1];
    if !read_exact_or_eof(&mut file, &mut first_frame_byte)? {
        return Ok(WalVerdict::Ok);
    }

    let Some(header) = parse_wal_header(&header_bytes, expected_page_size) else {
        return Ok(WalVerdict::Corrupt {
            reason: "wal_header",
            header: header_bytes,
            stopped_frame: 0,
        });
    };

    let Some(frame_len) = usize::try_from(header.page_size)
        .ok()
        .and_then(|page| page.checked_add(WAL_FRAME_HEADER_LEN))
    else {
        return Ok(WalVerdict::Corrupt {
            reason: "wal_header",
            header: header_bytes,
            stopped_frame: 0,
        });
    };

    let mut frame_buf = vec![0u8; frame_len];
    if let Some(first) = frame_buf.first_mut() {
        *first = first_frame_byte[0];
    }
    let Some(rest_of_first_frame) = frame_buf.get_mut(1..) else {
        return Ok(WalVerdict::Ok);
    };
    if !read_exact_or_eof(&mut file, rest_of_first_frame)? {
        // Incomplete trailing frame does not count as a frame.
        return Ok(WalVerdict::Ok);
    }

    let mut running_cksum = header.cksum;
    let mut frame_index: u64 = 0;

    loop {
        if let Some(next_cksum) = check_frame(&frame_buf, &header, running_cksum) {
            running_cksum = next_cksum;
            frame_index = frame_index.saturating_add(1);
            if !read_exact_or_eof(&mut file, &mut frame_buf)? {
                return Ok(WalVerdict::Ok);
            }
        } else {
            // Starting at the first invalid complete frame (inclusive), count same-salt commit
            // frames without checking checksums. Two or more means an earlier commit was
            // already durable before a later commit wrote, so this is real corruption.
            let mut same_salt_commits: usize = usize::from(is_same_salt_commit_frame(
                &frame_buf,
                header.salt1,
                header.salt2,
            ));
            while same_salt_commits < 2 && read_exact_or_eof(&mut file, &mut frame_buf)? {
                if is_same_salt_commit_frame(&frame_buf, header.salt1, header.salt2) {
                    same_salt_commits += 1;
                }
            }
            if same_salt_commits >= 2 {
                return Ok(WalVerdict::Corrupt {
                    reason: "wal_frames",
                    header: header_bytes,
                    stopped_frame: frame_index,
                });
            }
            return Ok(WalVerdict::Ok);
        }
    }
}

fn parse_wal_header(bytes: &[u8; WAL_HEADER_LEN], expected_page_size: u32) -> Option<WalHeader> {
    let magic = read_be_u32(bytes, 0)?;
    let big_endian_cksum = match magic {
        WAL_MAGIC_LE => false,
        WAL_MAGIC_BE => true,
        _ => return None,
    };

    let version = read_be_u32(bytes, 4)?;
    if version != WAL_FORMAT_VERSION {
        return None;
    }

    let page_size = read_be_u32(bytes, 8)?;
    if !page_size.is_power_of_two()
        || !(MIN_PAGE_SIZE..=MAX_PAGE_SIZE).contains(&page_size)
        || page_size != expected_page_size
    {
        return None;
    }

    let salt1 = read_be_u32(bytes, 16)?;
    let salt2 = read_be_u32(bytes, 20)?;
    let cksum1 = read_be_u32(bytes, 24)?;
    let cksum2 = read_be_u32(bytes, 28)?;

    let computed = wal_checksum(big_endian_cksum, bytes.get(..24)?, (0, 0));
    if computed != (cksum1, cksum2) {
        return None;
    }

    Some(WalHeader {
        big_endian_cksum,
        page_size,
        salt1,
        salt2,
        cksum: computed,
    })
}

fn check_frame(frame: &[u8], header: &WalHeader, prev_cksum: (u32, u32)) -> Option<(u32, u32)> {
    let pgno = read_be_u32(frame, 0)?;
    let salt1 = read_be_u32(frame, 8)?;
    let salt2 = read_be_u32(frame, 12)?;
    let expected_cksum1 = read_be_u32(frame, 16)?;
    let expected_cksum2 = read_be_u32(frame, 20)?;

    if pgno == 0 || salt1 != header.salt1 || salt2 != header.salt2 {
        return None;
    }

    let hdr_prefix = frame.get(..8)?;
    let page_data = frame.get(WAL_FRAME_HEADER_LEN..)?;
    let after_hdr = wal_checksum(header.big_endian_cksum, hdr_prefix, prev_cksum);
    let computed = wal_checksum(header.big_endian_cksum, page_data, after_hdr);
    (computed == (expected_cksum1, expected_cksum2)).then_some(computed)
}

fn is_same_salt_commit_frame(frame: &[u8], salt1: u32, salt2: u32) -> bool {
    let Some(db_size) = read_be_u32(frame, 4) else {
        return false;
    };
    let Some(frame_salt1) = read_be_u32(frame, 8) else {
        return false;
    };
    let Some(frame_salt2) = read_be_u32(frame, 12) else {
        return false;
    };
    db_size != 0 && frame_salt1 == salt1 && frame_salt2 == salt2
}

fn wal_checksum(big_endian: bool, data: &[u8], (mut s0, mut s1): (u32, u32)) -> (u32, u32) {
    let (chunks, _) = data.as_chunks::<8>();
    for &[a0, a1, a2, a3, b0, b1, b2, b3] in chunks {
        let (a, b) = if big_endian {
            (
                u32::from_be_bytes([a0, a1, a2, a3]),
                u32::from_be_bytes([b0, b1, b2, b3]),
            )
        } else {
            (
                u32::from_le_bytes([a0, a1, a2, a3]),
                u32::from_le_bytes([b0, b1, b2, b3]),
            )
        };
        s0 = s0.wrapping_add(a).wrapping_add(s1);
        s1 = s1.wrapping_add(b).wrapping_add(s0);
    }
    (s0, s1)
}

fn read_be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let slice = bytes.get(offset..end)?;
    let arr = <[u8; 4]>::try_from(slice).ok()?;
    Some(u32::from_be_bytes(arr))
}

/// Fill `buf` completely, returning `Ok(false)` if EOF is reached before all bytes are read.
fn read_exact_or_eof(file: &mut File, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        let Some(rest) = buf.get_mut(filled..) else {
            break;
        };
        match file.read(rest) {
            Ok(0) => return Ok(false),
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::{SqliteHeader, read_sqlite_header};
    use std::fs;

    fn build_synthetic_wal(big_endian: bool, page_size: u32, commits: usize) -> Vec<u8> {
        let magic = if big_endian {
            WAL_MAGIC_BE
        } else {
            WAL_MAGIC_LE
        };
        let salt1 = 0x1122_3344u32;
        let salt2 = 0x5566_7788u32;
        let mut hdr = [0u8; WAL_HEADER_LEN];
        hdr[0..4].copy_from_slice(&magic.to_be_bytes());
        hdr[4..8].copy_from_slice(&WAL_FORMAT_VERSION.to_be_bytes());
        hdr[8..12].copy_from_slice(&page_size.to_be_bytes());
        hdr[12..16].copy_from_slice(&1u32.to_be_bytes());
        hdr[16..20].copy_from_slice(&salt1.to_be_bytes());
        hdr[20..24].copy_from_slice(&salt2.to_be_bytes());
        let mut cksum = wal_checksum(big_endian, &hdr[0..24], (0, 0));
        hdr[24..28].copy_from_slice(&cksum.0.to_be_bytes());
        hdr[28..32].copy_from_slice(&cksum.1.to_be_bytes());

        let mut wal = hdr.to_vec();
        let page_len = usize::try_from(page_size).unwrap();
        for c in 0..commits {
            let mut fhdr = [0u8; WAL_FRAME_HEADER_LEN];
            let pgno = u32::try_from(c + 1).unwrap();
            let db_size = pgno;
            fhdr[0..4].copy_from_slice(&pgno.to_be_bytes());
            fhdr[4..8].copy_from_slice(&db_size.to_be_bytes());
            fhdr[8..12].copy_from_slice(&salt1.to_be_bytes());
            fhdr[12..16].copy_from_slice(&salt2.to_be_bytes());
            let page = vec![u8::try_from(c + 1).unwrap(); page_len];
            cksum = wal_checksum(big_endian, &fhdr[0..8], cksum);
            cksum = wal_checksum(big_endian, &page, cksum);
            fhdr[16..20].copy_from_slice(&cksum.0.to_be_bytes());
            fhdr[20..24].copy_from_slice(&cksum.1.to_be_bytes());
            wal.extend_from_slice(&fhdr);
            wal.extend_from_slice(&page);
        }
        wal
    }

    #[test]
    fn wal_check_supports_big_endian_magic_and_65536_page_size() {
        let dir = tempfile::tempdir().unwrap();

        // SQLite main header encodes 65536-byte pages as big-endian u16 value 1 at offset 16.
        let mut main_db = vec![0u8; 100];
        main_db[0..16].copy_from_slice(b"SQLite format 3\0");
        main_db[16..18].copy_from_slice(&1u16.to_be_bytes());
        let db_path = dir.path().join("store.db");
        fs::write(&db_path, &main_db).unwrap();
        assert_eq!(
            read_sqlite_header(&db_path).unwrap(),
            SqliteHeader::Valid { page_size: 65_536 }
        );

        let wal_path = dir.path().join("store.db-wal");
        let valid_wal = build_synthetic_wal(true, 65_536, 3);
        fs::write(&wal_path, &valid_wal).unwrap();
        verify_wal(&wal_path, 65_536).unwrap();

        // Corrupt frame 0 (leaving 2 valid same-salt commits after it -> 3 commits from frame 0).
        let mut bad_wal = valid_wal;
        bad_wal[WAL_HEADER_LEN + WAL_FRAME_HEADER_LEN] ^= 0x01;
        fs::write(&wal_path, &bad_wal).unwrap();
        assert!(matches!(
            verify_wal(&wal_path, 65_536),
            Err(StoreError::StoreCorrupt {
                reason: "wal_frames"
            })
        ));
    }

    #[test]
    fn wal_check_rereads_after_delay_when_wal_changes_mid_scan() {
        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("store.db-wal");
        let valid_wal = build_synthetic_wal(false, 4_096, 3);
        let mut bad_wal = valid_wal.clone();
        bad_wal[WAL_HEADER_LEN + WAL_FRAME_HEADER_LEN] ^= 0x01;

        // 1. WAL initially appears corrupt (torn concurrent read), then turns valid during the
        //    recheck delay: `verify_wal` must re-read and accept it.
        fs::write(&wal_path, &bad_wal).unwrap();
        let wal_for_writer = wal_path.clone();
        let valid_for_writer = valid_wal.clone();
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            fs::write(&wal_for_writer, &valid_for_writer).unwrap();
        });
        verify_wal(&wal_path, 4_096).unwrap();
        writer.join().unwrap();

        // 2. WAL header keeps changing across all retry attempts (active concurrent writer):
        //    `verify_wal` stops after bounded attempts and treats it as active rather than corrupt.
        let mut changing = bad_wal;
        fs::write(&wal_path, &changing).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_writer = std::sync::Arc::clone(&stop);
        let wal_for_writer = wal_path.clone();
        let mutator = thread::spawn(move || {
            let mut salt = 1u32;
            while !stop_writer.load(std::sync::atomic::Ordering::Relaxed) {
                salt = salt.wrapping_add(1);
                changing[16..20].copy_from_slice(&salt.to_be_bytes());
                let _ = fs::write(&wal_for_writer, &changing);
                thread::sleep(Duration::from_millis(20));
            }
        });
        verify_wal(&wal_path, 4_096).unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        mutator.join().unwrap();
    }
}
