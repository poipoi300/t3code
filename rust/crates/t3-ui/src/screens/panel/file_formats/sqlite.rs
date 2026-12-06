use std::{
    borrow::Cow,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
};

use rusqlite::{Connection, ErrorCode, MAIN_DB, limits::Limit};

use super::stop::Stop;

pub(super) const PAGE_SIZE: usize = 50;
const MAX_TABLES: usize = 100;
const MAX_COLUMNS: usize = 50;
const MAX_CHARS: usize = 1_024;
/// Rows counted per table. TS counted them all; a count walks the b-tree, so it stops here.
pub(super) const MAX_COUNT: usize = 1_000_000;
/// Progress-handler calls, one per 1,000 VM operations, one statement may spend.
const WORK_CALLS: u32 = 10_000;
/// Instructions one statement may compile to. A page needs a few thousand; a file's generated
/// columns can ask for billions, and compiling polls neither the progress handler nor the
/// interrupt (review round 3, R3-1: 8 KB for 2 GiB and 3 s).
const MAX_INSTRUCTIONS: i32 = 1_000_000;
/// Bytes of one statement, the file's own `CREATE` texts included.
const MAX_SQL_BYTES: i32 = 1_000_000;
/// Bytes of one value or row.
const MAX_VALUE_BYTES: i32 = 50 * 1024 * 1024;
/// The least an in-process connection allows however small its file is: a page's own sorted row
/// of placeholders can be longer than a file of a few pages.
const MIN_INLINE_VALUE_BYTES: i32 = 64 * 1024;
/// `pragma_table_xinfo.hidden` of a generated column that is computed on every read.
const VIRTUAL_GENERATED: u8 = 2;

#[derive(Debug, thiserror::Error)]
pub(super) enum DatabaseError {
    #[error("The database is damaged or unsupported.")]
    Read,
    #[error("Database previews are limited to 100 tables.")]
    TableLimit,
    #[error("This database has no readable tables.")]
    Empty,
    #[error("This table is unavailable.")]
    TableUnavailable,
    #[error("This file took too long to preview. Close it and try again.")]
    Interrupted,
    #[error("This database is too large or complex to preview.")]
    TooComplex,
}

#[cfg(not(target_arch = "wasm32"))]
impl DatabaseError {
    const ALL: [Self; 6] = [
        Self::Read,
        Self::TableLimit,
        Self::Empty,
        Self::TableUnavailable,
        Self::Interrupted,
        Self::TooComplex,
    ];

    /// What crosses from the helper process.
    pub(super) fn code(&self) -> u8 {
        Self::ALL
            .iter()
            .position(|error| std::mem::discriminant(error) == std::mem::discriminant(self))
            .map_or(0, |at| at as u8)
    }

    pub(super) fn from_code(code: u8) -> Option<Self> {
        Self::ALL.into_iter().nth(usize::from(code))
    }
}

impl From<rusqlite::Error> for DatabaseError {
    fn from(error: rusqlite::Error) -> Self {
        match error {
            rusqlite::Error::SqliteFailure(failure, _)
                if failure.code == ErrorCode::OperationInterrupted =>
            {
                Self::Interrupted
            }
            // The helper's heap limit, or one of the limits `connect` sets: a file that needs
            // more is not previewed.
            rusqlite::Error::SqliteFailure(failure, _)
                if matches!(failure.code, ErrorCode::OutOfMemory | ErrorCode::TooBig) =>
            {
                Self::TooComplex
            }
            _ => Self::Read,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Table {
    pub name: String,
    /// At most [`MAX_COUNT`].
    pub count: usize,
    pub without_rowid: bool,
}

impl Table {
    pub(super) fn count_is_capped(&self) -> bool {
        self.count >= MAX_COUNT
    }
}

pub(super) struct Page {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

pub(super) struct Database {
    pub tables: Vec<Table>,
    connection: Mutex<Connection>,
    /// Whether a page computes the file's virtual generated columns.
    computes_generated: bool,
}

impl Database {
    /// Opens for a process that cannot be killed, such as the app's own. Virtual generated
    /// columns are shown as a placeholder: their expressions come from the file, and one function
    /// call in them can run for minutes without polling anything.
    pub(super) fn open(bytes: &[u8], stop: &Arc<Stop>) -> Result<Self, DatabaseError> {
        Self::open_within(bytes, stop, WORK_CALLS, false)
    }

    /// Opens in the helper process, whose kill bounds anything the file's expressions do.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn open_isolated(bytes: &[u8], stop: &Arc<Stop>) -> Result<Self, DatabaseError> {
        Self::open_within(bytes, stop, WORK_CALLS, true)
    }

    fn open_within(
        bytes: &[u8],
        stop: &Arc<Stop>,
        calls: u32,
        isolated: bool,
    ) -> Result<Self, DatabaseError> {
        // Nothing but this limits memory in the app's own process. A stored value is no longer
        // than its file; a longer one comes from an overflow chain that loops, which SQLite
        // does not detect (review round 4, R4-1: 12 KB for 2 GB a page).
        let value_bytes = if isolated {
            MAX_VALUE_BYTES
        } else {
            i32::try_from(bytes.len())
                .unwrap_or(MAX_VALUE_BYTES)
                .clamp(MIN_INLINE_VALUE_BYTES, MAX_VALUE_BYTES)
        };
        let connection = connect(bytes, stop, value_bytes)?;
        limit_query_work(&connection, stop, calls)?;
        let tables = {
            // The schema table, as the TypeScript worker lists it, and not `pragma_table_list`:
            // that prepares every view in the file to learn its columns, and a few KB of views
            // that select from each other expand to gigabytes when prepared (review round 2,
            // R2-2). Nothing here compiles a view. Virtual tables would load their module, so
            // they are left out; their shadow tables are ordinary tables and are listed.
            let mut schema = connection.prepare(
                "SELECT name, rootpage = 0, sql FROM sqlite_schema
                WHERE type='table' AND substr(name, 1, 7) != 'sqlite_'
                ORDER BY name",
            )?;
            let mut rows = schema.query([])?;
            let mut names = Vec::new();
            while let Some(row) = rows.next()? {
                let sql = row.get::<_, String>(2)?;
                // A virtual table has no b-tree of its own, but SQLite also loads one whose row
                // claims a root page, so the words it parses decide too.
                if row.get::<_, bool>(1)? || declares_virtual(&sql) {
                    continue;
                }
                names.push((row.get::<_, String>(0)?, without_rowid(&sql)));
                if names.len() > MAX_TABLES {
                    return Err(DatabaseError::TableLimit);
                }
            }
            names
                .into_iter()
                .map(|(name, without_rowid)| {
                    // Each count gets the whole budget; the subquery steps rows, so the
                    // progress handler sees it, unlike `count(*)`'s single b-tree opcode.
                    limit_query_work(&connection, stop, calls)?;
                    let sql = format!(
                        "SELECT count(*) FROM (SELECT 1 FROM main.{} LIMIT {MAX_COUNT})",
                        quote(&name)
                    );
                    let count = connection.query_row(&sql, [], |row| row.get::<_, u32>(0))?;
                    Ok(Table {
                        name,
                        count: count as usize,
                        without_rowid,
                    })
                })
                .collect::<Result<Vec<_>, DatabaseError>>()?
        };
        if tables.is_empty() {
            return Err(DatabaseError::Empty);
        }
        Ok(Self {
            tables,
            connection: Mutex::new(connection),
            computes_generated: isolated,
        })
    }

    pub(super) fn page(
        &self,
        table: usize,
        page: usize,
        stop: &Arc<Stop>,
    ) -> Result<Page, DatabaseError> {
        self.page_within(table, page, stop, WORK_CALLS)
    }

    fn page_within(
        &self,
        table: usize,
        page: usize,
        stop: &Arc<Stop>,
        calls: u32,
    ) -> Result<Page, DatabaseError> {
        let table = self
            .tables
            .get(table)
            .ok_or(DatabaseError::TableUnavailable)?;
        let connection = self
            .connection
            .lock()
            .map_err(|_| DatabaseError::TableUnavailable)?;
        limit_query_work(&connection, stop, calls)?;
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
        let shown = fields
            .iter()
            .filter(|(_, _, hidden)| *hidden != 1)
            .take(MAX_COLUMNS)
            .collect::<Vec<_>>();
        if shown.is_empty() {
            return Err(DatabaseError::TableUnavailable);
        }
        let columns = shown
            .iter()
            .map(|(name, _, _)| name.clone())
            .collect::<Vec<_>>();
        let projections = shown
            .iter()
            .map(|(name, _, hidden)| {
                if *hidden == VIRTUAL_GENERATED && !self.computes_generated {
                    return "'[generated column]'".to_owned();
                }
                let field = quote(name);
                format!(
                    "CASE WHEN typeof({field}) = 'blob' \
                     THEN '[blob: ' || length({field}) || ' bytes]' \
                     ELSE substr(CAST({field} AS TEXT), 1, {MAX_CHARS}) END",
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let mut primary = fields
            .iter()
            .filter(|(_, key, _)| *key != 0)
            .collect::<Vec<_>>();
        primary.sort_by_key(|(_, key, _)| *key);
        let order = if table.without_rowid && !primary.is_empty() {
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

/// The words of SQL text as SQLite reads keywords: runs of ASCII letters, digits and `_`, with
/// comments skipped and everything else between them taken as a separator.
fn words(sql: &str) -> impl Iterator<Item = &str> {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut rest = sql;
    std::iter::from_fn(move || {
        loop {
            if let Some(after) = rest.strip_prefix("--") {
                rest = after.split_once('\n').map_or("", |(_, next)| next);
            } else if let Some(after) = rest.strip_prefix("/*") {
                rest = after.split_once("*/").map_or("", |(_, next)| next);
            } else {
                let mut characters = rest.chars();
                let first = characters.next()?;
                if !is_word(first) {
                    rest = characters.as_str();
                    continue;
                }
                let end = rest.find(|c| !is_word(c)).unwrap_or(rest.len());
                let (word, after) = rest.split_at(end);
                rest = after;
                return Some(word);
            }
        }
    })
}

/// Whether SQLite reads this schema text as `CREATE VIRTUAL TABLE`, however it is spaced.
fn declares_virtual(sql: &str) -> bool {
    words(sql)
        .nth(1)
        .is_some_and(|word| word.eq_ignore_ascii_case("virtual"))
}

/// Whether a table's `CREATE TABLE` text ends in `WITHOUT ROWID`. The options follow the last `)`.
/// A wrong answer only changes the row order, which `page` falls back from when there is no key.
fn without_rowid(sql: &str) -> bool {
    let tail = sql.rfind(')').map_or(sql, |close| &sql[close + 1..]);
    words(tail).collect::<Vec<_>>().windows(2).any(|pair| {
        pair[0].eq_ignore_ascii_case("without") && pair[1].eq_ignore_ascii_case("rowid")
    })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
impl Database {
    /// Runs `statement` and counts what it returns: how the tests make the helper do work that
    /// the code itself no longer asks of SQLite (the old table listing), to show the helper's
    /// limits and kill bound it.
    pub(super) fn count_rows(
        &self,
        statement: &str,
        stop: &Arc<Stop>,
    ) -> Result<usize, DatabaseError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| DatabaseError::TableUnavailable)?;
        limit_query_work(&connection, stop, WORK_CALLS)?;
        let mut statement = connection.prepare(statement)?;
        let mut rows = statement.query([])?;
        let mut count = 0;
        while rows.next()?.is_some() {
            count += 1;
        }
        Ok(count)
    }
}

/// SQLite's heap limit in bytes, or 0 for none. Set once by the helper process: the limit is
/// SQLite's own, for the whole process, and the app's client database must not inherit it.
static HEAP_LIMIT: AtomicI64 = AtomicI64::new(0);

#[cfg(not(target_arch = "wasm32"))]
/// Caps the memory SQLite may allocate in this process; an allocation past it fails with
/// `SQLITE_NOMEM`, which `open` and `page` report as [`DatabaseError::TooComplex`].
pub(super) fn limit_heap(bytes: i64) {
    HEAP_LIMIT.store(bytes, Ordering::Relaxed);
}

/// Opens a private read-only copy of `bytes` whose work `stop` can interrupt, with limits on
/// what this connection will parse, compile and load (`value_bytes` for one value or row). There
/// is no total memory limit here: SQLite's heap limits are for the whole process, so only the
/// helper sets one ([`limit_heap`]).
fn connect(bytes: &[u8], stop: &Arc<Stop>, value_bytes: i32) -> Result<Connection, DatabaseError> {
    let mut connection = Connection::open_in_memory()?;
    let heap = HEAP_LIMIT.load(Ordering::Relaxed);
    if heap > 0 {
        connection.pragma_update(None, "hard_heap_limit", heap)?;
    }
    let handle = connection.get_interrupt_handle();
    stop.on_cancel(move || handle.interrupt());
    connection.deserialize_read_exact(MAIN_DB, &*without_wal_mode(bytes), bytes.len(), true)?;
    connection.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
    // Set before anything reads the schema, which these bound too.
    connection.set_limit(Limit::SQLITE_LIMIT_LENGTH, value_bytes)?;
    connection.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, MAX_SQL_BYTES)?;
    connection.set_limit(Limit::SQLITE_LIMIT_VDBE_OP, MAX_INSTRUCTIONS)?;
    Ok(connection)
}

/// A database last written in WAL mode names that in header bytes 18 and 19, and an in-memory
/// database cannot open it. This copy reads only the main file, so it can say rollback journal.
fn without_wal_mode(bytes: &[u8]) -> Cow<'_, [u8]> {
    if bytes.starts_with(b"SQLite format 3\0") && bytes.get(18..20) == Some(&[2, 2]) {
        let mut copy = bytes.to_vec();
        copy[18..20].copy_from_slice(&[1, 1]);
        return Cow::Owned(copy);
    }
    Cow::Borrowed(bytes)
}

/// Gives the next statement `calls` progress-handler turns, and ends it at the deadline.
fn limit_query_work(connection: &Connection, stop: &Arc<Stop>, calls: u32) -> rusqlite::Result<()> {
    let stop = stop.clone();
    let mut remaining = calls;
    connection.progress_handler(
        1_000,
        Some(move || {
            remaining = remaining.saturating_sub(1);
            remaining == 0 || stop.is_set()
        }),
    )
}

fn quote(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, thread, time::Duration};

    use super::*;

    /// Long enough to mean the work never finishes, short enough to fail a test instead of hanging.
    const HANG_GUARD: Duration = Duration::from_secs(30);

    fn forever() -> Arc<Stop> {
        Stop::after(Duration::from_secs(3600))
    }

    fn open(bytes: &[u8]) -> Result<Database, DatabaseError> {
        Database::open(bytes, &forever())
    }

    fn serialized(sql: &str) -> Vec<u8> {
        let input = Connection::open_in_memory().expect("fixture");
        input.execute_batch(sql).expect("fixture schema");
        input.serialize(MAIN_DB).expect("encode fixture").to_vec()
    }

    fn rows(count: usize) -> Vec<u8> {
        serialized(&format!(
            "CREATE TABLE t(a, b);
             WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n<{count})
             INSERT INTO t SELECT n, printf('%09d', n) FROM ids;"
        ))
    }

    /// An SQLite file whose interior b-tree pages all name the next level's one page, so the
    /// tree is a graph: a walk visits fan-out^depth leaves, however small the file.
    fn cyclic_btree(page_size: usize, depth: usize) -> Vec<u8> {
        fn page(
            size: usize,
            number: usize,
            kind: u8,
            cells: &[Vec<u8>],
            right: Option<u32>,
        ) -> Vec<u8> {
            let mut buf = vec![0_u8; size];
            let at = if number == 1 { 100 } else { 0 };
            let header = if right.is_some() { 12 } else { 8 };
            let mut end = size;
            let mut pointers = Vec::new();
            for cell in cells {
                end -= cell.len();
                buf[end..end + cell.len()].copy_from_slice(cell);
                pointers.push(end);
            }
            buf[at] = kind;
            buf[at + 3..at + 5].copy_from_slice(&(cells.len() as u16).to_be_bytes());
            let start = if end < 65_536 { end as u16 } else { 0 };
            buf[at + 5..at + 7].copy_from_slice(&start.to_be_bytes());
            if let Some(right) = right {
                buf[at + 8..at + 12].copy_from_slice(&right.to_be_bytes());
            }
            for (index, pointer) in pointers.iter().enumerate() {
                let slot = at + header + 2 * index;
                buf[slot..slot + 2].copy_from_slice(&(*pointer as u16).to_be_bytes());
            }
            buf
        }
        fn record(values: &[(u8, &[u8])]) -> Vec<u8> {
            let mut out = vec![values.len() as u8 + 1];
            out.extend(values.iter().map(|(kind, _)| *kind));
            out.extend(values.iter().flat_map(|(_, body)| body.iter().copied()));
            out
        }
        fn text(value: &str) -> (u8, &[u8]) {
            (13 + 2 * value.len() as u8, value.as_bytes())
        }
        let sql = "CREATE TABLE t(a)";
        let schema = record(&[
            text("table"),
            text("t"),
            text("t"),
            (1, &[2]),
            (13 + 2 * sql.len() as u8, sql.as_bytes()),
        ]);
        let schema_cell = [&[schema.len() as u8, 1][..], &schema].concat();
        let mut pages = vec![page(page_size, 1, 0x0D, &[schema_cell], None)];
        let mut header = [0_u8; 100];
        header[..16].copy_from_slice(b"SQLite format 3\0");
        let size = if page_size < 65_536 {
            page_size as u16
        } else {
            1
        };
        header[16..18].copy_from_slice(&size.to_be_bytes());
        header[18..24].copy_from_slice(&[1, 1, 0, 64, 32, 32]);
        for (at, value) in [
            (24, 1),
            (28, depth as u32 + 2),
            (40, 1),
            (44, 4),
            (56, 1),
            (92, 1),
            (96, 3_053_002),
        ] {
            header[at..at + 4].copy_from_slice(&u32::to_be_bytes(value));
        }
        pages[0][..100].copy_from_slice(&header);
        for level in 0..depth {
            let child = 3 + level as u32;
            let cell = [&child.to_be_bytes()[..], &[1]].concat();
            let cells = vec![cell; (page_size - 12) / 7];
            pages.push(page(page_size, 2 + level, 0x05, &cells, Some(child)));
        }
        let row = record(&[(9, &[])]);
        let cell = [&[row.len() as u8, 1][..], &row].concat();
        let cells = vec![cell.clone(); (page_size - 8) / (cell.len() + 2)];
        pages.push(page(page_size, 2 + depth, 0x0D, &cells, None));
        pages.concat()
    }

    /// Runs `work` on its own thread and returns its result, failing instead of hanging.
    fn finishes<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (done, result) = mpsc::channel();
        thread::spawn(move || done.send(work()));
        result
            .recv_timeout(HANG_GUARD)
            .expect("the work never finished")
    }

    /// Tables as `open` lists them, with their count and whether they are WITHOUT ROWID.
    fn listed(bytes: &[u8]) -> Vec<(String, usize, bool)> {
        let bytes = bytes.to_vec();
        finishes(move || {
            open(&bytes)
                .expect("opens")
                .tables
                .iter()
                .map(|table| (table.name.clone(), table.count, table.without_rowid))
                .collect()
        })
    }

    #[test]
    fn views_are_never_compiled_to_list_the_tables() {
        // R2-2: 49 KB of views that make SQLite copy gigabytes if it prepares the last one.
        // Listing tables with `pragma_table_list` prepares every view; the schema table does not.
        assert_eq!(
            listed(&super::super::hostile::nested_views(8, 14, 1)),
            [("t".to_owned(), 1, false)]
        );
    }

    #[test]
    fn wide_nested_views_do_not_make_the_open_allocate() {
        // R2-2: 1.6 MB, which the old open took more than 6 GB to list.
        assert_eq!(
            listed(&super::super::hostile::nested_views(1, 15, 2000)),
            [("t".to_owned(), 1, false)]
        );
    }

    #[test]
    fn tables_are_listed_by_the_schema_with_their_row_order() {
        let bytes = serialized(
            "CREATE TABLE plain(a); INSERT INTO plain VALUES (1), (2);
             CREATE TABLE keyed(k PRIMARY KEY, v) WITHOUT ROWID;
             CREATE TABLE \"odd \"\"name\"\"\"(a);
             CREATE TABLE shadowed(rowid, _rowid_, oid);
             CREATE TABLE shadowed_keyed(rowid, _rowid_, oid, PRIMARY KEY(rowid)) WITHOUT ROWID;
             CREATE VIEW seen_through AS SELECT * FROM plain;
             CREATE INDEX plain_a ON plain(a);",
        );
        assert_eq!(
            listed(&bytes),
            [
                ("keyed".to_owned(), 0, true),
                ("odd \"name\"".to_owned(), 0, false),
                ("plain".to_owned(), 2, false),
                ("shadowed".to_owned(), 0, false),
                ("shadowed_keyed".to_owned(), 0, true),
            ]
        );
    }

    #[test]
    fn virtual_tables_are_recognised_however_their_schema_text_is_written() {
        // R3-2.
        let bytes = super::super::hostile::disguised_virtual_tables();
        // SQLite itself reads each of them as virtual.
        let mut oracle = Connection::open_in_memory().expect("memory");
        oracle
            .deserialize_read_exact(MAIN_DB, &*bytes, bytes.len(), true)
            .expect("load");
        let kinds = oracle
            .prepare("SELECT name FROM pragma_table_list WHERE type='virtual' AND schema='main' ORDER BY name")
            .expect("prepare")
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("names");
        assert_eq!(kinds, super::super::hostile::DISGUISED);

        let names = listed(&bytes)
            .into_iter()
            .map(|(name, ..)| name)
            .collect::<Vec<_>>();
        for name in super::super::hostile::DISGUISED {
            assert!(
                !names.iter().any(|listed| listed == name),
                "{name}: {names:?}"
            );
        }
        for name in ["plain", "virtual", "lines_node", "spaced_data"] {
            assert!(
                names.iter().any(|listed| listed == name),
                "{name}: {names:?}"
            );
        }
    }

    /// The first page of the table called `name`, failing instead of hanging.
    fn first_page(bytes: Vec<u8>, name: &'static str) -> Result<Vec<Vec<String>>, DatabaseError> {
        finishes(move || {
            let database = open(&bytes).expect("opens");
            let at = database
                .tables
                .iter()
                .position(|table| table.name == name)
                .expect("listed");
            database.page(at, 0, &forever()).map(|page| page.rows)
        })
    }

    #[test]
    fn a_chain_of_generated_columns_is_not_compiled_in_this_process() {
        // R3-1: 8 KB that made `prepare` take 3 s and 2 GiB, polling nothing.
        let rows = first_page(super::super::hostile::generated_chain(30), "x0").expect("a page");
        assert_eq!(rows[0][0], "1");
        assert_eq!(rows[0][1..], vec!["[generated column]"; 30]);
    }

    #[test]
    fn a_generated_column_that_runs_for_minutes_is_not_run_in_this_process() {
        let rows = first_page(super::super::hostile::generated_search(), "t").expect("a page");
        assert_eq!(
            rows,
            [[
                "1",
                "[generated column]",
                "[generated column]",
                "[generated column]"
            ]]
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_helper_computes_generated_columns() {
        let database =
            Database::open_isolated(&super::super::hostile::generated_chain(3), &forever())
                .expect("opens");
        assert_eq!(database.tables[1].name, "x0");
        let page = database.page(1, 0, &forever()).expect("page");
        assert_eq!(page.rows, [["1", "2", "4", "8"]]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_statement_that_compiles_past_the_instruction_limit_is_refused() {
        // 2^20 reads of `a`: about 3 million instructions, which compiles and runs without the
        // limit.
        let bytes = super::super::hostile::generated_chain(20);
        let outcome = finishes(move || {
            Database::open_isolated(&bytes, &forever())
                .expect("opens")
                .page(1, 0, &forever())
                .map(|page| page.rows)
        });
        assert!(
            matches!(outcome, Err(DatabaseError::TooComplex)),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_schema_statement_over_a_megabyte_is_refused() {
        let bytes = serialized(&format!(
            "CREATE TABLE t(a CHECK (a != '{}'));",
            "x".repeat(1_000_000)
        ));
        let outcome = open(&bytes).map(|database| database.tables.len());
        assert!(
            matches!(
                outcome,
                Err(DatabaseError::TooComplex | DatabaseError::Read)
            ),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_value_longer_than_its_file_is_refused_in_this_process() {
        // R4-1: 12 KB whose every column reads one looping overflow page. The helper's heap
        // limit covers it there, so the helper still reads values up to 50 MiB.
        let bytes = super::super::hostile::looped_overflow(50, 1024 * 1024);
        assert_eq!(bytes.len(), 3 * 4096);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let isolated = Database::open_isolated(&bytes, &forever()).expect("opens");
            let page = isolated.page(0, 0, &forever()).expect("the helper's limit");
            assert_eq!(page.rows[0], vec!["x".repeat(1024); 50]);
        }
        let outcome = first_page(bytes, "t");
        assert!(
            matches!(outcome, Err(DatabaseError::TooComplex)),
            "{:?}",
            outcome.map(|rows| rows.len())
        );
    }

    /// The most memory this process has held, in KiB.
    #[cfg(target_os = "linux")]
    fn peak_kib() -> usize {
        std::fs::read_to_string("/proc/self/status")
            .expect("status")
            .lines()
            .find_map(|line| line.strip_prefix("VmHWM:"))
            .and_then(|value| value.split_whitespace().next()?.parse().ok())
            .expect("VmHWM")
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_refused_looped_value_is_not_allocated() {
        // The peak is the process's, so the page runs in a process of its own: this test again.
        const CHILD: &str = "T3_UI_LOOPED_VALUE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let module = module_path!().split_once("::").expect("in a crate").1;
            let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args(["--exact", "--nocapture"])
                .arg(format!("{module}::a_refused_looped_value_is_not_allocated"))
                .env(CHILD, "1")
                .output()
                .expect("child runs");
            let printed = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && printed.contains("1 passed"),
                "{printed}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        // 50 columns of 8 MiB: one alone is more than the page may grow by.
        let bytes = super::super::hostile::looped_overflow(50, 8 * 1024 * 1024);
        let database = open(&bytes).expect("opens");
        let before = peak_kib();
        let refused = database.page(0, 0, &forever()).is_err();
        let grown = peak_kib() - before;
        assert!(grown < 4 * 1024, "the page grew the peak by {grown} KiB");
        assert!(refused);
    }

    #[test]
    fn a_real_value_nearly_as_long_as_its_file_still_reads_in_this_process() {
        for encoding in ["UTF-8", "UTF-16le"] {
            // CJK is longer as UTF-8 than as UTF-16, so the conversion is covered too.
            let bytes = serialized(&format!(
                "PRAGMA encoding='{encoding}';
                 CREATE TABLE t(a, b);
                 INSERT INTO t VALUES (replace(hex(zeroblob(1500000)), '0', '一'), zeroblob(100));"
            ));
            assert!(
                (6_000_000..10_000_000).contains(&bytes.len()),
                "{}",
                bytes.len()
            );
            let rows = first_page(bytes, "t").expect(encoding);
            assert_eq!(rows, [["一".repeat(1024), "[blob: 100 bytes]".to_owned()]]);
        }
    }

    #[test]
    fn a_file_smaller_than_its_page_of_labels_still_reads() {
        // 1.5 KB whose sorted row of "[blob: 0 bytes]" labels is longer than the file.
        let columns = ["rowid", "_rowid_", "oid"]
            .map(str::to_owned)
            .into_iter()
            .chain((3..50).map(|index| format!("c{index}")))
            .collect::<Vec<_>>()
            .join(",");
        let bytes = serialized(&format!(
            "PRAGMA page_size=512; PRAGMA encoding='UTF-16le';
             CREATE TABLE t({columns});
             INSERT INTO t VALUES ({});",
            vec!["x''"; 50].join(",")
        ));
        assert!(bytes.len() < 2048, "{}", bytes.len());
        let rows = first_page(bytes, "t").expect("a page");
        assert_eq!(rows, [vec!["[blob: 0 bytes]"; 50]]);
    }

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
        let database = open(&bytes).expect("database");
        // The virtual table is not listed (its module would load); its shadow tables are, as the
        // TypeScript worker lists them.
        let names = database
            .tables
            .iter()
            .map(|table| table.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names[0], "a\"b");
        assert!(!names.contains(&"search"));
        assert!(names.contains(&"search_data"));
        assert_eq!(database.tables[0].name, "a\"b");
        assert_eq!(database.tables[0].count, 51);
        assert!(!database.tables[0].count_is_capped());
        let page = database.page(0, 0, &forever()).expect("first page");
        assert_eq!(page.columns, ["name", "payload", "empty"]);
        assert_eq!(page.rows.len(), 50);
        assert_eq!(page.rows[0][0].len(), 1024);
        assert_eq!(&page.rows[0][1..], ["[blob: 2 bytes]", "NULL"]);
        assert_eq!(
            database
                .page(0, 1, &forever())
                .expect("last page")
                .rows
                .len(),
            1
        );
    }

    #[test]
    fn a_database_last_written_in_wal_mode_opens() {
        let path = std::env::temp_dir().join(format!(
            "t3-ui-wal-{}-{:?}.sqlite",
            std::process::id(),
            thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let connection = Connection::open(&path).expect("file database");
            connection
                .query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0))
                .expect("wal");
            connection
                .execute_batch(
                    "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);
                     PRAGMA wal_checkpoint(TRUNCATE);",
                )
                .expect("rows");
        }
        let bytes = std::fs::read(&path).expect("main file");
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        assert_eq!(&bytes[18..20], [2, 2], "the main file says WAL");
        let database = open(&bytes).expect("a WAL database is readable from its main file");
        assert_eq!(database.tables[0].count, 2);
        assert_eq!(database.page(0, 0, &forever()).expect("rows").rows.len(), 2);
    }

    #[test]
    fn counting_a_cyclic_b_tree_stops_at_the_cap() {
        // 24 KB. An unbounded `count(*)` walks 585^4 leaves in one opcode, about 24 minutes.
        let bytes = cyclic_btree(4096, 4);
        assert_eq!(bytes.len(), 6 * 4096);
        let database = finishes(move || open(&bytes)).expect("opens");
        assert_eq!(database.tables[0].count, 1_000_000);
        assert!(database.tables[0].count_is_capped());
    }

    #[test]
    fn an_interrupt_ends_a_walk_the_progress_handler_cannot_see() {
        let bytes = cyclic_btree(4096, 4);
        let outcome = finishes(move || {
            let stop = forever();
            let connection = connect(&bytes, &stop, MAX_VALUE_BYTES).expect("opens");
            // The walk is one opcode, so the handler only gets to cancel before it starts.
            let cancelling = stop.clone();
            connection
                .progress_handler(
                    1,
                    Some(move || {
                        cancelling.cancel();
                        false
                    }),
                )
                .expect("handler");
            connection
                .query_row("SELECT count(*) FROM t", [], |row| row.get::<_, u32>(0))
                .map_err(DatabaseError::from)
        });
        assert!(
            matches!(outcome, Err(DatabaseError::Interrupted)),
            "{outcome:?}"
        );
    }

    #[test]
    fn an_expired_deadline_ends_the_open() {
        let bytes = rows(50_000);
        assert!(matches!(
            Database::open(&bytes, &Stop::after(Duration::ZERO)),
            Err(DatabaseError::Interrupted)
        ));
    }

    #[test]
    fn a_cancelled_open_does_no_work() {
        let bytes = rows(50_000);
        let stop = forever();
        stop.cancel();
        assert!(matches!(
            Database::open(&bytes, &stop),
            Err(DatabaseError::Interrupted)
        ));
    }

    #[test]
    fn a_cancelled_page_does_no_work() {
        let database = open(&rows(50_000)).expect("database");
        let stop = forever();
        stop.cancel();
        assert!(matches!(
            database.page(0, 900, &stop),
            Err(DatabaseError::Interrupted)
        ));
    }

    #[test]
    fn a_statement_stops_when_its_work_budget_is_spent() {
        let bytes = rows(50_000);
        assert!(matches!(
            Database::open_within(&bytes, &forever(), 3, false),
            Err(DatabaseError::Interrupted)
        ));
        let database = open(&bytes).expect("the full budget counts 50,000 rows");
        assert!(matches!(
            database.page_within(0, 900, &forever(), 3),
            Err(DatabaseError::Interrupted)
        ));
    }

    #[test]
    fn counts_stop_at_a_million_rows() {
        let database = open(&rows(1_000_100)).expect("database");
        assert_eq!(database.tables[0].count, 1_000_000);
        assert!(database.tables[0].count_is_capped());
    }

    #[test]
    fn the_default_budget_ends_a_page_that_must_sort_a_million_rows() {
        // Every name that could alias the row id is a column, so the page sorts by value.
        let bytes = serialized(
            "CREATE TABLE t(rowid, _rowid_, oid);
             WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n<1000000)
             INSERT INTO t SELECT n, n, n FROM ids;",
        );
        let database = open(&bytes).expect("database");
        assert!(matches!(
            database.page(0, 0, &forever()),
            Err(DatabaseError::Interrupted)
        ));
    }

    #[test]
    fn a_database_may_hold_a_hundred_tables_and_no_more() {
        let tables = |count: usize| {
            serialized(
                &(0..count)
                    .map(|index| format!("CREATE TABLE t{index}(a);"))
                    .collect::<String>(),
            )
        };
        assert_eq!(open(&tables(100)).expect("100").tables.len(), 100);
        assert!(matches!(open(&tables(101)), Err(DatabaseError::TableLimit)));
    }

    #[test]
    fn a_page_shows_at_most_fifty_columns() {
        let columns = (0..60).map(|index| format!("c{index}")).collect::<Vec<_>>();
        let bytes = serialized(&format!(
            "CREATE TABLE wide({0}); INSERT INTO wide({0}) VALUES ({1});",
            columns.join(","),
            vec!["1"; 60].join(",")
        ));
        let page = open(&bytes)
            .expect("database")
            .page(0, 0, &forever())
            .expect("page");
        assert_eq!(page.columns.len(), 50);
        assert_eq!(page.rows[0].len(), 50);
    }
}
