//! A small RFC 4180 CSV parser for copy steps on engines without a native
//! CSV bulk path. Unlike most CSV readers, it tells a quoted empty field
//! (`""`, an empty string) from an unquoted one (which can mean `NULL`).

use crate::package::format::CopyStep;

/// One record: the line it starts on, and its fields (`None` is `NULL`).
#[derive(Debug, PartialEq)]
pub(crate) struct Record {
    pub line: usize,
    pub fields: Vec<Option<String>>,
}

fn single_char(name: &str, value: &str) -> Result<char, String> {
    let mut chars = value.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Ok(c),
        _ => Err(format!("{name} must be a single character, not {value:?}")),
    }
}

/// The data rows of a copy step's file: the header, if any, is skipped, and
/// every row must have one field per column.
pub(crate) fn rows(step: &CopyStep, data: &[u8]) -> Result<Vec<Record>, String> {
    let text = std::str::from_utf8(data).map_err(|e| format!("{} isn't UTF-8: {e}", step.file))?;
    let delimiter = single_char("delimiter", &step.delimiter)?;
    let quote = single_char("quote", &step.quote)?;
    let mut records = parse(text, delimiter, quote, &step.null)
        .map_err(|(line, message)| format!("{} line {line}: {message}", step.file))?;
    if step.header && !records.is_empty() {
        records.remove(0);
    }
    for record in &records {
        if record.fields.len() != step.columns.len() {
            return Err(format!(
                "{} line {}: {} fields, but {} columns",
                step.file,
                record.line,
                record.fields.len(),
                step.columns.len()
            ));
        }
    }
    Ok(records)
}

pub(crate) fn parse(
    text: &str,
    delimiter: char,
    quote: char,
    null: &str,
) -> Result<Vec<Record>, (usize, String)> {
    let mut records = Vec::new();
    let mut chars = text.chars().peekable();
    let mut line = 1;
    while chars.peek().is_some() {
        let start = line;
        let mut fields = Vec::new();
        loop {
            let mut value = String::new();
            let quoted = chars.peek() == Some(&quote);
            if quoted {
                chars.next();
                loop {
                    match chars.next() {
                        None => return Err((start, "unterminated quoted field".to_string())),
                        Some(c) if c == quote => {
                            if chars.peek() == Some(&quote) {
                                chars.next();
                                value.push(quote);
                            } else {
                                break;
                            }
                        }
                        Some(c) => {
                            if c == '\n' {
                                line += 1;
                            }
                            value.push(c);
                        }
                    }
                }
            }
            while let Some(&c) = chars.peek() {
                if c == delimiter || c == '\n' || c == '\r' {
                    break;
                }
                if quoted {
                    return Err((line, format!("`{c}` after a quoted field")));
                }
                if c == quote {
                    return Err((line, "quote inside an unquoted field".to_string()));
                }
                value.push(c);
                chars.next();
            }
            fields.push(if !quoted && value == null {
                None
            } else {
                Some(value)
            });
            match chars.next() {
                Some(c) if c == delimiter => {}
                Some('\r') => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    line += 1;
                    break;
                }
                Some('\n') => {
                    line += 1;
                    break;
                }
                _ => break,
            }
        }
        records.push(Record {
            line: start,
            fields,
        });
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(text: &str) -> Vec<Vec<Option<String>>> {
        parse(text, ',', '"', "")
            .unwrap()
            .into_iter()
            .map(|r| r.fields)
            .collect()
    }

    fn s(v: &str) -> Option<String> {
        Some(v.to_string())
    }

    #[test]
    fn quoted_empty_is_not_null() {
        assert_eq!(fields("a,,\"\"\n"), vec![vec![s("a"), None, s("")]]);
    }

    #[test]
    fn quotes_hold_delimiters_quotes_and_newlines() {
        assert_eq!(
            fields("\"x, y\",\"say \"\"hi\"\"\",\"two\r\nlines\"\r\nz,1,2"),
            vec![
                vec![s("x, y"), s("say \"hi\""), s("two\r\nlines")],
                vec![s("z"), s("1"), s("2")],
            ]
        );
    }

    #[test]
    fn null_marker_applies_to_unquoted_fields_only() {
        let rows: Vec<_> = parse("NULL,\"NULL\"\n", ',', '"', "NULL")
            .unwrap()
            .into_iter()
            .map(|r| r.fields)
            .collect();
        assert_eq!(rows, vec![vec![None, s("NULL")]]);
    }

    #[test]
    fn records_start_lines_and_errors() {
        let records = parse("a\n\"b\nc\"\nd", ',', '"', "").unwrap();
        assert_eq!(
            records.iter().map(|r| r.line).collect::<Vec<_>>(),
            vec![1, 2, 4]
        );
        assert_eq!(parse("\"open\n", ',', '"', "").unwrap_err().0, 1);
        assert!(parse("\"a\"b\n", ',', '"', "").is_err());
    }

    #[test]
    fn other_delimiters_and_quotes() {
        let rows: Vec<_> = parse("'a;b';c\n", ';', '\'', "")
            .unwrap()
            .into_iter()
            .map(|r| r.fields)
            .collect();
        assert_eq!(rows, vec![vec![s("a;b"), s("c")]]);
    }
}
