# Regenerate assets/world-map.png from Natural Earth (public domain) land data:
#   curl -sSLO https://raw.githubusercontent.com/nvkelso/natural-earth-vector/master/geojson/ne_50m_land.geojson
#   python3 assets/make-world-map.py ne_50m_land.geojson assets/world-map.png 512
#
# Rasterise Natural Earth land polygons into an antialiased greyscale PNG:
# equirectangular, longitude -180..180, latitude 84..-58 (Antarctica left out).
import json, sys, zlib, struct

src, dst, W = sys.argv[1], sys.argv[2], int(sys.argv[3])
LAT_TOP, LAT_BOTTOM = 84.0, -58.0
H = round(W * (LAT_TOP - LAT_BOTTOM) / 360.0)
SUB = 8  # vertical samples per pixel

edges = []  # (y0, y1, x at y0, dx/dy) in pixel units, y0 < y1
def add_ring(ring):
    pts = [((lon + 180.0) / 360.0 * W, (LAT_TOP - lat) / (LAT_TOP - LAT_BOTTOM) * H) for lon, lat in ring]
    for (x0, y0), (x1, y1) in zip(pts, pts[1:] + pts[:1]):
        if y0 == y1:
            continue
        if y0 > y1:
            x0, y0, x1, y1 = x1, y1, x0, y0
        edges.append((y0, y1, x0, (x1 - x0) / (y1 - y0)))

for feature in json.load(open(src))["features"]:
    g = feature["geometry"]
    polys = [g["coordinates"]] if g["type"] == "Polygon" else g["coordinates"]
    for poly in polys:
        for ring in poly:
            add_ring(ring)

# bucket edges by the sample rows they span
rows = H * SUB
buckets = [[] for _ in range(rows + 1)]
for e in edges:
    first = max(0, int(e[0] * SUB - 0.5) )
    if first <= rows:
        buckets[min(first, rows)].append(e)

active = []
coverage = [[0.0] * W for _ in range(H)]
for s in range(rows):
    y = (s + 0.5) / SUB
    active.extend(buckets[s])
    active = [e for e in active if e[1] > y]
    xs = sorted(e[2] + (y - e[0]) * e[3] for e in active if e[0] <= y)
    row = coverage[s // SUB]
    for a, b in zip(xs[0::2], xs[1::2]):  # even-odd spans
        a, b = max(a, 0.0), min(b, float(W))
        if b <= a:
            continue
        ia, ib = int(a), int(b)
        if ia == ib:
            row[ia] += (b - a) / SUB
            continue
        row[ia] += (ia + 1 - a) / SUB
        for i in range(ia + 1, min(ib, W)):
            row[i] += 1.0 / SUB
        if ib < W:
            row[ib] += (b - ib) / SUB

raw = b"".join(b"\x00" + bytes(min(255, round(c * 255)) for c in r) for r in coverage)
def chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xffffffff)
png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", W, H, 8, 0, 0, 0, 0)) \
    + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b"")
open(dst, "wb").write(png)
print(W, H, len(png), "bytes")
