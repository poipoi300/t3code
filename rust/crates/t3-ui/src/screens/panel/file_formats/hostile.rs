//! Generators for hostile SQLite files: views that expand to gigabytes when SQLite compiles them
//! (review round 2, R2-2), generated columns that do the same or run for hours (round 3, R3-1),
//! and virtual tables written so that their SQL text does not look like one (R3-2).

use rusqlite::{Connection, MAIN_DB};

/// `parents` groups of 64 views of `columns` columns each, one view of every group, `d0` over all
/// those groups, and `doublings` views that each select from the one before twice. Compiling the
/// last one copies every select below it: `2^doublings` times the groups.
pub(super) fn nested_views(parents: usize, doublings: usize, columns: usize) -> Vec<u8> {
    let connection = Connection::open_in_memory().expect("memory database");
    connection
        .execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES (1);")
        .expect("table");
    let select = (0..columns)
        .map(|n| format!("{n} AS c{n}"))
        .collect::<Vec<_>>()
        .join(",");
    for group in 0..parents {
        for view in 0..64 {
            connection
                .execute_batch(&format!("CREATE VIEW b{group}_{view} AS SELECT {select}"))
                .expect("leaf view");
        }
        let from = (0..64)
            .map(|view| format!("b{group}_{view}"))
            .collect::<Vec<_>>()
            .join(",");
        connection
            .execute_batch(&format!(
                "CREATE VIEW p{group} AS SELECT 1 AS x FROM {from}"
            ))
            .expect("group view");
    }
    let from = (0..parents)
        .map(|group| format!("p{group}"))
        .collect::<Vec<_>>()
        .join(",");
    connection
        .execute_batch(&format!("CREATE VIEW d0 AS SELECT 1 AS x FROM {from}"))
        .expect("first view");
    for step in 0..doublings {
        connection
            .execute_batch(&format!(
                "CREATE VIEW d{} AS SELECT 1 AS x FROM d{step} a, d{step} b",
                step + 1
            ))
            .expect("doubling view");
    }
    connection.serialize(MAIN_DB).expect("serialize").to_vec()
}

/// A table `x0` over `t`'s one row whose `depth` virtual generated columns each add the one
/// before to itself, so compiling a reference to the last emits `2^depth` instructions. The
/// schema row is written directly: creating the table would compile the chain.
pub(super) fn generated_chain(depth: usize) -> Vec<u8> {
    let connection = Connection::open_in_memory().expect("memory database");
    let columns = (0..depth)
        .map(|index| {
            let before = match index.checked_sub(1) {
                Some(before) => format!("g{before}"),
                None => "a".to_owned(),
            };
            format!(", g{index} AS ({before} + {before}) VIRTUAL")
        })
        .collect::<String>();
    connection
        .execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES (1); PRAGMA writable_schema=ON;")
        .expect("table");
    connection
        .execute(
            "INSERT INTO sqlite_schema VALUES ('table', 'x0', 'x0', 2, ?1)",
            [format!("CREATE TABLE x0(a{columns})")],
        )
        .expect("schema row");
    connection.serialize(MAIN_DB).expect("serialize").to_vec()
}

/// One row whose generated column searches 8 MB for a 4 MB string: a few bytes of file, minutes
/// of CPU inside one instruction, which no progress handler or interrupt reaches.
pub(super) fn generated_search() -> Vec<u8> {
    let connection = Connection::open_in_memory().expect("memory database");
    // The schema text is written after the row: inserting would run the search.
    connection
        .execute_batch(
            "CREATE TABLE t(a); INSERT INTO t VALUES (1); PRAGMA writable_schema=ON;
             UPDATE sqlite_schema SET sql = 'CREATE TABLE t(a,
               hay AS (replace(hex(zeroblob(4000000)), ''0'', ''a'')),
               needle AS (replace(hex(zeroblob(2000000)), ''0'', ''a'') || ''b''),
               found AS (instr(hay, needle)))' WHERE name = 't';",
        )
        .expect("table");
    connection.serialize(MAIN_DB).expect("serialize").to_vec()
}

/// The virtual tables of [`disguised_virtual_tables`].
pub(super) const DISGUISED: [&str; 4] = ["commented", "lines", "rooted", "spaced"];

/// Four virtual tables (fts5 and rtree) whose schema text SQLite still reads as virtual though it
/// does not start with `CREATE VIRTUAL TABLE`, one of them also claiming a root page as an
/// ordinary table has; and two ordinary tables, `plain` and `virtual`, that only mention the word.
pub(super) fn disguised_virtual_tables() -> Vec<u8> {
    let connection = Connection::open_in_memory().expect("memory database");
    connection
        .execute_batch(
            "CREATE TABLE plain(a); CREATE TABLE \"virtual\"(a);
             CREATE VIRTUAL TABLE spaced USING fts5(x);
             CREATE VIRTUAL TABLE commented USING fts5(x);
             CREATE VIRTUAL TABLE lines USING rtree(id, low, high);
             CREATE VIRTUAL TABLE rooted USING fts5(x);
             PRAGMA writable_schema=ON;",
        )
        .expect("tables");
    for (name, start) in [
        ("plain", "CREATE /* VIRTUAL */ TABLE"),
        ("spaced", "CREATE  VIRTUAL TABLE"),
        ("commented", "CREATE/*a*/VIRTUAL/*b*/TABLE"),
        ("lines", "create\t-- a line\n\x0c\r\nvirtual table"),
        ("rooted", "CREATE  VIRTUAL TABLE"),
    ] {
        let canonical = if name == "plain" {
            "CREATE TABLE"
        } else {
            "CREATE VIRTUAL TABLE"
        };
        let changed = connection
            .execute(
                "UPDATE sqlite_schema SET sql = replace(sql, ?1, ?2) WHERE name = ?3",
                [canonical, start, name],
            )
            .expect("rewrite");
        assert_eq!(changed, 1, "{name}");
    }
    connection
        .execute_batch("UPDATE sqlite_schema SET rootpage = 2 WHERE name = 'rooted';")
        .expect("root page");
    connection.serialize(MAIN_DB).expect("serialize").to_vec()
}
