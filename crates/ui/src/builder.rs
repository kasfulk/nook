//! The query builders: compile a SELECT from the catalog and put it in the tab's editor, and show a
//! result someone pinned before a later run could replace it.
//!
//! Both are bands on the query tab rather than dialogs, because their destination is the editor
//! underneath. The SQL itself always comes from an engine command: this module only assembles the
//! parameters and paints the answer, so a value typed into a condition is data the engine quotes.

use egui::{RichText, Sense};
use nook_engine::{Level, Session};
use serde_json::json;

use crate::app::{FilterForm, UiState};
use crate::strings::tr;
use crate::table::{self, TableColumn, TableEvent, TableView};
use crate::theme::{self as design, Emphasis, Mark, Tokens};

/// The band's floor: below this it scrolls rather than collapsing to a strip of clipped controls.
const BAND_MIN_H: f32 = 180.0;
/// The room the editor keeps whatever the band does, and the band's cap.
const EDITOR_MIN_H: f32 = 220.0;
const TABLE_W: f32 = 200.0;
const ALIAS_W: f32 = 120.0;
const LIMIT_W: f32 = 72.0;
const NO_HIDDEN: &[String] = &[];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Find,
    Aggregate,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Find => "Find",
            Self::Aggregate => "Aggregate",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AggRow {
    pub func: String,
    pub column: String,
    pub alias: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BuilderForm {
    pub kind: Kind,
    pub tables: Vec<String>,
    pub table: String,
    pub columns: Vec<String>,
    pub conditions: Vec<nook_engine::filter::Filter>,
    pub draft: Option<FilterForm>,
    pub orders: Vec<(String, bool)>,
    pub order_col: String,
    pub order_desc: bool,
    pub group: Vec<String>,
    pub group_col: String,
    pub aggs: Vec<AggRow>,
    pub limit: String,
    pub error: Option<String>,
}

impl Default for BuilderForm {
    fn default() -> Self {
        Self {
            kind: Kind::Find,
            tables: Vec::new(),
            table: String::new(),
            columns: Vec::new(),
            conditions: Vec::new(),
            draft: None,
            orders: Vec::new(),
            order_col: String::new(),
            order_desc: false,
            group: Vec::new(),
            group_col: String::new(),
            aggs: Vec::new(),
            limit: "200".to_string(),
            error: None,
        }
    }
}

/// Fill a fresh form from the active tab's connection. The kind is the opener's choice — the toolbar
/// opens Find, the control channel may ask for either — so it survives the reset.
pub fn seed(session: &mut Session, form: &mut BuilderForm) {
    let kind = form.kind;
    *form = BuilderForm {
        kind,
        ..BuilderForm::default()
    };
    let conn = session.active_tab().ok().and_then(|t| t.conn);
    if let Some(conn) = conn {
        if let Ok(catalog) = session.catalog_of(conn) {
            form.tables = catalog.table_keys();
        }
    }
    if let Some(first) = form.tables.first() {
        form.table = first.clone();
    }
    refresh_columns(session, form);
}

/// The columns of the chosen table, resolved the way the engine resolves a table: the catalog keys
/// carry the schema (`public.orders`), so the key is parsed before the lookup.
pub fn columns(session: &Session, form: &BuilderForm) -> Vec<String> {
    let Some(conn) = session.active_tab().ok().and_then(|t| t.conn) else {
        return Vec::new();
    };
    let reference = nook_engine::TableRef::parse(&form.table);
    match session.table_of(conn, reference.schema.as_deref(), &reference.table) {
        Ok(table) => table.column_names(),
        Err(_) => Vec::new(),
    }
}

/// A table change invalidates every column-based row. Clearing them is cheaper and safer than
/// keeping a condition that would silently compile against a different table.
fn refresh_columns(session: &Session, form: &mut BuilderForm) {
    form.columns = columns(session, form);
    form.conditions.clear();
    form.orders.clear();
    form.group.clear();
    for agg in &mut form.aggs {
        agg.column.clear();
    }
    form.order_col = form.columns.first().cloned().unwrap_or_default();
    form.group_col = form.columns.first().cloned().unwrap_or_default();
    form.error = None;
}

/// Paint the band when it is open, and run what its controls asked for. The form is a working copy:
/// a frame that is only painting never writes to the engine.
pub fn band(ui: &mut egui::Ui, session: &mut Session, state: &mut UiState, tokens: &Tokens) {
    if state.builder_band.is_none() {
        return;
    }
    let mut form = state.builder_band.clone().unwrap_or_default();
    if form.columns.is_empty() && !form.table.is_empty() {
        form.columns = columns(session, &form);
    }
    let mut insert = false;
    let mut dismiss = false;
    let cap = (ui.available_height() - EDITOR_MIN_H).max(BAND_MIN_H);

    egui::Frame::new()
        .fill(tokens.panel_alt)
        .inner_margin(egui::Margin::symmetric(design::S6, design::S5))
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, true])
                .max_height(cap)
                .show(ui, |ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = f32::from(design::S5);
                        head(ui, tokens, &mut form, &mut dismiss);
                        rule(ui, tokens);
                        table_row(ui, session, tokens, &mut form);
                        rule(ui, tokens);
                        match form.kind {
                            Kind::Find => find_rows(ui, tokens, &mut form),
                            Kind::Aggregate => aggregate_rows(ui, tokens, &mut form),
                        }
                        rule(ui, tokens);
                        foot(ui, tokens, &mut form, &mut insert, &mut dismiss);
                    });
                });
        });

    if dismiss {
        state.builder_band = None;
        return;
    }
    if insert {
        insert_sql(session, &form, state);
        if state.builder_band.is_none() {
            return;
        }
    }
    state.builder_band = Some(form);
}

fn head(ui: &mut egui::Ui, tokens: &Tokens, form: &mut BuilderForm, dismiss: &mut bool) {
    let title = match form.kind {
        Kind::Find => tr("Find builder"),
        Kind::Aggregate => tr("Aggregate builder"),
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = f32::from(design::S5);
        ui.label(
            RichText::new(title)
                .font(tokens.font(design::T_XL))
                .color(tokens.text),
        );
        let options = [
            (Kind::Find.label(), form.kind == Kind::Find),
            (Kind::Aggregate.label(), form.kind == Kind::Aggregate),
        ];
        if let Some(index) = design::segmented(ui, tokens, &options) {
            form.kind = if index == 0 {
                Kind::Find
            } else {
                Kind::Aggregate
            };
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if design::toolbar_button(
                ui,
                tokens,
                tr("Close"),
                Some(Mark::Glyph(crate::icons::Glyph::X)),
                tokens.panel_high,
                Emphasis::Plain,
                true,
                |_| {},
            )
            .clicked()
            {
                *dismiss = true;
            }
        });
    });
}

fn rule(ui: &mut egui::Ui, tokens: &Tokens) {
    let (rect, _) =
        ui.allocate_exact_size(egui::Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().hline(
        rect.left()..=rect.right(),
        rect.center().y,
        egui::Stroke::new(1.0, tokens.stroke),
    );
}

fn table_row(ui: &mut egui::Ui, session: &mut Session, tokens: &Tokens, form: &mut BuilderForm) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(tr("Table")).color(tokens.text_dim));
        let mut chosen = form.table.clone();
        egui::ComboBox::from_id_salt("builder-table")
            .selected_text(if chosen.is_empty() {
                tr("table").to_string()
            } else {
                chosen.clone()
            })
            .width(TABLE_W)
            .show_ui(ui, |ui| {
                for table in &form.tables {
                    if ui.selectable_label(chosen == *table, table).clicked() {
                        chosen = table.clone();
                    }
                }
            });
        if chosen != form.table {
            form.table = chosen;
            refresh_columns(session, form);
        }
    });
}

fn find_rows(ui: &mut egui::Ui, tokens: &Tokens, form: &mut BuilderForm) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = f32::from(design::S2);
        ui.label(RichText::new(tr("WHERE")).color(tokens.text_dim));
        let mut remove = None;
        for (position, condition) in form.conditions.iter().enumerate() {
            let label = format!("{} ×", condition_label(condition));
            if design::chip(ui, tokens, &label, tokens.text)
                .on_hover_text(tr("Click to remove this condition"))
                .interact(Sense::click())
                .clicked()
            {
                remove = Some(position);
            }
        }
        if let Some(position) = remove {
            form.conditions.remove(position);
        }
        if form.draft.is_none()
            && design::ghost_button(
                ui,
                tokens,
                tr("+ Add filter"),
                Some(Mark::Glyph(crate::icons::Glyph::Plus)),
                true,
            )
            .clicked()
        {
            form.draft = Some(FilterForm::default());
        }
    });
    if let Some(draft) = form.draft.clone() {
        let mut draft = Some(draft);
        ui.horizontal(|ui| {
            if let Some(condition) = filter_form_ui(ui, tokens, &form.columns, &mut draft) {
                form.conditions.push(condition);
            }
        });
        form.draft = draft;
    }
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = f32::from(design::S2);
        ui.label(RichText::new(tr("ORDER BY")).color(tokens.text_dim));
        let mut remove = None;
        for (position, (column, desc)) in form.orders.iter().enumerate() {
            let arrow = if *desc { "↓" } else { "↑" };
            let label = format!("{column} {arrow} ×");
            if design::chip(ui, tokens, &label, tokens.text)
                .interact(Sense::click())
                .clicked()
            {
                remove = Some(position);
            }
        }
        if let Some(position) = remove {
            form.orders.remove(position);
        }
        let mut chosen = form.order_col.clone();
        egui::ComboBox::from_id_salt("builder-order-col")
            .selected_text(if chosen.is_empty() {
                tr("column").to_string()
            } else {
                chosen.clone()
            })
            .width(TABLE_W)
            .show_ui(ui, |ui| {
                for column in &form.columns {
                    if ui.selectable_label(chosen == *column, column).clicked() {
                        chosen = column.clone();
                    }
                }
            });
        form.order_col = chosen;
        egui::ComboBox::from_id_salt("builder-order-dir")
            .selected_text(if form.order_desc { "desc" } else { "asc" })
            .width(80.0)
            .show_ui(ui, |ui| {
                if ui.selectable_label(!form.order_desc, "asc").clicked() {
                    form.order_desc = false;
                }
                if ui.selectable_label(form.order_desc, "desc").clicked() {
                    form.order_desc = true;
                }
            });
        if design::ghost_button(
            ui,
            tokens,
            tr("Add"),
            Some(Mark::Glyph(crate::icons::Glyph::Plus)),
            true,
        )
        .clicked()
            && !form.order_col.is_empty()
        {
            form.orders.push((form.order_col.clone(), form.order_desc));
        }
    });
}
fn aggregate_rows(ui: &mut egui::Ui, tokens: &Tokens, form: &mut BuilderForm) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = f32::from(design::S2);
        ui.label(RichText::new(tr("GROUP")).color(tokens.text_dim));
        let mut remove = None;
        for (position, column) in form.group.iter().enumerate() {
            let label = format!("{column} ×");
            if design::chip(ui, tokens, &label, tokens.text)
                .interact(Sense::click())
                .clicked()
            {
                remove = Some(position);
            }
        }
        if let Some(position) = remove {
            form.group.remove(position);
        }
        let mut chosen = form.group_col.clone();
        egui::ComboBox::from_id_salt("builder-group-col")
            .selected_text(if chosen.is_empty() {
                tr("column").to_string()
            } else {
                chosen.clone()
            })
            .width(TABLE_W)
            .show_ui(ui, |ui| {
                for column in &form.columns {
                    if ui.selectable_label(chosen == *column, column).clicked() {
                        chosen = column.clone();
                    }
                }
            });
        form.group_col = chosen;
        if design::ghost_button(
            ui,
            tokens,
            tr("Add"),
            Some(Mark::Glyph(crate::icons::Glyph::Plus)),
            true,
        )
        .clicked()
            && !form.group_col.is_empty()
        {
            form.group.push(form.group_col.clone());
        }
    });
    let mut removed = None;
    for (position, agg) in form.aggs.iter_mut().enumerate() {
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt(format!("builder-agg-func-{position}"))
                .selected_text(if agg.func.is_empty() {
                    tr("func").to_string()
                } else {
                    agg.func.clone()
                })
                .width(120.0)
                .show_ui(ui, |ui| {
                    for func in nook_engine::report::aggregates() {
                        if ui.selectable_label(agg.func == *func, *func).clicked() {
                            agg.func = (*func).to_string();
                        }
                    }
                });
            let mut chosen = agg.column.clone();
            egui::ComboBox::from_id_salt(format!("builder-agg-col-{position}"))
                .selected_text(if chosen.is_empty() {
                    tr("(all rows)").to_string()
                } else {
                    chosen.clone()
                })
                .width(140.0)
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(chosen.is_empty(), tr("(all rows)"))
                        .clicked()
                    {
                        chosen.clear();
                    }
                    for column in &form.columns {
                        if ui.selectable_label(chosen == *column, column).clicked() {
                            chosen = column.clone();
                        }
                    }
                });
            agg.column = chosen;
            ui.add(
                egui::TextEdit::singleline(&mut agg.alias)
                    .desired_width(ALIAS_W)
                    .hint_text(tr("alias")),
            );
            if design::ghost_button(ui, tokens, "×", None, true).clicked() {
                removed = Some(position);
            }
        });
    }
    if let Some(position) = removed {
        form.aggs.remove(position);
    }
    if design::ghost_button(
        ui,
        tokens,
        tr("+ Add aggregate"),
        Some(Mark::Glyph(crate::icons::Glyph::Plus)),
        true,
    )
    .clicked()
    {
        form.aggs.push(AggRow {
            func: "count".to_string(),
            column: String::new(),
            alias: String::new(),
        });
    }
}

fn foot(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    form: &mut BuilderForm,
    insert: &mut bool,
    dismiss: &mut bool,
) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = f32::from(design::S4);
        ui.label(RichText::new(tr("Limit")).color(tokens.text_dim));
        ui.add(
            egui::TextEdit::singleline(&mut form.limit)
                .desired_width(LIMIT_W)
                .hint_text("200"),
        );
        if let Some(error) = form.error.as_deref() {
            ui.label(RichText::new(error).color(tokens.error));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if design::ghost_button(
                ui,
                tokens,
                tr("Cancel"),
                Some(Mark::Glyph(crate::icons::Glyph::Ban)),
                true,
            )
            .clicked()
            {
                *dismiss = true;
            }
            if design::accent_button(
                ui,
                tokens,
                tr("Insert into editor"),
                Some(Mark::Glyph(crate::icons::Glyph::ClipboardPaste)),
                true,
            )
            .clicked()
            {
                *insert = true;
            }
        });
    });
    if let Some(error) = form.error.clone() {
        design::error_band(ui, tokens, tr("Cannot build"), &error, |_| {});
    }
}

fn insert_sql(session: &mut Session, form: &BuilderForm, state: &mut UiState) {
    let limit: i64 = match form.limit.trim().parse() {
        Ok(n) => n,
        Err(_) => {
            state.builder_band = Some(BuilderForm {
                error: Some("limit must be a whole number".to_string()),
                ..form.clone()
            });
            return;
        }
    };
    let mut params = json!({ "table": form.table, "limit": limit });
    if let Some(conn) = session.active_tab().ok().and_then(|t| t.conn) {
        if let Some(conn) = session.conns.get(conn) {
            params["conn"] = json!(conn.cfg.id.clone());
        }
    }
    let (command, message) = match form.kind {
        Kind::Find => {
            params["filters"] = json!(form
                .conditions
                .iter()
                .map(condition_json)
                .collect::<Vec<_>>());
            params["order"] = json!(form
                .orders
                .iter()
                .map(|(column, desc)| json!({ "column": column, "desc": desc }))
                .collect::<Vec<_>>());
            (
                "sql.findBuilder",
                "find builder: SQL inserted into the editor",
            )
        }
        Kind::Aggregate => {
            params["group"] = json!(form.group);
            params["aggs"] = json!(form
                .aggs
                .iter()
                .filter(|agg| !agg.func.is_empty())
                .map(|agg| {
                    let mut item = json!({ "func": agg.func });
                    if !agg.column.is_empty() {
                        item["column"] = json!(agg.column);
                    }
                    if !agg.alias.is_empty() {
                        item["alias"] = json!(agg.alias);
                    }
                    item
                })
                .collect::<Vec<_>>());
            (
                "sql.aggregateBuilder",
                "aggregate builder: SQL inserted into the editor",
            )
        }
    };
    match session.run(command, params) {
        Ok(value) => match value["sql"].as_str() {
            Some(sql) => {
                let index = session.active_tab;
                if let Some(index) = index {
                    if let Some(tab) = session.tabs.get_mut(index) {
                        tab.sql.text = sql.to_string();
                    }
                }
                state.editor_dirty = true;
                state.builder_band = None;
                session.log(Level::Info, message);
            }
            None => {
                state.builder_band = Some(BuilderForm {
                    error: Some("the builder returned no SQL".to_string()),
                    ..form.clone()
                });
            }
        },
        Err(e) => {
            state.builder_band = Some(BuilderForm {
                error: Some(e.to_string()),
                ..form.clone()
            });
        }
    }
}

/// A pinned result is a copy the engine made: no editor, no run control, just the rows and the
/// statement that produced them.
pub fn pinned_view(
    ui: &mut egui::Ui,
    session: &mut Session,
    index: usize,
    state: &mut UiState,
    tokens: &Tokens,
) {
    let Some(pinned) = session.tabs.get(index).and_then(|tab| tab.pinned.as_ref()) else {
        ui.label(RichText::new(tr("No pinned result")).color(tokens.text_dim));
        return;
    };
    design::ro_banner(
        ui,
        tokens,
        tr("Pinned result"),
        "A snapshot of a query result; it is read-only",
        |_| {},
    );
    ui.add(
        egui::Label::new(
            RichText::new(&pinned.statement)
                .font(tokens.mono(design::T_XS))
                .color(tokens.text_dim),
        )
        .truncate(),
    );
    let columns: Vec<TableColumn> = pinned
        .result
        .columns
        .iter()
        .enumerate()
        .map(|(position, name)| {
            TableColumn::new(
                name.clone(),
                pinned
                    .result
                    .column_types
                    .get(position)
                    .cloned()
                    .unwrap_or_default(),
            )
        })
        .collect();
    // The table paints its head above `height` and the stamp row below it; both are reserved so
    // the footer never clips against the status bar.
    let height = (ui.available_height() - design::HEAD_H - 40.0).max(design::HEAD_H);
    let table = state.table(index);
    let mut view = TableView {
        columns: &columns,
        hidden: NO_HIDDEN,
        foreign_keys: &[],
        rows: &pinned.result.rows,
        pending: Vec::new(),
        inserted: Vec::new(),
        selected: table.selected,
        anchor: table.anchor,
        sort: None,
        editable: false,
        sortable: false,
        gutter: true,
        height,
        row_h: design::row_h(session.settings.density),
        empty_text: "no rows",
        row_menu: None,
        widths: &[],
    };
    match table::show(
        ui,
        tokens,
        &mut view,
        table,
        egui::Id::new(("pinned", index)),
    ) {
        TableEvent::Select(row, column) => {
            table.selected = Some((row, column));
            table.anchor = Some((row, column));
        }
        TableEvent::SelectExtend(row, column) => {
            if table.anchor.is_none() {
                table.anchor = Some((row, column));
            }
            table.selected = Some((row, column));
        }
        TableEvent::Cancel => table.stop_edit(),
        _ => {}
    }
    let time = if pinned.at == 0 {
        tr("pinned at an unknown time").to_string()
    } else {
        format!("pinned {}", pinned.at)
    };
    ui.label(
        RichText::new(format!("{} rows · {}", pinned.result.row_count(), time))
            .font(tokens.mono(design::T_XS))
            .color(tokens.text_dim),
    );
}

/// What a filter chip says: the condition as a person reads it, not as SQL. Shared with the data
/// grid so a chip never hides the value it sends.
pub(crate) fn condition_label(condition: &nook_engine::filter::Filter) -> String {
    let value = match &condition.value {
        None => String::new(),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .map(scalar_label)
            .collect::<Vec<_>>()
            .join(", "),
        Some(other) => scalar_label(other),
    };
    match condition.op.as_str() {
        "is null" | "is not null" => format!("{} {}", condition.column, condition.op),
        _ => format!("{} {} {}", condition.column, condition.op, value),
    }
}

fn scalar_label(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The condition as the engine's `filters` parameter takes it.
pub(crate) fn condition_json(condition: &nook_engine::filter::Filter) -> serde_json::Value {
    let mut out = json!({
        "column": condition.column,
        "op": condition.op,
    });
    if let Some(value) = &condition.value {
        out["value"] = value.clone();
    }
    out
}

/// The half-typed condition. The value is data — the engine quotes it — so this never parses SQL.
pub(crate) fn filter_form_ui(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    columns: &[String],
    draft: &mut Option<FilterForm>,
) -> Option<nook_engine::filter::Filter> {
    let mut form = draft.clone()?;
    let mut outcome = None;
    egui::ComboBox::from_id_salt("filter-column")
        .selected_text(if form.column.is_empty() {
            tr("column").to_string()
        } else {
            form.column.clone()
        })
        .width(120.0)
        .show_ui(ui, |ui| {
            for column in columns {
                if ui
                    .selectable_label(form.column == *column, column)
                    .clicked()
                {
                    form.column = column.clone();
                }
            }
        });
    egui::ComboBox::from_id_salt("filter-op")
        .selected_text(if form.op.is_empty() {
            tr("op").to_string()
        } else {
            form.op.clone()
        })
        .width(84.0)
        .show_ui(ui, |ui| {
            for op in nook_engine::filter::OPERATORS {
                if ui.selectable_label(form.op == *op, *op).clicked() {
                    form.op = (*op).to_string();
                }
            }
        });
    // `is null` and `is not null` take no value: a box the engine ignores teaches the wrong thing.
    if !matches!(form.op.as_str(), "is null" | "is not null") {
        ui.add(
            egui::TextEdit::singleline(&mut form.value)
                .desired_width(140.0)
                .hint_text(tr("value")),
        );
    }
    let applied = design::accent_button(
        ui,
        tokens,
        tr("Add"),
        Some(Mark::Glyph(crate::icons::Glyph::Plus)),
        true,
    )
    .clicked();
    let cancelled = design::ghost_button(
        ui,
        tokens,
        tr("Cancel"),
        Some(Mark::Glyph(crate::icons::Glyph::Ban)),
        true,
    )
    .clicked()
        || ui.input(|i| i.key_pressed(egui::Key::Escape));
    if cancelled {
        *draft = None;
    } else if applied {
        outcome = Some(condition_from_form(&form));
        // The caller adds the condition; leaving the draft open would let a second click add it twice.
        *draft = None;
    } else {
        // Typed input lives in the form, so it has to go back into the draft or the next frame
        // clones a stale one and the form closes.
        *draft = Some(form);
    }
    outcome
}

/// A list operator splits on commas, and `between` needs exactly two — the compiler refuses what
/// does not fit, so this does not guess a shape.
pub(crate) fn condition_from_form(form: &FilterForm) -> nook_engine::filter::Filter {
    let op = if form.op.is_empty() {
        "=".to_string()
    } else {
        form.op.clone()
    };
    let value = match op.as_str() {
        "is null" | "is not null" => None,
        "in" | "between" => Some(serde_json::Value::Array(
            form.value
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| serde_json::Value::String(value.to_string()))
                .collect(),
        )),
        _ => Some(serde_json::Value::String(form.value.clone())),
    };
    nook_engine::filter::Filter {
        column: form.column.clone(),
        op,
        value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::ClippedShape;

    type Painted = Vec<(String, egui::Rect)>;

    /// The editor fixture: one connection with `customers(id, city)`, a refreshed catalog and one
    /// active query tab. The config directory is private so concurrent tests cannot race on it.
    fn session(name: &str) -> Session {
        let path =
            std::env::temp_dir().join(format!("nook-builder-{}-{name}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut session = Session::new();
        session
            .conns
            .push(nook_engine::Conn::new(nook_core::ConnectionConfig::sqlite(
                path.to_string_lossy(),
            )));
        session.active_conn = Some(0);
        nook_engine::cmd::open_now(&mut session, 0).expect("the fixture database opens");
        nook_engine::cmd::run_sql(
            &mut session,
            0,
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, city TEXT NOT NULL);\
             INSERT INTO customers (city) VALUES ('London'), ('Lima');",
            Some(10),
        )
        .expect("the fixture schema is valid");
        nook_engine::cmd::refresh_catalog(&mut session, 0).expect("the catalog refreshes");
        let index = session.add_tab(nook_engine::TabKind::Query, "Query", Some(0));
        session.active_tab = Some(index);
        session
    }

    fn form(session: &mut Session, kind: Kind) -> BuilderForm {
        let mut form = BuilderForm {
            kind,
            ..BuilderForm::default()
        };
        seed(session, &mut form);
        form
    }

    fn click(pos: egui::Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            },
        ]
    }

    fn paint(
        ctx: &egui::Context,
        tokens: &Tokens,
        size: egui::Vec2,
        events: Vec<egui::Event>,
        render: impl FnOnce(&mut egui::Ui),
    ) -> Painted {
        let pane = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
        let input = egui::RawInput {
            screen_rect: Some(pane),
            events,
            ..Default::default()
        };
        let mut render = Some(render);
        let mut out = ctx.run_ui(input, |ui| {
            if let Some(render) = render.take() {
                egui::CentralPanel::default_margins()
                    .frame(egui::Frame::new().fill(tokens.panel))
                    .show(ui, render);
            }
        });
        out.textures_delta.clear();
        painted(&out.shapes)
    }

    fn frame(
        ctx: &egui::Context,
        session: &mut Session,
        state: &mut UiState,
        tokens: &Tokens,
        events: Vec<egui::Event>,
    ) -> Painted {
        paint(ctx, tokens, egui::vec2(1000.0, 800.0), events, |ui| {
            band(ui, session, state, tokens)
        })
    }

    fn painted(shapes: &[ClippedShape]) -> Painted {
        fn walk(shape: &egui::Shape, out: &mut Painted) {
            match shape {
                egui::Shape::Text(text) => {
                    out.push((text.galley.text().to_owned(), text.visual_bounding_rect()))
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    fn rect_of(painted: &Painted, text: &str) -> egui::Rect {
        painted
            .iter()
            .find(|(label, _)| label == text)
            .map(|(_, rect)| *rect)
            .unwrap_or_else(|| panic!("no painted {text:?}: {painted:#?}"))
    }

    fn shows(painted: &Painted, text: &str) -> bool {
        painted.iter().any(|(label, _)| label.contains(text))
    }

    #[test]
    fn the_filter_form_keeps_its_draft_between_frames() {
        let tokens = Tokens::of("dark");
        let ctx = egui::Context::default();
        tokens.apply(&ctx);
        let columns = ["city".to_string(), "id".to_string()];
        let mut draft = Some(FilterForm {
            column: "city".to_string(),
            op: "=".to_string(),
            value: "London".to_string(),
        });
        let mut outcome = None;
        let first = paint(&ctx, &tokens, egui::vec2(600.0, 140.0), Vec::new(), |ui| {
            outcome = filter_form_ui(ui, &tokens, &columns, &mut draft);
        });
        assert!(draft.is_some(), "the draft closed after one frame");
        assert!(outcome.is_none());

        let hit = rect_of(&first, "Add").center();
        paint(&ctx, &tokens, egui::vec2(600.0, 140.0), click(hit), |ui| {
            outcome = filter_form_ui(ui, &tokens, &columns, &mut draft);
        });
        let condition = outcome.expect("Add applies the typed draft");
        assert_eq!(condition.column, "city");
        assert_eq!(condition.op, "=");
        assert_eq!(
            condition.value,
            Some(serde_json::Value::String("London".to_string()))
        );
        assert!(draft.is_none(), "applying closes the draft");
    }

    #[test]
    fn the_order_direction_picker_can_choose_desc() {
        let _guard = nook_engine::test_lock();
        let mut session = session("order-dir");
        let mut state = UiState::default();
        let mut form = form(&mut session, Kind::Find);
        form.order_col = "id".to_string();
        state.builder_band = Some(form);
        let tokens = Tokens::of("dark");
        let ctx = egui::Context::default();
        tokens.apply(&ctx);
        let first = frame(&ctx, &mut session, &mut state, &tokens, Vec::new());
        let combo = rect_of(&first, "asc").center();
        frame(&ctx, &mut session, &mut state, &tokens, click(combo));
        // The popup paints on the frame after the click that opens it.
        let opened = frame(&ctx, &mut session, &mut state, &tokens, Vec::new());
        let option = rect_of(&opened, "desc").center();
        frame(&ctx, &mut session, &mut state, &tokens, click(option));
        let closed = frame(&ctx, &mut session, &mut state, &tokens, Vec::new());
        let add = rect_of(&closed, "Add").center();
        frame(&ctx, &mut session, &mut state, &tokens, click(add));
        let band = state.builder_band.as_ref().expect("the band stays open");
        assert_eq!(
            band.orders,
            vec![("id".to_string(), true)],
            "the picked direction was forgotten when Add fired"
        );
    }

    #[test]
    fn columns_resolve_a_schema_qualified_table_key() {
        let _guard = nook_engine::test_lock();
        let mut session = Session::new();
        session
            .conns
            .push(nook_engine::Conn::new(nook_core::ConnectionConfig::sqlite(
                ":memory:",
            )));
        session.active_conn = Some(0);
        let mut table = nook_model::Table::new(Some("public".to_string()), "orders");
        table.columns = vec![nook_model::Column::new("id", "integer")];
        let mut catalog = nook_model::Catalog::default();
        catalog.schemas.push(nook_model::Schema {
            name: "public".to_string(),
            tables: vec![table],
            ..Default::default()
        });
        if let Some(conn) = session.conns.get_mut(0) {
            conn.catalog = Some(catalog);
        }
        let index = session.add_tab(nook_engine::TabKind::Query, "Query", Some(0));
        session.active_tab = Some(index);
        let form = BuilderForm {
            table: "public.orders".to_string(),
            ..BuilderForm::default()
        };
        assert_eq!(columns(&session, &form), vec!["id".to_string()]);
    }

    #[test]
    fn a_pinned_tab_paints_its_stamp_inside_the_pane() {
        let _guard = nook_engine::test_lock();
        let mut session = session("pinned");
        let result = nook_engine::cmd::run_sql(
            &mut session,
            0,
            "SELECT city FROM customers ORDER BY id",
            Some(10),
        )
        .expect("the pinned query runs");
        let index = session.add_tab(nook_engine::TabKind::Pinned, "Query · pinned", None);
        session.tabs[index].pinned = Some(nook_engine::Pinned {
            statement: "SELECT city FROM customers".to_string(),
            result,
            at: 0,
        });
        let mut state = UiState::default();
        let tokens = Tokens::of("dark");
        let ctx = egui::Context::default();
        tokens.apply(&ctx);
        let pane = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 800.0));
        let input = egui::RawInput {
            screen_rect: Some(pane),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default_margins()
                .frame(egui::Frame::new().fill(tokens.panel))
                .show(ui, |ui| {
                    pinned_view(ui, &mut session, index, &mut state, &tokens)
                });
        });
        out.textures_delta.clear();
        let painted = painted(&out.shapes);
        assert!(shows(&painted, "Pinned result"), "{painted:#?}");
        assert!(shows(&painted, "London"), "{painted:#?}");
        let stamp = rect_of(&painted, "2 rows · pinned at an unknown time");
        assert!(
            stamp.bottom() <= pane.bottom(),
            "the stamp clipped: {stamp:?}"
        );
    }

    #[test]
    fn the_band_paints_its_find_row_and_the_insert_button() {
        let _guard = nook_engine::test_lock();
        let mut session = session("find");
        let mut state = UiState::default();
        state.builder_band = Some(form(&mut session, Kind::Find));
        let tokens = Tokens::of("dark");
        let ctx = egui::Context::default();
        tokens.apply(&ctx);
        let painted = frame(&ctx, &mut session, &mut state, &tokens, Vec::new());
        assert!(shows(&painted, "Find builder"));
        assert!(shows(&painted, "customers"));
        assert!(shows(&painted, "Insert into editor"));
    }

    #[test]
    fn insert_writes_the_compiled_sql_into_the_editor() {
        let _guard = nook_engine::test_lock();
        let mut session = session("insert");
        let mut form = form(&mut session, Kind::Find);
        form.conditions.push(condition_from_form(&FilterForm {
            column: "city".to_string(),
            op: "=".to_string(),
            value: "London".to_string(),
        }));
        let mut state = UiState::default();
        state.builder_band = Some(form);
        let tokens = Tokens::of("dark");
        let ctx = egui::Context::default();
        tokens.apply(&ctx);
        let first = frame(&ctx, &mut session, &mut state, &tokens, Vec::new());
        let hit = rect_of(&first, "Insert into editor").center();
        let _ = frame(&ctx, &mut session, &mut state, &tokens, click(hit));
        let index = session.active_tab.unwrap_or_default();
        let sql = session.tabs[index].sql.text.clone();
        assert!(sql.starts_with("SELECT * FROM"), "{sql}");
        assert!(sql.contains("WHERE \"city\" = 'London'"), "{sql}");
        assert!(state.builder_band.is_none());
    }

    #[test]
    fn the_aggregate_kind_paints_group_and_aggregate_rows() {
        let _guard = nook_engine::test_lock();
        let mut session = session("aggregate");
        let mut state = UiState::default();
        state.builder_band = Some(form(&mut session, Kind::Aggregate));
        let tokens = Tokens::of("dark");
        let ctx = egui::Context::default();
        tokens.apply(&ctx);
        let painted = frame(&ctx, &mut session, &mut state, &tokens, Vec::new());
        assert!(shows(&painted, "Aggregate builder"));
        assert!(shows(&painted, "GROUP"));
        assert!(shows(&painted, "+ Add aggregate"));
        assert!(shows(&painted, "Insert into editor"));
    }
}
