//! Shared by both standalone fake CLIs via #[path]. Only the tests can use Cargo dependencies.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

fn utc_date(mut days: u64) -> (u64, usize, u64) {
    let mut year = 1970_u64;
    let february = loop {
        let leap =
            year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
        let length = if leap { 366 } else { 365 };
        if days < length {
            break if leap { 29 } else { 28 };
        }
        days -= length;
        year += 1;
    };
    let months = [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut month = 0;
    while days >= months[month] {
        days -= months[month];
        month += 1;
    }
    (year, month + 1, days + 1)
}

// Take one instant for the directory, filename, UUIDv7 prefix and session metadata.
// UTC is within the adapter's local-date search window, even across midnight.
pub fn start(home: &Path, at: SystemTime) -> io::Result<(File, String)> {
    let elapsed = at.duration_since(UNIX_EPOCH).map_err(io::Error::other)?;
    let ms = elapsed.as_millis();
    let thread = format!(
        "{:08x}-{:04x}-7000-a000-{:012x}",
        ms >> 16,
        ms & 0xffff,
        std::process::id()
    );
    let seconds = elapsed.as_secs();
    let (y, m, d) = utc_date(seconds / 86_400);
    let dir = home.join(format!("sessions/{y:04}/{m:02}/{d:02}"));
    fs::create_dir_all(&dir)?;
    let h = seconds / 3600 % 24;
    let min = seconds / 60 % 60;
    let s = seconds % 60;
    let stamp = format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{s:02}");
    let name = format!("rollout-{}-{thread}.jsonl", stamp.replace(':', "-"));
    let mut log = File::create_new(dir.join(name))?;
    let timestamp = format!("{stamp}.{:03}Z", elapsed.subsec_millis());
    writeln!(
        log,
        r#"{{"timestamp":"{timestamp}","type":"session_meta","payload":{{"id":"{thread}","timestamp":"{timestamp}","model_provider":"openai"}}}}"#
    )?;
    Ok((log, thread))
}

#[test]
fn rollout_path_thread_and_metadata_share_the_session_clock() {
    use std::time::Duration;

    let home = tempfile::tempdir().unwrap();
    for (ms, expected) in [
        (1_709_251_199_999, "2024-02-29T23:59:59.999Z"),
        (1_709_251_200_000, "2024-03-01T00:00:00.000Z"),
        (1_798_761_600_100, "2027-01-01T00:00:00.100Z"),
        (4_107_542_400_000, "2100-03-01T00:00:00.000Z"),
    ] {
        let at = UNIX_EPOCH + Duration::from_millis(ms);
        let (file, thread) = start(home.path(), at).unwrap();
        drop(file);
        let date = expected[..10].replace('-', "/");
        let stamp = expected[..19].replace(':', "-");
        let path = home
            .path()
            .join(format!("sessions/{date}/rollout-{stamp}-{thread}.jsonl"));
        let meta: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(meta["type"], "session_meta");
        assert_eq!(meta["timestamp"], expected);
        assert_eq!(meta["payload"]["timestamp"], expected);
        assert_eq!(meta["payload"]["id"], thread);
        assert_eq!(meta["payload"]["model_provider"], "openai");
        assert_eq!(thread[..13].replace('-', ""), format!("{ms:012x}"));
        assert_eq!(
            start(home.path(), at).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }
}
