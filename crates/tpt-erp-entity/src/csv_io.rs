//! CSV import and export for entities.
//!
//! Columns come from [`EntityTable::openapi_fields`], so the header and the types match the
//! entity's OpenAPI description. Export writes one row per entity, with values in JSON form
//! (nested values are written as JSON text). Import parses each cell by its field type,
//! deserializes the row into the entity, and runs the entity's validators. Import does not stamp
//! audit fields: the caller decides whether to stamp them, as the API does on create.
//!
//! The parser follows RFC 4180: quoted fields may contain commas, doubled quotes, and newlines.

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Number, Value};

use crate::entity::EntityTable;
use crate::openapi::OpenApiField;
use crate::validation::Validatable;

/// Errors from CSV export or import.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CsvError {
    /// The text is not well-formed CSV (for example an unterminated quoted field).
    #[error("malformed CSV: {0}")]
    Malformed(String),
    /// A column name does not match any field of the entity.
    #[error("unknown column `{0}`")]
    UnknownColumn(String),
    /// A row could not be read into the entity. `row` is the 1-based line of the row.
    #[error("row {row}: {message}")]
    Row { row: usize, message: String },
}

/// Split CSV text into records of fields (RFC 4180). Blank lines are skipped. A trailing
/// newline does not add an empty record.
pub fn parse_records(text: &str) -> Result<Vec<Vec<String>>, CsvError> {
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    let mut line = 1usize;

    while let Some(c) = chars.next() {
        if in_quotes {
            match c {
                '"' => {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        field.push('"');
                    } else {
                        in_quotes = false;
                    }
                }
                '\n' => {
                    line += 1;
                    field.push('\n');
                }
                other => field.push(other),
            }
        } else {
            match c {
                '"' if field.is_empty() => in_quotes = true,
                ',' => record.push(std::mem::take(&mut field)),
                '\r' => {}
                '\n' => {
                    record.push(std::mem::take(&mut field));
                    if !(record.len() == 1 && record[0].is_empty()) {
                        records.push(std::mem::take(&mut record));
                    }
                    record.clear();
                    line += 1;
                }
                other => field.push(other),
            }
        }
    }
    if in_quotes {
        return Err(CsvError::Malformed(format!(
            "unterminated quoted field, starting near line {line}"
        )));
    }
    if !field.is_empty() || !record.is_empty() {
        record.push(field);
        if !(record.len() == 1 && record[0].is_empty()) {
            records.push(record);
        }
    }
    Ok(records)
}

/// Quote a cell when it contains a delimiter, a quote, or a line break.
fn escape(cell: &str) -> String {
    if cell.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", cell.replace('"', "\"\""))
    } else {
        cell.to_string()
    }
}

/// Render rows (JSON objects keyed by field name) as CSV, with columns in `fields` order.
pub fn write_csv(fields: &[OpenApiField], rows: &[Value]) -> String {
    let mut out = String::new();
    let header: Vec<String> = fields.iter().map(|f| escape(f.name)).collect();
    out.push_str(&header.join(","));
    out.push('\n');
    for row in rows {
        let cells: Vec<String> = fields
            .iter()
            .map(|f| {
                let cell = match row.get(f.name) {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                };
                escape(&cell)
            })
            .collect();
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

/// Convert one CSV cell to a JSON value using the field's declared type.
fn cell_value(field: &OpenApiField, cell: &str) -> Result<Value, String> {
    if cell.is_empty() {
        // An empty cell is a missing value, except for a required string, where it stays
        // empty so the entity's validators can reject it.
        return Ok(if field.required && field.json_type == Some("string") {
            Value::String(String::new())
        } else {
            Value::Null
        });
    }
    match field.json_type {
        Some("integer") => cell
            .parse::<i64>()
            .map(Value::from)
            .map_err(|_| format!("`{cell}` is not an integer for `{}`", field.name)),
        Some("number") => {
            let n: f64 = cell
                .parse()
                .map_err(|_| format!("`{cell}` is not a number for `{}`", field.name))?;
            Number::from_f64(n)
                .map(Value::Number)
                .ok_or_else(|| format!("`{cell}` is not a finite number for `{}`", field.name))
        }
        Some("boolean") => match cell.to_ascii_lowercase().as_str() {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => Err(format!(
                "`{cell}` is not true or false for `{}`",
                field.name
            )),
        },
        Some("string") => Ok(Value::String(cell.to_string())),
        // Types without a declared JSON type (for example decimals) may be written as JSON.
        _ => Ok(serde_json::from_str(cell).unwrap_or_else(|_| Value::String(cell.to_string()))),
    }
}

/// Parse CSV text into JSON objects keyed by field name, typed by each field's declared type.
pub fn read_csv_objects(
    fields: &[OpenApiField],
    text: &str,
) -> Result<Vec<Map<String, Value>>, CsvError> {
    let records = parse_records(text)?;
    let Some((header, body)) = records.split_first() else {
        return Ok(Vec::new());
    };
    let columns: Vec<&OpenApiField> = header
        .iter()
        .map(|name| {
            fields
                .iter()
                .find(|f| f.name == name.as_str())
                .ok_or_else(|| CsvError::UnknownColumn(name.clone()))
        })
        .collect::<Result<_, _>>()?;

    let mut out = Vec::with_capacity(body.len());
    for (i, record) in body.iter().enumerate() {
        // Header is line 1, so the first body record is line 2.
        let row = i + 2;
        if record.len() != columns.len() {
            return Err(CsvError::Row {
                row,
                message: format!("expected {} cells, found {}", columns.len(), record.len()),
            });
        }
        let mut obj = Map::new();
        for (field, cell) in columns.iter().zip(record) {
            let value =
                cell_value(field, cell).map_err(|message| CsvError::Row { row, message })?;
            obj.insert(field.name.to_string(), value);
        }
        out.push(obj);
    }
    Ok(out)
}

/// Export entities as CSV, one row each, with columns from the entity's OpenAPI fields.
pub fn export_csv<E: EntityTable + Serialize>(rows: &[E]) -> Result<String, CsvError> {
    let values = rows
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| CsvError::Malformed(e.to_string()))?;
    Ok(write_csv(&E::openapi_fields(), &values))
}

/// Import entities from CSV. Each row is read into `E` and validated, and the first failing row
/// is reported with its line number.
pub fn import_csv<E>(text: &str) -> Result<Vec<E>, CsvError>
where
    E: EntityTable + DeserializeOwned + Validatable,
{
    let fields = E::openapi_fields();
    let objects = read_csv_objects(&fields, text)?;
    objects
        .into_iter()
        .enumerate()
        .map(|(i, obj)| {
            let row = i + 2;
            let entity: E =
                serde_json::from_value(Value::Object(obj)).map_err(|e| CsvError::Row {
                    row,
                    message: e.to_string(),
                })?;
            entity.validate().map_err(|e| CsvError::Row {
                row,
                message: e.to_string(),
            })?;
            Ok(entity)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields() -> Vec<OpenApiField> {
        vec![
            OpenApiField {
                name: "name",
                json_type: Some("string"),
                format: None,
                required: true,
                filterable: true,
            },
            OpenApiField {
                name: "qty",
                json_type: Some("integer"),
                format: None,
                required: true,
                filterable: true,
            },
            OpenApiField {
                name: "note",
                json_type: Some("string"),
                format: None,
                required: false,
                filterable: true,
            },
            OpenApiField {
                name: "ok",
                json_type: Some("boolean"),
                format: None,
                required: false,
                filterable: true,
            },
        ]
    }

    #[test]
    fn parser_handles_quotes_commas_and_newlines() {
        let text = "a,b\n\"x, y\",\"he said \"\"hi\"\"\"\n\"line\nbreak\",z\n";
        let records = parse_records(text).unwrap();
        assert_eq!(records[0], ["a", "b"]);
        assert_eq!(records[1], ["x, y", "he said \"hi\""]);
        assert_eq!(records[2], ["line\nbreak", "z"]);
    }

    #[test]
    fn parser_accepts_crlf_and_skips_blank_lines() {
        let records = parse_records("a,b\r\n\r\n1,2\r\n").unwrap();
        assert_eq!(records, vec![vec!["a", "b"], vec!["1", "2"]]);
    }

    #[test]
    fn unterminated_quote_is_malformed() {
        assert!(matches!(
            parse_records("a\n\"open"),
            Err(CsvError::Malformed(_))
        ));
    }

    #[test]
    fn export_then_import_round_trips_typed_cells() {
        let rows = vec![
            json!({ "name": "widget, large", "qty": 3, "note": null, "ok": true }),
            json!({ "name": "say \"hi\"", "qty": -7, "note": "line\nbreak", "ok": false }),
        ];
        let text = write_csv(&fields(), &rows);
        let back = read_csv_objects(&fields(), &text).unwrap();
        assert_eq!(back[0]["name"], "widget, large");
        assert_eq!(back[0]["qty"], 3);
        assert_eq!(back[0]["note"], Value::Null);
        assert_eq!(back[1]["name"], "say \"hi\"");
        assert_eq!(back[1]["note"], "line\nbreak");
        assert_eq!(back[1]["ok"], false);
    }

    #[test]
    fn bad_cells_are_reported_with_their_line() {
        let err = read_csv_objects(&fields(), "name,qty\nwidget,lots\n").unwrap_err();
        assert!(matches!(err, CsvError::Row { row: 2, .. }), "{err:?}");
    }

    #[test]
    fn unknown_columns_and_short_rows_are_rejected() {
        assert_eq!(
            read_csv_objects(&fields(), "name,colour\na,red\n").unwrap_err(),
            CsvError::UnknownColumn("colour".into())
        );
        assert!(matches!(
            read_csv_objects(&fields(), "name,qty\nonly-one\n"),
            Err(CsvError::Row { row: 2, .. })
        ));
    }

    #[test]
    fn empty_required_string_stays_empty_for_validation() {
        let objects = read_csv_objects(&fields(), "name,qty\n,4\n").unwrap();
        assert_eq!(objects[0]["name"], "");
        assert_eq!(objects[0]["qty"], 4);
    }

    use serde_json::json;
}
