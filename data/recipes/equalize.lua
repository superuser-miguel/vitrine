-- Equalize: spread the tones evenly, like gThumb's histogram equalize.
vitrine.register_filter {
  name = "Equalize",
  description = "Spread the tones evenly across the range.",
  params = {
    { key = "mode", label = "Apply to", type = "enum", default = "lightness",
      options = {
        { value = "lightness", label = "Brightness only (keeps the colours)" },
        { value = "channels", label = "Each colour channel (can shift colours)" },
      } },
  },
  args = function(p)
    if p.mode == "channels" then
      return { "-equalize" }
    end
    return { "-colorspace", "Lab", "-channel", "R", "-equalize", "+channel", "-colorspace", "sRGB" }
  end,
}
