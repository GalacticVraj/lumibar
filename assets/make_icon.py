# Regenerates lumibar.ico + logo-256.png from logo.svg / logo-small.svg (headless Chrome + Pillow).
# Run from a scratch dir: python <repo>/assets/make_icon.py
import struct, io
import sys, subprocess, os
from PIL import Image
CH = r"C:\Program Files\Google\Chrome\Application\chrome.exe"
SIZES = [256, 64, 48, 40, 32, 24, 20, 16]
def render(big, small=None, small_max=24, out=None):
    out = out or os.path.splitext(big)[0]
    x = 0; html = ""; pos = {}
    for z in SIZES:
        src = small if (small and z <= small_max) else big
        html += f'<img src="{os.path.abspath(src)}" style="position:absolute;left:{x}px;top:0;width:{z}px;height:{z}px">'
        pos[z] = x; x += z + 8
    open("_r.html", "w").write(f'<html><body style="margin:0;background:transparent">{html}</body></html>')
    subprocess.run([CH, "--headless", "--disable-gpu", "--hide-scrollbars", "--force-device-scale-factor=1",
        "--default-background-color=00000000", f"--window-size={x},256", "--screenshot=" + os.path.abspath("_r.png"),
        "file:///" + os.path.abspath("_r.html").replace("\\", "/")], capture_output=True)
    im = Image.open("_r.png").convert("RGBA")
    for z in SIZES: im.crop((pos[z], 0, pos[z] + z, z)).save(f"{out}-{z}.png")
def sheet(prefix, out):
    # zoomed inspection: each small size scaled x8 nearest, on dark and light
    tiles = [Image.open(f"{prefix}-{z}.png") for z in (16, 20, 24, 32)]
    W = sum(t.width * 6 + 10 for t in tiles); im = Image.new("RGBA", (W, 2 * 32 * 6 + 10), "#1f1f1f")
    im.paste(Image.new("RGBA", (W, 32 * 6 + 5), "#f3f3f3"), (0, 32 * 6 + 5))
    x = 0
    for t in tiles:
        b = t.resize((t.width * 6, t.height * 6), Image.NEAREST)
        im.alpha_composite(b, (x, 0)); im.alpha_composite(b, (x, 32 * 6 + 10)); x += b.width + 10
    im.save(out)

def dib(im):
    w, h = im.size; px = im.tobytes("raw", "BGRA")
    rows = [px[y*w*4:(y+1)*w*4] for y in range(h)][::-1]
    mask_stride = ((w + 31) // 32) * 4
    return struct.pack("<IiiHHIIiiII", 40, w, h*2, 1, 32, 0, 0, 0, 0, 0, 0) + b"".join(rows) + b"\0" * mask_stride * h
def write(prefix, out, sizes=(256, 64, 48, 40, 32, 24, 20, 16)):
    blobs = []
    for z in sizes:
        im = Image.open(f"{prefix}-{z}.png").convert("RGBA")
        if z >= 256:
            b = io.BytesIO(); im.save(b, "PNG", optimize=True); blobs.append((z, b.getvalue()))
        else:
            blobs.append((z, dib(im)))
    hdr = struct.pack("<HHH", 0, 1, len(blobs)); off = 6 + 16 * len(blobs); ents = b""
    for z, d in blobs:
        ents += struct.pack("<BBBBHHII", z % 256, z % 256, 0, 0, 1, 32, len(d), off); off += len(d)
    open(out, "wb").write(hdr + ents + b"".join(d for _, d in blobs))

def mark(svg, out, w=480, h=280):
    # The tile-less mark for in-app headers (Settings sidebar), transparent, 2x of its 240x140 viewBox.
    open("_m.html", "w").write(f'<html><body style="margin:0;background:transparent"><img src="{os.path.abspath(svg)}" style="width:{w}px;height:{h}px"></body></html>')
    subprocess.run([CH, "--headless", "--disable-gpu", "--hide-scrollbars", "--force-device-scale-factor=1",
        "--default-background-color=00000000", f"--window-size={w},{h}", "--screenshot=" + os.path.abspath(out),
        "file:///" + os.path.abspath("_m.html").replace("\\", "/")], capture_output=True)

if __name__ == "__main__":
    here = os.path.dirname(os.path.abspath(__file__))
    mark(os.path.join(here, "mark.svg"), os.path.join(here, "mark.png"))
    render(os.path.join(here, "logo.svg"), os.path.join(here, "logo-small.svg"), out="logo")
    write("logo", os.path.join(here, "lumibar.ico"))
    Image.open("logo-256.png").save(os.path.join(here, "logo-256.png"))
