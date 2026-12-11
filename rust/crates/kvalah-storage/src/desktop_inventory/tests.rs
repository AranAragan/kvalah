use super::*;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::fs;

fn digest(path: &Path) -> Vec<u8> {
    Sha256::digest(fs::read(path).unwrap()).to_vec()
}

fn group<'a>(scan: &'a Value, id: &str) -> &'a Value {
    scan["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["id"] == id)
        .unwrap()
}

#[test]
fn scan_uses_existing_databases_and_counts_cross_category_allocation_once() {
    let temporary = kvalah_platform::private_tempdir().unwrap();
    let root = temporary.path().join("data");
    let models = root.join("compute-v2/models");
    let cas = root.join("compute-v2/coordinator/cas");
    let database_dir = root.join("compute-v2/coordinator/db");
    let fusion_dir = root.join("compute-v2/fusion");
    let cache = root.join("compute-v2/worker/fusion-cache");
    for path in [&models, &cas, &database_dir, &fusion_dir, &cache] {
        fs::create_dir_all(path).unwrap();
    }
    let dataset = "a".repeat(64);
    let adapter = "b".repeat(64);
    let checkpoint = "c".repeat(64);
    let shared = cas.join(&dataset);
    fs::write(&shared, vec![22; 8192]).unwrap();
    fs::hard_link(&shared, models.join("shared.bin")).unwrap();
    fs::copy(&shared, cache.join(&dataset)).unwrap();
    fs::write(cas.join(&adapter), b"adapter").unwrap();
    fs::write(cas.join(&checkpoint), b"checkpoint").unwrap();
    let database = database_dir.join("coordinator.sqlite");
    {
        let db = Connection::open(&database).unwrap();
        db.execute_batch(
            "CREATE TABLE datasets(manifest_hash TEXT, manifest TEXT);
             CREATE TABLE checkpoints(hash TEXT);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO datasets VALUES (?1,?2)",
            (
                "d".repeat(64),
                json!({"shards":{"train":[{"sha256":dataset}]}}).to_string(),
            ),
        )
        .unwrap();
        for hash in [&adapter, &checkpoint] {
            db.execute("INSERT INTO checkpoints VALUES (?1)", [hash])
                .unwrap();
        }
    }
    let fusion_database = fusion_dir.join("fusion.sqlite");
    {
        let db = Connection::open(&fusion_database).unwrap();
        db.execute_batch("CREATE TABLE checkpoints(hash TEXT);")
            .unwrap();
        db.execute("INSERT INTO checkpoints VALUES (?1)", [&checkpoint])
            .unwrap();
    }
    let before = [digest(&database), digest(&fusion_database)];
    let snapshot = scan(&root, ScanLimits::default()).unwrap();
    assert_eq!(snapshot["complete"], true);
    assert_eq!(snapshot["classifications_complete"], true);
    assert_eq!(group(&snapshot, "datasets")["logical_bytes"], 8192);
    assert_eq!(group(&snapshot, "models")["logical_bytes"], 8192);
    assert_eq!(group(&snapshot, "cache")["logical_bytes"], 8192);
    assert_eq!(group(&snapshot, "adapters")["logical_bytes"], 7);
    assert_eq!(group(&snapshot, "checkpoints")["logical_bytes"], 10);
    assert_eq!(group(&snapshot, "datasets")["allocated_bytes"], 0);
    assert_eq!(group(&snapshot, "models")["allocated_bytes"], 0);
    assert_eq!(group(&snapshot, "shared")["files"], 1);
    assert_eq!(
        group(&snapshot, "shared")["allocated_bytes"],
        group(&snapshot, "cache")["allocated_bytes"]
    );
    assert!(group(&snapshot, "shared")["allocated_bytes"].is_u64());
    let volume = &snapshot["volume"];
    assert_eq!(
        volume["total_bytes"].as_u64().unwrap(),
        volume["used_bytes"].as_u64().unwrap() + volume["free_bytes"].as_u64().unwrap()
    );
    assert_eq!(before, [digest(&database), digest(&fusion_database)]);
    assert!(!snapshot.to_string().contains("shared.bin"));

    let truncated = scan(
        &root,
        ScanLimits {
            max_entries: 1,
            ..ScanLimits::default()
        },
    )
    .unwrap();
    assert_eq!(truncated["complete"], false);
    assert!(truncated["app_allocated_bytes"].is_null());
    assert!(group(&truncated, "datasets")["logical_bytes"].is_null());
}

#[test]
fn invalid_index_exposes_uncertainty_and_does_not_touch_the_database() {
    let temporary = kvalah_platform::private_tempdir().unwrap();
    let root = temporary.path().join("data");
    let database = root.join("compute-v2/coordinator/db/coordinator.sqlite");
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    fs::write(&database, b"invalid SQL data").unwrap();
    let before = digest(&database);
    let inventory = Inventory::new(root);
    let first = inventory.get().unwrap();
    assert_eq!(first["complete"], true);
    assert_eq!(first["classifications_complete"], false);
    assert!(group(&first, "datasets")["logical_bytes"].is_null());
    assert_eq!(group(&first, "app")["files"], 1);
    assert_eq!(inventory.get().unwrap(), first);
    assert_eq!(digest(&database), before);
}
