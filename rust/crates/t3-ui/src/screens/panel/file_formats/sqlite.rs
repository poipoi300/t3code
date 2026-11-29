use std::sync::Mutex;

use rusqlite::{Connection, MAIN_DB, limits::Limit};

pub(super) const PAGE_SIZE: usize = 50;
const MAX_TABLES: usize = 100;
const MAX_COLUMNS: usize = 50;
const MAX_CHARS: usize = 1_024;

#[derive(Debug, thiserror::Error)]
pub(super) enum DatabaseError {
    #[error("The database is damaged or unsupported.")]
    Read(#[from] rusqlite::Error),
    #[error("Database previews are limited to 100 tables.")]
    TableLimit,
    #[error("This database has no readable tables.")]
    Empty,
    #[error("This table is unavailable.")]
    TableUnavailable,
}

pub(super) struct Table {
    pub name: String,
    pub count: usize,
    without_rowid: bool,
}

pub(super) struct Page {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

pub(super) struct Database {
    pub tables: Vec<Table>,
    connection: Mutex<Connection>,
}

impl Database {
    pub(super) fn open(bytes: &[u8]) -> Result<Self, DatabaseError> {
        let mut connection = Connection::open_in_memory()?;
        connection.deserialize_read_exact(MAIN_DB, bytes, bytes.len(), true)?;
        connection.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
        connection.set_limit(Limit::SQLITE_LIMIT_LENGTH, 50 * 1024 * 1024)?;
        limit_query_work(&connection)?;
        let tables = {
            let mut schema = connection.prepare(
                "SELECT name, wr FROM pragma_table_list
                WHERE schema='main' AND type='table' AND substr(name, 1, 7) != 'sqlite_'
                ORDER BY name LIMIT 101",
            )?;
            let names = schema
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if names.len() > MAX_TABLES {
                return Err(DatabaseError::TableLimit);
            }
            names
                .into_iter()
                .map(|(name, without_rowid)| {
                    let sql = format!("SELECT count(*) FROM main.{}", quote(&name));
                    let count =
                        connection.query_row(&sql, [], |row| row.get::<_, u32>(0))? as usize;
                    Ok(Table {
                        name,
                        count,
                        without_rowid,
                    })
                })
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if tables.is_empty() {
            return Err(DatabaseError::Empty);
        }
        Ok(Self {
            tables,
            connection: Mutex::new(connection),
        })
    }

    pub(super) fn page(&self, table: usize, page: usize) -> Result<Page, DatabaseError> {
        let table = self
            .tables
            .get(table)
            .ok_or(DatabaseError::TableUnavailable)?;
        let connection = self
            .connection
            .lock()
            .map_err(|_| DatabaseError::TableUnavailable)?;
        limit_query_work(&connection)?;
        let mut fields = connection
            .prepare("SELECT name, pk, hidden FROM pragma_table_xinfo(?1, 'main') ORDER BY cid")?;
        let fields = fields
            .query_map([&table.name], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u16>(1)?,
                    row.get::<_, u8>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let columns = fields
            .iter()
            .filter(|(_, _, hidden)| *hidden != 1)
            .take(MAX_COLUMNS)
            .map(|(name, _, _)| name.clone())
            .collect::<Vec<_>>();
        if columns.is_empty() {
            return Err(DatabaseError::TableUnavailable);
        }
        let projections = columns.iter().map(|name| {
            let field = quote(name);
            format!(
                "CASE WHEN typeof({field}) = 'blob' THEN '[blob: ' || length({field}) || ' bytes]' \
                 ELSE substr(CAST({field} AS TEXT), 1, {MAX_CHARS}) END",
            )
        }).collect::<Vec<_>>().join(",");
        let order = if table.without_rowid {
            let mut primary = fields
                .iter()
                .filter(|(_, key, _)| *key != 0)
                .collect::<Vec<_>>();
            primary.sort_by_key(|(_, key, _)| *key);
            primary
                .into_iter()
                .map(|(name, _, _)| quote(name))
                .collect::<Vec<_>>()
                .join(",")
        } else if let Some(rowid) = ["_rowid_", "rowid", "oid"].into_iter().find(|alias| {
            !fields
                .iter()
                .any(|(name, _, _)| name.eq_ignore_ascii_case(alias))
        }) {
            rowid.to_owned()
        } else {
            // The visible rows are interchangeable where every projected cell ties.
            (1..=columns.len())
                .map(|index| index.to_string())
                .collect::<Vec<_>>()
                .join(",")
        };
        let sql = format!(
            "SELECT {projections} FROM main.{} ORDER BY {order} LIMIT {PAGE_SIZE} OFFSET ?1",
            quote(&table.name)
        );
        let offset = page
            .checked_mul(PAGE_SIZE)
            .and_then(|offset| i64::try_from(offset).ok())
            .ok_or(DatabaseError::TableUnavailable)?;
        let rows = connection
            .prepare(&sql)?
            .query_map([offset], |row| {
                (0..columns.len())
                    .map(|index| {
                        let value = row.get_ref(index)?;
                        Ok(match value {
                            rusqlite::types::ValueRef::Text(text) => {
                                String::from_utf8_lossy(text).into_owned()
                            }
                            _ => "NULL".to_owned(),
                        })
                    })
                    .collect::<rusqlite::Result<Vec<_>>>()
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Page { columns, rows })
    }
}

fn limit_query_work(connection: &Connection) -> rusqlite::Result<()> {
    let mut remaining = 10_000;
    connection.progress_handler(
        1_000,
        Some(move || {
            remaining -= 1;
            remaining <= 0
        }),
    )
}

fn quote(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_uses_quoted_regular_tables_and_bounded_pages() {
        let input = Connection::open_in_memory().expect("fixture");
        input
            .execute_batch(
                r#"CREATE TABLE "a""b" (name, payload, empty);
               CREATE VIRTUAL TABLE search USING fts5(text);
               WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n<51)
               INSERT INTO "a""b" SELECT printf('%02000d', n), x'AAFF', NULL FROM ids;"#,
            )
            .expect("fixture schema");
        let bytes = input.serialize(MAIN_DB).expect("encode fixture");
        let database = Database::open(&bytes).expect("database");
        assert_eq!(database.tables.len(), 1);
        assert_eq!(database.tables[0].name, "a\"b");
        assert_eq!(database.tables[0].count, 51);
        let page = database.page(0, 0).expect("first page");
        assert_eq!(page.columns, ["name", "payload", "empty"]);
        assert_eq!(page.rows.len(), 50);
        assert_eq!(page.rows[0][0].len(), 1024);
        assert_eq!(&page.rows[0][1..], ["[blob: 2 bytes]", "NULL"]);
        assert_eq!(database.page(0, 1).expect("last page").rows.len(), 1);
    }
}
