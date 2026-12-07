//! JWW → Drawing: read Jw_cad (`.jww`) drawings directly into CADCraft's drawing model via `ezjww-core`.
//!
//! Coordinates stay in paper millimetres (origin at paper centre, +Y up), matching CADCraft's
//! metric drawing units (`Drawing::new_metric()`). Text, layer names and block names stay raw UTF-8
//! without ASCII DXF `\U+XXXX` round-trip escaping.

use std::collections::{BTreeSet, HashMap};
use std::f64::consts::{PI, TAU};
use std::sync::Arc as StdArc;

use cadcraft_color::{Color, Rgb};
use cadcraft_doc::{
    Arc as DocArc, Block as DocBlock, Circle, Common, Drawing, Ellipse, Entity as DocEntity, EntityKind, HAlign, Hatch, HatchLoop, Image, Insert,
    Layer, Line, Linetype, Lineweight, PageSetup, Point, Raster, Solid, Space, Text, TextStyle, VAlign,
};
use cadcraft_fonts::TextFont;
use cadcraft_geom::{PolyVertex, Vec2, Vec3};
use ezjww_core::{
    Arc as JwwArc, Block as JwwBlock, BlockDef, CircleSolid, Dimension as JwwDimension, EmbeddedImage, Entity as JwwEntity, EntityBase, JwwDocument,
    JwwPalette, JwwPens, Line as JwwLine, Point as JwwPoint, Solid as JwwSolid, TEXT_ENCODING_DETECTED, Text as JwwText, convert_document,
    metadata_setting_from_text, parse_document_with_diagnostics, parse_image_reference, text_cell_width,
};

use crate::{IoError, Result};

/// Maximum decompressed size for an embedded `.gz` image inside a version-700 JWW archive.
const MAX_IMAGE_BYTES: usize = 64 << 20;
/// Guard rails matching `ezjww-core` text width factor estimation.
const MIN_TEXT_WIDTH_FACTOR: f64 = 0.05;
const MAX_TEXT_WIDTH_FACTOR: f64 = 20.0;
const DEFAULT_TEXT_HEIGHT: f64 = 2.5;
/// Maximum entities imported per drawing (model space + blocks) to bound memory use.
const MAX_ENTITIES: usize = 2_000_000;

/// Read a Jw_cad (`.jww`) binary drawing into a metric CADCraft [`Drawing`].
pub fn read(bytes: &[u8]) -> Result<Drawing> {
    let parsed = parse_document_with_diagnostics(bytes).map_err(|e| IoError::Format(format!("JWW: {e}")))?;
    let mut reader = JwwReader::new(&parsed.document);
    reader.load_paper_setup(&parsed.document);
    reader.load_linetypes(&parsed.document);
    reader.load_images(&parsed.document.images);
    reader.load_layers(&parsed.document);
    reader.load_blocks(&parsed.document)?;
    reader.load_model_entities(&parsed.document)?;
    reader.collect_notes(&parsed);
    Ok(reader.drawing)
}

#[derive(Default)]
struct ReadStats {
    random_linetypes: usize,
    temp_points_skipped: usize,
    unresolved_images: usize,
    invalid_entities: usize,
    entity_count: usize,
}

struct JwwReader {
    drawing: Drawing,
    layer_names: HashMap<(u16, u16), String>,
    block_names: HashMap<u32, String>,
    palette: Option<JwwPalette>,
    pens: Option<JwwPens>,
    embedded_rasters: HashMap<String, (String, StdArc<Raster>)>,
    style_fonts: HashMap<String, (TextFont, f64)>,
    stats: ReadStats,
}

impl JwwReader {
    fn new(doc: &JwwDocument) -> Self {
        let layer_names = build_layer_name_map(doc);
        let block_names = build_block_name_map(&doc.block_defs);
        JwwReader {
            drawing: Drawing::new_metric(),
            layer_names,
            block_names,
            palette: doc.header.palette.clone(),
            pens: doc.header.pens.clone(),
            embedded_rasters: HashMap::new(),
            style_fonts: HashMap::new(),
            stats: ReadStats::default(),
        }
    }

    fn load_paper_setup(&mut self, doc: &JwwDocument) {
        let (paper, width_mm, height_mm) = jww_paper_dimensions(doc.header.paper_size);
        let setup = PageSetup {
            paper: paper.clone(),
            width_mm,
            height_mm,
            margins_mm: [5.0; 4],
            landscape: true,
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
            layout.page.paper = paper;
            layout.page.width_mm = width_mm;
            layout.page.height_mm = height_mm;
            layout.page.margins_mm = [5.0; 4];
            layout.page.landscape = true;
            layout.page.paper_mm = Some(true);
        }
    }

    fn load_linetypes(&mut self, doc: &JwwDocument) {
        // Reuse `ezjww-core`'s linetype definitions (including built-in defaults for files older than v300).
        let dxf = convert_document(doc);
        for lt in dxf.line_types {
            if lt.name.eq_ignore_ascii_case("CONTINUOUS") || lt.name.eq_ignore_ascii_case("BYLAYER") || lt.name.eq_ignore_ascii_case("BYBLOCK") {
                continue;
            }
            if self.drawing.linetype(&lt.name).is_none() {
                self.drawing.linetypes.push(Linetype::simple(&lt.name, &lt.description, &lt.pattern));
            }
        }
    }

    fn load_images(&mut self, images: &[EmbeddedImage]) {
        for image in images {
            let decoded_bytes = if image.is_compressed() {
                craft_svg::svgz::inflate(&image.data, MAX_IMAGE_BYTES).ok()
            } else {
                Some(std::borrow::Cow::Borrowed(image.data.as_slice()))
            };
            let Some(raw) = decoded_bytes else {
                continue;
            };
            let Ok(raster) = crate::raster::decode(raw.as_ref()) else {
                continue;
            };
            let ref_name = image.reference_name().to_string();
            let key = ref_name.to_ascii_lowercase();
            let raster_key = format!("jww://embedded/{ref_name}");
            let arc = StdArc::new(raster);
            self.drawing.rasters.insert(&raster_key, arc.clone());
            self.embedded_rasters.insert(key, (raster_key, arc));
        }
    }

    fn load_layers(&mut self, doc: &JwwDocument) {
        let used = collect_used_layers(doc);
        for (g, group) in doc.header.layer_groups.iter().enumerate() {
            for (l, layer) in group.layers.iter().enumerate() {
                let key = (g as u16, l as u16);
                let is_used = used.contains(&key);
                let has_custom_name = is_custom_layer_name(g, l, &layer.name);
                if !is_used && !has_custom_name && key != (0, 0) {
                    continue;
                }
                let name = self.layer_name(key.0, key.1);
                let frozen = group.state == 0 || layer.state == 0;
                let locked = group.protect != 0 || layer.protect != 0;
                let description = layer_description(g, group);
                if let Some(existing) = self.drawing.layer_mut(&name) {
                    existing.frozen = frozen;
                    existing.locked = locked;
                    existing.description = description;
                } else {
                    self.drawing.layers.push(Layer {
                        name,
                        color: Color::Index(7),
                        linetype: "Continuous".into(),
                        lineweight: Lineweight::Default,
                        on: true,
                        frozen,
                        locked,
                        plot: true,
                        transparency: 0,
                        description,
                        plot_style: "Normal".into(),
                        vp_freeze_new: false,
                    });
                }
            }
        }
    }

    fn load_blocks(&mut self, doc: &JwwDocument) -> Result<()> {
        for block_def in &doc.block_defs {
            let name = self.block_name(block_def.number);
            let mut block = DocBlock::new(&name);
            for entity in &block_def.entities {
                let converted = self.convert_entity(entity)?;
                for (common, kind) in converted {
                    let h = self.drawing.new_handle();
                    self.drawing.ensure_layer(&common.layer);
                    block.entities.push(DocEntity { handle: h, common, kind });
                }
            }
            self.drawing.blocks.insert(name, StdArc::new(block));
        }
        Ok(())
    }

    fn load_model_entities(&mut self, doc: &JwwDocument) -> Result<()> {
        for entity in &doc.entities {
            let converted = self.convert_entity(entity)?;
            for (common, kind) in converted {
                self.drawing.add(&Space::Model, common, kind).map_err(|e| IoError::Format(format!("JWW: {e}")))?;
            }
        }
        Ok(())
    }

    fn convert_entity(&mut self, entity: &JwwEntity) -> Result<Vec<(Common, EntityKind)>> {
        self.stats.entity_count = self.stats.entity_count.saturating_add(1);
        if self.stats.entity_count > MAX_ENTITIES {
            return Err(IoError::Format(format!("JWW: more than {MAX_ENTITIES} entities")));
        }
        match entity {
            JwwEntity::Line(v) => Ok(self.convert_line(v)),
            JwwEntity::Arc(v) => Ok(self.convert_arc(v)),
            JwwEntity::Point(v) => Ok(self.convert_point(v)),
            JwwEntity::Text(v) => Ok(self.convert_text(v)),
            JwwEntity::Solid(v) => Ok(self.convert_solid(v)),
            JwwEntity::CircleSolid(v) => Ok(self.convert_circle_solid(v)),
            JwwEntity::Block(v) => Ok(self.convert_block_ref(v)),
            JwwEntity::Dimension(v) => Ok(self.convert_dimension(v)),
        }
    }

    fn convert_line(&mut self, line: &JwwLine) -> Vec<(Common, EntityKind)> {
        if !all_finite(&[line.start_x, line.start_y, line.end_x, line.end_y]) {
            self.stats.invalid_entities += 1;
            return Vec::new();
        }
        let common = self.common_from_base(&line.base, None);
        vec![(common, EntityKind::Line(Line { a: Vec3::new(line.start_x, line.start_y, 0.0), b: Vec3::new(line.end_x, line.end_y, 0.0) }))]
    }

    fn convert_arc(&mut self, arc: &JwwArc) -> Vec<(Common, EntityKind)> {
        if !all_finite(&[arc.center_x, arc.center_y, arc.radius, arc.start_angle, arc.arc_angle, arc.tilt_angle, arc.flatness])
            || arc.radius <= 0.0
            || arc.flatness <= 0.0
        {
            self.stats.invalid_entities += 1;
            return Vec::new();
        }
        let common = self.common_from_base(&arc.base, None);
        let center = Vec3::new(arc.center_x, arc.center_y, 0.0);
        if arc.is_full_circle && (arc.flatness - 1.0).abs() <= 1e-12 {
            return vec![(common, EntityKind::Circle(Circle { center, radius: arc.radius }))];
        }
        if (arc.flatness - 1.0).abs() > 1e-12 {
            let (major_radius, minor_ratio, tilt_angle, start_param_angle) = if arc.flatness > 1.0 {
                (arc.radius * arc.flatness, 1.0 / arc.flatness, arc.tilt_angle + PI / 2.0, arc.start_angle - PI / 2.0)
            } else {
                (arc.radius, arc.flatness, arc.tilt_angle, arc.start_angle)
            };
            let major = Vec3::new(major_radius * tilt_angle.cos(), major_radius * tilt_angle.sin(), 0.0);
            let (start, end) = if arc.is_full_circle { (0.0, TAU) } else { jww_arc_to_ccw_span(start_param_angle, arc.arc_angle) };
            return vec![(common, EntityKind::Ellipse(Ellipse { center, major, ratio: minor_ratio, start, end }))];
        }
        let (start, end) = jww_arc_to_ccw_span(arc.start_angle + arc.tilt_angle, arc.arc_angle);
        vec![(common, EntityKind::Arc(DocArc { center, radius: arc.radius, start, end }))]
    }

    fn convert_point(&mut self, point: &JwwPoint) -> Vec<(Common, EntityKind)> {
        if point.is_temporary {
            self.stats.temp_points_skipped += 1;
            return Vec::new();
        }
        if !all_finite(&[point.x, point.y, point.angle]) {
            self.stats.invalid_entities += 1;
            return Vec::new();
        }
        let common = self.common_from_base(&point.base, None);
        vec![(common, EntityKind::Point(Point { p: Vec3::new(point.x, point.y, 0.0), angle: point.angle }))]
    }

    fn convert_text(&mut self, text: &JwwText) -> Vec<(Common, EntityKind)> {
        if metadata_setting_from_text(text).is_some() {
            return Vec::new();
        }
        if !all_finite(&[text.start_x, text.start_y, text.end_x, text.end_y, text.size_x, text.size_y, text.angle]) {
            self.stats.invalid_entities += 1;
            return Vec::new();
        }
        if let Some(img_ref) = parse_image_reference(&text.content) {
            return self.convert_image_placement(text, &img_ref.file_name, img_ref.width, img_ref.height);
        }
        let style = self.ensure_text_style(&text.font_name);
        let (font, cap_ratio) = self.resolved_style_font(&style);
        let (height, width_factor) = compute_text_metrics(text, &font, cap_ratio);
        // JWW reuses `m_nPenWidth` on text records for dimension-text bitflags, not lineweight.
        let common = self.common_from_base(&EntityBase { pen_width: 0, ..text.base }, None);
        vec![(
            common,
            EntityKind::Text(Text {
                insert: Vec3::new(text.start_x, text.start_y, 0.0),
                align_pt: None,
                height,
                value: text.content.clone(),
                rotation: text.angle.to_radians(),
                width_factor,
                oblique: 0.0,
                style,
                halign: HAlign::Left,
                valign: VAlign::Baseline,
                backwards: false,
                upside_down: false,
            }),
        )]
    }

    fn convert_image_placement(&mut self, text: &JwwText, file_name: &str, width: f64, height: f64) -> Vec<(Common, EntityKind)> {
        if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
            self.stats.unresolved_images += 1;
            return Vec::new();
        }
        let key = file_name.to_ascii_lowercase();
        let Some((raster_key, raster)) = self.embedded_rasters.get(&key).cloned() else {
            self.stats.unresolved_images += 1;
            return Vec::new();
        };
        let px_w = f64::from(raster.width());
        let px_h = f64::from(raster.height());
        let (sin_a, cos_a) = text.angle.to_radians().sin_cos();
        let ux = (width / px_w) * cos_a;
        let uy = (width / px_w) * sin_a;
        let vx = -(height / px_h) * sin_a;
        let vy = (height / px_h) * cos_a;
        // JWW reuses `m_nPenWidth` on text records for dimension-text bitflags, not lineweight.
        let common = self.common_from_base(&EntityBase { pen_width: 0, ..text.base }, None);
        vec![(
            common,
            EntityKind::Image(Image {
                insert: Vec3::new(text.start_x, text.start_y, 0.0),
                u: Vec3::new(ux, uy, 0.0),
                v: Vec3::new(vx, vy, 0.0),
                size: Vec2::new(px_w, px_h),
                path: raster_key,
                name: file_name.to_string(),
                ..Image::default()
            }),
        )]
    }

    fn convert_solid(&mut self, solid: &JwwSolid) -> Vec<(Common, EntityKind)> {
        let raw = [
            Vec2::new(solid.point1_x, solid.point1_y),
            Vec2::new(solid.point4_x, solid.point4_y),
            Vec2::new(solid.point2_x, solid.point2_y),
            Vec2::new(solid.point3_x, solid.point3_y),
        ];
        if raw.iter().any(|p| !p.x.is_finite() || !p.y.is_finite()) {
            self.stats.invalid_entities += 1;
            return Vec::new();
        }
        let pts = order_solid_vertices(raw);
        // CADCraft stores `Solid::corners` in DXF "Z" order (1, 2, 4, 3).
        let corners = [v3(pts[0]), v3(pts[1]), v3(pts[3]), v3(pts[2])];
        let common = self.common_from_base(&solid.base, solid.color);
        vec![(common, EntityKind::Solid(Solid { corners }))]
    }

    fn convert_circle_solid(&mut self, solid: &CircleSolid) -> Vec<(Common, EntityKind)> {
        if !all_finite(&[
            solid.center_x,
            solid.center_y,
            solid.radius,
            solid.flatness,
            solid.tilt_angle,
            solid.start_angle,
            solid.arc_angle,
            solid.solid_mode,
        ]) || solid.radius.abs() <= 1e-12
        {
            self.stats.invalid_entities += 1;
            return Vec::new();
        }
        let loops = circle_solid_loops(solid);
        if loops.is_empty() {
            return Vec::new();
        }
        let common = self.common_from_base(&solid.base, solid.color);
        vec![(
            common,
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
        )]
    }

    fn convert_block_ref(&mut self, block: &JwwBlock) -> Vec<(Common, EntityKind)> {
        if !all_finite(&[block.ref_x, block.ref_y, block.scale_x, block.scale_y, block.rotation]) {
            self.stats.invalid_entities += 1;
            return Vec::new();
        }
        let common = self.common_from_base(&block.base, None);
        let name = self.block_name(block.def_number);
        vec![(
            common,
            EntityKind::Insert(Insert {
                block: name,
                insert: Vec3::new(block.ref_x, block.ref_y, 0.0),
                scale: Vec3::new(block.scale_x, block.scale_y, 1.0),
                rotation: block.rotation,
                ..Insert::default()
            }),
        )]
    }

    fn convert_dimension(&mut self, dim: &JwwDimension) -> Vec<(Common, EntityKind)> {
        let mut out = Vec::new();
        out.extend(self.convert_line(&dim.line));
        out.extend(self.convert_text(&dim.text));
        for aux in &dim.aux_lines {
            let len = (aux.end_x - aux.start_x).hypot(aux.end_y - aux.start_y);
            if len.is_finite() && len > 1e-9 {
                out.extend(self.convert_line(aux));
            }
        }
        for pt in &dim.aux_points {
            if !pt.is_temporary {
                out.extend(self.convert_point(pt));
            }
        }
        out
    }

    fn common_from_base(&mut self, base: &EntityBase, inline_color: Option<u32>) -> Common {
        let layer = self.layer_name(base.layer_group, base.layer);
        let color = self.resolve_color(base.pen_color, inline_color);
        let linetype = self.resolve_linetype(base.pen_style);
        let lineweight = self.resolve_lineweight(base.pen_width, base.pen_color);
        Common { layer, color, linetype, lineweight, ..Common::default() }
    }

    fn resolve_color(&self, pen_color: u16, inline_color: Option<u32>) -> Color {
        if let Some(colorref) = inline_color {
            return Color::True(colorref_to_rgb(colorref));
        }
        if let Some(colorref) = self.palette.as_ref().and_then(|p| p.screen_color(pen_color)) {
            let rgb = colorref_to_rgb(colorref);
            // Map pure black or pure white to ACI 7 so lines remain visible on both dark and light themes.
            if matches!(rgb, Rgb(0, 0, 0) | Rgb(255, 255, 255)) {
                return Color::Index(7);
            }
            return Color::True(rgb);
        }
        fallback_pen_color(pen_color)
    }

    fn resolve_linetype(&mut self, pen_style: u8) -> String {
        if (11..=15).contains(&pen_style) {
            self.stats.random_linetypes += 1;
            return "Continuous".into();
        }
        let name = jww_linetype_name(pen_style);
        if self.drawing.linetype(&name).is_some() { name } else { "Continuous".into() }
    }

    fn resolve_lineweight(&self, pen_width: u16, pen_color: u16) -> Lineweight {
        let is_dot_mode = self.pens.as_ref().is_some_and(|p| p.width_unit == ezjww_core::WidthUnit::Dot);
        // Entity `pen_width` (`m_nPenWidth`, added in JWW v3.51 for SXF) is in 1/100 mm when set;
        // in legacy dot-mode files `1` means "use the pen color table".
        if pen_width > u16::from(is_dot_mode) {
            return Lineweight::Mm100(pen_width.min(211));
        }
        // Extended SXF pen colors (`100..=356`, "SXF対応拡張線色") always store `PrinterPen::width`
        // in 1/100 mm even when `m_nMaxDrawWid > 0` (`WidthUnit::Dot` for basic pens `1..=9`).
        if (100..=356).contains(&pen_color) {
            if let Some(w) = self.pens.as_ref().and_then(|p| p.printer_pen(pen_color)).map(|pen| pen.width)
                && w > 0
            {
                return Lineweight::Mm100(w.min(211) as u16);
            }
            return Lineweight::Default;
        }
        if let Some(mm) = self.pens.as_ref().and_then(|p| p.printer_width_mm(pen_color))
            && mm.is_finite()
            && mm > 0.0
        {
            let mm100 = (mm * 100.0).round().clamp(0.0, 211.0) as u16;
            return Lineweight::Mm100(mm100);
        }
        Lineweight::Default
    }

    fn ensure_text_style(&mut self, font_name: &str) -> String {
        let trimmed = font_name.trim();
        if trimmed.is_empty() {
            return "Standard".into();
        }
        let style_name = sanitize_name(trimmed, "Standard");
        if self.drawing.text_style(&style_name).is_none() {
            let resolved_font = map_jww_font_family(trimmed);
            self.drawing.text_styles.push(TextStyle { name: style_name.clone(), font: resolved_font, ..TextStyle::default() });
        }
        style_name
    }

    fn resolved_style_font(&mut self, style_name: &str) -> (TextFont, f64) {
        if let Some(entry) = self.style_fonts.get(style_name) {
            return entry.clone();
        }
        let font_name = self.drawing.text_style(style_name).map(|s| s.font.as_str()).unwrap_or("");
        let font = TextFont::resolve(font_name);
        let cap_ratio = jww_font_cap_ratio(&font);
        self.style_fonts.insert(style_name.to_string(), (font.clone(), cap_ratio));
        (font, cap_ratio)
    }

    fn layer_name(&self, layer_group: u16, layer: u16) -> String {
        self.layer_names.get(&(layer_group, layer)).cloned().unwrap_or_else(|| format!("{layer_group:X}-{layer:X}"))
    }

    fn block_name(&self, def_number: u32) -> String {
        self.block_names.get(&def_number).cloned().unwrap_or_else(|| format!("BLOCK_{def_number}"))
    }

    fn collect_notes(&mut self, parsed: &ezjww_core::ParsedJwwDocument) {
        for diag in &parsed.diagnostics {
            if diag.code == TEXT_ENCODING_DETECTED {
                continue;
            }
            self.drawing.read_notes.push(format!("JWW: {} ({})", diag.message, diag.code));
        }
        if self.stats.random_linetypes > 0 {
            let n = self.stats.random_linetypes;
            self.drawing.read_notes.push(format!("JWW: {n} entity/entities using hand-drawn random linetypes were imported as Continuous"));
        }
        if self.stats.unresolved_images > 0 {
            let n = self.stats.unresolved_images;
            self.drawing
                .read_notes
                .push(format!("JWW: {n} image placement(s) could not be resolved (external or unsupported image) and were skipped"));
        }
        if self.stats.invalid_entities > 0 {
            let n = self.stats.invalid_entities;
            self.drawing.read_notes.push(format!("JWW: {n} entity/entities had non-finite or invalid geometry and were skipped"));
        }
    }
}

fn jww_paper_dimensions(code: u32) -> (String, f64, f64) {
    match code {
        0 | 12..=14 => ("ISO A0 (841.00 x 1189.00 MM)".into(), 841.0, 1189.0),
        1 => ("ISO A1 (594.00 x 841.00 MM)".into(), 594.0, 841.0),
        2 => ("ISO A2 (420.00 x 594.00 MM)".into(), 420.0, 594.0),
        4 => ("ISO A4 (210.00 x 297.00 MM)".into(), 210.0, 297.0),
        8 => ("User (1189.00 x 1682.00 MM)".into(), 1189.0, 1682.0),
        9 => ("User (1682.00 x 2378.00 MM)".into(), 1682.0, 2378.0),
        10 => ("User (2378.00 x 3364.00 MM)".into(), 2378.0, 3364.0),
        11 => ("User (3364.00 x 4756.00 MM)".into(), 3364.0, 4756.0),
        _ => ("ISO A3 (297.00 x 420.00 MM)".into(), 297.0, 420.0),
    }
}

fn all_finite(values: &[f64]) -> bool {
    values.iter().all(|v| v.is_finite())
}

fn v3(p: Vec2) -> Vec3 {
    Vec3::new(p.x, p.y, 0.0)
}

fn colorref_to_rgb(colorref: u32) -> Rgb {
    Rgb((colorref & 0xff) as u8, ((colorref >> 8) & 0xff) as u8, ((colorref >> 16) & 0xff) as u8)
}

fn fallback_pen_color(pen_color: u16) -> Color {
    match pen_color {
        1 => Color::Index(4), // Cyan
        2 => Color::Index(7), // Black/White
        3 => Color::Index(3), // Green
        4 => Color::Index(2), // Yellow
        5 => Color::Index(6), // Magenta
        6 => Color::Index(5), // Blue
        7 => Color::Index(4), // Blue-green
        8 => Color::Index(1), // Red
        9 => Color::Index(8), // Construction line grey/magenta
        _ => Color::Index(7),
    }
}

fn jww_linetype_name(pen_style: u8) -> String {
    match pen_style {
        1 | 31 => "Continuous".into(),
        2 => "JWW_DASHED1".into(),
        3 => "JWW_DASHED2".into(),
        4 => "JWW_DASHED3".into(),
        5 => "JWW_DASHDOT1".into(),
        6 => "JWW_DASHDOT2".into(),
        7 => "JWW_DIVIDE1".into(),
        8 => "JWW_DIVIDE2".into(),
        9 => "JWW_CONSTRUCTION".into(),
        16 => "JWW_DASHDOT_X2".into(),
        17 => "JWW_DIVIDE_X2".into(),
        18 => "JWW_DASHED_X2".into(),
        19 => "JWW_DASHED_X4".into(),
        32 => "SXF_DASHED".into(),
        33 => "SXF_DASHED_SHORT".into(),
        34 => "SXF_CHAIN".into(),
        35 => "SXF_CHAIN_SHORT".into(),
        36 => "SXF_CHAIN_DOUBLE".into(),
        37 => "SXF_CHAIN_DOUBLE_SHORT".into(),
        38 => "SXF_DASHED_LONG".into(),
        39 => "SXF_DOTTED".into(),
        40 => "SXF_CHAIN_LONG".into(),
        41 => "SXF_CHAIN_DOUBLE_LONG".into(),
        42 => "SXF_TRIPLE_DOT".into(),
        43 => "SXF_TRIPLE_DOT_SHORT".into(),
        44 => "SXF_TRIPLE_DOT_LONG".into(),
        45 => "SXF_BORDER".into(),
        47..=62 => format!("SXF_USER_{}", u16::from(pen_style) - 30),
        _ => "Continuous".into(),
    }
}

/// Cap-height / em-box ratio used to convert between Jw_cad's em-box text height (`size_y`) and
/// CADCraft's cap-height text height. TrueType fonts use their actual `cap_height / 1000` so that
/// 1 em renders at `size_y`; stroke/SHX fonts already draw wide glyphs at `height` (ratio 1.0).
pub(crate) fn jww_font_cap_ratio(font: &TextFont) -> f64 {
    match font {
        TextFont::Outline(face) => cadcraft_fonts::ttf::cap_ratio(face).unwrap_or(1.0),
        TextFont::Stroke | TextFont::Shx(_) => 1.0,
    }
}

fn compute_text_metrics(text: &JwwText, font: &TextFont, cap_ratio: f64) -> (f64, f64) {
    let em_height = if text.size_y > 0.0 { text.size_y } else { DEFAULT_TEXT_HEIGHT };
    let height = em_height * cap_ratio;
    let cells = text_cell_width(&text.content);
    let intended = (text.end_x - text.start_x).hypot(text.end_y - text.start_y);
    if intended <= 0.0 || (cells <= 0.0 && text.content.is_empty()) {
        let factor = if text.size_x > 0.0 { (text.size_x / em_height).clamp(MIN_TEXT_WIDTH_FACTOR, MAX_TEXT_WIDTH_FACTOR) } else { 1.0 };
        return (height, factor);
    }
    let unscaled = cadcraft_fonts::text_width(font, &text.content, height, 1.0);
    let denom = if unscaled.is_finite() && unscaled > 1e-9 {
        unscaled
    } else if cells > 0.0 {
        em_height * cells
    } else {
        0.0
    };
    if denom <= 0.0 {
        let factor = if text.size_x > 0.0 { (text.size_x / em_height).clamp(MIN_TEXT_WIDTH_FACTOR, MAX_TEXT_WIDTH_FACTOR) } else { 1.0 };
        return (height, factor);
    }
    let factor = (intended / denom).clamp(MIN_TEXT_WIDTH_FACTOR, MAX_TEXT_WIDTH_FACTOR);
    (height, factor)
}

pub(crate) fn map_jww_font_family(font_name: &str) -> String {
    let bare = font_name.trim().trim_start_matches('@').trim();
    match bare {
        "ＭＳ ゴシック" | "MS ゴシック" => "MS Gothic".into(),
        "ＭＳ Ｐゴシック" | "MS Pゴシック" => "MS PGothic".into(),
        "ＭＳ 明朝" | "MS 明朝" => "MS Mincho".into(),
        "ＭＳ Ｐ明朝" | "MS P明朝" => "MS PMincho".into(),
        "メイリオ" => "Meiryo".into(),
        "游ゴシック" => "Yu Gothic".into(),
        "游ゴシック Medium" => "Yu Gothic Medium".into(),
        "游明朝" => "Yu Mincho".into(),
        "BIZ UDゴシック" => "BIZ UDGothic".into(),
        "BIZ UDPゴシック" => "BIZ UDPGothic".into(),
        "BIZ UD明朝 Medium" => "BIZ UDMincho Medium".into(),
        "BIZ UDP明朝 Medium" => "BIZ UDPMincho Medium".into(),
        _ => bare.to_string(),
    }
}

fn jww_arc_to_ccw_span(start_angle: f64, arc_angle: f64) -> (f64, f64) {
    if arc_angle >= 0.0 { (start_angle, start_angle + arc_angle) } else { (start_angle + arc_angle, start_angle) }
}

fn circle_solid_loops(solid: &CircleSolid) -> Vec<HatchLoop> {
    if matches!(solid.base.pen_style, 105 | 106) {
        return ring_solid_loops(solid);
    }
    let mode = solid.solid_mode.round() as i32;
    let is_full = mode == 100 || (solid.arc_angle.abs() - TAU).abs() < 1e-6;
    let boundary = ellipse_arc_points(
        solid,
        solid.radius.abs(),
        if is_full { 0.0 } else { solid.start_angle },
        if is_full { TAU } else { solid.arc_angle },
        is_full,
    );
    let points = match mode {
        100 | -1 | 5 => boundary,
        _ if is_full => boundary,
        _ => {
            let mut pts = Vec::with_capacity(boundary.len() + 1);
            pts.push(Vec2::new(solid.center_x, solid.center_y));
            pts.extend(boundary);
            pts
        }
    };
    polygon_loop(points, true).into_iter().collect()
}

fn ring_solid_loops(solid: &CircleSolid) -> Vec<HatchLoop> {
    let outer_r = solid.radius.abs();
    let inner_r = solid.solid_mode.abs();
    if inner_r <= 1e-12 || inner_r >= outer_r {
        let pts = ellipse_arc_points(solid, outer_r, 0.0, TAU, true);
        return polygon_loop(pts, true).into_iter().collect();
    }
    let is_full = (solid.arc_angle.abs() - TAU).abs() < 1e-6;
    if is_full {
        let outer = ellipse_arc_points(solid, outer_r, 0.0, TAU, true);
        let mut inner = ellipse_arc_points(solid, inner_r, 0.0, TAU, true);
        inner.reverse();
        let mut loops = Vec::new();
        if let Some(o) = polygon_loop(outer, true) {
            loops.push(o);
        }
        if let Some(i) = polygon_loop(inner, false) {
            loops.push(i);
        }
        return loops;
    }
    let outer = ellipse_arc_points(solid, outer_r, solid.start_angle, solid.arc_angle, false);
    let mut inner = ellipse_arc_points(solid, inner_r, solid.start_angle, solid.arc_angle, false);
    inner.reverse();
    let mut band = outer;
    band.extend(inner);
    polygon_loop(band, true).into_iter().collect()
}

fn polygon_loop(points: Vec<Vec2>, outer: bool) -> Option<HatchLoop> {
    let vertices: Vec<PolyVertex> = points.into_iter().filter(|p| p.x.is_finite() && p.y.is_finite()).map(PolyVertex::new).collect();
    if vertices.len() < 3 {
        return None;
    }
    Some(HatchLoop { vertices, outer, boundary_flags: None, sources: Vec::new() })
}

fn ellipse_arc_points(solid: &CircleSolid, radius: f64, start_angle: f64, arc_angle: f64, is_full: bool) -> Vec<Vec2> {
    let span = if is_full { TAU } else { arc_angle.abs().max(PI / 32.0) };
    let steps = ((span / TAU * 96.0).ceil() as usize).clamp(8, 128);
    let end = if is_full { steps } else { steps + 1 };
    let flatness = if solid.flatness.abs() <= 1e-12 { 1.0 } else { solid.flatness.abs() };
    let (sin_tilt, cos_tilt) = solid.tilt_angle.sin_cos();
    (0..end)
        .map(|i| {
            let t = start_angle + arc_angle * (i as f64 / steps as f64);
            let lx = radius * t.cos();
            let ly = radius * flatness * t.sin();
            Vec2::new(solid.center_x + lx * cos_tilt - ly * sin_tilt, solid.center_y + lx * sin_tilt + ly * cos_tilt)
        })
        .collect()
}

fn order_solid_vertices(points: [Vec2; 4]) -> [Vec2; 4] {
    if !segments_intersect(points[0], points[1], points[2], points[3]) && !segments_intersect(points[1], points[2], points[3], points[0]) {
        return points;
    }
    let cx = points.iter().map(|p| p.x).sum::<f64>() / 4.0;
    let cy = points.iter().map(|p| p.y).sum::<f64>() / 4.0;
    let mut ordered = points;
    ordered.sort_by(|a, b| (a.y - cy).atan2(a.x - cx).total_cmp(&(b.y - cy).atan2(b.x - cx)));
    ordered
}

fn segments_intersect(a: Vec2, b: Vec2, c: Vec2, d: Vec2) -> bool {
    let orient = |p: Vec2, q: Vec2, r: Vec2| (q.x - p.x) * (r.y - p.y) - (q.y - p.y) * (r.x - p.x);
    orient(a, b, c) * orient(a, b, d) < 0.0 && orient(c, d, a) * orient(c, d, b) < 0.0
}

fn build_layer_name_map(doc: &JwwDocument) -> HashMap<(u16, u16), String> {
    let mut map = HashMap::with_capacity(256);
    let mut used = BTreeSet::new();
    for (g, group) in doc.header.layer_groups.iter().enumerate() {
        for (l, layer) in group.layers.iter().enumerate() {
            let fallback = format!("{g:X}-{l:X}");
            let candidate = sanitize_name(&layer.name, &fallback);
            let unique = unique_name(candidate, &format!("_{fallback}"), &mut used);
            map.insert((g as u16, l as u16), unique);
        }
    }
    map
}

fn build_block_name_map(block_defs: &[BlockDef]) -> HashMap<u32, String> {
    let mut map = HashMap::with_capacity(block_defs.len());
    let mut used = BTreeSet::from(["*model_space".to_string(), "*paper_space".to_string()]);
    for def in block_defs {
        let fallback = format!("BLOCK_{}", def.number);
        let candidate = sanitize_name(&def.name, &fallback);
        let unique = unique_name(candidate, &format!("_{}", def.number), &mut used);
        map.insert(def.number, unique);
    }
    map
}

fn sanitize_name(raw: &str, fallback: &str) -> String {
    let mut name: String = raw.trim().chars().take(255).map(|ch| if ch.is_control() || "<>/\\\":;?*|=".contains(ch) { '_' } else { ch }).collect();
    if name.trim_matches('_').trim().is_empty() {
        name = fallback.to_string();
    }
    name
}

fn unique_name(candidate: String, suffix: &str, used: &mut BTreeSet<String>) -> String {
    if used.insert(candidate.to_ascii_lowercase()) {
        return candidate;
    }
    let mut unique = format!("{candidate}{suffix}");
    let mut n = 2usize;
    while !used.insert(unique.to_ascii_lowercase()) {
        unique = format!("{candidate}{suffix}_{n}");
        n += 1;
    }
    unique
}

fn is_custom_layer_name(g: usize, l: usize, name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let default_label = format!("{g:X}-{l:X}");
    !trimmed.eq_ignore_ascii_case(&default_label)
}

fn layer_description(g: usize, group: &ezjww_core::LayerGroupHeader) -> String {
    let scale = if group.scale.is_finite() && group.scale > 0.0 {
        if (group.scale.fract()).abs() < 1e-9 { format!("1:{}", group.scale as i64) } else { format!("1:{:.3}", group.scale) }
    } else {
        "1:1".into()
    };
    let gname = group.name.trim();
    if gname.is_empty() || gname.eq_ignore_ascii_case(&format!("Group{g:X}")) {
        format!("JWW Group {g:X} ({scale})")
    } else {
        format!("JWW Group {g:X}: {gname} ({scale})")
    }
}

fn collect_used_layers(doc: &JwwDocument) -> BTreeSet<(u16, u16)> {
    let mut used = BTreeSet::new();
    let mut record = |e: &JwwEntity| {
        let b = e.base();
        used.insert((b.layer_group, b.layer));
        if let JwwEntity::Dimension(d) = e {
            used.insert((d.line.base.layer_group, d.line.base.layer));
            used.insert((d.text.base.layer_group, d.text.base.layer));
            for l in &d.aux_lines {
                used.insert((l.base.layer_group, l.base.layer));
            }
            for p in &d.aux_points {
                used.insert((p.base.layer_group, p.base.layer));
            }
        }
    };
    for e in &doc.entities {
        record(e);
    }
    for def in &doc.block_defs {
        for e in &def.entities {
            record(e);
        }
    }
    used
}
