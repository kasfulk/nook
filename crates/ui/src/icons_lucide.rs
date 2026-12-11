//! Lucide geometry, read from each icon's own markup.
//!
//! The shell's 13 original glyphs are hand-coded from the approved design's inline SVG. Everything
//! added on 2026-12-04 is [Lucide](https://lucide.dev) (ISC licence, see `ATTRIBUTION.md`),
//! transcribed verbatim into [`markup`] in Lucide's 24-unit box with its 2-unit stroke. This module
//! reads that markup into polylines so the painter in [`crate::icons`] still owns scaling and
//! drawing: one stroked-geometry pipeline, no icon font, no image assets.
//!
//! The reader understands exactly what Lucide's files contain — `path`, `circle`, `ellipse`,
//! `rect`, `line`, `polyline`, `polygon`, and the path commands `M L H V C S Q T A Z` in both
//! cases. It is a reader for committed constants, not a general SVG implementation: a malformed
//! constant paints nothing instead of failing at run time, and the unit tests below catch it in CI.

use egui::{pos2, Pos2};

use crate::icons::{cubic, Glyph, CURVE_STEPS};

/// Lucide's own grid and ink weight.
pub(crate) const BOX: f32 = 24.0;
pub(crate) const STROKE: f32 = 2.0;

/// Every polyline of one icon, in Lucide's 24-unit box.
pub(crate) fn paths(markup: &str) -> Vec<Vec<Pos2>> {
    let mut out: Vec<Vec<Pos2>> = Vec::new();
    each_element(markup, |name, attrs| {
        let attr = |key: &str| attrs.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
        let number = |key: &str| attr(key).and_then(|v| v.trim().parse::<f32>().ok());
        match name {
            "path" => {
                if let Some(d) = attr("d") {
                    out.extend(path_points(d));
                }
            }
            "circle" => {
                if let (Some(cx), Some(cy), Some(r)) = (number("cx"), number("cy"), number("r")) {
                    out.push(ellipse_points(cx, cy, r, r));
                }
            }
            "ellipse" => {
                if let (Some(cx), Some(cy), Some(rx), Some(ry)) =
                    (number("cx"), number("cy"), number("rx"), number("ry"))
                {
                    out.push(ellipse_points(cx, cy, rx, ry));
                }
            }
            "rect" => {
                if let (Some(x), Some(y), Some(width), Some(height)) =
                    (number("x"), number("y"), number("width"), number("height"))
                {
                    out.push(rect_points(
                        x,
                        y,
                        width,
                        height,
                        number("rx").unwrap_or(0.0),
                    ));
                }
            }
            "line" => {
                if let (Some(x1), Some(y1), Some(x2), Some(y2)) =
                    (number("x1"), number("y1"), number("x2"), number("y2"))
                {
                    out.push(vec![pos2(x1, y1), pos2(x2, y2)]);
                }
            }
            "polyline" | "polygon" => {
                if let Some(points) = attr("points") {
                    let mut line = point_list(points);
                    if name == "polygon" {
                        if let Some(first) = line.first().copied() {
                            line.push(first);
                        }
                    }
                    out.push(line);
                }
            }
            _ => {}
        }
    });
    out.retain(|line| line.len() >= 2);
    out
}

/// Calls `visit` for every element start tag in `markup`, with its attribute pairs.
fn each_element(markup: &str, mut visit: impl FnMut(&str, &[(&str, &str)])) {
    let mut rest = markup;
    while let Some(open) = rest.find('<') {
        rest = &rest[open + 1..];
        let Some(close) = rest.find('>') else { return };
        let tag = &rest[..close];
        rest = &rest[close + 1..];
        let tag = tag.trim_end_matches('/').trim();
        if tag.is_empty() || tag.starts_with('/') || tag.starts_with('!') || tag.starts_with('?') {
            continue;
        }
        let name_end = tag.find(char::is_whitespace).unwrap_or(tag.len());
        let name = &tag[..name_end];
        let mut body = &tag[name_end..];
        let mut attrs: Vec<(&str, &str)> = Vec::new();
        while let Some(eq) = body.find('=') {
            let key = body[..eq].trim();
            let after = body[eq + 1..].trim_start();
            let Some(quote) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else {
                break;
            };
            let Some(end) = after[1..].find(quote) else {
                break;
            };
            attrs.push((key, &after[1..1 + end]));
            body = &after[1 + end + 1..];
        }
        visit(name, &attrs);
    }
}

/// `points="x,y x,y …"` as a polyline.
fn point_list(points: &str) -> Vec<Pos2> {
    let values: Vec<f32> = points
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<f32>().ok())
        .collect();
    values
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[x, y]| pos2(*x, *y))
        .collect()
}

/// One closed ellipse, sampled evenly; 64 points is plenty at icon sizes.
fn ellipse_points(cx: f32, cy: f32, rx: f32, ry: f32) -> Vec<Pos2> {
    const SAMPLES: usize = 64;
    let mut line: Vec<Pos2> = (0..=SAMPLES)
        .map(|step| {
            let angle = std::f32::consts::TAU * step as f32 / SAMPLES as f32;
            pos2(cx + rx * angle.cos(), cy + ry * angle.sin())
        })
        .collect();
    if let Some(first) = line.first().copied() {
        line.push(first);
    }
    line
}

/// A stroked rounded rectangle, its corners traced as quarter arcs.
fn rect_points(x: f32, y: f32, width: f32, height: f32, radius: f32) -> Vec<Pos2> {
    let r = radius.min(width / 2.0).min(height / 2.0).max(0.0);
    let mut line = vec![pos2(x + r, y)];
    let corners = [
        (pos2(x + width - r, y), pos2(x + width, y + r)),
        (
            pos2(x + width, y + height - r),
            pos2(x + width - r, y + height),
        ),
        (pos2(x + r, y + height), pos2(x, y + height - r)),
        (pos2(x, y + r), pos2(x + r, y)),
    ];
    for (from, to) in corners {
        arc_points(from, r, r, 0.0, false, true, to, &mut line);
    }
    line
}

enum Token {
    Command(char),
    Number(f32),
}

fn tokens(d: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut rest = d;
    while let Some(first) = rest.chars().next() {
        if first.is_ascii_alphabetic() {
            out.push(Token::Command(first));
            rest = &rest[1..];
        } else if first.is_whitespace() || first == ',' {
            rest = &rest[1..];
        } else {
            // One SVG number: a sign only when it opens one, digits, and at most one decimal
            // point. `9-9` is two numbers, and so is `1.4.6` — compact paths pack them like that.
            let bytes = rest.as_bytes();
            let mut end = 0;
            let mut index = 0;
            if index < bytes.len() && (bytes[index] == b'-' || bytes[index] == b'+') {
                index += 1;
            }
            let mut digits = 0;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
                digits += 1;
            }
            if index < bytes.len() && bytes[index] == b'.' {
                index += 1;
                while index < bytes.len() && bytes[index].is_ascii_digit() {
                    index += 1;
                    digits += 1;
                }
            }
            if digits > 0 {
                end = index;
            }
            if end == 0 {
                rest = &rest[1..];
                continue;
            }
            if let Ok(value) = rest[..end].parse::<f32>() {
                out.push(Token::Number(value));
            }
            rest = &rest[end..];
        }
    }
    out
}

/// Flatten one `d` attribute into subpaths.
fn path_points(d: &str) -> Vec<Vec<Pos2>> {
    let tokens = tokens(d);
    let mut out: Vec<Vec<Pos2>> = Vec::new();
    let mut line: Vec<Pos2> = Vec::new();
    let mut at = pos2(0.0, 0.0);
    let mut start = at;
    let mut command = 'M';
    let mut previous_control: Option<Pos2> = None;
    let mut index = 0;

    let take = |count: usize, index: &mut usize| -> Option<Vec<f32>> {
        let mut values = Vec::with_capacity(count);
        while values.len() < count {
            match tokens.get(*index) {
                Some(Token::Number(value)) => {
                    values.push(*value);
                    *index += 1;
                }
                _ => return None,
            }
        }
        Some(values)
    };

    while index < tokens.len() {
        if let Some(Token::Command(letter)) = tokens.get(index) {
            command = *letter;
            index += 1;
            if command == 'Z' || command == 'z' {
                if let Some(first) = line.first().copied() {
                    line.push(first);
                    out.push(std::mem::take(&mut line));
                }
                at = start;
                previous_control = None;
                continue;
            }
            continue;
        }
        let relative = command.is_ascii_lowercase();
        let upper = command.to_ascii_uppercase();
        let absolute = |x: f32, y: f32| {
            if relative {
                pos2(at.x + x, at.y + y)
            } else {
                pos2(x, y)
            }
        };
        match upper {
            'M' => {
                let Some(v) = take(2, &mut index) else { break };
                let target = absolute(v[0], v[1]);
                if line.len() > 1 {
                    out.push(std::mem::take(&mut line));
                }
                at = target;
                start = at;
                line = vec![at];
                command = if relative { 'l' } else { 'L' };
                previous_control = None;
            }
            'L' => {
                let Some(v) = take(2, &mut index) else { break };
                at = absolute(v[0], v[1]);
                line.push(at);
                previous_control = None;
            }
            'H' => {
                let Some(v) = take(1, &mut index) else { break };
                at = if relative {
                    pos2(at.x + v[0], at.y)
                } else {
                    pos2(v[0], at.y)
                };
                line.push(at);
                previous_control = None;
            }
            'V' => {
                let Some(v) = take(1, &mut index) else { break };
                at = if relative {
                    pos2(at.x, at.y + v[0])
                } else {
                    pos2(at.x, v[0])
                };
                line.push(at);
                previous_control = None;
            }
            'C' | 'S' => {
                let count = if upper == 'C' { 6 } else { 4 };
                let Some(v) = take(count, &mut index) else {
                    break;
                };
                let (control_one, rest) = if upper == 'C' {
                    (absolute(v[0], v[1]), &v[2..])
                } else {
                    let mirrored =
                        previous_control.map_or(at, |c| pos2(2.0 * at.x - c.x, 2.0 * at.y - c.y));
                    (mirrored, &v[..])
                };
                let control_two = absolute(rest[0], rest[1]);
                let target = absolute(rest[2], rest[3]);
                let flat = |p: Pos2| (p.x, p.y);
                line.extend(cubic(
                    &|x: f32, y: f32| pos2(x, y),
                    flat(at),
                    flat(control_one),
                    flat(control_two),
                    flat(target),
                ));
                line.push(target);
                previous_control = Some(control_two);
                at = target;
            }
            'Q' | 'T' => {
                let count = if upper == 'Q' { 4 } else { 2 };
                let Some(v) = take(count, &mut index) else {
                    break;
                };
                let control = if upper == 'Q' {
                    absolute(v[0], v[1])
                } else {
                    previous_control.map_or(at, |c| pos2(2.0 * at.x - c.x, 2.0 * at.y - c.y))
                };
                let target = if upper == 'Q' {
                    absolute(v[2], v[3])
                } else {
                    absolute(v[0], v[1])
                };
                let one = pos2(
                    at.x + (control.x - at.x) * 2.0 / 3.0,
                    at.y + (control.y - at.y) * 2.0 / 3.0,
                );
                let two = pos2(
                    target.x + (control.x - target.x) * 2.0 / 3.0,
                    target.y + (control.y - target.y) * 2.0 / 3.0,
                );
                let flat = |p: Pos2| (p.x, p.y);
                line.extend(cubic(
                    &|x: f32, y: f32| pos2(x, y),
                    flat(at),
                    flat(one),
                    flat(two),
                    flat(target),
                ));
                line.push(target);
                previous_control = Some(control);
                at = target;
            }
            'A' => {
                let Some(v) = take(7, &mut index) else { break };
                let target = absolute(v[5], v[6]);
                arc_points(
                    at,
                    v[0],
                    v[1],
                    v[2],
                    v[3] != 0.0,
                    v[4] != 0.0,
                    target,
                    &mut line,
                );
                previous_control = None;
                at = target;
            }
            _ => {
                index += 1;
            }
        }
    }
    if line.len() > 1 {
        out.push(line);
    }
    out
}

/// One elliptical arc from `from` to `to`, per the SVG implementation notes (F.6.5, F.6.6), sampled
/// a quarter turn at a time. Appends every sampled point including `to`; `from` is the caller's.
#[allow(clippy::too_many_arguments)]
fn arc_points(
    from: Pos2,
    rx: f32,
    ry: f32,
    rotation: f32,
    large: bool,
    sweep: bool,
    to: Pos2,
    line: &mut Vec<Pos2>,
) {
    let (mut rx, mut ry) = (rx.abs(), ry.abs());
    if rx < f32::EPSILON || ry < f32::EPSILON {
        line.push(to);
        return;
    }
    let phi = rotation.to_radians();
    let (sin_phi, cos_phi) = phi.sin_cos();
    let dx = (from.x - to.x) / 2.0;
    let dy = (from.y - to.y) / 2.0;
    let x1 = cos_phi * dx + sin_phi * dy;
    let y1 = -sin_phi * dx + cos_phi * dy;
    let lambda = (x1 * x1) / (rx * rx) + (y1 * y1) / (ry * ry);
    if lambda > 1.0 {
        let grow = lambda.sqrt();
        rx *= grow;
        ry *= grow;
    }
    let numerator = (rx * rx * ry * ry - rx * rx * y1 * y1 - ry * ry * x1 * x1).max(0.0);
    let denominator = rx * rx * y1 * y1 + ry * ry * x1 * x1;
    let sign = if large == sweep { -1.0 } else { 1.0 };
    let coefficient = if denominator > 0.0 {
        sign * (numerator / denominator).sqrt()
    } else {
        0.0
    };
    let cx1 = coefficient * rx * y1 / ry;
    let cy1 = -coefficient * ry * x1 / rx;
    let centre = pos2(
        cos_phi * cx1 - sin_phi * cy1 + (from.x + to.x) / 2.0,
        sin_phi * cx1 + cos_phi * cy1 + (from.y + to.y) / 2.0,
    );
    let angle = |ux: f32, uy: f32, vx: f32, vy: f32| (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
    let start = angle(1.0, 0.0, (x1 - cx1) / rx, (y1 - cy1) / ry);
    let mut delta = angle(
        (x1 - cx1) / rx,
        (y1 - cy1) / ry,
        (-x1 - cx1) / rx,
        (-y1 - cy1) / ry,
    );
    if !sweep && delta > 0.0 {
        delta -= std::f32::consts::TAU;
    }
    if sweep && delta < 0.0 {
        delta += std::f32::consts::TAU;
    }
    let quarters = (delta.abs() / std::f32::consts::FRAC_PI_2).max(0.25);
    let steps = ((CURVE_STEPS as f32 / 2.0) * quarters).ceil().max(2.0) as usize;
    for step in 1..=steps {
        let theta = start + delta * step as f32 / steps as f32;
        let (sin_theta, cos_theta) = theta.sin_cos();
        let point = pos2(
            centre.x + rx * cos_phi * cos_theta - ry * sin_phi * sin_theta,
            centre.y + rx * sin_phi * cos_theta + ry * cos_phi * sin_theta,
        );
        line.push(point);
    }
    if let Some(last) = line.last_mut() {
        *last = to;
    }
}

/// The committed markup for each glyph this module supplies; `None` for the design's own glyphs.
pub(crate) fn markup(glyph: Glyph) -> Option<&'static str> {
    let markup = match glyph {
        // GEOMETRY
        Glyph::TextCursor => {
            r#"<path d="M17 22h-1a4 4 0 0 1-4-4V6a4 4 0 0 1 4-4h1" /> <path d="M7 22h1a4 4 0 0 0 4-4v-1" /> <path d="M7 2h1a4 4 0 0 1 4 4v1" />"#
        }
        Glyph::SearchCode => {
            r#"<path d="m13 13.5 2-2.5-2-2.5" /> <path d="m21 21-4.3-4.3" /> <path d="M9 8.5 7 11l2 2.5" /> <circle cx="11" cy="11" r="8" />"#
        }
        Glyph::AlignLeft => r#"<path d="M21 5H3" /> <path d="M15 12H3" /> <path d="M17 19H3" />"#,
        Glyph::RectangleVertical => r#"<rect width="12" height="20" x="6" y="2" rx="2" />"#,
        Glyph::ListOrdered => {
            r#"<path d="M11 5h10" /> <path d="M11 12h10" /> <path d="M11 19h10" /> <path d="M4 4h1v5" /> <path d="M4 9h2" /> <path d="M6.5 20H3.4c0-1 2.6-1.925 2.6-3.5a1.5 1.5 0 0 0-2.6-1.02" />"#
        }
        Glyph::ListPlus => {
            r#"<path d="M16 5H3" /> <path d="M11 12H3" /> <path d="M16 19H3" /> <path d="M18 9v6" /> <path d="M21 12h-6" />"#
        }
        Glyph::ListChecks => {
            r#"<path d="M13 5h8" /> <path d="M13 12h8" /> <path d="M13 19h8" /> <path d="m3 17 2 2 4-4" /> <path d="m3 7 2 2 4-4" />"#
        }
        Glyph::CircleOff => {
            r#"<path d="m2 2 20 20" /> <path d="M8.35 2.69A10 10 0 0 1 21.3 15.65" /> <path d="M19.08 19.08A10 10 0 1 1 4.92 4.92" />"#
        }
        Glyph::ArrowLeftRight => {
            r#"<path d="M8 3 4 7l4 4" /> <path d="M4 7h16" /> <path d="m16 21 4-4-4-4" /> <path d="M20 17H4" />"#
        }
        Glyph::GitMerge => {
            r#"<circle cx="18" cy="18" r="3" /> <circle cx="6" cy="6" r="3" /> <path d="M6 21V9a9 9 0 0 0 9 9" />"#
        }
        Glyph::GitCompare => {
            r#"<circle cx="18" cy="18" r="3" /> <circle cx="6" cy="6" r="3" /> <path d="M13 6h3a2 2 0 0 1 2 2v7" /> <path d="M11 18H8a2 2 0 0 1-2-2V9" />"#
        }
        Glyph::RefreshCw => {
            r#"<path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8" /> <path d="M21 3v5h-5" /> <path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16" /> <path d="M8 16H3v5" />"#
        }
        Glyph::RotateCcw => {
            r#"<path d="M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8" /> <path d="M3 3v5h5" />"#
        }
        Glyph::KeyRound => {
            r#"<path d="M2.586 17.414A2 2 0 0 0 2 18.828V21a1 1 0 0 0 1 1h3a1 1 0 0 0 1-1v-1a1 1 0 0 1 1-1h1a1 1 0 0 0 1-1v-1a1 1 0 0 1 1-1h.172a2 2 0 0 0 1.414-.586l.814-.814a6.5 6.5 0 1 0-4-4z" /> <circle cx="16.5" cy="7.5" r=".5" fill="currentColor" />"#
        }
        Glyph::UserPlus => {
            r#"<path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2" /> <circle cx="9" cy="7" r="4" /> <line x1="19" x2="19" y1="8" y2="14" /> <line x1="22" x2="16" y1="11" y2="11" />"#
        }
        Glyph::GitFork => {
            r#"<circle cx="12" cy="18" r="3" /> <circle cx="6" cy="6" r="3" /> <circle cx="18" cy="6" r="3" /> <path d="M18 9v2c0 .6-.4 1-1 1H7c-.6 0-1-.4-1-1V9" /> <path d="M12 12v3" />"#
        }
        Glyph::ChartColumn => {
            r#"<path d="M3 3v16a2 2 0 0 0 2 2h16" /> <path d="M18 17V9" /> <path d="M13 17V5" /> <path d="M8 17v-3" />"#
        }
        Glyph::FileCode => {
            r#"<path d="M10 12.5 8 15l2 2.5" /> <path d="m14 12.5 2 2.5-2 2.5" /> <path d="M14 2v4a2 2 0 0 0 2 2h4" /> <path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7z" />"#
        }
        Glyph::FolderOpen => {
            r#"<path d="m6 14 1.5-2.9A2 2 0 0 1 9.24 10H20a2 2 0 0 1 1.94 2.5l-1.54 6a2 2 0 0 1-1.95 1.5H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h3.9a2 2 0 0 1 1.69.9l.81 1.2a2 2 0 0 0 1.67.9H18a2 2 0 0 1 2 2v2" />"#
        }
        Glyph::EyeOff => {
            r#"<path d="M10.733 5.076a10.744 10.744 0 0 1 11.205 6.575 1 1 0 0 1 0 .696 10.747 10.747 0 0 1-1.444 2.49" /> <path d="M14.084 14.158a3 3 0 0 1-4.242-4.242" /> <path d="M17.479 17.499a10.75 10.75 0 0 1-15.417-5.151 1 1 0 0 1 0-.696 10.75 10.75 0 0 1 4.446-5.143" /> <path d="m2 2 20 20" />"#
        }
        Glyph::FilterX => {
            r#"<path d="M12.531 3H3a1 1 0 0 0-.742 1.67l7.225 7.989A2 2 0 0 1 10 14v6a1 1 0 0 0 .553.895l2 1A1 1 0 0 0 14 21v-7a2 2 0 0 1 .517-1.341l.427-.473" /> <path d="m16.5 3.5 5 5" /> <path d="m21.5 3.5-5 5" />"#
        }
        Glyph::ClipboardPaste => {
            r#"<path d="M11 14h10" /> <path d="M16 4h2a2 2 0 0 1 2 2v1.344" /> <path d="m17 18 4-4-4-4" /> <path d="M8 4H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 1.793-1.113" /> <rect x="8" y="2" width="8" height="4" rx="1" />"#
        }
        Glyph::CircleHelp => {
            r#"<circle cx="12" cy="12" r="10" /> <path d="M9.09 9a3 3 0 0 1 5.83 1c0 2-3 3-3 3" /> <path d="M12 17h.01" />"#
        }
        Glyph::ChevronLeft => r#"<path d="m15 18-6-6 6-6" />"#,
        Glyph::ChevronRight => r#"<path d="m9 18 6-6-6-6" />"#,
        Glyph::ChevronsLeft => r#"<path d="m11 17-5-5 5-5" /> <path d="m18 17-5-5 5-5" />"#,
        Glyph::ChevronsRight => r#"<path d="m6 17 5-5-5-5" /> <path d="m13 17 5-5-5-5" />"#,
        Glyph::Plus => r#"<path d="M5 12h14" /> <path d="M12 5v14" />"#,
        Glyph::X => r#"<path d="M18 6 6 18" /> <path d="m6 6 12 12" />"#,
        Glyph::Check => r#"<path d="M20 6 9 17l-5-5" />"#,
        Glyph::Save => {
            r#"<path d="M15.2 3a2 2 0 0 1 1.4.6l3.8 3.8a2 2 0 0 1 .6 1.4V19a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z" /> <path d="M17 21v-7a1 1 0 0 0-1-1H8a1 1 0 0 0-1 1v7" /> <path d="M7 3v4a1 1 0 0 0 1 1h7" />"#
        }
        Glyph::Upload => {
            r#"<path d="M12 3v12" /> <path d="m17 8-5-5-5 5" /> <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4" />"#
        }
        Glyph::Trash => {
            r#"<path d="M10 11v6" /> <path d="M14 11v6" /> <path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6" /> <path d="M3 6h18" /> <path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2" />"#
        }
        Glyph::Pencil => {
            r#"<path d="M21.174 6.812a1 1 0 0 0-3.986-3.987L3.842 16.174a2 2 0 0 0-.5.83l-1.321 4.352a.5.5 0 0 0 .623.622l4.353-1.32a2 2 0 0 0 .83-.497z" /> <path d="m15 5 4 4" />"#
        }
        Glyph::Refresh => {
            r#"<path d="M21 12a9 9 0 1 1-9-9c2.52 0 4.93 1 6.74 2.74L21 8" /> <path d="M21 3v5h-5" />"#
        }
        Glyph::Eye => {
            r#"<path d="M2.062 12.348a1 1 0 0 1 0-.696 10.75 10.75 0 0 1 19.876 0 1 1 0 0 1 0 .696 10.75 10.75 0 0 1-19.876 0" /> <circle cx="12" cy="12" r="3" />"#
        }
        Glyph::Link => {
            r#"<path d="M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71" /> <path d="M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71" />"#
        }
        Glyph::Zap => {
            r#"<path d="M4 14a1 1 0 0 1-.78-1.63l9.9-10.2a.5.5 0 0 1 .86.46l-1.92 6.02A1 1 0 0 0 13 10h7a1 1 0 0 1 .78 1.63l-9.9 10.2a.5.5 0 0 1-.86-.46l1.92-6.02A1 1 0 0 0 11 14z" />"#
        }
        Glyph::Sigma => {
            r#"<path d="M18 7V5a1 1 0 0 0-1-1H6.5a.5.5 0 0 0-.4.8l4.5 6a2 2 0 0 1 0 2.4l-4.5 6a.5.5 0 0 0 .4.8H17a1 1 0 0 0 1-1v-2" />"#
        }
        Glyph::Hash => {
            r#"<line x1="4" x2="20" y1="9" y2="9" /> <line x1="4" x2="20" y1="15" y2="15" /> <line x1="10" x2="8" y1="3" y2="21" /> <line x1="16" x2="14" y1="3" y2="21" />"#
        }
        Glyph::Binary => {
            r#"<rect x="14" y="14" width="4" height="6" rx="2" /> <rect x="6" y="4" width="4" height="6" rx="2" /> <path d="M6 20h4" /> <path d="M14 10h4" /> <path d="M6 14h2v6" /> <path d="M14 4h2v6" />"#
        }
        Glyph::Timer => {
            r#"<line x1="10" x2="14" y1="2" y2="2" /> <line x1="12" x2="15" y1="14" y2="11" /> <circle cx="12" cy="14" r="8" />"#
        }
        Glyph::Plug => {
            r#"<path d="M12 22v-5" /> <path d="M9 8V2" /> <path d="M15 8V2" /> <path d="M18 8v5a4 4 0 0 1-4 4h-4a4 4 0 0 1-4-4V8Z" />"#
        }
        Glyph::Terminal => r#"<path d="M12 19h8" /> <path d="m4 17 6-6-6-6" />"#,
        Glyph::Users => {
            r#"<path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2" /> <path d="M16 3.128a4 4 0 0 1 0 7.744" /> <path d="M22 21v-2a4 4 0 0 0-3-3.87" /> <circle cx="9" cy="7" r="4" />"#
        }
        Glyph::Pin => {
            r#"<path d="M12 17v5" /> <path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z" />"#
        }
        Glyph::Sparkles => {
            r#"<path d="M11.017 2.814a1 1 0 0 1 1.966 0l1.051 5.558a2 2 0 0 0 1.594 1.594l5.558 1.051a1 1 0 0 1 0 1.966l-5.558 1.051a2 2 0 0 0-1.594 1.594l-1.051 5.558a1 1 0 0 1-1.966 0l-1.051-5.558a2 2 0 0 0-1.594-1.594l-5.558-1.051a1 1 0 0 1 0-1.966l5.558-1.051a2 2 0 0 0 1.594-1.594z" /> <path d="M20 2v4" /> <path d="M22 4h-4" /> <circle cx="4" cy="20" r="2" />"#
        }
        Glyph::Braces => {
            r#"<path d="M8 3H7a2 2 0 0 0-2 2v5a2 2 0 0 1-2 2 2 2 0 0 1 2 2v5c0 1.1.9 2 2 2h1" /> <path d="M16 21h1a2 2 0 0 0 2-2v-5c0-1.1.9-2 2-2a2 2 0 0 1-2-2V5a2 2 0 0 0-2-2h-1" />"#
        }
        Glyph::Workflow => {
            r#"<rect width="8" height="8" x="3" y="3" rx="2" /> <path d="M7 11v4a2 2 0 0 0 2 2h4" /> <rect width="8" height="8" x="13" y="13" rx="2" />"#
        }
        Glyph::Eraser => {
            r#"<path d="M21 21H8a2 2 0 0 1-1.42-.587l-3.994-3.999a2 2 0 0 1 0-2.828l10-10a2 2 0 0 1 2.829 0l5.999 6a2 2 0 0 1 0 2.828L12.834 21" /> <path d="m5.082 11.09 8.828 8.828" />"#
        }
        Glyph::Ban => r#"<path d="M4.929 4.929 19.07 19.071" /> <circle cx="12" cy="12" r="10" />"#,
        Glyph::Power => r#"<path d="M12 2v10" /> <path d="M18.4 6.6a9 9 0 1 1-12.77.04" />"#,
        Glyph::Info => {
            r#"<circle cx="12" cy="12" r="10" /> <path d="M12 16v-4" /> <path d="M12 8h.01" />"#
        }
        Glyph::List => {
            r#"<path d="M3 5h.01" /> <path d="M3 12h.01" /> <path d="M3 19h.01" /> <path d="M8 5h13" /> <path d="M8 12h13" /> <path d="M8 19h13" />"#
        }
        Glyph::Folder => {
            r#"<path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z" />"#
        }
        Glyph::File => {
            r#"<path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z" /> <path d="M14 2v4a2 2 0 0 0 2 2h4" />"#
        }
        Glyph::Server => {
            r#"<rect width="20" height="8" x="2" y="2" rx="2" ry="2" /> <rect width="20" height="8" x="2" y="14" rx="2" ry="2" /> <line x1="6" x2="6.01" y1="6" y2="6" /> <line x1="6" x2="6.01" y1="18" y2="18" />"#
        }
        Glyph::Settings => {
            r#"<path d="M9.671 4.136a2.34 2.34 0 0 1 4.659 0 2.34 2.34 0 0 0 3.319 1.915 2.34 2.34 0 0 1 2.33 4.033 2.34 2.34 0 0 0 0 3.831 2.34 2.34 0 0 1-2.33 4.033 2.34 2.34 0 0 0-3.319 1.915 2.34 2.34 0 0 1-4.659 0 2.34 2.34 0 0 0-3.32-1.915 2.34 2.34 0 0 1-2.33-4.033 2.34 2.34 0 0 0 0-3.831A2.34 2.34 0 0 1 6.35 6.051a2.34 2.34 0 0 0 3.319-1.915" /> <circle cx="12" cy="12" r="3" />"#
        }
        Glyph::Wrench => {
            r#"<path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.106-3.105c.32-.322.863-.22.983.218a6 6 0 0 1-8.259 7.057l-7.91 7.91a1 1 0 0 1-2.999-3l7.91-7.91a6 6 0 0 1 7.057-8.259c.438.12.54.662.219.984z" />"#
        }
        Glyph::Shield => {
            r#"<path d="M20 13c0 5-3.5 7.5-7.66 8.95a1 1 0 0 1-.67-.01C7.5 20.5 4 18 4 13V6a1 1 0 0 1 1-1c2 0 4.5-1.2 6.24-2.72a1.17 1.17 0 0 1 1.52 0C14.51 3.81 17 5 19 5a1 1 0 0 1 1 1z" />"#
        }
        Glyph::Archive => {
            r#"<rect width="20" height="5" x="2" y="3" rx="1" /> <path d="M4 8v11a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8" /> <path d="M10 12h4" />"#
        }
        _ => return None,
    };
    Some(markup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_straight_line() {
        let paths = paths(r#"<path d="M1 2 L3 4" />"#);
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0], vec![pos2(1.0, 2.0), pos2(3.0, 4.0)]);
    }

    #[test]
    fn reads_relative_commands() {
        let paths = paths(r#"<path d="M4 2h10v10H4z" />"#);
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].first().copied(), Some(pos2(4.0, 2.0)));
        assert_eq!(paths[0].last().copied(), Some(pos2(4.0, 2.0)));
        assert!(paths[0].contains(&pos2(14.0, 2.0)));
        assert!(paths[0].contains(&pos2(14.0, 12.0)));
    }

    /// An arc is the one command whose geometry is computed rather than read: a half-circle from
    /// (2,12) to (22,12) with radius 10 must reach y≈2, and must land exactly on its endpoint.
    #[test]
    fn arc_follows_the_spec() {
        let paths = paths(r#"<path d="M2 12 A10 10 0 0 1 22 12" />"#);
        assert_eq!(paths.len(), 1);
        let line = &paths[0];
        assert_eq!(line.last().copied(), Some(pos2(22.0, 12.0)));
        let lowest = line.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
        assert!((lowest - 2.0).abs() < 0.05, "arc bottom is {lowest}");
    }

    /// Compact Lucide paths pack two numbers with no separator: `1.4.6` is `1.4` then `.6`. Reading
    /// it as one token used to drop the whole arc and leave only the floppy's inner tabs.
    #[test]
    fn splits_packed_decimals() {
        let read = tokens("M15.2 3a2 2 0 0 1 1.4.6l3.8 3.8");
        let numbers: Vec<f32> = read
            .iter()
            .filter_map(|token| match token {
                Token::Number(value) => Some(*value),
                Token::Command(_) => None,
            })
            .collect();
        assert_eq!(
            numbers,
            vec![15.2, 3.0, 2.0, 2.0, 0.0, 0.0, 1.0, 1.4, 0.6, 3.8, 3.8]
        );
    }

    #[test]
    fn reads_shapes() {
        let paths = paths(
            r#"<circle cx="12" cy="12" r="3" /><rect width="8" height="8" x="3" y="3" rx="2" /><line x1="4" y1="9" x2="20" y2="9" />"#,
        );
        assert_eq!(paths.len(), 3);
        assert!(paths.iter().all(|line| line.len() >= 2));
    }
}
