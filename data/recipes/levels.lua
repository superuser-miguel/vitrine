-- Levels: set the black and white points and the midtones.
vitrine.register_filter {
  name = "Levels",
  description = "Black point, white point and midtones.",
  params = {
    { key = "black", label = "Black point (%)", type = "float", min = 0, max = 50, step = 0.5, default = 0 },
    { key = "white", label = "White point (%)", type = "float", min = 50, max = 100, step = 0.5, default = 100 },
    { key = "gamma", label = "Midtones", type = "float", min = 0.2, max = 5, step = 0.05, default = 1 },
  },
  args = function(p)
    return { "-level", string.format("%g%%,%g%%,%g", p.black, p.white, p.gamma) }
  end,
}
