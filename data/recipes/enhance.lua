-- Enhance: stretch the tones to the full range, like gThumb's Enhance Colors.
vitrine.register_filter {
  name = "Enhance",
  description = "Stretch the darkest and lightest tones to the full range.",
  params = {
    { key = "method", label = "Method", type = "enum", default = "auto-level",
      options = {
        { value = "auto-level", label = "Auto level (no clipping)" },
        { value = "normalize", label = "Normalize (clips the extreme 2%)" },
      } },
  },
  args = function(p)
    return { "-" .. p.method }
  end,
}
