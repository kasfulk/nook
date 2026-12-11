//! ER diagram commands: layout for the canvas, SVG and PDF export for sharing.

use nook_core::{Error, Result};
use serde_json::json;

use crate::CommandSpec;

pub fn commands() -> Vec<CommandSpec> {
    vec![
        CommandSpec::new("diagram.erDiagram", "ER diagram", "Modeler", er_diagram)
            .params(r#"{"conn":"local","schema":"public"}"#)
            .help("Boxes per table, arrows per foreign key, laid out deterministically."),
        CommandSpec::new(
            "diagram.exportSvg",
            "Export the diagram as SVG",
            "Modeler",
            export_svg,
        )
        .params(r#"{"path":"~/diagrams/schema.svg","schema":"public"}"#),
        CommandSpec::new(
            "diagram.exportPdf",
            "Export the diagram as PDF",
            "Modeler",
            export_pdf,
        )
        .params(r#"{"path":"~/diagrams/schema.pdf","schema":"public"}"#),
        CommandSpec::new(
            "diagram.reverseEngineer",
            "Catalog to model",
            "Modeler",
            reverse_engineer,
        )
        .params(r#"{"schema":"public"}"#)
        .help("The live catalog as a model document: tables, keys and box positions."),
        CommandSpec::new(
            "diagram.forwardEngineer",
            "Model to DDL",
            "Modeler",
            forward_engineer,
        )
        .params(r#"{"model":{"version":1,"conn":"local","tables":[]}}"#)
        .help(
            "A model document to DDL, ordered by dependency; a cycle's keys are added afterwards.",
        ),
        CommandSpec::new(
            "diagram.manualLayout",
            "Save box positions",
            "Modeler",
            manual_layout,
        )
        .params(r#"{"positions":{"public.users":[40,80]},"reset":false}"#)
        .help("Stores box positions per connection and schema, so a drag survives a reopen."),
        CommandSpec::new("diagram.modelFile", "Model file", "Modeler", model_file)
            .params(r#"{"path":"~/models/shop.json","action":"save"}"#)
            .help("save/load the model document, positions included, as JSON."),
        CommandSpec::new("diagram.tableCard", "Table card", "Modeler", table_card)
            .params(r#"{"table":"public.users"}"#)
            .help("One table's columns, keys and relationships, for the diagram's side panel."),
    ]
}

/// The laid-out diagram with the person's own box positions put back. Every reader of the canvas —
/// the tab, the SVG export — goes through here, so a moved box looks the same wherever it is drawn.
fn placed_diagram(
    session: &mut crate::Session,
    index: usize,
    schema: Option<&str>,
) -> Result<nook_model::Diagram> {
    let conn = session
        .conns
        .get(index)
        .map(|c| c.cfg.id.clone())
        .unwrap_or_default();
    let mut diagram = nook_model::layout_diagram(session.catalog_of(index)?, schema);
    if let Some(saved) = crate::store::load_ui_state(&layout_key(&conn, schema))? {
        if let Ok(overrides) =
            serde_json::from_str::<std::collections::BTreeMap<String, [f32; 2]>>(&saved)
        {
            for node in &mut diagram.nodes {
                if let Some([x, y]) = overrides.get(&node.key) {
                    node.x = *x;
                    node.y = *y;
                }
            }
        }
    }
    // A box dragged past the deterministic edge still has to fit the canvas.
    diagram.width = diagram
        .nodes
        .iter()
        .map(|n| n.x + n.w + 12.0)
        .fold(0.0, f32::max);
    diagram.height = diagram
        .nodes
        .iter()
        .map(|n| n.y + n.h + 12.0)
        .fold(0.0, f32::max);
    Ok(diagram)
}

fn er_diagram(session: &mut crate::Session, p: &crate::Params) -> Result<serde_json::Value> {
    let index = session.resolve_conn(p)?;
    let schema = p.str_opt("schema");
    let diagram = placed_diagram(session, index, schema.as_deref())?;
    Ok(json!({
        "nodes": diagram.nodes.iter().map(|n| json!({
            "key": n.key, "schema": n.schema, "table": n.table,
            "x": n.x, "y": n.y, "w": n.w, "h": n.h,
            "columns": n.columns, "primary_key": n.primary_key, "rows": n.row_estimate,
        })).collect::<Vec<_>>(),
        "edges": diagram.edges.iter().map(|e| json!({
            "from": e.from, "to": e.to, "from_column": e.from_column,
            "to_column": e.to_column, "label": e.label,
        })).collect::<Vec<_>>(),
        "width": diagram.width, "height": diagram.height,
    }))
}

fn export_svg(session: &mut crate::Session, p: &crate::Params) -> Result<serde_json::Value> {
    let index = session.resolve_conn(p)?;
    let schema = p.str_opt("schema");
    let (diagram, title) = {
        let title = format!(
            "{}{}",
            session
                .catalog_of(index)?
                .database
                .clone()
                .unwrap_or_else(|| "database".into()),
            schema
                .as_deref()
                .map(|s| format!(" · {s}"))
                .unwrap_or_default()
        );
        (placed_diagram(session, index, schema.as_deref())?, title)
    };
    if diagram.nodes.is_empty() {
        return Err(Error::not_found("this connection has no tables to draw"));
    }
    let svg = to_svg(&diagram, &title);
    let path = crate::cmd::grid::expand(
        &p.str_opt("path")
            .unwrap_or_else(|| "diagrams/schema.svg".into()),
        &session.home,
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| Error::io(format!("create {}: {e}", parent.display())))?;
    }
    std::fs::write(&path, &svg).map_err(|e| Error::io(format!("write {}: {e}", path.display())))?;
    session.log(
        crate::Level::Success,
        format!("diagram written: {}", path.display()),
    );
    Ok(json!({
        "path": path.to_string_lossy(),
        "bytes": svg.len(),
        "tables": diagram.nodes.len(),
        "relationships": diagram.edges.len(),
    }))
}

fn export_pdf(session: &mut crate::Session, p: &crate::Params) -> Result<serde_json::Value> {
    let index = session.resolve_conn(p)?;
    let schema = p.str_opt("schema");
    let title = format!(
        "{}{}",
        session
            .catalog_of(index)?
            .database
            .clone()
            .unwrap_or_else(|| "database".into()),
        schema
            .as_deref()
            .map(|s| format!(" · {s}"))
            .unwrap_or_default()
    );
    let diagram = placed_diagram(session, index, schema.as_deref())?;
    if diagram.nodes.is_empty() {
        return Err(Error::not_found("this connection has no tables to draw"));
    }
    let pdf = to_pdf(&diagram, &title)?;
    let path = crate::cmd::grid::expand(
        &p.str_opt("path")
            .unwrap_or_else(|| "diagrams/schema.pdf".into()),
        &session.home,
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| Error::io(format!("create {}: {e}", parent.display())))?;
    }
    std::fs::write(&path, &pdf).map_err(|e| Error::io(format!("write {}: {e}", path.display())))?;
    session.log(
        crate::Level::Success,
        format!("diagram written: {}", path.display()),
    );
    Ok(json!({
        "path": path.to_string_lossy(),
        "bytes": pdf.len(),
        "tables": diagram.nodes.len(),
        "relationships": diagram.edges.len(),
        "format": "pdf",
    }))
}

fn table_card(session: &mut crate::Session, p: &crate::Params) -> Result<serde_json::Value> {
    let index = session.resolve_conn(p)?;
    let reference = crate::TableRef::parse(&p.str_arg("table")?);
    let table = session.table_of(index, reference.schema.as_deref(), &reference.table)?;
    let catalog = session.catalog_of(index)?;
    // Which tables point at this one, and which it points at.
    let mut referenced_by: Vec<serde_json::Value> = Vec::new();
    for schema in &catalog.schemas {
        for other in &schema.tables {
            for fk in &other.foreign_keys {
                if fk.ref_table == table.name {
                    referenced_by.push(json!({
                        "table": other.key(), "columns": fk.columns, "on_delete": fk.on_delete,
                    }));
                }
            }
        }
    }
    Ok(json!({
        "key": table.key(),
        "kind": table.kind.label(),
        "comment": table.comment,
        "row_estimate": table.row_estimate,
        "size_bytes": table.size_bytes,
        "primary_key": table.primary_key(),
        "columns": table.columns.iter().map(|c| json!({
            "name": c.name, "type": c.type_name, "nullable": c.nullable,
            "primary_key": c.primary_key, "default": c.default,
        })).collect::<Vec<_>>(),
        "indexes": table.indexes.iter().map(|i| json!({
            "name": i.name, "columns": i.columns, "unique": i.unique,
        })).collect::<Vec<_>>(),
        "references": table.foreign_keys.iter().map(|f| json!({
            "name": f.name, "columns": f.columns, "ref_table": f.ref_table, "ref_columns": f.ref_columns,
        })).collect::<Vec<_>>(),
        "referenced_by": referenced_by,
    }))
}

/// One A4 landscape page: the SVG's content, flipped into PDF's bottom-left origin and scaled
/// uniformly into the margin. Built-in Helvetica is Latin-1 only, so other labels are refused.
/// `ponytail:` one A4 landscape page, uniformly scaled to fit; upgrade by tiling the diagram across
/// pages when a schema is large enough that the fitted labels stop being readable.
pub fn to_pdf(diagram: &nook_model::Diagram, title: &str) -> Result<Vec<u8>> {
    use printpdf::{
        BuiltinFont, Color, Line, LinePoint, LineShaper, Mm, Op, PaintMode, PdfDocument,
        PdfFontHandle, PdfPage, PdfSaveOptions, Point, Polygon, PolygonRing, Pt, Rect, Rgb,
        TextItem, WindingOrder,
    };

    const PAGE_W: f32 = 842.0;
    const PAGE_H: f32 = 595.0;
    const MARGIN: f32 = 20.0;
    const HEADER: f32 = 24.0;
    const ROW: f32 = 18.0;
    const FLOOR: f32 = 5.0;
    /// The title band above the scaled diagram: the SVG puts its title inside the canvas, but in a
    /// page the boxes start at the top edge, so the title would land on top of the first row.
    const TITLE: f32 = 18.0;
    let ink = |r, g, b| Color::Rgb(Rgb::new(r, g, b, None));
    let font = BuiltinFont::Helvetica
        .get_parsed_font()
        .ok_or_else(|| Error::config("the PDF export has no built-in Helvetica"))?;
    let bold = BuiltinFont::HelveticaBold
        .get_parsed_font()
        .ok_or_else(|| Error::config("the PDF export has no built-in Helvetica Bold"))?;
    let (shaper, bold_shaper) = (LineShaper::new(&font), LineShaper::new(&bold));

    let mut labels: Vec<(String, &str)> = vec![(title.to_string(), title)];
    for node in &diagram.nodes {
        labels.push((node.table.clone(), &node.table));
        for column in &node.columns {
            labels.push((
                if node.primary_key.iter().any(|k| k == column) {
                    format!("{column} (PK)")
                } else {
                    column.clone()
                },
                &node.table,
            ));
        }
    }
    for (label, table) in &labels {
        if label.chars().any(|c| c > '\u{00ff}') {
            return Err(Error::config(format!(
                "the PDF export needs Latin-1 text; table '{table}' has a label outside it — export SVG instead"
            )));
        }
    }

    let canvas_w = diagram.width.max(320.0) + 20.0;
    let canvas_h = diagram.height.max(120.0) + 20.0;
    let scale = ((PAGE_W - 2.0 * MARGIN) / canvas_w)
        .min((PAGE_H - 2.0 * MARGIN - TITLE) / canvas_h)
        .min(1.0);
    let x = |model: f32| MARGIN + model * scale;
    let y = |model: f32| PAGE_H - MARGIN - TITLE - model * scale;
    let width = |model: f32| model * scale;
    let mut ops = Vec::new();

    let text =
        |ops: &mut Vec<Op>, px: f32, py: f32, label: &str, size: f32, max_w: f32, bold: bool| {
            let shaper = if bold { &bold_shaper } else { &shaper };
            let font = if bold {
                PdfFontHandle::Builtin(BuiltinFont::HelveticaBold)
            } else {
                PdfFontHandle::Builtin(BuiltinFont::Helvetica)
            };
            let measured = |s: f32| {
                shaper
                    .shape(label, Pt(s))
                    .map_or(label.chars().count() as f32 * s * 0.6, |l| l.width.0)
            };
            let mut size = size;
            while size > FLOOR && measured(size) > max_w {
                size -= 0.5;
            }
            ops.push(Op::StartTextSection);
            ops.push(Op::SetTextCursor {
                pos: Point {
                    x: Pt(px),
                    y: Pt(py),
                },
            });
            ops.push(Op::SetFont {
                font,
                size: Pt(size),
            });
            ops.push(Op::ShowText {
                items: vec![TextItem::Text(label.to_string())],
            });
            ops.push(Op::EndTextSection);
        };
    let rect = |x0: f32, y0: f32, w: f32, h: f32, fill: Color, stroke: Option<Color>| {
        let mut r = Rect::from_xywh(Pt(x0), Pt(y0), Pt(w), Pt(h));
        r.mode = Some(if stroke.is_some() {
            PaintMode::FillStroke
        } else {
            PaintMode::Fill
        });
        r.winding_order = Some(WindingOrder::NonZero);
        let mut out = vec![Op::SetFillColor { col: fill }];
        if let Some(col) = stroke {
            out.push(Op::SetOutlineColor { col });
            out.push(Op::SetOutlineThickness { pt: Pt(0.5) });
        }
        out.push(Op::DrawRectangle { rectangle: r });
        out
    };

    // The SVG paints a dark canvas, and every label is chosen against it; a white page would make
    // the near-white text invisible. One rect keeps the PDF looking like the diagram it came from.
    ops.extend(rect(
        0.0,
        0.0,
        PAGE_W,
        PAGE_H,
        ink(0.067, 0.082, 0.110),
        None,
    ));

    // The SVG's title colour (#c8d3e0), so the two exports agree on how the page reads.
    ops.push(Op::SetFillColor {
        col: ink(0.784, 0.827, 0.878),
    });
    text(
        &mut ops,
        MARGIN,
        PAGE_H - MARGIN - 5.0,
        title,
        11.0,
        PAGE_W - 2.0 * MARGIN,
        true,
    );

    ops.push(Op::SetOutlineColor {
        col: ink(0.31, 0.49, 1.0),
    });
    ops.push(Op::SetOutlineThickness {
        pt: Pt(1.5 * scale),
    });
    let point = |px: f32, py: f32| LinePoint {
        p: Point {
            x: Pt(px),
            y: Pt(py),
        },
        bezier: false,
    };
    for edge in &diagram.edges {
        let (Some(from), Some(to)) = (diagram.nodes.get(edge.from), diagram.nodes.get(edge.to))
        else {
            continue;
        };
        let (x1, x2) = (x(from.x + from.w), x(to.x));
        let y1 = y(from.y + HEADER + ROW * 0.6);
        let y2 = y(to.y + HEADER + ROW * 0.6);
        let mid = (x1 + x2) / 2.0;
        let control = |px, py| LinePoint {
            p: Point {
                x: Pt(px),
                y: Pt(py),
            },
            bezier: true,
        };
        ops.push(Op::DrawLine {
            line: Line {
                points: vec![
                    point(x1, y1),
                    control(mid, y1),
                    control(mid, y2),
                    point(x2, y2),
                ],
                is_closed: false,
            },
        });
        ops.push(Op::SetFillColor {
            col: ink(0.31, 0.49, 1.0),
        });
        let arrow = width(6.0);
        ops.push(Op::DrawPolygon {
            polygon: Polygon {
                rings: vec![PolygonRing {
                    points: vec![
                        point(x2 - arrow, y2 + arrow / 2.0),
                        point(x2, y2),
                        point(x2 - arrow, y2 - arrow / 2.0),
                    ],
                }],
                mode: PaintMode::Fill,
                winding_order: WindingOrder::NonZero,
            },
        });
    }

    for node in &diagram.nodes {
        ops.extend(rect(
            x(node.x),
            y(node.y + node.h),
            width(node.w),
            width(node.h),
            ink(0.10, 0.13, 0.19),
            Some(ink(0.20, 0.25, 0.35)),
        ));
        ops.extend(rect(
            x(node.x),
            y(node.y + HEADER),
            width(node.w),
            width(HEADER),
            ink(0.14, 0.19, 0.29),
            None,
        ));
        ops.push(Op::SetFillColor {
            col: ink(0.90, 0.93, 0.99),
        });
        text(
            &mut ops,
            x(node.x + 8.0),
            y(node.y + 16.0),
            &node.table,
            12.0 * scale,
            width(node.w - 16.0),
            true,
        );
        ops.push(Op::SetFillColor {
            col: ink(0.62, 0.69, 0.78),
        });
        for (i, column) in node.columns.iter().enumerate() {
            let label = if node.primary_key.iter().any(|k| k == column) {
                format!("{column} (PK)")
            } else {
                column.clone()
            };
            text(
                &mut ops,
                x(node.x + 8.0),
                y(node.y + HEADER + ROW * (i as f32 + 0.8)),
                &label,
                11.0 * scale,
                width(node.w - 16.0),
                false,
            );
        }
    }
    let page = PdfPage::new(Mm(297.0), Mm(210.0), ops);
    let mut warnings = Vec::new();
    Ok(PdfDocument::new(title)
        .with_pages(vec![page])
        .save(&PdfSaveOptions::default(), &mut warnings))
}

/// Deterministic SVG: no fonts beyond the generic families, no scripts, no external references.
pub fn to_svg(diagram: &nook_model::Diagram, title: &str) -> String {
    const HEADER: f32 = 24.0;
    const ROW: f32 = 18.0;
    let mut out = String::with_capacity(4096);
    let width = diagram.width.max(320.0) + 20.0;
    let height = diagram.height.max(120.0) + 20.0;
    out.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width:.0}\" height=\"{height:.0}\" viewBox=\"0 0 {width:.0} {height:.0}\" font-family=\"ui-sans-serif, system-ui, sans-serif\">\n"
    ));
    out.push_str("<rect width=\"100%\" height=\"100%\" fill=\"#11151c\"/>\n");
    out.push_str(&format!(
        "<text x=\"14\" y=\"22\" fill=\"#c8d3e0\" font-size=\"14\" font-weight=\"600\">{}</text>\n",
        escape(title)
    ));
    for edge in &diagram.edges {
        let (Some(from), Some(to)) = (diagram.nodes.get(edge.from), diagram.nodes.get(edge.to))
        else {
            continue;
        };
        let x1 = from.x + from.w;
        let y1 = from.y + HEADER + ROW * 0.6;
        let x2 = to.x;
        let y2 = to.y + HEADER + ROW * 0.6;
        let mid = (x1 + x2) / 2.0;
        out.push_str(&format!(
            "<path d=\"M {x1:.0} {y1:.0} C {mid:.0} {y1:.0}, {mid:.0} {y2:.0}, {x2:.0} {y2:.0}\" fill=\"none\" stroke=\"#4f7cff\" stroke-width=\"1.5\" marker-end=\"url(#arrow)\"/>\n"
        ));
    }
    out.push_str("<defs><marker id=\"arrow\" markerWidth=\"8\" markerHeight=\"8\" refX=\"7\" refY=\"3\" orient=\"auto\"><path d=\"M0,0 L7,3 L0,6 z\" fill=\"#4f7cff\"/></marker></defs>\n");
    for node in &diagram.nodes {
        out.push_str(&format!(
            "<g><rect x=\"{x:.0}\" y=\"{y:.0}\" width=\"{w:.0}\" height=\"{h:.0}\" rx=\"4\" fill=\"#1a2230\" stroke=\"#33415a\"/>\n",
            x = node.x,
            y = node.y,
            w = node.w,
            h = node.h
        ));
        out.push_str(&format!(
            "<rect x=\"{x:.0}\" y=\"{y:.0}\" width=\"{w:.0}\" height=\"{HEADER:.0}\" rx=\"4\" fill=\"#24304a\"/>\n",
            x = node.x,
            y = node.y,
            w = node.w
        ));
        out.push_str(&format!(
            "<text x=\"{:.0}\" y=\"{:.0}\" fill=\"#e6eefc\" font-size=\"12\" font-weight=\"600\">{}</text>\n",
            node.x + 8.0,
            node.y + 16.0,
            escape(&node.table)
        ));
        for (i, column) in node.columns.iter().enumerate() {
            let key = if node.primary_key.iter().any(|k| k == column) {
                " (PK)"
            } else {
                ""
            };
            out.push_str(&format!(
                "<text x=\"{:.0}\" y=\"{:.0}\" fill=\"#9fb0c8\" font-size=\"11\">{}</text>\n",
                node.x + 8.0,
                node.y + HEADER + ROW * (i as f32 + 0.8),
                escape(&format!("{column}{key}"))
            ));
        }
        out.push_str("</g>\n");
    }
    out.push_str("</svg>\n");
    out
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The store key a layout's overrides live under. One key per connection *and* schema, because the
/// same table name means different pictures in two schemas.
fn layout_key(conn: &str, schema: Option<&str>) -> String {
    format!("diagram.layout.{conn}.{}", schema.unwrap_or("*"))
}

fn reverse_engineer(session: &mut crate::Session, p: &crate::Params) -> Result<serde_json::Value> {
    let index = session.resolve_conn(p)?;
    let schema = p.str_opt("schema");
    let conn = session
        .conns
        .get(index)
        .map(|c| c.cfg.id.clone())
        .unwrap_or_default();
    let doc = {
        let catalog = session.catalog_of(index)?;
        nook_model::DiagramDocument::from_catalog(&conn, catalog, schema.as_deref())
    };
    // The saved overrides are applied on the way out: reverse engineering answers "what is on screen",
    // and what is on screen includes where the person put the boxes.
    let mut doc = doc;
    if let Some(saved) = crate::store::load_ui_state(&layout_key(&conn, schema.as_deref()))? {
        if let Ok(overrides) =
            serde_json::from_str::<std::collections::BTreeMap<String, [f32; 2]>>(&saved)
        {
            for (key, [x, y]) in overrides {
                doc.place(&key, x, y);
            }
        }
    }
    Ok(json!({
        "version": doc.version,
        "conn": doc.conn,
        "schema": doc.schema,
        "boxes": doc.boxes.iter().map(|(k, [x, y])| json!({"key": k, "x": x, "y": y}))
            .collect::<Vec<_>>(),
        "tables": doc.tables.iter().map(|t| json!({
            "key": t.key(), "name": t.name, "columns": t.columns.len(),
            "primary_key": t.primary_key(),
        })).collect::<Vec<_>>(),
        "model": doc,
    }))
}

fn forward_engineer(session: &mut crate::Session, p: &crate::Params) -> Result<serde_json::Value> {
    let raw = p
        .get("model")
        .cloned()
        .ok_or_else(|| Error::config("pass \"model\" — a diagram.modelFile document"))?;
    let doc: nook_model::DiagramDocument = serde_json::from_value(raw)
        .map_err(|e| Error::config(format!("that is not a model document: {e}")))?;
    if doc.tables.is_empty() {
        return Err(Error::config("the model has no tables to engineer"));
    }
    let index = session.resolve_conn(p)?;
    let dialect = crate::cmd::require_session_dialect(session, index, "forward engineering")?;
    let statements = nook_model::forward_engineer(&doc, dialect)?;
    let script = statements.join("\n");
    let out = p.str_opt("path");
    match out {
        Some(path) => {
            let path = crate::cmd::grid::expand(&path, &session.home);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| Error::io(format!("create {}: {e}", parent.display())))?;
            }
            std::fs::write(&path, &script)
                .map_err(|e| Error::io(format!("write {}: {e}", path.display())))?;
            Ok(json!({
                "path": path.to_string_lossy(),
                "statements": statements,
                "bytes": script.len(),
            }))
        }
        None => Ok(json!({ "statements": statements, "script": script })),
    }
}

fn manual_layout(session: &mut crate::Session, p: &crate::Params) -> Result<serde_json::Value> {
    let index = session.resolve_conn(p)?;
    let conn = session
        .conns
        .get(index)
        .map(|c| c.cfg.id.clone())
        .unwrap_or_default();
    let schema = p.str_opt("schema");
    let key = layout_key(&conn, schema.as_deref());
    if p.bool_opt("reset", false) {
        // Clearing is a write of an empty map, not a delete: the store has no delete, and an empty
        // map and an absent key mean the same thing to every reader.
        crate::store::save_ui_state(&key, "{}")?;
        return Ok(json!({ "conn": conn, "schema": schema, "positions": {}, "reset": true }));
    }
    let mut current: std::collections::BTreeMap<String, [f32; 2]> =
        match crate::store::load_ui_state(&key)? {
            Some(saved) => serde_json::from_str(&saved).unwrap_or_default(),
            None => Default::default(),
        };
    let positions = p
        .get("positions")
        .and_then(|v| v.as_object())
        .ok_or_else(|| Error::config(r#"pass "positions" — {"key":[x,y]} — or "reset": true"#))?;
    let mut moved = 0;
    for (k, v) in positions {
        let pair = v
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or_else(|| Error::config(format!("'{k}' needs [x, y]")))?;
        let x = pair[0]
            .as_f64()
            .ok_or_else(|| Error::config(format!("'{k}' x is not a number")))?;
        let y = pair[1]
            .as_f64()
            .ok_or_else(|| Error::config(format!("'{k}' y is not a number")))?;
        current.insert(k.clone(), [x as f32, y as f32]);
        moved += 1;
    }
    let encoded = serde_json::to_string(&current)
        .map_err(|e| Error::config(format!("encode positions: {e}")))?;
    crate::store::save_ui_state(&key, &encoded)?;
    Ok(json!({
        "conn": conn,
        "schema": schema,
        "positions": current.iter().map(|(k, [x, y])| json!({"key": k, "x": x, "y": y}))
            .collect::<Vec<_>>(),
        "moved": moved,
        "total": current.len(),
    }))
}

fn model_file(session: &mut crate::Session, p: &crate::Params) -> Result<serde_json::Value> {
    let path = crate::cmd::grid::expand(&p.str_arg("path")?, &session.home);
    let action = p.str_opt("action").unwrap_or_else(|| "save".into());
    match action.as_str() {
        "save" => {
            let index = session.resolve_conn(p)?;
            let schema = p.str_opt("schema");
            let conn = session
                .conns
                .get(index)
                .map(|c| c.cfg.id.clone())
                .unwrap_or_default();
            let mut doc = {
                let catalog = session.catalog_of(index)?;
                nook_model::DiagramDocument::from_catalog(&conn, catalog, schema.as_deref())
            };
            if let Some(saved) = crate::store::load_ui_state(&layout_key(&conn, schema.as_deref()))?
            {
                if let Ok(overrides) =
                    serde_json::from_str::<std::collections::BTreeMap<String, [f32; 2]>>(&saved)
                {
                    for (key, [x, y]) in overrides {
                        doc.place(&key, x, y);
                    }
                }
            }
            let text = serde_json::to_string_pretty(&doc)
                .map_err(|e| Error::config(format!("encode model: {e}")))?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| Error::io(format!("create {}: {e}", parent.display())))?;
            }
            std::fs::write(&path, &text)
                .map_err(|e| Error::io(format!("write {}: {e}", path.display())))?;
            session.log(
                crate::Level::Success,
                format!("model written: {}", path.display()),
            );
            Ok(json!({
                "path": path.to_string_lossy(),
                "bytes": text.len(),
                "tables": doc.tables.len(),
                "boxes": doc.boxes.len(),
            }))
        }
        "load" => {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| Error::io(format!("read {}: {e}", path.display())))?;
            let doc: nook_model::DiagramDocument = serde_json::from_str(&text).map_err(|e| {
                Error::config(format!("{} is not a model document: {e}", path.display()))
            })?;
            // Loading restores the positions into the store too, so reopening the diagram shows the
            // saved layout rather than the deterministic one.
            let key = layout_key(&doc.conn, doc.schema.as_deref());
            let encoded = serde_json::to_string(&doc.boxes)
                .map_err(|e| Error::config(format!("encode positions: {e}")))?;
            crate::store::save_ui_state(&key, &encoded)?;
            Ok(json!({
                "path": path.to_string_lossy(),
                "version": doc.version,
                "conn": doc.conn,
                "schema": doc.schema,
                "tables": doc.tables.len(),
                "boxes": doc.boxes.len(),
                "model": doc,
            }))
        }
        other => Err(Error::config(format!(
            "unknown action '{other}'; use save or load"
        ))),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use nook_model::{Column, ForeignKey, Schema, Table};

    fn catalog() -> nook_model::Catalog {
        let mut users = Table::new(None, "users");
        let mut id = Column::new("id", "int");
        id.primary_key = true;
        users.columns.push(id);
        users.columns.push(Column::new("email", "text"));
        let mut posts = Table::new(None, "posts");
        posts.columns.push(Column::new("id", "int"));
        posts.columns.push(Column::new("author_id", "int"));
        posts.foreign_keys.push(ForeignKey {
            name: "fk".into(),
            columns: vec!["author_id".into()],
            ref_table: "users".into(),
            ref_columns: vec!["id".into()],
            ..ForeignKey::default()
        });
        nook_model::Catalog {
            database: Some("shop".into()),
            schemas: vec![Schema {
                name: "main".into(),
                tables: vec![users, posts],
                ..Default::default()
            }],
            ..nook_model::Catalog::default()
        }
    }

    #[test]
    fn svg_contains_boxes_edges_and_no_script() {
        let diagram = nook_model::layout_diagram(&catalog(), None);
        let svg = to_svg(&diagram, "shop · main");
        assert!(svg.starts_with("<svg"));
        assert!(svg.ends_with("</svg>\n"));
        assert!(svg.contains("users"));
        assert!(svg.contains("author_id"));
        assert!(svg.contains("marker-end"));
        assert!(!svg.contains("<script"));
        assert!(!svg.contains("http://") || svg.contains("xmlns=\"http://www.w3.org/2000/svg\""));
        assert_eq!(svg.matches("<g>").count(), 2);
    }

    #[test]
    fn svg_escapes_hostile_names() {
        let mut catalog = catalog();
        if let Some(table) = catalog.schemas[0].tables.first_mut() {
            table.name = "<script>alert(1)</script>".into();
        }
        let svg = to_svg(&nook_model::layout_diagram(&catalog, None), "x & y");
        assert!(!svg.contains("<script>alert"));
        assert!(svg.contains("&lt;script&gt;"));
        assert!(svg.contains("x &amp; y"));
    }

    #[test]
    fn pdf_of_a_diagram_has_a_header_and_a_trailer() {
        let diagram = nook_model::layout_diagram(&catalog(), None);
        let bytes = to_pdf(&diagram, "shop · main").expect("a PDF");
        assert!(bytes.starts_with(b"%PDF-"));
        let end = bytes
            .iter()
            .rposition(|b| !b.is_ascii_whitespace())
            .expect("tail");
        assert!(bytes[end.saturating_sub(4)..=end].ends_with(b"%%EOF"));
    }

    #[test]
    fn pdf_refuses_a_label_outside_latin1() {
        let mut catalog = catalog();
        if let Some(table) = catalog.schemas[0].tables.first_mut() {
            table.name = "clients_日本".into();
        }
        let diagram = nook_model::layout_diagram(&catalog, None);
        let err = to_pdf(&diagram, "shop").unwrap_err().to_string();
        assert!(err.contains("clients_日本"), "{err}");
        assert!(err.contains("Latin-1"), "{err}");
    }

    #[test]
    fn diagram_commands_need_a_catalog() {
        let mut session = crate::Session::new();
        assert!(er_diagram(&mut session, &crate::Params::none()).is_err());
        assert!(export_svg(&mut session, &crate::Params::none()).is_err());
        assert!(export_pdf(&mut session, &crate::Params::none()).is_err());
        assert!(table_card(&mut session, &crate::Params::none()).is_err());
    }
}
