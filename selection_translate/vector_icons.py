"""Antialiased Tk icons rendered from paths at their displayed pixel size."""

import math
import struct
import tkinter as tk
import zlib
from pathlib import Path


_VIEWBOX = 24
_SAMPLES = 4
_ICON_SIZES = (16, 20, 24, 32, 40, 48, 64, 128, 256)


def _path(start, *segments):
    """Expand line and cubic Bézier segments into a polyline."""
    points = [start]
    for segment in segments:
        if len(segment) == 2:
            points.append(segment)
            continue
        x0, y0 = points[-1]
        x1, y1, x2, y2, x3, y3 = segment
        for step in range(1, 13):
            t = step / 12
            u = 1 - t
            points.append((
                u**3 * x0 + 3 * u**2 * t * x1 + 3 * u * t**2 * x2 + t**3 * x3,
                u**3 * y0 + 3 * u**2 * t * y1 + 3 * u * t**2 * y2 + t**3 * y3,
            ))
    return points


def _arc(x, y, radius, start, stop, steps=24):
    return [
        (x + radius * math.cos(angle), y + radius * math.sin(angle))
        for index in range(steps + 1)
        for angle in (math.radians(start + (stop - start) * index / steps),)
    ]


def _rounded_rect(left, top, right, bottom, radius):
    return (
        _arc(right - radius, top + radius, radius, -90, 0, 12)
        + _arc(right - radius, bottom - radius, radius, 0, 90, 12)
        + _arc(left + radius, bottom - radius, radius, 90, 180, 12)
        + _arc(left + radius, top + radius, radius, 180, 270, 12)
    )


_GEAR = _path(
    (10.5, 2.8), (13.5, 2.8), (14.1, 5.2), (15.8, 6.1), (18.2, 5.4),
    (20.3, 7.5), (19.5, 9.8), (20.1, 11.5), (22.1, 12.7), (21.4, 15.6),
    (18.9, 15.7), (17.6, 17), (17.4, 19.6), (14.7, 20.7), (13, 19),
    (11, 19), (9.3, 20.7), (6.6, 19.6), (6.4, 17), (5.1, 15.7),
    (2.6, 15.6), (1.9, 12.7), (3.9, 11.5), (4.5, 9.8), (3.7, 7.5),
    (5.8, 5.4), (8.2, 6.1), (9.9, 5.2), (10.5, 2.8),
)
_COPY_FRONT = _rounded_rect(3.5, 7.5, 15.5, 21.5, 1.75)
_STROKES = {
    "history": (
        _arc(12, 12, 8.5, 205, 535),
        ((2.5, 4), (2.5, 9), (7.5, 9)), ((12, 7), (12, 12), (16, 14)),
    ),
    "gear": (_GEAR, _arc(12, 12.3, 3.2, 0, 360)),
    "copy": (
        _COPY_FRONT + _COPY_FRONT[:1],
        _path((8.5, 4.3), (8.5, 3.1, 9.2, 2.5, 10.3, 2.5), (18.8, 2.5),
              (19.8, 2.5, 20.5, 3.2, 20.5, 4.3), (20.5, 15.2),
              (20.5, 16.3, 19.7, 17, 18.7, 17)),
    ),
    "chevron": (((5.5, 9), (12, 15.5), (18.5, 9)),),
    "reload": (_arc(12, 12, 8, 35, 319), ((18, 4), (18, 9.2), (12.8, 9.2))),
    "screenshot": (
        _path((3, 8), (3, 5.5), (3, 4, 4, 3, 5.5, 3), (8, 3)),
        _path((16, 3), (18.5, 3), (20, 3, 21, 4, 21, 5.5), (21, 8)),
        _path((21, 16), (21, 18.5), (21, 20, 20, 21, 18.5, 21), (16, 21)),
        _path((8, 21), (5.5, 21), (4, 21, 3, 20, 3, 18.5), (3, 16)),
    ),
    "close": (((6, 6), (18, 18)), ((18, 6), (6, 18))),
    "back": (((10.5, 5), (3.5, 12), (10.5, 19)), ((3.5, 12), (20.5, 12))),
    "model": (
        ((12, 2.5), (21, 7.5), (21, 16.5), (12, 21.5), (3, 16.5), (3, 7.5), (12, 2.5)),
        ((3, 7.5), (12, 12.5), (21, 7.5)), ((12, 12.5), (12, 21.5)),
    ),
    "type": (
        ((3, 19), (9, 5), (15, 19)), ((5.3, 14), (12.7, 14)),
        ((16, 13), (21, 13), (21, 19), (16, 19), (16, 16), (21, 16)),
    ),
    "keyboard": (
        ((3, 6), (21, 6), (21, 18), (3, 18), (3, 6)),
        ((6.5, 10), (8, 10)), ((11.2, 10), (12.8, 10)), ((16, 10), (17.5, 10)),
        ((7.5, 14), (16.5, 14)),
    ),
    "info": (_arc(12, 12, 9, 0, 360), ((12, 11), (12, 16.5)), ((12, 7.5), (12, 7.7))),
    "exit": (
        ((13, 4), (4, 4), (4, 20), (13, 20)),
        ((9, 12), (21, 12)), ((17, 8), (21, 12), (17, 16)),
    ),
    "pin": (
        ((9, 3), (15, 3), (14.4, 8.7), (18, 13.7), (18, 15), (6, 15), (6, 13.7), (9.6, 8.7), (9, 3)),
        ((12, 15), (12, 21)),
    ),
}

_BRAND_BLUE = "#2157CF"
_BRAND_WHITE = "#F7FAFF"
_TILE = _rounded_rect(0.5, 0.5, 23.5, 23.5, 5.45)
_FEATHER = _path(
    (20.85, 3.45), (20.6, 7.5, 19.25, 11.58, 15.58, 12.82),
    (16.38, 12.92, 17.46, 12.77, 18.53, 12.32),
    (17.37, 15.87, 14.57, 17.63, 10.86, 17.88),
    (8.71, 18.02, 6.67, 19.27, 5.17, 21.05),
    (4.74, 21.56, 4.03, 21.62, 3.54, 21.23), (3.07, 20.86, 3.02, 20.2, 3.4, 19.71),
    (5.73, 16.78), (4.92, 13.48, 6.1, 9.86, 9.55, 7.7),
    (13.05, 5.49, 17.47, 4.83, 20.85, 3.45),
)
_SHAFT = _path(
    (4.96, 19.4), (7.7, 14.29, 11.99, 10.19, 17.32, 7.59),
    (13.92, 10.33, 10.5, 13.97, 7.11, 17.83),
    (6.32, 18.2, 5.6, 18.79, 4.96, 19.4),
)
_DOT = _arc(12, 12, 9, 0, 360)


def _stroke_polygons(paths, radius):
    for path in paths:
        for x, y in path:
            yield _arc(x, y, radius, 0, 360, 12)
        for (x1, y1), (x2, y2) in zip(path, path[1:]):
            distance = math.hypot(x2 - x1, y2 - y1)
            if distance:
                dx, dy = (y2 - y1) * radius / distance, (x1 - x2) * radius / distance
                yield (
                    (x1 + dx, y1 + dy), (x2 + dx, y2 + dy),
                    (x2 - dx, y2 - dy), (x1 - dx, y1 - dy),
                )


class _Raster:
    def __init__(self, size, canvas_size):
        self.width, self.height = canvas_size
        self.scale = size * _SAMPLES / _VIEWBOX
        self.left = (self.width - size) * _SAMPLES / 2
        self.top = (self.height - size) * _SAMPLES / 2
        self.sample_width = self.width * _SAMPLES
        self.sample_height = self.height * _SAMPLES
        self.pixels = bytearray(self.width * self.height * 4)

    def _fill(self, mask, polygon):
        points = [(self.left + x * self.scale, self.top + y * self.scale) for x, y in polygon]
        edges = tuple(zip(points, points[1:] + points[:1]))
        top = max(0, math.ceil(min(y for _, y in points) - 0.5))
        bottom = min(self.sample_height, math.ceil(max(y for _, y in points) - 0.5))
        for row in range(top, bottom):
            y = row + 0.5
            crossings = sorted(
                x1 + (y - y1) * (x2 - x1) / (y2 - y1)
                for (x1, y1), (x2, y2) in edges
                if y1 <= y < y2 or y2 <= y < y1
            )
            offset = row * self.sample_width
            for a, b in zip(crossings[::2], crossings[1::2]):
                start = max(0, math.ceil(a - 0.5))
                end = min(self.sample_width, math.ceil(b - 0.5))
                if start < end:
                    mask[offset + start:offset + end] = b"\x01" * (end - start)

    def paint(self, polygons, color):
        mask = bytearray(self.sample_width * self.sample_height)
        for polygon in polygons:
            self._fill(mask, polygon)
        channels = bytes.fromhex(color[1:])
        area = _SAMPLES**2
        for y in range(self.height):
            row_start = y * _SAMPLES * self.sample_width
            sample_rows = [
                mask[row:row + self.sample_width]
                for row in range(row_start, row_start + _SAMPLES * self.sample_width, self.sample_width)
            ]
            for x in range(self.width):
                left = x * _SAMPLES
                coverage = sum(row.count(1, left, left + _SAMPLES) for row in sample_rows)
                if coverage:
                    offset = (y * self.width + x) * 4
                    alpha = round(255 * coverage / area)
                    retained = self.pixels[offset + 3] * (255 - alpha) / 255
                    for index, channel in enumerate(channels):
                        previous = self.pixels[offset + index]
                        self.pixels[offset + index] = round(
                            (channel * alpha + previous * retained) / (alpha + retained)
                        )
                    self.pixels[offset + 3] = round(alpha + retained)

    def png(self):
        stride = self.width * 4
        rows = b"".join(
            b"\x00" + self.pixels[row:row + stride] for row in range(0, len(self.pixels), stride)
        )

        def chunk(name, data):
            return struct.pack(">I", len(data)) + name + data + struct.pack(">I", zlib.crc32(name + data))

        return (
            b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", self.width, self.height, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(rows))
            + chunk(b"IEND", b"")
        )


def _render(name, size, color, canvas_size):
    raster = _Raster(size, canvas_size)
    if name == "brand":
        raster.paint((_TILE,), _BRAND_BLUE)
        raster.paint((_FEATHER,), _BRAND_WHITE)
        raster.paint((_SHAFT,), _BRAND_BLUE)
    elif name == "dot":
        raster.paint((_DOT,), color)
    else:
        raster.paint(_stroke_polygons(_STROKES[name], 0.9), color)
    return raster.png()


class VectorIcons:
    def __init__(self, master):
        self.master = master
        self._images = {}

    def image(self, name, size, color="#E8EDF6", *, canvas_size=None):
        """Return a Tk image with a glyph centered in the given physical-pixel bounds."""
        size = max(1, int(size))
        if canvas_size is None:
            dimensions = (size, size)
        elif isinstance(canvas_size, int):
            dimensions = (canvas_size, canvas_size)
        else:
            dimensions = tuple(canvas_size)
        key = (name, size, color, dimensions)
        if key not in self._images:
            self._images[key] = tk.PhotoImage(
                master=self.master, data=_render(*key), format="png",
            )
        return self._images[key]


def write_brand_ico(path):
    """Export native Windows icon sizes from the same feather paths."""
    offset = 6 + 16 * len(_ICON_SIZES)
    directory = [struct.pack("<HHH", 0, 1, len(_ICON_SIZES))]
    images = []
    for size in _ICON_SIZES:
        image = _render("brand", size, "", (size, size))
        dimension = size % 256
        directory.append(struct.pack("<BBBBHHII", dimension, dimension, 0, 0, 1, 32, len(image), offset))
        images.append(image)
        offset += len(image)
    Path(path).write_bytes(b"".join(directory + images))
