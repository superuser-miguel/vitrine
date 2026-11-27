-- Adjust colours: gThumb's Adjust Colors as magick operators.
vitrine.register_filter {
  name = "Adjust colours",
  description = "Brightness, contrast, saturation, hue and gamma.",
  params = {
    { key = "brightness", label = "Brightness", type = "int", min = -100, max = 100, default = 0 },
    { key = "contrast", label = "Contrast", type = "int", min = -100, max = 100, default = 0 },
    { key = "saturation", label = "Saturation", type = "int", min = 0, max = 200, default = 100 },
    { key = "hue", label = "Hue", type = "int", min = 0, max = 200, default = 100 },
    { key = "gamma", label = "Gamma", type = "float", min = 0.2, max = 5, step = 0.05, default = 1 },
  },
  args = function(p)
    local a = {}
    if p.brightness ~= 0 or p.saturation ~= 100 or p.hue ~= 100 then
      -- -modulate brightness,saturation,hue in percent; 100 = unchanged
      a[#a + 1] = "-modulate"
      a[#a + 1] = string.format("%d,%d,%d", 100 + p.brightness, p.saturation, p.hue)
    end
    if p.contrast ~= 0 then
      a[#a + 1] = "-brightness-contrast"
      a[#a + 1] = string.format("0x%d", p.contrast)
    end
    if p.gamma ~= 1 then
      a[#a + 1] = "-gamma"
      a[#a + 1] = p.gamma
    end
    return a
  end,
}
