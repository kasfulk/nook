//! The visual trigger / function / sequence editor.
//!
//! One modal serves the three `schema.*Editor` commands. It lists what the connection already has
//! from the catalog cache, shows the selected object's stored definition, and offers a create form
//! whose preview is built by the same `nook_model::ddl` functions the engine runs. Drop goes
//! through the existing typed-name confirmation, so the engine's `confirm` gate stays the authority.

use egui::{CornerRadius, RichText};
use nook_core::Dialect;
use nook_engine::{Level, Session};
use serde_json::{json, Value};

use crate::app::{Confirm, ObjectEditor, ObjectKind, UiState};
use crate::dialogs::{dialog_shell, dialogue_body};
use crate::icons::Glyph;
use crate::strings::tr;
use crate::theme::{self as design, Mark, Tokens};

pub fn show(ui: &mut egui::Ui, session: &mut Session, state: &mut UiState, tokens: &Tokens) {
    let Some(mut editor) = state.object_editor.clone() else {
        return;
    };
    let Some(conn) = session.conns.get(editor.conn) else {
        state.object_editor = None;
        return;
    };
    let conn_id = conn.cfg.id.clone();
    let conn_label = if conn.cfg.name.is_empty() {
        conn_id.clone()
    } else {
        conn.cfg.name.clone()
    };
    let dialect = conn.driver.as_ref().and_then(|d| d.dialect());
    let table_key = editor.table.key();

    // One list call a frame: it reads the cached catalog and runs no query, so the dialog and the
    // palette can never disagree about what exists.
    let list = session.run(
        editor.kind.command(),
        json!({ "conn": conn_id, "action": "list", "table": table_key }),
    );
    let items: Vec<Value> = match &list {
        Ok(value) => value["items"].as_array().cloned().unwrap_or_default(),
        Err(_) => Vec::new(),
    };

    let mut create = false;
    let mut drop = false;
    let mut close = false;
    let response = dialog_shell(ui.ctx(), tokens, "object-editor", design::DIALOG_W, |ui| {
        dialogue_body(ui, |ui| {
            design::section(
                ui,
                tokens,
                Some(glyph(editor.kind)),
                editor.kind.label(),
                None,
            );
            ui.add_space(f32::from(design::S1));
            ui.label(
                RichText::new(&conn_label)
                    .size(11.0)
                    .color(tokens.text_faint),
            );
            ui.add_space(f32::from(design::S5));

            if let Some(refusal) = refusal(editor.kind, dialect) {
                ui.label(RichText::new(refusal).size(12.0).color(tokens.error));
            } else if let Err(error) = &list {
                ui.label(
                    RichText::new(error.to_string())
                        .size(12.0)
                        .color(tokens.error),
                );
            } else {
                object_list(ui, tokens, &mut editor, &items);
                ui.add_space(f32::from(design::S6));
                if editor.selected.is_some() {
                    definition(ui, tokens, &mut editor, &mut drop);
                    ui.add_space(f32::from(design::S6));
                }
                create_form(ui, tokens, &mut editor);
                ui.add_space(f32::from(design::S5));
                preview(ui, tokens, &editor, dialect);
            }

            if let Some(error) = &editor.error {
                ui.add_space(f32::from(design::S3));
                ui.label(
                    RichText::new(error.to_string())
                        .size(12.0)
                        .color(tokens.error),
                );
            }
            if let Some(notice) = &editor.notice {
                ui.add_space(f32::from(design::S3));
                ui.label(RichText::new(notice).size(12.0).color(tokens.ok));
            }

            ui.add_space(f32::from(design::S5));
            ui.horizontal(|ui| {
                if design::primary_button(
                    ui,
                    tokens,
                    "Create",
                    Some(Mark::Glyph(Glyph::Plus)),
                    list.is_ok() && refusal(editor.kind, dialect).is_none(),
                )
                .clicked()
                {
                    create = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if design::ghost_button(
                        ui,
                        tokens,
                        tr("Close"),
                        Some(Mark::Glyph(Glyph::X)),
                        true,
                    )
                    .clicked()
                    {
                        close = true;
                    }
                });
            });
        });
    });

    let close = close || response.should_close();

    if drop {
        if let Some(selected) = editor.selected.clone() {
            state.confirm = Some(drop_confirm(&editor, &conn_id, &table_key, selected));
            state.object_editor = None;
            return;
        }
    }
    if create {
        match create_params(&editor, &conn_id, &table_key) {
            Ok(params) => match session.run(editor.kind.command(), params) {
                Ok(value) => {
                    let made = value["created"].as_str().unwrap_or("").to_string();
                    session.log(Level::Success, format!("created {made}"));
                    editor.notice = Some(format!("created {made}"));
                    editor.error = None;
                    editor.selected = None;
                    editor.stored = None;
                    editor.name.clear();
                    editor.body.clear();
                }
                Err(error) => {
                    session.log(Level::Error, error.to_string());
                    editor.error = Some(error.to_string());
                }
            },
            Err(problem) => editor.error = Some(problem),
        }
    }

    if close {
        state.object_editor = None;
    } else {
        state.object_editor = Some(editor);
    }
}

/// Why this connection cannot hold the chosen object, in the engine's own words. The commands
/// refuse at run time; the dialog says it before a form is filled in, because a form whose every
/// Run fails is a worse answer than a sentence.
fn refusal(kind: ObjectKind, dialect: Option<Dialect>) -> Option<&'static str> {
    match (kind, dialect) {
        (_, None) => Some(
            "this connection does not speak SQL; the trigger, function and sequence editors need a \
             SQL connection",
        ),
        (ObjectKind::Routine, Some(Dialect::Sqlite)) => Some(
            "SQLite has no stored routines; its app-defined functions are registered at connect \
             time, not created here",
        ),
        (ObjectKind::Sequence, Some(Dialect::Sqlite | Dialect::MySql)) => Some(
            "sequences need PostgreSQL or SQL Server; SQLite uses AUTOINCREMENT and MySQL uses \
             AUTO_INCREMENT columns",
        ),
        _ => None,
    }
}

fn glyph(kind: ObjectKind) -> Glyph {
    match kind {
        ObjectKind::Trigger => Glyph::Zap,
        ObjectKind::Routine => Glyph::Sigma,
        ObjectKind::Sequence => Glyph::Hash,
    }
}

/// The existing objects, each row selectable. A pick loads its stored definition.
fn object_list(ui: &mut egui::Ui, tokens: &Tokens, editor: &mut ObjectEditor, items: &[Value]) {
    design::card_frame(tokens).show(ui, |ui| {
        if items.is_empty() {
            ui.label(
                RichText::new("none yet")
                    .size(11.5)
                    .color(tokens.text_faint),
            );
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt("object-list")
            .max_height(130.0)
            .show(ui, |ui| {
                for item in items {
                    let name = item["name"].as_str().unwrap_or_default().to_string();
                    let picked = editor.selected.as_deref() == Some(name.as_str());
                    let mut hit = false;
                    ui.horizontal(|ui| {
                        hit = ui
                            .selectable_label(
                                picked,
                                RichText::new(&name)
                                    .monospace()
                                    .size(12.5)
                                    .color(tokens.text),
                            )
                            .clicked();
                        match editor.kind {
                            ObjectKind::Trigger => {
                                if let Some(timing) = item["timing"].as_str() {
                                    design::chip(ui, tokens, timing, tokens.info);
                                }
                                if let Some(events) = item["events"].as_str() {
                                    design::chip(ui, tokens, events, tokens.text_dim);
                                }
                                if !item["enabled"].as_bool().unwrap_or(true) {
                                    design::chip(ui, tokens, "off", tokens.warn);
                                }
                            }
                            ObjectKind::Routine => {
                                if let Some(kind) = item["kind"].as_str() {
                                    design::chip(ui, tokens, kind, tokens.info);
                                }
                                if let Some(returns) = item["returns"].as_str() {
                                    if !returns.is_empty() {
                                        ui.label(
                                            RichText::new(returns)
                                                .size(11.0)
                                                .color(tokens.text_dim),
                                        );
                                    }
                                }
                            }
                            ObjectKind::Sequence => {
                                for (key, prefix) in [("start", "start "), ("increment", "step ")] {
                                    if let Some(value) = item[key].as_i64() {
                                        design::chip(
                                            ui,
                                            tokens,
                                            &format!("{prefix}{value}"),
                                            tokens.text_dim,
                                        );
                                    }
                                }
                                if item["cycle"].as_bool().unwrap_or(false) {
                                    design::chip(ui, tokens, "cycle", tokens.warn);
                                }
                            }
                        }
                    });
                    if hit {
                        editor.selected = Some(name);
                        editor.selected_kind =
                            item["kind"].as_str().unwrap_or_default().to_string();
                        editor.selected_schema =
                            item["schema"].as_str().unwrap_or_default().to_string();
                        editor.stored = stored_definition(editor.kind, item);
                        editor.error = None;
                        editor.notice = None;
                    }
                }
            });
    });
}

/// What the catalog holds for one object: the server's own DDL, or a sequence's numbers (the
/// catalog carries no `CREATE SEQUENCE` text). `None` when the definition was not read back —
/// MySQL routines are listed without theirs on purpose, rather than one `SHOW CREATE` each.
fn stored_definition(kind: ObjectKind, item: &Value) -> Option<String> {
    if kind == ObjectKind::Sequence {
        let mut lines = Vec::new();
        if let Some(start) = item["start"].as_i64() {
            lines.push(format!("START {start}"));
        }
        if let Some(increment) = item["increment"].as_i64() {
            lines.push(format!("INCREMENT BY {increment}"));
        }
        if let Some(min) = item["min"].as_i64() {
            lines.push(format!("MINVALUE {min}"));
        }
        if let Some(max) = item["max"].as_i64() {
            lines.push(format!("MAXVALUE {max}"));
        }
        lines.push(if item["cycle"].as_bool().unwrap_or(false) {
            "CYCLE".into()
        } else {
            "NO CYCLE".into()
        });
        if let Some(last) = item["last_value"].as_i64() {
            lines.push(format!("-- last value {last}"));
        }
        return Some(lines.join("\n"));
    }
    item["ddl"]
        .as_str()
        .filter(|ddl| !ddl.trim().is_empty())
        .map(str::to_string)
}

fn definition(ui: &mut egui::Ui, tokens: &Tokens, editor: &mut ObjectEditor, drop: &mut bool) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("Definition").size(13.0).color(tokens.text));
        if let Some(name) = &editor.selected {
            ui.label(
                RichText::new(name)
                    .monospace()
                    .size(11.5)
                    .color(tokens.text_dim),
            );
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if design::ghost_button(ui, tokens, "Drop", Some(Mark::Glyph(Glyph::Trash)), true)
                .clicked()
            {
                *drop = true;
            }
        });
    });
    ui.add_space(f32::from(design::S2));
    let mut text = editor
        .stored
        .clone()
        .unwrap_or_else(|| "no definition read back".to_string());
    let frame = egui::Frame::new()
        .fill(tokens.background)
        .corner_radius(CornerRadius::same(design::R_BOX))
        .inner_margin(egui::Margin::same(design::S4));
    frame.show(ui, |ui| {
        ui.add(
            egui::TextEdit::multiline(&mut text)
                .code_editor()
                .desired_rows(6)
                .desired_width(f32::INFINITY)
                .interactive(false),
        );
    });
}

fn create_form(ui: &mut egui::Ui, tokens: &Tokens, editor: &mut ObjectEditor) {
    let title = if editor.selected.is_some() {
        "Create another"
    } else {
        "Create"
    };
    design::section(ui, tokens, Some(Glyph::Plus), title, None);
    ui.add_space(f32::from(design::S2));
    design::card_frame(tokens).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Name").size(11.5).color(tokens.text_dim));
            ui.add(
                egui::TextEdit::singleline(&mut editor.name)
                    .desired_width(240.0)
                    .hint_text(match editor.kind {
                        ObjectKind::Trigger => "audit_email",
                        ObjectKind::Routine => "add_one",
                        ObjectKind::Sequence => "user_ids",
                    }),
            );
            if editor.kind != ObjectKind::Trigger {
                ui.label(RichText::new("Schema").size(11.5).color(tokens.text_dim));
                ui.add(
                    egui::TextEdit::singleline(&mut editor.schema)
                        .desired_width(120.0)
                        .hint_text("public"),
                );
            }
        });
        match editor.kind {
            ObjectKind::Trigger => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Timing").size(11.5).color(tokens.text_dim));
                    egui::ComboBox::from_id_salt("object-timing")
                        .selected_text(editor.timing.clone())
                        .show_ui(ui, |ui| {
                            for option in ["BEFORE", "AFTER", "INSTEAD OF"] {
                                ui.selectable_value(&mut editor.timing, option.to_string(), option);
                            }
                        });
                    ui.label(RichText::new("Event").size(11.5).color(tokens.text_dim));
                    egui::ComboBox::from_id_salt("object-event")
                        .selected_text(editor.event.clone())
                        .show_ui(ui, |ui| {
                            for option in ["INSERT", "UPDATE", "DELETE"] {
                                ui.selectable_value(&mut editor.event, option.to_string(), option);
                            }
                        });
                });
                ui.add_space(f32::from(design::S2));
                ui.label(RichText::new("Body").size(11.5).color(tokens.text_dim));
                ui.add(
                    egui::TextEdit::multiline(&mut editor.body)
                        .code_editor()
                        .desired_rows(5)
                        .desired_width(f32::INFINITY)
                        .hint_text("UPDATE users SET email = lower(email);"),
                );
            }
            ObjectKind::Routine => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Kind").size(11.5).color(tokens.text_dim));
                    egui::ComboBox::from_id_salt("object-routine-kind")
                        .selected_text(editor.routine_kind.clone())
                        .show_ui(ui, |ui| {
                            for option in ["function", "procedure"] {
                                ui.selectable_value(
                                    &mut editor.routine_kind,
                                    option.to_string(),
                                    option,
                                );
                            }
                        });
                });
                ui.add_space(f32::from(design::S2));
                ui.label(RichText::new("Body").size(11.5).color(tokens.text_dim));
                ui.add(
                    egui::TextEdit::multiline(&mut editor.body)
                        .code_editor()
                        .desired_rows(7)
                        .desired_width(f32::INFINITY)
                        .hint_text("(n int) RETURNS int AS $$ SELECT n + 1 $$ LANGUAGE sql"),
                );
            }
            ObjectKind::Sequence => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Start").size(11.5).color(tokens.text_dim));
                    ui.add(egui::DragValue::new(&mut editor.start));
                    ui.label(RichText::new("Increment").size(11.5).color(tokens.text_dim));
                    ui.add(egui::DragValue::new(&mut editor.increment));
                    ui.label(RichText::new("Min").size(11.5).color(tokens.text_dim));
                    ui.add(
                        egui::TextEdit::singleline(&mut editor.min)
                            .desired_width(80.0)
                            .hint_text("none"),
                    );
                    ui.label(RichText::new("Max").size(11.5).color(tokens.text_dim));
                    ui.add(
                        egui::TextEdit::singleline(&mut editor.max)
                            .desired_width(80.0)
                            .hint_text("none"),
                    );
                    ui.checkbox(&mut editor.cycle, "Cycle");
                });
            }
        }
    });
}

/// The statement the form would run, built by the engine's own DDL functions.
fn preview(ui: &mut egui::Ui, tokens: &Tokens, editor: &ObjectEditor, dialect: Option<Dialect>) {
    let Some(sql) = preview_sql(editor, dialect) else {
        if dialect.is_some() && editor.name.trim().is_empty() {
            ui.label(
                RichText::new("enter a name to see the statement")
                    .size(11.0)
                    .color(tokens.text_faint),
            );
        }
        return;
    };
    let frame = egui::Frame::new()
        .fill(tokens.background)
        .corner_radius(CornerRadius::same(design::R_BOX))
        .inner_margin(egui::Margin::same(design::S4));
    frame.show(ui, |ui| {
        let mut text = sql;
        ui.add(
            egui::TextEdit::multiline(&mut text)
                .code_editor()
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .interactive(false),
        );
    });
}

fn preview_sql(editor: &ObjectEditor, dialect: Option<Dialect>) -> Option<String> {
    let dialect = dialect?;
    let name = editor.name.trim();
    if name.is_empty() {
        return None;
    }
    let schema = match editor.schema.trim() {
        "" => None,
        schema => Some(schema),
    };
    Some(match editor.kind {
        ObjectKind::Trigger => nook_model::ddl::create_trigger(
            editor.table.schema.as_deref(),
            name,
            &editor.table.table,
            &editor.timing,
            &editor.event,
            &editor.body,
            dialect,
        ),
        ObjectKind::Routine => nook_model::ddl::create_routine(
            schema,
            name,
            &editor.routine_kind,
            &editor.body,
            dialect,
        ),
        ObjectKind::Sequence => nook_model::ddl::create_sequence(
            &nook_model::Sequence {
                schema: schema.map(str::to_string),
                name: name.to_string(),
                start: editor.start,
                increment: editor.increment,
                min: editor.min.trim().parse::<i64>().ok(),
                max: editor.max.trim().parse::<i64>().ok(),
                cycle: editor.cycle,
                last_value: None,
            },
            dialect,
        ),
    })
}

/// The create command's parameters, exactly the names `crates/engine/src/cmd/schema.rs` reads.
fn create_params(
    editor: &ObjectEditor,
    conn: &str,
    table_key: &str,
) -> std::result::Result<Value, String> {
    let name = editor.name.trim();
    if name.is_empty() {
        return Err("enter a name".into());
    }
    let schema = editor.schema.trim();
    let mut params = match editor.kind {
        ObjectKind::Trigger => json!({
            "conn": conn, "action": "create", "table": table_key,
            "name": name, "timing": editor.timing, "event": editor.event,
            "body": editor.body,
        }),
        ObjectKind::Routine => json!({
            "conn": conn, "action": "create", "name": name,
            "kind": editor.routine_kind, "sql": editor.body,
        }),
        ObjectKind::Sequence => {
            let min = whole_number("min", editor.min.trim())?;
            let max = whole_number("max", editor.max.trim())?;
            json!({
                "conn": conn, "action": "create", "name": name,
                "start": editor.start, "increment": editor.increment,
                "min": min, "max": max, "cycle": editor.cycle,
            })
        }
    };
    // An empty schema is "the server's default", not a schema named "": the DDL builders would
    // otherwise qualify the name with an empty prefix.
    if !schema.is_empty() {
        params["schema"] = json!(schema);
    }
    Ok(params)
}

fn whole_number(which: &str, text: &str) -> std::result::Result<Option<i64>, String> {
    if text.is_empty() {
        return Ok(None);
    }
    text.parse::<i64>()
        .map(Some)
        .map_err(|_| format!("{which} must be a whole number"))
}

fn drop_confirm(editor: &ObjectEditor, conn: &str, table_key: &str, name: String) -> Confirm {
    let mut params = json!({
        "conn": conn, "action": "drop", "name": name, "table": table_key,
    });
    if editor.kind != ObjectKind::Trigger {
        params["kind"] = json!(editor.selected_kind);
        params["schema"] = json!(editor.selected_schema);
    } else if !editor.selected_schema.is_empty() {
        params["schema"] = json!(editor.selected_schema);
    }
    Confirm {
        command: editor.kind.command().to_string(),
        params,
        title: format!("Drop {}", editor.kind.label().to_lowercase()),
        subject: name.clone(),
        sentence: format!(
            "Dropping {name} removes it from the server. The table and its data are not touched."
        ),
        facts: Vec::new(),
        action: "Drop".to_string(),
        typed: String::new(),
        expected: name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dialog_creates_lists_and_drops_through_the_engine() {
        let mut session = crate::demo_session();
        let conn = session.conns[0].cfg.id.clone();
        let mut editor = ObjectEditor::new(
            0,
            ObjectKind::Trigger,
            nook_engine::TableRef::parse("customers"),
        );
        editor.name = "ve_audit".into();
        editor.body = "SELECT 1;".into();

        let params = create_params(&editor, &conn, "customers").expect("a name is set");
        session
            .run("schema.triggerEditor", params)
            .expect("the create the dialog builds runs");

        let listed = session.run(
            "schema.triggerEditor",
            json!({"conn": conn, "action": "list", "table": "customers"}),
        );
        let names = |value: &Value| -> Vec<String> {
            value["items"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item["name"].as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let before = listed.expect("the list runs");
        assert!(names(&before).contains(&"ve_audit".to_string()));

        editor.selected = Some("ve_audit".into());
        let mut confirm = drop_confirm(&editor, &conn, "customers", "ve_audit".into());
        confirm.params["confirm"] = json!(true);
        session
            .run(&confirm.command, confirm.params)
            .expect("the drop the confirmation builds runs");
        let after = session
            .run(
                "schema.triggerEditor",
                json!({"conn": conn, "action": "list", "table": "customers"}),
            )
            .expect("the list runs again");
        assert!(!names(&after).contains(&"ve_audit".to_string()));
    }

    #[test]
    fn a_dialect_that_cannot_hold_the_object_says_so_instead_of_a_failing_form() {
        let all = [
            ObjectKind::Trigger,
            ObjectKind::Routine,
            ObjectKind::Sequence,
        ];
        for kind in all {
            assert!(
                refusal(kind, None).is_some(),
                "{kind:?} on a non-SQL engine"
            );
        }
        assert!(refusal(ObjectKind::Routine, Some(Dialect::Sqlite)).is_some());
        assert!(refusal(ObjectKind::Sequence, Some(Dialect::Sqlite)).is_some());
        assert!(refusal(ObjectKind::Sequence, Some(Dialect::MySql)).is_some());
        assert!(refusal(ObjectKind::Trigger, Some(Dialect::Sqlite)).is_none());
        assert!(refusal(ObjectKind::Routine, Some(Dialect::Postgres)).is_none());
        assert!(refusal(ObjectKind::Sequence, Some(Dialect::Postgres)).is_none());
        assert!(refusal(ObjectKind::Sequence, Some(Dialect::SqlServer)).is_none());
    }

    #[test]
    fn the_dialog_refusal_is_the_engine_sentence_verbatim() {
        let mut session = crate::demo_session();
        let conn = session.conns[0].cfg.id.clone();
        let sqlite_routine = session
            .run(
                "schema.functionEditor",
                json!({"conn": conn, "action": "create", "name": "x", "sql": "SELECT 1"}),
            )
            .unwrap_err()
            .to_string();
        let sqlite_sequence = session
            .run(
                "schema.sequenceEditor",
                json!({"conn": conn, "action": "create", "name": "x"}),
            )
            .unwrap_err()
            .to_string();
        // The engine's `Display` prefixes the error kind, so the dialog carries the sentence after it.
        fn sentence(error: &str) -> &str {
            error
                .split_once(": ")
                .map(|(_, rest)| rest)
                .unwrap_or(error)
        }
        assert_eq!(
            refusal(ObjectKind::Routine, Some(Dialect::Sqlite)),
            Some(sentence(&sqlite_routine))
        );
        assert_eq!(
            refusal(ObjectKind::Sequence, Some(Dialect::Sqlite)),
            Some(sentence(&sqlite_sequence))
        );
        assert_eq!(refusal(ObjectKind::Trigger, Some(Dialect::Sqlite)), None);
        assert_eq!(refusal(ObjectKind::Sequence, Some(Dialect::Postgres)), None);
    }

    #[test]
    fn the_preview_is_the_engine_statement_and_a_blank_name_builds_nothing() {
        let mut editor =
            ObjectEditor::new(0, ObjectKind::Sequence, nook_engine::TableRef::parse("t"));
        editor.name = "user_ids".into();
        editor.schema = "  ".into();
        editor.min = "nope".into();
        // A blank name yields no statement at all.
        let unnamed = ObjectEditor::new(0, ObjectKind::Routine, nook_engine::TableRef::parse("t"));
        assert!(preview_sql(&unnamed, Some(Dialect::Sqlite)).is_none());

        let sql = preview_sql(&editor, Some(Dialect::Postgres)).unwrap_or_default();
        let expected = nook_model::ddl::create_sequence(
            &nook_model::Sequence {
                schema: None,
                name: "user_ids".into(),
                start: 1,
                increment: 1,
                min: None,
                max: None,
                cycle: false,
                last_value: None,
            },
            Dialect::Postgres,
        );
        assert_eq!(sql, expected);
        assert!(whole_number("min", "nope").is_err());
        assert_eq!(whole_number("min", ""), Ok(None));
    }
}
