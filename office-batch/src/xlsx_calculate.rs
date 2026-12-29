//! In-process evaluation of the admitted formula AST. Dependencies are sorted
//! before evaluation. Neither old caches nor text cells are parsed as formulas.
use crate::{
    ooxml_package::{self, PackageResult},
    xlsx_formula_inventory::Inventory,
    xlsx_insert,
    xlsx_native_inputs::{self, Value},
    xlsx_native_merge, xlsx_native_preflight,
    xlsx_result::Scalar,
    xlsx_workbook_result::CalculationReadback,
};
use desk_diagnose_core::spreadsheet_formula::{
    BinaryOp as B, CellRef, FORMULA_LOCALE_V1, FormulaExpr as Expr, FormulaFunction as F, UnaryOp,
    validate_formula_patch,
};
use std::collections::{BTreeMap, VecDeque};

type Cell = (usize, u32, u32);
type Values = BTreeMap<Cell, Scalar>;
const MAX_VISITS: usize = 250_000;
const MAX_EDGES: usize = 65_536;
const MAX_CHAIN: usize = 256;

fn sheet_id(names: &[String], name: &str) -> PackageResult<usize> {
    names
        .iter()
        .position(|item| item == name)
        .ok_or_else(|| "sheet name must match exactly".into())
}

fn coordinate(names: &[String], current: usize, reference: &CellRef) -> PackageResult<Cell> {
    let sheet = reference
        .sheet
        .as_deref()
        .map(|s| sheet_id(names, s))
        .transpose()?
        .unwrap_or(current);
    Ok((sheet, reference.row, u32::from(reference.column)))
}

fn referenced(
    expr: &Expr,
    names: &[String],
    current: usize,
    remaining: &mut usize,
    out: &mut Vec<Cell>,
) -> PackageResult<()> {
    match expr {
        Expr::Cell { reference } => {
            *remaining = remaining
                .checked_sub(1)
                .ok_or("workbook reference budget exceeded")?;
            out.push(coordinate(names, current, reference)?);
        }
        Expr::Range { start, end } => {
            let (sheet, r, c) = coordinate(names, current, start)?;
            let (other, last, col) = coordinate(names, current, end)?;
            if sheet != other || last < r || col < c {
                return Err("unsupported range order".into());
            }
            let count = u64::from(last - r + 1) * u64::from(col - c + 1);
            *remaining = remaining
                .checked_sub(usize::try_from(count)?)
                .ok_or("workbook range budget exceeded")?;
            for row in r..=last {
                for column in c..=col {
                    out.push((sheet, row, column));
                }
            }
        }
        Expr::Unary { value, .. } => referenced(value, names, current, remaining, out)?,
        Expr::Binary { left, right, .. } => {
            referenced(left, names, current, remaining, out)?;
            referenced(right, names, current, remaining, out)?;
        }
        Expr::Function { args, .. } => {
            for arg in args {
                referenced(arg, names, current, remaining, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn number(n: f64) -> PackageResult<Scalar> {
    if !n.is_finite() || n.is_subnormal() || n.abs() > 999_999_999_999_999.0 {
        return Err("unsupported numeric precision or overflow".into());
    }
    Ok(Scalar::Number(n))
}

fn numeric(s: Scalar) -> PackageResult<f64> {
    match s {
        Scalar::Number(n) => Ok(n),
        _ => Err("implicit type conversion is unsupported".into()),
    }
}

struct Eval<'a> {
    names: &'a [String],
    sheet: usize,
    values: &'a Values,
}

impl Eval<'_> {
    fn at(&self, reference: &CellRef) -> PackageResult<Cell> {
        coordinate(self.names, self.sheet, reference)
    }

    fn eval(&self, expr: &Expr) -> PackageResult<Scalar> {
        match expr {
            Expr::Number { canonical } => {
                if canonical
                    .trim_start_matches('0')
                    .chars()
                    .filter(char::is_ascii_digit)
                    .count()
                    > 15
                {
                    return Err("literal exceeds supported precision".into());
                }
                number(canonical.parse()?)
            }
            Expr::Boolean { value } => Ok(Scalar::Boolean(*value)),
            Expr::Cell { reference } => match self.values.get(&self.at(reference)?) {
                Some(Scalar::Text(_)) => Err("text formula results are unsupported".into()),
                Some(v) => Ok(v.clone()),
                None => number(0.0),
            },
            Expr::Range { .. } => Err("ranges require an aggregate function".into()),
            Expr::Unary { op, value } => {
                let n = numeric(self.eval(value)?)?;
                number(if *op == UnaryOp::Minus { -n } else { n })
            }
            Expr::Binary { op, left, right } => {
                let a = numeric(self.eval(left)?)?;
                let b = numeric(self.eval(right)?)?;
                match op {
                    B::Add => number(a + b),
                    B::Subtract => number(a - b),
                    B::Multiply => number(a * b),
                    B::Divide if b != 0.0 => number(a / b),
                    B::Power if b.fract() == 0.0 && b.abs() <= 32.0 && (a != 0.0 || b > 0.0) => {
                        number(a.powi(b as i32))
                    }
                    B::Equal => Ok(Scalar::Boolean(a == b)),
                    B::NotEqual => Ok(Scalar::Boolean(a != b)),
                    B::Less => Ok(Scalar::Boolean(a < b)),
                    B::LessOrEqual => Ok(Scalar::Boolean(a <= b)),
                    B::Greater => Ok(Scalar::Boolean(a > b)),
                    B::GreaterOrEqual => Ok(Scalar::Boolean(a >= b)),
                    _ => Err("division by zero or unsupported exponent".into()),
                }
            }
            Expr::Function { name, args } => match (name, args.as_slice()) {
                (F::If, [test, yes, no]) => {
                    let take = match self.eval(test)? {
                        Scalar::Boolean(b) => b,
                        Scalar::Number(n) => n != 0.0,
                        _ => return Err("unsupported IF condition".into()),
                    };
                    self.eval(if take { yes } else { no })
                }
                (F::Abs, [arg]) => number(numeric(self.eval(arg)?)?.abs()),
                (F::Round, [arg, places]) => {
                    let n = numeric(self.eval(arg)?)?;
                    let digits = numeric(self.eval(places)?)?;
                    if digits.fract() != 0.0 || digits.abs() > 10.0 {
                        return Err("unsupported ROUND precision".into());
                    }
                    let scale = 10f64.powi(digits as i32);
                    let scaled = n * scale;
                    if scaled.abs() > 999_999_999_999_999.0
                        || (scaled.fract().abs() != 0.5
                            && (scaled.fract().abs() - 0.5).abs() < scaled.abs() * 1e-14)
                    {
                        return Err("ambiguous decimal rounding".into());
                    }
                    number(scaled.round() / scale)
                }
                (F::Sum | F::Average | F::Min | F::Max | F::Count, _) => {
                    self.aggregate(*name, args)
                }
                _ => Err("unsupported formula argument list".into()),
            },
        }
    }

    fn aggregate(&self, name: F, args: &[Expr]) -> PackageResult<Scalar> {
        let mut total = 0.0;
        let mut count = 0usize;
        let mut push = |v: f64| {
            total = match name {
                F::Min if count > 0 => f64::min(total, v),
                F::Max if count > 0 => f64::max(total, v),
                F::Min | F::Max => v,
                _ => total + v,
            };
            count += 1;
        };
        for arg in args {
            match arg {
                Expr::Range { start, end } => {
                    let (sheet, row, col) = self.at(start)?;
                    for r in row..=end.row {
                        for c in col..=u32::from(end.column) {
                            if let Some(Scalar::Number(n)) = self.values.get(&(sheet, r, c)) {
                                push(*n);
                            }
                        }
                    }
                }
                Expr::Cell { reference } => {
                    if let Some(Scalar::Number(n)) = self.values.get(&self.at(reference)?) {
                        push(*n);
                    }
                }
                other => push(numeric(self.eval(other)?)?),
            }
        }
        number(match name {
            F::Count => count as f64,
            F::Average => total / count as f64,
            _ => total,
        })
    }
}

fn evaluate(
    inv: &Inventory,
    mut values: Values,
    cancelled: &impl Fn() -> bool,
) -> PackageResult<Vec<CalculationReadback>> {
    let names = &inv.worksheet_names;
    let mut targets = BTreeMap::new();
    let mut tasks = Vec::new();
    for (i, f) in inv.formulas.iter().enumerate() {
        let sheet = sheet_id(names, &f.sheet)?;
        let (row, col) = xlsx_insert::position(&f.address)?;
        let key = (sheet, row, col);
        if targets.insert(key, i).is_some() {
            return Err("duplicate formula coordinate".into());
        }
        let ast = validate_formula_patch(
            &format!("={}", f.expression),
            &f.address,
            FORMULA_LOCALE_V1,
            names,
        )?;
        tasks.push((key, ast.formula));
    }
    let mut remaining = MAX_VISITS;
    let mut edges = MAX_EDGES;
    let mut children = vec![Vec::new(); tasks.len()];
    let mut pending = vec![0usize; tasks.len()];
    let mut depths = vec![1usize; tasks.len()];
    let mut queue = VecDeque::new();
    let mut references = Vec::new();
    for (i, (key, expr)) in tasks.iter().enumerate() {
        references.clear();
        referenced(expr, names, key.0, &mut remaining, &mut references)?;
        for cell in &references {
            if let Some(&dependency) = targets.get(cell) {
                edges = edges
                    .checked_sub(1)
                    .ok_or("too many formula dependencies")?;
                children[dependency].push(i);
                pending[i] += 1;
            }
        }
        if pending[i] == 0 {
            queue.push_back(i);
        }
    }
    let mut order = Vec::new();
    while let Some(i) = queue.pop_front() {
        order.push(i);
        for &child in &children[i] {
            depths[child] = depths[child].max(depths[i] + 1);
            if depths[child] > MAX_CHAIN {
                return Err("formula chain too deep".into());
            }
            pending[child] -= 1;
            if pending[child] == 0 {
                queue.push_back(child);
            }
        }
    }
    if order.len() != tasks.len() {
        return Err("cyclic workbook dependencies".into());
    }
    let mut out = Vec::new();
    for i in order {
        if cancelled() {
            return Err("calculation cancelled".into());
        }
        let (key, expr) = &tasks[i];
        let value = Eval {
            names,
            sheet: key.0,
            values: &values,
        }
        .eval(expr)?;
        values.insert(*key, value.clone());
        let formula = &inv.formulas[i];
        out.push(CalculationReadback {
            sheet: formula.sheet.clone(),
            address: formula.address.clone(),
            value,
        });
    }
    Ok(out)
}

pub fn calculate(prepared: &[u8], cancelled: impl Fn() -> bool) -> PackageResult<Vec<u8>> {
    let inv = xlsx_native_preflight::inspect(prepared)?;
    if !inv.rule_formulas.is_empty() {
        return Err("workbook rules require unsupported dependency analysis".into());
    }
    let parts = ooxml_package::read(prepared)?;
    xlsx_native_inputs::calculation_profile(&parts)?;
    if cancelled() {
        return Err("calculation cancelled".into());
    }
    if inv.formulas.is_empty() {
        return Ok(prepared.to_vec());
    }
    let mut values = Values::new();
    for ((name, address), input) in xlsx_native_inputs::values(&parts, &inv)? {
        let value = match input {
            Value::Scalar(Scalar::Number(n)) => number(n)?,
            Value::Scalar(v) => v,
            Value::Formula(_) => continue,
            _ => return Err("unsupported date or error input".into()),
        };
        let (row, col) = xlsx_insert::position(&address)?;
        values.insert((sheet_id(&inv.worksheet_names, &name)?, row, col), value);
    }
    let results = evaluate(&inv, values, &cancelled)?;
    if cancelled() {
        return Err("calculation cancelled".into());
    }
    xlsx_native_merge::merge_from_parts(prepared, parts, &results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    fn package(expression: &str) -> Vec<u8> {
        let mut parts = crate::xlsx_parts::tests::fixture();
        let types = String::from_utf8(parts.remove("[Content_Types].xml").unwrap()).unwrap();
        parts.insert("[Content_Types].xml".into(), types.replace("<Override PartName=\"/custom", r#"<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/custom"#).into_bytes());
        parts.insert("data/chosen.xml".into(), format!(r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1"><v>21</v></c><c r="B1"><f>{expression}</f><v>999</v></c><c r="C1"><f>A1*2</f><v>0</v></c></row></sheetData></worksheet>"#).into_bytes());
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in parts {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(&bytes).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn uses_dependencies_not_stale_caches_and_reopens_all_results() {
        for (expr, expected) in [
            ("C1*2", "84"),
            ("2^3^2", "64"),
            ("2^(3^2)", "512"),
            ("ROUND(-2.5,0)", "-3"),
            ("IF(A1=21,C1,1/0)", "42"),
            ("COUNT(C1:C3)", "1"),
            ("AVERAGE(C1:C3)", "42"),
            ("SUM(C1:C3,A1)", "63"),
            ("MAX(A1,C1)-MIN(A1,C1)", "21"),
            ("ABS(-A1)", "21"),
            ("C1&gt;A1", "1"),
        ] {
            let source = package(expr);
            let saved = calculate(&source, || false).unwrap_or_else(|e| panic!("{expr}: {e}"));
            for (address, value) in [("A1", "21"), ("B1", expected), ("C1", "42")] {
                let actual =
                    crate::xlsx_cells::inspect_stored(&saved, "数据 & report", address, 4096)
                        .unwrap()
                        .unwrap();
                assert_eq!(actual.value.as_deref(), Some(value), "{expr}");
            }
        }
    }

    #[test]
    fn formula_limits_cover_parsing_calculation_readback_and_drop_on_small_stacks() {
        for mib in [1, 2] {
            std::thread::Builder::new()
                .stack_size(mib * 1024 * 1024)
                .spawn(|| {
                    for expr in [
                        format!("{}1", "-".repeat(63)),
                        format!("{}1", "1+".repeat(31)),
                        format!("{}1", "1^".repeat(31)),
                        format!("{}1{}", "ABS(".repeat(12), ")".repeat(12)),
                    ] {
                        calculate(&package(&expr), || false)
                            .unwrap_or_else(|e| panic!("{expr}: {e}"));
                    }
                    for expr in [
                        format!("{}1", "-".repeat(64)),
                        format!("{}1", "1+".repeat(32)),
                        format!("{}1", "1^".repeat(32)),
                        format!("{}1{}", "ABS(".repeat(13), ")".repeat(13)),
                    ] {
                        assert!(calculate(&package(&expr), || false).is_err(), "{expr}");
                    }
                })
                .unwrap()
                .join()
                .unwrap();
        }
    }

    #[test]
    fn errors_cycles_cancellation_and_large_sparse_ranges_never_publish() {
        for expr in [
            "B1+1",
            "1/0",
            "2^1000",
            "SUM(D1:XFD1048576)",
            "UNSUPPORTED(A1)",
            "AVERAGE(D1:D4)",
        ] {
            assert!(calculate(&package(expr), || false).is_err(), "{expr}");
        }
        assert!(calculate(&package("C1*2"), || true).is_err());
    }
}
