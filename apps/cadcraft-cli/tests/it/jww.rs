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
