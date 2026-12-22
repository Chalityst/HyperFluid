"""Rewrite icons/**/*.svg as Android vector drawables: python shell/design/icons/to_vector.py

tray/x-y.svg, launcher.svg and plate.svg -> ic_x_y.xml, app/x.svg -> app_x.xml.
It knows only what these files use: path, rect, circle and one level of <g>.
"""
import pathlib, re
import xml.etree.ElementTree as ET

here = pathlib.Path(__file__).resolve().parent
out = here.parent.parent / "res" / "drawable"
DRAW = ("fill", "fill-opacity", "stroke", "stroke-opacity", "stroke-width", "stroke-linecap", "stroke-linejoin")


def n(v):
    return f"{v:.3f}".rstrip("0").rstrip(".")


def shape(tag, a):
    if tag == "path":
        return re.sub(r"(\.\d*?)0+(?=\D|$)", lambda m: m[1] if m[1] != "." else "", a["d"])
    if tag == "circle":
        x, y, r = (float(a[k]) for k in ("cx", "cy", "r"))
        return f"M{n(x - r)} {n(y)}a{n(r)} {n(r)} 0 1 0 {n(2 * r)} 0a{n(r)} {n(r)} 0 1 0 {n(-2 * r)} 0Z"
    x, y, w, h, r = (float(a[k]) for k in ("x", "y", "width", "height", "rx"))
    c = f"a{n(r)} {n(r)} 0 0 1 "
    return (f"M{n(x + r)} {n(y)}h{n(w - 2 * r)}{c}{n(r)} {n(r)}v{n(h - 2 * r)}{c}{n(-r)} {n(r)}"
            f"h{n(2 * r - w)}{c}{n(-r)} {n(-r)}v{n(2 * r - h)}{c}{n(r)} {n(-r)}Z")


def color(v, ink):
    v = ink if v == "currentColor" else v
    return "#" + "".join(c * 2 for c in v[1:]).upper() if len(v) == 4 else v.upper()


def paths(e, style, ink):
    for k in e:
        tag = k.tag.split("}")[1]
        s = {**style, **{a: k.get(a) for a in DRAW if k.get(a)}}
        if tag == "g":
            yield from paths(k, s, ink)
            continue
        p = [("pathData", shape(tag, k.attrib))]
        if s.get("fill", "#000") != "none":
            p.append(("fillColor", color(s.get("fill", "#000"), ink)))
            if "fill-opacity" in s:
                p.append(("fillAlpha", n(float(s["fill-opacity"]))))
        if s.get("stroke", "none") != "none":
            p += [("strokeColor", color(s["stroke"], ink)), ("strokeWidth", n(float(s.get("stroke-width", 1))))]
            for a, b in (("stroke-opacity", "strokeAlpha"), ("stroke-linecap", "strokeLineCap"), ("stroke-linejoin", "strokeLineJoin")):
                if a in s:
                    p.append((b, n(float(s[a])) if "opacity" in a else s[a]))
        yield "    <path " + " ".join(f'android:{a}="{v}"' for a, v in p) + " />\n"


out.mkdir(parents=True, exist_ok=True)
for f in sorted(here.rglob("*.svg")):
    svg = ET.parse(f).getroot()
    size = svg.get("width")
    body = "".join(paths(svg, {a: svg.get(a) for a in DRAW if svg.get(a)}, svg.get("color", "#000000")))
    name = ("app_" if f.parent.name == "app" else "ic_") + f.stem.replace("-", "_")
    (out / f"{name}.xml").write_text(
        f'<vector xmlns:android="http://schemas.android.com/apk/res/android" android:width="{size}dp" android:height="{size}dp"'
        f' android:viewportWidth="{size}" android:viewportHeight="{size}">\n{body}</vector>\n', "utf-8", newline="\n")
