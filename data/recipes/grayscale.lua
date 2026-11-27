-- Grayscale.
vitrine.register_filter {
  name = "Grayscale",
  description = "Black and white.",
  params = {
    { key = "method", label = "Method", type = "enum", default = "Rec709Luma",
      options = {
        { value = "Rec709Luma", label = "Natural (Rec. 709)" },
        { value = "Rec601Luma", label = "Classic (Rec. 601)" },
        { value = "Average", label = "Average of the channels" },
        { value = "Lightness", label = "Lightness" },
      } },
  },
  args = function(p)
    return { "-grayscale", p.method }
  end,
}
