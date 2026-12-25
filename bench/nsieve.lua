local function nsieve(m, isPrime)
  for i = 2, m do isPrime[i] = true end
  for i = 2, m do
    if isPrime[i] then
      for k = i + i, m, i do isPrime[k] = false end
    end
  end
  local count = 0
  for i = 2, m do if isPrime[i] then count = count + 1 end end
  return count
end
local N = tonumber(arg and arg[1]) or 7
local m = 2 ^ N * 10000
local flags = {}
local r
for i = 1, 3 do r = nsieve(m, flags) end
print(r)
