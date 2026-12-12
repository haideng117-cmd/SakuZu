use std::sync::Arc;

use cadcraft_color::{Color, Rgb};
use cadcraft_doc::{
    Arc as DocArc, Block, Circle, Common, Drawing, Entity, EntityKind, HAlign, Hatch, HatchLoop, Insert, Line, Lineweight, LwPolyline, Space, Text,
    VAlign,
};
use cadcraft_geom::{PolyVertex, Vec2, Vec3};
use cadcraft_io::{read_sfc, write_sfc_noted};

#[test]
fn sfc_roundtrip_primitives_text_blocks_and_fills() {
    let mut d = Drawing::new_metric();
    let layer_common = Common {
        layer: "D-OBJ".into(),
        color: Color::True(Rgb(255, 0, 0)),
        linetype: "Continuous".into(),
        lineweight: Lineweight::Mm100(25),
        ..Common::default()
    };

    d.ensure_layer("D-OBJ");
    d.add(&Space::Model, layer_common.clone(), EntityKind::Line(Line { a: Vec3::new(0.0, 0.0, 0.0), b: Vec3::new(100.0, 50.0, 0.0) })).unwrap();
    d.add(&Space::Model, layer_common.clone(), EntityKind::Circle(Circle { center: Vec3::new(20.0, 30.0, 0.0), radius: 12.5 })).unwrap();
    d.add(
        &Space::Model,
        layer_common.clone(),
        EntityKind::Arc(DocArc { center: Vec3::new(50.0, 50.0, 0.0), radius: 10.0, start: 0.0, end: std::f64::consts::FRAC_PI_2 }),
    )
    .unwrap();
    d.add(
        &Space::Model,
        layer_common.clone(),
        EntityKind::LwPolyline(LwPolyline {
            vertices: vec![PolyVertex::new(Vec2::new(0.0, 0.0)), PolyVertex::new(Vec2::new(10.0, 0.0)), PolyVertex::new(Vec2::new(10.0, 10.0))],
            closed: true,
            const_width: 0.0,
            elevation: 0.0,
            plinegen: false,
        }),
    )
    .unwrap();
    d.add(
        &Space::Model,
        layer_common.clone(),
        EntityKind::Text(Text {
            insert: Vec3::new(50.0, 25.0, 0.0),
            align_pt: Some(Vec3::new(50.0, 25.0, 0.0)),
            height: 3.5,
            value: "放水門テスト".into(),
            rotation: 0.0,
            width_factor: 1.0,
            oblique: 0.0,
            style: "Standard".into(),
            halign: HAlign::Center,
            valign: VAlign::Middle,
            backwards: false,
            upside_down: false,
        }),
    )
    .unwrap();
    d.add(
        &Space::Model,
        layer_common.clone(),
        EntityKind::Hatch(Hatch {
            pattern: "SOLID".into(),
            solid: true,
            loops: vec![HatchLoop {
                vertices: vec![
                    PolyVertex::new(Vec2::new(0.0, 0.0)),
                    PolyVertex::new(Vec2::new(5.0, 0.0)),
                    PolyVertex::new(Vec2::new(5.0, 5.0)),
                    PolyVertex::new(Vec2::new(0.0, 5.0)),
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

    // Add a block and insert it.
    let mut blk = Block::new("SYM_GATE");
    let h = d.new_handle();
    blk.entities.push(Entity {
        handle: h,
        common: layer_common.clone(),
        kind: EntityKind::Line(Line { a: Vec3::new(-5.0, 0.0, 0.0), b: Vec3::new(5.0, 0.0, 0.0) }),
    });
    d.blocks.insert("SYM_GATE".into(), Arc::new(blk));
    d.add(
        &Space::Model,
        layer_common,
        EntityKind::Insert(Insert {
            block: "SYM_GATE".into(),
            insert: Vec3::new(80.0, 40.0, 0.0),
            scale: Vec3::new(1.0, 1.0, 1.0),
            rotation: 0.0,
            ..Insert::default()
        }),
    )
    .unwrap();

    let (bytes, notes) = write_sfc_noted(&d).expect("write_sfc_noted");
    assert!(notes.is_empty(), "unexpected notes: {notes:?}");
    let reloaded = read_sfc(&bytes).expect("read_sfc");

    assert!(reloaded.layer("D-OBJ").is_some(), "layer D-OBJ preserved");
    assert!(reloaded.block("SYM_GATE").is_some(), "block SYM_GATE preserved");
    assert_eq!(reloaded.model.len(), d.model.len(), "entity count preserved");

    let text = reloaded.model.iter().find_map(|e| match &e.kind {
        EntityKind::Text(t) => Some(t),
        _ => None,
    });
    let text = text.expect("text entity preserved");
    assert_eq!(text.value, "放水門テスト");
    assert_eq!(text.halign, HAlign::Center);
    assert_eq!(text.valign, VAlign::Middle);
}
