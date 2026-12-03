from PIL import Image, ImageDraw
import os

S = 256
img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
d = ImageDraw.Draw(img)

# 圆角方形底：青柠竖向渐变
r = 58
mask = Image.new("L", (S, S), 0)
md = ImageDraw.Draw(mask)
md.rounded_rectangle([0, 0, S - 1, S - 1], radius=r, fill=255)

top = (232, 255, 43)     # 亮青柠
bot = (196, 232, 0)      # 深青柠
grad = Image.new("RGBA", (S, S))
gp = grad.load()
for y in range(S):
    t = y / (S - 1)
    c = tuple(int(top[i] * (1 - t) + bot[i] * t) for i in range(3)) + (255,)
    for x in range(S):
        gp[x, y] = c
img = Image.composite(grad, Image.new("RGBA", (S, S), (0, 0, 0, 0)), mask)
d = ImageDraw.Draw(img)

# 墨黑 Z（上横 + 斜杠平行四边形 + 下横，硬朗几何）
ink = (10, 11, 8, 255)
d.rectangle([70, 64, 186, 94], fill=ink)      # 上横
d.rectangle([70, 162, 186, 192], fill=ink)    # 下横
d.polygon([(186, 64), (186, 94), (70, 192), (70, 162)], fill=ink)  # 斜杠

# 轻微高光边
hl = Image.new("RGBA", (S, S), (0, 0, 0, 0))
hd = ImageDraw.Draw(hl)
hd.rounded_rectangle([1, 1, S - 2, S - 2], radius=r - 1, outline=(255, 255, 255, 120), width=2)
img = Image.alpha_composite(img, hl)

out_dir = os.path.dirname(os.path.abspath(__file__))
img.save(os.path.join(out_dir, "app.png"))
img.save(os.path.join(out_dir, "app.ico"),
         sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)])
print("OK", os.path.join(out_dir, "app.png"), os.path.join(out_dir, "app.ico"))
