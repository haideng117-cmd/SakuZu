#!/usr/bin/env python3
"""Zero-token geometry & style linter for CAD drawings (DXF / DWG / JWW).

Detects visual defects and style inconsistencies directly from vector geometry
before spending vision tokens on rendered images:
  - TEXT_OVERLAP      : Text-to-text bounding box overlap (rotation-aware OBB)
  - TEXT_LINE_CLASH   : Text colliding with lines/polylines/arcs/circles
  - TEXT_HEIGHT_DRIFT : Inconsistent/near-duplicate text heights or non-allowed sizes
  - STYLE_BYLAYER     : Direct color/lineweight overrides breaking ByLayer uniformity
  - STYLE_MIX         : Excessive text styles or dimension styles in one drawing
  - FRAME_OVERFLOW    : Entities protruding outside the detected drawing frame
  - DUPLICATE_LINE    : Exact duplicate line segments or zero-length scrap segments

Also computes suggested zoomed `window` coordinates around clustered issues so
an agent can inspect only the problematic area if visual verification is needed.
"""

from __future__ import annotations

from collections import Counter, defaultdict
from dataclasses import asdict, dataclass
import math
from pathlib import Path
import re
import unicodedata
from typing import Any, Iterable

import ezdxf
from ezdxf.entities import DXFGraphic

# Layers where crossing lines are usually intentional background/reference guides
AUX_LAYER_KEYWORDS = (
    "HATCH",
    "CENTER",
    "CEN",
    "GRID",
    "BGD",
    "REF",
    "AUX",
    "DEFPOINTS",
    "中心",
    "ハッチ",
    "補助",
    "参考",
    "グリッド",
)

FRAME_LAYER_KEYWORDS = ("FRAM", "BORDER", "WAKU", "外枠", "図枠")

# Regex to strip common MTEXT inline formatting codes like \A1; \C1; \fMS Gothic|...; { }
_MTEXT_CODE_RE = re.compile(r"\\([ACFHQTWa-z][^;]*;|[LlOoKk~])|[{}]")
_DXF_SPECIAL_RE = re.compile(r"%%([cdpuoCDPUO%])")

# Exact MS Gothic Cap-Height / UPEM ratio (OS/2.sCapHeight=174, UPEM=256 -> 1/cap_ratio=1.471264...)
MS_GOTHIC_CAP_RATIO = 174.0 / 256.0
_LEFT_LIST_PREFIXES = ("※", "・", "注", "註", "1.", "2.", "3.", "4.", "5.", "(1)", "(2)", "(3)", "①", "②", "③")


@dataclass
class LintIssue:
    code: str
    severity: str  # "ERROR" | "WARN"
    message: str
    x: float | None = None
    y: float | None = None
    layer: str = ""
    handle: str = ""
    box: list[float] | None = None  # [x0, y0, x1, y1]


@dataclass
class TextBox:
    text: str
    layer: str
    handle: str
    height: float
    style: str
    # Local frame: origin (ox, oy) at bottom-left of unrotated box, width w, height h, rotation rad
    ox: float
    oy: float
    w: float
    h: float
    rot_rad: float
    cos_r: float
    sin_r: float
    # World-space AABB
    x0: float
    y0: float
    x1: float
    y1: float
    # World-space center
    cx: float
    cy: float
    # 4 corners in world space (CCW)
    corners: tuple[tuple[float, float], tuple[float, float], tuple[float, float], tuple[float, float]]
    from_block: bool = False


@dataclass
class Segment:
    x1: float
    y1: float
    x2: float
    y2: float
    layer: str
    handle: str
    is_aux: bool
    from_block: bool = False


def _is_aux_layer(layer: str) -> bool:
    u = layer.upper()
    return any(k in u for k in AUX_LAYER_KEYWORDS)


def _is_frame_layer(layer: str) -> bool:
    u = layer.upper()
    return any(k in u for k in FRAME_LAYER_KEYWORDS)


def strip_mtext_formatting(raw: str) -> str:
    if not raw:
        return ""
    s = raw.replace("\\P", "\n").replace("\\p", "\n")
    s = _MTEXT_CODE_RE.sub("", s)
    return s.strip()


def normalize_dxf_text(raw: str) -> str:
    """Expand DXF control codes (%%c, %%d, %%p, %%) into rendered characters."""
    def _rep(m: re.Match[str]) -> str:
        k = m.group(1).lower()
        return {"c": "φ", "d": "°", "p": "±", "%": "%"}.get(k, "")
    return _DXF_SPECIAL_RE.sub(_rep, raw)


def cp932_em_units(line: str) -> float:
    """Return em-width units matching Jw_cad / MS Gothic monospace rules (CP932 2B=1.0em, 1B=0.5em)."""
    units = 0.0
    for ch in line:
        if ch == "\t":
            units += 2.0
            continue
        try:
            units += 1.0 if len(ch.encode("cp932")) >= 2 else 0.5
        except UnicodeEncodeError:
            ea = unicodedata.east_asian_width(ch)
            units += 1.0 if ea in ("F", "W", "A") else 0.5
    return units


def estimate_line_width(
    line: str,
    height: float,
    width_factor: float = 1.0,
    *,
    cap_ratio: float = MS_GOTHIC_CAP_RATIO,
) -> float:
    """Estimate rendered text width in drawing units accounting for CADCraft's cap-height scaling."""
    clean = normalize_dxf_text(line)
    em_h = height / max(cap_ratio, 0.2)
    return max(cp932_em_units(clean), 0.25) * em_h * max(width_factor, 0.1)


def _style_cap_ratio_map(doc: Any) -> dict[str, float]:
    """Map DXF text style name -> cap_ratio (1.0 for pure SHX without CJK fallback, else MS_GOTHIC_CAP_RATIO)."""
    out: dict[str, float] = {}
    try:
        for st in doc.styles:
            name = str(st.dxf.name)
            font = str(getattr(st.dxf, "font", "") or "").lower()
            bigfont = str(getattr(st.dxf, "bigfont", "") or "").lower()
            # In CADCraft with --fontalt MS Gothic, missing SHX fonts also render via MS Gothic
            if font.endswith(".shx") and not bigfont and "gothic" not in name.lower() and "ゴシック" not in name:
                out[name] = MS_GOTHIC_CAP_RATIO
            else:
                out[name] = MS_GOTHIC_CAP_RATIO
    except Exception:
        pass
    return out


def _build_text_box(
    text: str,
    layer: str,
    handle: str,
    height: float,
    style: str,
    anchor_x: float,
    anchor_y: float,
    w: float,
    h: float,
    rot_deg: float,
    local_dx: float,
    local_dy: float,
    from_block: bool = False,
) -> TextBox:
    """Create a rotation-aware TextBox where (local_dx, local_dy) shifts bottom-left relative to anchor."""
    rot_rad = math.radians(rot_deg)
    c = math.cos(rot_rad)
    s = math.sin(rot_rad)

    ox = anchor_x + local_dx * c - local_dy * s
    oy = anchor_y + local_dx * s + local_dy * c

    p0 = (ox, oy)
    p1 = (ox + w * c, oy + w * s)
    p2 = (ox + w * c - h * s, oy + w * s + h * c)
    p3 = (ox - h * s, oy + h * c)
    corners = (p0, p1, p2, p3)
    xs = [p[0] for p in corners]
    ys = [p[1] for p in corners]
    x0, x1 = min(xs), max(xs)
    y0, y1 = min(ys), max(ys)
    return TextBox(
        text=text,
        layer=layer,
        handle=handle,
        height=height,
        style=style,
        ox=ox,
        oy=oy,
        w=w,
        h=h,
        rot_rad=rot_rad,
        cos_r=c,
        sin_r=s,
        x0=x0,
        y0=y0,
        x1=x1,
        y1=y1,
        cx=0.5 * (x0 + x1),
        cy=0.5 * (y0 + y1),
        corners=corners,
        from_block=from_block,
    )


def _extract_text_entity(
    ent: DXFGraphic,
    from_block: bool = False,
    style_cap_ratios: dict[str, float] | None = None,
) -> TextBox | None:
    dxftype = ent.dxftype()
    layer = str(getattr(ent.dxf, "layer", "0"))
    handle = str(getattr(ent.dxf, "handle", ""))
    style = str(getattr(ent.dxf, "style", "Standard"))
    cap_ratio = (style_cap_ratios or {}).get(style, MS_GOTHIC_CAP_RATIO)

    if dxftype == "TEXT":
        raw_full = str(getattr(ent.dxf, "text", "") or "")
        if not raw_full.strip():
            return None
        height = float(getattr(ent.dxf, "height", 2.5) or 2.5)
        if height <= 1e-6:
            return None
        wf = float(getattr(ent.dxf, "width", 1.0) or 1.0)
        rot = float(getattr(ent.dxf, "rotation", 0.0) or 0.0)
        halign = int(getattr(ent.dxf, "halign", 0) or 0)
        valign = int(getattr(ent.dxf, "valign", 0) or 0)

        h = height
        ip = ent.dxf.insert
        has_ap = ent.dxf.hasattr("align_point")
        ap = ent.dxf.align_point if has_ap else ip

        if halign in (3, 5) and has_ap:
            # ALIGNED (3) or FIT (5): span runs from insert to align_point
            ax, ay = float(ip.x), float(ip.y)
            span_dx = float(ap.x) - ax
            span_dy = float(ap.y) - ay
            span_len = math.hypot(span_dx, span_dy)
            if span_len > 1e-4:
                w = span_len
                rot = math.degrees(math.atan2(span_dy, span_dx))
            else:
                w = estimate_line_width(raw_full, height, wf, cap_ratio=cap_ratio)
            dx = 0.0
            dy = 0.0
            return _build_text_box(raw_full.strip(), layer, handle, height, style, ax, ay, w, h, rot, dx, dy, from_block)

        w = estimate_line_width(raw_full, height, wf, cap_ratio=cap_ratio)

        # In DXF, align_point is used whenever halign != 0 or valign != 0
        if (halign != 0 or valign != 0) and has_ap:
            ax, ay = float(ap.x), float(ap.y)
        else:
            ax, ay = float(ip.x), float(ip.y)

        # Horizontal alignment offset
        if halign == 1 or halign == 4:  # Center / Middle
            dx = -0.5 * w
        elif halign == 2:  # Right
            dx = -w
        else:
            dx = 0.0

        # Vertical alignment offset
        if halign == 4 or valign == 2:  # Middle
            dy = -0.5 * h
        elif valign == 3:  # Top
            dy = -h
        else:  # Baseline / Bottom
            dy = 0.0

        return _build_text_box(raw_full.strip(), layer, handle, height, style, ax, ay, w, h, rot, dx, dy, from_block)

    if dxftype == "MTEXT":
        raw = strip_mtext_formatting(ent.text if hasattr(ent, "text") else "")
        if not raw:
            return None
        height = float(getattr(ent.dxf, "char_height", 2.5) or 2.5)
        if height <= 1e-6:
            return None
        lines = [ln for ln in raw.splitlines() if ln.strip()] or [raw]
        line_spacing = float(getattr(ent.dxf, "line_spacing_factor", 1.0) or 1.0)
        max_w = max(estimate_line_width(ln, height, 1.0, cap_ratio=cap_ratio) for ln in lines)
        ref_w = float(getattr(ent.dxf, "width", 0.0) or 0.0)
        if ref_w > 0.0 and len(lines) == 1 and max_w > ref_w * 1.15:
            # Approximate auto-wrapping inside defined MTEXT column width
            n_wrapped = max(1, math.ceil(max_w / ref_w))
            w = ref_w
            h = height * (1.0 + (n_wrapped - 1) * 1.45 * line_spacing)
        else:
            w = max_w
            h = height * (1.0 + (len(lines) - 1) * 1.45 * line_spacing)

        # Rotation from rotation attr or text_direction vector
        rot = float(getattr(ent.dxf, "rotation", 0.0) or 0.0)
        if ent.dxf.hasattr("text_direction"):
            td = ent.dxf.text_direction
            if abs(td.x) > 1e-9 or abs(td.y) > 1e-9:
                rot = math.degrees(math.atan2(td.y, td.x))

        ip = ent.dxf.insert
        ax, ay = float(ip.x), float(ip.y)
        att = int(getattr(ent.dxf, "attachment_point", 1) or 1)
        # 1=TL, 2=TC, 3=TR, 4=ML, 5=MC, 6=MR, 7=BL, 8=BC, 9=BR
        col = (att - 1) % 3  # 0=L, 1=C, 2=R
        row = (att - 1) // 3  # 0=T, 1=M, 2=B
        dx = 0.0 if col == 0 else (-0.5 * w if col == 1 else -w)
        dy = -h if row == 0 else (-0.5 * h if row == 1 else 0.0)

        label = " / ".join(lines)
        return _build_text_box(label, layer, handle, height, style, ax, ay, w, h, rot, dx, dy, from_block)

    return None


def _extract_segments(ent: DXFGraphic, from_block: bool = False) -> list[Segment]:
    dxftype = ent.dxftype()
    layer = str(getattr(ent.dxf, "layer", "0"))
    handle = str(getattr(ent.dxf, "handle", ""))
    is_aux = _is_aux_layer(layer)
    segs: list[Segment] = []

    if dxftype == "LINE":
        s, e = ent.dxf.start, ent.dxf.end
        segs.append(Segment(float(s.x), float(s.y), float(e.x), float(e.y), layer, handle, is_aux, from_block))
    elif dxftype == "LWPOLYLINE":
        pts = list(ent.get_points("xy"))
        if len(pts) >= 2:
            for i in range(len(pts) - 1):
                segs.append(Segment(pts[i][0], pts[i][1], pts[i + 1][0], pts[i + 1][1], layer, handle, is_aux, from_block))
            if ent.closed and len(pts) >= 3:
                segs.append(Segment(pts[-1][0], pts[-1][1], pts[0][0], pts[0][1], layer, handle, is_aux, from_block))
    elif dxftype == "POLYLINE":
        pts = [(float(v.dxf.location.x), float(v.dxf.location.y)) for v in ent.vertices]
        if len(pts) >= 2:
            for i in range(len(pts) - 1):
                segs.append(Segment(pts[i][0], pts[i][1], pts[i + 1][0], pts[i + 1][1], layer, handle, is_aux, from_block))
            if ent.is_closed and len(pts) >= 3:
                segs.append(Segment(pts[-1][0], pts[-1][1], pts[0][0], pts[0][1], layer, handle, is_aux, from_block))
    elif dxftype == "CIRCLE":
        c = ent.dxf.center
        r = float(ent.dxf.radius)
        if r > 1e-6:
            n = 24
            pts = [(c.x + r * math.cos(2 * math.pi * i / n), c.y + r * math.sin(2 * math.pi * i / n)) for i in range(n)]
            for i in range(n):
                p1, p2 = pts[i], pts[(i + 1) % n]
                segs.append(Segment(p1[0], p1[1], p2[0], p2[1], layer, handle, is_aux, from_block))
    elif dxftype == "ARC":
        c = ent.dxf.center
        r = float(ent.dxf.radius)
        if r > 1e-6:
            a0 = float(ent.dxf.start_angle) % 360.0
            a1 = float(ent.dxf.end_angle) % 360.0
            sweep = (a1 - a0) % 360.0
            if sweep <= 1e-6:
                sweep = 360.0
            n = max(6, int(math.ceil(sweep / 15.0)))
            pts = [
                (
                    c.x + r * math.cos(math.radians(a0 + sweep * i / n)),
                    c.y + r * math.sin(math.radians(a0 + sweep * i / n)),
                )
                for i in range(n + 1)
            ]
            for i in range(n):
                segs.append(Segment(pts[i][0], pts[i][1], pts[i + 1][0], pts[i + 1][1], layer, handle, is_aux, from_block))
    elif dxftype == "SPLINE":
        try:
            pts = [(float(p.x), float(p.y)) for p in ent.flattening(distance=0.5)]
            for i in range(len(pts) - 1):
                segs.append(Segment(pts[i][0], pts[i][1], pts[i + 1][0], pts[i + 1][1], layer, handle, is_aux, from_block))
        except Exception:
            pass

    return segs


def _sat_obb_overlap(a: TextBox, b: TextBox, shrink_ratio: float = 0.08) -> bool:
    """Separating Axis Theorem check between two slightly shrunken TextBox OBBs."""
    # Quick AABB reject
    if a.x1 <= b.x0 or b.x1 <= a.x0 or a.y1 <= b.y0 or b.y1 <= a.y0:
        return False

    def _shrunk_corners(tb: TextBox) -> list[tuple[float, float]]:
        mx = min(tb.w * 0.25, tb.h * shrink_ratio)
        my = tb.h * shrink_ratio
        x0, x1 = mx, max(mx + 1e-6, tb.w - mx)
        y0, y1 = my, max(my + 1e-6, tb.h - my)
        c, s = tb.cos_r, tb.sin_r
        return [
            (tb.ox + lx * c - ly * s, tb.oy + lx * s + ly * c)
            for lx, ly in ((x0, y0), (x1, y0), (x1, y1), (x0, y1))
        ]

    ca = _shrunk_corners(a)
    cb = _shrunk_corners(b)

    axes = [
        (a.cos_r, a.sin_r),
        (-a.sin_r, a.cos_r),
        (b.cos_r, b.sin_r),
        (-b.sin_r, b.cos_r),
    ]
    for ax, ay in axes:
        pa = [p[0] * ax + p[1] * ay for p in ca]
        pb = [p[0] * ax + p[1] * ay for p in cb]
        if max(pa) <= min(pb) or max(pb) <= min(pa):
            return False
    return True


def _clip_segment_to_rect(
    x1: float, y1: float, x2: float, y2: float, rx0: float, ry0: float, rx1: float, ry1: float
) -> tuple[float, float, float, float] | None:
    """Liang-Barsky segment clipping against axis-aligned rectangle [rx0,rx1] x [ry0,ry1]."""
    dx = x2 - x1
    dy = y2 - y1
    t0, t1 = 0.0, 1.0
    for p, q in (
        (-dx, x1 - rx0),
        (dx, rx1 - x1),
        (-dy, y1 - ry0),
        (dy, ry1 - y1),
    ):
        if abs(p) < 1e-12:
            if q < 0:
                return None
        else:
            t = q / p
            if p < 0:
                if t > t1:
                    return None
                if t > t0:
                    t0 = t
            else:
                if t < t0:
                    return None
                if t < t1:
                    t1 = t
    if t0 > t1:
        return None
    return (x1 + t0 * dx, y1 + t0 * dy, x1 + t1 * dx, y1 + t1 * dy)


def _text_segment_clash(tb: TextBox, seg: Segment, allow_underline: bool = True) -> bool:
    """Return True if segment genuinely intrudes into the text body (not just grazing a shelf/border)."""
    # Quick AABB reject
    if max(seg.x1, seg.x2) <= tb.x0 or min(seg.x1, seg.x2) >= tb.x1:
        return False
    if max(seg.y1, seg.y2) <= tb.y0 or min(seg.y1, seg.y2) >= tb.y1:
        return False

    # Transform segment into TextBox local coordinates
    c, s = tb.cos_r, tb.sin_r
    dx1, dy1 = seg.x1 - tb.ox, seg.y1 - tb.oy
    dx2, dy2 = seg.x2 - tb.ox, seg.y2 - tb.oy
    lx1 = dx1 * c + dy1 * s
    ly1 = -dx1 * s + dy1 * c
    lx2 = dx2 * c + dy2 * s
    ly2 = -dx2 * s + dy2 * c

    # Slight inner core margin (ink bbox inside logical em-box) to prevent false positives on tight table cells
    mx = min(tb.w * 0.12, tb.h * 0.14)
    my = tb.h * 0.14
    rx0, rx1 = mx, max(mx + 1e-6, tb.w - mx)
    ry0, ry1 = my, max(my + 1e-6, tb.h - my)

    clipped = _clip_segment_to_rect(lx1, ly1, lx2, ly2, rx0, ry0, rx1, ry1)
    if clipped is None:
        return False

    cx1, cy1, cx2, cy2 = clipped
    intrusion_len = math.hypot(cx2 - cx1, cy2 - cy1)
    # Ignore tiny corner-grazing touches (< 15% of text height)
    if intrusion_len < tb.h * 0.15:
        return False

    # Allow horizontal leader shelf / underline or table gridline running very close to bottom/top edge
    if allow_underline:
        if abs(cy2 - cy1) < tb.h * 0.05:
            mid_y = 0.5 * (cy1 + cy2)
            if mid_y < tb.h * 0.18 or mid_y > tb.h * 0.88:
                return False

    return True


def _detect_frame_box(segments: list[Segment], texts: list[TextBox]) -> tuple[float, float, float, float] | None:
    """Estimate the drawing sheet frame from frame-layer geometry (or large closed outer border)."""
    frame_segs = [s for s in segments if _is_frame_layer(s.layer)]
    if len(frame_segs) >= 4:
        xs = [s.x1 for s in frame_segs] + [s.x2 for s in frame_segs]
        ys = [s.y1 for s in frame_segs] + [s.y2 for s in frame_segs]
        x0, x1 = min(xs), max(xs)
        y0, y1 = min(ys), max(ys)
        fw, fh = x1 - x0, y1 - y0
        if fw >= 100.0 and fh >= 100.0:
            # Guard against partial sub-frames (e.g. title block / detail box) misidentified as sheet border
            all_xs = [s.x1 for s in segments] + [s.x2 for s in segments]
            all_ys = [s.y1 for s in segments] + [s.y2 for s in segments]
            if all_xs and all_ys:
                aw = max(all_xs) - min(all_xs)
                ah = max(all_ys) - min(all_ys)
                if aw > 0 and ah > 0 and (fw < aw * 0.65 or fh < ah * 0.65):
                    return None
            return (x0, y0, x1, y1)
    return None


def _cluster_issue_windows(issues: list[LintIssue], max_windows: int = 3) -> list[list[float]]:
    """Group coordinate-bearing issues into compact zoomed render windows [x0, y0, x1, y1]."""
    pts: list[tuple[float, float, float, float, int]] = []
    for iss in issues:
        if iss.box and len(iss.box) == 4:
            weight = 3 if iss.severity == "ERROR" else 1
            pts.append((iss.box[0], iss.box[1], iss.box[2], iss.box[3], weight))
        elif iss.x is not None and iss.y is not None:
            weight = 3 if iss.severity == "ERROR" else 1
            pts.append((iss.x - 10.0, iss.y - 10.0, iss.x + 10.0, iss.y + 10.0, weight))
    if not pts:
        return []

    # Greedy merge of nearby boxes
    clusters: list[list[float]] = []  # [x0, y0, x1, y1, weight]
    for x0, y0, x1, y1, w in pts:
        pad = max(25.0, max(x1 - x0, y1 - y0) * 1.5)
        merged = False
        for cl in clusters:
            if not (x1 + pad < cl[0] or x0 - pad > cl[2] or y1 + pad < cl[1] or y0 - pad > cl[3]):
                cl[0] = min(cl[0], x0)
                cl[1] = min(cl[1], y0)
                cl[2] = max(cl[2], x1)
                cl[3] = max(cl[3], y1)
                cl[4] += w
                merged = True
                break
        if not merged:
            clusters.append([x0, y0, x1, y1, float(w)])

    clusters.sort(key=lambda c: c[4], reverse=True)
    windows: list[list[float]] = []
    for cl in clusters[:max_windows]:
        cw = max(40.0, cl[2] - cl[0])
        ch = max(30.0, cl[3] - cl[1])
        pad_x = max(20.0, cw * 0.35)
        pad_y = max(15.0, ch * 0.35)
        windows.append([
            round(cl[0] - pad_x, 1),
            round(cl[1] - pad_y, 1),
            round(cl[2] + pad_x, 1),
            round(cl[3] + pad_y, 1),
        ])
    return windows


def _check_box_text_alignment(
    texts: list[TextBox],
    segments: list[Segment],
    issues: list[LintIssue],
) -> None:
    """Detect texts inside rectangular cells/boxes that overflow or are off-center via 4-way raycast."""
    h_segs: list[tuple[float, float, float]] = []  # (y, x0, x1)
    v_segs: list[tuple[float, float, float]] = []  # (x, y0, y1)
    for seg in segments:
        if seg.is_aux:
            continue
        if abs(seg.y1 - seg.y2) < 0.08 and abs(seg.x2 - seg.x1) >= 4.0:
            h_segs.append((0.5 * (seg.y1 + seg.y2), min(seg.x1, seg.x2), max(seg.x1, seg.x2)))
        elif abs(seg.x1 - seg.x2) < 0.08 and abs(seg.y2 - seg.y1) >= 3.0:
            v_segs.append((0.5 * (seg.x1 + seg.x2), min(seg.y1, seg.y2), max(seg.y1, seg.y2)))
    if not h_segs or not v_segs:
        return

    # Map each horizontal text to its smallest enclosing rectangular cell
    cell_groups: dict[tuple[float, float, float, float], list[TextBox]] = defaultdict(list)
    for tb in texts:
        # Only horizontal texts (0 deg)
        if abs(tb.sin_r) > 0.05 or tb.cos_r < 0.95:
            continue
        if tb.h < 1.2 or tb.w < 1.5:
            continue
        cx, cy = tb.cx, tb.cy

        # 4-way raycast from (cx, cy)
        y_bot: float | None = None
        y_top: float | None = None
        for hy, hx0, hx1 in h_segs:
            if hx0 - 0.2 <= cx <= hx1 + 0.2:
                if hy < cy - 0.15:
                    if y_bot is None or hy > y_bot:
                        y_bot = hy
                elif hy > cy + 0.15:
                    if y_top is None or hy < y_top:
                        y_top = hy
        if y_bot is None or y_top is None:
            continue
        cell_h = y_top - y_bot
        if cell_h < tb.h * 1.05 or cell_h > max(tb.h * 6.5, 32.0):
            continue

        x_left: float | None = None
        x_right: float | None = None
        for vx, vy0, vy1 in v_segs:
            if vy0 - 0.2 <= cy <= vy1 + 0.2:
                if vx < cx - 0.15:
                    if x_left is None or vx > x_left:
                        x_left = vx
                elif vx > cx + 0.15:
                    if x_right is None or vx < x_right:
                        x_right = vx
        if x_left is None or x_right is None:
            continue
        cell_w = x_right - x_left
        if cell_w < 6.0 or cell_w > 180.0:
            continue

        # Verify border closure (>= 85% coverage on all 4 sides)
        tol = 0.25
        has_bot = any(abs(hy - y_bot) <= tol and hx0 <= x_left + cell_w * 0.15 and hx1 >= x_right - cell_w * 0.15 for hy, hx0, hx1 in h_segs)
        has_top = any(abs(hy - y_top) <= tol and hx0 <= x_left + cell_w * 0.15 and hx1 >= x_right - cell_w * 0.15 for hy, hx0, hx1 in h_segs)
        has_l = any(abs(vx - x_left) <= tol and vy0 <= y_bot + cell_h * 0.15 and vy1 >= y_top - cell_h * 0.15 for vx, vy0, vy1 in v_segs)
        has_r = any(abs(vx - x_right) <= tol and vy0 <= y_bot + cell_h * 0.15 and vy1 >= y_top - cell_h * 0.15 for vx, vy0, vy1 in v_segs)
        if not (has_bot and has_top and has_l and has_r):
            continue

        cell_key = (round(x_left, 1), round(y_bot, 1), round(x_right, 1), round(y_top, 1))
        cell_groups[cell_key].append(tb)

    # Pre-scan columns to recognize intentional left-aligned table columns (2+ vertically stacked cells sharing x_left & small uniform left margin)
    left_col_counts: Counter[tuple[float, float]] = Counter()
    for (x_left, y_bot, x_right, y_top), group in cell_groups.items():
        ml = min(t.x0 for t in group) - x_left
        if 0.0 <= ml <= 3.0:
            left_col_counts[(round(x_left, 0), round(ml, 0))] += 1

    for (x_left, y_bot, x_right, y_top), group in cell_groups.items():
        cell_w = x_right - x_left
        # Group texts in this cell into rows by similar Y center
        group_sorted = sorted(group, key=lambda t: (-t.cy, t.x0))
        rows: list[list[TextBox]] = []
        for tb in group_sorted:
            placed = False
            for row in rows:
                if abs(tb.cy - row[0].cy) <= max(tb.h, row[0].h) * 0.65:
                    row.append(tb)
                    placed = True
                    break
            if not placed:
                rows.append([tb])

        # Skip left-aligned multi-line lists or left-aligned table columns
        is_left_list = False
        cell_ml = min(t.x0 for t in group) - x_left
        if 0.0 <= cell_ml <= 3.0 and left_col_counts[(round(x_left, 0), round(cell_ml, 0))] >= 2:
            is_left_list = True
        if len(rows) >= 2:
            x0s = [min(t.x0 for t in r) for r in rows]
            if max(x0s) - min(x0s) <= 0.45 and (min(x0s) - x_left) < cell_w * 0.22:
                is_left_list = True

        for row in rows:
            rx0 = min(t.x0 for t in row)
            rx1 = max(t.x1 for t in row)
            ry0 = min(t.y0 for t in row)
            ry1 = max(t.y1 for t in row)
            label = " ".join(t.text for t in sorted(row, key=lambda z: z.x0))
            lead = row[0]

            # 1. Overflow check (always check even for left-aligned text)
            if rx0 < x_left - 0.15 or rx1 > x_right + 0.15:
                issues.append(
                    LintIssue(
                        code="BOX_TEXT_OVERFLOW",
                        severity="ERROR",
                        message=f'枠内文字 "{label[:24]}" がセル幅({cell_w:.1f}mm)からはみ出し (L={rx0 - x_left:+.1f}, R={x_right - rx1:+.1f})',
                        x=round(0.5 * (rx0 + rx1), 2),
                        y=round(0.5 * (ry0 + ry1), 2),
                        layer=lead.layer,
                        handle=lead.handle,
                        box=[round(x_left, 2), round(y_bot, 2), round(x_right, 2), round(y_top, 2)],
                    )
                )
                continue

            # 2. Off-center check (skip obvious left-aligned notes/bullets/key-value columns)
            if is_left_list or len(row) >= 2:
                continue
            if any(label.startswith(p) for p in _LEFT_LIST_PREFIXES):
                continue

            ml = rx0 - x_left
            mr = x_right - rx1
            diff = abs(ml - mr)
            thresh = max(1.6, cell_w * 0.08)
            if diff > thresh:
                sev = "ERROR" if min(ml, mr) < 1.0 else "WARN"
                side = "右寄り" if ml > mr else "左寄り"
                issues.append(
                    LintIssue(
                        code="BOX_TEXT_OFFCENTER",
                        severity=sev,
                        message=f'枠内文字 "{label[:24]}" が{side} (左余白={ml:.1f}, 右余白={mr:.1f}, 差={diff:.1f}mm)',
                        x=round(0.5 * (rx0 + rx1), 2),
                        y=round(0.5 * (ry0 + ry1), 2),
                        layer=lead.layer,
                        handle=lead.handle,
                        box=[round(x_left, 2), round(y_bot, 2), round(x_right, 2), round(y_top, 2)],
                    )
                )


def lint_dxf(
    dxf_path: str | Path,
    *,
    allowed_text_heights: list[float] | None = None,
    ignore_layers: set[str] | None = None,
    check_aux_lines: bool = False,
    allow_underline: bool = True,
    check_bylayer: bool = True,
    max_block_entities: int = 1500,
) -> dict[str, Any]:
    """Run all geometric & style checks on a DXF file and return a structured report."""
    path = Path(dxf_path)
    doc = ezdxf.readfile(str(path))
    msp = doc.modelspace()
    ignore_upper = {s.upper() for s in (ignore_layers or set())}
    style_cap_ratios = _style_cap_ratio_map(doc)

    texts: list[TextBox] = []
    segments: list[Segment] = []
    dim_styles: Counter[str] = Counter()
    bylayer_violations_color = 0
    bylayer_violations_lw = 0
    total_style_checked = 0
    zero_len_count = 0

    def _collect_entity(ent: DXFGraphic, from_block: bool = False) -> None:
        nonlocal bylayer_violations_color, bylayer_violations_lw, total_style_checked, zero_len_count
        dxftype = ent.dxftype()
        layer = str(getattr(ent.dxf, "layer", "0"))
        if layer.upper() in ignore_upper:
            return

        if not from_block and dxftype in ("LINE", "LWPOLYLINE", "POLYLINE", "CIRCLE", "ARC", "TEXT", "MTEXT"):
            total_style_checked += 1
            col = int(getattr(ent.dxf, "color", 256))
            if col not in (256, 0):  # 256=ByLayer, 0=ByBlock
                bylayer_violations_color += 1
            lw = int(getattr(ent.dxf, "lineweight", -1))
            if lw not in (-1, -2, -3):  # -1=ByLayer, -2=ByBlock, -3=Default
                bylayer_violations_lw += 1

        if dxftype in ("TEXT", "MTEXT"):
            tb = _extract_text_entity(ent, from_block=from_block, style_cap_ratios=style_cap_ratios)
            if tb:
                texts.append(tb)
        elif dxftype == "DIMENSION":
            ds = str(getattr(ent.dxf, "dimstyle", "Standard"))
            dim_styles[ds] += 1
            # Expand rendered dimension geometry (lines + measurement text) if present
            try:
                for sub in ent.virtual_entities():
                    _collect_entity(sub, from_block=True)
            except Exception:
                pass
        elif dxftype in ("LINE", "LWPOLYLINE", "POLYLINE", "CIRCLE", "ARC", "SPLINE"):
            segs = _extract_segments(ent, from_block=from_block)
            for sg in segs:
                if math.hypot(sg.x2 - sg.x1, sg.y2 - sg.y1) < 1e-4:
                    if not from_block:
                        zero_len_count += 1
                else:
                    segments.append(sg)

    block_expanded = 0
    for ent in msp:
        if ent.dxftype() == "INSERT":
            if block_expanded < max_block_entities:
                try:
                    for sub in ent.virtual_entities():
                        block_expanded += 1
                        if block_expanded > max_block_entities:
                            break
                        _collect_entity(sub, from_block=True)
                except Exception:
                    pass
        else:
            _collect_entity(ent, from_block=False)

    issues: list[LintIssue] = []

    # --- 1. Build spatial grid for fast O(N) intersection checks ---
    if texts:
        median_h = sorted(t.height for t in texts)[len(texts) // 2]
        cell_size = max(10.0, median_h * 6.0)
    else:
        cell_size = 50.0

    def _cells(x0: float, y0: float, x1: float, y1: float) -> Iterable[tuple[int, int]]:
        ix0 = math.floor(x0 / cell_size)
        ix1 = math.floor(x1 / cell_size)
        iy0 = math.floor(y0 / cell_size)
        iy1 = math.floor(y1 / cell_size)
        # Guard against huge frame segments spamming thousands of cells
        if (ix1 - ix0 + 1) * (iy1 - iy0 + 1) > 4000:
            return []
        return ((ix, iy) for ix in range(ix0, ix1 + 1) for iy in range(iy0, iy1 + 1))

    text_grid: dict[tuple[int, int], list[int]] = defaultdict(list)
    for idx, tb in enumerate(texts):
        for cell in _cells(tb.x0, tb.y0, tb.x1, tb.y1):
            text_grid[cell].append(idx)

    # --- 2. TEXT_OVERLAP (text x text) ---
    checked_pairs: set[tuple[int, int]] = set()
    for cell_idxs in text_grid.values():
        n = len(cell_idxs)
        if n < 2:
            continue
        for i in range(n):
            ai = cell_idxs[i]
            for j in range(i + 1, n):
                bi = cell_idxs[j]
                pair = (ai, bi) if ai < bi else (bi, ai)
                if pair in checked_pairs:
                    continue
                checked_pairs.add(pair)
                a, b = texts[ai], texts[bi]
                if _sat_obb_overlap(a, b):
                    issues.append(
                        LintIssue(
                            code="TEXT_OVERLAP",
                            severity="ERROR",
                            message=f'文字同士が重複: "{a.text[:24]}" と "{b.text[:24]}"',
                            x=round(0.5 * (a.cx + b.cx), 2),
                            y=round(0.5 * (a.cy + b.cy), 2),
                            layer=f"{a.layer}/{b.layer}",
                            handle=f"{a.handle},{b.handle}",
                            box=[
                                round(min(a.x0, b.x0), 2),
                                round(min(a.y0, b.y0), 2),
                                round(max(a.x1, b.x1), 2),
                                round(max(a.y1, b.y1), 2),
                            ],
                        )
                    )

    # --- 3. TEXT_LINE_CLASH (text x line/curve) ---
    clashed_texts: set[int] = set()
    large_segments: list[Segment] = []
    for seg in segments:
        if seg.is_aux and not check_aux_lines:
            continue
        sx0, sx1 = min(seg.x1, seg.x2), max(seg.x1, seg.x2)
        sy0, sy1 = min(seg.y1, seg.y2), max(seg.y1, seg.y2)
        cells = list(_cells(sx0, sy0, sx1, sy1))
        if not cells:
            large_segments.append(seg)
            continue
        cand_idxs: set[int] = set()
        for c_key in cells:
            if c_key in text_grid:
                cand_idxs.update(text_grid[c_key])
        for ti in cand_idxs:
            if ti in clashed_texts:
                continue
            tb = texts[ti]
            if _text_segment_clash(tb, seg, allow_underline=allow_underline):
                clashed_texts.add(ti)
                sev = "WARN" if seg.is_aux else "ERROR"
                issues.append(
                    LintIssue(
                        code="TEXT_LINE_CLASH",
                        severity=sev,
                        message=f'文字 "{tb.text[:28]}" が線分(layer={seg.layer})と干渉',
                        x=round(tb.cx, 2),
                        y=round(tb.cy, 2),
                        layer=tb.layer,
                        handle=f"{tb.handle}/{seg.handle}",
                        box=[round(tb.x0, 2), round(tb.y0, 2), round(tb.x1, 2), round(tb.y1, 2)],
                    )
                )

    for seg in large_segments:
        for ti, tb in enumerate(texts):
            if ti in clashed_texts:
                continue
            if _text_segment_clash(tb, seg, allow_underline=allow_underline):
                clashed_texts.add(ti)
                sev = "WARN" if seg.is_aux else "ERROR"
                issues.append(
                    LintIssue(
                        code="TEXT_LINE_CLASH",
                        severity=sev,
                        message=f'文字 "{tb.text[:28]}" が長線分(layer={seg.layer})と干渉',
                        x=round(tb.cx, 2),
                        y=round(tb.cy, 2),
                        layer=tb.layer,
                        handle=f"{tb.handle}/{seg.handle}",
                        box=[round(tb.x0, 2), round(tb.y0, 2), round(tb.x1, 2), round(tb.y1, 2)],
                    )
                )

    # --- 3b. BOX_TEXT_OVERFLOW & BOX_TEXT_OFFCENTER (4-way raycast cell centering) ---
    _check_box_text_alignment(texts, segments, issues)

    # --- 4. TEXT_HEIGHT_DRIFT (uniformity of text heights) ---
    model_texts = [t for t in texts if not t.from_block]
    if model_texts:
        h_counts = Counter(round(t.height, 2) for t in model_texts)
        distinct_h = sorted(h_counts.keys())

        if allowed_text_heights:
            for tb in model_texts:
                if not any(abs(tb.height - ah) <= max(0.05, ah * 0.03) for ah in allowed_text_heights):
                    issues.append(
                        LintIssue(
                            code="TEXT_HEIGHT_DRIFT",
                            severity="WARN",
                            message=f'文字 "{tb.text[:20]}" の高さ {tb.height:.2f} は許可値 {allowed_text_heights} 外',
                            x=round(tb.cx, 2),
                            y=round(tb.cy, 2),
                            layer=tb.layer,
                            handle=tb.handle,
                        )
                    )
        else:
            # Auto-detect near-duplicate heights (2%..18% apart) indicating lack of uniformity
            for i in range(len(distinct_h) - 1):
                h1, h2 = distinct_h[i], distinct_h[i + 1]
                ratio = (h2 - h1) / max(h1, 1e-6)
                if 0.02 <= ratio <= 0.18:
                    issues.append(
                        LintIssue(
                            code="TEXT_HEIGHT_DRIFT",
                            severity="WARN",
                            message=f"文字高さの微差混在: {h1} ({h_counts[h1]}件) と {h2} ({h_counts[h2]}件) を統一推奨",
                        )
                    )
            if len(distinct_h) >= 6:
                issues.append(
                    LintIssue(
                        code="TEXT_HEIGHT_DRIFT",
                        severity="WARN",
                        message=f"文字高さの種類が過多 ({len(distinct_h)}種類: {distinct_h[:8]})。役割ごとに3〜4階層へ整理推奨",
                    )
                )

    # --- 5. STYLE_BYLAYER & STYLE_MIX ---
    if check_bylayer and total_style_checked >= 5:
        if bylayer_violations_color > 0:
            pct = 100.0 * bylayer_violations_color / total_style_checked
            if bylayer_violations_color >= 3 or pct >= 10.0:
                issues.append(
                    LintIssue(
                        code="STYLE_BYLAYER",
                        severity="WARN",
                        message=f"色(color)の個別直指定が {bylayer_violations_color}/{total_style_checked}件 ({pct:.0f}%)。ByLayer統一を推奨",
                    )
                )
        if bylayer_violations_lw > 0:
            pct = 100.0 * bylayer_violations_lw / total_style_checked
            if bylayer_violations_lw >= 3 or pct >= 10.0:
                issues.append(
                    LintIssue(
                        code="STYLE_BYLAYER",
                        severity="WARN",
                        message=f"線幅(lineweight)の個別直指定が {bylayer_violations_lw}/{total_style_checked}件 ({pct:.0f}%)。ByLayer統一を推奨",
                    )
                )

    text_styles = Counter(t.style for t in model_texts)
    if len(text_styles) >= 4:
        issues.append(
            LintIssue(
                code="STYLE_MIX",
                severity="WARN",
                message=f"テキストスタイルが {len(text_styles)}種類混在 ({', '.join(list(text_styles)[:5])})",
            )
        )
    if len(dim_styles) >= 3:
        issues.append(
            LintIssue(
                code="STYLE_MIX",
                severity="WARN",
                message=f"寸法スタイル(DIMSTYLE)が {len(dim_styles)}種類混在 ({', '.join(list(dim_styles)[:5])})",
            )
        )

    # --- 6. FRAME_OVERFLOW ---
    frame_box = _detect_frame_box(segments, texts)
    if frame_box is not None:
        fx0, fy0, fx1, fy1 = frame_box
        tol = max(2.0, min(fx1 - fx0, fy1 - fy0) * 0.005)
        for tb in model_texts:
            if tb.x0 < fx0 - tol or tb.x1 > fx1 + tol or tb.y0 < fy0 - tol or tb.y1 > fy1 + tol:
                issues.append(
                    LintIssue(
                        code="FRAME_OVERFLOW",
                        severity="ERROR",
                        message=f'文字 "{tb.text[:24]}" が図枠外へはみ出し',
                        x=round(tb.cx, 2),
                        y=round(tb.cy, 2),
                        layer=tb.layer,
                        handle=tb.handle,
                        box=[round(tb.x0, 2), round(tb.y0, 2), round(tb.x1, 2), round(tb.y1, 2)],
                    )
                )
        overflow_seg_layers: Counter[str] = Counter()
        for seg in segments:
            if seg.from_block or _is_frame_layer(seg.layer):
                continue
            if (
                min(seg.x1, seg.x2) < fx0 - tol * 2
                or max(seg.x1, seg.x2) > fx1 + tol * 2
                or min(seg.y1, seg.y2) < fy0 - tol * 2
                or max(seg.y1, seg.y2) > fy1 + tol * 2
            ):
                overflow_seg_layers[seg.layer] += 1
        if overflow_seg_layers:
            total_ov = sum(overflow_seg_layers.values())
            top_layers = ", ".join(f"{k}:{v}" for k, v in overflow_seg_layers.most_common(3))
            issues.append(
                LintIssue(
                    code="FRAME_OVERFLOW",
                    severity="ERROR",
                    message=f"図枠外へはみ出す線分/図形が {total_ov}件 ({top_layers})",
                )
            )

    # --- 7. DUPLICATE_LINE & ZERO_LEN ---
    seen_segs: Counter[tuple[float, float, float, float]] = Counter()
    for seg in segments:
        if seg.from_block:
            continue
        p1 = (round(seg.x1, 2), round(seg.y1, 2))
        p2 = (round(seg.x2, 2), round(seg.y2, 2))
        key = (p1[0], p1[1], p2[0], p2[1]) if p1 <= p2 else (p2[0], p2[1], p1[0], p1[1])
        seen_segs[key] += 1
    dup_count = sum(c - 1 for c in seen_segs.values() if c > 1)
    if dup_count >= 5:
        issues.append(
            LintIssue(
                code="DUPLICATE_LINE",
                severity="WARN",
                message=f"完全重複する線分が {dup_count}本あります（OVERKILL / 重複整理を推奨）",
            )
        )
    if zero_len_count > 0:
        issues.append(
            LintIssue(
                code="ZERO_LEN",
                severity="WARN",
                message=f"長さゼロのゴミ線分が {zero_len_count}本あります",
            )
        )

    # Sort: ERROR first, then by code
    issues.sort(key=lambda i: (0 if i.severity == "ERROR" else 1, i.code, i.y or 0.0, i.x or 0.0))
    err_count = sum(1 for i in issues if i.severity == "ERROR")
    warn_count = sum(1 for i in issues if i.severity == "WARN")
    suggested_windows = _cluster_issue_windows(issues, max_windows=3)

    return {
        "file": str(path),
        "status": "PASS" if err_count == 0 else "FAIL",
        "errors": err_count,
        "warnings": warn_count,
        "stats": {
            "texts": len(texts),
            "segments": len(segments),
            "text_heights": sorted({round(t.height, 2) for t in model_texts}),
            "frame_detected": list(round(v, 1) for v in frame_box) if frame_box else None,
        },
        "suggested_windows": suggested_windows,
        "issues": [asdict(i) for i in issues],
    }


def format_report_text(report: dict[str, Any], max_issues: int = 30) -> str:
    """Render a compact, token-efficient human/AI-readable lint summary."""
    lines: list[str] = []
    st = report["status"]
    errs = report["errors"]
    warns = report["warnings"]
    stats = report["stats"]
    lines.append(
        f"[{st}] {Path(report['file']).name} | errors={errs}, warnings={warns} "
        f"(texts={stats['texts']}, segs={stats['segments']}, heights={stats['text_heights']})"
    )

    issues = report["issues"]
    for idx, iss in enumerate(issues[:max_issues], start=1):
        loc = f" @({iss['x']},{iss['y']})" if iss.get("x") is not None else ""
        lyr = f" [{iss['layer']}]" if iss.get("layer") else ""
        lines.append(f"  {idx:>2}. [{iss['severity']}] {iss['code']}: {iss['message']}{loc}{lyr}")

    if len(issues) > max_issues:
        lines.append(f"  ... (+{len(issues) - max_issues} more issues; pass --max-issues or --json to view all)")

    wins = report.get("suggested_windows") or []
    if wins:
        win_strs = [f"{w[0]},{w[1]},{w[2]},{w[3]}" for w in wins]
        lines.append("  Suggested zoom windows for targeted render: " + " | ".join(win_strs))

    return "\n".join(lines)
