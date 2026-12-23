# Draws the Claude-style spark used for Claude Code activity in the island (assets/claude-spark.png).
# Run: python assets/make_spark.py
import math
from PIL import Image, ImageDraw

S = 128 * 4  # supersample, then shrink for smooth edges
img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
d = ImageDraw.Draw(img)
cx = cy = S / 2
color = (217, 119, 87, 255)  # #D97757
rays = 12
w = S * 0.085  # ray thickness
for k in range(rays):
    a = k * 2 * math.pi / rays - math.pi / 2
    long = 0.44 if k % 2 == 0 else 0.33  # alternating lengths read as a spark, not a sun
    tip = (cx + math.cos(a) * S * long, cy + math.sin(a) * S * long)
    d.line([(cx, cy), tip], fill=color, width=int(w))
    r = w / 2
    d.ellipse([tip[0] - r, tip[1] - r, tip[0] + r, tip[1] + r], fill=color)  # round cap
d.ellipse([cx - S * 0.09, cy - S * 0.09, cx + S * 0.09, cy + S * 0.09], fill=color)
img.resize((128, 128), Image.LANCZOS).save(__file__.replace("make_spark.py", "claude-spark.png"))
print("ok")
