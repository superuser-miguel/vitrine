-- Reduce noise: smooth grain while keeping edges and texture (wavelet
-- denoise). Grain is mostly invisible in a scaled-down preview; judge it on
-- the result at full size.
vitrine.register_filter {
  name = "Reduce noise",
  description = "Smooth out grain from low light, keeping edges and texture. The scaled-down preview shows more smoothing than the full-size result.",
  params = {
    { key = "strength", label = "Strength (%)", type = "float", min = 0, max = 20, step = 0.5, default = 5 },
  },
  args = function(p)
    if p.strength == 0 then
      return {}
    end
    return { "-wavelet-denoise", string.format("%g%%", p.strength) }
  end,
}
