-- Local contrast: bring out detail in flat or hazy areas ("clarity").
-- CLAHE on the lightness channel only, so colours don't shift; the area is a
-- share of the picture, so the preview and the full-size result agree.
vitrine.register_filter {
  name = "Local contrast",
  description = "Bring out detail in flat or hazy areas without changing the colours.",
  params = {
    { key = "strength", label = "Strength", type = "float", min = 1, max = 6, step = 0.1, default = 2 },
    { key = "area", label = "Area size (%)", type = "float", min = 5, max = 50, step = 0.5, default = 20 },
  },
  args = function(p)
    return {
      "-colorspace", "Lab", "-channel", "R",
      "-clahe", string.format("%gx%g%%+128+%g", p.area, p.area, p.strength),
      "+channel", "-colorspace", "sRGB",
    }
  end,
}
