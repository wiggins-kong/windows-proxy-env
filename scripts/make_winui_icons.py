"""生成 WinUI 版（v2）ProxyEnv 应用与托盘图标。

设计来源：最终选定预览「ProxyEnv 双通道 Logo 精修预览」（用户已选定双通道方向）。
严格复现该预览中的 SVG 路径、青蓝渐变、180° 旋转排布、停用灰色与 s <= 24 加宽间隙规则：
- 透明底，无圆角底板，无中心圆点；两条折线分别代表 HTTP(S) 与 SOCKS。
- 小于等于 24px 使用加宽间隙几何，16 / 20px 下两条线路保持清晰分离。
- 启用：青蓝两条渐变折线；停用：#aaaaaa 与 #797979 两档灰色。

输出（相对仓库根目录）：
- src/ProxyEnv.App/Assets/ProxyEnv.ico        EXE / 窗口多尺寸图标
- src/ProxyEnv.App/Assets/ProxyEnv.TrayOn.ico  托盘启用多尺寸图标
- src/ProxyEnv.App/Assets/ProxyEnv.TrayOff.ico 托盘停用多尺寸图标
- src/ProxyEnv.App/Assets/ProxyEnv.png         128x128 透明 PNG（加宽间隙几何，供标题栏缩放至 16–20px）

不改动旧版 Tauri 图标与脚本。依赖 Pillow、numpy；运行本脚本后会自动执行像素与 ICO 校验。
"""
import hashlib
import io
import re
import struct
import sys
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "src" / "ProxyEnv.App" / "Assets"

# 与参考预览逐字符一致的两条路径（viewBox 0 0 128 128）
PATH_SMALL = "M4 69Q4 56 17 56H26Q31 56 34 51L51 22Q57 11 70 11H112V23Q112 36 99 36H79Q74 36 71 41L54 70Q48 81 35 81H4Z"
PATH_LARGE = "M6 69Q6 55 20 55H29Q34 55 37 50L53 23Q59 12 72 12H113V23Q113 37 99 37H81Q76 37 73 42L57 69Q51 80 38 80H6Z"
SMALL_MAX_SIZE = 24  # 参考预览规则：s <= 24 使用加宽间隙几何

# 与参考预览一致的 objectBoundingBox 渐变向量 (x1, y1, x2, y2) 与色标
CYAN_VEC = (0.0, 0.3, 0.65, 1.0)
CYAN_STOPS = ((0x10, 0xD2, 0xD3), (0x00, 0x7E, 0xDF))
BLUE_VEC = (0.9, 0.1, 0.1, 1.0)
BLUE_STOPS = ((0x18, 0x7A, 0xFF), (0x49, 0x35, 0xD9))
OFF_FILLS = ((0xAA, 0xAA, 0xAA), (0x79, 0x79, 0x79))

MAIN_ICO_SIZES = [256, 128, 64, 48, 40, 32, 24, 20, 16]
TRAY_ICO_SIZES = [64, 48, 32, 24, 20, 16]
TITLEBAR_PNG_SIZE = 128


def parse_path(d):
    tokens = re.findall(r"[A-Z]|-?\d+(?:\.\d+)?", d)
    i, cur, start, segs = 0, (0.0, 0.0), None, []
    while i < len(tokens):
        cmd = tokens[i]
        i += 1
        if cmd == "M":
            cur = (float(tokens[i]), float(tokens[i + 1]))
            i += 2
            start = cur
        elif cmd == "H":
            x = float(tokens[i])
            i += 1
            segs.append(("L", cur, (x, cur[1])))
            cur = (x, cur[1])
        elif cmd == "V":
            y = float(tokens[i])
            i += 1
            segs.append(("L", cur, (cur[0], y)))
            cur = (cur[0], y)
        elif cmd == "L":
            p = (float(tokens[i]), float(tokens[i + 1]))
            i += 2
            segs.append(("L", cur, p))
            cur = p
        elif cmd == "Q":
            c = (float(tokens[i]), float(tokens[i + 1]))
            p = (float(tokens[i + 2]), float(tokens[i + 3]))
            i += 4
            segs.append(("Q", cur, c, p))
            cur = p
        elif cmd == "Z":
            segs.append(("L", cur, start))
            cur = start
        else:
            raise ValueError(f"Unsupported SVG command: {cmd}")
    return segs


def exact_bbox(segs):
    """SVG objectBoundingBox 使用曲线几何的精确外接框（含二次贝塞尔内部极值点）。"""
    xs, ys = [], []
    for s in segs:
        pts = [s[1], s[-1]]
        if s[0] == "Q":
            p0, c, p1 = s[1], s[2], s[3]
            for k in (0, 1):
                den = p0[k] - 2 * c[k] + p1[k]
                if den:
                    t = (p0[k] - c[k]) / den
                    if 0.0 < t < 1.0:
                        bx = (1 - t) ** 2 * p0[0] + 2 * (1 - t) * t * c[0] + t * t * p1[0]
                        by = (1 - t) ** 2 * p0[1] + 2 * (1 - t) * t * c[1] + t * t * p1[1]
                        pts.append((bx, by))
        for x, y in pts:
            xs.append(x)
            ys.append(y)
    return min(xs), min(ys), max(xs) - min(xs), max(ys) - min(ys)


def poly_points(segs, steps=256):
    pts = [segs[0][1]]
    for s in segs:
        if s[0] == "L":
            pts.append(s[2])
        else:
            p0, c, p1 = s[1], s[2], s[3]
            for j in range(1, steps + 1):
                t = j / steps
                pts.append((
                    (1 - t) ** 2 * p0[0] + 2 * (1 - t) * t * c[0] + t * t * p1[0],
                    (1 - t) ** 2 * p0[1] + 2 * (1 - t) * t * c[1] + t * t * p1[1],
                ))
    return pts


def band_layer(segs, S, bbox, vec, stops, flat=None):
    """在 S×S 超采样画布上返回 (rgb, alpha 0..1)；flat 非空时使用纯色填充。"""
    bx, by, bw, bh = bbox
    if flat is not None:
        rgb = np.empty((S, S, 3), dtype=np.float64)
        rgb[:] = flat
    else:
        coords = (np.arange(S, dtype=np.float64) + 0.5) * (128.0 / S)
        u = (coords[None, :] - bx) / bw
        v = (coords[:, None] - by) / bh
        x1, y1, x2, y2 = vec
        dx, dy = x2 - x1, y2 - y1
        t = np.clip(((u - x1) * dx + (v - y1) * dy) / (dx * dx + dy * dy), 0.0, 1.0)
        c0 = np.array(stops[0], dtype=np.float64)
        c1 = np.array(stops[1], dtype=np.float64)
        rgb = c0[None, None, :] + t[:, :, None] * (c1 - c0)[None, None, :]

    mask_im = Image.new("L", (S, S), 0)
    # PIL 多边形按整数格点判定包含关系，减 0.5 对齐到子像素中心
    scaled = [(x / 128.0 * S - 0.5, y / 128.0 * S - 0.5) for x, y in poly_points(segs)]
    ImageDraw.Draw(mask_im).polygon(scaled, fill=255)
    alpha = np.asarray(mask_im, dtype=np.float64) / 255.0
    return rgb, alpha


def render(size, off=False, widened=None):
    if widened is None:
        widened = size <= SMALL_MAX_SIZE
    segs = parse_path(PATH_SMALL if widened else PATH_LARGE)
    bbox = exact_bbox(segs)
    ss = 16 if size <= 32 else (8 if size <= 64 else 4)
    S = size * ss

    rgb1, a1 = band_layer(segs, S, bbox, CYAN_VEC, CYAN_STOPS, OFF_FILLS[0] if off else None)
    # 第二条折线 = 第一条几何与填充整体绕 (64,64) 旋转 180°，等价于画布翻转，无插值损失
    rgb2, a2 = band_layer(segs, S, bbox, BLUE_VEC, BLUE_STOPS, OFF_FILLS[1] if off else None)
    rgb2, a2 = rgb2[::-1, ::-1, :], a2[::-1, ::-1]

    # Porter-Duff source-over（预乘 alpha 空间），再按超采样子块做盒式平均，最后反预乘
    out_a = a1 + a2 * (1.0 - a1)
    out_p = rgb1 * a1[:, :, None] + (rgb2 * a2[:, :, None]) * (1.0 - a1[:, :, None])
    a_dn = out_a.reshape(size, ss, size, ss).mean(axis=(1, 3))
    p_dn = out_p.reshape(size, ss, size, ss, 3).mean(axis=(1, 3))

    out_rgb = np.zeros((size, size, 3), dtype=np.uint8)
    nz = a_dn > 1e-6
    out_rgb[nz] = np.round(np.clip(p_dn[nz] / a_dn[nz, None], 0, 255)).astype(np.uint8)
    out_a8 = np.round(np.clip(a_dn * 255.0, 0, 255)).astype(np.uint8)
    return Image.fromarray(np.dstack([out_rgb, out_a8]), "RGBA")


def png_bytes(im):
    buf = io.BytesIO()
    im.save(buf, format="PNG", optimize=False)
    return buf.getvalue()


def write_ico(path, sizes, off=False):
    # 目录项按从大至小排列，Windows 按尺寸精确挑层，避免朴素读取者拿到 16px 首项
    payloads = [(s, png_bytes(render(s, off=off))) for s in sizes]
    header = struct.pack("<HHH", 0, 1, len(payloads))
    offset = 6 + 16 * len(payloads)
    directory = bytearray()
    for s, data in payloads:
        directory += struct.pack("<BBBBHHII", s if s < 256 else 0, s if s < 256 else 0, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
    path.write_bytes(header + bytes(directory) + b"".join(data for _, data in payloads))


def read_ico_entries(path):
    raw = path.read_bytes()
    reserved, kind, count = struct.unpack_from("<HHH", raw, 0)
    assert (reserved, kind) == (0, 1), f"{path.name}: bad ICO header"
    assert len(raw) >= 6 + 16 * count, f"{path.name}: truncated directory"
    entries = []
    for i in range(count):
        bw, bh, _, _, planes, bpp, length, offset = struct.unpack_from("<BBBBHHII", raw, 6 + 16 * i)
        w, h = (bw or 256), (bh or 256)
        assert planes == 1 and bpp == 32, f"{path.name}: unexpected planes/bpp"
        assert 0 <= offset and offset + length <= len(raw), f"{path.name}: entry out of bounds"
        png = raw[offset:offset + length]
        assert png[:8] == b"\x89PNG\r\n\x1a\n", f"{path.name}: frame is not PNG"
        im = Image.open(io.BytesIO(png))
        im.load()
        assert im.size == (w, h) and im.mode == "RGBA", f"{path.name}: frame size/mode mismatch"
        entries.append((w, h, im, png))
    return entries


def components(mask):
    h, w = mask.shape
    seen = np.zeros((h, w), dtype=bool)
    result = []
    for y in range(h):
        for x in range(w):
            if not mask[y, x] or seen[y, x]:
                continue
            stack, comp = [(x, y)], []
            seen[y, x] = True
            while stack:
                cx, cy = stack.pop()
                comp.append((cx, cy))
                for dx, dy in ((1, 0), (-1, 0), (0, 1), (0, -1)):
                    nx, ny = cx + dx, cy + dy
                    if 0 <= nx < w and 0 <= ny < h and mask[ny, nx] and not seen[ny, nx]:
                        seen[ny, nx] = True
                        stack.append((nx, ny))
            result.append(comp)
    return result


def verify_frame(im, off):
    a = np.asarray(im, dtype=np.int32)
    h, w, _ = a.shape
    assert (a[0, 0, 3] == 0 and a[0, w - 1, 3] == 0 and a[h - 1, 0, 3] == 0 and a[h - 1, w - 1, 3] == 0), "corners not transparent"
    assert (a[:, :, 3] == 0).mean() > 0.20, "background is not substantially transparent"

    for threshold in (64, 128):
        comps = components(a[:, :, 3] >= threshold)
        assert len(comps) == 2, f"expected 2 separated ribbons at alpha>={threshold}, got {len(comps)}"
        sizes = sorted(len(c) for c in comps)
        assert sizes[0] >= 30 and sizes[1] / sizes[0] < 1.4, f"unbalanced ribbon components: {sizes}"

    if off:
        opaque = a[a[:, :, 3] > 0]
        assert (opaque[:, :3].max(axis=1) - opaque[:, :3].min(axis=1) <= 1).all(), "off icon is not neutral gray"
        comps = sorted(components(a[:, :, 3] >= 128), key=lambda c: -len(c))
        means = []
        for comp in comps:
            vals = [a[y, x, 0] for x, y in comp]
            means.append(float(np.mean(vals)))
        assert abs(means[0] - means[1]) >= 35, f"off gray tones too close: {means}"
        return f"gray means {means[0]:.1f}/{means[1]:.1f}"

    comps = components(a[:, :, 3] >= 128)
    # 青色带 G 明显高于蓝色带
    greens = [float(np.mean([a[y, x, 1] for x, y in c])) for c in comps]
    reds = [float(np.mean([a[y, x, 0] for x, y in c])) for c in comps]
    assert abs(greens[0] - greens[1]) >= 30, f"cyan/blue ribbons not distinct: G={greens}"
    assert max(reds) < 90, f"unexpected red cast: {reds}"
    return f"G means {greens[0]:.1f}/{greens[1]:.1f}"


def verify_win32_load(path, sizes):
    """用 Windows 原生 LoadImageW 实际加载各尺寸 HICON，并核对位图尺寸确为所请求尺寸。"""
    if sys.platform != "win32":
        return
    import ctypes
    from ctypes import wintypes

    user32 = ctypes.windll.user32
    gdi32 = ctypes.windll.gdi32

    class BITMAP(ctypes.Structure):
        _fields_ = [
            ("bmType", wintypes.LONG), ("bmWidth", wintypes.LONG), ("bmHeight", wintypes.LONG),
            ("bmWidthBytes", wintypes.LONG), ("bmPlanes", wintypes.WORD), ("bmBitsPixel", wintypes.WORD),
            ("bmBits", wintypes.LPVOID),
        ]

    class ICONINFO(ctypes.Structure):
        _fields_ = [
            ("fIcon", wintypes.BOOL), ("xHotspot", wintypes.DWORD), ("yHotspot", wintypes.DWORD),
            ("hbmMask", wintypes.HANDLE), ("hbmColor", wintypes.HANDLE),
        ]

    user32.LoadImageW.argtypes = [wintypes.HINSTANCE, wintypes.LPCWSTR, wintypes.UINT, ctypes.c_int, ctypes.c_int, wintypes.UINT]
    user32.LoadImageW.restype = wintypes.HANDLE
    user32.GetIconInfo.argtypes = [wintypes.HANDLE, ctypes.POINTER(ICONINFO)]
    user32.GetIconInfo.restype = wintypes.BOOL
    user32.DestroyIcon.argtypes = [wintypes.HANDLE]
    gdi32.GetObjectW.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p]
    gdi32.DeleteObject.argtypes = [wintypes.HANDLE]

    IMAGE_ICON, LR_LOADFROMFILE = 1, 0x00000010
    for s in sizes:
        hicon = user32.LoadImageW(None, str(path), IMAGE_ICON, s, s, LR_LOADFROMFILE)
        assert hicon, f"LoadImageW failed for {path.name} {s}x{s}"
        try:
            info = ICONINFO()
            assert user32.GetIconInfo(hicon, ctypes.byref(info)), "GetIconInfo failed"
            try:
                bm = BITMAP()
                bmp_h = info.hbmColor or info.hbmMask
                assert gdi32.GetObjectW(bmp_h, ctypes.sizeof(BITMAP), ctypes.byref(bm)), "GetObjectW failed"
                assert (bm.bmWidth, bm.bmHeight) == (s, s), f"{path.name}: LoadImageW({s}) got bitmap {bm.bmWidth}x{bm.bmHeight}"
            finally:
                if info.hbmColor:
                    gdi32.DeleteObject(info.hbmColor)
                if info.hbmMask:
                    gdi32.DeleteObject(info.hbmMask)
        finally:
            user32.DestroyIcon(hicon)


def main():
    ASSETS.mkdir(parents=True, exist_ok=True)
    main_ico = ASSETS / "ProxyEnv.ico"
    tray_on_ico = ASSETS / "ProxyEnv.TrayOn.ico"
    tray_off_ico = ASSETS / "ProxyEnv.TrayOff.ico"
    title_png = ASSETS / "ProxyEnv.png"

    write_ico(main_ico, MAIN_ICO_SIZES, off=False)
    write_ico(tray_on_ico, TRAY_ICO_SIZES, off=False)
    write_ico(tray_off_ico, TRAY_ICO_SIZES, off=True)

    # 标题栏 PNG 使用加宽间隙几何，缩放到 16/20px 仍保持双通道间距比例
    render(TITLEBAR_PNG_SIZE, off=False, widened=True).save(title_png, format="PNG", optimize=False)

    expected = {
        main_ico: MAIN_ICO_SIZES,
        tray_on_ico: TRAY_ICO_SIZES,
        tray_off_ico: TRAY_ICO_SIZES,
    }
    for path, sizes in expected.items():
        entries = read_ico_entries(path)
        assert [w for w, _, _, _ in entries] == sizes and all(w == h for w, h, _, _ in entries), f"{path.name}: size list mismatch"
        off = path == tray_off_ico
        for w, _, im, _ in entries:
            if w in (16, 20):
                info = verify_frame(im, off)
                print(f"PASS {path.name} {w}x{w} (from ICO): 2 separated ribbons, transparent bg; {info}")
        verify_win32_load(path, sorted(set(sizes)))
        print(f"PASS {path.name} Win32 LoadImageW exact sizes: {sorted(set(sizes))}")

    png_im = Image.open(title_png)
    png_im.load()
    assert png_im.size == (TITLEBAR_PNG_SIZE, TITLEBAR_PNG_SIZE) and png_im.mode == "RGBA"
    for s in (16, 20):
        small = png_im.resize((s, s), Image.Resampling.LANCZOS)
        verify_frame(small, off=False)
        print(f"PASS {title_png.name} -> {s}x{s} (Lanczos): 2 separated ribbons, transparent corners")

    for path in (main_ico, tray_on_ico, tray_off_ico, title_png):
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        print(f"OUT {path.relative_to(ROOT)}  {path.stat().st_size} bytes  sha256={digest}")


if __name__ == "__main__":
    main()
