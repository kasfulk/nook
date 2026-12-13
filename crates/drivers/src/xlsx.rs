//! Minimal `.xlsx` read and write for the Excel import/export tools.
//!
//! Reading uses calamine; dates come out as `YYYY-MM-DD HH:MM:SS` instead of Excel serial
//! numbers. The writer emits inline strings and a shared header style so text values keep
//! their spelling, including leading zeroes and values that resemble formulas.

use calamine::{Data, Reader, Xlsx};
use nook_core::{Error, Result};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const MAX_SHEETS: usize = 32;
pub const MAX_WORKBOOK_TEXT_BYTES: usize = 64 * 1024 * 1024;
const MAX_ROWS: usize = 1_048_576;
const MAX_COLUMNS: usize = 16_384;
const MAX_CELL_CHARS: usize = 32_767;

/// One worksheet, with its header as the first row.
pub struct Sheet<'a> {
    pub name: &'a str,
    pub rows: &'a [Vec<String>],
}

/// Every cell of the first sheet as strings, blanks included, row-major.
pub fn read_rows<P: AsRef<std::path::Path>>(path: P) -> Result<Vec<Vec<String>>> {
    let file = std::fs::File::open(path.as_ref())
        .map_err(|e| Error::io(format!("open {}: {e}", path.as_ref().display())))?;
    let mut book: Xlsx<std::fs::File> =
        Xlsx::new(file).map_err(|e| Error::io(format!("open xlsx: {e}")))?;
    let range = book
        .worksheet_range_at(0)
        .ok_or_else(|| Error::io("the workbook has no first sheet"))?
        .map_err(|e| Error::io(format!("read xlsx sheet: {e}")))?;
    let mut rows = Vec::new();
    for row in range.rows() {
        rows.push(
            row.iter()
                .map(|cell| match cell {
                    Data::Empty => String::new(),
                    Data::String(s) => s.clone(),
                    Data::Float(f) => format_float(*f),
                    Data::Int(i) => i.to_string(),
                    Data::Bool(b) => b.to_string(),
                    Data::DateTime(d) => {
                        // Display is the raw serial float; dates must arrive as dates.
                        let (y, mo, dy, h, mi, s, _) = d.to_ymd_hms_milli();
                        format!("{y:04}-{mo:02}-{dy:02} {h:02}:{mi:02}:{s:02}")
                    }
                    other => other.to_string(),
                })
                .collect(),
        );
    }
    if rows.is_empty() {
        return Err(Error::io("the first sheet is empty"));
    }
    Ok(rows)
}

fn format_float(f: f64) -> String {
    // Excel keeps every number as a double; integers must not export as "1.0".
    if f.fract() == 0.0 && f.abs() < 1e15 {
        format!("{}", f as i64)
    } else {
        f.to_string()
    }
}

fn xml_escape(s: &str, cell_text: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for (offset, c) in s.char_indices() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\r' => out.push_str("&#13;"),
            // SpreadsheetML decodes _xHHHH_ inside cell text. Escape the literal leading
            // underscore, continuing at the next character to cover adjacent or shared prefixes.
            '_' if cell_text && has_excel_escape(s, offset) => out.push_str("_x005F_"),
            _ => out.push(c),
        }
    }
    out
}

fn has_excel_escape(s: &str, offset: usize) -> bool {
    matches!(
        s.as_bytes().get(offset..offset + 7),
        Some([b'_', b'x', digits @ .., b'_']) if digits.iter().all(u8::is_ascii_hexdigit)
    )
}

/// Column letter for a 0-based index: 0 -> A, 25 -> Z, 26 -> AA.
fn column_letter(mut i: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push(b'A' + (i % 26) as u8);
        i /= 26;
        if i == 0 {
            break;
        }
        i -= 1;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_else(|_| "A".to_string())
}

#[cfg(test)]
mod column_tests {
    #[test]
    fn column_letters_follow_spreadsheet_ordering() {
        use super::column_letter;
        assert_eq!(column_letter(0), "A");
        assert_eq!(column_letter(25), "Z");
        assert_eq!(column_letter(26), "AA");
        assert_eq!(column_letter(51), "AZ");
        assert_eq!(column_letter(52), "BA");
        assert_eq!(column_letter(701), "ZZ");
        assert_eq!(column_letter(702), "AAA");
    }
}

/// Check names before query evaluation as well as before writing.
pub fn validate_sheet_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<()> {
    let mut seen = HashSet::new();
    for name in names {
        if seen.len() == MAX_SHEETS {
            return Err(Error::config(format!(
                "an Excel workbook can export at most {MAX_SHEETS} sheets"
            )));
        }
        if name.trim().is_empty()
            || name.encode_utf16().take(32).count() > 31
            || name.starts_with('\'')
            || name.ends_with('\'')
            || name
                .chars()
                .any(|c| c.is_control() || !xml_char(c) || "[]:*?/\\".contains(c))
        {
            return Err(Error::config(
                "use an Excel sheet name of 1 to 31 characters without []:*?/\\ or leading or trailing apostrophes",
            ));
        }
        if !seen.insert(name.to_lowercase()) {
            return Err(Error::config(format!(
                "duplicate Excel sheet name {name:?}"
            )));
        }
    }
    if seen.is_empty() {
        return Err(Error::config("pass at least one Excel sheet"));
    }
    Ok(())
}

fn xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}')
}

fn validate_cells(sheets: &[Sheet<'_>]) -> Result<()> {
    let mut text_bytes = 0_usize;
    for sheet in sheets {
        if sheet.rows.len() > MAX_ROWS {
            return Err(Error::config(format!(
                "Excel sheet {:?} exceeds {MAX_ROWS} rows including the header",
                sheet.name
            )));
        }
        for row in sheet.rows {
            if row.len() > MAX_COLUMNS {
                return Err(Error::config(format!(
                    "Excel sheet {:?} exceeds {MAX_COLUMNS} columns",
                    sheet.name
                )));
            }
            for cell in row {
                if cell.encode_utf16().take(MAX_CELL_CHARS + 1).count() > MAX_CELL_CHARS
                    || !cell.chars().all(xml_char)
                {
                    return Err(Error::config(format!(
                        "Excel sheet {:?} contains text too long for a cell or an invalid XML character",
                        sheet.name
                    )));
                }
                text_bytes = text_bytes.saturating_add(cell.len());
                if sheets.len() > 1 && text_bytes > MAX_WORKBOOK_TEXT_BYTES {
                    return Err(Error::config(
                        "Excel workbook exceeds the 64 MiB text limit",
                    ));
                }
            }
        }
    }
    Ok(())
}

fn worksheet_xml(rows: &[Vec<String>]) -> String {
    let mut body = String::new();
    for (r, row) in rows.iter().enumerate() {
        body.push_str("<row r=\"");
        body.push_str(&(r + 1).to_string());
        body.push_str("\">");
        for (c, cell) in row.iter().enumerate() {
            if r != 0 && cell.is_empty() {
                continue;
            }
            body.push_str("<c r=\"");
            body.push_str(&column_letter(c));
            body.push_str(&(r + 1).to_string());
            body.push('"');
            if r == 0 {
                body.push_str(" s=\"1\"");
            }
            body.push_str(" t=\"inlineStr\"><is><t xml:space=\"preserve\">");
            body.push_str(&xml_escape(cell, true));
            body.push_str("</t></is></c>");
        }
        body.push_str("</row>");
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
         <sheetData>{body}</sheetData></worksheet>"
    )
}

const HEADER_STYLES: &str = concat!(
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>",
    "<styleSheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">",
    "<fonts count=\"2\"><font><sz val=\"11\"/><name val=\"Calibri\"/></font>",
    "<font><b/><sz val=\"11\"/><name val=\"Calibri\"/></font></fonts>",
    "<fills count=\"2\"><fill><patternFill patternType=\"none\"/></fill>",
    "<fill><patternFill patternType=\"gray125\"/></fill></fills>",
    "<borders count=\"1\"><border><left/><right/><top/><bottom/><diagonal/></border></borders>",
    "<cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs>",
    "<cellXfs count=\"2\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/>",
    "<xf numFmtId=\"0\" fontId=\"1\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyFont=\"1\"/></cellXfs>",
    "<cellStyles count=\"1\"><cellStyle name=\"Normal\" xfId=\"0\" builtinId=\"0\"/></cellStyles>",
    "</styleSheet>"
);

fn write_zip(file: File, sheets: &[Sheet<'_>]) -> Result<File> {
    let mut content_types = String::from(concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>",
        "<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">",
        "<Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>",
        "<Default Extension=\"xml\" ContentType=\"application/xml\"/>",
        "<Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/>",
        "<Override PartName=\"/xl/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml\"/>",
    ));
    let root_rels = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>",
        "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">",
        "<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/>",
        "</Relationships>"
    );
    let mut workbook = String::from(concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>",
        "<workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" ",
        "xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">",
        "<sheets>",
    ));
    let mut workbook_rels = String::from(concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>",
        "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">",
        "<Relationship Id=\"styles\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/>",
    ));

    let mut zip = zip::ZipWriter::new(file);
    for (index, sheet) in sheets.iter().enumerate() {
        let number = index + 1;
        let part = format!("worksheets/sheet{number}.xml");
        workbook.push_str(&format!(
            "<sheet name=\"{}\" sheetId=\"{number}\" r:id=\"rId{number}\"/>",
            xml_escape(sheet.name, false)
        ));
        content_types.push_str(&format!(
            "<Override PartName=\"/xl/{part}\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>"
        ));
        workbook_rels.push_str(&format!(
            "<Relationship Id=\"rId{number}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"{part}\"/>"
        ));
        write_part(&mut zip, &format!("xl/{part}"), &worksheet_xml(sheet.rows))?;
    }
    workbook.push_str("</sheets></workbook>");
    content_types.push_str("</Types>");
    workbook_rels.push_str("</Relationships>");
    for (name, xml) in [
        ("[Content_Types].xml", content_types.as_str()),
        ("_rels/.rels", root_rels),
        ("xl/workbook.xml", workbook.as_str()),
        ("xl/_rels/workbook.xml.rels", workbook_rels.as_str()),
        ("xl/styles.xml", HEADER_STYLES),
    ] {
        write_part(&mut zip, name, xml)?;
    }
    zip.finish()
        .map_err(|e| Error::io(format!("finish xlsx: {e}")))
}

fn write_part(zip: &mut zip::ZipWriter<File>, name: &str, xml: &str) -> Result<()> {
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    zip.start_file(name, opts)
        .map_err(|e| Error::io(format!("zip {name}: {e}")))?;
    zip.write_all(xml.as_bytes())
        .map_err(|e| Error::io(format!("write {name}: {e}")))
}

fn stage_file(path: &Path) -> Result<(PathBuf, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    for _ in 0..16 {
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(".nook-xlsx-{}-{sequence}.tmp", std::process::id()));
        match options.open(&temporary) {
            Ok(file) => return Ok((temporary, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(Error::io(format!(
                    "stage xlsx in {}: {e}",
                    parent.display()
                )))
            }
        }
    }
    Err(Error::io(format!(
        "no free xlsx staging file in {}",
        parent.display()
    )))
}

#[cfg(unix)]
fn restrict_replacement_permissions(file: &File, path: &Path) -> Result<()> {
    let previous = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => metadata.permissions().mode(),
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io(format!("inspect {}: {e}", path.display()))),
    };
    // Keep a stricter existing owner mode without reopening the private staging file to a group
    // or assuming the replacement inode has the old file's ACL.
    let staged = file
        .metadata()
        .map_err(|e| Error::io(format!("inspect staged xlsx: {e}")))?
        .permissions()
        .mode();
    file.set_permissions(fs::Permissions::from_mode(staged & previous & 0o600))
        .map_err(|e| Error::io(format!("set permissions for {}: {e}", path.display())))
}

/// Finalise the new workbook before replacing the destination.
pub fn write_sheets(path: impl AsRef<Path>, sheets: &[Sheet<'_>]) -> Result<()> {
    validate_sheet_names(sheets.iter().map(|sheet| sheet.name))?;
    validate_cells(sheets)?;
    let path = path.as_ref();
    let (temporary, file) = stage_file(path)?;
    let result = write_zip(file, sheets).and_then(|file| {
        #[cfg(unix)]
        restrict_replacement_permissions(&file, path)?;
        file.sync_all()
            .map_err(|e| Error::io(format!("finish {}: {e}", temporary.display())))?;
        // Close the handle before publication, including on Windows.
        drop(file);
        fs::rename(&temporary, path)
            .map_err(|e| Error::io(format!("publish {}: {e}", path.display())))
    });
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Write the original single-sheet layout, including the header in the first row.
pub fn write_rows(path: impl AsRef<Path>, rows: &[Vec<String>]) -> Result<()> {
    write_sheets(
        path,
        &[Sheet {
            name: "Sheet1",
            rows,
        }],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn written_rows_read_back_unchanged() {
        let path = std::env::temp_dir().join("nook-xlsx-roundtrip.xlsx");
        write_rows(
            &path,
            &[
                vec!["id".into(), "name".into()],
                vec!["1".into(), "Ann & <Bob>".into()],
            ],
        )
        .expect("write");
        let rows = read_rows(&path).expect("read");
        assert_eq!(rows, vec![vec!["id", "name"], vec!["1", "Ann & <Bob>"]]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn blanks_read_back_as_empty_strings() {
        let path = std::env::temp_dir().join("nook-xlsx-blank.xlsx");
        write_rows(
            &path,
            &[
                vec!["a".into(), "b".into(), "c".into()],
                vec!["1".into(), String::new(), "3".into()],
            ],
        )
        .expect("write");
        let rows = read_rows(&path).expect("read");
        assert_eq!(rows, vec![vec!["a", "b", "c"], vec!["1", "", "3"]]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn literal_excel_escapes_round_trip_in_headers_and_values() {
        let target =
            std::env::temp_dir().join(format!("nook-xlsx-escapes-{}.xlsx", std::process::id()));
        let labels = [
            "_x0041_",
            "日本語 _x00e9_",
            "_x0041__x0042_",
            "_x005F_x0041_",
            "__x0041__",
            "_X0041_",
        ];
        let values = [
            "😀 _xd83d__xdcf7_",
            "__x005f_",
            "_x000d__x000a_",
            "_x0041_x0042_",
            "_x00GG_",
            "€ & < _x0041",
        ];
        let expected: Vec<Vec<String>> = [labels, values]
            .into_iter()
            .map(|row| row.into_iter().map(str::to_owned).collect())
            .collect();
        write_sheets(
            &target,
            &[Sheet {
                name: "Labels _x0041_ & values",
                rows: &expected,
            }],
        )
        .expect("write literal escapes");
        assert_eq!(read_rows(&target).expect("read literal escapes"), expected);
        {
            let book =
                Xlsx::new(File::open(&target).expect("open workbook")).expect("read workbook");
            assert_eq!(book.sheet_names(), ["Labels _x0041_ & values"]);
            let mut zip = zip::ZipArchive::new(File::open(&target).expect("open package"))
                .expect("read package");
            let mut xml = String::new();
            zip.by_name("xl/worksheets/sheet1.xml")
                .expect("worksheet")
                .read_to_string(&mut xml)
                .expect("read worksheet");
            assert!(xml.contains("日本語 _x005F_x00e9_"));
            assert!(xml.contains("_x005F_x0041__x005F_x0042_"));
            assert!(xml.contains("_x005F_x0041_x005F_x0042_"));
            assert!(xml.contains("__x005F_x0041__"));
        }
        fs::remove_file(&target).expect("remove fixture workbook");
    }

    #[cfg(unix)]
    #[test]
    fn private_unix_staging_and_replacement_never_widen_access() {
        let dir = std::env::temp_dir().join(format!("nook-xlsx-private-{}", std::process::id()));
        fs::create_dir(&dir).expect("create private workbook fixture directory");
        let output = dir.join("report.xlsx");
        let (staged_path, staged) = stage_file(&output).expect("stage workbook");
        assert_eq!(
            staged
                .metadata()
                .expect("staged metadata")
                .permissions()
                .mode()
                & 0o077,
            0
        );
        drop(staged);
        fs::remove_file(staged_path).expect("remove empty staged fixture");

        let mut old = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&output)
            .expect("create private sentinel");
        old.set_permissions(fs::Permissions::from_mode(0o600))
            .expect("set sentinel mode");
        old.write_all(b"prior report")
            .expect("write private sentinel");
        drop(old);
        let rows = [vec!["private report".to_owned()]];
        write_rows(&output, &rows).expect("replace private sentinel");
        assert_eq!(
            fs::metadata(&output).expect("mode").permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(read_rows(&output).expect("read replacement"), rows);

        fs::set_permissions(&output, fs::Permissions::from_mode(0o400))
            .expect("set stricter existing mode");
        write_rows(&output, &rows).expect("replace while keeping stricter owner permissions");
        assert_eq!(
            fs::metadata(&output).expect("mode").permissions().mode() & 0o777,
            0o400
        );
        fs::remove_file(&output).expect("remove fixture workbook");
        fs::remove_dir(&dir).expect("remove fixture directory");
    }

    #[test]
    fn sheets_have_native_header_styles_and_inline_data() {
        let target =
            std::env::temp_dir().join(format!("nook-xlsx-styled-{}.xlsx", std::process::id()));
        let detail = vec![
            vec!["order_id".into(), "literal".into()],
            vec!["0007".into(), "=1+1".into()],
        ];
        let totals = vec![vec!["net".into()], vec!["24.50".into()]];
        write_sheets(
            &target,
            &[
                Sheet {
                    name: "Detail",
                    rows: &detail,
                },
                Sheet {
                    name: "Totals & Credits",
                    rows: &totals,
                },
            ],
        )
        .expect("write styled workbook");
        {
            let mut book =
                Xlsx::new(File::open(&target).expect("open workbook")).expect("read workbook");
            assert_eq!(book.sheet_names(), ["Detail", "Totals & Credits"]);
            let rows = book
                .worksheet_range("Totals & Credits")
                .expect("second sheet");
            assert_eq!(rows.get_value((1, 0)), Some(&Data::String("24.50".into())));
            let rows = book.worksheet_range("Detail").expect("first sheet");
            assert_eq!(rows.get_value((1, 0)), Some(&Data::String("0007".into())));
            assert_eq!(rows.get_value((1, 1)), Some(&Data::String("=1+1".into())));
        }
        {
            let mut zip =
                zip::ZipArchive::new(File::open(&target).expect("open ZIP")).expect("read ZIP");
            let mut part = |name: &str| {
                let mut xml = String::new();
                zip.by_name(name)
                    .expect("package part")
                    .read_to_string(&mut xml)
                    .expect("read XML");
                xml
            };
            let rels = part("xl/_rels/workbook.xml.rels");
            assert!(rels.contains("/relationships/styles\" Target=\"styles.xml\""));
            assert!(part("[Content_Types].xml").contains("/xl/styles.xml"));
            let styles = part("xl/styles.xml");
            assert!(styles.contains("<font><b/>"));
            assert!(styles
                .contains("fontId=\"1\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyFont=\"1\""));
            for name in ["xl/worksheets/sheet1.xml", "xl/worksheets/sheet2.xml"] {
                let sheet = part(name);
                assert!(sheet.contains("<c r=\"A1\" s=\"1\" t=\"inlineStr\""));
                assert!(sheet.contains("<c r=\"A2\" t=\"inlineStr\""));
                assert!(!sheet.contains("<f>"));
            }
        }
        fs::remove_file(&target).expect("remove fixture workbook");
    }

    #[test]
    fn invalid_text_or_final_move_preserves_existing_destination() {
        let dir = std::env::temp_dir().join(format!("nook-xlsx-publish-{}", std::process::id()));
        fs::create_dir(&dir).expect("make fixture directory");
        let prior = dir.join("previous.xlsx");
        write_rows(&prior, &[vec!["original".into()]]).expect("write prior workbook");
        let previous_bytes = fs::read(&prior).expect("prior bytes");
        assert!(write_rows(&prior, &[vec!["invalid\0text".into()]]).is_err());
        assert_eq!(
            fs::read(&prior).expect("preserved workbook"),
            previous_bytes
        );
        let block = dir.join("blocked.xlsx");
        fs::create_dir(&block).expect("make blocked destination");
        assert!(write_rows(&block, &[vec!["valid".into()]]).is_err());
        assert!(block.is_dir());
        assert_eq!(fs::read_dir(&dir).expect("inspect fixtures").count(), 2);
        fs::remove_file(&prior).expect("remove prior fixture");
        fs::remove_dir(&block).expect("remove blocked fixture");
        fs::remove_dir(&dir).expect("remove fixture directory");
    }
}
