# /// script
# dependencies = ["pillow", "resvg-py"]
# ///
"""Makes icon.ico from icon.svg: uv run assets/make_icon.py"""

import io
from pathlib import Path

import resvg_py
from PIL import Image

HERE = Path(__file__).parent
SIZES = [16, 20, 24, 32, 40, 48, 64, 256]

svg = (HERE / "icon.svg").read_text("utf-8")
# Each size is drawn from the SVG, which is sharper than shrinking the biggest.
images = [Image.open(io.BytesIO(bytes(resvg_py.svg_to_bytes(svg, width=size, height=size)))) for size in SIZES]
images[-1].save(HERE / "icon.ico", sizes=[(size, size) for size in SIZES], append_images=images[:-1])
