use std::io::{self, BufWriter, Write};

use rusqlite::types::Value as Sql;
use rusqlite::{Connection, ToSql};
use serde_json::{Map, Value};

use crate::error::Result;

pub struct Rows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Sql>>,
}

pub fn query(conn: &Connection, sql: &str, args: &[&dyn ToSql]) -> Result<Rows> {
    let mut stmt = conn.prepare(sql)?;
    let columns: Vec<String> = stmt.column_names().map(str::to_owned).collect();
    let n = columns.len();
    let rows = stmt
        .query_map(args, |r| (0..n).map(|i| r.get::<_, Sql>(i)).collect())?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Rows { columns, rows })
}

const MAX_WIDTH: usize = 60;

fn text(v: &Sql) -> String {
    match v {
        Sql::Null => String::new(),
        Sql::Integer(i) => i.to_string(),
        Sql::Real(f) => f.to_string(),
        Sql::Text(s) => s.clone(),
        Sql::Blob(b) => format!("<{} bytes>", b.len()),
    }
}

fn clip(s: String) -> String {
    let s = if s.contains(['\n', '\r', '\t']) {
        s.replace(['\n', '\r', '\t'], " ")
    } else {
        s
    };
    if s.chars().count() <= MAX_WIDTH {
        return s;
    }
    let mut out: String = s.chars().take(MAX_WIDTH - 3).collect();
    out.push_str("...");
    out
}

/// Lines of left-aligned columns three spaces apart, for rows that may be shorter than others.
pub fn columns(rows: &[Vec<String>]) -> Vec<String> {
    let mut width = Vec::new();
    for row in rows {
        for (i, c) in row.iter().enumerate() {
            if width.len() <= i {
                width.push(0);
            }
            width[i] = width[i].max(c.chars().count());
        }
    }
    rows.iter()
        .map(|row| {
            let line: Vec<String> = row
                .iter()
                .enumerate()
                .map(|(i, c)| format!("{c:<w$}", w = width[i]))
                .collect();
            line.join("   ").trim_end().to_owned()
        })
        .collect()
}

/// Aligned columns; numbers right-aligned; values longer than 60 characters are clipped
/// (use JSON output for full values).
pub fn table(r: &Rows) {
    let cells: Vec<Vec<String>> = r
        .rows
        .iter()
        .map(|row| row.iter().map(|v| clip(text(v))).collect())
        .collect();
    let ncols = r.columns.len();
    let mut width: Vec<usize> = r.columns.iter().map(|c| c.chars().count()).collect();
    let mut numeric = vec![true; ncols];
    for row in &cells {
        for (i, c) in row.iter().enumerate() {
            width[i] = width[i].max(c.chars().count());
            if !c.is_empty() && c.parse::<f64>().is_err() {
                numeric[i] = false;
            }
        }
    }

    let mut out = BufWriter::new(io::stdout().lock());
    let line = |vals: &[String], out: &mut BufWriter<io::StdoutLock>| -> io::Result<()> {
        let mut s = String::new();
        for (i, v) in vals.iter().enumerate() {
            if i > 0 {
                s.push_str("  ");
            }
            let pad = " ".repeat(width[i] - v.chars().count());
            if numeric[i] {
                s.push_str(&pad);
                s.push_str(v);
            } else {
                s.push_str(v);
                s.push_str(&pad);
            }
        }
        writeln!(out, "{}", s.trim_end())
    };
    let rule: Vec<String> = width.iter().map(|w| "-".repeat(*w)).collect();
    let _ = (|| -> io::Result<()> {
        line(&r.columns, &mut out)?;
        line(&rule, &mut out)?;
        for row in &cells {
            line(row, &mut out)?;
        }
        if cells.is_empty() {
            writeln!(out, "(no rows)")?;
        }
        out.flush()
    })();
}

/// One JSON object per row, in an array. Values are never clipped.
pub fn json(r: &Rows) {
    let rows: Vec<Value> =
        r.rows
            .iter()
            .map(|row| {
                let obj: Map<String, Value> =
                    r.columns
                        .iter()
                        .zip(row)
                        .map(|(c, v)| {
                            let v = match v {
                                Sql::Null => Value::Null,
                                Sql::Integer(i) => (*i).into(),
                                Sql::Real(f) => serde_json::Number::from_f64(*f)
                                    .map_or(Value::Null, Value::Number),
                                Sql::Text(s) => s.clone().into(),
                                Sql::Blob(b) => format!("<{} bytes>", b.len()).into(),
                            };
                            (c.clone(), v)
                        })
                        .collect();
                Value::Object(obj)
            })
            .collect();
    let mut out = BufWriter::new(io::stdout().lock());
    let _ = serde_json::to_writer_pretty(&mut out, &rows);
    let _ = writeln!(out);
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_line_up_and_short_rows_leave_no_trailing_space() {
        let row = |c: &[&str]| c.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            columns(&[
                row(&["Vanguard", "3 accounts", "nothing new", "13 holdings"]),
                row(&["U.S. Bank", "1 account", "2 new", ""]),
                row(&["Bank", "failed"]),
            ]),
            [
                "Vanguard    3 accounts   nothing new   13 holdings",
                "U.S. Bank   1 account    2 new",
                "Bank        failed",
            ]
        );
    }
}
