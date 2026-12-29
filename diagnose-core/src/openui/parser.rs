use super::*;
use serde_json::Value;

fn label(value: &Value, limit: usize) -> Option<&str> {
    let s = value.as_str()?.trim();
    (!s.is_empty()
        && s.chars().count() <= limit
        && !s
            .chars()
            .any(|c| c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')))
    .then_some(s)
}
pub(super) fn labels(value: &Value, min: usize, max: usize) -> Option<Vec<String>> {
    let a = value.as_array()?;
    if !(min..=max).contains(&a.len()) {
        return None;
    }
    let mut out = Vec::new();
    for v in a {
        let s = label(v, 80)?.to_owned();
        if out.contains(&s) {
            return None;
        }
        out.push(s);
    }
    Some(out)
}
fn chart(args: &[Value], complete: bool) -> Option<Part> {
    let [kind, title, unit, series, rows] = args else {
        return None;
    };
    let mut part = Part {
        kind: match kind.as_str()? {
            "line" => Kind::Line,
            "bar" => Kind::Bar,
            "pie" => Kind::Pie,
            _ => return None,
        },
        text: label(title, 80)?.into(),
        unit: if unit == "" {
            String::new()
        } else {
            label(unit, 80)?.into()
        },
        series: labels(series, 1, 6)?,
        ..Default::default()
    };
    let pie = part.kind == Kind::Pie;
    let rows = rows.as_array()?;
    if rows.len() > 100 || (complete && rows.is_empty()) || (pie && part.series.len() != 1) {
        return None;
    }
    let mut total = 0.;
    for row in rows {
        let (key, values) = row.as_array()?.split_first()?;
        if values.len() != part.series.len() {
            return None;
        }
        let mut cells = Vec::new();
        for v in values {
            let n = v.as_f64()?;
            if !n.is_finite() || (pie && n < 0.) {
                return None;
            }
            total += n;
            cells.push(Some(v.to_string()));
        }
        part.rows.push(Row {
            label: label(key, 80)?.into(),
            values: cells,
        });
    }
    if pie {
        if !total.is_finite() || (complete && total <= 0.) {
            return None;
        }
        if total > 0. {
            for row in &mut part.rows {
                let n = row.values[0].as_deref()?.parse::<f64>().ok()?;
                row.values.push(Some((n / total * 100.).to_string()));
            }
            part.series.push("%".into());
        }
    }
    Some(part)
}

fn form(args: &[Value]) -> Option<Part> {
    let [title, fields] = args else { return None };
    let mut part = Part {
        kind: Kind::Form,
        text: label(title, 80)?.into(),
        ..Default::default()
    };
    let fields = fields.as_array()?;
    if !(1..=6).contains(&fields.len()) {
        return None;
    }
    for field in fields {
        let [ty, name, rule, choices] = field.as_array()?.as_slice() else {
            return None;
        };
        let name = label(name, 80)?;
        if part.fields.iter().any(|f| f.label == name) {
            return None;
        }
        let required = match rule.as_str()? {
            "required" => true,
            "optional" => false,
            _ => return None,
        };
        let kind = ty.as_str()?;
        let options = match kind {
            "text" | "number" => labels(choices, 0, 0)?,
            "single" | "multi" => labels(choices, 2, 8)?,
            _ => return None,
        };
        part.fields.push(DisplayField {
            kind: kind.into(),
            label: name.into(),
            required,
            options,
        });
    }
    Some(part)
}

fn button(args: &[Value], previous: &[Item]) -> Option<Part> {
    let [action, arg] = args else { return None };
    let action = action.as_str()?;
    let mut p = Part {
        kind: Kind::Button,
        action: action.into(),
        ..Default::default()
    };
    if action == "follow_up" {
        return Some(Part {
            text: label(arg, 200)?.into(),
            ..p
        });
    }
    let i = usize::try_from(arg.as_u64()?).ok()?.checked_sub(1)?;
    let source = &previous.get(i)?.part;
    let valid = match action {
        "data" => matches!(source.kind, Kind::Line | Kind::Pie | Kind::Bar),
        "details" => source.sampled,
        "resample" => matches!(source.kind, Kind::Metrics | Kind::Processes),
        _ => false,
    };
    p.target = i as u32 + 1;
    valid.then_some(p)
}

// Only JSON data is permitted in argument positions. Never evaluate expressions.
fn parse_args(raw: &str) -> Option<Vec<Value>> {
    serde_json::from_str(&format!("[{raw}]")).ok()
}

// A model may omit the opening bracket around the rows but still close it.
// Only regroup JSON arrays here. The normal chart validator checks every cell.
fn chart_with_missing_rows_opener(raw: &str) -> Option<Vec<Value>> {
    let mut args = parse_args(raw.trim_end().strip_suffix(']')?)?;
    if !args.get(4)?.as_array()?.first()?.is_string() {
        return None;
    }
    let rows = args.split_off(4);
    args.push(Value::Array(rows));
    Some(args)
}

fn component(
    name: &str,
    args: &[Value],
    previous: &[Item],
    complete: bool,
    sources: &Sources,
) -> Option<Item> {
    let part = match name {
        "GeneratedChart" => chart(args, complete)?,
        "Button" => button(args, previous)?,
        "Form" => form(args)?,
        _ => return sources.bind(name, args),
    };
    Some(Item::plain(part))
}

// Return the first delimiter outside a quoted JSON string or nested array.
fn boundary(s: &str) -> Option<usize> {
    let (mut depth, mut quoted, mut escape) = (0usize, false, false);
    for (i, c) in s.bytes().enumerate() {
        if escape {
            escape = false;
            continue;
        }
        if quoted && c == b'\\' {
            escape = true;
            continue;
        }
        if c == b'"' {
            quoted = !quoted;
            continue;
        }
        if quoted {
            continue;
        }
        match c {
            b'[' => depth += 1,
            b']' if depth > 0 => depth -= 1,
            b')' if depth == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

// A row is visible only once its own closing bracket has arrived.
fn partial_chart(s: &str) -> Option<Vec<Value>> {
    let (mut depth, mut quoted, mut escape, mut end) = (0usize, false, false, None);
    let mut arrays = 0;
    for (i, c) in s.bytes().enumerate() {
        if escape {
            escape = false;
            continue;
        }
        if quoted && c == b'\\' {
            escape = true;
            continue;
        }
        if c == b'"' {
            quoted = !quoted;
            continue;
        }
        if quoted {
            continue;
        }
        if c == b'[' {
            if depth == 0 {
                arrays += 1;
                if arrays == 2 {
                    end = Some(i + 1)
                }
            }
            depth += 1;
        } else if c == b']' {
            depth = depth.checked_sub(1)?;
            if depth == 1 && arrays == 2 {
                end = Some(i + 1)
            }
        }
    }
    parse_args(&format!("{}]", &s[..end?]))
}
pub(super) fn parse(line: &str, finished: bool, sources: &Sources) -> Option<Vec<Item>> {
    let mut s = line;
    for token in ["root", "=", "Stack", "(", "["] {
        s = s.trim_start().strip_prefix(token)?;
    }
    let mut out = Vec::new();
    loop {
        if out.len() == 4 {
            return None;
        }
        let Some((name, tail)) = s.split_once('(') else {
            return (!finished).then_some(out);
        };
        let name = name.trim();
        let Some(end) = boundary(tail) else {
            if finished {
                return None;
            }
            if name == "GeneratedChart"
                && let Some(args) = partial_chart(tail)
            {
                if let Some(mut part) = component(name, &args, &out, false, sources) {
                    part.partial = true;
                    out.push(part)
                } else {
                    out.push(Item::default())
                }
            }
            return Some(out);
        };
        let raw = &tail[..end];
        let item = parse_args(raw)
            .or_else(|| match name {
                "GeneratedChart" => chart_with_missing_rows_opener(raw),
                _ => None,
            })
            .and_then(|a| component(name, &a, &out, true, sources))
            .unwrap_or_default();
        out.push(item);
        s = tail[end + 1..].trim_start();
        if let Some(next) = s.strip_prefix(',') {
            s = next;
            continue;
        }
        if s.strip_prefix(']')
            .and_then(|s| s.trim_start().strip_prefix(')'))
            .is_some_and(|s| s.trim().is_empty())
            || !finished
        {
            return Some(out);
        }
        return None;
    }
}
