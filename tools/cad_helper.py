#!/usr/bin/env python3
"""CADCraft CLI, style-preset & review helper for cadcraft-drafting skill.

Subcommands:
  inspect        Inspect one or more DXF/DWG/JWW files or folders in parallel.
  lint           Zero-token geometry & style lint (text overlap, text/line clash,
                 height/style uniformity, frame overflow, duplicate lines).
  auto-layer     Automatically classify or remap messy/flat layers (PDF imports, Layer 0,
                 JWW/vendor layers) into standard role-based layers (`D-FRAME`, `D-DIM`, etc.).
  profile        View, initialize, or adjust `.cadcraft-profile.json` style settings.
  style-preview  Generate a 1-page visual comparison sheet of 3 presets on a drawing
                 (or zoomed detail window) so the user can choose by sight.
  convert        Batch-convert or plot CAD files with profile/preset styling applied.
  compare-pdf    Build a clean Side-by-Side Before/After redline review PDF
                 (untouched white renders + dashed callout boxes + numbered badges + table).
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import copy
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from typing import Any

CAD_EXTS = {".jww", ".dxf", ".dwg"}
PROFILE_FILENAME = ".cadcraft-profile.json"

PRESETS: dict[str, dict[str, Any]] = {
    "jww-standard": {
        "preset": "jww-standard",
        "label": "公共JWW標準 (JWWペン色維持・細部潰れ防止)",
        "color_mode": "preserve",  # preserve | mono | accent-red
        "lineweights": True,
        "lw_scale": 1.0,
        "lw_mm": {
            "frame": 0.25,
            "object": 0.18,
            "accent": 0.25,
            "dim": 0.09,
            "text": 0.13,
        },
        "accent_layers": [],
        "paper": "auto",  # auto | A1 | A2 | A3 | A4
        "render_width": 2800,
    },
    "crisp-mono": {
        "preset": "crisp-mono",
        "label": "極細モノクロ (細部最優先・シーケンス/密集図向け)",
        "color_mode": "mono",
        "lineweights": True,
        "lw_scale": 1.0,
        "lw_mm": {
            "frame": 0.18,
            "object": 0.11,
            "accent": 0.15,
            "dim": 0.05,
            "text": 0.09,
        },
        "accent_layers": [],
        "paper": "auto",
        "render_width": 3200,
    },
    "accent-red": {
        "preset": "accent-red",
        "label": "黒ベース＋赤強調 (完成図の朱書き・新設範囲明示)",
        "color_mode": "accent-red",
        "lineweights": True,
        "lw_scale": 1.0,
        "lw_mm": {
            "frame": 0.18,
            "object": 0.11,
            "accent": 0.25,
            "dim": 0.07,
            "text": 0.09,
        },
        "accent_layers": [],
        "paper": "auto",
        "render_width": 2800,
    },
    "jis-cad": {
        "preset": "jis-cad",
        "label": "標準製図メリハリ (新規作図・三面図/据付図向け)",
        "color_mode": "mono",
        "lineweights": True,
        "lw_scale": 1.0,
        "lw_mm": {
            "frame": 0.35,
            "object": 0.25,
            "accent": 0.25,
            "dim": 0.09,
            "text": 0.13,
        },
        "accent_layers": [],
        "paper": "auto",
        "render_width": 2800,
    },
}

# Standard CAD lineweights (mm) supported cleanly by DXF/DWG/CADCraft
VALID_LW_MM = [
    0.00, 0.05, 0.09, 0.13, 0.15, 0.18, 0.20, 0.25,
    0.30, 0.35, 0.40, 0.50, 0.53, 0.60, 0.70, 0.80, 0.90, 1.00,
]


def snap_lw_mm(val: float) -> float:
    if val <= 0.02:
        return 0.00
    return min(VALID_LW_MM[1:], key=lambda x: abs(x - val))


def resolve_cli() -> str:
    """Locate cadcraft-cli binary from env, mcp_config.json, PATH, or known paths."""
    env_cli = os.environ.get("CADCRAFT_CLI")
    if env_cli and Path(env_cli).is_file():
        return env_cli

    mcp_cfg = Path.home() / ".gemini" / "config" / "mcp_config.json"
    if mcp_cfg.is_file():
        try:
            cfg = json.loads(mcp_cfg.read_text(encoding="utf-8"))
            cmd = cfg.get("mcpServers", {}).get("cadcraft", {}).get("command")
            if cmd and Path(cmd).is_file():
                return cmd
        except Exception:
            pass

    which_cli = shutil.which("cadcraft-cli")
    if which_cli:
        return which_cli

    candidates = [
        Path.home() / ".gemini" / "antigravity" / "scratch" / "cadcraft" / "target" / "debug" / "cadcraft-cli.exe",
        Path.home() / "AppData" / "Local" / "Programs" / "ArtCraft" / "CADCraft" / "cadcraft-cli.exe",
        Path("/Applications/CADCraft.app/Contents/MacOS/cadcraft-cli"),
        Path.home() / "Applications" / "CADCraft.app" / "Contents" / "MacOS" / "cadcraft-cli",
    ]
    for cand in candidates:
        if cand.is_file():
            return str(cand)

    raise FileNotFoundError(
        "cadcraft-cli binary not found. Set CADCRAFT_CLI or check ~/.gemini/config/mcp_config.json."
    )


def find_profile_path(start_dir: Path | None = None, explicit: str | None = None) -> Path | None:
    if explicit:
        p = Path(explicit)
        return p if p.is_file() else None
    cur = (start_dir or Path.cwd()).resolve()
    for d in [cur, *cur.parents]:
        cand = d / PROFILE_FILENAME
        if cand.is_file():
            return cand
    return None


def load_effective_profile(
    preset_name: str | None = None,
    profile_path: Path | None = None,
) -> dict[str, Any]:
    if profile_path and profile_path.is_file():
        saved = json.loads(profile_path.read_text(encoding="utf-8"))
        base_key = preset_name or saved.get("preset", "jww-standard")
        prof = copy.deepcopy(PRESETS.get(base_key, PRESETS["jww-standard"]))
        if not preset_name:
            for k, v in saved.items():
                if k == "lw_mm" and isinstance(v, dict):
                    prof["lw_mm"].update(v)
                else:
                    prof[k] = v
        return prof
    key = preset_name or "jww-standard"
    if key not in PRESETS:
        raise ValueError(f"Unknown preset '{key}'. Choose from: {', '.join(PRESETS)}")
    return copy.deepcopy(PRESETS[key])


def classify_layer_role(name: str, accent_layers: list[str] | None = None) -> str:
    upper = name.upper()
    if accent_layers:
        for pat in accent_layers:
            if pat.upper() in upper:
                return "accent"
    if any(k in upper for k in ("ADD", "NEW", "MOD", "FENCE", "新設", "変更", "追加", "朱書")):
        return "accent"
    if any(k in upper for k in ("FRAM", "BORDER", "WAKU", "外枠", "図枠")):
        return "frame"
    if any(k in upper for k in ("DIM", "LEAD", "HATCH", "CENTER", "CEN", "BGD", "REF", "GRID", "AUX", "寸法", "引出", "中心", "既設", "参考")):
        return "dim"
    if any(k in upper for k in ("TXT", "TEXT", "HTXT", "NOTE", "TTL", "TBL", "文字", "注記", "表題")):
        return "text"
    return "object"


def collect_cad_files(inputs: list[str]) -> list[Path]:
    files: list[Path] = []
    seen: set[Path] = set()
    for raw in inputs:
        p = Path(raw)
        if p.is_file():
            rp = p.resolve()
            if rp not in seen:
                seen.add(rp)
                files.append(p)
        elif p.is_dir():
            for child in sorted(p.iterdir()):
                if child.is_file() and child.suffix.lower() in CAD_EXTS:
                    rp = child.resolve()
                    if rp not in seen:
                        seen.add(rp)
                        files.append(child)
        else:
            raise FileNotFoundError(f"Input path does not exist: {raw}")
    return files


def infer_paper_code(extents: list[list[float]] | None) -> str:
    if not extents or len(extents) != 2:
        return "A3"
    (x0, y0), (x1, y1) = extents
    w, h = abs(x1 - x0), abs(y1 - y0)
    long_side, short_side = max(w, h), min(w, h)
    for code, pw, ph in [
        ("A4", 297.0, 210.0),
        ("A3", 420.0, 297.0),
        ("A2", 594.0, 420.0),
        ("A1", 841.0, 594.0),
        ("A0", 1189.0, 841.0),
    ]:
        if long_side <= pw * 1.04 and short_side <= ph * 1.04:
            return code
    return "A3"


def classify_extents(extents: list[list[float]] | None) -> tuple[str, str]:
    """Infer paper size / origin mode and detect likely off-sheet scrap entities."""
    if not extents or len(extents) != 2:
        return ("empty", "")
    (x0, y0), (x1, y1) = extents
    w = x1 - x0
    h = y1 - y0
    cx = 0.5 * (x0 + x1)
    cy = 0.5 * (y0 + y1)

    papers = [
        ("A4", 297.0, 210.0),
        ("A3", 420.0, 297.0),
        ("A2", 594.0, 420.0),
        ("A1", 841.0, 594.0),
        ("A0", 1189.0, 841.0),
    ]
    paper_label = f"{w:.0f}x{h:.0f}"
    matched_std = False
    for name, pw, ph in papers:
        if w <= pw * 1.04 and h <= ph * 1.04:
            paper_label = name
            matched_std = True
            break

    if abs(cx) <= max(25.0, w * 0.06) and abs(cy) <= max(25.0, h * 0.06):
        origin = "center(0,0)"
    elif abs(x0) <= max(25.0, w * 0.06) and abs(y0) <= max(25.0, h * 0.06):
        origin = "lower-left(0,0)"
    else:
        origin = f"offset(c={cx:.0f},{cy:.0f})"

    warn = ""
    if not matched_std and (w > 1250.0 or h > 900.0):
        warn = "check extents (real-scale model or off-sheet scrap)"
    return (f"{paper_label} / {origin}", warn)


class McpStdioClient:
    """Lightweight stdio JSON-RPC client for a headless `cadcraft-cli mcp` session."""

    def __init__(self, cli_path: str) -> None:
        self.proc = subprocess.Popen(
            [cli_path, "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )
        self._id = 0
        self._request(
            "initialize",
            {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "cad_helper", "version": "2.0"},
            },
        )
        self._notify("notifications/initialized", {})

    def _notify(self, method: str, params: dict[str, Any]) -> None:
        assert self.proc.stdin is not None
        msg = json.dumps({"jsonrpc": "2.0", "method": method, "params": params}, ensure_ascii=False)
        self.proc.stdin.write(msg + "\n")
        self.proc.stdin.flush()

    def _request(self, method: str, params: dict[str, Any]) -> Any:
        assert self.proc.stdin is not None and self.proc.stdout is not None
        self._id += 1
        req_id = self._id
        msg = json.dumps(
            {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params},
            ensure_ascii=False,
        )
        self.proc.stdin.write(msg + "\n")
        self.proc.stdin.flush()
        while True:
            line = self.proc.stdout.readline()
            if not line:
                err = self.proc.stderr.read() if self.proc.stderr else ""
                raise RuntimeError(f"cadcraft-cli mcp closed unexpectedly: {err}")
            line = line.strip()
            if not line:
                continue
            resp = json.loads(line)
            if resp.get("id") == req_id:
                if "error" in resp:
                    raise RuntimeError(f"MCP error ({method}): {resp['error']}")
                return resp.get("result")

    def call_tool(self, name: str, arguments: dict[str, Any]) -> Any:
        res = self._request("tools/call", {"name": name, "arguments": arguments})
        if res.get("isError"):
            raise RuntimeError(f"Tool {name} failed: {res.get('content')}")
        content = res.get("content", [])
        if content and content[0].get("type") == "text":
            try:
                return json.loads(content[0]["text"])
            except json.JSONDecodeError:
                return content[0]["text"]
        return content

    def close(self) -> None:
        if self.proc.poll() is None:
            try:
                if self.proc.stdin:
                    self.proc.stdin.close()
                self.proc.wait(timeout=3)
            except Exception:
                self.proc.kill()


def apply_profile_to_open_drawing(mcp: McpStdioClient, prof: dict[str, Any], insp: dict[str, Any] | None = None) -> dict[str, Any]:
    """Apply role-based lineweights and color mode from `prof` to the active drawing in 1 batch."""
    if insp is None:
        insp = mcp.call_tool("inspect_drawing", {})

    layers = insp.get("layers", [])
    blocks = [b for b in insp.get("blocks", []) if not b.startswith("*")]
    lw_map = prof.get("lw_mm", {})
    lw_scale = float(prof.get("lw_scale", 1.0))
    use_lw = bool(prof.get("lineweights", True))
    color_mode = prof.get("color_mode", "preserve")
    accent_layers = prof.get("accent_layers", [])

    cmds: list[dict[str, Any]] = []
    unlocked_temporarily: list[str] = []

    for lyr in layers:
        lname = lyr.get("name", "0")
        if lyr.get("locked"):
            unlocked_temporarily.append(lname)
            cmds.append({"command": "layer.set", "params": {"name": lname, "locked": False}})

        role = classify_layer_role(lname, accent_layers)
        raw_lw = float(lw_map.get(role, 0.15)) * lw_scale if use_lw else 0.0
        eff_lw = snap_lw_mm(raw_lw)

        l_params: dict[str, Any] = {"name": lname, "lineweight": eff_lw}
        c_params: dict[str, Any] = {"lineweight": "ByLayer"}
        if color_mode == "mono":
            l_params["color"] = 7
            c_params["color"] = "ByLayer"
        elif color_mode == "accent-red":
            l_params["color"] = 1 if role == "accent" else 7
            c_params["color"] = "ByLayer"

        cmds.append({"command": "layer.set", "params": l_params})
        cmds.append({"command": "qselect", "params": {"layer": lname}})
        cmds.append({"command": "chprop", "params": c_params})
        cmds.append({"command": "ai_deselect", "params": {}})

    # Normalize entities inside user/JWW blocks so block-internal pen widths/colors also obey the profile
    if blocks:
        blk_lw = snap_lw_mm(float(lw_map.get("object", 0.15)) * lw_scale) if use_lw else 0.0
        for bname in blocks[:80]:
            b_chprop: dict[str, Any] = {"lineweight": blk_lw}
            if color_mode in ("mono", "accent-red"):
                b_chprop["color"] = 7
            cmds.append({"command": "bedit", "params": {"name": bname}})
            cmds.append({"command": "selectall", "params": {}})
            cmds.append({"command": "chprop", "params": b_chprop})
            cmds.append({"command": "ai_deselect", "params": {}})
            cmds.append({"command": "bclose", "params": {"save": True}})

    for lname in unlocked_temporarily:
        cmds.append({"command": "layer.set", "params": {"name": lname, "locked": True}})

    if cmds:
        # Chunk into batches of <= 4000 commands
        for i in range(0, len(cmds), 4000):
            mcp.call_tool("execute_batch", {"commands": cmds[i : i + 4000], "stop_on_error": False})
    return insp


def render_styled_to_png(
    mcp: McpStdioClient,
    cad_file: Path,
    out_png: Path,
    prof: dict[str, Any] | None,
    window: list[float] | None,
    width_px: int,
) -> list[float]:
    """Open `cad_file`, optionally apply `prof`, render via PDF plotter -> high-res PNG so exact mm lineweights appear accurately."""
    import pymupdf

    mcp.call_tool("open", {"path": str(cad_file.resolve())})
    try:
        insp = mcp.call_tool("inspect_drawing", {})
        ext = insp.get("extents") or [[-210.0, -148.5], [210.0, 148.5]]
        eff_win = window or [ext[0][0], ext[0][1], ext[1][0], ext[1][1]]

        if prof is not None:
            apply_profile_to_open_drawing(mcp, prof, insp)
            paper_pref = prof.get("paper", "auto")
            paper_name = infer_paper_code(ext) if paper_pref == "auto" else paper_pref
            lineweights = bool(prof.get("lineweights", True))

            # Plot the union of full drawing extents and `eff_win` with zero margins so physical
            # mm lineweights match the real full sheet, then crop tightly to `eff_win` in PDF space.
            ub = [
                min(ext[0][0], eff_win[0]),
                min(ext[0][1], eff_win[1]),
                max(ext[1][0], eff_win[2]),
                max(ext[1][1], eff_win[3]),
            ]
            tmp_pdf = out_png.with_suffix(".plot_tmp.pdf")
            plot_params: dict[str, Any] = {
                "path": str(tmp_pdf.resolve()),
                "layout": "Model",
                "paper": paper_name,
                "landscape": True,
                "margins": [0.0, 0.0, 0.0, 0.0],
                "fit": True,
                "center": True,
                "lineweights": lineweights,
                "plotArea": "window",
                "window": [[ub[0], ub[1]], [ub[2], ub[3]]],
            }
            if prof.get("color_mode") == "mono":
                plot_params["plotStyleTable"] = "monochrome.ctb"
            mcp.call_tool("execute", {"command": "plot", "params": plot_params})
            pdoc = pymupdf.open(str(tmp_pdf))
            try:
                pg = pdoc[0]
                pw_pt, ph_pt = pg.rect.width, pg.rect.height
                uw = max(ub[2] - ub[0], 1e-6)
                uh = max(ub[3] - ub[1], 1e-6)
                s_pt = min(pw_pt / uw, ph_pt / uh)
                ucx = 0.5 * (ub[0] + ub[2])
                ucy = 0.5 * (ub[1] + ub[3])
                cx0 = max(0.0, 0.5 * pw_pt + (eff_win[0] - ucx) * s_pt)
                cx1 = min(pw_pt, 0.5 * pw_pt + (eff_win[2] - ucx) * s_pt)
                cy0 = max(0.0, 0.5 * ph_pt - (eff_win[3] - ucy) * s_pt)
                cy1 = min(ph_pt, 0.5 * ph_pt - (eff_win[1] - ucy) * s_pt)
                clip_rect = pymupdf.Rect(cx0, cy0, max(cx0 + 1.0, cx1), max(cy0 + 1.0, cy1))
                zoom = max(width_px / max(clip_rect.width, 1.0), 1.0)
                pix = pg.get_pixmap(matrix=pymupdf.Matrix(zoom, zoom), clip=clip_rect, alpha=False)
                pix.save(str(out_png))
            finally:
                pdoc.close()
                tmp_pdf.unlink(missing_ok=True)
        else:
            mcp.call_tool(
                "render",
                {
                    "path": str(out_png.resolve()),
                    "background": "white",
                    "plot_style": "monochrome.ctb",
                    "window": [[eff_win[0], eff_win[1]], [eff_win[2], eff_win[3]]],
                    "width": width_px,
                },
            )
        return eff_win
    finally:
        mcp.call_tool("execute", {"command": "close", "params": {}})


def cmd_inspect(args: argparse.Namespace) -> int:
    cli = resolve_cli()
    files = collect_cad_files(args.paths)
    if not files:
        print("No CAD files (.jww/.dxf/.dwg) found.", file=sys.stderr)
        return 1

    def _one(f: Path) -> dict[str, Any]:
        cp = subprocess.run(
            [cli, "info", "--compact", str(f)],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        if cp.returncode != 0:
            return {"file": f.name, "path": str(f), "error": cp.stderr.strip()}
        info = json.loads(cp.stdout.strip())
        ext = info.get("extents")
        framing, warn = classify_extents(ext)
        return {
            "file": f.name,
            "path": str(f),
            "entities": info.get("entityCount", 0),
            "extents": ext,
            "framing": framing,
            "layers": len(info.get("layers", [])),
            "blocks": info.get("blocks", []),
            "readNotes": info.get("readNotes", []),
            "warning": warn,
        }

    results_by_path: dict[str, dict[str, Any]] = {}
    with ThreadPoolExecutor(max_workers=args.workers) as pool:
        futs = {pool.submit(_one, f): str(f) for f in files}
        for fut in as_completed(futs):
            results_by_path[futs[fut]] = fut.result()

    ordered = [results_by_path[str(f)] for f in files]
    if args.json:
        print(json.dumps(ordered, ensure_ascii=False, indent=2))
        return 0

    print("| File | Entities | Extents | Paper / Origin | Layers | Blocks | Notes |")
    print("| :--- | ---: | :--- | :--- | ---: | ---: | :--- |")
    for r in ordered:
        if "error" in r:
            print(f"| {r['file']} | ERR | - | - | - | - | {r['error']} |")
            continue
        ext = r["extents"]
        ext_str = (
            f"[{ext[0][0]:.1f},{ext[0][1]:.1f}]..[{ext[1][0]:.1f},{ext[1][1]:.1f}]"
            if ext
            else "empty"
        )
        notes = "; ".join(filter(None, [r["warning"], *r["readNotes"]]))
        print(
            f"| {r['file']} | {r['entities']} | `{ext_str}` | {r['framing']} "
            f"| {r['layers']} | {len(r['blocks'])} | {notes} |"
        )
    return 0


def cmd_profile(args: argparse.Namespace) -> int:
    if args.action == "presets":
        for key, p in PRESETS.items():
            lw = p["lw_mm"]
            print(
                f"- {key:14s}: {p['label']} | color={p['color_mode']} | "
                f"frame={lw['frame']} / obj={lw['object']} / dim={lw['dim']} / txt={lw['text']} mm"
            )
        return 0

    target_dir = Path(args.dir).resolve()
    prof_file = target_dir / PROFILE_FILENAME

    if args.action == "show":
        found = find_profile_path(target_dir)
        if not found:
            print(f"No {PROFILE_FILENAME} found in {target_dir} (or parents). Available presets: {', '.join(PRESETS)}")
            return 0
        print(f"# {found}")
        print(found.read_text(encoding="utf-8"))
        return 0

    # init or set
    existing = load_effective_profile(
        preset_name=args.preset if args.action == "init" or args.preset else None,
        profile_path=prof_file if prof_file.is_file() and args.action == "set" else None,
    )
    if args.color_mode:
        existing["color_mode"] = args.color_mode
    if args.paper:
        existing["paper"] = args.paper
    if args.lineweights is not None:
        existing["lineweights"] = args.lineweights == "on"
    if args.lw_scale is not None:
        existing["lw_scale"] = round(float(existing["lw_scale"]) * args.lw_scale, 3)
    for role in ("frame", "object", "accent", "dim", "text"):
        val = getattr(args, f"{role}_lw", None)
        if val is not None:
            existing["lw_mm"][role] = snap_lw_mm(val)
    if args.accent_layers is not None:
        existing["accent_layers"] = [s.strip() for s in args.accent_layers.split(",") if s.strip()]

    target_dir.mkdir(parents=True, exist_ok=True)
    prof_file.write_text(json.dumps(existing, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"Saved CADCraft profile: {prof_file}")
    print(json.dumps(existing, ensure_ascii=False, indent=2))
    return 0


def _find_jp_font() -> str | None:
    candidates = [
        "C:/Windows/Fonts/meiryo.ttc",
        "C:/Windows/Fonts/msgothic.ttc",
        "C:/Windows/Fonts/YuGothM.ttc",
        "/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc",
    ]
    for c in candidates:
        if Path(c).is_file():
            return c
    return None


def _fit_rect(outer: Any, aspect_w_over_h: float) -> Any:
    import pymupdf

    ow, oh = outer.width, outer.height
    if ow / max(oh, 1e-6) > aspect_w_over_h:
        h = oh
        w = h * aspect_w_over_h
    else:
        w = ow
        h = w / max(aspect_w_over_h, 1e-6)
    x0 = outer.x0 + (ow - w) * 0.5
    y0 = outer.y0 + (oh - h) * 0.5
    return pymupdf.Rect(x0, y0, x0 + w, y0 + h)


def cmd_style_preview(args: argparse.Namespace) -> int:
    """Render 3 style presets side-by-side onto a 1-page A3 sheet for visual user selection."""
    import pymupdf

    cli = resolve_cli()
    src = Path(args.input)
    if not src.is_file():
        raise FileNotFoundError(f"Drawing not found: {src}")

    preset_keys = [k.strip() for k in args.presets.split(",") if k.strip()][:3]
    for k in preset_keys:
        if k not in PRESETS:
            raise ValueError(f"Unknown preset '{k}'. Choose from: {', '.join(PRESETS)}")

    win: list[float] | None = None
    if args.window:
        win = [float(v) for v in args.window.split(",")]

    fontfile = _find_jp_font()
    fontname = "jp" if fontfile else "helv"
    pt_per_mm = 72.0 / 25.4
    page_w = 420.0 * pt_per_mm
    page_h = 297.0 * pt_per_mm

    doc = pymupdf.open()
    mcp = McpStdioClient(cli)
    try:
        with tempfile.TemporaryDirectory(prefix="cadcraft_sty_") as tmpdir:
            tmp = Path(tmpdir)
            rendered: list[tuple[str, dict[str, Any], Path, list[float]]] = []
            for idx, key in enumerate(preset_keys, start=1):
                prof = copy.deepcopy(PRESETS[key])
                png_path = tmp / f"preset_{idx}_{key}.png"
                eff_win = render_styled_to_png(mcp, src, png_path, prof, win, args.render_width)
                rendered.append((key, prof, png_path, eff_win))

            page = doc.new_page(width=page_w, height=page_h)
            margin = 22.0
            hdr_h = 30.0
            hdr = pymupdf.Rect(margin, margin, page_w - margin, margin + hdr_h)
            page.draw_rect(hdr, color=(0.15, 0.23, 0.35), fill=(0.15, 0.23, 0.35))
            page.insert_text(
                pymupdf.Point(hdr.x0 + 10, hdr.y0 + 20),
                f"線幅・配色スタイル比較シート  |  {src.name}  （番号 ①〜③ で選択、または微調整を指示できます）",
                fontsize=12.0,
                fontname=fontname,
                fontfile=fontfile,
                color=(1.0, 1.0, 1.0),
            )

            n = len(rendered)
            gap = 12.0
            col_w = (page_w - 2 * margin - gap * (n - 1)) / max(n, 1)
            top_y = hdr.y1 + 10.0
            bot_y = page_h - margin

            for idx, (key, prof, png_path, eff_win) in enumerate(rendered, start=1):
                cx0 = margin + (col_w + gap) * (idx - 1)
                cx1 = cx0 + col_w
                card = pymupdf.Rect(cx0, top_y, cx1, bot_y)
                page.draw_rect(card, color=(0.78, 0.81, 0.86), fill=(0.99, 0.995, 1.0), width=0.8)

                title_bar = pymupdf.Rect(cx0, top_y, cx1, top_y + 38.0)
                page.draw_rect(title_bar, color=(0.78, 0.81, 0.86), fill=(0.93, 0.95, 0.98), width=0.6)
                circ = chr(0x2460 + idx - 1)
                lw = prof["lw_mm"]
                page.insert_text(
                    pymupdf.Point(cx0 + 8, top_y + 16),
                    f"{circ} {prof['label']}",
                    fontsize=10.0,
                    fontname=fontname,
                    fontfile=fontfile,
                    color=(0.12, 0.18, 0.30),
                )
                page.insert_text(
                    pymupdf.Point(cx0 + 8, top_y + 31),
                    f"preset: {key}  |  外形 {lw['object']}mm / 寸法・細線 {lw['dim']}mm / 文字 {lw['text']}mm  |  色: {prof['color_mode']}",
                    fontsize=8.0,
                    fontname=fontname,
                    fontfile=fontfile,
                    color=(0.35, 0.38, 0.42),
                )

                img_outer = pymupdf.Rect(cx0 + 6, title_bar.y1 + 6, cx1 - 6, bot_y - 6)
                aspect = max((eff_win[2] - eff_win[0]) / max(eff_win[3] - eff_win[1], 1e-6), 0.2)
                img_box = _fit_rect(img_outer, aspect)
                page.insert_image(img_box, filename=str(png_path))
                page.draw_rect(img_box, color=(0.82, 0.84, 0.88), width=0.6)

            out_path = Path(args.out)
            out_path.parent.mkdir(parents=True, exist_ok=True)
            if out_path.suffix.lower() == ".png":
                pix = doc[0].get_pixmap(matrix=pymupdf.Matrix(2.0, 2.0), alpha=False)
                pix.save(str(out_path))
            else:
                doc.save(str(out_path), garbage=4, deflate=True)
            print(f"Saved style preview: {out_path}")
    finally:
        doc.close()
        mcp.close()
    return 0


def cmd_convert(args: argparse.Namespace) -> int:
    cli = resolve_cli()
    files = collect_cad_files(args.paths)
    if not files:
        print("No CAD files (.jww/.dxf/.dwg) found.", file=sys.stderr)
        return 1

    ext = "." + args.to.lstrip(".").lower()
    out_dir = Path(args.out_dir) if args.out_dir else None
    if out_dir:
        out_dir.mkdir(parents=True, exist_ok=True)

    prof_path = None if args.no_profile else find_profile_path(files[0].parent, args.profile)
    use_profile = (args.preset is not None) or (prof_path is not None)
    prof = load_effective_profile(args.preset, prof_path) if use_profile else None

    if (prof is not None and ext in (".pdf", ".png", ".dxf", ".dwg", ".jww")) or (args.white_png and ext == ".png"):
        mcp = McpStdioClient(cli)
        try:
            for f in files:
                out_path = (out_dir / f.with_suffix(ext).name) if out_dir else f.with_suffix(ext)
                win = [float(v) for v in args.window.split(",")] if args.window else None

                if ext == ".png":
                    render_styled_to_png(
                        mcp,
                        f,
                        out_path,
                        prof,
                        win,
                        args.width or (prof.get("render_width", 2800) if prof else 2200),
                    )
                    print(f"OK: {f.name} -> {out_path}" + (f" [preset={prof['preset']}]" if prof else ""))
                    continue

                mcp.call_tool("open", {"path": str(f.resolve())})
                try:
                    insp = mcp.call_tool("inspect_drawing", {})
                    if prof is not None:
                        apply_profile_to_open_drawing(mcp, prof, insp)

                    if ext == ".pdf":
                        ext_b = insp.get("extents") or [[-210.0, -148.5], [210.0, 148.5]]
                        paper_pref = args.paper or (prof.get("paper", "auto") if prof else "auto")
                        paper_name = infer_paper_code(ext_b) if paper_pref == "auto" else paper_pref
                        plot_params: dict[str, Any] = {
                            "path": str(out_path.resolve()),
                            "layout": "Model",
                            "paper": paper_name,
                            "landscape": True,
                            "fit": True,
                            "center": True,
                            "lineweights": bool(prof.get("lineweights", True)) if prof else True,
                        }
                        if win:
                            plot_params["plotArea"] = "window"
                            plot_params["window"] = [[win[0], win[1]], [win[2], win[3]]]
                        if prof and prof.get("color_mode") == "mono":
                            plot_params["plotStyleTable"] = "monochrome.ctb"
                        mcp.call_tool("execute", {"command": "plot", "params": plot_params})
                    else:
                        mcp.call_tool("execute", {"command": "export", "params": {"path": str(out_path.resolve())}})
                    print(f"OK: {f.name} -> {out_path}" + (f" [preset={prof['preset']}]" if prof else ""))
                finally:
                    mcp.call_tool("execute", {"command": "close", "params": {}})
        finally:
            mcp.close()
        return 0

    def _convert_one(f: Path) -> tuple[str, int, str]:
        out_path = (out_dir / f.with_suffix(ext).name) if out_dir else f.with_suffix(ext)
        cmd = [cli, "convert", str(f), str(out_path)]
        if args.window:
            cmd.append(f"--window={args.window}")
        if args.in_place:
            cmd.append("--in-place")
        cp = subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8", errors="replace")
        return (f.name, cp.returncode, cp.stderr.strip())

    failed = 0
    with ThreadPoolExecutor(max_workers=args.workers) as pool:
        futs = [pool.submit(_convert_one, f) for f in files]
        for fut in as_completed(futs):
            name, code, stderr = fut.result()
            if code != 0:
                failed += 1
                print(f"FAIL: {name}: {stderr}", file=sys.stderr)
            else:
                print(f"OK: {name} ({stderr})")
    return 1 if failed else 0


def _circled_num(n: int) -> str:
    if 1 <= n <= 20:
        return chr(0x2460 + n - 1)
    return f"({n})"


def _draw_callout_on_panel(
    page: Any,
    panel_rect: Any,
    win: list[float],
    box: list[float],
    idx: int,
    fontfile: str | None,
) -> None:
    import pymupdf

    wx0, wy0, wx1, wy1 = win
    bx0, by0, bx1, by1 = box
    ww = max(wx1 - wx0, 1e-6)
    wh = max(wy1 - wy0, 1e-6)

    px0 = panel_rect.x0 + ((bx0 - wx0) / ww) * panel_rect.width
    px1 = panel_rect.x0 + ((bx1 - wx0) / ww) * panel_rect.width
    py0 = panel_rect.y0 + ((wy1 - by1) / wh) * panel_rect.height
    py1 = panel_rect.y0 + ((wy1 - by0) / wh) * panel_rect.height

    pad = 4.0
    rx0 = max(panel_rect.x0 + 1, min(px0, px1) - pad)
    ry0 = max(panel_rect.y0 + 1, min(py0, py1) - pad)
    rx1 = min(panel_rect.x1 - 1, max(px0, px1) + pad)
    ry1 = min(panel_rect.y1 - 1, max(py0, py1) + pad)
    crect = pymupdf.Rect(rx0, ry0, rx1, ry1)

    red = (0.86, 0.12, 0.12)
    page.draw_rect(
        crect,
        color=red,
        fill=(1.0, 0.2, 0.2),
        fill_opacity=0.06,
        width=1.6,
        dashes="[4 2] 0",
    )

    r_badge = 8.5
    cx = max(panel_rect.x0 + r_badge + 2, min(panel_rect.x1 - r_badge - 2, rx0))
    cy = max(panel_rect.y0 + r_badge + 2, ry0 - r_badge - 2)
    page.draw_circle(pymupdf.Point(cx, cy), r_badge, color=red, fill=red, width=1.0)
    num_str = str(idx)
    tw = len(num_str) * 5.4
    page.insert_text(
        pymupdf.Point(cx - tw * 0.5, cy + 3.4),
        num_str,
        fontsize=9.5,
        fontname="jp" if fontfile else "helv",
        fontfile=fontfile,
        color=(1.0, 1.0, 1.0),
    )


def cmd_compare_pdf(args: argparse.Namespace) -> int:
    import pymupdf

    cli = resolve_cli()
    spec_path = Path(args.spec)
    spec = json.loads(spec_path.read_text(encoding="utf-8"))
    pages_spec = spec.get("pages", [])
    if not pages_spec:
        raise ValueError("spec JSON must contain a non-empty 'pages' array.")

    prof_path = None if args.no_profile else find_profile_path(spec_path.parent, args.profile)
    use_profile = (args.preset is not None) or (prof_path is not None)
    prof = load_effective_profile(args.preset, prof_path) if use_profile else None

    fontfile = _find_jp_font()
    fontname = "jp" if fontfile else "helv"

    # A3 landscape in PDF points (420 x 297 mm)
    pt_per_mm = 72.0 / 25.4
    page_w = 420.0 * pt_per_mm
    page_h = 297.0 * pt_per_mm

    doc = pymupdf.open()
    mcp = McpStdioClient(cli)
    try:
        with tempfile.TemporaryDirectory(prefix="cadcraft_cmp_") as tmpdir:
            tmp = Path(tmpdir)
            for p_idx, item in enumerate(pages_spec, start=1):
                title = item.get("title", f"Page {p_idx}")
                before_src = item.get("before")
                after_src = item["after"]
                callouts = item.get("callouts", [])
                win = item.get("window")

                after_png = tmp / f"p{p_idx}_after.png"
                win = render_styled_to_png(mcp, Path(after_src), after_png, prof, win, args.render_width)

                before_png: Path | None = None
                if before_src:
                    before_png = tmp / f"p{p_idx}_before.png"
                    render_styled_to_png(mcp, Path(before_src), before_png, prof, win, args.render_width)

                page = doc.new_page(width=page_w, height=page_h)
                margin = 24.0
                header_h = 28.0
                row_h = 18.0
                table_rows = max(len(callouts), 1)
                table_h = 22.0 + table_rows * row_h

                # Header bar
                hdr_rect = pymupdf.Rect(margin, margin, page_w - margin, margin + header_h)
                page.draw_rect(hdr_rect, color=(0.15, 0.23, 0.35), fill=(0.15, 0.23, 0.35))
                prof_tag = f"  [Style: {prof['preset']}]" if prof else ""
                page.insert_text(
                    pymupdf.Point(hdr_rect.x0 + 10, hdr_rect.y0 + 19),
                    f"図面変更確認書  |  {title}{prof_tag}",
                    fontsize=12.5,
                    fontname=fontname,
                    fontfile=fontfile,
                    color=(1.0, 1.0, 1.0),
                )

                # Image panels area
                panels_top = hdr_rect.y1 + 8.0
                panels_bottom = page_h - margin - table_h - 10.0
                aspect = max((win[2] - win[0]) / max(win[3] - win[1], 1e-6), 0.2)
                label_h = 16.0

                if before_png is not None:
                    gap = 14.0
                    half_w = (page_w - 2 * margin - gap) * 0.5
                    page.insert_text(
                        pymupdf.Point(margin + 2, panels_top + 12),
                        "【変更前 (Before)】",
                        fontsize=10.0,
                        fontname=fontname,
                        fontfile=fontfile,
                        color=(0.25, 0.25, 0.25),
                    )
                    page.insert_text(
                        pymupdf.Point(margin + half_w + gap + 2, panels_top + 12),
                        "【変更後 (After)】",
                        fontsize=10.0,
                        fontname=fontname,
                        fontfile=fontfile,
                        color=(0.78, 0.10, 0.10),
                    )

                    left_box = _fit_rect(
                        pymupdf.Rect(margin, panels_top + label_h, margin + half_w, panels_bottom),
                        aspect,
                    )
                    right_box = _fit_rect(
                        pymupdf.Rect(margin + half_w + gap, panels_top + label_h, page_w - margin, panels_bottom),
                        aspect,
                    )
                    page.insert_image(left_box, filename=str(before_png))
                    page.draw_rect(left_box, color=(0.75, 0.78, 0.82), width=0.8)
                    page.insert_image(right_box, filename=str(after_png))
                    page.draw_rect(right_box, color=(0.75, 0.78, 0.82), width=0.8)

                    for c_idx, c in enumerate(callouts, start=1):
                        if "box" in c:
                            _draw_callout_on_panel(page, left_box, win, c["box"], c_idx, fontfile)
                            _draw_callout_on_panel(page, right_box, win, c["box"], c_idx, fontfile)
                else:
                    page.insert_text(
                        pymupdf.Point(margin + 2, panels_top + 12),
                        "【新規作成 / 反映後図面 (After)】",
                        fontsize=10.0,
                        fontname=fontname,
                        fontfile=fontfile,
                        color=(0.78, 0.10, 0.10),
                    )
                    single_box = _fit_rect(
                        pymupdf.Rect(margin, panels_top + label_h, page_w - margin, panels_bottom),
                        aspect,
                    )
                    page.insert_image(single_box, filename=str(after_png))
                    page.draw_rect(single_box, color=(0.75, 0.78, 0.82), width=0.8)
                    for c_idx, c in enumerate(callouts, start=1):
                        if "box" in c:
                            _draw_callout_on_panel(page, single_box, win, c["box"], c_idx, fontfile)

                # Bottom comparison table
                tbl_top = page_h - margin - table_h
                tbl_w = page_w - 2 * margin
                col_x = [
                    margin,
                    margin + tbl_w * 0.05,
                    margin + tbl_w * 0.25,
                    margin + tbl_w * 0.58,
                    margin + tbl_w,
                ]
                th_rect = pymupdf.Rect(col_x[0], tbl_top, col_x[4], tbl_top + 20.0)
                page.draw_rect(th_rect, color=(0.75, 0.78, 0.82), fill=(0.92, 0.94, 0.97), width=0.6)
                headers = ["番号", "対象箇所", "変更前", "変更後・反映根拠"]
                for ci, htxt in enumerate(headers):
                    if ci > 0:
                        page.draw_line(pymupdf.Point(col_x[ci], tbl_top), pymupdf.Point(col_x[ci], tbl_top + 20.0), color=(0.75, 0.78, 0.82), width=0.5)
                    page.insert_text(
                        pymupdf.Point(col_x[ci] + 6, tbl_top + 14),
                        htxt,
                        fontsize=9.0,
                        fontname=fontname,
                        fontfile=fontfile,
                        color=(0.12, 0.16, 0.22),
                    )

                rows_data = callouts or [{"target": "全体", "before_desc": "-", "after_desc": "確認用出力"}]
                font_obj = pymupdf.Font(fontfile=fontfile) if fontfile else pymupdf.Font("helv")
                for ri, c in enumerate(rows_data, start=1):
                    ry0 = tbl_top + 20.0 + (ri - 1) * row_h
                    ry1 = ry0 + row_h
                    bg = (1.0, 1.0, 1.0) if ri % 2 == 1 else (0.98, 0.985, 0.995)
                    page.draw_rect(pymupdf.Rect(col_x[0], ry0, col_x[4], ry1), color=(0.82, 0.84, 0.88), fill=bg, width=0.5)
                    vals = [
                        _circled_num(ri),
                        str(c.get("target", "")),
                        str(c.get("before_desc", "-")),
                        str(c.get("after_desc", "")),
                    ]
                    for ci, val in enumerate(vals):
                        if ci > 0:
                            page.draw_line(pymupdf.Point(col_x[ci], ry0), pymupdf.Point(col_x[ci], ry1), color=(0.82, 0.84, 0.88), width=0.5)
                        max_cell_w = (col_x[ci + 1] - col_x[ci]) - 12.0
                        txt = val.replace("\n", " ")
                        while txt and font_obj.text_length(txt, fontsize=8.5) > max_cell_w:
                            txt = txt[:-1]
                        if txt != val.replace("\n", " ") and len(txt) > 1:
                            txt = txt[:-1] + "…"
                        page.insert_text(
                            pymupdf.Point(col_x[ci] + 6, ry0 + 12.5),
                            txt,
                            fontsize=8.5,
                            fontname=fontname,
                            fontfile=fontfile,
                            color=(0.80, 0.10, 0.10) if ci == 0 else (0.15, 0.15, 0.15),
                        )

        out_pdf = Path(args.out)
        out_pdf.parent.mkdir(parents=True, exist_ok=True)
        doc.save(str(out_pdf), garbage=4, deflate=True)
        print(f"Saved comparison PDF: {out_pdf} ({len(pages_spec)} page(s))")
    finally:
        doc.close()
        mcp.close()
    return 0


def cmd_lint(args: argparse.Namespace) -> int:
    script_dir = str(Path(__file__).resolve().parent)
    if script_dir not in sys.path:
        sys.path.insert(0, script_dir)
    import cad_lint  # type: ignore

    files = collect_cad_files(args.paths)
    if not files:
        print("No CAD files found.", file=sys.stderr)
        return 1

    # Load optional lint rules from .cadcraft-profile.json if available
    allowed_heights: list[float] | None = None
    ignore_layers: set[str] = set()
    if not args.no_profile:
        prof_path = find_profile_path(files[0].parent, args.profile)
        if prof_path and prof_path.is_file():
            try:
                saved = json.loads(prof_path.read_text(encoding="utf-8"))
                lint_cfg = saved.get("lint", {})
                if isinstance(lint_cfg, dict):
                    if isinstance(lint_cfg.get("allowed_text_heights"), list):
                        allowed_heights = [float(x) for x in lint_cfg["allowed_text_heights"]]
                    if isinstance(lint_cfg.get("ignore_layers"), list):
                        ignore_layers.update(str(x) for x in lint_cfg["ignore_layers"])
            except Exception:
                pass

    if args.allowed_heights:
        allowed_heights = [float(x.strip()) for x in args.allowed_heights.split(",") if x.strip()]
    if args.ignore_layers:
        ignore_layers.update(x.strip() for x in args.ignore_layers.split(",") if x.strip())

    cli_path: str | None = None
    reports: list[dict[str, Any]] = []
    any_fail = False

    with tempfile.TemporaryDirectory(prefix="cadcraft_lint_") as td:
        tmp_dir = Path(td)
        for idx, f in enumerate(files):
            target_dxf = f
            if f.suffix.lower() != ".dxf":
                if cli_path is None:
                    cli_path = resolve_cli()
                target_dxf = tmp_dir / f"conv_{idx}.dxf"
                res = subprocess.run(
                    [cli_path, "convert", str(f), str(target_dxf)],
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                )
                if res.returncode != 0 or not target_dxf.is_file():
                    reports.append(
                        {
                            "file": str(f),
                            "status": "FAIL",
                            "errors": 1,
                            "warnings": 0,
                            "stats": {"texts": 0, "segments": 0, "text_heights": [], "frame_detected": None},
                            "suggested_windows": [],
                            "issues": [
                                {
                                    "code": "CONVERT_ERROR",
                                    "severity": "ERROR",
                                    "message": f"DXF変換に失敗: {(res.stderr or res.stdout).strip()[:200]}",
                                }
                            ],
                        }
                    )
                    any_fail = True
                    continue

            rep = cad_lint.lint_dxf(
                target_dxf,
                allowed_text_heights=allowed_heights,
                ignore_layers=ignore_layers,
                check_aux_lines=args.check_aux,
                allow_underline=not args.no_underline_allowance,
                check_bylayer=(f.suffix.lower() != ".jww"),
            )
            rep["file"] = str(f)
            if args.strict and rep["warnings"] > 0:
                rep["status"] = "FAIL"
            if rep["status"] == "FAIL":
                any_fail = True
            reports.append(rep)

    if args.json:
        print(json.dumps(reports if len(reports) > 1 else reports[0], ensure_ascii=False, indent=2))
    else:
        for rep in reports:
            print(cad_lint.format_report_text(rep, max_issues=args.max_issues))

    return 1 if any_fail else 0


def cmd_autolayer(args: argparse.Namespace) -> int:
    script_dir = str(Path(__file__).resolve().parent)
    if script_dir not in sys.path:
        sys.path.insert(0, script_dir)
    import cad_autolayer  # type: ignore

    files = collect_cad_files(args.paths)
    if not files:
        print("No CAD files found.", file=sys.stderr)
        return 1

    explicit_map: dict[str, str] | None = None
    if args.map:
        raw_map = args.map.strip()
        mp = Path(raw_map)
        if mp.is_file():
            explicit_map = json.loads(mp.read_text(encoding="utf-8"))
        elif raw_map.startswith("{"):
            explicit_map = json.loads(raw_map)
        else:
            # Shell-friendly `OLD1=D-STR,OLD2=D-EQUIP` syntax (avoids PowerShell quote escaping)
            explicit_map = {}
            for pair in raw_map.split(","):
                if "=" in pair:
                    k, v = pair.split("=", 1)
                    explicit_map[k.strip()] = v.strip()

    cli_path: str | None = None
    results: list[dict[str, Any]] = []

    with tempfile.TemporaryDirectory(prefix="cadcraft_autolayer_") as td:
        tmp_dir = Path(td)
        for idx, f in enumerate(files):
            work_in_dxf = f
            if f.suffix.lower() != ".dxf":
                if cli_path is None:
                    cli_path = resolve_cli()
                work_in_dxf = tmp_dir / f"in_{idx}.dxf"
                res = subprocess.run(
                    [cli_path, "convert", str(f), str(work_in_dxf)],
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                )
                if res.returncode != 0 or not work_in_dxf.is_file():
                    print(f"[ERROR] Failed to convert {f} to DXF: {(res.stderr or res.stdout).strip()}", file=sys.stderr)
                    return 1

            if args.action == "summarize":
                summ = cad_autolayer.summarize_layers_dxf(work_in_dxf)
                summ["file"] = str(f)
                results.append(summ)
                if not args.json:
                    print(cad_autolayer.format_summary_text(summ))
                continue

            # action == "apply"
            if args.in_place:
                final_out = f
            elif args.out:
                out_arg = Path(args.out)
                if len(files) > 1 or (out_arg.exists() and out_arg.is_dir()) or out_arg.suffix == "":
                    out_arg.mkdir(parents=True, exist_ok=True)
                    final_out = out_arg / f.name
                else:
                    final_out = out_arg
            else:
                final_out = f.with_name(f"{f.stem}_layered{f.suffix}")

            work_out_dxf = final_out if final_out.suffix.lower() == ".dxf" else (tmp_dir / f"out_{idx}.dxf")
            rep = cad_autolayer.autolayer_dxf(
                work_in_dxf,
                work_out_dxf,
                explicit_map=explicit_map,
                normalize_bylayer=not args.keep_overrides,
                include_blocks=not args.no_blocks,
                purge_unused=not args.no_purge,
            )

            if final_out.suffix.lower() != ".dxf":
                if cli_path is None:
                    cli_path = resolve_cli()
                final_out.parent.mkdir(parents=True, exist_ok=True)
                res = subprocess.run(
                    [cli_path, "convert", str(work_out_dxf), str(final_out)],
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                )
                if res.returncode != 0 or not final_out.is_file():
                    print(f"[ERROR] Failed to export {final_out}: {(res.stderr or res.stdout).strip()}", file=sys.stderr)
                    return 1

            rep["input"] = str(f)
            rep["output"] = str(final_out)
            results.append(rep)
            if not args.json:
                counts_s = ", ".join(f"{k}:{v}" for k, v in rep["layer_counts"].items())
                print(f"[AUTO-LAYER] {f.name} -> {final_out.name} | {counts_s}")

    if args.json:
        print(json.dumps(results if len(results) > 1 else results[0], ensure_ascii=False, indent=2))
    return 0


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="CADCraft batch, style-profile & review helper")
    sub = p.add_subparsers(dest="subcommand", required=True)

    p_ins = sub.add_parser("inspect", help="Inspect CAD files or folders in parallel")
    p_ins.add_argument("paths", nargs="+", help="Files or directories containing .jww/.dxf/.dwg")
    p_ins.add_argument("--json", action="store_true", help="Output raw JSON array")
    p_ins.add_argument("--workers", type=int, default=6, help="Max parallel workers")
    p_ins.set_defaults(func=cmd_inspect)

    p_lint = sub.add_parser("lint", help="Zero-token geometry & style lint on DXF/DWG/JWW files")
    p_lint.add_argument("paths", nargs="+", help="Files or directories containing .dxf/.jww/.dwg")
    p_lint.add_argument("--allowed-heights", help="Comma-separated allowed text heights (e.g. 2.5,3.5,5.0)")
    p_lint.add_argument("--ignore-layers", help="Comma-separated layer names to skip")
    p_lint.add_argument("--check-aux", action="store_true", help="Also flag text crossing auxiliary/center/grid layers")
    p_lint.add_argument("--no-underline-allowance", action="store_true", help="Flag lines grazing top/bottom of text")
    p_lint.add_argument("--strict", action="store_true", help="Treat warnings as FAIL (exit code 1)")
    p_lint.add_argument("--max-issues", type=int, default=30, help="Max issues to display per file in text mode")
    p_lint.add_argument("--profile", help="Explicit path to .cadcraft-profile.json")
    p_lint.add_argument("--no-profile", action="store_true", help="Ignore lint config in .cadcraft-profile.json")
    p_lint.add_argument("--json", action="store_true", help="Output structured JSON")
    p_lint.set_defaults(func=cmd_lint)

    p_al = sub.add_parser("auto-layer", help="Summarize or automatically separate/normalize CAD layers")
    p_al.add_argument("action", choices=["summarize", "apply"], help="'summarize' existing layers or 'apply' classification")
    p_al.add_argument("paths", nargs="+", help="Files or directories (.dxf/.jww/.dwg)")
    p_al.add_argument("-o", "--out", help="Output file or directory (default: <stem>_layered<ext>)")
    p_al.add_argument("--in-place", action="store_true", help="Overwrite input files in place")
    p_al.add_argument("--map", help="Remap rules: JSON file, JSON string, or 'OLD1=D-STR,OLD2=D-EQUIP'")
    p_al.add_argument("--keep-overrides", action="store_true", help="Keep entity-level color/lineweight overrides instead of ByLayer")
    p_al.add_argument("--no-blocks", action="store_true", help="Do not reclassify entities inside block definitions")
    p_al.add_argument("--no-purge", action="store_true", help="Keep empty unused layers after reclassification")
    p_al.add_argument("--json", action="store_true", help="Output structured JSON")
    p_al.set_defaults(func=cmd_autolayer)

    p_prof = sub.add_parser("profile", help="Manage .cadcraft-profile.json style settings")
    p_prof.add_argument("action", choices=["show", "presets", "init", "set"], help="Profile operation")
    p_prof.add_argument("--dir", default=".", help="Workspace/project directory for .cadcraft-profile.json")
    p_prof.add_argument("--preset", choices=list(PRESETS), help="Base preset name")
    p_prof.add_argument("--color-mode", choices=["preserve", "mono", "accent-red"], help="Color mode")
    p_prof.add_argument("--paper", choices=["auto", "A0", "A1", "A2", "A3", "A4"], help="Target PDF paper")
    p_prof.add_argument("--lineweights", choices=["on", "off"], help="Enable or disable lineweights")
    p_prof.add_argument("--lw-scale", type=float, help="Multiply current lineweight scale (e.g. 0.7 for thinner)")
    p_prof.add_argument("--frame-lw", type=float, help="Frame lineweight in mm")
    p_prof.add_argument("--object-lw", type=float, help="Main object lineweight in mm")
    p_prof.add_argument("--accent-lw", type=float, help="Accent/new object lineweight in mm")
    p_prof.add_argument("--dim-lw", type=float, help="Dimension/leader/aux lineweight in mm")
    p_prof.add_argument("--text-lw", type=float, help="Text/table stroke lineweight in mm")
    p_prof.add_argument("--accent-layers", help="Comma-separated layer name substrings to highlight in accent-red")
    p_prof.set_defaults(func=cmd_profile)

    p_sty = sub.add_parser("style-preview", help="Generate 3-preset visual comparison sheet (PDF or PNG)")
    p_sty.add_argument("input", help="Sample drawing (.jww/.dxf/.dwg)")
    p_sty.add_argument("-o", "--out", required=True, help="Output .pdf or .png path")
    p_sty.add_argument(
        "--presets",
        default="crisp-mono,jww-standard,accent-red",
        help="Comma-separated up to 3 preset names",
    )
    p_sty.add_argument("--window", help="Optional zoom window x0,y0,x1,y1 around dense details")
    p_sty.add_argument("--render-width", type=int, default=2200, help="Render width in px per preset panel")
    p_sty.set_defaults(func=cmd_style_preview)

    p_conv = sub.add_parser("convert", help="Batch convert/plot CAD files (auto-applies .cadcraft-profile.json if present)")
    p_conv.add_argument("paths", nargs="+", help="Files or directories")
    p_conv.add_argument("--to", required=True, choices=["jww", "pdf", "png", "svg", "dxf", "dwg"])
    p_conv.add_argument("--out-dir", help="Output directory (defaults to alongside input)")
    p_conv.add_argument("--window", help="Model window x0,y0,x1,y1 for image/PDF exports")
    p_conv.add_argument("--preset", choices=list(PRESETS), help="Override preset for this export")
    p_conv.add_argument("--profile", help="Explicit path to .cadcraft-profile.json")
    p_conv.add_argument("--no-profile", action="store_true", help="Ignore .cadcraft-profile.json and use raw CLI convert")
    p_conv.add_argument("--paper", choices=["auto", "A0", "A1", "A2", "A3", "A4"], help="Override PDF paper")
    p_conv.add_argument("--in-place", action="store_true", help="Allow overwriting input file")
    p_conv.add_argument("--white-png", action="store_true", help="Render PNG on white paper via MCP")
    p_conv.add_argument("--width", type=int, help="PNG width in pixels")
    p_conv.add_argument("--workers", type=int, default=6, help="Max parallel workers")
    p_conv.set_defaults(func=cmd_convert)

    p_cmp = sub.add_parser("compare-pdf", help="Generate Side-by-Side Before/After review PDF")
    p_cmp.add_argument("--spec", required=True, help="Path to JSON specification file")
    p_cmp.add_argument("-o", "--out", required=True, help="Output PDF path")
    p_cmp.add_argument("--preset", choices=list(PRESETS), help="Optional style preset to apply when rendering")
    p_cmp.add_argument("--profile", help="Explicit path to .cadcraft-profile.json")
    p_cmp.add_argument("--no-profile", action="store_true", help="Ignore .cadcraft-profile.json")
    p_cmp.add_argument("--render-width", type=int, default=2200, help="Render width in px per panel")
    p_cmp.set_defaults(func=cmd_compare_pdf)

    return p


def _normalize_negative_window_argv(argv: list[str]) -> list[str]:
    """Allow `--window -150,-140,150,140` (negative JWW coordinates) without requiring `--window=`."""
    out: list[str] = []
    i = 0
    while i < len(argv):
        if argv[i] == "--window" and i + 1 < len(argv) and "," in argv[i + 1]:
            out.append(f"--window={argv[i + 1]}")
            i += 2
            continue
        out.append(argv[i])
        i += 1
    return out


def main() -> int:
    parser = build_parser()
    args = parser.parse_args(_normalize_negative_window_argv(sys.argv[1:]))
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
