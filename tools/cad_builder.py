#!/usr/bin/env python3
"""Role-enforced CAD builder (`CadDrawing`) for AI-generated DXF/JWW drawings.

Prevents layer inconsistency, ByLayer violations, missing `dim.render()`, font corruption,
and text-on-line collisions by construction:
  - Auto-registers all 14 standard layers (`D-FRAME`, `D-TTL`, `D-TBL`, `D-DIM`, `D-CENTER`,
    `D-HIDDEN`, `D-HATCH`, `D-BGD`, `D-ADD`, `D-STR`, `D-EQUIP`, `D-PIPE`, `D-OBJ`, `D-TXT`)
  - Enforces Japanese text style `JP` (`msgothic.ttc`) and snaps text heights to allowed tiers
  - Auto-computes leader shelf lengths, pipe double-line offsets, table cell fitting, and
    always calls `.render()` on dimensions so JWW export never drops them.
"""

from __future__ import annotations

import math
from pathlib import Path
from typing import Any, Sequence

import ezdxf
from ezdxf.enums import TextEntityAlignment

from cad_autolayer import STANDARD_LAYERS
import cad_lint

PAPER_SIZES_MM: dict[str, tuple[float, float]] = {
    "A4": (297.0, 210.0),
    "A3": (420.0, 297.0),
    "A2": (594.0, 420.0),
    "A1": (841.0, 594.0),
    "A0": (1189.0, 841.0),
}

_ROLE_ALIASES: dict[str, str] = {
    "FRAME": "D-FRAME",
    "TTL": "D-TTL",
    "TITLE": "D-TTL",
    "TBL": "D-TBL",
    "TABLE": "D-TBL",
    "TXT": "D-TXT",
    "TEXT": "D-TXT",
    "NOTE": "D-TXT",
    "DIM": "D-DIM",
    "CENTER": "D-CENTER",
    "CEN": "D-CENTER",
    "HIDDEN": "D-HIDDEN",
    "HID": "D-HIDDEN",
    "HATCH": "D-HATCH",
    "BGD": "D-BGD",
    "EXIST": "D-BGD",
    "REF": "D-BGD",
    "ADD": "D-ADD",
    "NEW": "D-ADD",
    "ACCENT": "D-ADD",
    "STR": "D-STR",
    "FND": "D-STR",
    "EQUIP": "D-EQUIP",
    "ELC": "D-EQUIP",
    "PANEL": "D-EQUIP",
    "PIPE": "D-PIPE",
    "COND": "D-PIPE",
    "OBJ": "D-OBJ",
}

_ALIGN_MAP: dict[str, TextEntityAlignment] = {
    "L": TextEntityAlignment.LEFT,
    "C": TextEntityAlignment.CENTER,
    "R": TextEntityAlignment.RIGHT,
    "TL": TextEntityAlignment.TOP_LEFT,
    "TC": TextEntityAlignment.TOP_CENTER,
    "TR": TextEntityAlignment.TOP_RIGHT,
    "ML": TextEntityAlignment.MIDDLE_LEFT,
    "MC": TextEntityAlignment.MIDDLE_CENTER,
    "MR": TextEntityAlignment.MIDDLE_RIGHT,
    "BL": TextEntityAlignment.BOTTOM_LEFT,
    "BC": TextEntityAlignment.BOTTOM_CENTER,
    "BR": TextEntityAlignment.BOTTOM_RIGHT,
}


def resolve_role_layer(role: str) -> str:
    r = role.strip().upper()
    if r in STANDARD_LAYERS:
        return r
    if r in _ROLE_ALIASES:
        return _ROLE_ALIASES[r]
    if f"D-{r}" in STANDARD_LAYERS:
        return f"D-{r}"
    raise ValueError(f"Unknown layer/role '{role}'. Valid roles: {', '.join(sorted(_ROLE_ALIASES))}")


class CadDrawing:
    """High-level wrapper around `ezdxf` enforcing standard layers and collision-free styling."""

    def __init__(
        self,
        paper: str = "A3",
        origin: str = "center",  # "center" (JWW standard) | "lower-left"
        allowed_heights: Sequence[float] = (2.5, 3.5, 5.0),
        snap_heights: bool = True,
    ) -> None:
        if paper.upper() not in PAPER_SIZES_MM:
            raise ValueError(f"Unsupported paper '{paper}'. Choose from {list(PAPER_SIZES_MM)}")
        self.paper = paper.upper()
        self.paper_w, self.paper_h = PAPER_SIZES_MM[self.paper]
        self.origin = origin
        self.allowed_heights = sorted(float(h) for h in allowed_heights)
        self.snap_heights = snap_heights

        self.doc = ezdxf.new("R2010", setup=True)
        if "JP" not in self.doc.styles:
            self.doc.styles.add("JP", font="msgothic.ttc")
        self.msp = self.doc.modelspace()

        for lname, spec in STANDARD_LAYERS.items():
            if lname not in self.doc.layers:
                lt = spec["linetype"] if spec["linetype"] in self.doc.linetypes else "Continuous"
                self.doc.layers.add(lname, color=spec["color"], linetype=lt)

    def _snap_h(self, h: float) -> float:
        if not self.snap_heights or not self.allowed_heights:
            return float(h)
        return min(self.allowed_heights, key=lambda ah: abs(ah - h))

    def sheet_bounds(self, margin: float = 10.0) -> tuple[float, float, float, float]:
        if self.origin == "center":
            x0, y0 = -0.5 * self.paper_w + margin, -0.5 * self.paper_h + margin
            x1, y1 = 0.5 * self.paper_w - margin, 0.5 * self.paper_h - margin
        else:
            x0, y0 = margin, margin
            x1, y1 = self.paper_w - margin, self.paper_h - margin
        return (x0, y0, x1, y1)

    def add_standard_frame(
        self,
        title: str,
        *,
        drawing_no: str = "",
        scale: str = "1:1",
        project: str = "",
        company: str = "",
        date: str = "",
        margin: float = 10.0,
    ) -> tuple[float, float, float, float]:
        """Draw outer sheet border (`D-FRAME`) and bottom-right title block (`D-TTL`)."""
        fx0, fy0, fx1, fy1 = self.sheet_bounds(margin=margin)
        self.msp.add_lwpolyline(
            [(fx0, fy0), (fx1, fy0), (fx1, fy1), (fx0, fy1)],
            close=True,
            dxfattribs={"layer": "D-FRAME"},
        )

        # Compact JIS-style bottom-right title block (width 140mm, height 28mm)
        tb_w, tb_h = 140.0, 28.0
        tx0, ty0 = fx1 - tb_w, fy0
        tx1, ty1 = fx1, fy0 + tb_h
        self.msp.add_lwpolyline(
            [(tx0, ty0), (tx1, ty0), (tx1, ty1), (tx0, ty1)],
            close=True,
            dxfattribs={"layer": "D-TTL"},
        )
        # Horizontal splits: y0+9, y0+19
        r1 = ty0 + 9.0
        r2 = ty0 + 19.0
        self.msp.add_line((tx0, r1), (tx1, r1), dxfattribs={"layer": "D-TTL"})
        self.msp.add_line((tx0, r2), (tx1, r2), dxfattribs={"layer": "D-TTL"})
        # Bottom row vertical splits: scale | date | drawing_no
        c1 = tx0 + 42.0
        c2 = tx0 + 90.0
        self.msp.add_line((c1, ty0), (c1, r1), dxfattribs={"layer": "D-TTL"})
        self.msp.add_line((c2, ty0), (c2, r1), dxfattribs={"layer": "D-TTL"})

        if project:
            self._fit_cell_text(tx0, r2, tx1, ty1, project, height=2.5, layer="D-TTL")
        elif company:
            self._fit_cell_text(tx0, r2, tx1, ty1, company, height=2.5, layer="D-TTL")
        self._fit_cell_text(tx0, r1, tx1, r2, title, height=3.5, layer="D-TTL")
        self._fit_cell_text(tx0, ty0, c1, r1, f"S={scale}", height=2.5, layer="D-TTL")
        if date:
            self._fit_cell_text(c1, ty0, c2, r1, date, height=2.5, layer="D-TTL")
        elif company and project:
            self._fit_cell_text(c1, ty0, c2, r1, company, height=2.5, layer="D-TTL")
        if drawing_no:
            self._fit_cell_text(c2, ty0, tx1, r1, drawing_no, height=2.5, layer="D-TTL")

        return (fx0, fy0, fx1, fy1)

    def _fit_cell_text(
        self, x0: float, y0: float, x1: float, y1: float, content: str, height: float, layer: str, align: str = "MC"
    ) -> Any:
        h = self._snap_h(height)
        cell_w = max(4.0, x1 - x0)
        pad = min(1.5, max(0.8, cell_w * 0.05))
        avail_w = max(3.0, cell_w - 2.0 * pad)
        est_w = cad_lint.estimate_line_width(content, h, 1.0)
        wf = avail_w / max(est_w, 1e-6)
        # If width_factor would compress below 0.55, step down one allowed text height before clamping
        if wf < 0.55 and self.allowed_heights:
            smaller = [ah for ah in sorted(self.allowed_heights, reverse=True) if ah < h - 1e-6]
            if smaller:
                h = smaller[0]
                est_w = cad_lint.estimate_line_width(content, h, 1.0)
                wf = avail_w / max(est_w, 1e-6)
        wf = min(1.0, max(0.40, wf))
        cx = 0.5 * (x0 + x1) if "C" in align else (x0 + pad if "L" in align else x1 - pad)
        cy = 0.5 * (y0 + y1)
        t = self.msp.add_text(
            content,
            height=h,
            dxfattribs={"layer": layer, "style": "JP", "width": round(wf, 3)},
        )
        t.set_placement((cx, cy), align=_ALIGN_MAP.get(align, TextEntityAlignment.MIDDLE_CENTER))
        return t

    def line(self, p1: tuple[float, float], p2: tuple[float, float], role: str = "OBJ") -> Any:
        return self.msp.add_line(p1, p2, dxfattribs={"layer": resolve_role_layer(role)})

    def center_line(self, p1: tuple[float, float], p2: tuple[float, float]) -> Any:
        return self.msp.add_line(p1, p2, dxfattribs={"layer": "D-CENTER"})

    def hidden_line(self, p1: tuple[float, float], p2: tuple[float, float]) -> Any:
        return self.msp.add_line(p1, p2, dxfattribs={"layer": "D-HIDDEN"})

    def polyline(self, points: Sequence[tuple[float, float]], role: str = "OBJ", closed: bool = False) -> Any:
        return self.msp.add_lwpolyline(points, close=closed, dxfattribs={"layer": resolve_role_layer(role)})

    def circle(self, center: tuple[float, float], radius: float, role: str = "OBJ") -> Any:
        return self.msp.add_circle(center, radius, dxfattribs={"layer": resolve_role_layer(role)})

    def arc(
        self, center: tuple[float, float], radius: float, start_angle: float, end_angle: float, role: str = "OBJ"
    ) -> Any:
        return self.msp.add_arc(
            center, radius, start_angle, end_angle, dxfattribs={"layer": resolve_role_layer(role)}
        )

    def rect(
        self,
        x0: float,
        y0: float,
        x1: float,
        y1: float,
        *,
        role: str = "OBJ",
        label: str | None = None,
        label_pos: str = "center",  # "center" | "top" | "bottom"
        label_height: float = 3.5,
    ) -> Any:
        rx0, rx1 = min(x0, x1), max(x0, x1)
        ry0, ry1 = min(y0, y1), max(y0, y1)
        pl = self.msp.add_lwpolyline(
            [(rx0, ry0), (rx1, ry0), (rx1, ry1), (rx0, ry1)],
            close=True,
            dxfattribs={"layer": resolve_role_layer(role)},
        )
        if label:
            h = self._snap_h(label_height)
            txt_role = "ADD" if resolve_role_layer(role) == "D-ADD" else "TXT"
            if label_pos == "top":
                self.text((0.5 * (rx0 + rx1), ry1 + 0.55 * h + 1.2), label, height=h, align="BC", role=txt_role)
            elif label_pos == "bottom":
                self.text((0.5 * (rx0 + rx1), ry0 - 0.55 * h - 1.2), label, height=h, align="TC", role=txt_role)
            else:
                self._fit_cell_text(rx0, ry0, rx1, ry1, label, height=h, layer=resolve_role_layer(txt_role))
        return pl

    def pipe_route(
        self,
        points: Sequence[tuple[float, float]],
        *,
        width: float = 0.0,
        role: str = "PIPE",
        with_centerline: bool = False,
    ) -> list[Any]:
        """Draw a single-line or parallel double-line pipe/conduit route on `D-PIPE`."""
        if len(points) < 2:
            return []
        lyr = resolve_role_layer(role)
        created: list[Any] = []
        if width <= 0.0:
            created.append(self.msp.add_lwpolyline(points, close=False, dxfattribs={"layer": lyr}))
            return created

        half = 0.5 * width
        # Compute mitered left/right offset polylines
        n_pts = len(points)
        normals: list[tuple[float, float]] = []
        for i in range(n_pts - 1):
            dx = points[i + 1][0] - points[i][0]
            dy = points[i + 1][1] - points[i][1]
            ln = max(math.hypot(dx, dy), 1e-9)
            normals.append((-dy / ln, dx / ln))

        left_pts: list[tuple[float, float]] = []
        right_pts: list[tuple[float, float]] = []
        for i, (px, py) in enumerate(points):
            if i == 0:
                nx, ny = normals[0]
                scale = 1.0
            elif i == n_pts - 1:
                nx, ny = normals[-1]
                scale = 1.0
            else:
                n1x, n1y = normals[i - 1]
                n2x, n2y = normals[i]
                mx, my = n1x + n2x, n1y + n2y
                ml = math.hypot(mx, my)
                if ml < 1e-6:
                    nx, ny, scale = n1x, n1y, 1.0
                else:
                    nx, ny = mx / ml, my / ml
                    dot = max(0.35, nx * n1x + ny * n1y)
                    scale = min(2.2, 1.0 / dot)
            left_pts.append((px + nx * half * scale, py + ny * half * scale))
            right_pts.append((px - nx * half * scale, py - ny * half * scale))

        created.append(self.msp.add_lwpolyline(left_pts, close=False, dxfattribs={"layer": lyr}))
        created.append(self.msp.add_lwpolyline(right_pts, close=False, dxfattribs={"layer": lyr}))
        if with_centerline:
            created.append(self.msp.add_lwpolyline(points, close=False, dxfattribs={"layer": "D-CENTER"}))
        return created

    def text(
        self,
        at: tuple[float, float],
        content: str,
        *,
        height: float = 3.5,
        align: str = "MC",
        rotation: float = 0.0,
        role: str = "TXT",
    ) -> Any:
        h = self._snap_h(height)
        t = self.msp.add_text(
            content,
            height=h,
            rotation=rotation,
            dxfattribs={"layer": resolve_role_layer(role), "style": "JP"},
        )
        t.set_placement(at, align=_ALIGN_MAP.get(align.upper(), TextEntityAlignment.MIDDLE_CENTER))
        return t

    def leader(
        self,
        tip: tuple[float, float],
        elbow: tuple[float, float],
        content: str,
        *,
        height: float = 2.5,
        arrow_size: float = 2.0,
    ) -> None:
        """Draw a collision-free leader (arrow + shaft + auto-sized horizontal shelf on `D-DIM`, text on `D-TXT`)."""
        h = self._snap_h(height)
        direction = 1.0 if elbow[0] >= tip[0] else -1.0
        shelf_len = cad_lint.estimate_line_width(content, h, 1.0) + 3.0
        shelf_end = (elbow[0] + direction * shelf_len, elbow[1])

        # Shaft + shelf
        self.msp.add_lwpolyline([tip, elbow, shelf_end], close=False, dxfattribs={"layer": "D-DIM"})

        # Open V-tick arrowhead at tip
        dx, dy = elbow[0] - tip[0], elbow[1] - tip[1]
        ln = max(math.hypot(dx, dy), 1e-6)
        ux, uy = dx / ln, dy / ln
        ang = math.radians(18.0)
        ca, sa = math.cos(ang), math.sin(ang)
        w1 = (tip[0] + arrow_size * (ux * ca - uy * sa), tip[1] + arrow_size * (ux * sa + uy * ca))
        w2 = (tip[0] + arrow_size * (ux * ca + uy * sa), tip[1] + arrow_size * (-ux * sa + uy * ca))
        self.msp.add_line(tip, w1, dxfattribs={"layer": "D-DIM"})
        self.msp.add_line(tip, w2, dxfattribs={"layer": "D-DIM"})

        # Place text cleanly above shelf with safe clearance
        tx = 0.5 * (elbow[0] + shelf_end[0])
        ty = elbow[1] + 0.7
        self.text((tx, ty), content, height=h, align="BC", role="TXT")

    def dim_linear(
        self,
        p1: tuple[float, float],
        p2: tuple[float, float],
        *,
        offset: float = 10.0,
        text: str | None = None,
        angle: float | None = None,
        height: float = 2.5,
    ) -> Any:
        """Add a linear dimension on `D-DIM` and always call `.render()` for JWW compatibility."""
        h = self._snap_h(height)
        dx, dy = p2[0] - p1[0], p2[1] - p1[1]
        if angle is None:
            if abs(dy) <= 1e-6:
                angle = 0.0
            elif abs(dx) <= 1e-6:
                angle = 90.0
            else:
                angle = math.degrees(math.atan2(dy, dx))

        rad = math.radians(angle)
        nx, ny = -math.sin(rad), math.cos(rad)
        mx, my = 0.5 * (p1[0] + p2[0]), 0.5 * (p1[1] + p2[1])
        base = (mx + nx * offset, my + ny * offset)

        kwargs: dict[str, Any] = {
            "base": base,
            "p1": p1,
            "p2": p2,
            "angle": angle,
            "dimstyle": "EZDXF",
            "override": {
                "dimtxt": h,
                "dimasz": 2.0,
                "dimexo": 1.2,
                "dimexe": 1.5,
                "dimgap": 0.8,
                "dimtxsty": "JP",
            },
            "dxfattribs": {"layer": "D-DIM"},
        }
        if text is not None:
            kwargs["text"] = text
        dim = self.msp.add_linear_dim(**kwargs)
        dim.render()
        return dim

    def table(
        self,
        at: tuple[float, float],
        headers: Sequence[str],
        rows: Sequence[Sequence[str]],
        *,
        col_widths: Sequence[float] | None = None,
        row_height: float = 7.0,
        text_height: float = 2.5,
        role: str = "TBL",
    ) -> tuple[float, float, float, float]:
        """Draw an equipment/schedule table at top-left `at=(x, y)` on `D-TBL` with auto-fitted cells."""
        lyr = resolve_role_layer(role)
        h = self._snap_h(text_height)
        n_cols = len(headers)
        if col_widths is None:
            widths = []
            for ci in range(n_cols):
                samples = [headers[ci]] + [str(r[ci]) for r in rows if ci < len(r)]
                max_w = max(cad_lint.estimate_line_width(s, h, 1.0) for s in samples)
                widths.append(max(16.0, math.ceil(max_w + 6.0)))
        else:
            widths = [float(w) for w in col_widths]

        x0, y_top = at
        total_w = sum(widths)
        n_total_rows = 1 + len(rows)
        y_bot = y_top - n_total_rows * row_height

        # Outer border + internal grid lines
        self.msp.add_lwpolyline(
            [(x0, y_bot), (x0 + total_w, y_bot), (x0 + total_w, y_top), (x0, y_top)],
            close=True,
            dxfattribs={"layer": lyr},
        )
        for ri in range(1, n_total_rows):
            ry = y_top - ri * row_height
            self.msp.add_line((x0, ry), (x0 + total_w, ry), dxfattribs={"layer": lyr})

        cx_acc = x0
        col_bounds: list[tuple[float, float]] = []
        for ci, cw in enumerate(widths):
            col_bounds.append((cx_acc, cx_acc + cw))
            cx_acc += cw
            if ci < n_cols - 1:
                self.msp.add_line((cx_acc, y_bot), (cx_acc, y_top), dxfattribs={"layer": lyr})

        # Header cells + data cells
        for ci, h_txt in enumerate(headers):
            bx0, bx1 = col_bounds[ci]
            self._fit_cell_text(bx0, y_top - row_height, bx1, y_top, str(h_txt), height=h, layer=lyr, align="MC")

        for ri, row in enumerate(rows, start=1):
            ry1 = y_top - ri * row_height
            ry0 = ry1 - row_height
            for ci in range(min(n_cols, len(row))):
                bx0, bx1 = col_bounds[ci]
                self._fit_cell_text(bx0, ry0, bx1, ry1, str(row[ci]), height=h, layer=lyr, align="MC")

        return (x0, y_bot, x0 + total_w, y_top)

    def save(self, path: str | Path, *, run_lint: bool = True) -> dict[str, Any] | None:
        out_p = Path(path)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        self.doc.saveas(str(out_p))
        if run_lint:
            return cad_lint.lint_dxf(out_p, allowed_text_heights=list(self.allowed_heights))
        return None
