"""Write the overlay's data files next to its DLL.

    python make_data.py [out_dir] [--model downtown.ts]

overlay-font.bin   a glyph atlas for ASCII 32-126 in the game's own HUD font,
                   PositecBold-Italic, drawn from its outlines in a Scaleform
                   font library (.gfx; --gfx), alpha only: "SSF2", u16 cell
                   width, cell height, columns, rows, atlas width, atlas
                   height, padding, then 95 u16 advances, then the bytes.
overlay-track.bin  the website's reconstruction in game coordinates (metres):
                   "SST4", u32 line count, then per line u32 closed, u32
                   count, count * (x, y, z, width) floats (the main loop, then
                   the route-change branch); then u32 tile count and per tile
                   u32 node (place | extra << 8), x, y, z floats: every solved
                   tile, the table's and the extras'; then the road graph
                   (downtownRoads.ts): u32 node count, per node u32 node,
                   one edge x, y, z and the other x, y, z floats; u32 link
                   count, per link u32 from node, u32 to node, u32 point
                   count, then per point one edge x, y, z and the other: the
                   link's edges as smooth curves (road_curves).

The track comes from the website's model (see ../local-state/probe.py); only
Downtown has a model-to-game frame so far.
"""
import argparse
import math
import os
import re
import struct
import sys

from PIL import Image, ImageChops, ImageDraw

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "local-state"))
import probe  # noqa: E402

# A Scaleform font library holding the game's fonts; the game's own are in
# data/resident.ark (Split_Second_ARK_Tool.exe -e). The Hungarian translation
# ships copies with its extra glyphs added.
DEFAULT_GFX = "D:/Git/WentTheFox/SplitSecondMagyaritas/res/fonts1.gfx"
DEFAULT_FONT = "PositecBold-Italic"
DEFAULT_MODEL = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../../web/resources/js/lib/tracks/downtown.ts"))


def power_of_two(n: int) -> int:
    size = 1
    while size < n:
        size *= 2
    return size


class Bits:
    """SWF's big-endian bit reader."""

    def __init__(self, data: bytes, pos: int = 0):
        self.data, self.bit = data, pos * 8

    def u(self, n: int) -> int:
        value = 0
        for _ in range(n):
            byte = self.data[self.bit >> 3]
            value = value << 1 | (byte >> (7 - (self.bit & 7))) & 1
            self.bit += 1
        return value

    def s(self, n: int) -> int:
        value = self.u(n)
        return value - (1 << n) if n and value >> (n - 1) else value


def swf_tags(path: str):
    data = open(path, "rb").read()
    if data[:3] not in (b"GFX", b"FWS"):
        raise ValueError(f"{path}: not an uncompressed GFX/SWF file")
    body = data[8:]
    pos = ((5 + 4 * (body[0] >> 3) + 7) // 8) + 4  # frame rect, rate, count
    while pos < len(body):
        code = struct.unpack_from("<H", body, pos)[0]
        pos += 2
        tag, length = code >> 6, code & 63
        if length == 63:
            length = struct.unpack_from("<I", body, pos)[0]
            pos += 4
        yield tag, body[pos:pos + length]
        pos += length
        if tag == 0:
            break


def glyph_contours(shape: bytes):
    """A DefineFont3 glyph's outline as closed polylines, in font units (y down)."""
    bits = Bits(shape)
    fill_bits, line_bits = bits.u(4), bits.u(4)
    contours, current, x, y = [], [], 0, 0
    while True:
        if bits.u(1) == 0:
            flags = bits.u(5)
            if flags == 0:
                break
            if flags & 1:  # move to
                n = bits.u(5)
                x, y = bits.s(n), bits.s(n)
                if len(current) > 2:
                    contours.append(current)
                current = [(x, y)]
            if flags & 2:
                bits.u(fill_bits)
            if flags & 4:
                bits.u(fill_bits)
            if flags & 8:
                bits.u(line_bits)
        elif bits.u(1):  # straight edge
            n = bits.u(4) + 2
            if bits.u(1):
                x, y = x + bits.s(n), y + bits.s(n)
            elif bits.u(1):
                y += bits.s(n)
            else:
                x += bits.s(n)
            current.append((x, y))
        else:  # quadratic curve
            n = bits.u(4) + 2
            cx, cy = x + bits.s(n), y + bits.s(n)
            ax, ay = cx + bits.s(n), cy + bits.s(n)
            for step in range(1, 9):
                t = step / 8
                current.append(((1 - t) ** 2 * x + 2 * (1 - t) * t * cx + t * t * ax,
                                (1 - t) ** 2 * y + 2 * (1 - t) * t * cy + t * t * ay))
            x, y = ax, ay
    if len(current) > 2:
        contours.append(current)
    return contours


def gfx_font(path: str, name: str):
    """(ascent, descent, {char: (advance, contours)}) of one DefineFont3 font."""
    for tag, b in swf_tags(path):
        if tag != 75:
            continue
        flags, name_len = b[2], b[4]
        if b[5:5 + name_len].rstrip(b"\0").decode("latin1") != name:
            continue
        wide = flags & 0x08
        q = 5 + name_len
        count = struct.unpack_from("<H", b, q)[0]
        q += 2
        fmt, size = ("<I", 4) if wide else ("<H", 2)
        offsets = [struct.unpack_from(fmt, b, q + i * size)[0] for i in range(count)]
        code_offset = struct.unpack_from(fmt, b, q + count * size)[0]
        codes = struct.unpack_from(f"<{count}H", b, q + code_offset)
        layout = q + code_offset + 2 * count
        ascent, descent, _ = struct.unpack_from("<hhh", b, layout)
        advances = struct.unpack_from(f"<{count}h", b, layout + 6)
        glyphs = {}
        for i, code in enumerate(codes):
            end = offsets[i + 1] if i + 1 < count else code_offset
            glyphs[chr(code)] = (advances[i], glyph_contours(b[q + offsets[i]:q + end]))
        return ascent, descent, glyphs
    raise ValueError(f"{name} is not in {path}")


def font_atlas(gfx: str, name: str, size: int = 64) -> bytes:
    """Draws the font's outlines (even-odd, 4x supersampled) into an atlas."""
    ascent, descent, glyphs = gfx_font(gfx, name)
    scale = size / (ascent + descent)
    chars = [chr(c) for c in range(32, 127)]
    pad = size // 4  # italic overhang on both sides
    cell_w = int(max(glyphs[c][0] for c in chars if c in glyphs) * scale) + 2 * pad
    cell_h = size + 2
    cols, rows = 16, 6
    width, height = power_of_two(cols * cell_w), power_of_two(rows * cell_h)
    image = Image.new("L", (width, height), 0)
    ss = 4
    for index, char in enumerate(chars):
        if char not in glyphs:
            continue
        mask = Image.new("1", (cell_w * ss, cell_h * ss), 0)
        for contour in glyphs[char][1]:
            layer = Image.new("1", mask.size, 0)
            ImageDraw.Draw(layer).polygon(
                [((pad + px * scale) * ss, (1 + ascent * scale + py * scale) * ss) for px, py in contour], fill=1)
            mask = ImageChops.logical_xor(mask, layer)
        glyph = mask.convert("L").resize((cell_w, cell_h), Image.LANCZOS)
        image.paste(glyph, ((index % cols) * cell_w, (index // cols) * cell_h))
    header = struct.pack("<4s7H", b"SSF2", cell_w, cell_h, cols, rows, width, height, pad)
    advances = struct.pack("<95H", *(int(round(glyphs[c][0] * scale)) if c in glyphs else 0 for c in chars))
    return header + advances + image.tobytes()


CURVE_STEP = 4.0  # metres between the points of a link's curved edges


def road_curves(edges, links):
    """Each link's two edges as Hermite curves, CURVE_STEP apart.

    A node's tangent runs from its through predecessor's edge point to its
    through successor's (the most crossed link in and out), so the links on
    either side of a node share it and the edge turns without a corner. The
    tangent is scaled to the link's length: nodes are 15 to 170 m apart, and
    a fixed scale would bulge the long links or kink the short ones.
    """
    before, after = {}, {}
    for a, b, n in links:
        if b not in before or n > before[b][1]:
            before[b] = (a, n)
        if a not in after or n > after[a][1]:
            after[a] = (b, n)

    def direction(node, side):
        p = edges[before[node][0]][side] if node in before else edges[node][side]
        q = edges[after[node][0]][side] if node in after else edges[node][side]
        d = [q[k] - p[k] for k in range(3)]
        length = math.sqrt(sum(v * v for v in d))
        return [v / length for v in d] if length > 1e-3 else None

    curves = []
    for a, b, _ in links:
        points = []
        sides = []
        for side in (0, 1):
            p0, p1 = edges[a][side], edges[b][side]
            chord = [p1[k] - p0[k] for k in range(3)]
            length = math.sqrt(sum(v * v for v in chord))
            da = direction(a, side) or [v / max(length, 1e-3) for v in chord]
            db = direction(b, side) or [v / max(length, 1e-3) for v in chord]
            sides.append((p0, p1, [v * length for v in da], [v * length for v in db], length))
        steps = max(1, math.ceil(max(sides[0][4], sides[1][4]) / CURVE_STEP))
        for i in range(steps + 1):
            t = i / steps
            h00, h10, h01, h11 = 2*t**3 - 3*t**2 + 1, t**3 - 2*t**2 + t, -2*t**3 + 3*t**2, t**3 - t**2
            points.append(tuple(
                tuple(h00 * p0[k] + h10 * m0[k] + h01 * p1[k] + h11 * m1[k] for k in range(3))
                for p0, p1, m0, m1, _ in sides))
        curves.append(points)
    return curves


def track(model: str) -> bytes:
    tiles, centreline = probe.load_tiles(model, probe.default_extras(model))
    branch_path = os.path.join(os.path.dirname(model), "branch.ts")
    branch = [
        (float(x), float(y), float(z), 2 * float(half))
        for x, y, z, half in re.findall(
            r"x: (-?[\d.]+), y: (-?[\d.]+), z: (-?[\d.]+), place: \d+, extra: \d+, half: (-?[\d.]+)",
            open(branch_path, encoding="utf-8").read(),
        )
    ] if os.path.exists(branch_path) else []
    d = probe.DOWNTOWN
    frame = probe.Frame(d["scale"], d["dx"], d["dy"], d["dz"])
    lines = [(1, centreline)] + ([(0, branch)] if branch else [])
    out = [struct.pack("<4sI", b"SST4", len(lines))]
    for closed, points in lines:
        out.append(struct.pack("<II", closed, len(points)))
        for x, y, z, width in points:
            gx, gy, gz = frame.game((x, y, z))
            out.append(struct.pack("<4f", gx, gy, gz, width * frame.scale))
    out.append(struct.pack("<I", len(tiles)))
    for (place, extra), origin in sorted(tiles.items()):
        out.append(struct.pack("<I3f", place | extra << 8, *frame.game(origin)))
    roads_path = os.path.join(os.path.dirname(model), "downtownRoads.ts")
    text = open(roads_path, encoding="utf-8").read() if os.path.exists(roads_path) else ""
    nodes = re.findall(
        r"place: (\d+), extra: (\d+), samples: \d+, ax: (\S+), ay: (\S+), az: (\S+), bx: (\S+), by: (\S+), bz: (\S+) ", text)
    links = [
        (int(p1) | int(e1) << 8, int(p2) | int(e2) << 8, int(n))
        for p1, e1, p2, e2, n in re.findall(r"\['(\d+):(\d+)', '(\d+):(\d+)', (\d+)\]", text)
    ]
    edges = {}
    out.append(struct.pack("<I", len(nodes)))
    for place, extra, ax, ay, az, bx, by, bz in nodes:
        a = frame.game((float(ax), float(ay), float(az)))
        b = frame.game((float(bx), float(by), float(bz)))
        edges[int(place) | int(extra) << 8] = (a, b)
        out.append(struct.pack("<I6f", int(place) | int(extra) << 8, *a, *b))
    links = [link for link in links if link[0] in edges and link[1] in edges]
    curves = road_curves(edges, links)
    out.append(struct.pack("<I", len(links)))
    for (a, b, _), points in zip(links, curves):
        out.append(struct.pack("<III", a, b, len(points)))
        for left, right in points:
            out.append(struct.pack("<6f", *left, *right))
    print(f"track: {len(centreline)}-point loop, {len(branch)}-point branch, {len(tiles)} tiles, "
          f"road graph {len(nodes)} nodes, {len(links)} links")
    return b"".join(out)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("out_dir", nargs="?", default=os.path.join(HERE, "build", "x86"))
    parser.add_argument("--model", default=DEFAULT_MODEL)
    parser.add_argument("--gfx", default=DEFAULT_GFX)
    parser.add_argument("--font", default=DEFAULT_FONT)
    args = parser.parse_args()
    os.makedirs(args.out_dir, exist_ok=True)
    for name, data in (("overlay-font.bin", font_atlas(args.gfx, args.font)), ("overlay-track.bin", track(args.model))):
        with open(os.path.join(args.out_dir, name), "wb") as f:
            f.write(data)
        print(f"{name}: {len(data)} bytes")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
