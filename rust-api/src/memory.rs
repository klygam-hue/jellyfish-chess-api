use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use rusqlite::{Connection, params};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use crate::{
    engine::{Limits, MAX_DEPTH},
    position::Game,
};

const MAX_RECORDS: i64 = 50_000;

pub struct PositionMemory {
    connection: Mutex<Connection>,
    version: String,
    writes: AtomicUsize,
}

impl PositionMemory {
    pub fn open(directory: &Path, version: &str, override_path: Option<&Path>) -> Option<Self> {
        let path = override_path
            .map(Path::to_path_buf)
            .or_else(|| env::var_os("JELLYFISH_MEMORY_PATH").map(PathBuf::from))
            .unwrap_or_else(|| {
                let root = directory
                    .parent()
                    .filter(|parent| parent.file_name().is_some_and(|name| name == "native"))
                    .and_then(Path::parent);
                root.map_or_else(
                    || directory.join("position-memory.sqlite3"),
                    |root| root.join("data/position-memory.sqlite3"),
                )
            });
        let open = || -> Option<Connection> {
            if path != Path::new(":memory:") {
                if let Some(parent) = path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                {
                    fs::create_dir_all(parent).ok()?;
                }
            }
            Self::configure(Connection::open(&path).ok()?).ok()
        };
        let connection =
            open().or_else(|| Self::configure(Connection::open_in_memory().ok()?).ok())?;
        Some(Self {
            connection: Mutex::new(connection),
            version: version.to_owned(),
            writes: AtomicUsize::new(0),
        })
    }

    fn configure(connection: Connection) -> rusqlite::Result<Connection> {
        connection.busy_timeout(Duration::from_millis(15))?;
        connection.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
            CREATE TABLE IF NOT EXISTS position_records (
                key BLOB PRIMARY KEY, payload TEXT NOT NULL, complete INTEGER NOT NULL,
                cap REAL NOT NULL, soft REAL NOT NULL, quality INTEGER NOT NULL,
                updated INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE INDEX IF NOT EXISTS position_records_updated ON position_records(updated);",
        )?;
        Ok(connection)
    }

    pub fn key(&self, kind: &str, parts: &[&[u8]]) -> [u8; 32] {
        let mut digest = Sha256::new();
        for part in [
            b"jellyfish-position-memory-v1".as_slice(),
            self.version.as_bytes(),
            kind.as_bytes(),
        ]
        .into_iter()
        .chain(parts.iter().copied())
        {
            digest.update((part.len() as u64).to_le_bytes());
            digest.update(part);
        }
        digest.finalize().into()
    }

    pub fn search_key(&self, kind: &str, game: &Game, hints: &str, limits: Limits<'_>) -> [u8; 32] {
        let depth = if limits.depth == 0 {
            MAX_DEPTH
        } else {
            limits.depth
        };
        self.key(
            kind,
            &[
                &game.memory_key(),
                hints.as_bytes(),
                limits.roots.as_bytes(),
                &depth.to_le_bytes(),
            ],
        )
    }

    pub fn recall<T: DeserializeOwned>(&self, key: &[u8; 32], cap: f64, soft: f64) -> Option<T> {
        let effective_soft = if soft > 0.0 { soft } else { cap };
        let connection = self.connection.lock().ok()?;
        let payload: String = connection.query_row(
            "SELECT payload FROM position_records WHERE key=?1 AND (complete=1 OR (?2>0 AND cap>=?2*0.995 AND soft>=?3*0.995))",
            params![key.as_slice(), cap, effective_soft], |row| row.get(0),
        ).ok()?;
        serde_json::from_str(&payload).ok()
    }

    pub fn remember<T: Serialize>(
        &self,
        key: &[u8; 32],
        value: &T,
        complete: bool,
        cap: f64,
        soft: f64,
        quality: u32,
    ) {
        if !complete && cap <= 0.0 {
            return;
        }
        let Ok(payload) = serde_json::to_string(value) else {
            return;
        };
        let effective_soft = if soft > 0.0 { soft } else { cap };
        let Ok(connection) = self.connection.lock() else {
            return;
        };
        if connection.execute(
            "INSERT INTO position_records(key,payload,complete,cap,soft,quality) VALUES(?1,?2,?3,?4,?5,?6)
            ON CONFLICT(key) DO UPDATE SET payload=excluded.payload, complete=excluded.complete,
                cap=excluded.cap, soft=excluded.soft, quality=excluded.quality, updated=unixepoch()
            WHERE excluded.complete>position_records.complete OR (excluded.complete=position_records.complete AND
              (excluded.quality>position_records.quality OR (excluded.quality=position_records.quality AND
               excluded.cap>=position_records.cap AND excluded.soft>=position_records.soft)))",
            params![key.as_slice(), payload, complete, cap, effective_soft, quality],
        ).is_ok() && self.writes.fetch_add(1, Ordering::Relaxed) % 256 == 0 {
            let _ = connection.execute("DELETE FROM position_records WHERE key IN (SELECT key FROM position_records ORDER BY updated DESC LIMIT -1 OFFSET ?1)", [MAX_RECORDS]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_budget_coverage_and_version_are_respected() {
        let memory =
            PositionMemory::open(Path::new("."), "test-engine", Some(Path::new(":memory:")))
                .unwrap();
        let key = memory.key("search", &[b"position"]);
        memory.remember(&key, &42_i32, false, 1.0, 0.5, 8);
        assert_eq!(memory.recall::<i32>(&key, 1.003, 0.501), Some(42));
        assert_eq!(memory.recall::<i32>(&key, 1.1, 0.5), None);
        assert_eq!(memory.recall::<i32>(&key, 1.0, 0.7), None);
        assert_eq!(memory.recall::<i32>(&key, 0.0, 0.0), None);
        memory.remember(&key, &43_i32, true, 0.0, 0.0, 10);
        assert_eq!(memory.recall::<i32>(&key, 10.0, 0.0), Some(43));
        let upgraded =
            PositionMemory::open(Path::new("."), "new-engine", Some(Path::new(":memory:")))
                .unwrap();
        assert_ne!(key, upgraded.key("search", &[b"position"]));
    }
}
