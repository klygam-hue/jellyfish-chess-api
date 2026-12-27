use std::{
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};

pub const COUNT: usize = 8;
pub type Weights = [i32; COUNT];
pub const DEFAULT: Weights = [0; COUNT];
const SCHEMA: &str = "akimbo-1-residual-v1";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub fn path(native: &Path) -> PathBuf {
    env::var_os("JELLYFISH_TRAINING_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            native
                .parent()
                .filter(|path| path.file_name().is_some_and(|name| name == "native"))
                .and_then(Path::parent)
                .map_or_else(
                    || native.join("evaluation.sqlite3"),
                    |root| root.join("data/evaluation.sqlite3"),
                )
        })
}

fn weights(connection: &Connection) -> Result<Weights> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'evaluation_profiles' AND type = 'table')", [], |row| row.get(0),
    )?;
    if !exists {
        return Ok(DEFAULT);
    }
    let encoded: Option<String> = connection
        .query_row(
            "SELECT weights FROM evaluation_profiles WHERE schema = ?1",
            [SCHEMA],
            |row| row.get(0),
        )
        .optional()?;
    let Some(encoded) = encoded else {
        return Ok(DEFAULT);
    };
    let weights: Weights = serde_json::from_str(&encoded)?;
    if weights.iter().any(|weight| !(-40..=40).contains(weight)) {
        return Err("invalid evaluation profile weights".into());
    }
    Ok(weights)
}

pub fn load(path: &Path) -> Result<Weights> {
    if !path.try_exists()? {
        return Ok(DEFAULT);
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::from_secs(2))?;
    weights(&connection)
}

pub fn promote(path: &Path, baseline: Weights, candidate: Weights) -> Result<bool> {
    if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(2))?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute_batch("CREATE TABLE IF NOT EXISTS evaluation_profiles (schema TEXT PRIMARY KEY, weights TEXT NOT NULL)")?;
    if weights(&transaction)? != baseline {
        return Ok(false);
    }
    transaction.execute(
        "INSERT INTO evaluation_profiles(schema, weights) VALUES (?1, ?2) ON CONFLICT(schema) DO UPDATE SET weights = excluded.weights",
        (SCHEMA, serde_json::to_string(&candidate)?),
    )?;
    transaction.commit()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn promotion_is_persistent_and_compares_the_current_baseline() {
        let path = env::temp_dir().join(format!(
            "jellyfish-profile-{}.sqlite3",
            uuid::Uuid::new_v4()
        ));
        assert_eq!(load(&path).unwrap(), DEFAULT);
        drop(Connection::open(&path).unwrap());
        assert_eq!(load(&path).unwrap(), DEFAULT);
        let candidate = [10; COUNT];
        assert!(promote(&path, DEFAULT, candidate).unwrap());
        assert!(!promote(&path, DEFAULT, [-10; COUNT]).unwrap());
        assert_eq!(load(&path).unwrap(), candidate);
        fs::remove_file(path).unwrap();
    }
}
