//! Append-only durable file with a digest chain. Used for the independent Journal's
//! local copy and for venue ledgers; PostgreSQL remains the durable authority for the
//! economic stream.

use myrmeon_core::ids::Digest;
use myrmeon_core::json::Json;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum DurableError {
    Io(std::io::Error),
    Corrupt(String),
}

impl std::fmt::Display for DurableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DurableError::Io(e) => write!(f, "durable io: {e}"),
            DurableError::Corrupt(m) => write!(f, "durable corrupt: {m}"),
        }
    }
}

impl std::error::Error for DurableError {}

impl From<std::io::Error> for DurableError {
    fn from(value: std::io::Error) -> Self {
        DurableError::Io(value)
    }
}

pub type Result<T> = std::result::Result<T, DurableError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub sequence: u64,
    pub prev: Digest,
    pub digest: Digest,
    pub payload: Json,
}

/// Append-only log where every record commits to its predecessor.
pub struct DurableLog {
    path: PathBuf,
    file: File,
    last_sequence: u64,
    last_digest: Digest,
    records: u64,
}

impl DurableLog {
    pub fn open(path: &Path) -> Result<DurableLog> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)?;
        let mut log = DurableLog {
            path: path.to_path_buf(),
            file,
            last_sequence: 0,
            last_digest: Digest::ZERO,
            records: 0,
        };
        log.recover()?;
        Ok(log)
    }

    fn recover(&mut self) -> Result<()> {
        let (sequence, digest) = Self::scan(&self.path, |_| {})?;
        self.last_sequence = sequence;
        self.last_digest = digest;
        self.records = sequence;
        Ok(())
    }

    fn scan(path: &Path, mut visit: impl FnMut(Record)) -> Result<(u64, Digest)> {
        let mut reader = BufReader::new(File::open(path)?);
        let mut last_sequence = 0;
        let mut last_digest = Digest::ZERO;
        let mut line = String::new();
        loop {
            line.clear();
            let read = reader.read_line(&mut line)?;
            if read == 0 {
                break;
            }
            let text = line.trim_end();
            if text.is_empty() {
                continue;
            }
            let value = Json::parse(text).map_err(|e| DurableError::Corrupt(e.to_string()))?;
            let sequence = value.int_field("sequence").map_err(|e| DurableError::Corrupt(e.to_string()))? as u64;
            let prev = Digest::parse_hex(value.str_field("prev").map_err(|e| DurableError::Corrupt(e.to_string()))?)
                .map_err(|e| DurableError::Corrupt(e.to_string()))?;
            let digest = Digest::parse_hex(value.str_field("digest").map_err(|e| DurableError::Corrupt(e.to_string()))?)
                .map_err(|e| DurableError::Corrupt(e.to_string()))?;
            let payload = value
                .get("payload")
                .cloned()
                .ok_or_else(|| DurableError::Corrupt("missing payload".into()))?;
            if sequence != last_sequence + 1 {
                return Err(DurableError::Corrupt(format!(
                    "sequence gap at {sequence}"
                )));
            }
            if prev != last_digest {
                return Err(DurableError::Corrupt(format!(
                    "digest chain break at {sequence}"
                )));
            }
            let observed = record_digest(sequence, &prev, &payload);
            if observed != digest {
                return Err(DurableError::Corrupt(format!(
                    "record digest mismatch at {sequence}"
                )));
            }
            visit(Record { sequence, prev, digest, payload });
            last_sequence = sequence;
            last_digest = digest;
        }
        Ok((last_sequence, last_digest))
    }

    pub fn append(&mut self, payload: &Json, sync: bool) -> Result<Digest> {
        let sequence = self.last_sequence + 1;
        let prev = self.last_digest;
        let digest = record_digest(sequence, &prev, payload);
        let value = Json::object()
            .set("sequence", Json::int(sequence as i64))
            .set("prev", Json::str(prev.hex()))
            .set("digest", Json::str(digest.hex()))
            .set("payload", payload.clone());
        let mut line = value.canonical_bytes();
        line.push(b'\n');
        self.file.write_all(&line)?;
        if sync {
            self.file.sync_data()?;
        }
        self.last_sequence = sequence;
        self.last_digest = digest;
        self.records += 1;
        Ok(digest)
    }

    pub fn sync(&mut self) -> Result<()> {
        self.file.sync_data()?;
        Ok(())
    }

    pub fn last_sequence(&self) -> u64 {
        self.last_sequence
    }

    pub fn last_digest(&self) -> Digest {
        self.last_digest
    }

    pub fn records(&self) -> u64 {
        self.records
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read_all(&self) -> Result<Vec<Record>> {
        Self::read_verified(&self.path)
    }

    /// Inspect the digest chain without opening a writer or creating a missing file.
    pub fn read_verified(path: &Path) -> Result<Vec<Record>> {
        let mut out = Vec::new();
        Self::scan(path, |record| out.push(record))?;
        Ok(out)
    }

    /// Truncate trailing bytes (used when a torn tail is detected).
    pub fn truncate_to(&mut self, offset: u64) -> Result<()> {
        self.file.set_len(offset)?;
        self.file.seek(SeekFrom::End(0))?;
        self.file.sync_data()?;
        self.last_sequence = 0;
        self.last_digest = Digest::ZERO;
        self.records = 0;
        self.recover()
    }

    pub fn byte_len(&self) -> Result<u64> {
        Ok(std::fs::metadata(&self.path)?.len())
    }
}

pub fn record_digest(sequence: u64, prev: &Digest, payload: &Json) -> Digest {
    Digest::of_json(
        &Json::object()
            .set("sequence", Json::int(sequence as i64))
            .set("prev", Json::str(prev.hex()))
            .set("payload", payload.clone()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        // The candidate test environment permits writes under the workspace target
        // directory; the OS temp directory is not guaranteed writable in every runner.
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("target")
            .join("test-tmp");
        let dir = root.join(format!(
            "myrmeon-durable-{}-{}-{}",
            std::process::id(),
            name,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        dir.join("log.jsonl")
    }

    #[test]
    fn append_sync_and_reopen_verify_chain() {
        let path = temp_path("chain");
        {
            let mut log = DurableLog::open(&path).unwrap();
            log.append(&Json::object().set("x", Json::int(1)), true).unwrap();
            log.append(&Json::object().set("x", Json::int(2)), true).unwrap();
            assert_eq!(log.last_sequence(), 2);
        }
        let log = DurableLog::open(&path).unwrap();
        assert_eq!(log.last_sequence(), 2);
        assert_eq!(log.records(), 2);
        assert_eq!(log.read_all().unwrap().len(), 2);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn tampering_is_detected() {
        let path = temp_path("tamper");
        {
            let mut log = DurableLog::open(&path).unwrap();
            log.append(&Json::object().set("x", Json::int(1)), true).unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let tampered = text.replace("\"x\":1", "\"x\":9");
        std::fs::write(&path, tampered).unwrap();
        assert!(DurableLog::open(&path).is_err());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn sequence_gap_is_detected() {
        let path = temp_path("gap");
        {
            let mut log = DurableLog::open(&path).unwrap();
            log.append(&Json::object().set("x", Json::int(1)), true).unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let value = Json::parse(text.trim()).unwrap();
        // Renumber the only record so it is no longer a contiguous prefix.
        let mut map = match value {
            Json::Object(map) => map,
            _ => unreachable!(),
        };
        map.insert("sequence".into(), Json::int(5));
        let mut altered = Json::Object(map).canonical_bytes();
        altered.push(b'\n');
        std::fs::write(&path, altered).unwrap();
        assert!(DurableLog::open(&path).is_err());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }
}
