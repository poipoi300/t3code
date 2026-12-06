//! Generators for hostile SQLite files: views that expand to gigabytes when SQLite compiles them
//! (review round 2, R2-2), generated columns that do the same or run for hours (round 3, R3-1),
//! virtual tables written so that their SQL text does not look like one (R3-2), and values read
//! through an overflow chain that loops (round 4, R4-1).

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

/// A hand-built file of three 4 KiB pages: table `t`'s one row has `columns` (at most 50) text
/// values of `bytes` each, all read through an overflow page that names itself as the next one.
/// SQLite does not detect the loop, so the values are far longer than the file.
pub(super) fn looped_overflow(columns: usize, bytes: usize) -> Vec<u8> {
    const PAGE: usize = 4096;
    const OVERFLOW: u32 = 3;
    // What SQLite keeps of a payload this long in the cell itself.
    const LOCAL: usize = (PAGE - 12) * 32 / 255 - 23;
    fn varint(mut value: u64) -> Vec<u8> {
        let mut out = vec![(value & 0x7f) as u8];
        while value > 0x7f {
            value >>= 7;
            out.insert(0, 0x80 | (value & 0x7f) as u8);
        }
        out
    }
    /// A table leaf holding `cell` after `reserved` bytes of file header.
    fn leaf(reserved: usize, cell: &[u8]) -> Vec<u8> {
        let mut page = vec![0_u8; PAGE];
        let start = PAGE - cell.len();
        page[start..].copy_from_slice(cell);
        let pointer = (start as u16).to_be_bytes();
        page[reserved] = 0x0D;
        page[reserved + 3..reserved + 5].copy_from_slice(&1_u16.to_be_bytes());
        page[reserved + 5..reserved + 7].copy_from_slice(&pointer);
        page[reserved + 8..reserved + 10].copy_from_slice(&pointer);
        page
    }

    let names = (0..columns)
        .map(|index| format!("c{index}"))
        .collect::<Vec<_>>();
    let sql = format!("CREATE TABLE t({})", names.join(","));
    let fields: [&[u8]; 3] = [b"table", b"t", b"t"];
    let mut types = fields
        .iter()
        .flat_map(|field| varint(13 + 2 * field.len() as u64))
        .collect::<Vec<_>>();
    types.push(1);
    types.extend(varint(13 + 2 * sql.len() as u64));
    let mut schema = varint(types.len() as u64 + 1);
    schema.extend(types);
    schema.extend(fields.concat());
    schema.push(2);
    schema.extend(sql.as_bytes());
    let schema_cell = [varint(schema.len() as u64), vec![1], schema].concat();

    // Every serial type here takes the same number of bytes, so the header's length is known
    // before the last value's is. The header's own length is a two-byte varint.
    let serial = |length: usize| varint(13 + 2 * length as u64);
    let header = columns * serial(bytes).len() + 2;
    assert!(
        (128..LOCAL).contains(&header),
        "{columns} columns of {bytes}"
    );
    // Padded so that the cell keeps exactly `LOCAL` bytes; the last value takes the padding,
    // because the lengths must add up to the payload's.
    let payload = LOCAL + (header + columns * bytes - LOCAL).div_ceil(PAGE - 4) * (PAGE - 4);
    let mut local = varint(header as u64);
    local.extend(serial(bytes).repeat(columns - 1));
    local.extend(serial(payload - header - (columns - 1) * bytes));
    assert_eq!(local.len(), header);
    local.resize(LOCAL, b'x');
    let row = [
        varint(payload as u64),
        vec![1],
        local,
        OVERFLOW.to_be_bytes().to_vec(),
    ]
    .concat();

    let mut first = leaf(100, &schema_cell);
    first[..16].copy_from_slice(b"SQLite format 3\0");
    first[16..18].copy_from_slice(&(PAGE as u16).to_be_bytes());
    first[18..24].copy_from_slice(&[1, 1, 0, 64, 32, 32]);
    for (at, value) in [
        (24, 1),
        (28, 3),
        (40, 1),
        (44, 4),
        (56, 1),
        (92, 1),
        (96, 3_053_002),
    ] {
        first[at..at + 4].copy_from_slice(&u32::to_be_bytes(value));
    }
    let mut overflow = vec![b'x'; PAGE];
    overflow[..4].copy_from_slice(&OVERFLOW.to_be_bytes());
    [first, leaf(0, &row), overflow].concat()
}

/// A PDF of the numbered `objects`, object 1 its catalog, with a correct cross-reference table.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub(super) fn pdf(objects: &[(usize, Vec<u8>)]) -> Vec<u8> {
    let mut body = b"%PDF-1.7\n".to_vec();
    let size = objects.iter().map(|(number, _)| *number).max().unwrap_or(0) + 1;
    let mut offsets = vec![0; size];
    for (number, object) in objects {
        offsets[*number] = body.len();
        body.extend(format!("{number} 0 obj\n").bytes());
        body.extend(object);
        body.extend(b"\nendobj\n");
    }
    let xref = body.len();
    body.extend(format!("xref\n0 {size}\n0000000000 65535 f \n").bytes());
    for offset in &offsets[1..] {
        body.extend(format!("{offset:010} 00000 n \n").bytes());
    }
    body.extend(
        format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").bytes(),
    );
    body
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub(super) fn pdf_stream(dictionary: &str, data: &[u8]) -> Vec<u8> {
    let mut object = format!("<< {dictionary} /Length {} >>\nstream\n", data.len()).into_bytes();
    object.extend(data);
    object.extend(b"\nendstream");
    object
}

/// One 200 × 200 point page drawing `content` with `resources`, plus `extra` objects from 5 up.
#[cfg(target_os = "linux")]
pub(super) fn one_page_pdf(
    resources: &str,
    content: Vec<u8>,
    extra: Vec<(usize, Vec<u8>)>,
) -> Vec<u8> {
    let mut objects = vec![
        (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
        (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
        (
            3,
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources {resources} >>")
                .into_bytes(),
        ),
        (4, content),
    ];
    objects.extend(extra);
    pdf(&objects)
}

#[cfg(target_os = "linux")]
fn deflate(chunks: impl IntoIterator<Item = Vec<u8>>) -> Vec<u8> {
    use std::io::Write as _;

    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    for chunk in chunks {
        encoder.write_all(&chunk).expect("deflate");
    }
    encoder.finish().expect("deflate")
}

/// A few megabytes whose page content inflates to about 1 GiB of path operators.
#[cfg(target_os = "linux")]
pub(super) fn pdf_content_bomb() -> Vec<u8> {
    let operators = b"0 0 m 100 100 l S\n".repeat(60_000);
    let data = deflate(std::iter::repeat_n(operators, 1000));
    one_page_pdf(
        "<< >>",
        pdf_stream("/Filter /FlateDecode", &data),
        Vec::new(),
    )
}

/// Forms that each draw the next ten times, twelve deep: 10^11 paths from 3 KB.
#[cfg(target_os = "linux")]
pub(super) fn pdf_form_fan_out() -> Vec<u8> {
    let forms = (0..12)
        .map(|level| {
            let number = 5 + level;
            let (body, resources) = if level < 11 {
                (
                    b"/X Do ".repeat(10),
                    format!("/Resources << /XObject << /X {} 0 R >> >>", number + 1),
                )
            } else {
                (b"0 0 m 100 100 l S ".to_vec(), String::new())
            };
            let dictionary =
                format!("/Type /XObject /Subtype /Form /BBox [0 0 200 200] {resources}");
            (number, pdf_stream(&dictionary, &body))
        })
        .collect();
    one_page_pdf(
        "<< /XObject << /X 5 0 R >> >>",
        pdf_stream("", b"/X Do"),
        forms,
    )
}

/// Structures that refer to themselves or nest without end, by name.
#[cfg(target_os = "linux")]
pub(super) fn pdf_cycles() -> Vec<(&'static str, Vec<u8>)> {
    let page_tree = pdf(&[
        (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
        (
            2,
            b"<< /Type /Pages /Kids [2 0 R 2 0 R] /Count 2 >>".to_vec(),
        ),
    ]);
    let self_form = one_page_pdf(
        "<< /XObject << /X 5 0 R >> >>",
        pdf_stream("", b"/X Do"),
        vec![(
            5,
            pdf_stream(
                "/Type /XObject /Subtype /Form /BBox [0 0 200 200] /Resources << /XObject << /X 5 0 R >> >>",
                b"/X Do",
            ),
        )],
    );
    // A stream whose length is itself, and two references that are each other.
    let references = one_page_pdf(
        "<< /XObject << /X 5 0 R >> >>",
        b"<< /Length 4 0 R >>\nstream\n/X Do\nendstream".to_vec(),
        vec![(5, b"6 0 R".to_vec()), (6, b"5 0 R".to_vec())],
    );
    // The cross-reference table names itself as the previous one.
    let mut previous = one_page_pdf("<< >>", pdf_stream("", b"q Q"), Vec::new());
    let at = previous
        .windows(6)
        .rposition(|window| window == b"\nxref\n")
        .expect("xref")
        + 1;
    let root = previous
        .windows(13)
        .rposition(|window| window == b"/Root 1 0 R >")
        .expect("trailer")
        + 12;
    previous.splice(root..root, format!("/Prev {at} ").into_bytes());
    let deep = [b"[".repeat(500_000), b"]".repeat(500_000)].concat();
    let deep_array = pdf(&[
        (
            1,
            [
                b"<< /Type /Catalog /Pages 2 0 R /Deep ".to_vec(),
                deep,
                b" >>".to_vec(),
            ]
            .concat(),
        ),
        (2, b"<< /Type /Pages /Kids [] /Count 0 >>".to_vec()),
    ]);
    let nested_dictionaries = format!("{}{}", "<< /A ".repeat(200_000), ">>".repeat(200_000));
    let deep_resources = one_page_pdf(&nested_dictionaries, pdf_stream("", b"q Q"), Vec::new());
    let deep_content = one_page_pdf(
        "<< >>",
        pdf_stream("/Filter /FlateDecode", &deflate([b"[".repeat(2_000_000)])),
        Vec::new(),
    );
    const DEPTH: usize = 50_000;
    let mut levels = vec![(1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec())];
    levels.extend((2..DEPTH).map(|n| {
        (
            n,
            format!("<< /Type /Pages /Kids [{} 0 R] /Count 1 >>", n + 1).into_bytes(),
        )
    }));
    levels.push((DEPTH, b"<< /Type /Page /MediaBox [0 0 200 200] >>".to_vec()));
    vec![
        ("page tree cycle", page_tree),
        ("form that draws itself", self_form),
        ("reference cycles", references),
        ("xref cycle", previous),
        ("deep array", deep_array),
        ("deep resources", deep_resources),
        ("deep content", deep_content),
        ("deep page tree", pdf(&levels)),
    ]
}
