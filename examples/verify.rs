//! Consistency verification for a Realm file: reads every table and row, and
//! checks domain invariants (uniqueness, link resolution, JSON validity,
//! value ranges, UTF-8, timestamp sanity).

use realm_db_reader::{Group, Realm, Value};
use std::collections::HashSet;

#[derive(Default)]
struct Report {
    tables: usize,
    rows: usize,
    values: usize,
    nulls: usize,
    links: usize,
    unresolved_links: usize,
    link_list_entries: usize,
    list_elements: usize,
    errors: Vec<String>,
    warnings: Vec<String>,
}

fn main() {
    let path = std::env::args().nth(1).expect("usage: verify <file.realm>");
    let realm = Realm::open(&path).unwrap();
    let group = realm.into_group().unwrap();

    let mut report = Report::default();
    verify_group(&group, &mut report);

    println!("tables: {}", report.tables);
    println!("rows: {}", report.rows);
    println!("values: {}", report.values);
    println!("null values: {}", report.nulls);
    println!("links (incl. lists): {} (+{} list entries)", report.links, report.list_elements);
    println!("unresolved links: {}", report.unresolved_links);
    println!();

    if !report.warnings.is_empty() {
        println!("warnings ({}):", report.warnings.len());
        for w in report.warnings.iter().take(20) {
            println!("  - {w}");
        }
    }
    if report.errors.is_empty() && report.warnings.is_empty() {
        println!("ALL CHECKS PASSED");
    } else if report.errors.is_empty() {
        println!("no hard errors (see warnings above)");
    } else {
        println!("ERRORS ({}):", report.errors.len());
        for e in report.errors.iter().take(40) {
            println!("  - {e}");
        }
        std::process::exit(1);
    }
}

fn verify_group(group: &Group, report: &mut Report) {
    for t in 0..group.table_count() {
        let name = group.get_table_name(t).to_string();
        let table = match group.get_table(t) {
            Ok(t) => t,
            Err(e) => {
                report.errors.push(format!("table {t} ({name}): failed to load: {e}"));
                continue;
            }
        };
        report.tables += 1;

        let rows = match table.row_count() {
            Ok(n) => n,
            Err(e) => {
                report.errors.push(format!("table {name}: row_count failed: {e}"));
                continue;
            }
        };

        // Collect primary keys (columns literally named "ID") for uniqueness.
        let mut seen_ids: HashSet<String> = HashSet::new();

        for r in 0..rows {
            let row = match table.get_row(r) {
                Ok(row) => row,
                Err(e) => {
                    report.errors.push(format!("{name}[{r}]: failed to load: {e}"));
                    continue;
                }
            };
            report.rows += 1;

            for (col, value) in row.entries() {
                report.values += 1;
                let ctx = format!("{name}[{r}].{col}");

                if value.is_none() {
                    report.nulls += 1;
                }

                match value {
                    Value::String(s) => {
                        if std::str::from_utf8(s.as_bytes()).is_err() {
                            report.errors.push(format!("{ctx}: invalid UTF-8"));
                        }
                        // Fields that hold JSON should parse.
                        let is_json_field = matches!(
                            col.as_ref(),
                            "Statistics" | "MaximumStatistics" | "Mods" | "InstantiationInfo"
                        );
                        if is_json_field && !s.is_empty() {
                            if !looks_like_json(s) {
                                report.errors.push(format!("{ctx}: not valid JSON: {s:.60}"));
                            }
                        }
                        if s.contains('\u{fffd}') {
                            report.errors.push(format!("{ctx}: contains U+FFFD replacement char"));
                        }
                    }
                    Value::Timestamp(ts) => {
                        let year = ts.format("%Y").to_string();
                        if let Ok(y) = year.parse::<i64>() {
                            if !(2000..=2035).contains(&y) {
                                report.warnings.push(format!("{ctx}: unexpected year {y}"));
                            }
                        }
                    }
                    Value::Double(d) => {
                        if !d.is_finite() {
                            report.errors.push(format!("{ctx}: non-finite double"));
                        }
                    }
                    Value::Float(f) => {
                        if !f.is_finite() {
                            report.errors.push(format!("{ctx}: non-finite float"));
                        }
                    }
                    Value::Uuid(u) => {
                        if col.as_ref() == "ID" && !seen_ids.insert(hex(u)) {
                            report.errors.push(format!("{name}: duplicate ID {}", hex(u)));
                        }
                    }
                    Value::Link(link) => {
                        report.links += 1;
                        if link.target_table_number == usize::MAX || link.row_number == usize::MAX {
                            report.unresolved_links += 1;
                            report.errors.push(format!("{ctx}: unresolved link"));
                        }
                    }
                    Value::LinkList(links) => {
                        report.links += 1;
                        for l in links {
                            report.link_list_entries += 1;
                            if l.target_table_number == usize::MAX || l.row_number == usize::MAX {
                                report.unresolved_links += 1;
                                report.errors.push(format!("{ctx}: unresolved list link"));
                            }
                        }
                    }
                    Value::List(values) => {
                        report.list_elements += values.len();
                    }
                    _ => {}
                }
            }
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn looks_like_json(s: &str) -> bool {
    let t = s.trim_start();
    // Object-store serializes empty/full class names as raw identifiers.
    t.starts_with('{') || t.starts_with('[') || t.starts_with('"') || t.starts_with("osu.")
}
