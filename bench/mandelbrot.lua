local N = tonumber(arg and arg[1]) or 1200
local iter = 50
local limit = 4.0
local inside = 0
for y = 0, N - 1 do
  local Ci = 2.0 * y / N - 1.0
  for x = 0, N - 1 do
    local Cr = 2.0 * x / N - 1.5
    local Zr, Zi, Tr, Ti = 0.0, 0.0, 0.0, 0.0
    local i = 0
    while i < iter and Tr + Ti <= limit do
      Zi = 2.0 * Zr * Zi + Ci
      Zr = Tr - Ti + Cr
      Tr = Zr * Zr
      Ti = Zi * Zi
      i = i + 1
    end
    if Tr + Ti <= limit then inside = inside + 1 end
  end
end
print(inside)
