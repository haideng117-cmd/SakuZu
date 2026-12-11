#!/usr/bin/env python3
"""Automatic layer classification, normalization & low-token summarization for CAD drawings.

Supports three real-world scenarios:
  1. Vector PDF imports (`pdfimport`) or `Layer 0` flat drawings where everything is exploded
     into raw LINE / LWPOLYLINE / TEXT / SOLID entities.
  2. JWW (`0_0`..`F_F`) or third-party DXF/DWG drawings with arbitrary layer names / pen colors
     that need to be unified into standard role-based layers (`D-FRAME`, `D-TTL`, `D-TBL`,
     `D-DIM`, `D-CENTER`, `D-HIDDEN`, `D-HATCH`, `D-BGD`, `D-ADD`, `D-STR`, `D-EQUIP`,
     `D-PIPE`, `D-OBJ`, `D-TXT`).
  3. Token-efficient layer summarization (`summarize`) + explicit dictionary remapping (`--map`)
     when an agent wants to inspect ambiguous vendor layers in a few hundred tokens.
"""

from __future__ import annotations

from collections import Counter, defaultdict
import json
import math
from pathlib import Path
import re
from typing import Any

import ezdxf
from ezdxf.entities import DXFGraphic

import cad_lint

# Standard layer catalog (100% compatible with cad_helper.classify_layer_role & cad_lint)
STANDARD_LAYERS: dict[str, dict[str, Any]] = {
    "D-FRAME": {"color": 7, "linetype": "Continuous", "desc": "図枠・外枠"},
    "D-TTL": {"color": 7, "linetype": "Continuous", "desc": "表題欄（罫線・文字）"},
    "D-TBL": {"color": 7, "linetype": "Continuous", "desc": "機器表・一覧表（罫線・文字）"},
    "D-TXT": {"color": 7, "linetype": "Continuous", "desc": "一般文字・注記"},
    "D-DIM": {"color": 7, "linetype": "Continuous", "desc": "寸法・引出線・矢印・寸法値"},
    "D-CENTER": {"color": 1, "linetype": "CENTER", "desc": "中心線・通り芯"},
    "D-HIDDEN": {"color": 8, "linetype": "HIDDEN", "desc": "隠れ線・破線"},
    "D-HATCH": {"color": 8, "linetype": "Continuous", "desc": "ハッチング・塗り"},
    "D-BGD": {"color": 8, "linetype": "Continuous", "desc": "既設・参考・背景"},
    "D-ADD": {"color": 1, "linetype": "Continuous", "desc": "新設・変更・朱書き強調"},
    "D-STR": {"color": 7, "linetype": "Continuous", "desc": "基礎・躯体・架台・柵"},
    "D-EQUIP": {"color": 7, "linetype": "Continuous", "desc": "機器・制御盤・開閉器・ポンプ"},
    "D-PIPE": {"color": 7, "linetype": "Continuous", "desc": "配管・電線管・ダクト・ラック"},
    "D-OBJ": {"color": 7, "linetype": "Continuous", "desc": "一般外形線"},
}

# Generic / meaningless layer names that should NOT lock an entity's semantic category
_GENERIC_LAYER_RE = re.compile(
    r"^(0|defpoints|layer\s*\d*|レイヤ\s*\d*|pdf_.*|import.*|[0-9a-f]_[0-9a-f]|pen_?\d+|level\s*\d+|default|none|無題.*)$",
    re.IGNORECASE,
)

# Dimension-like text pattern: numbers, commas, decimals, tolerances, phi/dia/R/t/sq prefixes
_DIM_TEXT_RE = re.compile(
    r"^[\s\(\)\[\]φΦ⌀Rr□tT×xX±+\-0-9,\./°度~～=A-Za-z]{1,18}$"
)
_HAS_DIGIT_RE = re.compile(r"\d")

# Semantic keyword rules for nearby/internal text propagation & meaningful layer names
SEMANTIC_KEYWORDS: list[tuple[str, tuple[str, ...]]] = [
    ("D-ADD", ("新設", "増設", "追加", "変更", "改修", "更新", "朱書", "撤去", "NEW", "ADD", "MOD")),
    ("D-BGD", ("既設", "既存", "現況", "参考", "EXIST", "BGD", "REF")),
    (
        "D-EQUIP",
        (
            "制御盤", "分電盤", "配電盤", "動力盤", "操作盤", "端子盤", "中継盤", "開閉器",
            "キュービクル", "変圧器", "トランス", "ポンプ", "モータ", "電動機", "ファン",
            "ブロワ", "コンプレッサ", "発電機", "計器", "水位計", "流量計", "カメラ",
            "照明", "器具", "盤", "EQUIP", "PANEL", "ELC", "MACH",
        ),
    ),
    (
        "D-PIPE",
        (
            "配管", "電線管", "FEP", "VE", "PF", "CD", "SGP", "SUS304", "VP", "HIVP",
            "ダクト", "ケーブルラック", "ラック", "トラフ", "ピット", "ハンドホール",
            "プルボックス", "接地", "アース", "ケーブル", "配線", "PIPE", "DUCT", "COND",
        ),
    ),
    (
        "D-STR",
        (
            "基礎", "コンクリート", "無収縮", "モルタル", "砕石", "割栗", "アンカー",
            "架台", "支柱", "ブラケット", "チャンネル", "アングル", "スラブ", "躯体",
            "壁", "柱", "梁", "床", "屋根", "フード", "階段", "タラップ", "手摺",
            "安全柵", "防護柵", "フェンス", "扉", "ピット枠", "グレーチング",
            "GL", "FL", "EL", "STR", "FND", "WALL", "FENCE",
        ),
    ),
]


def _ensure_standard_layers(doc: ezdxf.document.Drawing, used_layers: set[str]) -> None:
    if "CENTER" not in doc.linetypes:
        try:
            doc.linetypes.add("CENTER", pattern=[12.0, 8.0, -2.0, 2.0, -2.0])
        except Exception:
            pass
    if "HIDDEN" not in doc.linetypes:
        try:
            doc.linetypes.add("HIDDEN", pattern=[6.0, 4.0, -2.0])
        except Exception:
            pass

    for lname in sorted(used_layers):
        spec = STANDARD_LAYERS.get(lname)
        if not spec:
            continue
        if lname not in doc.layers:
            lt = spec["linetype"] if spec["linetype"] in doc.linetypes else "Continuous"
            doc.layers.add(lname, color=spec["color"], linetype=lt)


def _infer_layer_from_name(layer_name: str) -> str | None:
    """If the existing layer name already carries clear engineering semantics, map it directly."""
    s = layer_name.strip()
    if not s or _GENERIC_LAYER_RE.match(s):
        return None
    if s in STANDARD_LAYERS:
        return s
    u = s.upper()

    if any(k in u for k in ("FRAME", "FRAM", "BORDER", "WAKU", "図枠", "外枠")):
        return "D-FRAME"
    if any(k in u for k in ("TITLE", "TTL", "表題")):
        return "D-TTL"
    if any(k in u for k in ("TABLE", "TBL", "一覧", "機器表", "部品表")):
        return "D-TBL"
    if any(k in u for k in ("CENTER", "CEN", "AXIS", "中心", "通り芯", "基準線")):
        return "D-CENTER"
    if any(k in u for k in ("HIDDEN", "HID", "隠れ", "破線")):
        return "D-HIDDEN"
    if any(k in u for k in ("DIM", "LEAD", "寸法", "引出")):
        return "D-DIM"
    if any(k in u for k in ("HATCH", "PAT", "ハッチ", "塗")):
        return "D-HATCH"
    if any(k in u for k in ("TEXT", "TXT", "NOTE", "文字", "注記")):
        return "D-TXT"

    for target, kws in SEMANTIC_KEYWORDS:
        if any(kw.upper() in u for kw in kws):
            return target
    return None


def _effective_linetype(ent: DXFGraphic, doc: ezdxf.document.Drawing) -> str:
    lt = str(getattr(ent.dxf, "linetype", "ByLayer") or "ByLayer")
    if lt.upper() in ("BYLAYER", "BYBLOCK", ""):
        lyr_name = str(getattr(ent.dxf, "layer", "0"))
        if lyr_name in doc.layers:
            lt = str(doc.layers.get(lyr_name).dxf.linetype or "Continuous")
    return lt.upper()


def _effective_color_hint(ent: DXFGraphic, doc: ezdxf.document.Drawing) -> str | None:
    """Detect strong red (accent/new) or muted gray (background/existing) color signals."""
    # TrueColor check (e.g. JWW palette or PDF import RGB)
    if ent.dxf.hasattr("true_color"):
        tc = int(ent.dxf.true_color)
        r = (tc >> 16) & 0xFF
        g = (tc >> 8) & 0xFF
        b = tc & 0xFF
        if r >= 180 and g <= 70 and b <= 70:
            return "red"
        if 115 <= r <= 215 and abs(r - g) <= 15 and abs(g - b) <= 15:
            return "gray"

    col = int(getattr(ent.dxf, "color", 256))
    if col == 256:
        lyr_name = str(getattr(ent.dxf, "layer", "0"))
        if lyr_name in doc.layers:
            lyr = doc.layers.get(lyr_name)
            if lyr.dxf.hasattr("true_color"):
                tc = int(lyr.dxf.true_color)
                r, g, b = (tc >> 16) & 0xFF, (tc >> 8) & 0xFF, tc & 0xFF
                if r >= 180 and g <= 70 and b <= 70:
                    return "red"
                if 115 <= r <= 215 and abs(r - g) <= 15 and abs(g - b) <= 15:
                    return "gray"
            col = abs(int(getattr(lyr.dxf, "color", 7)))

    if col in (1, 10, 11, 12):
        return "red"
    if col in (8, 9, 250, 251, 252, 253, 254):
        return "gray"
    return None


def _entity_bbox_and_points(ent: DXFGraphic) -> tuple[tuple[float, float, float, float] | None, list[tuple[float, float]]]:
    """Return (AABB, endpoints/vertices) for fast geometric topology analysis."""
    dt = ent.dxftype()
    if dt == "LINE":
        p1 = (float(ent.dxf.start.x), float(ent.dxf.start.y))
        p2 = (float(ent.dxf.end.x), float(ent.dxf.end.y))
        return (min(p1[0], p2[0]), min(p1[1], p2[1]), max(p1[0], p2[0]), max(p1[1], p2[1])), [p1, p2]
    if dt == "LWPOLYLINE":
        pts = [(float(x), float(y)) for x, y in ent.get_points("xy")]
        if not pts:
            return None, []
        xs, ys = [p[0] for p in pts], [p[1] for p in pts]
        return (min(xs), min(ys), max(xs), max(ys)), pts
    if dt == "POLYLINE":
        pts = [(float(v.dxf.location.x), float(v.dxf.location.y)) for v in ent.vertices]
        if not pts:
            return None, []
        xs, ys = [p[0] for p in pts], [p[1] for p in pts]
        return (min(xs), min(ys), max(xs), max(ys)), pts
    if dt == "CIRCLE":
        cx, cy = float(ent.dxf.center.x), float(ent.dxf.center.y)
        r = float(ent.dxf.radius)
        return (cx - r, cy - r, cx + r, cy + r), [(cx - r, cy), (cx + r, cy), (cx, cy - r), (cx, cy + r)]
    if dt == "ARC":
        cx, cy = float(ent.dxf.center.x), float(ent.dxf.center.y)
        r = float(ent.dxf.radius)
        a0, a1 = math.radians(float(ent.dxf.start_angle)), math.radians(float(ent.dxf.end_angle))
        p0 = (cx + r * math.cos(a0), cy + r * math.sin(a0))
        p1 = (cx + r * math.cos(a1), cy + r * math.sin(a1))
        return (cx - r, cy - r, cx + r, cy + r), [p0, p1]
    if dt == "SOLID":
        pts = []
        for attr in ("vtx0", "vtx1", "vtx2", "vtx3"):
            if ent.dxf.hasattr(attr):
                v = getattr(ent.dxf, attr)
                pts.append((float(v.x), float(v.y)))
        if not pts:
            return None, []
        xs, ys = [p[0] for p in pts], [p[1] for p in pts]
        return (min(xs), min(ys), max(xs), max(ys)), pts
    if dt == "HATCH":
        pts = []
        try:
            for path in ent.paths:
                if hasattr(path, "vertices"):
                    for v in path.vertices:
                        pts.append((float(v[0]), float(v[1])))
                elif hasattr(path, "edges"):
                    for edge in path.edges:
                        if hasattr(edge, "start"):
                            pts.append((float(edge.start[0]), float(edge.start[1])))
                        if hasattr(edge, "end"):
                            pts.append((float(edge.end[0]), float(edge.end[1])))
        except Exception:
            pass
        if not pts:
            return None, []
        xs, ys = [p[0] for p in pts], [p[1] for p in pts]
        return (min(xs), min(ys), max(xs), max(ys)), pts
    if dt in ("TEXT", "MTEXT"):
        tb = cad_lint._extract_text_entity(ent)
        if tb:
            return (tb.x0, tb.y0, tb.x1, tb.y1), [(tb.cx, tb.cy)]
    return None, []


def _detect_tables_and_titleblock(
    entities: list[DXFGraphic],
    bboxes: list[tuple[float, float, float, float] | None],
    sheet_box: tuple[float, float, float, float] | None,
) -> list[tuple[tuple[float, float, float, float], str]]:
    """Detect orthogonal table grids (3+ horizontal & 2+ vertical lines) and classify as D-TTL or D-TBL."""
    horiz: list[tuple[int, float, float, float]] = []  # (idx, y, x0, x1)
    vert: list[tuple[int, float, float, float]] = []  # (idx, x, y0, y1)

    for idx, ent in enumerate(entities):
        dt = ent.dxftype()
        if dt == "LINE":
            x1, y1 = float(ent.dxf.start.x), float(ent.dxf.start.y)
            x2, y2 = float(ent.dxf.end.x), float(ent.dxf.end.y)
            if abs(y2 - y1) <= 0.15 and abs(x2 - x1) >= 15.0:
                horiz.append((idx, 0.5 * (y1 + y2), min(x1, x2), max(x1, x2)))
            elif abs(x2 - x1) <= 0.15 and abs(y2 - y1) >= 8.0:
                vert.append((idx, 0.5 * (x1 + x2), min(y1, y2), max(y1, y2)))
        elif dt == "LWPOLYLINE":
            pts = [(float(x), float(y)) for x, y in ent.get_points("xy")]
            if ent.closed and len(pts) >= 3:
                pts = pts + [pts[0]]
            for i in range(len(pts) - 1):
                x1, y1 = pts[i]
                x2, y2 = pts[i + 1]
                if abs(y2 - y1) <= 0.15 and abs(x2 - x1) >= 15.0:
                    horiz.append((idx, 0.5 * (y1 + y2), min(x1, x2), max(x1, x2)))
                elif abs(x2 - x1) <= 0.15 and abs(y2 - y1) >= 8.0:
                    vert.append((idx, 0.5 * (x1 + x2), min(y1, y2), max(y1, y2)))

    if len(horiz) < 3 or len(vert) < 2:
        return []

    # Exclude full-sheet outer frame lines from table grid clustering
    if sheet_box:
        sw = sheet_box[2] - sheet_box[0]
        sh = sheet_box[3] - sheet_box[1]
        horiz = [h for h in horiz if (h[3] - h[2]) < sw * 0.88]
        vert = [v for v in vert if (v[3] - v[2]) < sh * 0.88]

    # Cluster overlapping H and V lines using Union-Find
    n_h = len(horiz)
    n_v = len(vert)
    parent = list(range(n_h + n_v))

    def find(a: int) -> int:
        while parent[a] != a:
            parent[a] = parent[parent[a]]
            a = parent[a]
        return a

    def union(a: int, b: int) -> None:
        ra, rb = find(a), find(b)
        if ra != rb:
            parent[ra] = rb

    tol = 1.5
    for hi, (_, y, hx0, hx1) in enumerate(horiz):
        for vi, (_, x, vy0, vy1) in enumerate(vert):
            if (hx0 - tol <= x <= hx1 + tol) and (vy0 - tol <= y <= vy1 + tol):
                union(hi, n_h + vi)

    groups: dict[int, tuple[list[int], list[int]]] = defaultdict(lambda: ([], []))
    for hi in range(n_h):
        groups[find(hi)][0].append(hi)
    for vi in range(n_v):
        groups[find(n_h + vi)][1].append(vi)

    # Compute text centers once so true tables require multi-cell text occupancy
    text_centers: list[tuple[float, float]] = []
    for ent in entities:
        if ent.dxftype() in ("TEXT", "MTEXT"):
            tb = cad_lint._extract_text_entity(ent)
            if tb:
                text_centers.append((tb.cx, tb.cy))

    results: list[tuple[tuple[float, float, float, float], str]] = []
    for h_idxs, v_idxs in groups.values():
        distinct_ys = sorted({round(horiz[i][1], 0) for i in h_idxs})
        distinct_xs = sorted({round(vert[i][1], 0) for i in v_idxs})
        # Require at least 3 vertical grid lines (>= 2 columns) AND 3 horizontal grid lines (>= 2 rows)
        # so stacked equipment/foundation boxes (only 2 vertical sides) are never mistaken for a table.
        if len(distinct_ys) < 3 or len(distinct_xs) < 3:
            continue
        x0 = min(min(horiz[i][2] for i in h_idxs), min(vert[i][1] for i in v_idxs))
        x1 = max(max(horiz[i][3] for i in h_idxs), max(vert[i][1] for i in v_idxs))
        y0 = min(min(horiz[i][1] for i in h_idxs), min(vert[i][2] for i in v_idxs))
        y1 = max(max(horiz[i][1] for i in h_idxs), max(vert[i][3] for i in v_idxs))
        gw, gh = x1 - x0, y1 - y0
        if gw < 25.0 or gh < 10.0:
            continue
        # Real tables have >=3 horizontal rules spanning most of the table width,
        # and >=3 vertical rules spanning a substantial portion of the table height.
        full_h_ys = {round(horiz[i][1], 0) for i in h_idxs if (horiz[i][3] - horiz[i][2]) >= gw * 0.75}
        tall_v_xs = {round(vert[i][1], 0) for i in v_idxs if (vert[i][3] - vert[i][2]) >= gh * 0.30}
        if len(full_h_ys) < 3 or len(tall_v_xs) < 3:
            continue
        # Require at least 2 text items inside the grid (or 1 if in bottom-right titleblock zone)
        texts_inside = sum(1 for tx, ty in text_centers if x0 - 1.0 <= tx <= x1 + 1.0 and y0 - 1.0 <= ty <= y1 + 1.0)

        # Title block usually sits in the bottom-right corner (or bottom strip) of the drawing frame
        role = "D-TBL"
        if sheet_box:
            sx0, sy0, sx1, sy1 = sheet_box
            sw, sh = sx1 - sx0, sy1 - sy0
            if x1 >= sx1 - sw * 0.12 and y0 <= sy0 + sh * 0.15:
                role = "D-TTL"
        min_texts = 1 if role == "D-TTL" else 2
        if texts_inside < min_texts:
            continue
        results.append(((x0 - 0.8, y0 - 0.8, x1 + 0.8, y1 + 0.8), role))

    return results


def _match_semantic_keywords(texts: list[str]) -> str | None:
    joined = " ".join(texts).upper()
    for target, kws in SEMANTIC_KEYWORDS:
        for kw in kws:
            if kw.upper() in joined:
                return target
    return None


def classify_layout_entities(
    entities: list[DXFGraphic],
    doc: ezdxf.document.Drawing,
    explicit_map: dict[str, str] | None = None,
    detect_sheet_frame: bool = True,
) -> dict[int, str]:
    """Classify a list of entities (modelspace or block definition) into STANDARD_LAYERS."""
    n = len(entities)
    assigned: dict[int, str] = {}
    bboxes: list[tuple[float, float, float, float] | None] = [None] * n
    pts_list: list[list[tuple[float, float]]] = [[] for _ in range(n)]
    text_objs: dict[int, cad_lint.TextBox] = {}

    for i, ent in enumerate(entities):
        bb, pts = _entity_bbox_and_points(ent)
        bboxes[i] = bb
        pts_list[i] = pts
        if ent.dxftype() in ("TEXT", "MTEXT"):
            tb = cad_lint._extract_text_entity(ent)
            if tb:
                text_objs[i] = tb

    # Compute overall sheet bounding box
    valid_bbs = [b for b in bboxes if b is not None]
    sheet_box: tuple[float, float, float, float] | None = None
    if valid_bbs:
        sx0 = min(b[0] for b in valid_bbs)
        sy0 = min(b[1] for b in valid_bbs)
        sx1 = max(b[2] for b in valid_bbs)
        sy1 = max(b[3] for b in valid_bbs)
        if (sx1 - sx0) >= 120.0 and (sy1 - sy0) >= 80.0:
            sheet_box = (sx0, sy0, sx1, sy1)

    norm_map = {k.strip().upper(): v for k, v in (explicit_map or {}).items()}

    # --- Pass 1: Explicit remap, existing semantic layer names, entity types, linetypes, color signals ---
    for i, ent in enumerate(entities):
        orig_layer = str(getattr(ent.dxf, "layer", "0")).strip()
        if orig_layer.upper() in norm_map:
            assigned[i] = norm_map[orig_layer.upper()]
            continue

        by_name = _infer_layer_from_name(orig_layer)
        if by_name:
            assigned[i] = by_name
            continue

        dt = ent.dxftype()
        if dt in ("DIMENSION", "LEADER", "MLEADER"):
            assigned[i] = "D-DIM"
            continue

        lt = _effective_linetype(ent, doc)
        if any(k in lt for k in ("CENTER", "DASHDOT", "一点鎖")):
            assigned[i] = "D-CENTER"
            continue
        if any(k in lt for k in ("HIDDEN", "DASH", "DOT", "破線", "点線")):
            assigned[i] = "D-HIDDEN"
            continue

        col_hint = _effective_color_hint(ent, doc)
        if col_hint == "red":
            assigned[i] = "D-ADD"
            continue
        if col_hint == "gray" and dt not in ("TEXT", "MTEXT"):
            assigned[i] = "D-BGD"
            continue

    # --- Pass 2: Outer sheet frame detection (`D-FRAME`) ---
    if detect_sheet_frame and sheet_box is not None:
        sx0, sy0, sx1, sy1 = sheet_box
        sw, sh = sx1 - sx0, sy1 - sy0
        border_band = min(15.0, min(sw, sh) * 0.045)
        for i, ent in enumerate(entities):
            if i in assigned:
                continue
            bb = bboxes[i]
            if bb is None:
                continue
            dt = ent.dxftype()
            # Closed border rectangle spanning >= 88% of drawing extents
            if dt in ("LWPOLYLINE", "POLYLINE") and (bb[2] - bb[0]) >= sw * 0.88 and (bb[3] - bb[1]) >= sh * 0.88:
                assigned[i] = "D-FRAME"
            elif dt == "LINE":
                # Individual outer border lines hugging the perimeter
                if (bb[2] - bb[0]) >= sw * 0.88 and (abs(bb[1] - sy0) <= border_band or abs(bb[3] - sy1) <= border_band):
                    assigned[i] = "D-FRAME"
                elif (bb[3] - bb[1]) >= sh * 0.88 and (abs(bb[0] - sx0) <= border_band or abs(bb[2] - sx1) <= border_band):
                    assigned[i] = "D-FRAME"

    # --- Pass 3: Table grids & Title block (`D-TTL` / `D-TBL`) ---
    table_regions = _detect_tables_and_titleblock(entities, bboxes, sheet_box if detect_sheet_frame else None)
    if table_regions:
        for i, ent in enumerate(entities):
            if i in assigned:
                continue
            bb = bboxes[i]
            if bb is None:
                continue
            for (tx0, ty0, tx1, ty1), role in table_regions:
                if bb[0] >= tx0 and bb[1] >= ty0 and bb[2] <= tx1 and bb[3] <= ty1:
                    assigned[i] = role
                    break

    # --- Pass 4: Exploded arrowheads, dimension lines, leaders & dimension numerals (`D-DIM`) ---
    arrow_tips: list[tuple[float, float]] = []
    # 4a. Small filled triangles (SOLID / HATCH / closed 3-4 pt LWPOLYLINE, size 0.6..7.0mm)
    for i, ent in enumerate(entities):
        if i in assigned:
            continue
        dt = ent.dxftype()
        bb = bboxes[i]
        if bb is None:
            continue
        bw, bh = bb[2] - bb[0], bb[3] - bb[1]
        diag = math.hypot(bw, bh)
        if 0.6 <= diag <= 7.5:
            is_small_arrow = False
            if dt in ("SOLID", "HATCH") and 3 <= len(pts_list[i]) <= 5:
                is_small_arrow = True
            elif dt == "LWPOLYLINE" and ent.closed and 3 <= len(pts_list[i]) <= 4:
                is_small_arrow = True
            if is_small_arrow:
                assigned[i] = "D-DIM"
                for px, py in pts_list[i]:
                    arrow_tips.append((px, py))

    # 4b. Open V-tick arrowheads: two short segments (0.7..6.5mm) sharing an endpoint at 12..65 deg
    short_lines: list[tuple[int, float, float, float, float]] = []
    for i, ent in enumerate(entities):
        if i in assigned or ent.dxftype() != "LINE":
            continue
        (x1, y1), (x2, y2) = pts_list[i]
        ln = math.hypot(x2 - x1, y2 - y1)
        if 0.7 <= ln <= 6.5:
            short_lines.append((i, x1, y1, x2, y2))

    ep_buckets: dict[tuple[int, int], list[tuple[int, float, float]]] = defaultdict(list)
    for idx_s, x1, y1, x2, y2 in short_lines:
        ep_buckets[(round(x1 * 2), round(y1 * 2))].append((idx_s, x2 - x1, y2 - y1))
        ep_buckets[(round(x2 * 2), round(y2 * 2))].append((idx_s, x1 - x2, y1 - y2))

    for (bx, by), items in ep_buckets.items():
        if len(items) < 2 or len(items) > 6:
            continue
        for a_i in range(len(items)):
            i1, vx1, vy1 = items[a_i]
            l1 = math.hypot(vx1, vy1)
            for b_i in range(a_i + 1, len(items)):
                i2, vx2, vy2 = items[b_i]
                l2 = math.hypot(vx2, vy2)
                if abs(l1 - l2) > max(l1, l2) * 0.35:
                    continue
                cos_ang = max(-1.0, min(1.0, (vx1 * vx2 + vy1 * vy2) / max(l1 * l2, 1e-9)))
                ang = math.degrees(math.acos(cos_ang))
                if 12.0 <= ang <= 65.0:
                    assigned[i1] = "D-DIM"
                    assigned[i2] = "D-DIM"
                    arrow_tips.append((bx / 2.0, by / 2.0))

    # 4c. Lines starting/ending at arrow tips (dimension lines & leader shafts + connected leader shelves)
    leader_targets: list[tuple[float, float, float, float]] = []  # (tip_x, tip_y, shelf_x, shelf_y)
    dim_segments: list[tuple[float, float, float, float]] = []
    if arrow_tips:
        tip_cells: dict[tuple[int, int], list[tuple[float, float]]] = defaultdict(list)
        for tx, ty in arrow_tips:
            tip_cells[(int(tx // 4), int(ty // 4))].append((tx, ty))

        def _near_arrow(px: float, py: float, tol: float = 1.2) -> bool:
            cx, cy = int(px // 4), int(py // 4)
            for dx in (-1, 0, 1):
                for dy in (-1, 0, 1):
                    for tx, ty in tip_cells.get((cx + dx, cy + dy), ()):
                        if math.hypot(px - tx, py - ty) <= tol:
                            return True
            return False

        shelf_joints: list[tuple[float, float, float, float]] = []  # (joint_x, joint_y, tip_x, tip_y)
        for i, ent in enumerate(entities):
            if i in assigned:
                continue
            dt = ent.dxftype()
            if dt == "LINE":
                (x1, y1), (x2, y2) = pts_list[i]
                n1, n2 = _near_arrow(x1, y1), _near_arrow(x2, y2)
                if n1 or n2:
                    assigned[i] = "D-DIM"
                    dim_segments.append((x1, y1, x2, y2))
                    if n1 and not n2:
                        shelf_joints.append((x2, y2, x1, y1))
                    elif n2 and not n1:
                        shelf_joints.append((x1, y1, x2, y2))
            elif dt == "LWPOLYLINE" and not ent.closed and 2 <= len(pts_list[i]) <= 4:
                p_first, p_last = pts_list[i][0], pts_list[i][-1]
                if _near_arrow(p_first[0], p_first[1]):
                    assigned[i] = "D-DIM"
                    leader_targets.append((p_first[0], p_first[1], p_last[0], p_last[1]))
                elif _near_arrow(p_last[0], p_last[1]):
                    assigned[i] = "D-DIM"
                    leader_targets.append((p_last[0], p_last[1], p_first[0], p_first[1]))

        # Attach horizontal leader shelves connected to angled leader shafts
        if shelf_joints:
            for i, ent in enumerate(entities):
                if i in assigned or ent.dxftype() != "LINE":
                    continue
                (x1, y1), (x2, y2) = pts_list[i]
                if abs(y2 - y1) <= 0.2:
                    for jx, jy, tx, ty in shelf_joints:
                        if math.hypot(x1 - jx, y1 - jy) <= 1.0:
                            assigned[i] = "D-DIM"
                            leader_targets.append((tx, ty, 0.5 * (x1 + x2), y1))
                            break
                        if math.hypot(x2 - jx, y2 - jy) <= 1.0:
                            assigned[i] = "D-DIM"
                            leader_targets.append((tx, ty, 0.5 * (x1 + x2), y2))
                            break

    # 4d. Dimension numeral texts sitting right beside detected dimension lines
    if dim_segments:
        for i, tb in text_objs.items():
            if i in assigned:
                continue
            raw_t = tb.text.strip()
            if not (_HAS_DIGIT_RE.search(raw_t) and _DIM_TEXT_RE.match(raw_t)):
                continue
            for x1, y1, x2, y2 in dim_segments:
                # Distance from text center to dimension segment
                dx, dy = x2 - x1, y2 - y1
                l2 = dx * dx + dy * dy
                if l2 < 1e-6:
                    continue
                t = max(0.0, min(1.0, ((tb.cx - x1) * dx + (tb.cy - y1) * dy) / l2))
                px, py = x1 + t * dx, y1 + t * dy
                if math.hypot(tb.cx - px, tb.cy - py) <= max(4.0, tb.height * 1.6):
                    assigned[i] = "D-DIM"
                    break

    # --- Pass 5: Connected-component clustering & semantic text propagation ---
    geom_idxs = [
        i
        for i, ent in enumerate(entities)
        if i not in assigned and ent.dxftype() in ("LINE", "LWPOLYLINE", "POLYLINE", "CIRCLE", "ARC") and bboxes[i] is not None
    ]
    if geom_idxs:
        uf_parent = {i: i for i in geom_idxs}

        def g_find(a: int) -> int:
            while uf_parent[a] != a:
                uf_parent[a] = uf_parent[uf_parent[a]]
                a = uf_parent[a]
            return a

        def g_union(a: int, b: int) -> None:
            ra, rb = g_find(a), g_find(b)
            if ra != rb:
                uf_parent[ra] = rb

        # Endpoint snap grid (1.0mm tolerance) to group connected contours
        pt_grid: dict[tuple[int, int], list[int]] = defaultdict(list)
        for i in geom_idxs:
            for px, py in pts_list[i]:
                key = (round(px), round(py))
                for gx in (key[0] - 1, key[0], key[0] + 1):
                    for gy in (key[1] - 1, key[1], key[1] + 1):
                        for other in pt_grid.get((gx, gy), ()):
                            if other != i:
                                g_union(i, other)
                pt_grid[key].append(i)

        # Also pair parallel twin segments (pipes / conduits / ducts whose ends don't touch each other)
        twin_pipe_roots: set[int] = set()
        long_lines: list[tuple[int, float, float, float, float, float]] = []
        for i in geom_idxs:
            if entities[i].dxftype() == "LINE":
                (x1, y1), (x2, y2) = pts_list[i]
                ln = math.hypot(x2 - x1, y2 - y1)
                if ln >= 25.0:
                    long_lines.append((i, x1, y1, x2, y2, ln))

        for a_idx in range(len(long_lines)):
            ia, ax1, ay1, ax2, ay2, aln = long_lines[a_idx]
            ux, uy = (ax2 - ax1) / aln, (ay2 - ay1) / aln
            for b_idx in range(a_idx + 1, len(long_lines)):
                ib, bx1, by1, bx2, by2, bln = long_lines[b_idx]
                vx, vy = (bx2 - bx1) / bln, (by2 - by1) / bln
                # Parallel check (cos >= 0.998 ~ within 3.5 deg)
                if abs(ux * vx + uy * vy) < 0.998:
                    continue
                # Perpendicular gap check (1.0 .. 15.0 mm)
                perp = abs((bx1 - ax1) * (-uy) + (by1 - ay1) * ux)
                if not (1.0 <= perp <= 15.0):
                    continue
                # Longitudinal overlap check (>= 70% of shorter segment)
                t_b1 = (bx1 - ax1) * ux + (by1 - ay1) * uy
                t_b2 = (bx2 - ax1) * ux + (by2 - ay1) * uy
                ov = min(aln, max(t_b1, t_b2)) - max(0.0, min(t_b1, t_b2))
                if ov >= 0.7 * min(aln, bln):
                    g_union(ia, ib)
                    twin_pipe_roots.add(ia)
                    twin_pipe_roots.add(ib)

        comp_members: dict[int, list[int]] = defaultdict(list)
        for i in geom_idxs:
            comp_members[g_find(i)].append(i)
        twin_pipe_comp_roots = {g_find(i) for i in twin_pipe_roots}

        comp_boxes: dict[int, tuple[float, float, float, float]] = {}
        for root, members in comp_members.items():
            bbs = [bboxes[m] for m in members if bboxes[m] is not None]
            comp_boxes[root] = (
                min(b[0] for b in bbs),
                min(b[1] for b in bbs),
                max(b[2] for b in bbs),
                max(b[3] for b in bbs),
            )

        # Associate texts with components (inside/near component bbox, or via leader target)
        comp_texts: dict[int, list[str]] = defaultdict(list)
        unassigned_texts = [(i, tb) for i, tb in text_objs.items() if i not in assigned]

        for _, tb in unassigned_texts:
            # Find tightest component bbox containing (or very close to) the text center
            best_root: int | None = None
            best_area = float("inf")
            for root, (cx0, cy0, cx1, cy1) in comp_boxes.items():
                pad = max(3.0, tb.height * 1.2)
                if (cx0 - pad <= tb.cx <= cx1 + pad) and (cy0 - pad <= tb.cy <= cy1 + pad):
                    area = max(1.0, (cx1 - cx0) * (cy1 - cy0))
                    if area < best_area:
                        best_area = area
                        best_root = root
            if best_root is not None:
                comp_texts[best_root].append(tb.text)

        # Also link leader shelf text -> component touched by leader arrow tip
        for tip_x, tip_y, shelf_x, shelf_y in leader_targets:
            shelf_texts = [
                tb.text
                for _, tb in unassigned_texts
                if abs(tb.cy - shelf_y) <= max(6.0, tb.height * 2.2) and abs(tb.cx - shelf_x) <= max(25.0, tb.w * 1.2)
            ]
            if not shelf_texts:
                continue
            for root, (cx0, cy0, cx1, cy1) in comp_boxes.items():
                if (cx0 - 3.0 <= tip_x <= cx1 + 3.0) and (cy0 - 3.0 <= tip_y <= cy1 + 3.0):
                    comp_texts[root].extend(shelf_texts)

        for root, members in comp_members.items():
            sem = _match_semantic_keywords(comp_texts.get(root, []))
            if sem is None:
                if root in twin_pipe_comp_roots:
                    sem = "D-PIPE"
                else:
                    cx0, cy0, cx1, cy1 = comp_boxes[root]
                    span = max(cx1 - cx0, cy1 - cy0)
                    thin = min(cx1 - cx0, cy1 - cy0)
                    if len(members) >= 2 and span >= 45.0 and 1.2 <= thin <= 14.0 and span / max(thin, 0.1) >= 7.0:
                        sem = "D-PIPE"
            target_layer = sem or "D-OBJ"
            for m in members:
                assigned[m] = target_layer

    # --- Pass 6: Finalize remaining texts, hatches, solids, inserts ---
    for i, ent in enumerate(entities):
        if i in assigned:
            continue
        dt = ent.dxftype()
        if dt in ("TEXT", "MTEXT"):
            tb = text_objs.get(i)
            txt_sem = _match_semantic_keywords([tb.text]) if tb else None
            if txt_sem in ("D-ADD", "D-BGD"):
                assigned[i] = txt_sem
            else:
                assigned[i] = "D-TXT"
        elif dt in ("HATCH", "SOLID"):
            assigned[i] = "D-HATCH"
        else:
            assigned[i] = "D-OBJ"

    return assigned


def autolayer_dxf(
    in_dxf: str | Path,
    out_dxf: str | Path,
    *,
    explicit_map: dict[str, str] | None = None,
    normalize_bylayer: bool = True,
    include_blocks: bool = True,
    purge_unused: bool = True,
) -> dict[str, Any]:
    """Classify and rewrite entity layers in `in_dxf`, saving to `out_dxf`."""
    doc = ezdxf.readfile(str(in_dxf))
    msp = doc.modelspace()

    msp_entities = [e for e in msp if e.dxftype() != "INSERT"]
    msp_assign = classify_layout_entities(msp_entities, doc, explicit_map=explicit_map, detect_sheet_frame=True)

    used_layers: set[str] = set(msp_assign.values())
    layer_counts: Counter[str] = Counter()
    transitions: Counter[str] = Counter()

    for idx, ent in enumerate(msp_entities):
        old_l = str(getattr(ent.dxf, "layer", "0"))
        new_l = msp_assign[idx]
        ent.dxf.layer = new_l
        layer_counts[new_l] += 1
        if old_l != new_l:
            transitions[f"{old_l} -> {new_l}"] += 1
        if normalize_bylayer:
            ent.dxf.color = 256
            ent.dxf.lineweight = -1
            ent.dxf.linetype = "ByLayer"
            if ent.dxf.hasattr("true_color"):
                del ent.dxf.true_color

    # Put block INSERT references themselves onto D-OBJ (while cleaning their internal entities below)
    for ins in msp.query("INSERT"):
        bname = str(getattr(ins.dxf, "name", ""))
        if bname.startswith("*"):
            continue
        old_l = str(getattr(ins.dxf, "layer", "0"))
        mapped = (explicit_map or {}).get(old_l) or _infer_layer_from_name(old_l) or "D-OBJ"
        ins.dxf.layer = mapped
        used_layers.add(mapped)

    if include_blocks:
        for blk in doc.blocks:
            if blk.name.startswith("*"):
                continue
            b_ents = [e for e in blk if e.dxftype() != "INSERT"]
            if not b_ents:
                continue
            b_assign = classify_layout_entities(b_ents, doc, explicit_map=explicit_map, detect_sheet_frame=False)
            used_layers.update(b_assign.values())
            for idx, ent in enumerate(b_ents):
                new_l = b_assign[idx]
                ent.dxf.layer = new_l
                layer_counts[new_l] += 1
                if normalize_bylayer:
                    ent.dxf.color = 256
                    ent.dxf.lineweight = -1
                    ent.dxf.linetype = "ByLayer"
                    if ent.dxf.hasattr("true_color"):
                        del ent.dxf.true_color

    _ensure_standard_layers(doc, used_layers)

    if purge_unused:
        still_used: set[str] = {"0", "Defpoints"}
        for e in msp:
            still_used.add(str(getattr(e.dxf, "layer", "0")))
        for blk in doc.blocks:
            for e in blk:
                still_used.add(str(getattr(e.dxf, "layer", "0")))
        to_remove = [lyr.dxf.name for lyr in doc.layers if lyr.dxf.name not in still_used]
        for lname in to_remove:
            try:
                doc.layers.remove(lname)
            except Exception:
                pass

    out_p = Path(out_dxf)
    out_p.parent.mkdir(parents=True, exist_ok=True)
    doc.saveas(str(out_p))

    return {
        "input": str(in_dxf),
        "output": str(out_p),
        "layer_counts": dict(sorted(layer_counts.items())),
        "top_transitions": dict(transitions.most_common(15)),
    }


def summarize_layers_dxf(in_dxf: str | Path) -> dict[str, Any]:
    """Build a compact, low-token summary of existing layers + suggested standard layer mapping."""
    doc = ezdxf.readfile(str(in_dxf))
    msp = doc.modelspace()

    msp_entities = [e for e in msp if e.dxftype() != "INSERT"]
    suggested_by_ent = classify_layout_entities(msp_entities, doc, detect_sheet_frame=True)

    by_layer_types: dict[str, Counter[str]] = defaultdict(Counter)
    by_layer_samples: dict[str, list[str]] = defaultdict(list)
    by_layer_votes: dict[str, Counter[str]] = defaultdict(Counter)

    for idx, ent in enumerate(msp_entities):
        lname = str(getattr(ent.dxf, "layer", "0"))
        dt = ent.dxftype()
        by_layer_types[lname][dt] += 1
        by_layer_votes[lname][suggested_by_ent[idx]] += 1
        if dt in ("TEXT", "MTEXT") and len(by_layer_samples[lname]) < 5:
            tb = cad_lint._extract_text_entity(ent)
            if tb and tb.text not in by_layer_samples[lname]:
                by_layer_samples[lname].append(tb.text[:24])

    rows: list[dict[str, Any]] = []
    suggested_map: dict[str, str] = {}
    for lname in sorted(by_layer_types.keys()):
        t_counts = by_layer_types[lname]
        total = sum(t_counts.values())
        votes = by_layer_votes[lname]
        top_target, top_vote = votes.most_common(1)[0]
        purity = round(100.0 * top_vote / max(total, 1), 0)
        is_mixed = len(votes) >= 2 and purity < 80.0
        if not is_mixed:
            suggested_map[lname] = top_target

        lyr_color = 7
        lyr_lt = "Continuous"
        if lname in doc.layers:
            lyr_obj = doc.layers.get(lname)
            lyr_color = int(getattr(lyr_obj.dxf, "color", 7))
            lyr_lt = str(getattr(lyr_obj.dxf, "linetype", "Continuous"))

        rows.append(
            {
                "layer": lname,
                "count": total,
                "color": lyr_color,
                "linetype": lyr_lt,
                "types": dict(t_counts.most_common(4)),
                "sample_texts": by_layer_samples[lname],
                "suggested": f"MIXED({', '.join(k for k, _ in votes.most_common(3))})" if is_mixed else top_target,
                "confidence_pct": int(purity),
            }
        )

    return {
        "file": str(in_dxf),
        "total_entities": len(msp_entities),
        "layers": rows,
        "suggested_map": suggested_map,
    }


def format_summary_text(summary: dict[str, Any]) -> str:
    lines = [
        f"Layer Summary: {Path(summary['file']).name} (entities={summary['total_entities']}, layers={len(summary['layers'])})"
    ]
    for r in summary["layers"]:
        types_s = ", ".join(f"{k}:{v}" for k, v in r["types"].items())
        samples_s = f' | texts={r["sample_texts"]}' if r["sample_texts"] else ""
        lines.append(
            f"  - {r['layer']:<16} ({r['count']:>4} ents, col={r['color']}, lt={r['linetype']}) "
            f"=> {r['suggested']} ({r['confidence_pct']}%) [{types_s}]{samples_s}"
        )
    return "\n".join(lines)
