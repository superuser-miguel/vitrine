-- Convert: no change to the pixels; pick the format in Apply.
vitrine.register_filter {
  name = "Convert",
  description = "Keep the picture as it is; choose the format when you apply.",
  params = {
    { key = "quality", label = "Quality (JPEG, WebP, AVIF, JPEG XL)", type = "int", min = 1, max = 100, default = 90 },
  },
  args = function(p)
    return { "-quality", p.quality }
  end,
}
