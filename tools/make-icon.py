"""把原始图标（带白色外边距）整理成标准应用图标。

用法：
    python tools/make-icon.py
    npx --prefix ui tauri icon ui/app-icon.png   # 再生成各平台图标

输入 doc/icon-original.png，输出 ui/app-icon.png（1024x1024 RGBA）。
"""

from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parent.parent
SRC = ROOT / "doc" / "icon-original.png"
DST = ROOT / "ui" / "app-icon.png"

SIZE = 1024          # 输出尺寸
SCALE = 1.13         # 箭头放大倍数（原图留白偏多，略收一点）
RADIUS_RATIO = 0.20  # 圆角半径占边长比例
WHITE_MIN = 243      # 判定白底的通道下限
WHITE_SPREAD = 10    # 判定白底的通道最大差值


def outside_white_mask(rgb: np.ndarray) -> np.ndarray:
    """标出与画布四边连通的白底，内部白色高光不算。"""
    h, w, _ = rgb.shape
    mn = rgb.min(axis=2)
    mx = rgb.max(axis=2)
    near_white = (mn >= WHITE_MIN) & (mx - mn <= WHITE_SPREAD)

    filled = np.zeros((h, w), bool)
    stack = [(y, x) for y in (0, h - 1) for x in range(w) if near_white[y, x]]
    stack += [(y, x) for x in (0, w - 1) for y in range(h) if near_white[y, x]]
    for y, x in stack:
        filled[y, x] = True
    while stack:
        y, x = stack.pop()
        for ny, nx in ((y + 1, x), (y - 1, x), (y, x + 1), (y, x - 1)):
            if 0 <= ny < h and 0 <= nx < w and near_white[ny, nx] and not filled[ny, nx]:
                filled[ny, nx] = True
                stack.append((ny, nx))
    return filled


def main() -> None:
    src = Image.open(SRC).convert("RGB")
    w, h = src.size
    rgb = np.asarray(src).astype(np.int16)

    # 1. 去掉外部白底，箭头放大并以箭头中心对齐画布中心
    outside = outside_white_mask(rgb)
    blue = (rgb[:, :, 2] - rgb[:, :, 0]) > 35
    ys, xs = np.where(blue)
    cx = (xs.min() + xs.max()) / 2
    cy = (ys.min() + ys.max()) / 2

    yy, xx = np.mgrid[0:h, 0:w]
    sx = np.clip(np.round(cx + (xx - w / 2) / SCALE).astype(int), 0, w - 1)
    sy = np.clip(np.round(cy + (yy - h / 2) / SCALE).astype(int), 0, h - 1)

    plate_bg = rgb[int(h * 0.30), int(w * 0.06)]
    canvas = rgb[sy, sx].copy()
    canvas[outside[sy, sx]] = plate_bg

    plate = Image.fromarray(canvas.astype(np.uint8), "RGB").resize((SIZE, SIZE), Image.LANCZOS)

    # 2. 用规整的圆角矩形做遮罩，替代原图不规则的白色外框
    ss = 8  # 超采样倍数，保证圆角边缘平滑
    big = Image.new("L", (SIZE * ss, SIZE * ss), 0)
    ImageDraw.Draw(big).rounded_rectangle(
        [0, 0, SIZE * ss - 1, SIZE * ss - 1],
        radius=int(round(RADIUS_RATIO * SIZE * ss)),
        fill=255,
    )
    mask = big.resize((SIZE, SIZE), Image.LANCZOS)

    icon = plate.convert("RGBA")
    icon.putalpha(mask)
    DST.parent.mkdir(parents=True, exist_ok=True)
    icon.save(DST)
    print(f"已生成 {DST.relative_to(ROOT)} ({SIZE}x{SIZE})")


if __name__ == "__main__":
    main()
