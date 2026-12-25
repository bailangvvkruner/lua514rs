local function fannkuch(n)
  local perm, perm1, count = {}, {}, {}
  for i = 0, n - 1 do perm1[i] = i; count[i] = 0 end
  local maxflips, check, sum, r = 0, 0, 0, n
  while true do
    while r ~= 1 do
      count[r - 1] = r
      r = r - 1
    end
    for i = 0, n - 1 do perm[i] = perm1[i] end
    local flips = 0
    while perm[0] ~= 0 do
      local k = perm[0] + 1
      local i, j = 0, k - 1
      while i < j do
        perm[i], perm[j] = perm[j], perm[i]
        i = i + 1; j = j - 1
      end
      flips = flips + 1
    end
    if flips > maxflips then maxflips = flips end
    if check % 2 == 0 then sum = sum + flips else sum = sum - flips end
    check = check + 1
    while true do
      if r == n then return maxflips, sum end
      local perm0 = perm1[0]
      for i = 0, r - 1 do perm1[i] = perm1[i + 1] end
      perm1[r] = perm0
      count[r] = count[r] - 1
      if count[r] > 0 then break end
      r = r + 1
    end
  end
end
local n = tonumber(arg and arg[1]) or 10
local mf, sum = fannkuch(n)
print(mf .. " " .. sum)
