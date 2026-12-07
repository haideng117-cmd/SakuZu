use std::f64::consts::PI;

use cadcraft_color::{Color, Rgb};
use cadcraft_doc::{
    Arc as DocArc, Block as DocBlock, Circle, Common, Drawing, Ellipse, Entity, EntityKind, HAlign, Hatch, HatchLoop, Insert, Layer, Line,
    LwPolyline, MText, Point, RayLine, Solid, Space, Text, VAlign,
};
use cadcraft_geom::{PolyVertex, Vec2, Vec3};
use ezjww_core::{
    Block as JwwBlock, BlockDef, CircleSolid, Coord2D, Dimension as JwwDimension, Entity as JwwEntity, EntityBase, JwwWriteDocument, Line as JwwLine,
    Point as JwwPoint, Solid as JwwSolid, Text as JwwText, to_jww_bytes,
};

fn build_sample_jww() -> Vec<u8> {
    let mut doc = JwwWriteDocument::default();
    doc.options.memo = "サンプル図面\r\n".into();
    doc.options.layer_groups[0].name = "建築".into();
    doc.options.layer_groups[0].scale = 50.0;
    doc.options.layer_groups[0].layers[0].name = "通り芯".into();
    doc.options.layer_groups[0].layers[1].name = "壁".into();
    doc.options.layer_groups[0].layers[2].name = "非表示レイヤ".into();
    doc.options.layer_groups[0].layers[2].state = 0;
    doc.options.layer_groups[0].layers[3].name = "ロックレイヤ".into();
    doc.options.layer_groups[0].layers[3].protect = 2;

    let line = doc.add_line(Coord2D::new(0.0, 0.0), Coord2D::new(100.0, 0.0));
    line.base.layer = 1;
    line.base.pen_style = 2; // JWW_DASHED1
    line.base.pen_color = 3;

    let hidden_line = doc.add_line(Coord2D::new(0.0, 50.0), Coord2D::new(50.0, 50.0));
    hidden_line.base.layer = 2;

    let locked_line = doc.add_line(Coord2D::new(0.0, 60.0), Coord2D::new(50.0, 60.0));
    locked_line.base.layer = 3;

    doc.add_circle(Coord2D::new(20.0, 20.0), 5.0);
    doc.add_arc(Coord2D::new(40.0, 20.0), 8.0, 30.0, 120.0);

    // Tilted full ellipse
    let el = doc.add_circle(Coord2D::new(70.0, 20.0), 10.0);
    el.flatness = 0.5;
    el.tilt_angle = PI / 6.0;

    doc.add_point(Coord2D::new(90.0, 20.0));

    let text = doc.add_text(Coord2D::new(5.0, -15.0), Coord2D::new(35.0, -15.0), "平面図 日本語テスト 100mm");
    text.size_x = 3.0;
    text.size_y = 3.0;
    text.angle = 15.0;
    text.font_name = "ＭＳ ゴシック".into();

    // Polygon solid with inline RGB
    doc.entities.push(JwwEntity::Solid(JwwSolid {
        base: EntityBase { pen_style: 100, pen_color: 10, ..EntityBase::default() },
        point1_x: 0.0,
        point1_y: 10.0,
        point4_x: 10.0,
        point4_y: 10.0,
        point2_x: 10.0,
        point2_y: 15.0,
        point3_x: 0.0,
        point3_y: 15.0,
        color: Some(0x00FF_8040), // R=0x40, G=0x80, B=0xFF
    }));

    // Circle solid (ring)
    doc.entities.push(JwwEntity::CircleSolid(CircleSolid {
        base: EntityBase { pen_style: 105, pen_color: 10, ..EntityBase::default() },
        center_x: 50.0,
        center_y: 50.0,
        radius: 10.0,
        flatness: 1.0,
        tilt_angle: 0.0,
        start_angle: 0.0,
        arc_angle: 2.0 * PI,
        solid_mode: 4.0,
        color: Some(0x0000_00FF), // Red
    }));

    // Block definition + reference
    let blk_base = EntityBase { pen_style: 1, pen_color: 1, ..EntityBase::default() };
    doc.block_defs.push(BlockDef {
        base: blk_base,
        number: 1,
        is_referenced: true,
        name: "建具シンボル".into(),
        entities: vec![JwwEntity::Line(JwwLine { base: blk_base, start_x: 0.0, start_y: 0.0, end_x: 12.0, end_y: 0.0 })],
    });
    doc.entities.push(JwwEntity::Block(JwwBlock {
        base: blk_base,
        ref_x: 15.0,
        ref_y: 35.0,
        scale_x: 2.0,
        scale_y: 2.0,
        rotation: PI / 2.0,
        def_number: 1,
    }));

    // Dimension with auxiliary lines
    doc.entities.push(JwwEntity::Dimension(JwwDimension {
        base: blk_base,
        line: JwwLine { base: blk_base, start_x: 0.0, start_y: -25.0, end_x: 100.0, end_y: -25.0 },
        text: JwwText {
            base: EntityBase { pen_style: 1, pen_color: 1, ..EntityBase::default() },
            start_x: 45.0,
            start_y: -23.0,
            end_x: 55.0,
            end_y: -23.0,
            text_type: 0,
            size_x: 2.5,
            size_y: 2.5,
            spacing: 0.0,
            angle: 0.0,
            font_name: "ＭＳ ゴシック".into(),
            content: "5000".into(),
        },
        sxf_mode: Some(0),
        aux_lines: vec![
            JwwLine { base: blk_base, start_x: 0.0, start_y: 0.0, end_x: 0.0, end_y: -25.0 },
            JwwLine { base: blk_base, start_x: 100.0, start_y: 0.0, end_x: 100.0, end_y: -25.0 },
        ],
        aux_points: vec![
            JwwPoint { base: blk_base, x: 0.0, y: 0.0, is_temporary: false, code: 0, angle: 0.0, scale: 0.0 },
            JwwPoint { base: blk_base, x: 100.0, y: 0.0, is_temporary: false, code: 0, angle: 0.0, scale: 0.0 },
            JwwPoint { base: blk_base, x: 0.0, y: -25.0, is_temporary: false, code: 0, angle: 0.0, scale: 0.0 },
            JwwPoint { base: blk_base, x: 100.0, y: -25.0, is_temporary: false, code: 0, angle: 0.0, scale: 0.0 },
        ],
    }));

    to_jww_bytes(&doc).expect("valid jww fixture")
}

#[test]
fn jww_read_preserves_geometry_japanese_text_layers_and_blocks() {
    let bytes = build_sample_jww();
    let drawing = cadcraft_io::read(&bytes, "plan.jww").expect("read jww");
    // Content-based detection should also work regardless of extension.
    let by_sig = cadcraft_io::read(&bytes, "unknown.bin").expect("read jww by signature");
    assert_eq!(drawing.model.len(), by_sig.model.len());

    // Japanese layer names, frozen/locked flags, and linetype definitions
    assert!(drawing.layer("壁").is_some(), "Japanese layer name preserved");
    assert!(drawing.layer("非表示レイヤ").is_some_and(|l| l.frozen), "hidden JWW layer is frozen");
    assert!(drawing.layer("ロックレイヤ").is_some_and(|l| l.locked), "protected JWW layer is locked");
    assert!(drawing.linetype("JWW_DASHED1").is_some(), "dashed linetype registered");

    // Japanese block name and block definition
    let blk = drawing.block("建具シンボル").expect("Japanese block preserved");
    assert_eq!(blk.entities.len(), 1);

    // Check Japanese text without mojibake or \U+ escaping
    let texts: Vec<&Text> = drawing
        .model
        .iter()
        .filter_map(|e| match &e.kind {
            EntityKind::Text(t) => Some(t),
            _ => None,
        })
        .collect();
    assert!(texts.iter().any(|t| t.value == "平面図 日本語テスト 100mm"), "Japanese text intact: {texts:?}");
    assert!(texts.iter().any(|t| t.value == "5000"), "dimension text preserved");

    // Check MS Gothic mapped to TrueType family name CADCraft resolves
    let style = drawing.text_style("ＭＳ ゴシック").expect("text style created");
    assert_eq!(style.font, "MS Gothic");

    // Check geometry types present
    assert!(drawing.model.iter().any(|e| matches!(e.kind, EntityKind::Circle(_))));
    assert!(drawing.model.iter().any(|e| matches!(e.kind, EntityKind::Arc(_))));
    assert!(drawing.model.iter().any(|e| matches!(e.kind, EntityKind::Ellipse(_))));
    assert!(drawing.model.iter().any(|e| matches!(e.kind, EntityKind::Insert(_))));

    // Solid preserves inline RGB COLORREF (0x00FF8040 -> R=0x40, G=0x80, B=0xFF)
    let solid_color = drawing.model.iter().find_map(|e| matches!(e.kind, EntityKind::Solid(_)).then_some(e.common.color)).expect("solid entity");
    assert_eq!(solid_color, Color::True(Rgb(0x40, 0x80, 0xFF)));

    // Ring circle solid becomes a 2-loop solid Hatch
    let ring = drawing
        .model
        .iter()
        .find_map(|e| match &e.kind {
            EntityKind::Hatch(h) if h.solid => Some(h),
            _ => None,
        })
        .expect("circle solid hatch");
    assert_eq!(ring.loops.len(), 2, "ring has outer + inner loops");

    // Dimension auxiliary lines were imported as lines (base 3 lines + 1 dim line + 2 aux lines = 6)
    let line_count = drawing.model.iter().filter(|e| matches!(e.kind, EntityKind::Line(_))).count();
    assert_eq!(line_count, 6);
}

#[test]
fn jww_write_roundtrip_and_reports_omissions() {
    let mut d = Drawing::new_metric();
    d.layers.push(Layer { name: "躯体".into(), color: Color::Index(3), ..Layer::default() });

    let mut blk = DocBlock::new("柱記号");
    let bh = d.new_handle();
    blk.entities.push(Entity { handle: bh, common: Common::default(), kind: EntityKind::Circle(Circle { center: Vec3::ZERO, radius: 5.0 }) });
    d.blocks.insert("柱記号".into(), std::sync::Arc::new(blk));

    let wall_common = Common { layer: "躯体".into(), color: Color::Index(1), ..Common::default() };
    d.add(&Space::Model, wall_common.clone(), EntityKind::Line(Line { a: Vec3::ZERO, b: Vec3::new(120.0, 0.0, 0.0) })).unwrap();
    d.add(&Space::Model, wall_common.clone(), EntityKind::Circle(Circle { center: Vec3::new(30.0, 30.0, 0.0), radius: 10.0 })).unwrap();
    d.add(&Space::Model, wall_common.clone(), EntityKind::Arc(DocArc { center: Vec3::new(60.0, 30.0, 0.0), radius: 10.0, start: 0.2, end: 1.8 }))
        .unwrap();
    d.add(
        &Space::Model,
        wall_common.clone(),
        EntityKind::Ellipse(Ellipse { center: Vec3::new(90.0, 30.0, 0.0), major: Vec3::new(12.0, 0.0, 0.0), ratio: 0.5, start: 0.0, end: 2.0 * PI }),
    )
    .unwrap();
    d.add(&Space::Model, wall_common.clone(), EntityKind::Point(Point { p: Vec3::new(10.0, 10.0, 0.0), angle: 0.0 })).unwrap();
    d.add(
        &Space::Model,
        wall_common.clone(),
        EntityKind::LwPolyline(LwPolyline {
            vertices: vec![
                PolyVertex::new(Vec2::new(0.0, 0.0)),
                PolyVertex::with_bulge(Vec2::new(20.0, 0.0), 0.5),
                PolyVertex::new(Vec2::new(20.0, 20.0)),
            ],
            closed: false,
            const_width: 0.0,
            elevation: 0.0,
            plinegen: false,
        }),
    )
    .unwrap();
    d.add(
        &Space::Model,
        wall_common.clone(),
        EntityKind::Text(Text {
            insert: Vec3::new(10.0, -10.0, 0.0),
            align_pt: None,
            height: 4.0,
            value: "書き出し確認".into(),
            rotation: 0.0,
            width_factor: 1.0,
            oblique: 0.0,
            style: "Standard".into(),
            halign: HAlign::Left,
            valign: VAlign::Baseline,
            backwards: false,
            upside_down: false,
        }),
    )
    .unwrap();
    d.add(
        &Space::Model,
        wall_common.clone(),
        EntityKind::MText(MText {
            insert: Vec3::new(10.0, -25.0, 0.0),
            height: 3.0,
            width: 50.0,
            attach: 1,
            rotation: 0.0,
            style: "Standard".into(),
            contents: "一行目\\P二行目".into(),
            line_spacing: 1.0,
            line_spacing_exact: false,
            columns: None,
            background: None,
        }),
    )
    .unwrap();
    d.add(
        &Space::Model,
        wall_common.clone(),
        EntityKind::Solid(Solid {
            corners: [Vec3::new(0.0, 40.0, 0.0), Vec3::new(10.0, 40.0, 0.0), Vec3::new(0.0, 50.0, 0.0), Vec3::new(10.0, 50.0, 0.0)],
        }),
    )
    .unwrap();
    d.add(
        &Space::Model,
        wall_common.clone(),
        EntityKind::Hatch(Hatch {
            pattern: "ANSI31".into(),
            solid: false,
            loops: vec![HatchLoop {
                vertices: vec![
                    PolyVertex::new(Vec2::new(20.0, 40.0)),
                    PolyVertex::new(Vec2::new(30.0, 40.0)),
                    PolyVertex::new(Vec2::new(30.0, 50.0)),
                    PolyVertex::new(Vec2::new(20.0, 50.0)),
                ],
                outer: true,
                boundary_flags: None,
                sources: Vec::new(),
            }],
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
    )
    .unwrap();
    d.add(
        &Space::Model,
        wall_common.clone(),
        EntityKind::Insert(Insert { block: "柱記号".into(), insert: Vec3::new(50.0, 50.0, 0.0), ..Insert::default() }),
    )
    .unwrap();
    // Unsupported entity (RAY) and paper-space entity must produce warnings, not silent loss.
    d.add(&Space::Model, wall_common.clone(), EntityKind::Ray(RayLine { base: Vec3::ZERO, dir: Vec3::new(1.0, 0.0, 0.0) })).unwrap();
    d.add(&Space::Paper("Layout1".into()), Common::default(), EntityKind::Line(Line { a: Vec3::ZERO, b: Vec3::new(10.0, 0.0, 0.0) })).unwrap();

    let (bytes, notes) = cadcraft_io::write_framed_noted(&d, "out.jww", None).expect("write jww");
    assert!(bytes.starts_with(b"JwwData."));
    assert!(notes.iter().any(|n| n.contains("RAY")), "unsupported RAY noted: {notes:?}");
    assert!(notes.iter().any(|n| n.contains("paper-space")), "paper space noted: {notes:?}");
    assert!(notes.iter().any(|n| n.contains("hatch")), "hatch approximation noted: {notes:?}");

    // Read the written JWW back and verify key content survived round-trip.
    let back = cadcraft_io::read(&bytes, "out.jww").expect("re-read written jww");
    assert!(back.layer("躯体").is_some());
    assert!(back.block("柱記号").is_some());
    let texts: Vec<String> = back
        .model
        .iter()
        .filter_map(|e| match &e.kind {
            EntityKind::Text(t) => Some(t.value.clone()),
            _ => None,
        })
        .collect();
    assert!(texts.contains(&"書き出し確認".to_string()), "single-line Japanese text survived: {texts:?}");
    assert!(texts.contains(&"一行目".to_string()) && texts.contains(&"二行目".to_string()), "MTEXT lines survived: {texts:?}");
    let single = back
        .model
        .iter()
        .find_map(|e| match &e.kind {
            EntityKind::Text(t) if t.value == "書き出し確認" => Some(t),
            _ => None,
        })
        .expect("single-line Japanese text");
    assert!((single.height - 4.0).abs() < 1e-4, "CADCraft->JWW->CADCraft keeps text height: got {}", single.height);
    let mline = back
        .model
        .iter()
        .find_map(|e| match &e.kind {
            EntityKind::Text(t) if t.value == "一行目" => Some(t),
            _ => None,
        })
        .expect("MTEXT first line");
    assert!((mline.height - 3.0).abs() < 1e-4, "CADCraft->JWW->CADCraft keeps MTEXT height: got {}", mline.height);
}

#[test]
fn jww_text_metrics_convert_em_to_cap_height_and_roundtrip() {
    let mut doc = JwwWriteDocument::default();

    let cases: [(&str, &str, f64, f64, f64, f64); 4] = [
        ("塗装色", "ＭＳ ゴシック", 30.8, 30.8, 92.4, 0.0),
        ("柳井電機工業株式会社", "ＭＳ ゴシック", 23.1, 23.1, 231.0, -50.0),
        ("SUS304 2.0t", "ＭＳ ゴシック", 2.4, 3.0, 13.2, -80.0),
        ("5000", "標準ベクトル", 2.5, 2.5, 5.0, -100.0),
    ];

    for (content, font_name, size_x, size_y, intended, y) in cases {
        let t = doc.add_text(Coord2D::new(0.0, y), Coord2D::new(intended, y), content);
        t.size_x = size_x;
        t.size_y = size_y;
        t.font_name = font_name.into();
    }

    let jww_in = to_jww_bytes(&doc).expect("valid jww input");
    let drawing = cadcraft_io::read(&jww_in, "metrics.jww").expect("read jww");

    for (content, _font_name, _size_x, size_y, intended, _y) in cases {
        let text = drawing
            .model
            .iter()
            .find_map(|e| match &e.kind {
                EntityKind::Text(t) if t.value == content => Some(t),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing text {content}"));
        let style_font = drawing.text_style(&text.style).map(|s| s.font.as_str()).unwrap_or("");
        let resolved = cadcraft_fonts::TextFont::resolve(style_font);
        let rendered_w = cadcraft_fonts::text_width(&resolved, &text.value, text.height, text.width_factor);
        assert!(
            (rendered_w - intended).abs() < 1e-2,
            "rendered width for {content:?} should match JWW end-start ({intended}), got {rendered_w} (height={}, wf={})",
            text.height,
            text.width_factor
        );
        if let cadcraft_fonts::TextFont::Outline(ref face) = resolved {
            let ratio = cadcraft_fonts::ttf::cap_ratio(face).expect("valid cap ratio");
            let expected_h = size_y * ratio;
            assert!((text.height - expected_h).abs() < 1e-4, "cap-height conversion for {content:?}: expected {expected_h}, got {}", text.height);
        }
    }

    // Roundtrip: JWW -> CADCraft -> JWW must keep Jw_cad size_y, size_x, and span intact.
    let (jww_out, _notes) = cadcraft_io::write_framed_noted(&drawing, "metrics_out.jww", None).expect("write jww");
    let parsed_out = ezjww_core::parse_document(&jww_out).expect("parse roundtripped jww");
    for (content, _font_name, size_x, size_y, intended, _y) in cases {
        let out_text = parsed_out
            .entities
            .iter()
            .find_map(|e| match e {
                JwwEntity::Text(t) if t.content == content => Some(t),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing roundtripped JWW text {content}"));
        let out_span = (out_text.end_x - out_text.start_x).hypot(out_text.end_y - out_text.start_y);
        assert!((out_text.size_y - size_y).abs() < 1e-3, "roundtrip size_y for {content:?}: expected {size_y}, got {}", out_text.size_y);
        assert!((out_text.size_x - size_x).abs() < 1e-3, "roundtrip size_x for {content:?}: expected {size_x}, got {}", out_text.size_x);
        assert!((out_span - intended).abs() < 1e-2, "roundtrip span for {content:?}: expected {intended}, got {out_span}");
    }
}

#[test]
fn jww_justified_japanese_text_stays_centered_after_roundtrip() {
    use cadcraft_fonts::{Align as FontAlign, TextFont, TextParams, VAlign as FontVAlign};

    let mut d = Drawing::new_metric();
    let cases: [(&str, f64, f64, f64, f64, HAlign, VAlign); 6] = [
        ("ルータ(RTX830)", 100.0, 50.0, 3.0, 0.0, HAlign::Center, VAlign::Middle),
        ("9号放水門 安全設備図", 210.0, 150.0, 5.0, 0.0, HAlign::Center, VAlign::Middle),
        ("下部中央テスト", 100.0, 20.0, 3.0, 0.0, HAlign::Center, VAlign::Bottom),
        ("左中央テスト", 20.0, 50.0, 3.0, 0.0, HAlign::Left, VAlign::Middle),
        ("右中央テスト", 180.0, 50.0, 3.0, 0.0, HAlign::Right, VAlign::Middle),
        ("回転中央テスト", 50.0, 120.0, 3.0, PI / 2.0, HAlign::Center, VAlign::Middle),
    ];
    for &(label, x, y, h, rot, halign, valign) in &cases {
        d.add(
            &Space::Model,
            Common::default(),
            EntityKind::Text(Text {
                insert: Vec3::new(x, y, 0.0),
                align_pt: Some(Vec3::new(x, y, 0.0)),
                height: h,
                value: label.into(),
                rotation: rot,
                width_factor: 1.0,
                oblique: 0.0,
                style: "Standard".into(),
                halign,
                valign,
                backwards: false,
                upside_down: false,
            }),
        )
        .unwrap();
    }
    // Also verify centered MTEXT (attach = 5: Middle-Center).
    d.add(
        &Space::Model,
        Common::default(),
        EntityKind::MText(MText {
            insert: Vec3::new(150.0, 80.0, 0.0),
            height: 3.0,
            width: 60.0,
            attach: 5,
            rotation: 0.0,
            style: "Standard".into(),
            contents: "中央MTEXT".into(),
            line_spacing: 1.0,
            line_spacing_exact: false,
            columns: None,
            background: None,
        }),
    )
    .unwrap();

    let (bytes, _notes) = cadcraft_io::write_framed_noted(&d, "justified.jww", None).expect("write justified jww");
    let back = cadcraft_io::read(&bytes, "justified.jww").expect("re-read justified jww");

    let text_box_center = |drawing: &Drawing, t: &Text| -> Vec2 {
        let font_name = drawing.text_style(&t.style).map(|s| s.font.as_str()).unwrap_or("");
        let font = TextFont::resolve(font_name);
        let (h, v) = (
            match t.halign {
                HAlign::Left => FontAlign::Left,
                HAlign::Center => FontAlign::Center,
                HAlign::Right => FontAlign::Right,
                HAlign::Aligned => FontAlign::Aligned,
                HAlign::Middle => FontAlign::Middle,
                HAlign::Fit => FontAlign::Fit,
            },
            match t.valign {
                VAlign::Baseline => FontVAlign::Baseline,
                VAlign::Bottom => FontVAlign::Bottom,
                VAlign::Middle => FontVAlign::Middle,
                VAlign::Top => FontVAlign::Top,
            },
        );
        let params = TextParams {
            insert: t.insert.xy(),
            align_pt: t.align_pt.map(|p| p.xy()),
            height: t.height,
            rotation: t.rotation,
            width_factor: t.width_factor,
            oblique: t.oblique,
            h,
            v,
            backwards: t.backwards,
            upside_down: t.upside_down,
        };
        let start = cadcraft_fonts::baseline_start(&font, &t.value, &params);
        let w = cadcraft_fonts::text_width(&font, &t.value, t.height, t.width_factor);
        let mid_local = Vec2::new(w * 0.5, t.height * 0.5).rotate(t.rotation);
        start + mid_local
    };

    for &(label, x, y, h, rot, halign, valign) in &cases {
        let orig = d
            .model
            .iter()
            .find_map(|e| match &e.kind {
                EntityKind::Text(t) if t.value == label => Some(t),
                _ => None,
            })
            .expect("orig text");
        let reloaded = back
            .model
            .iter()
            .find_map(|e| match &e.kind {
                EntityKind::Text(t) if t.value == label => Some(t),
                _ => None,
            })
            .expect("reloaded text");

        let reloaded_font = TextFont::resolve(back.text_style(&reloaded.style).map(|s| s.font.as_str()).unwrap_or(""));
        let reloaded_w = cadcraft_fonts::text_width(&reloaded_font, &reloaded.value, reloaded.height, reloaded.width_factor);
        let reloaded_center = text_box_center(&back, reloaded);

        match (halign, valign) {
            (HAlign::Center, VAlign::Middle) => {
                // Visual center must match target (x, y) and pre-save center within 0.5 mm.
                let orig_center = text_box_center(&d, orig);
                assert!(
                    (orig_center.x - x).abs() < 1e-6 && (orig_center.y - y).abs() < 1e-6,
                    "{label}: pre-save center expected ({x}, {y}), got {orig_center:?}"
                );
                assert!(
                    (reloaded_center.x - x).abs() < 0.5 && (reloaded_center.y - y).abs() < 0.5,
                    "{label} (rot={rot:.2}): reloaded center {reloaded_center:?} drifted from ({x}, {y})"
                );
            }
            (HAlign::Center, VAlign::Bottom) => {
                assert!((reloaded_center.x - x).abs() < 0.5, "{label}: BC horizontal center {} drifted from {x}", reloaded_center.x);
                assert!(reloaded.insert.y > y, "{label}: BC baseline {} should sit above bottom anchor {y}", reloaded.insert.y);
            }
            (HAlign::Left, VAlign::Middle) => {
                assert!(
                    (reloaded.insert.x - x).abs() < 0.5 && (reloaded_center.y - y).abs() < 0.5,
                    "{label}: ML left/middle ({}, {}) drifted from ({x}, {y})",
                    reloaded.insert.x,
                    reloaded_center.y
                );
            }
            (HAlign::Right, VAlign::Middle) => {
                let right_x = reloaded.insert.x + reloaded_w;
                assert!(
                    (right_x - x).abs() < 0.5 && (reloaded_center.y - y).abs() < 0.5,
                    "{label}: MR right/middle ({right_x}, {}) drifted from ({x}, {y})",
                    reloaded_center.y
                );
            }
            _ => {}
        }
        assert!((reloaded.height - h).abs() < 1e-3, "{label}: height changed from {h} to {}", reloaded.height);
    }

    let mtext_reloaded = back
        .model
        .iter()
        .find_map(|e| match &e.kind {
            EntityKind::Text(t) if t.value == "中央MTEXT" => Some(t),
            _ => None,
        })
        .expect("reloaded centered MTEXT");
    let mtext_center = text_box_center(&back, mtext_reloaded);
    assert!((mtext_center.x - 150.0).abs() < 0.5 && (mtext_center.y - 80.0).abs() < 0.5, "MC MTEXT center {mtext_center:?} drifted from (150, 80)");
}

#[test]
fn jww_invalid_bytes_return_format_error() {
    let err = cadcraft_io::read(b"not a jww file", "broken.jww").unwrap_err();
    assert!(err.to_string().contains("JWW"), "{err}");
}

#[test]
fn jww_paper_size_preserved_and_pdf_lineweights_scale_with_sheet() {
    let mut jww = JwwWriteDocument::default();
    jww.options.paper_size = 1; // ISO A1 (841 x 594 mm landscape)
    let ln = jww.add_line(Coord2D::new(-400.0, -270.0), Coord2D::new(400.0, 270.0));
    ln.base.pen_width = 50; // 0.50 mm (1/100 mm SXF entity width, even in default Dot header)
    let sxf_ln = jww.add_line(Coord2D::new(-400.0, 0.0), Coord2D::new(400.0, 0.0));
    sxf_ln.base.pen_color = 101; // SXF extended pen 101 (template width = 18 -> 0.18 mm, not 18 dots)
    sxf_ln.base.pen_width = 0;
    let bytes = to_jww_bytes(&jww).expect("serialize A1 JWW");

    let d = cadcraft_io::read(&bytes, "sheet_a1.jww").expect("read A1 JWW");
    let lws: Vec<_> = d.model.iter().map(|e| e.common.lineweight).collect();
    assert_eq!(
        lws,
        vec![cadcraft_doc::Lineweight::Mm100(50), cadcraft_doc::Lineweight::Mm100(18)],
        "expected 0.50 mm and 0.18 mm SXF lineweights without 300-dpi dot inflation"
    );

    // 1. Default model-space PDF plot uses the JWW header's A1 landscape sheet (841 x 594 mm).
    let pdf_a1 = crate::pdf_read::read(
        &cadcraft_io::plotter::plot(&d, &Space::Model, &serde_json::json!({"compress": false})).unwrap(),
    );
    let pt_per_mm = 72.0 / 25.4;
    let [_, _, w_pt, h_pt] = pdf_a1.pages[0].media;
    assert!(
        ((w_pt - 841.0 * pt_per_mm).abs() < 0.5 && (h_pt - 594.0 * pt_per_mm).abs() < 0.5),
        "expected A1 landscape media box, got {w_pt} x {h_pt} pt"
    );

    // Extract first `w` (stroke width) operator value from uncompressed PDF content stream.
    let first_stroke_pt = |content: &str| -> f64 {
        let tokens: Vec<&str> = content.split_whitespace().collect();
        for win in tokens.windows(2) {
            if win[1] == "w"
                && let Ok(val) = win[0].parse::<f64>()
                && val > 0.05
            {
                return val;
            }
        }
        panic!("no stroke width operator found in PDF content: {content}");
    };

    let lw_a1 = first_stroke_pt(pdf_a1.content());
    let expected_a1_pt = 0.50 * pt_per_mm;
    assert!((lw_a1 - expected_a1_pt).abs() < 0.05, "A1 stroke pt {lw_a1} vs {expected_a1_pt}");

    // 2. Plotting the A1 JWW onto A3 scales lineweight proportionally (~420/841 = 0.4994x).
    let pdf_a3_scaled = crate::pdf_read::read(
        &cadcraft_io::plotter::plot(
            &d,
            &Space::Model,
            &serde_json::json!({"paper": "A3", "landscape": true, "compress": false}),
        )
        .unwrap(),
    );
    let lw_a3_scaled = first_stroke_pt(pdf_a3_scaled.content());
    let expected_a3_pt = expected_a1_pt * (297.0 / 594.0);
    assert!(
        (lw_a3_scaled - expected_a3_pt).abs() < 0.05,
        "A3 scaled stroke pt {lw_a3_scaled} vs {expected_a3_pt}"
    );

    // 3. Explicit `scaleLineweights: false` preserves physical 0.50 mm width on A3.
    let pdf_a3_fixed = crate::pdf_read::read(
        &cadcraft_io::plotter::plot(
            &d,
            &Space::Model,
            &serde_json::json!({"paper": "A3", "landscape": true, "scaleLineweights": false, "compress": false}),
        )
        .unwrap(),
    );
    let lw_a3_fixed = first_stroke_pt(pdf_a3_fixed.content());
    assert!((lw_a3_fixed - expected_a1_pt).abs() < 0.05, "A3 unscaled stroke pt {lw_a3_fixed} vs {expected_a1_pt}");
}
