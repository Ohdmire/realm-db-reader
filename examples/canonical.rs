//! Canonical JSON dump of a Realm file, matching the format emitted by the
//! C++ `verify.cpp` ground-truth dumper built against the official realm-core.

use realm_db_reader::{Group, Realm, Value};

fn escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.bytes() {
        match c {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(c as char),
            _ => out.push_str(&format!("\\u{c:04x}")),
        }
    }
    out
}

fn value_json(v: &Value, group: &Group) -> String {
    match v {
        Value::None => "null".into(),
        Value::Int(i) => format!("{i}"),
        Value::Bool(b) => format!("{b}"),
        Value::String(s) => format!("\"{}\"", escape(s)),
        Value::Timestamp(ts) => {
            format!("{{\"s\":{},\"n\":{}}}", ts.timestamp(), ts.timestamp_subsec_nanos())
        }
        Value::Float(f) => format!("{{\"f\":\"{f:.9}\"}}"),
        Value::Double(d) => format!("{{\"d\":\"{d:.17}\"}}"),
        Value::Uuid(u) => format!("\"{}\"", u.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        Value::ObjectId(o) => format!("\"{}\"", o.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        Value::Link(l) => link_json(l, group),
        Value::LinkList(links) => {
            let items: Vec<String> = links.iter().map(|l| link_json(l, group)).collect();
            format!("[{}]", items.join(","))
        }
        Value::List(values) => {
            let items: Vec<String> = values.iter().map(|v| value_json(v, group)).collect();
            format!("[{}]", items.join(","))
        }
        other => format!("\"<{other:?}>\""),
    }
}

fn link_json(l: &realm_db_reader::Link, group: &Group) -> String {
    if l.target_table_number == usize::MAX || l.row_number == usize::MAX {
        return "null".into();
    }
    let name = group.get_table_name(l.target_table_number);
    format!("{{\"t\":\"{}\",\"r\":{}}}", escape(name), l.row_number)
}

fn main() {
    let path = std::env::args().nth(1).expect("usage: canonical <file.realm>");
    let realm = Realm::open(&path).unwrap();
    let group = realm.into_group().unwrap();

    for t in 0..group.table_count() {
        let table = group.get_table(t).unwrap();
        let name = group.get_table_name(t).to_string();
        let rows = table.row_count().unwrap();

        for r in 0..rows {
            let row = table.get_row(r).unwrap();
            let cols: Vec<String> = row
                .entries()
                .map(|(name, value)| {
                    format!("\"{}\":{}", escape(name), value_json(value, &group))
                })
                .collect();
            println!("{{\"table\":\"{name}\",\"row\":{r},\"cols\":{{{}}}}}", cols.join(","));
        }
    }
}
