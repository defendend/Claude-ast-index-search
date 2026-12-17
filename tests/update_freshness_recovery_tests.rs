use std::fs;
use std::path::Path;
use std::process::Command;

use ast_index::{db, indexer};
use rusqlite::Connection;
use tempfile::TempDir;

fn fresh_db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    db::init_db(&conn).unwrap();
    conn
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn metadata_value(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| {
        row.get(0)
    })
    .ok()
}

fn has_file(conn: &Connection, path: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM files WHERE path = ?1)",
        [path],
        |row| row.get(0),
    )
    .unwrap()
}

fn has_symbol(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM symbols WHERE name = ?1)",
        [name],
        |row| row.get(0),
    )
    .unwrap()
}

fn seed_freshness(conn: &Connection) {
    conn.execute(
        "INSERT INTO metadata (key, value) VALUES ('last_update_at', '7')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO metadata (key, value) VALUES ('last_modules_indexed_at', '11')",
        [],
    )
    .unwrap();
}

#[test]
fn deletion_committed_before_changed_insert_failure_remains_stale() {
    let project = TempDir::new().unwrap();
    let changed = project.path().join("src/changed.rs");
    let deleted = project.path().join("src/deleted.rs");
    write_file(&changed, "pub struct Before;\n");
    write_file(&deleted, "pub struct Deleted;\n");

    let mut conn = fresh_db();
    indexer::index_directory(&mut conn, project.path(), false, false).unwrap();
    seed_freshness(&conn);

    write_file(&changed, "pub struct AfterWithLongerName;\n");
    fs::remove_file(&deleted).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_file_insert BEFORE INSERT ON files
         BEGIN SELECT RAISE(ABORT, 'forced changed insert failure'); END;",
    )
    .unwrap();

    let error = indexer::update_directory_incremental(&mut conn, project.path(), false, None, None)
        .unwrap_err();

    assert!(format!("{error:#}").contains("forced changed insert failure"));
    assert!(
        !has_file(&conn, "src/deleted.rs"),
        "deletion transaction must already be committed"
    );
    assert!(
        metadata_value(&conn, "index_update_dirty_at").is_some(),
        "partial update must retain a durable dirty marker"
    );
    let (modules_indexed_at, effective_update_at) =
        db::get_modules_index_freshness(&conn).unwrap().unwrap();
    assert!(
        effective_update_at > modules_indexed_at,
        "module consumer must treat the partial update as stale"
    );
}

#[test]
fn committed_data_with_failed_completion_recovers_on_next_noop() {
    let project = TempDir::new().unwrap();
    let changed = project.path().join("src/changed.rs");
    write_file(&changed, "pub struct Before;\n");

    let mut conn = fresh_db();
    indexer::index_directory(&mut conn, project.path(), false, false).unwrap();
    seed_freshness(&conn);
    conn.execute_batch(
        "CREATE TRIGGER fail_update_completion BEFORE UPDATE OF value ON metadata
         WHEN OLD.key = 'last_update_at'
         BEGIN SELECT RAISE(ABORT, 'forced metadata completion failure'); END;",
    )
    .unwrap();

    write_file(&changed, "pub struct AfterWithLongerName;\n");
    let error = indexer::update_directory_incremental(&mut conn, project.path(), false, None, None)
        .unwrap_err();

    assert!(format!("{error:#}").contains("forced metadata completion failure"));
    assert!(has_symbol(&conn, "AfterWithLongerName"));
    assert!(!has_symbol(&conn, "Before"));
    assert_eq!(
        metadata_value(&conn, "last_update_at").as_deref(),
        Some("7")
    );
    assert!(metadata_value(&conn, "index_update_dirty_at").is_some());
    let (modules_indexed_at, effective_update_at) =
        db::get_modules_index_freshness(&conn).unwrap().unwrap();
    assert!(effective_update_at > modules_indexed_at);

    conn.execute("DROP TRIGGER fail_update_completion", [])
        .unwrap();
    let result =
        indexer::update_directory_incremental(&mut conn, project.path(), false, None, None)
            .unwrap();

    assert_eq!(result, (0, 0, 0));
    assert_eq!(metadata_value(&conn, "index_update_dirty_at"), None);
    assert!(
        metadata_value(&conn, "last_update_at")
            .unwrap()
            .parse::<i64>()
            .unwrap()
            > 7
    );
}

#[test]
fn module_route_surfaces_dirty_update_as_stale() {
    let project = TempDir::new().unwrap();
    if db::db_exists(project.path()) {
        db::delete_db(project.path()).unwrap();
    }
    let conn = db::open_db(project.path()).unwrap();
    db::init_db(&conn).unwrap();
    conn.execute("INSERT INTO modules (name, path) VALUES ('app', 'app')", [])
        .unwrap();
    conn.execute("INSERT INTO modules (name, path) VALUES ('lib', 'lib')", [])
        .unwrap();
    conn.execute(
        "INSERT INTO module_deps (module_id, dep_module_id, dep_kind)
         SELECT source.id, target.id, 'implementation'
         FROM modules source, modules target
         WHERE source.name = 'app' AND target.name = 'lib'",
        [],
    )
    .unwrap();
    conn.execute_batch(
        "INSERT INTO metadata (key, value) VALUES
            ('last_modules_indexed_at', '11'),
            ('last_update_at', '7'),
            ('index_update_dirty_at', '13');",
    )
    .unwrap();
    drop(conn);

    let output = Command::new(env!("CARGO_BIN_EXE_ast-index"))
        .current_dir(project.path())
        .env(
            "AST_INDEX_DB_PATH",
            db::get_db_path(project.path()).unwrap(),
        )
        .args([
            "--format",
            "json",
            "module-route",
            "--from",
            "app",
            "--to",
            "lib",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "module-route failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        result["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning == "index_may_be_stale"),
        "dirty update must reach the module-route staleness boundary: {result}"
    );
}

#[test]
fn binary_replacement_removes_old_symbols_and_a_later_edit_restores_them() {
    let project = TempDir::new().unwrap();
    let root = project.path();
    let source = root.join("segment.ts");
    write_file(&source, "export class Before {}\n");
    write_file(&root.join("suite.spec.ts"), "export class Former {}\n");
    let mut conn = fresh_db();
    indexer::index_directory(&mut conn, root, false, false).unwrap();
    assert!(has_symbol(&conn, "Before"));
    assert!(has_symbol(&conn, "Former"));

    fs::remove_file(root.join("suite.spec.ts")).unwrap();
    write_file(
        &root.join("suite.spec.ts/nested.ts"),
        "export class Nested {}\n",
    );
    let mut packet = [0xff; 188];
    packet[0] = 0x47;
    fs::write(&source, packet.repeat(5)).unwrap();
    db::mark_index_update_dirty(&conn).unwrap();
    let update = |conn: &mut Connection| {
        indexer::update_directory_incremental(conn, root, false, None, None).unwrap()
    };
    assert_eq!(update(&mut conn), (2, 2, 1));
    assert!(!db::has_index_update_dirty(&conn).unwrap());
    assert!(!has_symbol(&conn, "Before"));
    assert!(!has_symbol(&conn, "Former"));
    assert!(has_symbol(&conn, "Nested"));
    assert!(has_file(&conn, "segment.ts"));
    assert!(!has_file(&conn, "suite.spec.ts"));
    let completed = metadata_value(&conn, "last_update_at");
    assert_eq!(update(&mut conn), (0, 0, 0));
    assert_eq!(metadata_value(&conn, "last_update_at"), completed);

    write_file(&source, "export class Restored {}\n");
    assert_eq!(update(&mut conn), (1, 1, 0));
    assert!(has_symbol(&conn, "Restored"));
}

#[test]
fn rebuild_and_update_agree_on_binary_files_and_nested_declarations() {
    let project = TempDir::new().unwrap();
    let root = project.path();
    let package = root.join("node_modules/example");
    write_file(
        &package.join("types.d.ts/real.d.ts"),
        "export interface NestedType {}\n",
    );
    fs::write(package.join("fake.d.ts"), [0xff, 0]).unwrap();
    fs::write(root.join("fixture.proto"), [0xff, 31, 26]).unwrap();
    let mut conn = fresh_db();
    indexer::index_directory(&mut conn, root, false, false).unwrap();
    indexer::index_node_modules_dts(&mut conn, root, false).unwrap();
    assert!(has_symbol(&conn, "NestedType"));
    assert!(has_file(&conn, "fixture.proto"));
    assert!(has_file(&conn, "node_modules/example/fake.d.ts"));
    assert!(!has_file(&conn, "node_modules/example/types.d.ts"));
    let result = indexer::update_directory_incremental(&mut conn, root, false, None, None).unwrap();
    assert_eq!(result, (0, 0, 0));
    assert!(!db::has_index_update_dirty(&conn).unwrap());
}

#[test]
fn same_size_source_can_replace_binary_within_one_second() {
    use std::time::{Duration, SystemTime};

    let project = TempDir::new().unwrap();
    let root = project.path();
    let source = root.join("segment.ts");
    let declaration = root.join("node_modules/example/lib.d.ts");
    let contents = [
        (&source, "export class Source {}\n"),
        (&declaration, "export interface Recovered {}\n"),
    ];
    let stamp = |path: &Path, millis: u64| {
        let time = SystemTime::UNIX_EPOCH + Duration::from_millis(1_700_000_000_000 + millis);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    };
    fs::create_dir_all(declaration.parent().unwrap()).unwrap();
    for (path, text) in contents {
        let mut bytes = vec![0; text.len()];
        bytes[0] = 0xff;
        fs::write(path, bytes).unwrap();
        stamp(path, 100);
    }
    let mut conn = fresh_db();
    let update = |conn: &mut Connection| {
        indexer::update_directory_incremental(conn, root, false, None, None).unwrap()
    };
    assert_eq!(update(&mut conn), (2, 2, 0));
    assert_eq!(update(&mut conn), (0, 0, 0));
    for (path, text) in contents {
        write_file(path, text);
        stamp(path, 900);
    }
    assert_eq!(update(&mut conn), (2, 2, 0));
    assert!(has_symbol(&conn, "Source"));
    assert!(has_symbol(&conn, "Recovered"));
}

#[cfg(unix)]
#[test]
fn failed_symlink_stat_keeps_previous_symbols_until_retry() {
    use std::os::unix::fs::symlink;

    let project = TempDir::new().unwrap();
    let root = project.path();
    let alias = root.join("alias.ts");
    write_file(&root.join("target.txt"), "export class Linked {}\n");
    symlink("target.txt", &alias).unwrap();
    let mut conn = fresh_db();
    indexer::index_directory(&mut conn, root, false, false).unwrap();
    assert!(has_symbol(&conn, "Linked"));

    fs::remove_file(&alias).unwrap();
    symlink("alias.ts", &alias).unwrap();
    let update = |conn: &mut Connection| {
        indexer::update_directory_incremental(conn, root, false, None, None).unwrap()
    };
    assert_eq!(update(&mut conn), (0, 1, 0));
    assert!(db::has_index_update_dirty(&conn).unwrap());
    assert!(has_symbol(&conn, "Linked"));
    fs::remove_file(&alias).unwrap();
    symlink("target.txt", &alias).unwrap();
    assert_eq!(update(&mut conn), (0, 0, 0));
    assert!(!db::has_index_update_dirty(&conn).unwrap());
}
