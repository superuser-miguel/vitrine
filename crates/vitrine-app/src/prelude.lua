-- The part of the `vitrine` table that is written in Lua: helpers recipes
-- call from `args`. Loaded once into every script host, before any script.

-- vitrine.in_region(region, args [, options]) -> arguments
--
-- Apply `args` (a list of magick arguments) only inside `region` (the value of
-- a `type = "region"` parameter), leaving the rest of the picture as it was.
--   options.outside = true   apply them everywhere but the region instead
--   options.feather = n      soften the edge, n % of the picture's short side
--
-- How: `args` run on a copy of the picture, which is laid over the original
-- through a mask drawn from the region. Everything is a share of the picture,
-- so the preview copy and the full-size file get the same result. Inside
-- `args`, %[vitrine:w] and %[vitrine:h] are the picture's size in pixels, for
-- work done on a smaller copy and scaled back ("-resize", "25%", …,
-- "-resize", "%[vitrine:w]x%[vitrine:h]!").
function vitrine.in_region(region, args, options)
  local function share(v)
    return type(v) == "number" and v == v and v >= 0 and v <= 1
  end
  if type(region) ~= "table" or not (share(region.x) and share(region.y)
      and share(region.w) and share(region.h)) then
    error("vitrine.in_region: the first argument is a region parameter's value", 2)
  end
  if type(args) ~= "table" then
    error("vitrine.in_region: the second argument is a list of magick arguments", 2)
  end
  options = options or {}
  if type(options) ~= "table" then
    error("vitrine.in_region: the third argument is a table of options", 2)
  end
  local feather = options.feather or 0
  if type(feather) ~= "number" or feather ~= feather or feather < 0 or feather > 50 then
    error("vitrine.in_region: `feather` is a number from 0 to 50", 2)
  end

  local x, y, w, h = region.x, region.y, region.w, region.h
  local shape
  if region.shape == "rect" then
    shape = string.format("rectangle %%[fx:w*%g],%%[fx:h*%g] %%[fx:w*%g],%%[fx:h*%g]",
      x, y, x + w, y + h)
  else
    shape = string.format("ellipse %%[fx:w*%g],%%[fx:h*%g] %%[fx:w*%g],%%[fx:h*%g] 0,360",
      x + w / 2, y + h / 2, w / 2, h / 2)
  end
  -- The mask: white where the changed copy shows through.
  local there, elsewhere = "white", "black"
  if options.outside then
    there, elsewhere = "black", "white"
  end

  local out = {
    "-set", "option:vitrine:w", "%w", "-set", "option:vitrine:h", "%h",
    "(", "+clone",
  }
  for _, a in ipairs(args) do
    out[#out + 1] = a
  end
  local rest = {
    ")",
    -- A big picture's mask is drawn at a quarter of the size: it is smooth,
    -- and blurring it full-size is most of the cost.
    "(", "-clone", "0", "-resize", "%[fx:min(w,h)>1500?25:100]%",
    "-fill", elsewhere, "-colorize", "100", "-fill", there, "-draw", shape,
    -- Drawing turns transparency on, and the blend would then read that
    -- instead of the shape.
    "-alpha", "off",
  }
  if feather > 0 then
    rest[#rest + 1] = "-blur"
    rest[#rest + 1] = string.format("0x%%[fx:min(w,h)*%g]", feather / 100)
  end
  for _, a in ipairs({ "-resize", "%[vitrine:w]x%[vitrine:h]!", ")", "-compose", "over", "-composite" }) do
    rest[#rest + 1] = a
  end
  for _, a in ipairs(rest) do
    out[#out + 1] = a
  end
  return out
end
