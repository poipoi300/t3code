//! Generators for the hostile SQLite files of review round 2 (R2-2): a few KB or MB of views
//! that expand to gigabytes when SQLite compiles them.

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
