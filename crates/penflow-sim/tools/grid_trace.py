"""Turn a recorded input trace into Krita-countable A/B traces.

Usage:
    python grid_trace.py <recorded.jsonl> <out-prefix>

Writes:
    <out-prefix>-old-client.jsonl    pen events exactly as recorded (the released
                                     Android app: a LEAVE right before every DOWN)
    <out-prefix>-fixed-client.jsonl  same, minus each LEAVE that is followed by a
                                     DOWN within 50 ms of Android time (what the
                                     fixed client sends)

Every stroke keeps its recorded timing, phases, pressure and buttons, but is
scaled down and moved into its own cell of a grid, so strokes never overlap
and the canvas can be checked by counting separate ink blobs. Only pen frames
are kept. Prints the stroke count (the expected blob count).
"""
import json
import struct
import sys

PEN = 0x82
GRACE_NS = 50_000_000


def load(path):
    lines = open(path, encoding='utf-8').read().splitlines()
    header = json.loads(lines[0])
    frames = []
    for line in lines[1:]:
        o = json.loads(line)
        if o['id'] != PEN:
            continue
        b = bytes.fromhex(o['hex'])
        ts, ph = struct.unpack('>qB', b[:9])
        x, y, p, tx, ty = struct.unpack('>5f', b[9:29])
        frames.append(dict(t_us=o['t_us'], ts=ts, ph=ph, x=x, y=y, p=p, tx=tx, ty=ty,
                           b=b[29], tool=b[30]))
    return header, frames


def encode(f):
    return (struct.pack('>qB', f['ts'], f['ph']) +
            struct.pack('>5f', f['x'], f['y'], f['p'], f['tx'], f['ty']) +
            bytes([f['b'], f['tool']])).hex()


def main():
    src, prefix = sys.argv[1], sys.argv[2]
    header, frames = load(src)

    # Stroke index per frame: contact frames (down/move/up) belong to the
    # current stroke; hover / leave frames belong to the upcoming one.
    downs = [i for i, f in enumerate(frames) if f['ph'] == 1]
    stroke_of = []
    cur = -1
    for f in frames:
        if f['ph'] == 1:
            cur += 1
        if f['ph'] in (1, 2, 3):
            stroke_of.append(cur)
        else:
            stroke_of.append(min(cur + 1, len(downs) - 1))
    n = len(downs)
    cols = 8
    rows = (n + cols - 1) // cols
    # Keep the grid to the middle of the screen: the Krita canvas may not
    # reach the screen edges (window chrome, fit-to-view margins).
    gx0, gx1, gy0, gy1 = 0.15, 0.75, 0.22, 0.72
    cw, ch = (gx1 - gx0) / cols, (gy1 - gy0) / max(rows, 1)

    # Per-stroke bounding box (contact frames) for scaling into its cell.
    boxes = {}
    for i, f in enumerate(frames):
        if f['ph'] in (1, 2, 3):
            k = stroke_of[i]
            x0, y0, x1, y1 = boxes.get(k, (f['x'], f['y'], f['x'], f['y']))
            boxes[k] = (min(x0, f['x']), min(y0, f['y']), max(x1, f['x']), max(y1, f['y']))

    def place(f, k):
        if k < 0 or k not in boxes:
            return f['x'], f['y']
        x0, y0, x1, y1 = boxes[k]
        w, h = max(x1 - x0, 1e-4), max(y1 - y0, 1e-4)
        scale = min(0.6 * cw / w, 0.6 * ch / h, 1.0)
        cx, cy = gx0 + (k % cols + 0.5) * cw, gy0 + (k // cols + 0.5) * ch
        mx, my = (x0 + x1) / 2, (y0 + y1) / 2
        x = min(max(cx + (f['x'] - mx) * scale, 0.0), 1.0)
        y = min(max(cy + (f['y'] - my) * scale, 0.0), 1.0)
        return x, y

    placed = []
    for i, f in enumerate(frames):
        g = dict(f)
        g['x'], g['y'] = place(f, stroke_of[i])
        placed.append(g)

    def write(path, keep):
        with open(path, 'w', encoding='utf-8', newline='\n') as out:
            out.write(json.dumps({'penflow_trace': 1, 'tablet': header['tablet'],
                                  'target': header['target'], 'vscreen': header['vscreen']}) + '\n')
            for i, f in enumerate(placed):
                if keep(i):
                    out.write(json.dumps({'t_us': f['t_us'], 'id': PEN, 'hex': encode(f)}) + '\n')

    def synthesized_leave(i):
        f = placed[i]
        if f['ph'] != 4 or i + 1 >= len(placed):
            return False
        g = placed[i + 1]
        return g['ph'] == 1 and g['ts'] - f['ts'] <= GRACE_NS

    write(prefix + '-old-client.jsonl', lambda i: True)
    write(prefix + '-fixed-client.jsonl', lambda i: not synthesized_leave(i))
    dropped = sum(1 for i in range(len(placed)) if synthesized_leave(i))
    print(f'{n} strokes in a {cols}x{rows} grid; fixed client drops {dropped} synthesized LEAVEs')


if __name__ == '__main__':
    main()
