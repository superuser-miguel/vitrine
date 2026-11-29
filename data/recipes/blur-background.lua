-- Blur background: keep what is inside a shape sharp and blur the rest (or
-- the other way round, to hide a face or a number plate). The shape is dragged
-- on the preview; blur and soft edge are shares of the picture's short side,
-- so the preview and the full-size result agree.
vitrine.register_filter {
  name = "Blur background",
  description = "Keep what is inside the shape sharp and blur the rest. One shape applies to every selected image.",
  params = {
    { key = "area", label = "Shape", type = "region", shape = "ellipse",
      default = { x = 0.25, y = 0.2, w = 0.5, h = 0.6 } },
    { key = "blur", label = "Blur", type = "float", min = 0.1, max = 3, step = 0.1, default = 0.8 },
    { key = "soft", label = "Soft edge", type = "float", min = 0, max = 15, step = 0.5, default = 4 },
    { key = "inside", label = "Blur inside the shape instead", type = "bool", default = false },
  },
  args = function(p)
    -- A big picture is blurred at a quarter of its size and scaled back: the
    -- same look, in a fraction of the time.
    local blurred = {
      "-resize", "%[fx:min(w,h)>1500?25:100]%",
      "-blur", string.format("0x%%[fx:min(w,h)*%g]", p.blur / 100),
      "-resize", "%[vitrine:w]x%[vitrine:h]!",
    }
    return vitrine.in_region(p.area, blurred, { outside = not p.inside, feather = p.soft })
  end,
}
