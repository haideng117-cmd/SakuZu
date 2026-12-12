//! Drawing → SFC (SXF Level 2 feature_mode, `.sfc`) exporter.
//!
//! Exports model-space geometry, blocks (`sfig_org_feature` / `sfig_locate_feature`), fills,
//! text (with full 9-point `b_pnt` alignment), layers, colours, linetypes, lineweights and
//! sheet dimensions into Shift-JIS SCADEC Level 2 `.sfc` bytes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::f64::consts::TAU;
use std::fmt::Write as _;

use cadcraft_color::{Color, Rgb};
use cadcraft_doc::{
    Arc as DocArc, Drawing, Ellipse, Entity as DocEntity, EntityKind, HAlign, Hatch, Insert, Lineweight, LwPolyline, MText, Polyline3d, Prim, Solid,
    Space, Text, VAlign,
};
use cadcraft_geom::{Bounds2, Segment, Spline, Vec2};
use encoding_rs::SHIFT_JIS;

use crate::sfc_read::SXF_PREDEFINED_COLORS;
use crate::Result;

const MAX_BLOCK_DEPTH: usize = 32;

/// Export `d` to SXF Level 2 `.sfc` bytes (Shift-JIS), returning any conversion notes.
pub fn write_noted(d: &Drawing) -> Result<(Vec<u8>, Vec<String>)> {
    let mut writer = SfcWriter::new(d);
    writer.collect_layers();
    writer.export_model();
    let text = writer.render_sfc();
    let bytes = encode_shift_jis(&text);
    let notes = writer.build_notes();
    Ok((bytes, notes))
}

#[derive(Default)]
struct WriteStats {
    dropped: BTreeMap<String, usize>,
    paper_entities_skipped: usize,
    blocks_truncated: usize,
}

struct SfcWriter<'a> {
    drawing: &'a Drawing,
    layer_ids: HashMap<String, usize>,
    layers_ordered: Vec<(String, bool)>,
    user_colors: Vec<Rgb>,
    user_color_map: HashMap<Rgb, usize>,
    widths_mm: Vec<f64>,
    width_map: HashMap<u32, usize>,
    fonts: Vec<String>,
    font_map: HashMap<String, usize>,
    next_id: usize,
    next_curve_id: usize,
    body_blocks: Vec<String>,
    emitted_blocks: HashSet<String>,
    active_blocks: HashSet<String>,
    stats: WriteStats,
}

impl<'a> SfcWriter<'a> {
    fn new(drawing: &'a Drawing) -> Self {
        let mut w = SfcWriter {
            drawing,
            layer_ids: HashMap::new(),
            layers_ordered: Vec::new(),
            user_colors: Vec::new(),
            user_color_map: HashMap::new(),
            widths_mm: Vec::new(),
            width_map: HashMap::new(),
            fonts: Vec::new(),
            font_map: HashMap::new(),
            next_id: 10,
            next_curve_id: 1,
            body_blocks: Vec::new(),
            emitted_blocks: HashSet::new(),
            active_blocks: HashSet::new(),
            stats: WriteStats::default(),
        };
        w.intern_width(0.13);
        w.intern_font("ＭＳ ゴシック");
        w
    }

    fn alloc_id(&mut self) -> usize {
        let id = self.next_id;
        self.next_id += 10;
        id
    }

    fn collect_layers(&mut self) {
        for layer in &self.drawing.layers {
            let key = layer.name.to_ascii_lowercase();
            if self.layer_ids.contains_key(&key) {
                continue;
            }
            let idx = self.layers_ordered.len() + 1;
            self.layer_ids.insert(key, idx);
            self.layers_ordered.push((layer.name.clone(), layer.visible()));
        }
        if self.layers_ordered.is_empty() {
            self.layer_ids.insert("0".into(), 1);
            self.layers_ordered.push(("0".into(), true));
        }
        self.stats.paper_entities_skipped = self.drawing.layouts.iter().map(|l| l.entities.len()).sum();
    }

    fn layer_id(&mut self, name: &str) -> usize {
        let key = name.to_ascii_lowercase();
        if let Some(&id) = self.layer_ids.get(&key) {
            return id;
        }
        let id = self.layers_ordered.len() + 1;
        self.layer_ids.insert(key, id);
        self.layers_ordered.push((name.to_owned(), true));
        id
    }

    fn intern_color(&mut self, color: Color, layer_name: &str) -> usize {
        let resolved = match color {
            Color::ByLayer => self.drawing.layer(layer_name).map(|l| l.color).unwrap_or(Color::Index(7)),
            other => other,
        };
        let rgb = match resolved {
            Color::True(rgb) => rgb,
            Color::Index(7) => return 1, // black
            Color::Index(aci) => cadcraft_color::aci_rgb(aci),
            Color::ByLayer | Color::ByBlock => return 1,
        };
        if let Some((idx, _)) = SXF_PREDEFINED_COLORS.iter().enumerate().find(|(_, (_, c))| *c == rgb) {
            return idx + 1;
        }
        if let Some(&id) = self.user_color_map.get(&rgb) {
            return id;
        }
        let id = 17 + self.user_colors.len();
        self.user_colors.push(rgb);
        self.user_color_map.insert(rgb, id);
        id
    }

    fn linetype_id(&self, linetype: &str, layer_name: &str) -> usize {
        let resolved = if linetype.eq_ignore_ascii_case("BYLAYER") || linetype.eq_ignore_ascii_case("BYBLOCK") {
            self.drawing.layer(layer_name).map(|l| l.linetype.as_str()).unwrap_or("Continuous")
        } else {
            linetype
        };
        let low = resolved.to_ascii_lowercase();
        if low == "continuous" || low.is_empty() {
            1
        } else if low.contains("dashdot") || low.contains("center") || low.contains("chain") {
            8
        } else if low.contains("phantom") || low.contains("divide") || low.contains("double") {
            9
        } else if low.contains("dot") {
            7
        } else if low.contains("dash") || low.contains("hidden") {
            2
        } else {
            1
        }
    }

    fn intern_width(&mut self, mm: f64) -> usize {
        let clamped = mm.clamp(0.05, 2.11);
        let key = (clamped * 100.0).round() as u32;
        if let Some(&id) = self.width_map.get(&key) {
            return id;
        }
        let id = self.widths_mm.len() + 1;
        self.widths_mm.push(f64::from(key) / 100.0);
        self.width_map.insert(key, id);
        id
    }

    fn lineweight_id(&mut self, lw: Lineweight, layer_name: &str) -> usize {
        let resolved = match lw {
            Lineweight::ByLayer => self.drawing.layer(layer_name).map(|l| l.lineweight).unwrap_or(Lineweight::Default),
            other => other,
        };
        let mm = match resolved {
            Lineweight::Mm100(h) if h > 0 => f64::from(h) / 100.0,
            _ => 0.13,
        };
        self.intern_width(mm)
    }

    fn intern_font(&mut self, name: &str) -> usize {
        let trimmed = name.trim();
        let display = if trimmed.is_empty() { "ＭＳ ゴシック" } else { trimmed };
        let key = display.to_ascii_lowercase();
        if let Some(&id) = self.font_map.get(&key) {
            return id;
        }
        let id = self.fonts.len() + 1;
        self.fonts.push(display.to_owned());
        self.font_map.insert(key, id);
        id
    }

    fn style_font_id(&mut self, style_name: &str) -> usize {
        let font = self
            .drawing
            .text_style(style_name)
            .map(|s| map_cad_font_to_sxf(&s.font))
            .unwrap_or("ＭＳ ゴシック");
        self.intern_font(font)
    }

    fn export_model(&mut self) {
        let mut model_buf = Vec::new();
        for ent in self.drawing.model.iter() {
            if let EntityKind::Insert(ins) = &ent.kind {
                self.ensure_block_emitted(&ins.block, 0);
            }
        }
        for ent in self.drawing.model.iter() {
            self.export_entity(ent, &mut model_buf, 0);
        }
        self.body_blocks.extend(model_buf);
    }

    fn ensure_block_emitted(&mut self, name: &str, depth: usize) {
        let key = name.to_ascii_lowercase();
        if self.emitted_blocks.contains(&key) {
            return;
        }
        if depth >= MAX_BLOCK_DEPTH || !self.active_blocks.insert(key.clone()) {
            self.stats.blocks_truncated += 1;
            return;
        }
        let Some(block) = self.drawing.block(name) else {
            self.active_blocks.remove(&key);
            return;
        };
        let block_entities: Vec<&DocEntity> = block.entities.iter().map(|e| e.as_ref()).collect();
        for ent in &block_entities {
            if let EntityKind::Insert(ins) = &ent.kind {
                self.ensure_block_emitted(&ins.block, depth + 1);
            }
        }
        let mut blk_buf = Vec::new();
        for ent in &block_entities {
            self.export_entity(ent, &mut blk_buf, depth + 1);
        }
        self.body_blocks.extend(blk_buf);
        let sfig_name = sxf_quote(&block.name);
        self.body_blocks.push(format!("sfig_org_feature({sfig_name},'1')"));
        self.active_blocks.remove(&key);
        self.emitted_blocks.insert(key);
    }

    fn export_entity(&mut self, ent: &DocEntity, out: &mut Vec<String>, depth: usize) {
        let layer = self.layer_id(&ent.common.layer);
        let color = self.intern_color(ent.common.color, &ent.common.layer);
        let lt = self.linetype_id(&ent.common.linetype, &ent.common.layer);
        let width = self.lineweight_id(ent.common.lineweight, &ent.common.layer);

        match &ent.kind {
            EntityKind::Line(l) => {
                if all_finite(&[l.a.x, l.a.y, l.b.x, l.b.y]) {
                    out.push(format!(
                        "line_feature('{layer}','{color}','{lt}','{width}','{:.6}','{:.6}','{:.6}','{:.6}')",
                        l.a.x, l.a.y, l.b.x, l.b.y
                    ));
                }
            }
            EntityKind::Circle(c) => {
                if all_finite(&[c.center.x, c.center.y, c.radius]) && c.radius > 1e-9 {
                    out.push(format!(
                        "circle_feature('{layer}','{color}','{lt}','{width}','{:.6}','{:.6}','{:.6}')",
                        c.center.x, c.center.y, c.radius
                    ));
                }
            }
            EntityKind::Arc(a) => self.push_arc(out, layer, color, lt, width, a),
            EntityKind::Ellipse(e) => self.push_ellipse(out, layer, color, lt, width, e),
            EntityKind::LwPolyline(p) => self.push_lwpolyline(out, layer, color, lt, width, p),
            EntityKind::Polyline3d(p) => self.push_polyline3d(out, layer, color, lt, width, p),
            EntityKind::Spline(s) => self.push_spline(out, layer, color, lt, width, s),
            EntityKind::Point(p) => {
                if all_finite(&[p.p.x, p.p.y]) {
                    out.push(format!(
                        "point_marker_feature('{layer}','{color}','{:.6}','{:.6}','3','0.000000','1.000000')",
                        p.p.x, p.p.y
                    ));
                }
            }
            EntityKind::Text(t) => self.push_text(out, layer, color, t),
            EntityKind::MText(mt) => self.push_mtext(out, layer, color, mt),
            EntityKind::Solid(s) => self.push_solid(out, layer, color, s),
            EntityKind::Hatch(h) => self.push_hatch(out, layer, color, h),
            EntityKind::Insert(ins) => self.push_insert(out, layer, ins, depth),
            EntityKind::Dimension(_) | EntityKind::Leader(_) | EntityKind::MLeader(_) | EntityKind::Table(_) => {
                self.push_exploded_prims(out, layer, color, lt, width, ent);
            }
            other => {
                *self.stats.dropped.entry(entity_kind_label(other).to_owned()).or_insert(0) += 1;
            }
        }
    }

    fn push_arc(&self, out: &mut Vec<String>, layer: usize, color: usize, lt: usize, width: usize, a: &DocArc) {
        if !all_finite(&[a.center.x, a.center.y, a.radius, a.start, a.end]) || a.radius <= 1e-9 {
            return;
        }
        let sa = normalize_deg(a.start.to_degrees());
        let ea = normalize_deg(a.end.to_degrees());
        out.push(format!(
            "arc_feature('{layer}','{color}','{lt}','{width}','{:.6}','{:.6}','{:.6}','0','{sa:.6}','{ea:.6}')",
            a.center.x, a.center.y, a.radius
        ));
    }

    fn push_ellipse(&self, out: &mut Vec<String>, layer: usize, color: usize, lt: usize, width: usize, e: &Ellipse) {
        let rx = e.major.x.hypot(e.major.y);
        let ry = rx * e.ratio.abs();
        let rot = normalize_deg(e.major.y.atan2(e.major.x).to_degrees());
        if !all_finite(&[e.center.x, e.center.y, rx, ry, rot, e.start, e.end]) || rx <= 1e-9 || ry <= 1e-9 {
            return;
        }
        let full = (e.end - e.start).abs() >= TAU - 1e-4;
        if full {
            out.push(format!(
                "ellipse_feature('{layer}','{color}','{lt}','{width}','{:.6}','{:.6}','{rx:.6}','{ry:.6}','{rot:.6}')",
                e.center.x, e.center.y
            ));
        } else {
            let sa = normalize_deg(e.start.to_degrees());
            let ea = normalize_deg(e.end.to_degrees());
            out.push(format!(
                "ellipse_arc_feature('{layer}','{color}','{lt}','{width}','{:.6}','{:.6}','{rx:.6}','{ry:.6}','0','{rot:.6}','{sa:.6}','{ea:.6}')",
                e.center.x, e.center.y
            ));
        }
    }

    fn push_lwpolyline(&self, out: &mut Vec<String>, layer: usize, color: usize, lt: usize, width: usize, p: &LwPolyline) {
        if p.vertices.len() < 2 {
            return;
        }
        let has_bulge = p.vertices.iter().any(|v| v.bulge.abs() > 1e-6);
        if !has_bulge {
            let mut pts: Vec<Vec2> = p.vertices.iter().map(|v| v.p).collect();
            if p.closed && pts.len() >= 2 {
                pts.push(pts[0]);
            }
            push_polyline_points(out, layer, color, lt, width, &pts);
            return;
        }
        let geom_pl = cadcraft_geom::Polyline { vertices: p.vertices.clone(), closed: p.closed };
        for seg in geom_pl.segments() {
            self.push_segment(out, layer, color, lt, width, &seg);
        }
    }

    fn push_segment(&self, out: &mut Vec<String>, layer: usize, color: usize, lt: usize, width: usize, seg: &Segment) {
        match seg {
            Segment::Line(l) => {
                if all_finite(&[l.a.x, l.a.y, l.b.x, l.b.y]) {
                    out.push(format!(
                        "line_feature('{layer}','{color}','{lt}','{width}','{:.6}','{:.6}','{:.6}','{:.6}')",
                        l.a.x, l.a.y, l.b.x, l.b.y
                    ));
                }
            }
            Segment::Arc { arc, ccw } => {
                let (sa, ea) = if *ccw {
                    (normalize_deg(arc.start.to_degrees()), normalize_deg(arc.end.to_degrees()))
                } else {
                    (normalize_deg(arc.end.to_degrees()), normalize_deg(arc.start.to_degrees()))
                };
                if all_finite(&[arc.center.x, arc.center.y, arc.radius, sa, ea]) && arc.radius > 1e-9 {
                    out.push(format!(
                        "arc_feature('{layer}','{color}','{lt}','{width}','{:.6}','{:.6}','{:.6}','0','{sa:.6}','{ea:.6}')",
                        arc.center.x, arc.center.y, arc.radius
                    ));
                }
            }
        }
    }

    fn push_polyline3d(&self, out: &mut Vec<String>, layer: usize, color: usize, lt: usize, width: usize, p: &Polyline3d) {
        if p.points.len() < 2 {
            return;
        }
        let mut pts: Vec<Vec2> = p.points.iter().map(|v| Vec2::new(v.x, v.y)).collect();
        if p.closed {
            pts.push(pts[0]);
        }
        push_polyline_points(out, layer, color, lt, width, &pts);
    }

    fn push_spline(&self, out: &mut Vec<String>, layer: usize, color: usize, lt: usize, width: usize, s: &Spline) {
        let b = s.bounds();
        let span = b.width().max(b.height());
        let tol = if span.is_finite() && span > 0.0 { (span * 0.002).clamp(0.05, 5.0) } else { 0.25 };
        let pts = s.tessellate(tol);
        if pts.len() < 2 {
            return;
        }
        let xs = format_f64_list(pts.iter().map(|p| p.x));
        let ys = format_f64_list(pts.iter().map(|p| p.y));
        out.push(format!(
            "spline_feature('{layer}','{color}','{lt}','{width}','0','{}','({xs})','({ys})')",
            pts.len()
        ));
    }

    fn push_text(&mut self, out: &mut Vec<String>, layer: usize, color: usize, t: &Text) {
        let content = sanitize_text(&t.value);
        if content.is_empty() || !all_finite(&[t.insert.x, t.insert.y, t.height, t.rotation, t.width_factor]) {
            return;
        }
        let pos = t.align_pt.unwrap_or(t.insert);
        let h = if t.height > 1e-6 { t.height } else { 2.5 };
        let wf = if t.width_factor.is_finite() && t.width_factor > 0.05 { t.width_factor } else { 1.0 };
        let w = h * wf * (content.chars().count().max(1) as f64);
        let angle = normalize_deg(t.rotation.to_degrees());
        let slant = t.oblique.to_degrees();
        let b_pnt = align_to_sxf_bpnt(t.halign, t.valign);
        let font = self.style_font_id(&t.style);
        let q = sxf_quote(&content);
        out.push(format!(
            "text_string_feature('{layer}','{color}','{font}',{q},'{:.6}','{:.6}','{h:.6}','{w:.6}','0.000000','{angle:.6}','{slant:.6}','{b_pnt}','1')",
            pos.x, pos.y
        ));
    }

    fn push_mtext(&mut self, out: &mut Vec<String>, layer: usize, color: usize, mt: &MText) {
        let raw = cadcraft_fonts::plain_mtext(&mt.contents);
        let lines: Vec<String> = raw.lines().map(sanitize_text).filter(|l| !l.is_empty()).collect();
        if lines.is_empty() || !all_finite(&[mt.insert.x, mt.insert.y, mt.height, mt.rotation]) {
            return;
        }
        let h = if mt.height > 1e-6 { mt.height } else { 2.5 };
        let step = h * (if mt.line_spacing.is_finite() && mt.line_spacing > 0.5 { mt.line_spacing } else { 1.0 }) * 1.5;
        let angle = normalize_deg(mt.rotation.to_degrees());
        let (sin_a, cos_a) = mt.rotation.sin_cos();
        let attach = mt.attach.clamp(1, 9);
        let h_col = (attach - 1) % 3; // 0=Left, 1=Center, 2=Right
        let b_pnt = match h_col {
            1 => 8, // TopCenter
            2 => 9, // TopRight
            _ => 7, // TopLeft
        };
        let font = self.style_font_id(&mt.style);
        for (idx, line) in lines.iter().enumerate() {
            let dy = -(idx as f64) * step;
            let px = mt.insert.x - dy * sin_a;
            let py = mt.insert.y + dy * cos_a;
            let w = h * (line.chars().count().max(1) as f64);
            let q = sxf_quote(line);
            out.push(format!(
                "text_string_feature('{layer}','{color}','{font}',{q},'{px:.6}','{py:.6}','{h:.6}','{w:.6}','0.000000','{angle:.6}','0.000000','{b_pnt}','1')"
            ));
        }
    }

    fn push_solid(&mut self, out: &mut Vec<String>, layer: usize, color: usize, s: &Solid) {
        // Solid::corners is in DXF Z order (0, 1, 3, 2).
        let pts = [
            Vec2::new(s.corners[0].x, s.corners[0].y),
            Vec2::new(s.corners[1].x, s.corners[1].y),
            Vec2::new(s.corners[3].x, s.corners[3].y),
            Vec2::new(s.corners[2].x, s.corners[2].y),
            Vec2::new(s.corners[0].x, s.corners[0].y),
        ];
        if pts.iter().any(|p| !p.x.is_finite() || !p.y.is_finite()) {
            return;
        }
        let cid = self.emit_composite_curve(out, color, &pts);
        out.push(format!("fill_area_style_colour_feature('{layer}','{color}','{cid}','0','()')"));
    }

    fn push_hatch(&mut self, out: &mut Vec<String>, layer: usize, color: usize, h: &Hatch) {
        let mut outer_id = None;
        let mut inner_ids = Vec::new();
        for lp in &h.loops {
            if lp.vertices.len() < 3 {
                continue;
            }
            let mut pts: Vec<Vec2> = lp.vertices.iter().map(|v| v.p).collect();
            pts.push(pts[0]);
            let cid = self.emit_composite_curve(out, color, &pts);
            if outer_id.is_none() && lp.outer {
                outer_id = Some(cid);
            } else {
                inner_ids.push(cid);
            }
        }
        let Some(oid) = outer_id.or_else(|| inner_ids.first().copied()) else {
            return;
        };
        let in_list = inner_ids.iter().map(|id| id.to_string()).collect::<Vec<_>>().join(",");
        if h.solid {
            out.push(format!("fill_area_style_colour_feature('{layer}','{color}','{oid}','{}','({in_list})')", inner_ids.len()));
        } else {
            let spacing = if h.scale.is_finite() && h.scale > 0.1 { h.scale } else { 2.0 };
            let angle = normalize_deg(h.angle.to_degrees());
            out.push(format!(
                "fill_area_style_hatching_feature('{layer}','1','({color},1,1,0.000000,0.000000,{spacing:.6},{angle:.6})','{oid}','{}','({in_list})')",
                inner_ids.len()
            ));
        }
    }

    fn emit_composite_curve(&mut self, out: &mut Vec<String>, color: usize, pts: &[Vec2]) -> usize {
        push_polyline_points(out, 0, 0, 0, 0, pts);
        out.push(format!("composite_curve_org_feature('{color}','1','1','0')"));
        let id = self.next_curve_id;
        self.next_curve_id += 1;
        id
    }

    fn push_insert(&mut self, out: &mut Vec<String>, layer: usize, ins: &Insert, depth: usize) {
        if !all_finite(&[ins.insert.x, ins.insert.y, ins.rotation, ins.scale.x, ins.scale.y]) {
            return;
        }
        if depth == 0 {
            self.ensure_block_emitted(&ins.block, 0);
        }
        let q = sxf_quote(&ins.block);
        let angle = normalize_deg(ins.rotation.to_degrees());
        out.push(format!(
            "sfig_locate_feature('{layer}',{q},'{:.6}','{:.6}','{angle:.6}','{:.6}','{:.6}')",
            ins.insert.x, ins.insert.y, ins.scale.x, ins.scale.y
        ));
    }

    fn push_exploded_prims(&mut self, out: &mut Vec<String>, layer: usize, color: usize, lt: usize, width: usize, ent: &DocEntity) {
        for prim in ent.kind.prims() {
            match prim {
                Prim::Seg(seg) => self.push_segment(out, layer, color, lt, width, &seg),
                Prim::Circle(c) => {
                    if all_finite(&[c.center.x, c.center.y, c.radius]) && c.radius > 1e-9 {
                        out.push(format!(
                            "circle_feature('{layer}','{color}','{lt}','{width}','{:.6}','{:.6}','{:.6}')",
                            c.center.x, c.center.y, c.radius
                        ));
                    }
                }
                Prim::Ellipse(e) => {
                    let doc_e = Ellipse {
                        center: cadcraft_geom::Vec3::new(e.center.x, e.center.y, 0.0),
                        major: cadcraft_geom::Vec3::new(e.major.x, e.major.y, 0.0),
                        ratio: e.ratio,
                        start: e.start,
                        end: e.end,
                    };
                    self.push_ellipse(out, layer, color, lt, width, &doc_e);
                }
                Prim::Spline(sp) => self.push_spline(out, layer, color, lt, width, &sp),
                Prim::Point(p) => {
                    if all_finite(&[p.x, p.y]) {
                        out.push(format!(
                            "point_marker_feature('{layer}','{color}','{:.6}','{:.6}','3','0.000000','1.000000')",
                            p.x, p.y
                        ));
                    }
                }
                Prim::Fill(pts) if pts.len() >= 3 => {
                    let mut closed = pts;
                    closed.push(closed[0]);
                    let cid = self.emit_composite_curve(out, color, &closed);
                    out.push(format!("fill_area_style_colour_feature('{layer}','{color}','{cid}','0','()')"));
                }
                Prim::Fill(_) | Prim::Infinite { .. } => {}
            }
        }
    }

    fn render_sfc(&mut self) -> String {
        let mut s = String::with_capacity(self.body_blocks.len() * 96 + 2048);
        s.push_str("ISO-10303-21;\r\n");
        s.push_str("HEADER;\r\n");
        s.push_str("FILE_DESCRIPTION(('SCADEC level2 feature_mode'),\r\n        '2;1');\r\n");
        s.push_str("FILE_NAME('SakuZu_export.sfc',\r\n        '2026-12-12T00:00:00',\r\n        (''),\r\n        (''),\r\n        'SCADEC_API_Ver3.30$$2.0',\r\n        'SakuZu',\r\n        '');\r\n");
        s.push_str("FILE_SCHEMA(('ASSOCIATIVE_DRAUGHTING'));\r\n");
        s.push_str("ENDSEC;\r\n");
        s.push_str("DATA;\r\n\r\n");

        // 1. Pre-defined colours (1..=16) and user colours (17..)
        for (name, _) in SXF_PREDEFINED_COLORS {
            let id = self.alloc_id();
            let q = sxf_quote(name);
            let _ = write!(s, "/*SXF\r\n#{id} = pre_defined_colour_feature({q})\r\nSXF*/\r\n\r\n");
        }
        let user_colors = self.user_colors.clone();
        for rgb in user_colors {
            let id = self.alloc_id();
            let _ = write!(s, "/*SXF\r\n#{id} = user_defined_colour_feature('{}','{}','{}')\r\nSXF*/\r\n\r\n", rgb.0, rgb.1, rgb.2);
        }

        // 2. Pre-defined linetypes
        for name in ["continuous", "dashed", "dashed_spaced", "long_dashed_dotted", "long_dashed_double_dotted", "long_dashed_triple_dotted", "dotted", "chain", "chain_double_dash"] {
            let id = self.alloc_id();
            let q = sxf_quote(name);
            let _ = write!(s, "/*SXF\r\n#{id} = pre_defined_font_feature({q})\r\nSXF*/\r\n\r\n");
        }

        // 3. Widths
        let widths = self.widths_mm.clone();
        for w in widths {
            let id = self.alloc_id();
            let _ = write!(s, "/*SXF\r\n#{id} = width_feature('{w:.6}')\r\nSXF*/\r\n\r\n");
        }

        // 4. Text fonts
        let fonts = self.fonts.clone();
        for f in fonts {
            let id = self.alloc_id();
            let q = sxf_quote(&f);
            let _ = write!(s, "/*SXF\r\n#{id} = text_font_feature({q})\r\nSXF*/\r\n\r\n");
        }

        // 5. Blocks & Model entities
        let blocks = std::mem::take(&mut self.body_blocks);
        for body in blocks {
            let id = self.alloc_id();
            let _ = write!(s, "/*SXF\r\n#{id} = {body}\r\nSXF*/\r\n\r\n");
        }

        // 6. Drawing sheet
        let (sheet_type, orient, w_mm, h_mm) = self.choose_sheet();
        let sid = self.alloc_id();
        let _ = write!(s, "/*SXF\r\n#{sid} = drawing_sheet_feature(\\'Sheet1\\','{sheet_type}','{orient}','{w_mm:.0}','{h_mm:.0}')\r\nSXF*/\r\n\r\n");

        // 7. Layers
        let layers = self.layers_ordered.clone();
        for (name, visible) in layers {
            let id = self.alloc_id();
            let q = sxf_quote(&name);
            let flag = if visible { 1 } else { 0 };
            let _ = write!(s, "/*SXF\r\n#{id} = layer_feature({q},'{flag}')\r\nSXF*/\r\n\r\n");
        }

        s.push_str("ENDSEC;\r\nEND-ISO-10303-21;\r\n");
        s
    }

    fn choose_sheet(&self) -> (i32, i32, f64, f64) {
        if let Some(page) = &self.drawing.model_page {
            let (w, h) = (page.width_mm, page.height_mm);
            let orient = if w >= h { 1 } else { 0 };
            let (long, short) = if w >= h { (w, h) } else { (h, w) };
            let st = match_sheet_type(long, short);
            return (st, orient, w, h);
        }
        let bounds: Bounds2 = self.drawing.extents(&Space::Model);
        let (w, h) = if bounds.is_empty() { (420.0, 297.0) } else { (bounds.width().max(297.0), bounds.height().max(210.0)) };
        let orient = if w >= h { 1 } else { 0 };
        let (long, short) = if w >= h { (w, h) } else { (h, w) };
        let st = match_sheet_type(long, short);
        (st, orient, w, h)
    }

    fn build_notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if self.stats.paper_entities_skipped > 0 {
            notes.push(format!("SFC export: skipped {} paper-space entity(s) (model space only).", self.stats.paper_entities_skipped));
        }
        if self.stats.blocks_truncated > 0 {
            notes.push(format!("SFC export: truncated {} recursive/deep block reference(s).", self.stats.blocks_truncated));
        }
        for (kind, count) in &self.stats.dropped {
            notes.push(format!("SFC export: skipped {count} unsupported {kind} entity(s)."));
        }
        notes
    }
}

fn push_polyline_points(out: &mut Vec<String>, layer: usize, color: usize, lt: usize, width: usize, pts: &[Vec2]) {
    if pts.len() < 2 {
        return;
    }
    let xs = format_f64_list(pts.iter().map(|p| p.x));
    let ys = format_f64_list(pts.iter().map(|p| p.y));
    out.push(format!(
        "polyline_feature('{layer}','{color}','{lt}','{width}','{}','({xs})','({ys})')",
        pts.len()
    ));
}

fn format_f64_list(iter: impl Iterator<Item = f64>) -> String {
    iter.map(|v| format!("{v:.6}")).collect::<Vec<_>>().join(",")
}

fn align_to_sxf_bpnt(h: HAlign, v: VAlign) -> i32 {
    let col = match h {
        HAlign::Center | HAlign::Middle => 1,
        HAlign::Right => 2,
        HAlign::Left | HAlign::Aligned | HAlign::Fit => 0,
    };
    let row = match v {
        VAlign::Middle => 1,
        VAlign::Top => 2,
        VAlign::Baseline | VAlign::Bottom => 0,
    };
    row * 3 + col + 1
}

fn match_sheet_type(long: f64, short: f64) -> i32 {
    if (long - 1189.0).abs() < 20.0 && (short - 841.0).abs() < 20.0 {
        0
    } else if (long - 841.0).abs() < 20.0 && (short - 594.0).abs() < 20.0 {
        1
    } else if (long - 594.0).abs() < 20.0 && (short - 420.0).abs() < 20.0 {
        2
    } else if (long - 420.0).abs() < 20.0 && (short - 297.0).abs() < 20.0 {
        3
    } else if (long - 297.0).abs() < 20.0 && (short - 210.0).abs() < 20.0 {
        4
    } else {
        9
    }
}

fn normalize_deg(deg: f64) -> f64 {
    let mut d = deg % 360.0;
    if d < 0.0 {
        d += 360.0;
    }
    d
}

fn all_finite(vals: &[f64]) -> bool {
    vals.iter().all(|v| v.is_finite())
}

fn sanitize_text(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

fn sxf_quote(s: &str) -> String {
    let escaped = s.replace('\'', "''");
    format!("\\'{escaped}\\'")
}

fn map_cad_font_to_sxf(font: &str) -> &'static str {
    let low = font.to_ascii_lowercase();
    if low.contains("mincho") {
        "ＭＳ 明朝"
    } else if low.contains("meiryo") {
        "メイリオ"
    } else {
        "ＭＳ ゴシック"
    }
}

fn entity_kind_label(kind: &EntityKind) -> &'static str {
    match kind {
        EntityKind::Image(_) => "Image",
        EntityKind::XLine(_) => "XLine",
        EntityKind::Ray(_) => "Ray",
        _ => "Other",
    }
}

/// Encode UTF-8 string into Shift-JIS (CP932), escaping unmappable characters via `\X2\XXXX\X0\`.
fn encode_shift_jis(text: &str) -> Vec<u8> {
    let (cow, _, had_errors) = SHIFT_JIS.encode(text);
    if !had_errors {
        return cow.into_owned();
    }
    let mut out = Vec::with_capacity(text.len() + 64);
    let mut buf = [0u8; 4];
    for ch in text.chars() {
        let s = ch.encode_utf8(&mut buf);
        let (enc, _, err) = SHIFT_JIS.encode(s);
        if !err {
            out.extend_from_slice(&enc);
        } else {
            out.extend_from_slice(b"\\X2\\");
            let mut u16buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut u16buf) {
                let hex = format!("{unit:04X}");
                out.extend_from_slice(hex.as_bytes());
            }
            out.extend_from_slice(b"\\X0\\");
        }
    }
    out
}
