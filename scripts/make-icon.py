#!/usr/bin/env python3
"""Draw the Reachly application icon.

Run with any Python 3.10+ that has Pillow installed::

    python scripts/make-icon.py

The script rewrites ``crates/reachly-client/assets/reachly.ico``: a deep teal
rounded square carrying a white mark of two screens joined by a short link.
Every size in :data:`SIZES` is drawn on its own (4x supersampled, then
downsampled with Lanczos) instead of scaling a single bitmap, so the 16 px
entry keeps two clearly separated frames. The generated ``.ico`` is committed;
re-run this script after changing the design.
"""

from __future__ import annotations

from pathlib import Path

from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parent.parent
ICON = ROOT / "crates" / "reachly-client" / "assets" / "reachly.ico"

SIZES = (16, 24, 32, 48, 64, 128, 256)
SUPERSAMPLE = 4

TEAL = (0x0F, 0x6B, 0x5F, 255)
WHITE = (0xFF, 0xFF, 0xFF, 255)

# Geometry is normalized to the icon edge (0..1) so one function draws every
# size. The 16 px entry gets a ~1 px stroke and ~2 px of teal between the
# frames, which is what keeps the two rectangles readable at that size. There is
# deliberately no monitor stand: two outlines plus the link is the whole mark,
# and a foot would only add noise at 16 px.
BACK_RADIUS = 0.22
FRAME_RADIUS = 0.045
FRAME_STROKE = 0.062
LEFT_FRAME = (0.145, 0.27, 0.435, 0.665)
RIGHT_FRAME = (0.565, 0.27, 0.855, 0.665)
# The link overlaps both frame borders so there is no seam, and only ~2 px of
# teal stays visible on either side of it at 16 px.
LINK = (0.40, 0.60)


def draw_icon(size: int) -> Image.Image:
    """Return the icon at ``size`` pixels, drawn supersampled and downsampled."""
    edge = size * SUPERSAMPLE
    image = Image.new("RGBA", (edge, edge), (0, 0, 0, 0))
    draw = ImageDraw.Draw(image)

    def at(value: float) -> float:
        return value * edge

    draw.rounded_rectangle(
        (0, 0, edge - 1, edge - 1), radius=at(BACK_RADIUS), fill=TEAL
    )

    # A pixel width (clamped to at least one supersampled pixel) keeps the
    # frames from vanishing at 16 px; 0.062 of the edge is a 1 px stroke there.
    stroke = max(1, round(at(FRAME_STROKE)))
    for frame in (LEFT_FRAME, RIGHT_FRAME):
        draw.rounded_rectangle(
            (at(frame[0]), at(frame[1]), at(frame[2]), at(frame[3])),
            radius=max(1, round(at(FRAME_RADIUS))),
            outline=WHITE,
            width=stroke,
        )

    ref = LEFT_FRAME
    half = stroke / 2
    draw.rectangle(
        (
            at(LINK[0]),
            at((ref[1] + ref[3]) / 2) - half,
            at(LINK[1]),
            at((ref[1] + ref[3]) / 2) + half,
        ),
        fill=WHITE,
    )

    return image.resize((size, size), Image.Resampling.LANCZOS)


def main() -> None:
    frames = {size: draw_icon(size) for size in SIZES}
    ICON.parent.mkdir(parents=True, exist_ok=True)
    # Pillow reuses these exact frames (append_images) instead of resampling the
    # 256 px one; `bitmap_format="bmp"` stores 32bpp DIB entries, the form every
    # Windows shell version accepts.
    frames[256].save(
        ICON,
        format="ICO",
        sizes=[(size, size) for size in SIZES],
        append_images=[frames[size] for size in SIZES if size != 256],
        bitmap_format="bmp",
    )
    print(f"wrote {ICON.relative_to(ROOT)} ({ICON.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
