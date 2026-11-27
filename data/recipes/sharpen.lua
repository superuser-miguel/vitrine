-- Sharpen: an unsharp mask.
vitrine.register_filter {
  name = "Sharpen",
  description = "Unsharp mask: crisper edges, flat areas left alone.",
  params = {
    { key = "radius", label = "Radius (px)", type = "float", min = 0.3, max = 5, step = 0.1, default = 1 },
    { key = "amount", label = "Amount", type = "float", min = 0, max = 5, step = 0.1, default = 1 },
    { key = "threshold", label = "Leave alone below", type = "float", min = 0, max = 0.2, step = 0.01, default = 0.02 },
  },
  args = function(p)
    return { "-unsharp", string.format("0x%g+%g+%g", p.radius, p.amount, p.threshold) }
  end,
}
