use super::*;
use std::{fs, path::PathBuf};

struct TempDb(PathBuf);
impl TempDb {
    fn new() -> Self {
        Self(
            std::env::temp_dir().join(format!("omniroute-fixture-{}.sqlite", uuid::Uuid::new_v4())),
        )
    }
}
impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[tokio::test]
async fn keeps_existing_schema_and_opens_wal_with_required_connection_limits() {
    let path = TempDb::new();
    assert!(Db::open(&path.0, None).is_err());
    assert!(!path.0.exists());
    let seed = Connection::open(&path.0).unwrap();
    seed.execute_batch("CREATE TABLE key_value(namespace TEXT,key TEXT,value TEXT, PRIMARY KEY(namespace,key));
          INSERT INTO key_value VALUES('customModels','z','[]'),('customModels','a','[1]'),('settings','private','fixture');").unwrap();
    let db = Db::open(&path.0, None).unwrap();
    let pragmas = db
        .read(|c| {
            Ok((
                c.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))?,
                c.query_row("PRAGMA busy_timeout", [], |r| r.get::<_, i64>(0))?,
                c.query_row("PRAGMA cache_size", [], |r| r.get::<_, i64>(0))?,
                c.query_row("PRAGMA mmap_size", [], |r| r.get::<_, i64>(0))?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(pragmas, ("wal".into(), 2000, -4000, 0));
    assert_eq!(
        db.key_values("customModels").await.unwrap(),
        vec![("a".into(), "[1]".into()), ("z".into(), "[]".into())]
    );
    let before = db.data_version().await.unwrap();
    seed.execute("INSERT INTO key_value VALUES('customModels','b','[]')", [])
        .unwrap();
    assert_ne!(before, db.data_version().await.unwrap());
}

#[tokio::test]
async fn hash_only_identity_fails_closed_for_missing_schema_and_invalid_status() {
    let path = TempDb::new();
    let seed = Connection::open(&path.0).unwrap();
    seed.execute_batch(
        "CREATE TABLE api_keys(id TEXT,name TEXT,key TEXT,allowed_models TEXT,no_log INTEGER);",
    )
    .unwrap();
    let db = Db::open(&path.0, None).unwrap();
    let k = Secret::new("synthetic-fixture-key");
    assert!(db.find_api_key(&k).await.is_err());
    seed.execute_batch("ALTER TABLE api_keys ADD COLUMN key_hash TEXT; ALTER TABLE api_keys ADD COLUMN is_active INTEGER;
        ALTER TABLE api_keys ADD COLUMN is_banned INTEGER; ALTER TABLE api_keys ADD COLUMN revoked_at TEXT; ALTER TABLE api_keys ADD COLUMN expires_at TEXT;").unwrap();
    seed.execute(
        "INSERT INTO api_keys VALUES('id','name','opaque-ciphertext','[]',1,?1,1,0,NULL,NULL)",
        [hex::encode(Sha256::digest(k.expose()))],
    )
    .unwrap();
    assert_eq!(db.find_api_key(&k).await.unwrap().unwrap().id, "id");
    assert!(
        db.find_api_key(&Secret::new("not-that-key"))
            .await
            .unwrap()
            .is_none()
    );
    for change in [
        "is_banned=1",
        "is_banned=0,is_active=0",
        "is_active=1,revoked_at='2020-01-01'",
        "revoked_at=NULL,expires_at='not-a-date'",
        "expires_at='2000-01-01T00:00:00Z'",
    ] {
        seed.execute(&format!("UPDATE api_keys SET {change}"), [])
            .unwrap();
        assert!(db.find_api_key(&k).await.unwrap().is_none());
    }
}
