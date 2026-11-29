import math

PALETTE = ("#FF9933", "#CC99CC", "#9999FF", "#66CCCC")
COLOURS = ("orange", "lilac", "periwinkle", "teal")
STEPS = (1, 2, 2.5, 5, 10)


def number(value):
    if value == 0:
        return "0"
    digits = max(2 - math.floor(math.log10(abs(value))), 0)
    out = f"{value:.{digits}f}"
    return out.rstrip("0").rstrip(".") if "." in out else out


def ceiling(value):
    if value <= 0:
        return 1
    target = value * 1.1
    scale = 10 ** math.floor(math.log10(target))
    return next(step * scale for step in STEPS if step * scale >= target * 0.999999)


def xychart(title, labels, axis, series):
    if not labels or not series:
        raise ValueError("a chart needs data")
    top = ceiling(max(value for _, data in series for value in data))
    quoted = ", ".join(f'"{label}"' for label in labels)
    lines = [
        "```mermaid",
        "xychart-beta",
        f'    title "{title}"',
        f"    x-axis [{quoted}]",
        f'    y-axis "{axis}" 0 --> {number(top)}',
    ]
    for kind, data in series:
        lines.append(f"    {kind} [{', '.join(map(number, data))}]")
    return "\n".join([*lines, "```"])
