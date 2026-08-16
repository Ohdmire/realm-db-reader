//! Dump the full contents of a Realm file to stdout.

use realm_db_reader::{Group, Realm};
use std::io::Write;

fn dump(group: &Group) -> std::io::Result<()> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for i in 0..group.table_count() {
        let name = group.get_table_name(i);
        let table = match group.get_table(i) {
            Ok(t) => t,
            Err(e) => {
                writeln!(out, "== table {i}: {name} <error: {e}>")?;
                continue;
            }
        };
        let rows = match table.row_count() {
            Ok(r) => r,
            Err(e) => {
                writeln!(out, "== table {i}: {name} <error: {e}>")?;
                continue;
            }
        };
        writeln!(out, "== table {i}: {name} ({rows} rows)")?;
        for row_idx in 0..rows {
            match table.get_row(row_idx) {
                Ok(row) => writeln!(out, "  [{row_idx}] {row:?}")?,
                Err(e) => writeln!(out, "  [{row_idx}] <error: {e}>")?,
            }
        }
    }
    Ok(())
}

fn main() {
    let path = std::env::args().nth(1).expect("usage: dump <file.realm>");
    let realm = Realm::open(&path).unwrap();
    let group = realm.into_group().unwrap();
    dump(&group).unwrap();
}
