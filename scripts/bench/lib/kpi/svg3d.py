import math
from xml.sax.saxutils import escape

from charts import PALETTE, ceiling, number

BACKGROUND = "#0E0E0E"
INK = "#F5F5F5"
BIN_WIDTH = 56
BAR_WIDTH = 30
DEPTH_X = 24
DEPTH_Y = 34
BAR_DEPTH = 0.45
HEIGHT = 220
LEFT = 64
RIGHT = 170
TOP = 64
BOTTOM = 96


def polygon(points, fill, **extra):
    path = " ".join(f"{x:.1f},{y:.1f}" for x, y in points)
    attributes = "".join(
        f' {k.replace("_", "-")}="{v}"' for k, v in extra.items()
    )
    return f'<polygon points="{path}" fill="{fill}"{attributes}/>'


def line(x1, y1, x2, y2, opacity):
    return (
        f'<line x1="{x1:.1f}" y1="{y1:.1f}" x2="{x2:.1f}" y2="{y2:.1f}" '
        f'stroke="{INK}" stroke-opacity="{opacity}"/>'
    )


def label(x, y, content, size=13, anchor="start", fill=INK, angle=None):
    turn = f' transform="rotate({angle} {x:.1f} {y:.1f})"' if angle else ""
    return (
        f'<text x="{x:.1f}" y="{y:.1f}" font-size="{size}" fill="{fill}" '
        f'text-anchor="{anchor}"{turn}>{escape(content)}</text>'
    )


def bar(x, y, height, fill, tip):
    dx, dy = DEPTH_X * BAR_DEPTH, DEPTH_Y * BAR_DEPTH
    top = y - height
    front = [(x, y), (x + BAR_WIDTH, y), (x + BAR_WIDTH, top), (x, top)]
    lid = [
        (x, top),
        (x + BAR_WIDTH, top),
        (x + BAR_WIDTH + dx, top - dy),
        (x + dx, top - dy),
    ]
    side = [
        (x + BAR_WIDTH, y),
        (x + BAR_WIDTH + dx, y - dy),
        (x + BAR_WIDTH + dx, top - dy),
        (x + BAR_WIDTH, top),
    ]
    return [
        f"<g><title>{escape(tip)}</title>",
        polygon(front, fill),
        polygon(lid, fill),
        polygon(lid, INK, fill_opacity="0.35"),
        polygon(side, fill),
        polygon(side, BACKGROUND, fill_opacity="0.45"),
        "</g>",
    ]


def histogram(title, subtitle, bins, rows):
    count = len(rows)
    wide = len(bins) * BIN_WIDTH
    deep_x, deep_y = (count - 1) * DEPTH_X, (count - 1) * DEPTH_Y
    width = LEFT + wide + deep_x + RIGHT
    height = TOP + HEIGHT + deep_y + BOTTOM
    base = TOP + HEIGHT + deep_y
    top = 4 * math.ceil(ceiling(max(max(counts) for _, counts in rows) / 4))
    scale = HEIGHT / top
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" '
        f'width="{width}" height="{height}" role="img" '
        'font-family="Trebuchet MS, Verdana, Arial, sans-serif">',
        f"<title>{escape(title)}</title>",
        f'<rect width="{width}" height="{height}" fill="{BACKGROUND}"/>',
        label(16, 26, title, 17),
        label(16, 47, subtitle, 12),
    ]
    far_x, far_y = LEFT + deep_x, base - deep_y
    for tick in range(5):
        value = top * tick // 4
        rise = value * scale
        out.append(line(LEFT, base - rise, far_x, far_y - rise, 0.18))
        out.append(line(far_x, far_y - rise, far_x + wide, far_y - rise, 0.18))
        out.append(label(LEFT - 8, base - rise + 4, number(value), 12, "end"))
    out.append(line(LEFT, base, LEFT, base - HEIGHT, 0.5))
    out.append(label(18, base - HEIGHT / 2, "instances", 13, "middle", INK, -90))
    for position, (name, counts) in enumerate(rows):
        back = count - 1 - position
        x0, y0 = LEFT + back * DEPTH_X, base - back * DEPTH_Y
        colour = PALETTE[position % len(PALETTE)]
        out.append('<g class="run-row">')
        out.append(line(x0, y0, x0 + wide, y0, 0.35))
        for index, value in enumerate(counts):
            if not value:
                continue
            x = x0 + index * BIN_WIDTH + (BIN_WIDTH - BAR_WIDTH) / 2
            tip = f"{name}: {value} instances in {bins[index]} min"
            out += bar(x, y0, value * scale, colour, tip)
            if back:
                continue
            above = y0 - value * scale - DEPTH_Y * BAR_DEPTH - 3
            out.append(label(x + BAR_WIDTH / 2, above, str(value), 12, "middle"))
        out.append(label(x0 + wide + 18, y0 + 4, name, 13, "start", colour))
        out.append("</g>")
    for index, name in enumerate(bins):
        x = LEFT + (index + 0.5) * BIN_WIDTH
        out.append(label(x, base + 18, name, 12, "end", INK, -45))
    out.append(
        label(LEFT + wide / 2, height - 12, "duration per instance (min)", 13, "middle")
    )
    return "\n".join([*out, "</svg>"]) + "\n"
