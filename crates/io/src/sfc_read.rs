//! SFC (SXF Level 2 feature_mode, `.sfc`) → Drawing reader.
//!
//! Reads Japanese SCADEC / SXF Level 2 `.sfc` files (ISO-10303-21 container with `/*SXF ... SXF*/`
//! feature blocks) directly into CADCraft's metric [`Drawing`] model.

use std::collections::{BTreeSet, HashMap};
use std::f64::consts::{PI, TAU};
use std::sync::Arc as StdArc;

use cadcraft_color::{Color, Rgb};
use cadcraft_doc::{
    Arc as DocArc, Block as DocBlock, Circle, Common, Drawing, Ellipse, Entity as DocEntity, EntityKind, HAlign, Hatch, HatchLoop, Insert, Layer,
    Line, Linetype, Lineweight, LwPolyline, PageSetup, Point, Space, Text, TextStyle, VAlign,
};
use cadcraft_geom::{PolyVertex, Vec2, Vec3};
use encoding_rs::SHIFT_JIS;

use crate::{IoError, Result};

/// Maximum entities imported per drawing to bound memory use.
const MAX_ENTITIES: usize = 2_000_000;
const DEFAULT_TEXT_HEIGHT: f64 = 2.5;

/// Quick sniff for SCADEC / SXF `.sfc` files.
pub fn is_sfc_signature(bytes: &[u8]) -> bool {
    let head_len = bytes.len().min(4096);
    let head = String::from_utf8_lossy(&bytes[..head_len]);
    head.contains("ISO-10303-21") && (head.contains("SCADEC") || head.contains("/*SXF"))
}

/// Read an SXF Level 2 `.sfc` file into a metric [`Drawing`].
pub fn read(bytes: &[u8]) -> Result<Drawing> {
    let text = decode_sfc_bytes(bytes);
    let records = extract_sxf_records(&text);
    if records.is_empty() {
        return Err(IoError::Format("SFC: no /*SXF ... SXF*/ feature blocks found".into()));
    }

    let mut reader = SfcReader::new();
    reader.prescan_tables(&records);
    reader.process_records(&records)?;
    reader.finalize();
    Ok(reader.drawing)
}

fn decode_sfc_bytes(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    let (cow, _, _) = SHIFT_JIS.decode(bytes);
    cow.into_owned()
}

/// Decode STEP Part 21 `\X2\XXXX...\X0\` UTF-16BE hex escape sequences into UTF-8.
fn decode_p21_escapes(input: &str) -> String {
    if !input.contains("\\X2\\") {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("\\X2\\") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 4..];
        let Some(end) = after.find("\\X0\\") else {
            out.push_str(&rest[pos..]);
            return out;
        };
        let hex = &after[..end];
        let mut units = Vec::with_capacity(hex.len() / 4);
        let bytes = hex.as_bytes();
        let mut i = 0;
        while i + 4 <= bytes.len() {
            if let Ok(chunk) = std::str::from_utf8(&bytes[i..i + 4])
                && let Ok(code) = u16::from_str_radix(chunk, 16)
            {
                units.push(code);
            }
            i += 4;
        }
        out.push_str(&String::from_utf16_lossy(&units));
        rest = &after[end + 4..];
    }
    out.push_str(rest);
    out
}

#[derive(Debug)]
struct SxfRecord {
    name: String,
    args: Vec<String>,
}

fn extract_sxf_records(text: &str) -> Vec<SxfRecord> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("/*SXF") {
        let after_start = &rest[start + 5..];
        let Some(end) = after_start.find("SXF*/") else {
            break;
        };
        let body = after_start[..end].trim();
        if let Some(rec) = parse_sxf_record(body) {
            out.push(rec);
        }
        rest = &after_start[end + 5..];
    }
    out
}

fn parse_sxf_record(body: &str) -> Option<SxfRecord> {
    let eq = body.find('=')?;
    let rhs = body[eq + 1..].trim();
    let open = rhs.find('(')?;
    let close = rhs.rfind(')')?;
    if close <= open {
        return None;
    }
    let name = rhs[..open].trim().to_ascii_lowercase();
    let args = split_sxf_args(&rhs[open + 1..close]);
    Some(SxfRecord { name, args })
}

/// Split top-level comma-separated arguments inside a feature call, respecting `'...'`, `\'...\'`,
/// and nested `(...)` lists.
fn split_sxf_args(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    let mut paren_depth: i32 = 0;
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if !in_quote {
            if ch == '\\' && i + 1 < chars.len() && chars[i + 1] == '\'' {
                in_quote = true;
                i += 2;
                continue;
            }
            if ch == '\'' {
                in_quote = true;
                i += 1;
                continue;
            }
            if ch == '(' {
                paren_depth += 1;
                cur.push(ch);
            } else if ch == ')' {
                paren_depth = (paren_depth - 1).max(0);
                cur.push(ch);
            } else if ch == ',' && paren_depth == 0 {
                args.push(cur.trim().to_owned());
                cur.clear();
            } else if ch != '\r' && ch != '\n' {
                cur.push(ch);
            }
        } else if ch == '\\' && i + 1 < chars.len() && chars[i + 1] == '\'' {
            in_quote = false;
            i += 2;
            continue;
        } else if ch == '\'' {
            if i + 1 < chars.len() && chars[i + 1] == '\'' {
                cur.push('\'');
                i += 2;
                continue;
            }
            in_quote = false;
        } else if ch != '\r' && ch != '\n' {
            cur.push(ch);
        }
        i += 1;
    }
    if !cur.is_empty() || !args.is_empty() {
        args.push(cur.trim().to_owned());
    }
    args
}

fn parse_f64(args: &[String], idx: usize) -> f64 {
    args.get(idx).and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0)
}

fn parse_i32(args: &[String], idx: usize) -> i32 {
    args.get(idx).and_then(|s| s.trim().parse::<i32>().ok()).unwrap_or(0)
}

fn parse_usize(args: &[String], idx: usize) -> usize {
    args.get(idx).and_then(|s| s.trim().parse::<usize>().ok()).unwrap_or(0)
}

fn parse_str(args: &[String], idx: usize) -> String {
    args.get(idx).map(|s| decode_p21_escapes(s)).unwrap_or_default()
}

fn parse_f64_list(raw: &str) -> Vec<f64> {
    let trimmed = raw.trim().trim_start_matches('(').trim_end_matches(')');
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed.split(',').filter_map(|p| p.trim().parse::<f64>().ok()).collect()
}

fn parse_usize_list(raw: &str) -> Vec<usize> {
    let trimmed = raw.trim().trim_start_matches('(').trim_end_matches(')');
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed.split(',').filter_map(|p| p.trim().parse::<usize>().ok()).collect()
}

fn all_finite(vals: &[f64]) -> bool {
    vals.iter().all(|v| v.is_finite())
}

struct SxfTextSpec {
    font_idx: usize,
    value: String,
    pos: Vec2,
    height: f64,
    width: f64,
    angle_deg: f64,
    slant_deg: f64,
    b_pnt: i32,
}

#[derive(Clone)]
struct CompositeCurve {
    points: Vec<Vec2>,
}

struct SfcReader {
    drawing: Drawing,
    colors: HashMap<usize, Color>,
    linetypes: HashMap<usize, String>,
    widths_mm: HashMap<usize, f64>,
    text_styles: HashMap<usize, String>,
    layer_names: HashMap<usize, String>,
    next_user_color: usize,
    next_user_font: usize,
    next_width: usize,
    next_text_font: usize,
    next_layer: usize,
    pending_curve_parts: Vec<Vec<Vec2>>,
    composite_curves: Vec<CompositeCurve>,
    pending_entities: Vec<(Common, EntityKind)>,
    used_block_names: BTreeSet<String>,
    entity_count: usize,
    sheet_applied: bool,
}

impl SfcReader {
    fn new() -> Self {
        let mut reader = SfcReader {
            drawing: Drawing::new_metric(),
            colors: HashMap::new(),
            linetypes: HashMap::new(),
            widths_mm: HashMap::new(),
            text_styles: HashMap::new(),
            layer_names: HashMap::new(),
            next_user_color: 17,
            next_user_font: 17,
            next_width: 1,
            next_text_font: 1,
            next_layer: 1,
            pending_curve_parts: Vec::new(),
            composite_curves: Vec::new(),
            pending_entities: Vec::new(),
            used_block_names: BTreeSet::new(),
            entity_count: 0,
            sheet_applied: false,
        };
        reader.seed_defaults();
        reader
    }

    fn seed_defaults(&mut self) {
        for (idx, (_, rgb)) in SXF_PREDEFINED_COLORS.iter().enumerate() {
            let color = if matches!(rgb, Rgb(0, 0, 0) | Rgb(255, 255, 255)) {
                Color::Index(7)
            } else {
                Color::True(*rgb)
            };
            self.colors.insert(idx + 1, color);
        }
        for (idx, (name, pat)) in SXF_PREDEFINED_LINETYPES.iter().enumerate() {
            let lt_name = if *name == "continuous" { "Continuous".to_owned() } else { format!("SXF_{name}") };
            if !pat.is_empty() && self.drawing.linetype(&lt_name).is_none() {
                self.drawing.linetypes.push(Linetype::simple(&lt_name, name, pat));
            }
            self.linetypes.insert(idx + 1, lt_name);
        }
    }

    fn prescan_tables(&mut self, records: &[SxfRecord]) {
        for rec in records {
            match rec.name.as_str() {
                "pre_defined_colour_feature" => {
                    let name = parse_str(&rec.args, 0).to_ascii_lowercase();
                    if let Some((idx, (_, rgb))) = SXF_PREDEFINED_COLORS.iter().enumerate().find(|(_, (n, _))| *n == name) {
                        let color = if matches!(rgb, Rgb(0, 0, 0) | Rgb(255, 255, 255)) {
                            Color::Index(7)
                        } else {
                            Color::True(*rgb)
                        };
                        self.colors.insert(idx + 1, color);
                    }
                }
                "user_defined_colour_feature" => {
                    let r = parse_i32(&rec.args, 0).clamp(0, 255) as u8;
                    let g = parse_i32(&rec.args, 1).clamp(0, 255) as u8;
                    let b = parse_i32(&rec.args, 2).clamp(0, 255) as u8;
                    let color = if matches!((r, g, b), (0, 0, 0) | (255, 255, 255)) {
                        Color::Index(7)
                    } else {
                        Color::True(Rgb(r, g, b))
                    };
                    self.colors.insert(self.next_user_color, color);
                    self.next_user_color += 1;
                }
                "pre_defined_font_feature" => {
                    let name = parse_str(&rec.args, 0).to_ascii_lowercase();
                    if let Some((idx, (n, pat))) = SXF_PREDEFINED_LINETYPES.iter().enumerate().find(|(_, (n, _))| *n == name) {
                        let lt_name = if *n == "continuous" { "Continuous".to_owned() } else { format!("SXF_{n}") };
                        if !pat.is_empty() && self.drawing.linetype(&lt_name).is_none() {
                            self.drawing.linetypes.push(Linetype::simple(&lt_name, n, pat));
                        }
                        self.linetypes.insert(idx + 1, lt_name);
                    }
                }
                "user_defined_font_feature" => {
                    let raw_name = parse_str(&rec.args, 0);
                    let lt_name = sanitize_name(&raw_name, &format!("SXF_USER_LT_{}", self.next_user_font));
                    let pitches = rec.args.get(2).map(|s| parse_f64_list(s)).unwrap_or_default();
                    let pattern = build_dxf_pattern(&pitches);
                    if !pattern.is_empty() && self.drawing.linetype(&lt_name).is_none() {
                        self.drawing.linetypes.push(Linetype::simple(&lt_name, &raw_name, &pattern));
                    }
                    self.linetypes.insert(self.next_user_font, lt_name);
                    self.next_user_font += 1;
                }
                "width_feature" => {
                    let w = parse_f64(&rec.args, 0);
                    if w.is_finite() && w >= 0.0 {
                        self.widths_mm.insert(self.next_width, w);
                    }
                    self.next_width += 1;
                }
                "text_font_feature" => {
                    let raw = parse_str(&rec.args, 0);
                    let style = self.ensure_text_style(&raw);
                    self.text_styles.insert(self.next_text_font, style);
                    self.next_text_font += 1;
                }
                "layer_feature" => {
                    let raw_name = parse_str(&rec.args, 0);
                    let lflag = parse_i32(&rec.args, 1);
                    let idx = self.next_layer;
                    self.next_layer += 1;
                    let name = sanitize_name(&raw_name, &format!("SXF_L{idx}"));
                    self.ensure_layer(&name, lflag != 0);
                    self.layer_names.insert(idx, name);
                }
                _ => {}
            }
        }
    }

    fn ensure_layer(&mut self, name: &str, visible: bool) {
        if self.drawing.layer(name).is_some() {
            return;
        }
        self.drawing.layers.push(Layer {
            name: name.to_owned(),
            color: Color::Index(7),
            linetype: "Continuous".into(),
            lineweight: Lineweight::Default,
            on: visible,
            frozen: false,
            locked: false,
            plot: true,
            transparency: 0,
            description: String::new(),
            plot_style: "Normal".into(),
            vp_freeze_new: false,
        });
    }

    fn ensure_text_style(&mut self, raw_font: &str) -> String {
        let cleaned = raw_font.trim().trim_start_matches('@').trim();
        if cleaned.is_empty() {
            return "Standard".into();
        }
        let style_name = sanitize_name(cleaned, "Standard");
        if self.drawing.text_style(&style_name).is_none() {
            let font_file = map_sxf_font(cleaned);
            self.drawing.text_styles.push(TextStyle { name: style_name.clone(), font: font_file, ..TextStyle::default() });
        }
        style_name
    }

    fn process_records(&mut self, records: &[SxfRecord]) -> Result<()> {
        for rec in records {
            if self.entity_count > MAX_ENTITIES {
                return Err(IoError::Format(format!("SFC: exceeded maximum entity limit ({MAX_ENTITIES})")));
            }
            match rec.name.as_str() {
                "line_feature" => self.handle_line(&rec.args),
                "circle_feature" => self.handle_circle(&rec.args),
                "arc_feature" => self.handle_arc(&rec.args),
                "ellipse_feature" => self.handle_ellipse(&rec.args),
                "ellipse_arc_feature" => self.handle_ellipse_arc(&rec.args),
                "polyline_feature" => self.handle_polyline(&rec.args),
                "spline_feature" => self.handle_spline(&rec.args),
                "point_marker_feature" => self.handle_point(&rec.args),
                "text_string_feature" => self.handle_text(&rec.args),
                "linear_dim_feature" => self.handle_linear_dim(&rec.args),
                "diameter_dim_feature" | "radius_dim_feature" => self.handle_radial_dim(&rec.args),
                "angular_dim_feature" => self.handle_angular_dim(&rec.args),
                "label_feature" | "balloon_feature" => self.handle_label(&rec.args),
                "composite_curve_org_feature" => self.handle_composite_curve(),
                "fill_area_style_colour_feature" => self.handle_fill_colour(&rec.args),
                "fill_area_style_hatching_feature" => self.handle_fill_hatch(&rec.args),
                "sfig_org_feature" => self.handle_sfig_org(&rec.args),
                "sfig_locate_feature" => self.handle_sfig_locate(&rec.args),
                "drawing_sheet_feature" => self.handle_drawing_sheet(&rec.args),
                _ => {}
            }
        }
        Ok(())
    }

    fn finalize(&mut self) {
        if !self.pending_entities.is_empty() {
            let drained: Vec<_> = self.pending_entities.drain(..).collect();
            for (common, kind) in drained {
                self.drawing.ensure_layer(&common.layer);
                let _ = self.drawing.add(&Space::Model, common, kind);
            }
        }
        if !self.sheet_applied {
            self.apply_paper_setup("A3", 420.0, 297.0, true);
        }
    }

    fn is_composite_part(args: &[String]) -> bool {
        parse_usize(args, 0) == 0 && parse_usize(args, 1) == 0 && parse_usize(args, 2) == 0 && parse_usize(args, 3) == 0
    }

    fn common(&self, layer_idx: usize, color_idx: usize, lt_idx: usize, width_idx: usize) -> Common {
        let layer = self.layer_names.get(&layer_idx).cloned().unwrap_or_else(|| "0".into());
        let color = self.colors.get(&color_idx).copied().unwrap_or(Color::ByLayer);
        let linetype = self.linetypes.get(&lt_idx).cloned().unwrap_or_else(|| "ByLayer".into());
        let lineweight = self
            .widths_mm
            .get(&width_idx)
            .map(|mm| Lineweight::Mm100((*mm * 100.0).round().clamp(0.0, 211.0) as u16))
            .unwrap_or(Lineweight::ByLayer);
        Common { layer, color, linetype, lineweight, ..Common::default() }
    }

    fn push_entity(&mut self, common: Common, kind: EntityKind) {
        self.pending_entities.push((common, kind));
        self.entity_count += 1;
    }

    fn handle_line(&mut self, args: &[String]) {
        let (sx, sy, ex, ey) = (parse_f64(args, 4), parse_f64(args, 5), parse_f64(args, 6), parse_f64(args, 7));
        if !all_finite(&[sx, sy, ex, ey]) {
            return;
        }
        if Self::is_composite_part(args) {
            self.pending_curve_parts.push(vec![Vec2::new(sx, sy), Vec2::new(ex, ey)]);
            return;
        }
        let c = self.common(parse_usize(args, 0), parse_usize(args, 1), parse_usize(args, 2), parse_usize(args, 3));
        self.push_entity(c, EntityKind::Line(Line { a: Vec3::new(sx, sy, 0.0), b: Vec3::new(ex, ey, 0.0) }));
    }

    fn handle_circle(&mut self, args: &[String]) {
        let (cx, cy, r) = (parse_f64(args, 4), parse_f64(args, 5), parse_f64(args, 6));
        if !all_finite(&[cx, cy, r]) || r <= 1e-12 {
            return;
        }
        let c = self.common(parse_usize(args, 0), parse_usize(args, 1), parse_usize(args, 2), parse_usize(args, 3));
        self.push_entity(c, EntityKind::Circle(Circle { center: Vec3::new(cx, cy, 0.0), radius: r }));
    }

    fn handle_arc(&mut self, args: &[String]) {
        let (cx, cy, r) = (parse_f64(args, 4), parse_f64(args, 5), parse_f64(args, 6));
        let dir = parse_i32(args, 7);
        let sa_deg = parse_f64(args, 8);
        let ea_deg = parse_f64(args, 9);
        if !all_finite(&[cx, cy, r, sa_deg, ea_deg]) || r <= 1e-12 {
            return;
        }
        let (start, end) = if dir == 1 { (ea_deg.to_radians(), sa_deg.to_radians()) } else { (sa_deg.to_radians(), ea_deg.to_radians()) };
        if Self::is_composite_part(args) {
            self.pending_curve_parts.push(sample_arc_points(Vec2::new(cx, cy), r, sa_deg.to_radians(), ea_deg.to_radians(), dir == 1));
            return;
        }
        let c = self.common(parse_usize(args, 0), parse_usize(args, 1), parse_usize(args, 2), parse_usize(args, 3));
        self.push_entity(c, EntityKind::Arc(DocArc { center: Vec3::new(cx, cy, 0.0), radius: r, start, end }));
    }

    fn handle_ellipse(&mut self, args: &[String]) {
        let (cx, cy, rx, ry, rot_deg) = (parse_f64(args, 4), parse_f64(args, 5), parse_f64(args, 6), parse_f64(args, 7), parse_f64(args, 8));
        if !all_finite(&[cx, cy, rx, ry, rot_deg]) || rx <= 1e-12 || ry <= 1e-12 {
            return;
        }
        let (major, ratio) = ellipse_major_ratio(rx, ry, rot_deg.to_radians());
        let c = self.common(parse_usize(args, 0), parse_usize(args, 1), parse_usize(args, 2), parse_usize(args, 3));
        self.push_entity(c, EntityKind::Ellipse(Ellipse { center: Vec3::new(cx, cy, 0.0), major, ratio, start: 0.0, end: TAU }));
    }

    fn handle_ellipse_arc(&mut self, args: &[String]) {
        let (cx, cy, rx, ry) = (parse_f64(args, 4), parse_f64(args, 5), parse_f64(args, 6), parse_f64(args, 7));
        let dir = parse_i32(args, 8);
        let rot_deg = parse_f64(args, 9);
        let sa_deg = parse_f64(args, 10);
        let ea_deg = parse_f64(args, 11);
        if !all_finite(&[cx, cy, rx, ry, rot_deg, sa_deg, ea_deg]) || rx <= 1e-12 || ry <= 1e-12 {
            return;
        }
        if Self::is_composite_part(args) {
            self.pending_curve_parts.push(sample_ellipse_arc_points(
                Vec2::new(cx, cy),
                rx,
                ry,
                rot_deg.to_radians(),
                sa_deg.to_radians(),
                ea_deg.to_radians(),
                dir == 1,
            ));
            return;
        }
        let rot = rot_deg.to_radians();
        let (major, ratio, shift) = if rx >= ry {
            let (s, c) = rot.sin_cos();
            (Vec3::new(rx * c, rx * s, 0.0), (ry / rx).clamp(1e-6, 1.0), 0.0)
        } else {
            let (s, c) = (rot + PI * 0.5).sin_cos();
            (Vec3::new(ry * c, ry * s, 0.0), (rx / ry).clamp(1e-6, 1.0), -PI * 0.5)
        };
        let (start, end) = if dir == 1 {
            (ea_deg.to_radians() + shift, sa_deg.to_radians() + shift)
        } else {
            (sa_deg.to_radians() + shift, ea_deg.to_radians() + shift)
        };
        let c = self.common(parse_usize(args, 0), parse_usize(args, 1), parse_usize(args, 2), parse_usize(args, 3));
        self.push_entity(c, EntityKind::Ellipse(Ellipse { center: Vec3::new(cx, cy, 0.0), major, ratio, start, end }));
    }

    fn handle_polyline(&mut self, args: &[String]) {
        let xs = args.get(5).map(|s| parse_f64_list(s)).unwrap_or_default();
        let ys = args.get(6).map(|s| parse_f64_list(s)).unwrap_or_default();
        let n = xs.len().min(ys.len());
        if n < 2 {
            return;
        }
        let pts: Vec<Vec2> = (0..n).map(|i| Vec2::new(xs[i], ys[i])).filter(|p| p.x.is_finite() && p.y.is_finite()).collect();
        if pts.len() < 2 {
            return;
        }
        if Self::is_composite_part(args) {
            self.pending_curve_parts.push(pts);
            return;
        }
        let c = self.common(parse_usize(args, 0), parse_usize(args, 1), parse_usize(args, 2), parse_usize(args, 3));
        let closed = pts.len() >= 3 && (pts[0] - *pts.last().unwrap()).len() < 1e-6;
        let vertices: Vec<PolyVertex> = if closed {
            pts[..pts.len() - 1].iter().copied().map(PolyVertex::new).collect()
        } else {
            pts.into_iter().map(PolyVertex::new).collect()
        };
        self.push_entity(c, EntityKind::LwPolyline(LwPolyline { vertices, closed, const_width: 0.0, elevation: 0.0, plinegen: false }));
    }

    fn handle_spline(&mut self, args: &[String]) {
        let open_close = parse_i32(args, 4);
        let xs = args.get(6).map(|s| parse_f64_list(s)).unwrap_or_default();
        let ys = args.get(7).map(|s| parse_f64_list(s)).unwrap_or_default();
        let n = xs.len().min(ys.len());
        if n < 2 {
            return;
        }
        let pts: Vec<Vec2> = (0..n).map(|i| Vec2::new(xs[i], ys[i])).filter(|p| p.x.is_finite() && p.y.is_finite()).collect();
        if pts.len() < 2 {
            return;
        }
        if Self::is_composite_part(args) {
            self.pending_curve_parts.push(pts);
            return;
        }
        let c = self.common(parse_usize(args, 0), parse_usize(args, 1), parse_usize(args, 2), parse_usize(args, 3));
        let closed = open_close == 1;
        let vertices = pts.into_iter().map(PolyVertex::new).collect();
        self.push_entity(c, EntityKind::LwPolyline(LwPolyline { vertices, closed, const_width: 0.0, elevation: 0.0, plinegen: false }));
    }

    fn handle_point(&mut self, args: &[String]) {
        let (x, y) = (parse_f64(args, 2), parse_f64(args, 3));
        if !all_finite(&[x, y]) {
            return;
        }
        let c = self.common(parse_usize(args, 0), parse_usize(args, 1), 1, 0);
        self.push_entity(c, EntityKind::Point(Point { p: Vec3::new(x, y, 0.0), angle: 0.0 }));
    }

    fn handle_text(&mut self, args: &[String]) {
        let layer_idx = parse_usize(args, 0);
        let color_idx = parse_usize(args, 1);
        let font_idx = parse_usize(args, 2);
        let value = parse_str(args, 3);
        let (x, y) = (parse_f64(args, 4), parse_f64(args, 5));
        let height = parse_f64(args, 6);
        let width = parse_f64(args, 7);
        let angle_deg = parse_f64(args, 9);
        let slant_deg = parse_f64(args, 10);
        let b_pnt = parse_i32(args, 11);
        if value.is_empty() || !all_finite(&[x, y, height, width, angle_deg, slant_deg]) {
            return;
        }
        let c = self.common(layer_idx, color_idx, 1, 0);
        self.push_sxf_text(c, SxfTextSpec { font_idx, value, pos: Vec2::new(x, y), height, width, angle_deg, slant_deg, b_pnt });
    }

    fn push_sxf_text(&mut self, common: Common, spec: SxfTextSpec) {
        let h = if spec.height > 1e-6 { spec.height } else { DEFAULT_TEXT_HEIGHT };
        let style = self.text_styles.get(&spec.font_idx).cloned().unwrap_or_else(|| "Standard".into());
        let (halign, valign) = sxf_bpnt_to_align(spec.b_pnt);
        let p3 = Vec3::new(spec.pos.x, spec.pos.y, 0.0);
        let align_pt = if matches!(halign, HAlign::Left) && matches!(valign, VAlign::Baseline) { None } else { Some(p3) };
        let char_count = spec.value.chars().count().max(1) as f64;
        let width_factor = if spec.width > 1e-6 && spec.height > 1e-6 {
            let est = spec.width / (spec.height * char_count);
            if est.is_finite() { est.clamp(0.4, 2.0) } else { 1.0 }
        } else {
            1.0
        };
        self.push_entity(
            common,
            EntityKind::Text(Text {
                insert: p3,
                align_pt,
                height: h,
                value: spec.value,
                rotation: spec.angle_deg.to_radians(),
                width_factor,
                oblique: spec.slant_deg.to_radians(),
                style,
                halign,
                valign,
                backwards: false,
                upside_down: false,
            }),
        );
    }

    fn handle_linear_dim(&mut self, args: &[String]) {
        if args.len() < 42 {
            return;
        }
        let c = self.common(parse_usize(args, 0), parse_usize(args, 1), parse_usize(args, 2), parse_usize(args, 3));
        let (sx, sy, ex, ey) = (parse_f64(args, 4), parse_f64(args, 5), parse_f64(args, 6), parse_f64(args, 7));
        if all_finite(&[sx, sy, ex, ey]) {
            self.push_entity(c.clone(), EntityKind::Line(Line { a: Vec3::new(sx, sy, 0.0), b: Vec3::new(ex, ey, 0.0) }));
        }
        // Extension line 1 (args 8..14)
        if parse_i32(args, 8) != 0 {
            let (x1, y1, x2, y2) = (parse_f64(args, 9), parse_f64(args, 10), parse_f64(args, 13), parse_f64(args, 14));
            if all_finite(&[x1, y1, x2, y2]) {
                self.push_entity(c.clone(), EntityKind::Line(Line { a: Vec3::new(x1, y1, 0.0), b: Vec3::new(x2, y2, 0.0) }));
            }
        }
        // Extension line 2 (args 15..21)
        if parse_i32(args, 15) != 0 {
            let (x1, y1, x2, y2) = (parse_f64(args, 16), parse_f64(args, 17), parse_f64(args, 20), parse_f64(args, 21));
            if all_finite(&[x1, y1, x2, y2]) {
                self.push_entity(c.clone(), EntityKind::Line(Line { a: Vec3::new(x1, y1, 0.0), b: Vec3::new(x2, y2, 0.0) }));
            }
        }
        // Text (args 32..43)
        if parse_i32(args, 32) != 0 {
            let font_idx = parse_usize(args, 33);
            let value = parse_str(args, 34);
            let pos = Vec2::new(parse_f64(args, 35), parse_f64(args, 36));
            let height = parse_f64(args, 37);
            let width = parse_f64(args, 38);
            let angle_deg = parse_f64(args, 40);
            let slant_deg = parse_f64(args, 41);
            let b_pnt = parse_i32(args, 42);
            if !value.is_empty() && all_finite(&[pos.x, pos.y, height]) {
                self.push_sxf_text(c, SxfTextSpec { font_idx, value, pos, height, width, angle_deg, slant_deg, b_pnt });
            }
        }
    }

    fn handle_radial_dim(&mut self, args: &[String]) {
        if args.len() < 28 {
            return;
        }
        let c = self.common(parse_usize(args, 0), parse_usize(args, 1), parse_usize(args, 2), parse_usize(args, 3));
        let (sx, sy, ex, ey) = (parse_f64(args, 4), parse_f64(args, 5), parse_f64(args, 6), parse_f64(args, 7));
        if all_finite(&[sx, sy, ex, ey]) {
            self.push_entity(c.clone(), EntityKind::Line(Line { a: Vec3::new(sx, sy, 0.0), b: Vec3::new(ex, ey, 0.0) }));
        }
        let text_base = if args.len() >= 29 { 18 } else { 13 };
        if parse_i32(args, text_base) != 0 {
            let font_idx = parse_usize(args, text_base + 1);
            let value = parse_str(args, text_base + 2);
            let pos = Vec2::new(parse_f64(args, text_base + 3), parse_f64(args, text_base + 4));
            let height = parse_f64(args, text_base + 5);
            let width = parse_f64(args, text_base + 6);
            let angle_deg = parse_f64(args, text_base + 8);
            let slant_deg = parse_f64(args, text_base + 9);
            let b_pnt = parse_i32(args, text_base + 10);
            if !value.is_empty() && all_finite(&[pos.x, pos.y, height]) {
                self.push_sxf_text(c, SxfTextSpec { font_idx, value, pos, height, width, angle_deg, slant_deg, b_pnt });
            }
        }
    }

    fn handle_angular_dim(&mut self, args: &[String]) {
        if args.len() < 43 {
            return;
        }
        let c = self.common(parse_usize(args, 0), parse_usize(args, 1), parse_usize(args, 2), parse_usize(args, 3));
        let (cx, cy, r, sa, ea) = (parse_f64(args, 4), parse_f64(args, 5), parse_f64(args, 6), parse_f64(args, 7), parse_f64(args, 8));
        if all_finite(&[cx, cy, r, sa, ea]) && r > 1e-12 {
            self.push_entity(
                c.clone(),
                EntityKind::Arc(DocArc { center: Vec3::new(cx, cy, 0.0), radius: r, start: sa.to_radians(), end: ea.to_radians() }),
            );
        }
        if parse_i32(args, 9) != 0 {
            let (x1, y1, x2, y2) = (parse_f64(args, 10), parse_f64(args, 11), parse_f64(args, 14), parse_f64(args, 15));
            if all_finite(&[x1, y1, x2, y2]) {
                self.push_entity(c.clone(), EntityKind::Line(Line { a: Vec3::new(x1, y1, 0.0), b: Vec3::new(x2, y2, 0.0) }));
            }
        }
        if parse_i32(args, 16) != 0 {
            let (x1, y1, x2, y2) = (parse_f64(args, 17), parse_f64(args, 18), parse_f64(args, 21), parse_f64(args, 22));
            if all_finite(&[x1, y1, x2, y2]) {
                self.push_entity(c.clone(), EntityKind::Line(Line { a: Vec3::new(x1, y1, 0.0), b: Vec3::new(x2, y2, 0.0) }));
            }
        }
        if parse_i32(args, 33) != 0 {
            let font_idx = parse_usize(args, 34);
            let value = parse_str(args, 35);
            let pos = Vec2::new(parse_f64(args, 36), parse_f64(args, 37));
            let height = parse_f64(args, 38);
            let width = parse_f64(args, 39);
            let angle_deg = parse_f64(args, 41);
            let slant_deg = parse_f64(args, 42);
            let b_pnt = parse_i32(args, 43);
            if !value.is_empty() && all_finite(&[pos.x, pos.y, height]) {
                self.push_sxf_text(c, SxfTextSpec { font_idx, value, pos, height, width, angle_deg, slant_deg, b_pnt });
            }
        }
    }

    fn handle_label(&mut self, args: &[String]) {
        if args.len() < 19 {
            return;
        }
        let c = self.common(parse_usize(args, 0), parse_usize(args, 1), parse_usize(args, 2), parse_usize(args, 3));
        let xs = args.get(5).map(|s| parse_f64_list(s)).unwrap_or_default();
        let ys = args.get(6).map(|s| parse_f64_list(s)).unwrap_or_default();
        let n = xs.len().min(ys.len());
        if n >= 2 {
            let vertices: Vec<PolyVertex> = (0..n)
                .map(|i| Vec2::new(xs[i], ys[i]))
                .filter(|p| p.x.is_finite() && p.y.is_finite())
                .map(PolyVertex::new)
                .collect();
            if vertices.len() >= 2 {
                self.push_entity(c.clone(), EntityKind::LwPolyline(LwPolyline { vertices, closed: false, const_width: 0.0, elevation: 0.0, plinegen: false }));
            }
        }
        if parse_i32(args, 9) != 0 {
            let font_idx = parse_usize(args, 10);
            let value = parse_str(args, 11);
            let pos = Vec2::new(parse_f64(args, 12), parse_f64(args, 13));
            let height = parse_f64(args, 14);
            let width = parse_f64(args, 15);
            let angle_deg = parse_f64(args, 17);
            let slant_deg = parse_f64(args, 18);
            let b_pnt = parse_i32(args, 19);
            if !value.is_empty() && all_finite(&[pos.x, pos.y, height]) {
                self.push_sxf_text(c, SxfTextSpec { font_idx, value, pos, height, width, angle_deg, slant_deg, b_pnt });
            }
        }
    }

    fn handle_composite_curve(&mut self) {
        let mut points = Vec::new();
        for part in self.pending_curve_parts.drain(..) {
            for pt in part {
                if points.last().is_none_or(|prev: &Vec2| (*prev - pt).len() > 1e-6) {
                    points.push(pt);
                }
            }
        }
        self.composite_curves.push(CompositeCurve { points });
    }

    fn handle_fill_colour(&mut self, args: &[String]) {
        let layer_idx = parse_usize(args, 0);
        let color_idx = parse_usize(args, 1);
        let out_id = parse_usize(args, 2);
        let in_ids = args.get(4).map(|s| parse_usize_list(s)).unwrap_or_default();
        let loops = self.collect_hatch_loops(out_id, &in_ids);
        if loops.is_empty() {
            return;
        }
        let c = self.common(layer_idx, color_idx, 1, 0);
        self.push_entity(
            c,
            EntityKind::Hatch(Hatch {
                pattern: "SOLID".into(),
                solid: true,
                loops,
                scale: 1.0,
                angle: 0.0,
                associative: false,
                style: 0,
                elevation: 0.0,
                gradient: None,
                origin: Vec2::ZERO,
                background: None,
                pattern_lines: Vec::new(),
            }),
        );
    }

    fn handle_fill_hatch(&mut self, args: &[String]) {
        let layer_idx = parse_usize(args, 0);
        let pat_vals = args.get(2).map(|s| parse_f64_list(s)).unwrap_or_default();
        let color_idx = pat_vals.first().copied().unwrap_or(1.0) as usize;
        let spacing = pat_vals.get(5).copied().unwrap_or(2.0).max(0.1);
        let angle_deg = pat_vals.get(6).copied().unwrap_or(45.0);
        let out_id = parse_usize(args, 3);
        let in_ids = args.get(5).map(|s| parse_usize_list(s)).unwrap_or_default();
        let loops = self.collect_hatch_loops(out_id, &in_ids);
        if loops.is_empty() {
            return;
        }
        let c = self.common(layer_idx, color_idx, 1, 0);
        self.push_entity(
            c,
            EntityKind::Hatch(Hatch {
                pattern: "ANSI31".into(),
                solid: false,
                loops,
                scale: spacing,
                angle: angle_deg.to_radians(),
                associative: false,
                style: 0,
                elevation: 0.0,
                gradient: None,
                origin: Vec2::ZERO,
                background: None,
                pattern_lines: Vec::new(),
            }),
        );
    }

    fn collect_hatch_loops(&self, out_id: usize, in_ids: &[usize]) -> Vec<HatchLoop> {
        let mut loops = Vec::new();
        if let Some(curve) = out_id.checked_sub(1).and_then(|i| self.composite_curves.get(i))
            && let Some(lp) = polygon_loop(&curve.points, true)
        {
            loops.push(lp);
        }
        for &id in in_ids {
            if let Some(curve) = id.checked_sub(1).and_then(|i| self.composite_curves.get(i))
                && let Some(lp) = polygon_loop(&curve.points, false)
            {
                loops.push(lp);
            }
        }
        loops
    }

    fn handle_sfig_org(&mut self, args: &[String]) {
        let raw_name = parse_str(args, 0);
        let base_name = sanitize_name(&raw_name, "SFIG");
        let name = if self.used_block_names.insert(base_name.clone()) {
            base_name
        } else {
            let mut n = 2usize;
            loop {
                let candidate = format!("{base_name}_{n}");
                if self.used_block_names.insert(candidate.clone()) {
                    break candidate;
                }
                n += 1;
            }
        };
        let mut block = DocBlock::new(&name);
        for (common, kind) in self.pending_entities.drain(..) {
            let handle = self.drawing.new_handle();
            self.drawing.ensure_layer(&common.layer);
            block.entities.push(DocEntity { handle, common, kind });
        }
        self.drawing.blocks.insert(name, StdArc::new(block));
    }

    fn handle_sfig_locate(&mut self, args: &[String]) {
        let layer_idx = parse_usize(args, 0);
        let raw_name = parse_str(args, 1);
        let (x, y, angle_deg, sx, sy) = (parse_f64(args, 2), parse_f64(args, 3), parse_f64(args, 4), parse_f64(args, 5), parse_f64(args, 6));
        if !all_finite(&[x, y, angle_deg, sx, sy]) {
            return;
        }
        let block = sanitize_name(&raw_name, "SFIG");
        let c = self.common(layer_idx, 0, 0, 0);
        let sx = if sx.abs() < 1e-12 { 1.0 } else { sx };
        let sy = if sy.abs() < 1e-12 { 1.0 } else { sy };
        self.push_entity(
            c,
            EntityKind::Insert(Insert {
                block,
                insert: Vec3::new(x, y, 0.0),
                scale: Vec3::new(sx, sy, 1.0),
                rotation: angle_deg.to_radians(),
                ..Insert::default()
            }),
        );
    }

    fn handle_drawing_sheet(&mut self, args: &[String]) {
        let sheet_type = parse_i32(args, 1);
        let orient = parse_i32(args, 2);
        let raw_x = parse_f64(args, 3);
        let raw_y = parse_f64(args, 4);
        let (paper, w, h) = sxf_sheet_dimensions(sheet_type, orient, raw_x, raw_y);
        self.apply_paper_setup(&paper, w, h, orient != 0);
        self.sheet_applied = true;
    }

    fn apply_paper_setup(&mut self, paper: &str, width_mm: f64, height_mm: f64, landscape: bool) {
        let setup = PageSetup {
            paper: paper.to_owned(),
            width_mm,
            height_mm,
            margins_mm: [5.0; 4],
            landscape,
            plot_area: "extents".into(),
            scale_to_fit: true,
            center: true,
            lineweights: true,
            paper_mm: Some(true),
            explicit_model_paper: true,
            ..PageSetup::default()
        };
        self.drawing.model_page = Some(setup);
        if let Some(layout) = self.drawing.layouts.by_name_mut("Layout1") {
            layout.page.paper = paper.to_owned();
            layout.page.width_mm = width_mm;
            layout.page.height_mm = height_mm;
            layout.page.margins_mm = [5.0; 4];
            layout.page.landscape = landscape;
            layout.page.paper_mm = Some(true);
        }
    }
}

/// SXF 16 pre-defined colours (1-based index).
pub(crate) const SXF_PREDEFINED_COLORS: [(&str, Rgb); 16] = [
    ("black", Rgb(0, 0, 0)),
    ("red", Rgb(255, 0, 0)),
    ("green", Rgb(0, 255, 0)),
    ("blue", Rgb(0, 0, 255)),
    ("yellow", Rgb(255, 255, 0)),
    ("magenta", Rgb(255, 0, 255)),
    ("cyan", Rgb(0, 255, 255)),
    ("white", Rgb(255, 255, 255)),
    ("deeppink", Rgb(192, 0, 128)),
    ("brown", Rgb(192, 128, 64)),
    ("orange", Rgb(255, 128, 0)),
    ("lightgreen", Rgb(128, 192, 128)),
    ("lightblue", Rgb(0, 128, 255)),
    ("purple", Rgb(128, 64, 192)),
    ("darkgray", Rgb(128, 128, 128)),
    ("lightgray", Rgb(192, 192, 192)),
];

const SXF_PREDEFINED_LINETYPES: [(&str, &[f64]); 16] = [
    ("continuous", &[]),
    ("dashed", &[4.0, -2.0]),
    ("dashed_spaced", &[4.0, -4.0]),
    ("long_dashed_dotted", &[12.0, -2.0, 1.0, -2.0]),
    ("long_dashed_double_dotted", &[12.0, -2.0, 1.0, -2.0, 1.0, -2.0]),
    ("long_dashed_triple_dotted", &[12.0, -2.0, 1.0, -2.0, 1.0, -2.0, 1.0, -2.0]),
    ("dotted", &[0.5, -1.5]),
    ("chain", &[10.0, -2.0, 2.0, -2.0]),
    ("chain_double_dash", &[10.0, -2.0, 2.0, -2.0, 2.0, -2.0]),
    ("dashed_dotted", &[6.0, -2.0, 1.0, -2.0]),
    ("double_dashed_dotted", &[6.0, -2.0, 6.0, -2.0, 1.0, -2.0]),
    ("dashed_double_dotted", &[6.0, -2.0, 1.0, -2.0, 1.0, -2.0]),
    ("double_dashed_double_dotted", &[6.0, -2.0, 6.0, -2.0, 1.0, -2.0, 1.0, -2.0]),
    ("dashed_triple_dotted", &[6.0, -2.0, 1.0, -2.0, 1.0, -2.0, 1.0, -2.0]),
    ("double_dashed_triple_dotted", &[6.0, -2.0, 6.0, -2.0, 1.0, -2.0, 1.0, -2.0, 1.0, -2.0]),
    ("continuous", &[]),
];

fn build_dxf_pattern(pitches: &[f64]) -> Vec<f64> {
    pitches
        .iter()
        .enumerate()
        .filter(|(_, v)| v.is_finite() && **v > 0.0)
        .map(|(i, v)| if i % 2 == 0 { *v } else { -*v })
        .collect()
}

fn sxf_bpnt_to_align(b_pnt: i32) -> (HAlign, VAlign) {
    match b_pnt {
        1 => (HAlign::Left, VAlign::Bottom),
        2 => (HAlign::Center, VAlign::Bottom),
        3 => (HAlign::Right, VAlign::Bottom),
        4 => (HAlign::Left, VAlign::Middle),
        5 => (HAlign::Center, VAlign::Middle),
        6 => (HAlign::Right, VAlign::Middle),
        7 => (HAlign::Left, VAlign::Top),
        8 => (HAlign::Center, VAlign::Top),
        9 => (HAlign::Right, VAlign::Top),
        _ => (HAlign::Left, VAlign::Baseline),
    }
}

fn sxf_sheet_dimensions(sheet_type: i32, orient: i32, raw_x: f64, raw_y: f64) -> (String, f64, f64) {
    let (base_name, long_mm, short_mm) = match sheet_type {
        0 => ("ISO A0", 1189.0, 841.0),
        1 => ("ISO A1", 841.0, 594.0),
        2 => ("ISO A2", 594.0, 420.0),
        3 => ("ISO A3", 420.0, 297.0),
        4 => ("ISO A4", 297.0, 210.0),
        _ if raw_x.is_finite() && raw_y.is_finite() && raw_x > 10.0 && raw_y > 10.0 => {
            return (format!("Custom ({raw_x:.0} x {raw_y:.0} MM)"), raw_x, raw_y);
        }
        _ => ("ISO A3", 420.0, 297.0),
    };
    let (w, h) = if orient == 0 { (short_mm, long_mm) } else { (long_mm, short_mm) };
    (format!("{base_name} ({w:.2} x {h:.2} MM)"), w, h)
}

fn ellipse_major_ratio(rx: f64, ry: f64, rot: f64) -> (Vec3, f64) {
    if rx >= ry {
        let (s, c) = rot.sin_cos();
        (Vec3::new(rx * c, rx * s, 0.0), (ry / rx).clamp(1e-6, 1.0))
    } else {
        let (s, c) = (rot + PI * 0.5).sin_cos();
        (Vec3::new(ry * c, ry * s, 0.0), (rx / ry).clamp(1e-6, 1.0))
    }
}

fn sample_arc_points(center: Vec2, radius: f64, start: f64, end: f64, cw: bool) -> Vec<Vec2> {
    let mut span = if cw { start - end } else { end - start };
    while span <= 0.0 {
        span += TAU;
    }
    let steps = ((span / TAU * 64.0).ceil() as usize).clamp(4, 96);
    let sign = if cw { -1.0 } else { 1.0 };
    (0..=steps)
        .map(|i| {
            let a = start + sign * span * (i as f64 / steps as f64);
            Vec2::new(center.x + radius * a.cos(), center.y + radius * a.sin())
        })
        .collect()
}

fn sample_ellipse_arc_points(center: Vec2, rx: f64, ry: f64, rot: f64, start: f64, end: f64, cw: bool) -> Vec<Vec2> {
    let mut span = if cw { start - end } else { end - start };
    while span <= 0.0 {
        span += TAU;
    }
    let steps = ((span / TAU * 64.0).ceil() as usize).clamp(4, 96);
    let sign = if cw { -1.0 } else { 1.0 };
    let (sr, cr) = rot.sin_cos();
    (0..=steps)
        .map(|i| {
            let a = start + sign * span * (i as f64 / steps as f64);
            let lx = rx * a.cos();
            let ly = ry * a.sin();
            Vec2::new(center.x + lx * cr - ly * sr, center.y + lx * sr + ly * cr)
        })
        .collect()
}

fn polygon_loop(points: &[Vec2], outer: bool) -> Option<HatchLoop> {
    let vertices: Vec<PolyVertex> = points.iter().copied().filter(|p| p.x.is_finite() && p.y.is_finite()).map(PolyVertex::new).collect();
    if vertices.len() < 3 {
        return None;
    }
    Some(HatchLoop { vertices, outer, boundary_flags: None, sources: Vec::new() })
}

fn sanitize_name(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw.trim().chars().filter(|c| !c.is_control()).collect();
    if cleaned.is_empty() { fallback.to_owned() } else { cleaned }
}

fn map_sxf_font(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("mincho") || raw.contains("明朝") {
        "msmincho.ttc".into()
    } else if lower.contains("meiryo") || raw.contains("メイリオ") {
        "meiryo.ttc".into()
    } else {
        "msgothic.ttc".into()
    }
}
