use std::process::Command;

#[test]
fn cli_reads_writes_and_converts_jww() {
    let dir = std::env::temp_dir().join(format!("cc-cli-jww-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let jww_path = dir.join("sample.jww");
    let dxf_path = dir.join("converted.dxf");
    let png_path = dir.join("preview.png");

    // 1. Create a drawing via CLI commands and save as JWW
    let run = Command::new(env!("CARGO_BIN_EXE_cadcraft-cli"))
        .args([
            "run",
            "--metric",
            "--cmd",
            r#"line {"points":[[0,0],[100,0]]}"#,
            "--cmd",
            r#"circle {"center":[50,25],"radius":15}"#,
            "--cmd",
            r#"text {"at":[10,5],"height":4,"text":"日本語CLIテスト"}"#,
            "--save",
            jww_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(run.status.success(), "run --save jww failed: {}", String::from_utf8_lossy(&run.stderr));
    let raw = std::fs::read(&jww_path).unwrap();
    assert!(raw.starts_with(b"JwwData."));

    // 2. Inspect the JWW file via `cadcraft-cli info`
    let info = Command::new(env!("CARGO_BIN_EXE_cadcraft-cli")).args(["info", jww_path.to_str().unwrap()]).output().unwrap();
    assert!(info.status.success(), "info jww failed: {}", String::from_utf8_lossy(&info.stderr));
    let summary: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
    assert!(summary["entityCount"].as_u64().unwrap_or(0) >= 3, "expected at least 3 entities: {summary}");

    // 3. Convert JWW -> DXF and JWW -> PNG
    let to_dxf =
        Command::new(env!("CARGO_BIN_EXE_cadcraft-cli")).args(["convert", jww_path.to_str().unwrap(), dxf_path.to_str().unwrap()]).output().unwrap();
    assert!(to_dxf.status.success(), "convert jww->dxf failed: {}", String::from_utf8_lossy(&to_dxf.stderr));
    let dxf_text = std::fs::read_to_string(&dxf_path).unwrap();
    assert!(dxf_text.contains("日本語CLIテスト") || dxf_text.contains("LINE"), "DXF output missing content");

    let to_png =
        Command::new(env!("CARGO_BIN_EXE_cadcraft-cli")).args(["convert", jww_path.to_str().unwrap(), png_path.to_str().unwrap()]).output().unwrap();
    assert!(to_png.status.success(), "convert jww->png failed: {}", String::from_utf8_lossy(&to_png.stderr));
    let png = std::fs::read(&png_path).unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mcp_execute_batch_undo_and_jww_centered_text_roundtrip() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let dir = std::env::temp_dir().join(format!("cc-cli-jww-mcp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let jww_path = dir.join("centered.jww");

    let mut child = Command::new(env!("CARGO_BIN_EXE_cadcraft-cli"))
        .args(["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cadcraft-cli mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    let mut call_mcp = |id: u64, method: &str, params: serde_json::Value| -> serde_json::Value {
        let req = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    call_mcp(1, "initialize", serde_json::json!({"protocolVersion": "2025-06-18"}));

    let mut call_tool = |id: u64, name: &str, args: serde_json::Value| -> serde_json::Value {
        let resp = call_mcp(id, "tools/call", serde_json::json!({"name": name, "arguments": args}));
        let c = &resp["result"]["content"][0];
        assert_ne!(resp["result"]["isError"], serde_json::json!(true), "{name} failed: {resp}");
        if c["type"] == "text" { serde_json::from_str(c["text"].as_str().unwrap()).unwrap_or(serde_json::Value::Null) } else { c.clone() }
    };

    // 1. Batch-draw 60 elements (layer + 35 lines + 25 texts) and undo all with 1 undo.
    let mut batch = vec![serde_json::json!({"command": "layer.new", "params": {"name": "D-TTL", "current": true}})];
    for i in 0..35 {
        let y = f64::from(i) * 4.0;
        batch.push(serde_json::json!({"command": "line", "params": {"points": [[0.0, y], [120.0, y]]}}));
    }
    for i in 0..25 {
        let y = f64::from(i) * 4.0 + 2.0;
        batch.push(serde_json::json!({"command": "text", "params": {"at": [60.0, y], "text": format!("項目{i}"), "height": 2.5, "justify": "MC"}}));
    }

    let t0 = std::time::Instant::now();
    let batch_res = call_tool(2, "execute_batch", serde_json::json!({"commands": batch, "stop_on_error": true}));
    let elapsed = t0.elapsed();
    assert_eq!(batch_res["executed"], 61);
    assert!(elapsed.as_secs_f64() < 1.0, "61-command MCP execute_batch took {elapsed:?}");
    assert_eq!(call_tool(3, "inspect_drawing", serde_json::json!({"entities": false}))["entityCount"], 60);

    // Single undo removes all 60 entities.
    call_tool(4, "execute", serde_json::json!({"command": "undo"}));
    assert_eq!(call_tool(5, "inspect_drawing", serde_json::json!({"entities": false}))["entityCount"], 0);

    // 2. Place centered Japanese text inside boxes with justify: "MC", save as JWW, reload, and verify <= 0.5mm center error.
    call_tool(
        6,
        "execute_batch",
        serde_json::json!({
            "commands": [
                {"command": "rectang", "params": {"p1": [70, 40], "p2": [130, 60]}},
                {"command": "text", "params": {"at": [100, 50], "text": "ルータ(RTX830)", "height": 3.0, "justify": "MC"}},
                {"command": "rectang", "params": {"p1": [150, 90], "p2": [270, 110]}},
                {"command": "text", "params": {"at": [210, 100], "text": "9号放水門 安全設備図", "height": 5.0, "justify": "MC"}}
            ]
        }),
    );
    call_tool(7, "save", serde_json::json!({"path": jww_path.to_str().unwrap()}));
    call_tool(8, "open", serde_json::json!({"path": jww_path.to_str().unwrap()}));

    // Render after reload to confirm visual rendering succeeds.
    let img = call_tool(9, "render", serde_json::json!({"width": 800, "height": 400}));
    assert_eq!(img["type"], "image");
    assert!(img["data"].as_str().is_some_and(|d| d.len() > 200));

    // Verify reloaded JWW text centers match target box centers within 0.5 mm (both cap-box and rendered ink).
    let raw = std::fs::read(&jww_path).unwrap();
    assert!(raw.starts_with(b"JwwData."));
    let reloaded = cadcraft_io::read(&raw, "centered.jww").unwrap();
    for (label, cx, cy) in [("ルータ(RTX830)", 100.0_f64, 50.0_f64), ("9号放水門 安全設備図", 210.0_f64, 100.0_f64)] {
        let doc_t = reloaded
            .model
            .iter()
            .find_map(|e| match &e.kind {
                cadcraft_engine::doc::EntityKind::Text(t) if t.value == label => Some(t),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing reloaded JWW text {label}"));
        // Baseline must be below box center by half cap height (not sitting at cy).
        assert!(doc_t.insert.y < cy, "{label}: reloaded baseline Y {} should be below center {cy}", doc_t.insert.y);
        let font_name = reloaded.text_style(&doc_t.style).map(|s| s.font.as_str()).unwrap_or("");
        let font = cadcraft_engine::fonts::TextFont::resolve(font_name);
        let w = cadcraft_engine::fonts::text_width(&font, &doc_t.value, doc_t.height, doc_t.width_factor);
        let actual_cx = doc_t.insert.x + w * 0.5;
        let actual_cy = doc_t.insert.y + doc_t.height * 0.5;
        assert!(
            (actual_cx - cx).abs() < 0.5 && (actual_cy - cy).abs() < 0.5,
            "{label}: reloaded rendered center ({actual_cx:.3}, {actual_cy:.3}) drifted from ({cx}, {cy})"
        );
    }

    drop(stdin);
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}
