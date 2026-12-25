pub mod affinity;
pub mod auth;
pub mod config;
pub mod login;
pub mod models;
pub mod oauth;
pub mod pool;
pub mod proxy;
pub mod quota;
pub mod reset;
pub mod service;
pub mod sse;
pub mod status;
pub mod storage;
pub mod topup;
pub mod tui;

/// Write one line to the server log on stderr. `eprintln!` panics when the
/// write fails, so a full disk would stop a request or a background loop.
pub fn log(record: impl std::fmt::Display) {
    write_line(&mut std::io::stderr(), record);
}

fn write_line(out: &mut impl std::io::Write, record: impl std::fmt::Display) {
    let _ = out.write_all(format!("{record}\n").as_bytes());
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_failed_log_write_does_not_panic() {
        struct Full;
        impl std::io::Write for Full {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::StorageFull.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        super::write_line(&mut Full, "record");
        let mut out = Vec::new();
        super::write_line(&mut out, "record");
        assert_eq!(out, b"record\n");
    }
}
