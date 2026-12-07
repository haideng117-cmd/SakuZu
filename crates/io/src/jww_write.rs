//! Drawing → JWW (version 700): export a CADCraft [`Drawing`] to Jw_cad format via `ezjww-core`.
//!
//! Only model space is exported (JWW has no paper-space layouts). Unsupported entities, excess
//! layers (> 256) and approximations (such as flattened splines or hatch outlines) are reported as
//! human-readable notes so nothing is dropped silently.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::f64::consts::TAU;

use cadcraft_color::{Color, Rgb};
use cadcraft_doc::{
    Arc as DocArc, Block as DocBlock, Drawing, Ellipse, Entity as DocEntity, EntityKind, HAlign, Hatch, Insert, LwPolyline, MText, Polyline3d, Prim,
    Solid, Space, Text, VAlign,
};
use cadcraft_fonts::{Align as FontAlign, TextFont, TextParams, VAlign as FontVAlign};
use cadcraft_geom::{Bounds2, Segment, Spline, Vec2};
use ezjww_core::{
    Arc as JwwArc, Block as JwwBlock, BlockDef, Entity as JwwEntity, EntityBase, JwwWriteDocument, Line as JwwLine, Point as JwwPoint,
    Solid as JwwSolid, Text as JwwText, text_cell_width, to_jww_bytes,
};

use crate::jww_read::{jww_font_cap_ratio, map_jww_font_family};
use crate::{IoError, Result};

/// Maximum nesting depth permitted by `ezjww-core` block validation.
const MAX_BLOCK_DEPTH: usize = 32;
/// Maximum number of block definitions permitted by `ezjww-core`.
const MAX_BLOCK_DEFS: usize = 10_000;
/// Maximum JWW layers (16 groups × 16 layers).
const MAX_JWW_LAYERS: usize = 256;
/// Standard Jw_cad screen palette RGBs for pens 1..=8 used for nearest-pen matching.
const JWW_PEN_RGBS: [(u16, Rgb); 8] = [
    (1, Rgb(0, 192, 192)), // Cyan
    (2, Rgb(0, 0, 0)),     // Black (default drawing pen)
    (3, Rgb(0, 192, 0)),   // Green
    (4, Rgb(192, 192, 0)), // Yellow
    (5, Rgb(192, 0, 192)), // Magenta
    (6, Rgb(0, 0, 255)),   // Blue
    (7, Rgb(0, 128, 128)), // Teal
    (8, Rgb(255, 0, 0)),   // Red
];

/// Write `d` as a version-700 JWW file, returning the bytes and human-readable notes describing
/// any approximations or unsupported items left out.
pub fn write_noted(d: &Drawing) -> Result<(Vec<u8>, Vec<String>)> {
    let mut writer = JwwWriter::new(d);
    writer.configure_options();
    writer.export_model();
    writer.finalize_blocks();
    let bytes = to_jww_bytes(&writer.out).map_err(|e| IoError::Format(format!("JWW export: {e}")))?;
    let notes = writer.build_notes();
    Ok((bytes, notes))
}

#[derive(Default)]
struct WriteStats {
    dropped: BTreeMap<String, usize>,
    splines_flattened: usize,
    hatches_outlined: usize,
    layers_overflowed: usize,
    paper_entities_skipped: usize,
    blocks_truncated: usize,
}

struct JwwWriter<'a> {
    drawing: &'a Drawing,
    out: JwwWriteDocument,
    layer_map: HashMap<String, (u16, u16)>,
    block_numbers: HashMap<String, u32>,
    block_defs_by_num: BTreeMap<u32, BlockDef>,
    used_block_names: HashSet<String>,
    active_blocks: HashSet<String>,
    style_fonts: HashMap<String, (String, TextFont, f64)>,
    next_block_number: u32,
    stats: WriteStats,
}

impl<'a> JwwWriter<'a> {
    fn new(drawing: &'a Drawing) -> Self {
        let mut out = JwwWriteDocument::default();
        out.options.version = 700;
        JwwWriter {
            drawing,
            out,
            layer_map: HashMap::new(),
            block_numbers: HashMap::new(),
            block_defs_by_num: BTreeMap::new(),
            used_block_names: HashSet::new(),
            active_blocks: HashSet::new(),
            style_fonts: HashMap::new(),
            next_block_number: 1,
            stats: WriteStats::default(),
        }
    }

    fn configure_options(&mut self) {
        let bounds = self.drawing.extents(&Space::Model);
        self.out.options.paper_size = choose_paper_size(&bounds);
        self.assign_layers();
        let paper_count: usize = self.drawing.layouts.iter().map(|l| l.entities.len()).sum();
        self.stats.paper_entities_skipped = paper_count;
    }

    fn assign_layers(&mut self) {
        for (idx, layer) in self.drawing.layers.iter().enumerate() {
            if idx >= MAX_JWW_LAYERS {
                self.stats.layers_overflowed += 1;
                self.layer_map.insert(layer.name.to_ascii_lowercase(), (15, 15));
                continue;
            }
            let g = idx / 16;
            let l = idx % 16;
            self.layer_map.insert(layer.name.to_ascii_lowercase(), (g as u16, l as u16));
            let target = &mut self.out.options.layer_groups[g].layers[l];
            target.name = sanitize_jww_string(&layer.name);
            target.protect = if layer.locked { 2 } else { 0 };
            // Layer 0 in each group is `write_layer` and must remain in state 3.
            if l != 0 {
                target.state = if layer.visible() { 2 } else { 0 };
            }
        }
        // Keep group 0 as write_layer_group (state 3) and all other groups editable (state 2).
        self.out.options.write_layer_group = 0;
        for (g, group) in self.out.options.layer_groups.iter_mut().enumerate() {
            group.state = if g == 0 { 3 } else { 2 };
            group.write_layer = 0;
            group.layers[0].state = 3;
        }
    }

    fn export_model(&mut self) {
        for entity in self.drawing.model.iter() {
            let mut produced = Vec::new();
            self.convert_entity(entity, Vec2::ZERO, 0, &mut produced);
            self.out.entities.extend(produced);
        }
    }

    fn finalize_blocks(&mut self) {
        let mut referenced = HashSet::new();
        for e in &self.out.entities {
            if let JwwEntity::Block(b) = e {
                referenced.insert(b.def_number);
            }
        }
        for def in self.block_defs_by_num.values() {
            for e in &def.entities {
                if let JwwEntity::Block(b) = e {
                    referenced.insert(b.def_number);
                }
            }
        }
        let mut defs: Vec<BlockDef> = std::mem::take(&mut self.block_defs_by_num).into_values().collect();
        for def in &mut defs {
            def.is_referenced = referenced.contains(&def.number);
        }
        self.out.block_defs = defs;
    }

    fn convert_entity(&mut self, entity: &DocEntity, offset: Vec2, block_depth: usize, dest: &mut Vec<JwwEntity>) {
        if !entity.common.visible {
            return;
        }
        let base = self.entity_base(&entity.common, false);
        match &entity.kind {
            EntityKind::Line(l) => push_line(dest, base, l.a.xy() - offset, l.b.xy() - offset),
            EntityKind::Point(p) => {
                let pt_base = self.entity_base(&entity.common, true);
                push_point(dest, pt_base, p.p.xy() - offset);
            }
            EntityKind::Circle(c) => push_circle(dest, base, c.center.xy() - offset, c.radius),
            EntityKind::Arc(a) => push_doc_arc(dest, base, a, offset),
            EntityKind::Ellipse(el) => push_ellipse(dest, base, el, offset),
            EntityKind::LwPolyline(pl) => push_lwpolyline(dest, base, pl, offset),
            EntityKind::Polyline3d(pl) => push_polyline3d(dest, base, pl, offset),
            EntityKind::Spline(sp) => {
                self.stats.splines_flattened += 1;
                push_spline(dest, base, sp, offset);
            }
            EntityKind::Helix(h) => {
                self.stats.splines_flattened += 1;
                push_spline(dest, base, &h.spline(), offset);
            }
            EntityKind::Text(t) => {
                let text_base = self.entity_base(&entity.common, true);
                let (jww_font, target_font, cap_ratio) = self.resolved_style_font(&t.style);
                push_text(dest, text_base, t, &jww_font, &target_font, cap_ratio, offset);
            }
            EntityKind::MText(mt) => {
                let text_base = self.entity_base(&entity.common, true);
                let (jww_font, target_font, cap_ratio) = self.resolved_style_font(&mt.style);
                push_mtext(dest, text_base, mt, &jww_font, &target_font, cap_ratio, offset);
            }
            EntityKind::Solid(s) | EntityKind::Trace(s) => {
                let rgb = self.resolve_rgb(&entity.common);
                push_solid(dest, base, rgb, s, offset);
            }
            EntityKind::Hatch(h) => {
                let rgb = self.resolve_rgb(&entity.common);
                self.convert_hatch(dest, base, rgb, h, offset);
            }
            EntityKind::Insert(ins) => {
                self.convert_insert(dest, base, ins, offset, block_depth);
            }
            EntityKind::Dimension(dim) => {
                if let Some(ref block_name) = dim.block
                    && let Some(blk) = self.drawing.block(block_name)
                {
                    for sub in blk.entities.iter() {
                        self.convert_entity(sub, offset, block_depth.saturating_add(1), dest);
                    }
                } else {
                    self.record_dropped(entity.kind.dxf_name());
                }
            }
            EntityKind::Face3d(_)
            | EntityKind::PolyfaceMesh(_)
            | EntityKind::Region(_)
            | EntityKind::MLine(_)
            | EntityKind::Leader(_)
            | EntityKind::MLeader(_)
            | EntityKind::Wipeout(_) => {
                push_prims(dest, base, &entity.kind.prims(), offset);
            }
            _ => {
                self.record_dropped(entity.kind.dxf_name());
            }
        }
    }

    fn convert_hatch(&mut self, dest: &mut Vec<JwwEntity>, base: EntityBase, rgb: Rgb, hatch: &Hatch, offset: Vec2) {
        // A single 3- or 4-vertex straight-edged solid hatch maps cleanly to a JWW polygon solid.
        if hatch.solid
            && hatch.loops.len() == 1
            && let Some(lp) = hatch.loops.first()
            && (3..=4).contains(&lp.vertices.len())
            && lp.vertices.iter().all(|v| v.bulge.abs() < 1e-12)
        {
            let p0 = lp.vertices[0].p - offset;
            let p1 = lp.vertices[1].p - offset;
            let p2 = lp.vertices[2].p - offset;
            let p3 = lp.vertices.get(3).map_or(p2, |v| v.p - offset);
            if try_push_jww_solid(dest, base, rgb, [p0, p1, p2, p3]) {
                return;
            }
        }
        // Otherwise emit the boundary outlines and record the approximation.
        self.stats.hatches_outlined += 1;
        for lp in &hatch.loops {
            let pl = LwPolyline { vertices: lp.vertices.clone(), closed: true, const_width: 0.0, elevation: 0.0, plinegen: false };
            push_lwpolyline(dest, base, &pl, offset);
        }
    }

    fn convert_insert(&mut self, dest: &mut Vec<JwwEntity>, base: EntityBase, ins: &Insert, offset: Vec2, block_depth: usize) {
        if !all_finite(&[ins.insert.x, ins.insert.y, ins.scale.x, ins.scale.y, ins.rotation, ins.col_spacing, ins.row_spacing])
            || ins.scale.x.abs() <= 1e-12
            || ins.scale.y.abs() <= 1e-12
        {
            return;
        }
        if block_depth + 1 >= MAX_BLOCK_DEPTH {
            self.stats.blocks_truncated += 1;
            return;
        }
        let Some(def_number) = self.ensure_block_def(&ins.block, block_depth + 1) else {
            self.record_dropped("INSERT");
            return;
        };
        let (sin_r, cos_r) = ins.rotation.sin_cos();
        let rows = ins.rows.clamp(1, 1000);
        let cols = ins.cols.clamp(1, 1000);
        for r in 0..rows {
            for c in 0..cols {
                let lx = f64::from(c) * ins.col_spacing;
                let ly = f64::from(r) * ins.row_spacing;
                let rx = ins.insert.x - offset.x + lx * cos_r - ly * sin_r;
                let ry = ins.insert.y - offset.y + lx * sin_r + ly * cos_r;
                dest.push(JwwEntity::Block(JwwBlock {
                    base,
                    ref_x: rx,
                    ref_y: ry,
                    scale_x: ins.scale.x,
                    scale_y: ins.scale.y,
                    rotation: ins.rotation,
                    def_number,
                }));
            }
        }
    }

    fn ensure_block_def(&mut self, name: &str, block_depth: usize) -> Option<u32> {
        let key = name.to_ascii_lowercase();
        if let Some(&num) = self.block_numbers.get(&key) {
            return Some(num);
        }
        if self.active_blocks.contains(&key) || self.block_defs_by_num.len() >= MAX_BLOCK_DEFS {
            self.stats.blocks_truncated += 1;
            return None;
        }
        let block: &DocBlock = self.drawing.block(name)?.as_ref();
        let number = self.next_block_number;
        self.next_block_number = self.next_block_number.saturating_add(1);
        let safe_name = unique_block_name(&block.name, number, &mut self.used_block_names);

        self.active_blocks.insert(key.clone());
        let mut entities = Vec::new();
        let base_offset = block.base.xy();
        for e in block.entities.iter() {
            self.convert_entity(e, base_offset, block_depth, &mut entities);
        }
        self.active_blocks.remove(&key);

        let def = BlockDef {
            base: EntityBase { pen_style: 1, pen_color: 1, ..EntityBase::default() },
            number,
            is_referenced: true,
            name: safe_name,
            entities,
        };
        self.block_defs_by_num.insert(number, def);
        self.block_numbers.insert(key, number);
        Some(number)
    }

    fn entity_base(&self, common: &cadcraft_doc::Common, plain_style: bool) -> EntityBase {
        let (layer_group, layer) = self.layer_map.get(&common.layer.to_ascii_lowercase()).copied().unwrap_or((0, 0));
        let pen_color = self.resolve_pen_color(common);
        let pen_style = if plain_style { 1 } else { self.resolve_pen_style(common) };
        EntityBase { group: 0, pen_style, pen_color, pen_width: 0, layer, layer_group, flag: 0 }
    }

    fn resolve_rgb(&self, common: &cadcraft_doc::Common) -> Rgb {
        let layer_color = self.drawing.layer(&common.layer).map_or(Color::Index(7), |l| l.color);
        common.color.resolve(layer_color, Color::Index(7))
    }

    fn resolve_pen_color(&self, common: &cadcraft_doc::Common) -> u16 {
        let layer_color = self.drawing.layer(&common.layer).map_or(Color::Index(7), |l| l.color);
        let effective = match common.color {
            Color::ByLayer | Color::ByBlock => layer_color,
            c => c,
        };
        if matches!(effective, Color::Index(7)) {
            return 2; // Standard black/white drawing pen in Jw_cad.
        }
        let rgb = effective.resolve(Color::Index(7), Color::Index(7));
        if matches!(rgb, Rgb(0, 0, 0) | Rgb(255, 255, 255)) {
            return 2;
        }
        nearest_jww_pen(rgb)
    }

    fn resolve_pen_style(&self, common: &cadcraft_doc::Common) -> u8 {
        let raw_name = if common.linetype.eq_ignore_ascii_case("ByLayer") || common.linetype.eq_ignore_ascii_case("ByBlock") {
            self.drawing.layer(&common.layer).map_or("Continuous", |l| l.linetype.as_str())
        } else {
            common.linetype.as_str()
        };
        map_linetype_to_pen_style(raw_name, self.drawing.linetype(raw_name))
    }

    fn resolved_style_font(&mut self, style_name: &str) -> (String, TextFont, f64) {
        if let Some(entry) = self.style_fonts.get(style_name) {
            return entry.clone();
        }
        let raw = self.drawing.text_style(style_name).map(|s| s.font.as_str()).unwrap_or("");
        let jww_font = map_cadcraft_font_to_jww(raw);
        let family = map_jww_font_family(&jww_font);
        let target_font = TextFont::resolve(&family);
        let cap_ratio = jww_font_cap_ratio(&target_font);
        self.style_fonts.insert(style_name.to_string(), (jww_font.clone(), target_font.clone(), cap_ratio));
        (jww_font, target_font, cap_ratio)
    }

    fn record_dropped(&mut self, kind: &str) {
        let count = self.stats.dropped.entry(kind.to_string()).or_insert(0);
        *count = count.saturating_add(1);
    }

    fn build_notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if !self.stats.dropped.is_empty() {
            let list: Vec<String> = self.stats.dropped.iter().map(|(k, n)| format!("{k} × {n}")).collect();
            notes.push(format!("JWW export: unsupported entities were omitted ({})", list.join(", ")));
        }
        if self.stats.paper_entities_skipped > 0 {
            let n = self.stats.paper_entities_skipped;
            notes.push(format!("JWW export: {n} paper-space entity/entities were omitted (JWW stores model space only)"));
        }
        if self.stats.layers_overflowed > 0 {
            let n = self.stats.layers_overflowed;
            notes.push(format!("JWW export: {n} layer(s) exceeded the 256-layer JWW limit and were mapped to layer F-F"));
        }
        if self.stats.splines_flattened > 0 {
            let n = self.stats.splines_flattened;
            notes.push(format!("JWW export: {n} spline/helix entity/entities were approximated as line segments"));
        }
        if self.stats.hatches_outlined > 0 {
            let n = self.stats.hatches_outlined;
            notes.push(format!("JWW export: {n} hatch entity/entities were exported as boundary outlines only"));
        }
        if self.stats.blocks_truncated > 0 {
            let n = self.stats.blocks_truncated;
            notes.push(format!("JWW export: {n} block reference(s) exceeded the nesting or definition limit and were omitted"));
        }
        notes
    }
}

fn push_line(dest: &mut Vec<JwwEntity>, base: EntityBase, a: Vec2, b: Vec2) {
    if !all_finite(&[a.x, a.y, b.x, b.y]) {
        return;
    }
    dest.push(JwwEntity::Line(JwwLine { base, start_x: a.x, start_y: a.y, end_x: b.x, end_y: b.y }));
}

fn push_point(dest: &mut Vec<JwwEntity>, base: EntityBase, p: Vec2) {
    if !all_finite(&[p.x, p.y]) {
        return;
    }
    dest.push(JwwEntity::Point(JwwPoint { base, x: p.x, y: p.y, is_temporary: false, code: 0, angle: 0.0, scale: 0.0 }));
}

fn push_circle(dest: &mut Vec<JwwEntity>, base: EntityBase, center: Vec2, radius: f64) {
    if !all_finite(&[center.x, center.y, radius]) || radius <= 1e-12 {
        return;
    }
    dest.push(JwwEntity::Arc(JwwArc {
        base,
        center_x: center.x,
        center_y: center.y,
        radius,
        start_angle: 0.0,
        arc_angle: TAU,
        tilt_angle: 0.0,
        flatness: 1.0,
        is_full_circle: true,
    }));
}

fn push_doc_arc(dest: &mut Vec<JwwEntity>, base: EntityBase, arc: &DocArc, offset: Vec2) {
    let center = arc.center.xy() - offset;
    if !all_finite(&[center.x, center.y, arc.radius, arc.start, arc.end]) || arc.radius <= 1e-12 {
        return;
    }
    let start = normalize_rad(arc.start);
    let mut sweep = normalize_rad(arc.end - arc.start);
    if sweep <= 1e-9 || (TAU - sweep) <= 1e-9 {
        push_circle(dest, base, center, arc.radius);
        return;
    }
    if sweep >= TAU {
        sweep = TAU - 1e-9;
    }
    dest.push(JwwEntity::Arc(JwwArc {
        base,
        center_x: center.x,
        center_y: center.y,
        radius: arc.radius,
        start_angle: start,
        arc_angle: sweep,
        tilt_angle: 0.0,
        flatness: 1.0,
        is_full_circle: false,
    }));
}

fn push_ellipse(dest: &mut Vec<JwwEntity>, base: EntityBase, el: &Ellipse, offset: Vec2) {
    let center = el.center.xy() - offset;
    let major = el.major.xy();
    let radius = major.len();
    if !all_finite(&[center.x, center.y, major.x, major.y, radius, el.ratio, el.start, el.end]) || radius <= 1e-12 || el.ratio <= 1e-12 {
        return;
    }
    let flatness = el.ratio.clamp(1e-9, 1.0);
    let tilt_angle = major.y.atan2(major.x);
    let raw_span = el.end - el.start;
    let full = raw_span.abs() >= TAU - 1e-6 || (raw_span.abs() <= 1e-9 && el.start == 0.0 && el.end == 0.0);
    if full {
        dest.push(JwwEntity::Arc(JwwArc {
            base,
            center_x: center.x,
            center_y: center.y,
            radius,
            start_angle: 0.0,
            arc_angle: TAU,
            tilt_angle,
            flatness,
            is_full_circle: true,
        }));
    } else {
        let start = normalize_rad(el.start);
        let sweep = normalize_rad(raw_span).clamp(1e-7, TAU - 1e-7);
        dest.push(JwwEntity::Arc(JwwArc {
            base,
            center_x: center.x,
            center_y: center.y,
            radius,
            start_angle: start,
            arc_angle: sweep,
            tilt_angle,
            flatness,
            is_full_circle: false,
        }));
    }
}

fn push_lwpolyline(dest: &mut Vec<JwwEntity>, base: EntityBase, pl: &LwPolyline, offset: Vec2) {
    let geom_pl = cadcraft_geom::Polyline { vertices: pl.vertices.clone(), closed: pl.closed };
    for seg in geom_pl.segments() {
        push_segment(dest, base, &seg, offset);
    }
}

fn push_polyline3d(dest: &mut Vec<JwwEntity>, base: EntityBase, pl: &Polyline3d, offset: Vec2) {
    for pair in pl.points.windows(2) {
        if let (Some(a), Some(b)) = (pair.first(), pair.get(1)) {
            push_line(dest, base, a.xy() - offset, b.xy() - offset);
        }
    }
    if pl.closed
        && let (Some(last), Some(first)) = (pl.points.last(), pl.points.first())
    {
        push_line(dest, base, last.xy() - offset, first.xy() - offset);
    }
}

fn push_spline(dest: &mut Vec<JwwEntity>, base: EntityBase, sp: &Spline, offset: Vec2) {
    let b = sp.bounds();
    let span = b.width().max(b.height());
    let tol = if span.is_finite() && span > 0.0 { (span * 0.002).clamp(0.05, 5.0) } else { 0.25 };
    let pts = sp.tessellate(tol);
    for pair in pts.windows(2) {
        if let (Some(a), Some(b)) = (pair.first(), pair.get(1)) {
            push_line(dest, base, *a - offset, *b - offset);
        }
    }
}

fn push_segment(dest: &mut Vec<JwwEntity>, base: EntityBase, seg: &Segment, offset: Vec2) {
    match seg {
        Segment::Line(l) => push_line(dest, base, l.a - offset, l.b - offset),
        Segment::Arc { arc, ccw } => {
            let (start, end) = if *ccw { (arc.start, arc.end) } else { (arc.end, arc.start) };
            let doc_arc = DocArc { center: cadcraft_geom::Vec3::new(arc.center.x, arc.center.y, 0.0), radius: arc.radius, start, end };
            push_doc_arc(dest, base, &doc_arc, offset);
        }
    }
}

fn push_prims(dest: &mut Vec<JwwEntity>, base: EntityBase, prims: &[Prim], offset: Vec2) {
    for prim in prims {
        match prim {
            Prim::Seg(seg) => push_segment(dest, base, seg, offset),
            Prim::Circle(c) => push_circle(dest, base, c.center - offset, c.radius),
            Prim::Ellipse(e) => {
                let doc_e = Ellipse {
                    center: cadcraft_geom::Vec3::new(e.center.x, e.center.y, 0.0),
                    major: cadcraft_geom::Vec3::new(e.major.x, e.major.y, 0.0),
                    ratio: e.ratio,
                    start: e.start,
                    end: e.end,
                };
                push_ellipse(dest, base, &doc_e, offset);
            }
            Prim::Spline(sp) => push_spline(dest, base, sp, offset),
            Prim::Point(p) => {
                let pt_base = EntityBase { pen_style: 1, ..base };
                push_point(dest, pt_base, *p - offset);
            }
            Prim::Fill(pts) => {
                for pair in pts.windows(2) {
                    if let (Some(a), Some(b)) = (pair.first(), pair.get(1)) {
                        push_line(dest, base, *a - offset, *b - offset);
                    }
                }
                if let (Some(last), Some(first)) = (pts.last(), pts.first()) {
                    push_line(dest, base, *last - offset, *first - offset);
                }
            }
            Prim::Infinite { .. } => {}
        }
    }
}

struct SingleText<'a> {
    start: Vec2,
    size_x: f64,
    size_y: f64,
    span: f64,
    angle_deg: f64,
    font_name: &'a str,
    content: String,
}

fn to_font_align(h: HAlign, v: VAlign) -> (FontAlign, FontVAlign) {
    let ha = match h {
        HAlign::Left => FontAlign::Left,
        HAlign::Center => FontAlign::Center,
        HAlign::Right => FontAlign::Right,
        HAlign::Aligned => FontAlign::Aligned,
        HAlign::Middle => FontAlign::Middle,
        HAlign::Fit => FontAlign::Fit,
    };
    let va = match v {
        VAlign::Baseline => FontVAlign::Baseline,
        VAlign::Bottom => FontVAlign::Bottom,
        VAlign::Middle => FontVAlign::Middle,
        VAlign::Top => FontVAlign::Top,
    };
    (ha, va)
}

fn push_text(dest: &mut Vec<JwwEntity>, base: EntityBase, t: &Text, font_name: &str, target_font: &TextFont, cap_ratio: f64, offset: Vec2) {
    let insert = t.insert.xy() - offset;
    let align_pt = t.align_pt.map(|p| p.xy() - offset);
    if !all_finite(&[insert.x, insert.y, t.height, t.width_factor, t.rotation, t.oblique])
        || align_pt.is_some_and(|p| !p.x.is_finite() || !p.y.is_finite())
    {
        return;
    }
    let height = if t.height > 1e-6 { t.height } else { 2.5 };
    let wf = if t.width_factor > 1e-6 { t.width_factor } else { 1.0 };
    let content = sanitize_jww_text_line(&t.value);
    let (h, v) = to_font_align(t.halign, t.valign);
    let raw_params = TextParams {
        insert,
        align_pt,
        height,
        rotation: t.rotation,
        width_factor: wf,
        oblique: t.oblique,
        h,
        v,
        backwards: t.backwards,
        upside_down: t.upside_down,
    };
    // Resolve two-point Aligned/Fit dimensions and convert any justification (MC, BC, ML, etc.)
    // into JWW's bottom-left baseline origin using the exported font's metrics.
    let fitted = cadcraft_fonts::fit_params(target_font, &content, &raw_params);
    let eff_height = if fitted.height.is_finite() && fitted.height > 1e-6 { fitted.height } else { height };
    let eff_wf = if fitted.width_factor.is_finite() && fitted.width_factor > 1e-6 { fitted.width_factor } else { wf };
    let eff_rot = if fitted.rotation.is_finite() { fitted.rotation } else { 0.0 };
    let start = cadcraft_fonts::baseline_start(target_font, &content, &fitted);
    if !all_finite(&[start.x, start.y, eff_height, eff_wf, eff_rot]) {
        return;
    }
    let size_y = (eff_height / cap_ratio).max(1e-4);
    let angle_deg = normalize_deg(eff_rot.to_degrees());
    let cells = text_cell_width(&content);
    let measured = if content.is_empty() { 0.0 } else { cadcraft_fonts::text_width(target_font, &content, eff_height, eff_wf) };
    let span = if measured.is_finite() && measured > 1e-6 { measured } else { (size_y * eff_wf * cells.max(1.0)).max(1e-3) };
    let size_x = if target_font.is_outline() || cells <= 0.0 { (size_y * eff_wf).max(1e-4) } else { (span / cells).max(1e-4) };
    push_single_text(dest, base, SingleText { start, size_x, size_y, span, angle_deg, font_name, content });
}

fn push_mtext(dest: &mut Vec<JwwEntity>, base: EntityBase, mt: &MText, font_name: &str, target_font: &TextFont, cap_ratio: f64, offset: Vec2) {
    let origin = mt.insert.xy() - offset;
    if !all_finite(&[origin.x, origin.y, mt.height, mt.rotation, mt.line_spacing]) {
        return;
    }
    let height = if mt.height > 1e-6 { mt.height } else { 2.5 };
    let size_y = (height / cap_ratio).max(1e-4);
    let angle_deg = normalize_deg(mt.rotation.to_degrees());
    let (sin_a, cos_a) = mt.rotation.sin_cos();
    let step = height * (5.0 / 3.0) * mt.line_spacing.clamp(0.5, 4.0);
    let plain = cadcraft_fonts::plain_mtext(&mt.contents);
    let lines: Vec<String> = plain.split('\n').map(sanitize_jww_text_line).collect();
    let line_count = lines.len().max(1);
    let total_height = height + (line_count - 1) as f64 * step;
    let attach = mt.attach.clamp(1, 9);
    let v_row = (attach - 1) / 3; // 0 = Top, 1 = Middle, 2 = Bottom
    let h_col = (attach - 1) % 3; // 0 = Left, 1 = Center, 2 = Right
    let top_y = match v_row {
        1 => total_height * 0.5,
        2 => total_height,
        _ => 0.0,
    };
    for (idx, content) in lines.into_iter().enumerate() {
        if content.is_empty() {
            continue;
        }
        let cells = text_cell_width(&content);
        let measured = cadcraft_fonts::text_width(target_font, &content, height, 1.0);
        let span = if measured.is_finite() && measured > 1e-6 { measured } else { (size_y * cells.max(1.0)).max(1e-3) };
        let size_x = if target_font.is_outline() || cells <= 0.0 { size_y } else { (span / cells).max(1e-4) };
        let dx = match h_col {
            1 => -span * 0.5,
            2 => -span,
            _ => 0.0,
        };
        let dy = top_y - (idx as f64) * step - height;
        let pos = Vec2::new(origin.x + dx * cos_a - dy * sin_a, origin.y + dx * sin_a + dy * cos_a);
        push_single_text(dest, base, SingleText { start: pos, size_x, size_y, span, angle_deg, font_name, content });
    }
}

fn push_single_text(dest: &mut Vec<JwwEntity>, base: EntityBase, spec: SingleText<'_>) {
    let span = spec.span.max(1e-3);
    let (sin_a, cos_a) = spec.angle_deg.to_radians().sin_cos();
    let end_x = spec.start.x + span * cos_a;
    let end_y = spec.start.y + span * sin_a;
    if !all_finite(&[spec.start.x, spec.start.y, end_x, end_y, spec.size_x, spec.size_y, spec.angle_deg]) {
        return;
    }
    // Avoid colliding with Jw_cad's internal-setting sentinel `(0, -1000)` zero-length text.
    let (end_x, end_y) =
        if (end_x - spec.start.x).hypot(end_y - spec.start.y) <= 1e-9 { (spec.start.x + spec.size_x, spec.start.y) } else { (end_x, end_y) };
    dest.push(JwwEntity::Text(JwwText {
        base: EntityBase { pen_style: 1, pen_width: 0, ..base },
        start_x: spec.start.x,
        start_y: spec.start.y,
        end_x,
        end_y,
        text_type: 0,
        size_x: spec.size_x,
        size_y: spec.size_y,
        spacing: 0.0,
        angle: spec.angle_deg,
        font_name: spec.font_name.to_string(),
        content: spec.content,
    }));
}

fn push_solid(dest: &mut Vec<JwwEntity>, base: EntityBase, rgb: Rgb, s: &Solid, offset: Vec2) {
    // CADCraft stores Solid corners in DXF "Z" order (1, 2, 4, 3); convert to traversal order (1, 2, 3, 4).
    let pts = [s.corners[0].xy() - offset, s.corners[1].xy() - offset, s.corners[3].xy() - offset, s.corners[2].xy() - offset];
    if !try_push_jww_solid(dest, base, rgb, pts) {
        for i in 0..4 {
            push_line(dest, base, pts[i], pts[(i + 1) % 4]);
        }
    }
}

fn try_push_jww_solid(dest: &mut Vec<JwwEntity>, base: EntityBase, rgb: Rgb, pts: [Vec2; 4]) -> bool {
    if pts.iter().any(|p| !p.x.is_finite() || !p.y.is_finite()) {
        return false;
    }
    let area: f64 = (0..4)
        .map(|i| {
            let a = pts[i];
            let b = pts[(i + 1) % 4];
            a.x * b.y - a.y * b.x
        })
        .sum();
    if !area.is_finite()
        || area.abs() <= 1e-12
        || segments_intersect(pts[0], pts[1], pts[2], pts[3])
        || segments_intersect(pts[1], pts[2], pts[3], pts[0])
    {
        return false;
    }
    // JWW solid expects traversal order in fields `point1, point4, point2, point3`.
    let colorref = u32::from(rgb.0) | (u32::from(rgb.1) << 8) | (u32::from(rgb.2) << 16);
    dest.push(JwwEntity::Solid(JwwSolid {
        base: EntityBase { pen_style: 100, pen_color: 10, pen_width: 0, ..base },
        point1_x: pts[0].x,
        point1_y: pts[0].y,
        point4_x: pts[1].x,
        point4_y: pts[1].y,
        point2_x: pts[2].x,
        point2_y: pts[2].y,
        point3_x: pts[3].x,
        point3_y: pts[3].y,
        color: Some(colorref),
    }));
    true
}

fn segments_intersect(a: Vec2, b: Vec2, c: Vec2, d: Vec2) -> bool {
    let orient = |p: Vec2, q: Vec2, r: Vec2| (q.x - p.x) * (r.y - p.y) - (q.y - p.y) * (r.x - p.x);
    orient(a, b, c) * orient(a, b, d) < 0.0 && orient(c, d, a) * orient(c, d, b) < 0.0
}

fn nearest_jww_pen(rgb: Rgb) -> u16 {
    let mut best_pen = 2u16;
    let mut best_dist = u32::MAX;
    for (pen, cand) in JWW_PEN_RGBS {
        let dr = i32::from(rgb.0) - i32::from(cand.0);
        let dg = i32::from(rgb.1) - i32::from(cand.1);
        let db = i32::from(rgb.2) - i32::from(cand.2);
        let dist = (dr * dr + dg * dg + db * db) as u32;
        if dist < best_dist {
            best_dist = dist;
            best_pen = pen;
        }
    }
    best_pen
}

fn map_linetype_to_pen_style(name: &str, lt: Option<&cadcraft_doc::Linetype>) -> u8 {
    let upper = name.trim().to_ascii_uppercase();
    match upper.as_str() {
        "" | "CONTINUOUS" | "BYLAYER" | "BYBLOCK" => 1,
        "JWW_DASHED1" => 2,
        "JWW_DASHED2" => 3,
        "JWW_DASHED3" => 4,
        "JWW_DASHDOT1" => 5,
        "JWW_DASHDOT2" => 6,
        "JWW_DIVIDE1" => 7,
        "JWW_DIVIDE2" => 8,
        "JWW_CONSTRUCTION" => 9,
        "JWW_DASHDOT_X2" => 16,
        "JWW_DIVIDE_X2" => 17,
        "JWW_DASHED_X2" => 18,
        "JWW_DASHED_X4" => 19,
        _ if upper.contains("DIVIDE") || upper.contains("PHANTOM") || upper.contains("CHAIN_DOUBLE") => 7,
        _ if upper.contains("CENTER") || upper.contains("DASHDOT") || upper.contains("CHAIN") => 5,
        _ if upper.contains("HIDDEN") || upper.contains("DASH") || upper.contains("DOT") => 2,
        _ => match lt {
            Some(l) if l.pattern.len() >= 6 => 7,
            Some(l) if l.pattern.len() >= 4 => 5,
            Some(l) if !l.pattern.is_empty() => 2,
            _ => 1,
        },
    }
}

fn map_cadcraft_font_to_jww(font: &str) -> String {
    let bare = font.trim();
    if bare.is_empty() || bare.eq_ignore_ascii_case("CADCraft Stroke") || bare.to_ascii_lowercase().ends_with(".shx") {
        return "ＭＳ ゴシック".into();
    }
    let mapped = match bare.to_ascii_lowercase().as_str() {
        "ms gothic" | "msgothic.ttc" => "ＭＳ ゴシック",
        "ms pgothic" => "ＭＳ Ｐゴシック",
        "ms mincho" | "msmincho.ttc" => "ＭＳ 明朝",
        "ms pmincho" => "ＭＳ Ｐ明朝",
        "meiryo" | "meiryo.ttc" => "メイリオ",
        "yu gothic" | "yugothr.ttc" => "游ゴシック",
        "yu mincho" | "yumin.ttf" => "游明朝",
        _ => bare,
    };
    let clean = sanitize_jww_text_line(mapped);
    if clean.is_empty() { "ＭＳ ゴシック".into() } else { clean }
}

fn choose_paper_size(bounds: &Bounds2) -> u32 {
    if bounds.is_empty() {
        return 3; // A3 default
    }
    let w = (bounds.max.x.abs().max(bounds.min.x.abs())) * 2.0;
    let h = (bounds.max.y.abs().max(bounds.min.y.abs())) * 2.0;
    let sizes: [(u32, f64, f64); 12] = [
        (4, 297.0, 210.0),       // A4
        (3, 420.0, 297.0),       // A3
        (2, 594.0, 420.0),       // A2
        (1, 841.0, 594.0),       // A1
        (0, 1189.0, 841.0),      // A0
        (8, 1682.0, 1189.0),     // 2A
        (9, 2378.0, 1682.0),     // 3A
        (10, 3364.0, 2378.0),    // 4A
        (11, 4756.0, 3364.0),    // 5A
        (12, 10000.0, 7073.0),   // 10m
        (13, 50000.0, 35366.0),  // 50m
        (14, 100000.0, 70732.0), // 100m
    ];
    for (code, pw, ph) in sizes {
        if w <= pw && h <= ph {
            return code;
        }
    }
    14
}

fn sanitize_jww_string(s: &str) -> String {
    s.chars().filter(|&c| c != '\0').collect()
}

fn sanitize_jww_text_line(s: &str) -> String {
    let clean: String = s.chars().map(|c| if c == '\t' { ' ' } else { c }).filter(|c| !c.is_control()).collect();
    if clean.starts_with("^@") { format!(" {clean}") } else { clean }
}

fn unique_block_name(raw: &str, number: u32, used: &mut HashSet<String>) -> String {
    let mut base: String = raw.replace("@@SfigorgFlag@@", "_").chars().filter(|&c| c != '\0').collect();
    if base.trim().is_empty() {
        base = format!("BLOCK_{number}");
    }
    if used.insert(base.clone()) {
        return base;
    }
    let mut candidate = format!("{base}_{number}");
    let mut idx = 2usize;
    while !used.insert(candidate.clone()) {
        candidate = format!("{base}_{number}_{idx}");
        idx += 1;
    }
    candidate
}

fn normalize_rad(angle: f64) -> f64 {
    let a = angle.rem_euclid(TAU);
    if !(0.0..TAU).contains(&a) { 0.0 } else { a }
}

fn normalize_deg(angle: f64) -> f64 {
    let a = angle.rem_euclid(360.0);
    if !(0.0..360.0).contains(&a) { 0.0 } else { a }
}

fn all_finite(values: &[f64]) -> bool {
    values.iter().all(|v| v.is_finite())
}
