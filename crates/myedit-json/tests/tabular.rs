//! CSV / SQL dump records end to end: detection, layout, schema, filters
//! with typed comparisons, SQL-syntax plans (ORDER BY, LIMIT, GROUP BY) and
//! exports.

use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use myedit_json::{
    collect_matches, detect_format, export_plan, parse_query, parse_sql, run_plan, AnalysisJob,
    ColType, Control, ExportFormat, Filter, Format, JType, Layout, Plan, RecordKind, SqlDialect,
};

fn csv_data(rows: usize) -> Vec<u8> {
    let cities = ["Barcelona", "Madrid", "Zaragoza", "Valencia"];
    let mut s = String::from("id;nombre completo;ciudad;edad;importe;alta;activo;cp;nota\r\n");
    for i in 0..rows {
        let note = match i % 7 {
            0 => "\"línea 1\nlínea 2\"".to_string(),
            1 => "\"dice \"\"hola\"\"; vale\"".to_string(),
            2 => String::new(),
            _ => format!("n{i}"),
        };
        s.push_str(&format!(
            "{i};Persona {i};{};{};{},{:02};2024-{:02}-{:02};{};{:05};{note}\r\n",
            cities[i % 4],
            18 + i % 60,
            i % 1000,
            i % 100,
            1 + i % 12,
            1 + i % 28,
            if i % 3 == 0 { "true" } else { "false" },
            8000 + i % 50,
        ));
    }
    s.into_bytes()
}

fn layout_of(data: &Vec<u8>, name: &str) -> (Layout, Format) {
    let f =
        detect_format(Some(std::path::Path::new(name)), data, data.len() as u64).expect("detected");
    let l = Layout::build_format(data, f, &Control::default()).unwrap();
    (l, f)
}

#[test]
fn csv_detection_schema_and_typed_filters() {
    let data = csv_data(5000);
    let (_, f) = layout_of(&data, "personas.csv");
    let Format::Csv(d) = f else { panic!("{f:?}") };
    assert_eq!((d.delimiter, d.header, d.decimal_comma), (b';', true, true));
    let (layout2, schema) = AnalysisJob::run_blocking(&data, f).unwrap();
    assert_eq!(schema.records, 5000);
    let RecordKind::Csv(c) = &layout2.kind else {
        panic!()
    };
    assert_eq!(c.columns[1], "nombre completo");
    assert_eq!(
        c.col_types,
        [
            ColType::Int,
            ColType::Text,
            ColType::Text,
            ColType::Int,
            ColType::Decimal,
            ColType::Date,
            ColType::Bool,
            ColType::Text,
            ColType::Text
        ]
    );
    let node = |n: &str| {
        schema
            .node(&myedit_json::parse_path(&format!(".\"{n}\"")).unwrap())
            .unwrap()
    };
    assert_eq!(node("alta").stats.of(JType::Date), 5000);
    assert_eq!(node("cp").stats.of(JType::String), 5000);
    assert!(node("nota").stats.of(JType::Null) > 700);
    assert_eq!(node("ciudad").stats.distinct(), 4);
    // Quoted line breaks did not split rows: every id is there.
    let all = collect_matches(&data, &layout2, &Filter::parse(".id >= 0").unwrap());
    assert_eq!(all.len(), 5000);
    let count = |q: &str| collect_matches(&data, &layout2, &Filter::parse(q).unwrap()).len();
    // Numeric, decimal-comma, date, bool and text comparisons.
    assert_eq!(
        count(".edad > 70"),
        (0..5000).filter(|i| 18 + i % 60 > 70).count()
    );
    assert_eq!(count(".importe >= 999"), 5);
    assert_eq!(count(".importe == 12.12"), 5);
    assert_eq!(
        count(".alta >= \"2024-12-01\""),
        (0..5000).filter(|i| i % 12 == 11).count()
    );
    assert_eq!(
        count(".activo == true"),
        (0..5000).filter(|i| i % 3 == 0).count()
    );
    assert_eq!(count(".\"nombre completo\" == \"Persona 42\""), 1);
    assert_eq!(count(".ciudad in [\"Madrid\", \"Valencia\"]"), 2500);
    // "08001" stays text but compares with numbers by value.
    assert_eq!(count(".cp == \"08001\""), 100);
    assert_eq!(count(".cp == 8001"), 100);
    assert_eq!(count(".cp > 8045"), 400);
    // Empty cells are null.
    assert_eq!(
        count(".nota == null"),
        count("missing(.nota) or .nota == null")
    );
    assert!(count(".nota contains \"hola\"") > 0);
    // Column index paths.
    assert_eq!(count(".[2] == \"Zaragoza\""), 1250);
    assert_eq!(
        count(".[-1] contains \"línea 2\""),
        count(".nota contains \"línea 2\"")
    );
    assert_eq!(count(".alta is date"), 5000);
}

#[test]
fn csv_row_bytes_and_lines_are_exact() {
    let data = b"a,b\n1,\"x\ny\"\n2,z\n".to_vec();
    let (layout, _) = layout_of(&data, "t.csv");
    let m = collect_matches(&data, &layout, &Filter::parse(".a >= 1").unwrap());
    assert_eq!(m.len(), 2);
    assert_eq!(
        &data[m[0].range.start as usize..m[0].range.end as usize],
        b"1,\"x\ny\""
    );
    assert_eq!((m[0].line, m[1].line), (1, 3));
}

const DUMP: &str = r#"-- MySQL dump 10.13
CREATE TABLE `clientes` (`id` int, `nombre` varchar(50), `ciudad` varchar(50), `saldo` decimal(10,2), PRIMARY KEY (`id`));
INSERT INTO `clientes` VALUES (1,'Ana','Madrid',10.5),(2,'Luis','Bcn',-2),(3,'Eva','Madrid',NULL),(4,'O\'Neil','Bcn',99.99);
INSERT INTO `clientes` VALUES (5,'Pau','Girona',7);
CREATE TABLE `pedidos` (`id` int, `cliente` int, `total` decimal(10,2));
INSERT INTO `pedidos` VALUES (1,1,20),(2,1,35.5),(3,2,7),(4,4,100),(5,4,1),(6,5,3);
"#;

#[test]
fn sql_dump_tables_filters_and_exact_offsets() {
    let data = DUMP.as_bytes().to_vec();
    let (layout, f) = layout_of(&data, "dump.sql");
    assert_eq!(f, Format::Sql(SqlDialect::MySql));
    let (sql, sel) = layout.sql().unwrap();
    assert_eq!(sql.tables.len(), 2);
    // The table with most row data is selected first.
    assert_eq!(sql.tables[sel].name, "clientes");
    let clientes = layout.with_table(sql.table("clientes").unwrap()).unwrap();
    let m = collect_matches(
        &data,
        &clientes,
        &Filter::parse(".ciudad == \"Madrid\"").unwrap(),
    );
    assert_eq!(m.len(), 2);
    // The match is the exact tuple in the file.
    assert_eq!(
        &data[m[0].range.start as usize..m[0].range.end as usize],
        b"(1,'Ana','Madrid',10.5)"
    );
    assert_eq!(m[1].line, 2);
    let m = collect_matches(
        &data,
        &clientes,
        &Filter::parse(".nombre == \"O'Neil\"").unwrap(),
    );
    assert_eq!(m.len(), 1);
    let m = collect_matches(&data, &clientes, &Filter::parse(".saldo > 10").unwrap());
    assert_eq!(m.len(), 2);
    let m = collect_matches(&data, &clientes, &Filter::parse(".saldo == null").unwrap());
    assert_eq!(m.len(), 1);
    let (_, schema) = {
        let ctl = Control::default();
        let _ = ctl;
        let l = Arc::new(clientes.clone());
        let job = AnalysisJob::spawn_layout(Arc::new(data.clone()), l, || {});
        let t = std::time::Instant::now();
        while !job.is_finished() {
            assert!(t.elapsed().as_secs() < 30);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        (job.layout(), job.schema().unwrap())
    };
    assert_eq!(schema.records, 5);
    assert_eq!(schema.root.fields.len(), 4);
}

fn sql_plan(q: &str) -> Plan {
    parse_sql(q)
        .unwrap_or_else(|e| panic!("{q}: {e}"))
        .plan()
        .unwrap()
}

#[test]
fn sql_syntax_is_equivalent_to_the_native_language() {
    let data = csv_data(3000);
    let (layout, f) = layout_of(&data, "p.csv");
    let (layout, _) = (AnalysisJob::run_blocking(&data, f).unwrap().0, layout);
    for (sql, native) in [
        (
            "edad > 30 AND ciudad = 'Madrid'",
            ".edad > 30 and .ciudad == \"Madrid\"",
        ),
        (
            "ciudad IN ('Bcn', 'Zaragoza') OR edad BETWEEN 20 AND 22",
            ".ciudad in [\"Bcn\", \"Zaragoza\"] or (.edad >= 20 and .edad <= 22)",
        ),
        (
            "\"nombre completo\" LIKE 'Persona 1%'",
            ".\"nombre completo\" startswith \"Persona 1\"",
        ),
        (
            "lower(ciudad) = 'madrid' AND NOT activo = true",
            "lower(.ciudad) == \"madrid\" and not .activo == true",
        ),
        ("nota IS NULL", "missing(.nota) or .nota == null"),
        ("substr(alta, 6, 2) = '03'", "substr(.alta, 6, 2) == \"03\""),
        ("CAST(importe AS INT) = 12", "cast(.importe as int) == 12"),
        ("nota REGEXP '^n[0-9]+5$'", ".nota ~ \"^n[0-9]+5$\""),
    ] {
        let a = run_plan(&data, &layout, &sql_plan(&format!("SELECT * WHERE {sql}")));
        let b = collect_matches(&data, &layout, &Filter::parse(native).unwrap());
        assert!(!b.is_empty(), "{native}");
        assert_eq!(a.matches, b, "{sql}");
    }
}

#[test]
fn limit_stops_early_and_offset_skips() {
    let data = csv_data(200_000);
    let (layout, _) = layout_of(&data, "p.csv");
    let r = run_plan(
        &data,
        &layout,
        &sql_plan("SELECT * WHERE edad >= 18 LIMIT 5 OFFSET 2"),
    );
    assert!(r.limit_reached);
    assert_eq!(r.matches.len(), 5);
    let all = collect_matches(&data, &layout, &Filter::parse(".edad >= 18").unwrap());
    assert_eq!(r.matches, all[2..7]);
    // Stopped well before the end of the file (records not all counted).
    assert!(r.records.is_none());
    // Without WHERE.
    let r = run_plan(&data, &layout, &sql_plan("SELECT nombre LIMIT 3"));
    assert_eq!(r.matches.len(), 3);
}

#[test]
fn order_by_with_limit_keeps_a_bounded_heap() {
    let data = csv_data(20_000);
    let (layout, f) = layout_of(&data, "p.csv");
    let (layout, _) = (AnalysisJob::run_blocking(&data, f).unwrap().0, layout);
    let r = run_plan(
        &data,
        &layout,
        &sql_plan(
            "SELECT id, importe FROM t WHERE ciudad = 'Madrid' ORDER BY importe DESC, id LIMIT 4",
        ),
    );
    let fields: Vec<Vec<(String, String)>> = r
        .matches
        .iter()
        .map(|m| {
            myedit_json::project_record(
                &layout,
                &sql_plan("SELECT id, importe").columns,
                &data[m.range.start as usize..m.range.end as usize],
                m.meta,
            )
            .unwrap()
        })
        .collect();
    assert_eq!(fields.len(), 4);
    // Madrid ids are 1, 5, 9…; importe = i % 1000 + (i % 100)/100.
    let want = {
        let mut v: Vec<(f64, usize)> = (0..20_000usize)
            .filter(|i| i % 4 == 1)
            .map(|i| ((i % 1000) as f64 + (i % 100) as f64 / 100.0, i))
            .collect();
        v.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        v.truncate(4);
        v
    };
    for (got, (imp, id)) in fields.iter().zip(want) {
        assert_eq!(got[0].1, id.to_string());
        assert!(
            (got[1].1.parse::<f64>().unwrap() - imp).abs() < 1e-9,
            "{got:?}"
        );
    }
    // Ascending numbers sort numerically, not as text.
    let r = run_plan(
        &data,
        &layout,
        &sql_plan("SELECT * ORDER BY edad, id LIMIT 3"),
    );
    let ids: Vec<u64> = r.matches.iter().map(|m| m.line).collect();
    assert_eq!(ids.len(), 3);
    let first = &data[r.matches[0].range.start as usize..r.matches[0].range.end as usize];
    assert!(
        first.starts_with(b"0;"),
        "{}",
        String::from_utf8_lossy(first)
    );
    // ORDER BY without LIMIT works on modest results.
    let r = run_plan(
        &data,
        &layout,
        &sql_plan("SELECT * WHERE edad = 18 ORDER BY id DESC"),
    );
    assert_eq!(r.matches.len(), (0..20_000).filter(|i| i % 60 == 0).count());
    assert!(r
        .matches
        .windows(2)
        .all(|w| w[0].range.start > w[1].range.start));
}

#[test]
fn group_by_aggregates_stream() {
    let data = csv_data(10_000);
    let (layout, f) = layout_of(&data, "p.csv");
    let (layout, _) = (AnalysisJob::run_blocking(&data, f).unwrap().0, layout);
    let r = run_plan(
        &data,
        &layout,
        &sql_plan("SELECT ciudad, COUNT(*), MIN(edad), MAX(edad), AVG(edad), SUM(id) FROM t WHERE edad >= 20 GROUP BY ciudad ORDER BY 1"),
    );
    let t = r.table.unwrap();
    assert_eq!(
        t.headers,
        [
            "ciudad",
            "count(*)",
            "min(edad)",
            "max(edad)",
            "avg(edad)",
            "sum(id)"
        ]
    );
    assert_eq!(t.rows.len(), 4);
    assert_eq!(t.rows[0][0], "Barcelona");
    let bcn: Vec<usize> = (0..10_000)
        .filter(|i| i % 4 == 0 && 18 + i % 60 >= 20)
        .collect();
    assert_eq!(t.rows[0][1], bcn.len().to_string());
    let min = bcn.iter().map(|i| 18 + i % 60).min().unwrap();
    assert_eq!(t.rows[0][2], min.to_string());
    assert_eq!(t.rows[0][5], bcn.iter().sum::<usize>().to_string());
    // Without GROUP BY: one row.
    let r = run_plan(
        &data,
        &layout,
        &sql_plan("SELECT COUNT(*) WHERE activo = true"),
    );
    assert_eq!(
        r.table.unwrap().rows,
        [[(0..10_000).filter(|i| i % 3 == 0).count().to_string()]]
    );
    // SQL dump with FROM.
    let d = DUMP.as_bytes().to_vec();
    let (l, _) = layout_of(&d, "d.sql");
    let r = run_plan(
        &d,
        &l,
        &sql_plan(
            "SELECT cliente, SUM(total) AS t FROM pedidos GROUP BY cliente ORDER BY t DESC LIMIT 2",
        ),
    );
    let t = r.table.unwrap();
    assert_eq!(t.rows, [["4", "101"], ["1", "55.5"]]);
}

#[test]
fn exports_csv_sql_and_json() {
    let data = DUMP.as_bytes().to_vec();
    let (l, _) = layout_of(&data, "d.sql");
    let (sql, _) = l.sql().unwrap();
    let clientes = l.with_table(sql.table("clientes").unwrap()).unwrap();
    let run = |q: &str, fmt: ExportFormat| -> String {
        let plan = sql_plan(q);
        let mut out = Vec::new();
        export_plan(
            &data,
            &clientes,
            &plan,
            None,
            fmt,
            &Control::default(),
            &AtomicU64::new(0),
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    };
    assert_eq!(
        run("SELECT * WHERE ciudad = 'Bcn'", ExportFormat::Csv),
        "id,nombre,ciudad,saldo\n2,Luis,Bcn,-2\n4,O'Neil,Bcn,99.99\n"
    );
    assert_eq!(
        run("SELECT * WHERE ciudad = 'Bcn'", ExportFormat::SqlInsert),
        "INSERT INTO `clientes` (`id`, `nombre`, `ciudad`, `saldo`) VALUES (2,'Luis','Bcn',-2);\nINSERT INTO `clientes` (`id`, `nombre`, `ciudad`, `saldo`) VALUES (4,'O\\'Neil','Bcn',99.99);\n"
    );
    assert_eq!(
        run(
            "SELECT nombre AS n, saldo WHERE id = 3",
            ExportFormat::JsonLines
        ),
        "{\"n\":\"Eva\",\"saldo\":null}\n"
    );
    assert_eq!(
        run("SELECT nombre, saldo WHERE id = 4", ExportFormat::SqlInsert),
        "INSERT INTO `clientes` (`nombre`, `saldo`) VALUES ('O''Neil', 99.99);\n"
    );
    // CSV source → CSV keeps the rows verbatim when the dialect matches.
    let csv = b"a,b\n1,\"x,\"\"y\"\"\"\n2,z\n".to_vec();
    let (cl, _) = layout_of(&csv, "c.csv");
    let mut out = Vec::new();
    let plan = Plan::filter(Arc::new(Filter::parse(".a == 1").unwrap()));
    export_plan(
        &csv,
        &cl,
        &plan,
        None,
        ExportFormat::Csv,
        &Control::default(),
        &AtomicU64::new(0),
        &mut out,
    )
    .unwrap();
    assert_eq!(out, b"a,b\n1,\"x,\"\"y\"\"\"\n");
    let mut out = Vec::new();
    export_plan(
        &csv,
        &cl,
        &plan,
        None,
        ExportFormat::JsonLines,
        &Control::default(),
        &AtomicU64::new(0),
        &mut out,
    )
    .unwrap();
    assert_eq!(out, b"{\"a\":1,\"b\":\"x,\\\"y\\\"\"}\n");
    // JSON → CSV needs columns.
    let json = b"{\"a\":1,\"b\":{\"c\":\"x\"}}\n{\"a\":2}\n".to_vec();
    let (jl, _) = layout_of(&json, "j.jsonl");
    let mut out = Vec::new();
    export_plan(
        &json,
        &jl,
        &sql_plan("SELECT a, b.c"),
        None,
        ExportFormat::Csv,
        &Control::default(),
        &AtomicU64::new(0),
        &mut out,
    )
    .unwrap();
    assert_eq!(out, b"a,c\n1,x\n2,\n");
    assert!(export_plan(
        &json,
        &jl,
        &Plan::default(),
        None,
        ExportFormat::Csv,
        &Control::default(),
        &AtomicU64::new(0),
        Vec::new()
    )
    .is_err());
}

#[test]
fn native_queries_keep_working_on_json() {
    let json = b"{\"name\":\"Ana\",\"age\":31,\"tags\":[\"a\"]}\n{\"name\":\"Luis\",\"age\":25}\n"
        .to_vec();
    let (jl, f) = layout_of(&json, "j.jsonl");
    assert!(matches!(f, Format::Json(_)));
    assert_eq!(
        collect_matches(&json, &jl, &Filter::parse(".age >= 30").unwrap()).len(),
        1
    );
    // JSON stays strict: a string never equals a number.
    assert_eq!(
        collect_matches(&json, &jl, &Filter::parse(".age == \"31\"").unwrap()).len(),
        0
    );
    let r = run_plan(
        &json,
        &jl,
        &sql_plan("SELECT name WHERE tags[] = 'a' OR age < 26 ORDER BY age"),
    );
    assert_eq!(r.matches.len(), 2);
    assert!(r.matches[0].range.start > 0, "Luis (25) first");
    assert!(parse_query(".a == 1").is_ok());
}

#[test]
fn limit_zero_returns_no_rows() {
    let data = csv_data(2000);
    let (layout, _) = layout_of(&data, "p.csv");
    for q in [
        "SELECT * LIMIT 0",
        "SELECT * LIMIT 0 OFFSET 5",
        "SELECT * WHERE edad >= 18 LIMIT 0",
        "SELECT * ORDER BY id DESC LIMIT 0",
        "SELECT * ORDER BY id LIMIT 0 OFFSET 3",
    ] {
        let r = run_plan(&data, &layout, &sql_plan(q));
        assert!(r.matches.is_empty(), "{q}: {:?}", r.matches.len());
        assert_eq!(r.matched, 0, "{q}");
        assert!(r.error.is_none(), "{q}");
    }
}

#[test]
fn order_by_with_huge_limit_does_not_overflow() {
    let data = csv_data(500);
    let (layout, _) = layout_of(&data, "p.csv");
    let r = run_plan(
        &data,
        &layout,
        &sql_plan("SELECT * ORDER BY id DESC LIMIT 9223372036854775807 OFFSET 2"),
    );
    assert!(r.error.is_none(), "{:?}", r.error);
    assert_eq!(r.matches.len(), 498);
    let r = run_plan(
        &data,
        &layout,
        &sql_plan("SELECT * LIMIT 9223372036854775807 OFFSET 2"),
    );
    assert_eq!(r.matches.len(), 498);
}

#[test]
fn order_by_with_huge_limit_is_bounded_by_max_sort() {
    // More than MAX_SORT records: a LIMIT above the bound must not keep
    // them all in memory.
    let n = myedit_json::MAX_SORT + 10;
    let mut s = String::with_capacity(n * 9);
    s.push_str("id\n");
    for i in 0..n {
        s.push_str(&i.to_string());
        s.push('\n');
    }
    let data = s.into_bytes();
    let (layout, _) = layout_of(&data, "big.csv");
    let r = run_plan(
        &data,
        &layout,
        &sql_plan("SELECT * ORDER BY id DESC LIMIT 100000000"),
    );
    let e = r.error.expect("bounded");
    assert!(e.contains("ORDER BY admite hasta"), "{e}");
}
